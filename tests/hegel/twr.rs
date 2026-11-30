// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::time::Duration;

use hegel::TestCase;
use hegel::generators as gs;
use pdl_runtime::Packet;
use pica::packets::uci::{
    self, AoaResultReq, AppConfigTlv, AppConfigTlvType, CoreDeviceStatusNtf, DeviceRole,
    DeviceState, DeviceType, ExtendedMacTwoWaySessionInfoNtf, MacAddressMode, RssiReporting,
    SessionGetRangingCountCmd, SessionGetRangingCountRsp, SessionInfoNtfConfig, SessionState,
    SessionStatusNtf, SessionStopCmd, SessionStopRsp, SessionType, ShortMacTwoWaySessionInfoNtf,
};
use pica::{Handle, MacAddress, RangingMeasurement};

use crate::common::PicaHarness;
use crate::config::{PairwiseEstimator, twr_mac_pair, twr_session_tlvs};

struct NtfBounds {
    near: u16,
    far: u16,
    az_lo: i16,
    az_hi: i16,
    el_lo: i16,
    el_hi: i16,
}

impl NtfBounds {
    fn encode_aoa_bounds(&self) -> Vec<u8> {
        [self.az_lo, self.az_hi, self.el_lo, self.el_hi]
            .into_iter()
            .flat_map(|deg| deg.saturating_mul(128).to_le_bytes())
            .collect()
    }

    fn matches_trigger(
        &self,
        m: RangingMeasurement,
        aoa_req: AoaResultReq,
        ntf_config: SessionInfoNtfConfig,
    ) -> bool {
        let in_prox = (self.near..=self.far).contains(&m.range);
        let in_az = (self.az_lo..=self.az_hi).contains(&m.azimuth);
        let in_el = (self.el_lo..=self.el_hi).contains(&i16::from(m.elevation));
        let in_aoa = match aoa_req {
            AoaResultReq::AoaEnabled => in_az && in_el,
            AoaResultReq::AoaEnabledAzimuthOnly => in_az,
            AoaResultReq::AoaEnabledElevationOnly => in_el,
            AoaResultReq::AoaDisabled => false,
        };

        match ntf_config {
            SessionInfoNtfConfig::Disable => false,
            SessionInfoNtfConfig::Enable => true,
            SessionInfoNtfConfig::EnableProximityTrigger
            | SessionInfoNtfConfig::EnableProximityEdgeTrigger => in_prox,
            SessionInfoNtfConfig::EnableAoaTrigger | SessionInfoNtfConfig::EnableAoaEdgeTrigger => {
                in_aoa
            }
            SessionInfoNtfConfig::EnableProximityAoaTrigger
            | SessionInfoNtfConfig::EnableProximityAoaEdgeTrigger => in_prox && in_aoa,
        }
    }
}

fn is_edge_mode(ntf_config: SessionInfoNtfConfig) -> bool {
    matches!(
        ntf_config,
        SessionInfoNtfConfig::EnableProximityEdgeTrigger
            | SessionInfoNtfConfig::EnableAoaEdgeTrigger
            | SessionInfoNtfConfig::EnableProximityAoaEdgeTrigger
    )
}

fn expected_aoa_fields(measurement: RangingMeasurement, req: AoaResultReq) -> (u16, u8, u16, u8) {
    let az = (measurement.azimuth.saturating_mul(128)) as u16;
    let el = (i16::from(measurement.elevation).saturating_mul(128)) as u16;
    match req {
        AoaResultReq::AoaDisabled => (0, 0, 0, 0),
        AoaResultReq::AoaEnabled => (az, 100, el, 100),
        AoaResultReq::AoaEnabledAzimuthOnly => (az, 100, 0, 0),
        AoaResultReq::AoaEnabledElevationOnly => (0, 0, el, 100),
    }
}

fn assert_device_twr_report(
    harness: &mut PicaHarness,
    handle: Handle,
    mac_mode: MacAddressMode,
    expected_peer_mac: MacAddress,
    local: RangingMeasurement,
    aoa_req: AoaResultReq,
    rssi_reporting: RssiReporting,
) {
    let (exp_az, exp_az_fom, exp_el, exp_el_fom) = expected_aoa_fields(local, aoa_req);
    let exp_rssi = match rssi_reporting {
        RssiReporting::Enable => 100,
        RssiReporting::Disable => 0,
    };

    if mac_mode == MacAddressMode::Mode0 {
        let ntf = harness.tick_until::<ShortMacTwoWaySessionInfoNtf>(handle);
        let meas = ntf
            .two_way_ranging_measurements
            .first()
            .expect("expected short TWR measurement");
        assert_eq!(meas.status, uci::Status::Ok);
        assert_eq!(
            MacAddress::Short(meas.mac_address.to_le_bytes()),
            expected_peer_mac
        );
        assert_eq!(meas.distance, local.range);
        assert_eq!(meas.aoa_azimuth, exp_az);
        assert_eq!(meas.aoa_azimuth_fom, exp_az_fom);
        assert_eq!(meas.aoa_elevation, exp_el);
        assert_eq!(meas.aoa_elevation_fom, exp_el_fom);
        assert_eq!(meas.rssi, exp_rssi);
    } else {
        assert_eq!(mac_mode, MacAddressMode::Mode2);
        let ntf = harness.tick_until::<ExtendedMacTwoWaySessionInfoNtf>(handle);
        let meas = ntf
            .two_way_ranging_measurements
            .first()
            .expect("expected extended TWR measurement");
        assert_eq!(meas.status, uci::Status::Ok);
        assert_eq!(
            MacAddress::Extended(meas.mac_address.to_le_bytes()),
            expected_peer_mac
        );
        assert_eq!(meas.distance, local.range);
        assert_eq!(meas.aoa_azimuth, exp_az);
        assert_eq!(meas.aoa_azimuth_fom, exp_az_fom);
        assert_eq!(meas.aoa_elevation, exp_el);
        assert_eq!(meas.aoa_elevation_fom, exp_el_fom);
        assert_eq!(meas.rssi, exp_rssi);
    }
}

#[hegel::test]
fn twr_measurement_reports_estimator_distance(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let mac_mode = tc.draw(gs::sampled_from(vec![
        MacAddressMode::Mode0,
        MacAddressMode::Mode2,
    ]));
    let aoa_req = tc.draw(gs::sampled_from(vec![
        AoaResultReq::AoaDisabled,
        AoaResultReq::AoaEnabled,
        AoaResultReq::AoaEnabledAzimuthOnly,
        AoaResultReq::AoaEnabledElevationOnly,
    ]));
    let rssi_reporting = tc.draw(gs::sampled_from(vec![
        RssiReporting::Disable,
        RssiReporting::Enable,
    ]));
    let ctrl_meas = RangingMeasurement {
        range: tc.draw(gs::integers::<u16>().min_value(1)),
        azimuth: tc.draw(gs::integers::<i16>().min_value(-180).max_value(180)),
        elevation: tc.draw(gs::integers::<i8>().min_value(-90).max_value(90)),
    };
    let clee_meas = RangingMeasurement {
        range: tc.draw(gs::integers::<u16>().min_value(1)),
        azimuth: tc.draw(gs::integers::<i16>().min_value(-180).max_value(180)),
        elevation: tc.draw(gs::integers::<i8>().min_value(-90).max_value(90)),
    };
    let c0 = tc.draw(gs::integers::<u8>().min_value(1).max_value(127));
    let c1 = tc.draw(gs::integers::<u8>().min_value(1).max_value(127));
    let (controller_mac, controlee_mac) = twr_mac_pair(mac_mode, c0, c1);

    let estimator = PairwiseEstimator::default();
    let mut harness = PicaHarness::new(Box::new(estimator.clone()));
    let controller = harness.add_reset_device();
    let controlee = harness.add_reset_device();
    estimator.insert(controller, controlee, ctrl_meas);
    estimator.insert(controlee, controller, clee_meas);

    let extra = vec![
        AppConfigTlv {
            cfg_id: AppConfigTlvType::AoaResultReq,
            v: vec![aoa_req as u8],
        },
        AppConfigTlv {
            cfg_id: AppConfigTlvType::RssiReporting,
            v: vec![rssi_reporting as u8],
        },
    ];
    harness.init_and_configure(
        controller,
        session_id,
        SessionType::FiraRangingSession,
        twr_session_tlvs(
            DeviceRole::Initiator,
            DeviceType::Controller,
            mac_mode,
            controller_mac,
            controlee_mac,
            55,
            extra.clone(),
        ),
    );
    harness.init_and_configure(
        controlee,
        session_id,
        SessionType::FiraRangingSession,
        twr_session_tlvs(
            DeviceRole::Responder,
            DeviceType::Controlee,
            mac_mode,
            controlee_mac,
            controller_mac,
            55,
            extra,
        ),
    );

    harness.start_session(controlee, session_id);
    harness.start_session(controller, session_id);

    assert_device_twr_report(
        &mut harness,
        controller,
        mac_mode,
        controlee_mac,
        ctrl_meas,
        aoa_req,
        rssi_reporting,
    );
    assert_device_twr_report(
        &mut harness,
        controlee,
        mac_mode,
        controller_mac,
        clee_meas,
        aoa_req,
        rssi_reporting,
    );

    harness.stop_and_deinit_session(controller, session_id);
    harness.stop_and_deinit_session(controlee, session_id);
}

#[hegel::test]
fn twr_ntf_trigger_bounds_and_edges(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let ntf_config = tc.draw(gs::sampled_from(vec![
        SessionInfoNtfConfig::Disable,
        SessionInfoNtfConfig::Enable,
        SessionInfoNtfConfig::EnableProximityTrigger,
        SessionInfoNtfConfig::EnableAoaTrigger,
        SessionInfoNtfConfig::EnableProximityAoaTrigger,
        SessionInfoNtfConfig::EnableProximityEdgeTrigger,
        SessionInfoNtfConfig::EnableAoaEdgeTrigger,
        SessionInfoNtfConfig::EnableProximityAoaEdgeTrigger,
    ]));
    let aoa_req = tc.draw(gs::sampled_from(vec![
        AoaResultReq::AoaEnabled,
        AoaResultReq::AoaEnabledAzimuthOnly,
        AoaResultReq::AoaEnabledElevationOnly,
    ]));
    let a = tc.draw(gs::integers::<u16>().min_value(10).max_value(400));
    let b = tc.draw(gs::integers::<u16>().min_value(10).max_value(400));
    let az_a = tc.draw(gs::integers::<i16>().min_value(-180).max_value(180));
    let az_b = tc.draw(gs::integers::<i16>().min_value(-180).max_value(180));
    let el_a = tc.draw(gs::integers::<i16>().min_value(-90).max_value(90));
    let el_b = tc.draw(gs::integers::<i16>().min_value(-90).max_value(90));
    let bounds = NtfBounds {
        near: a.min(b),
        far: a.max(b),
        az_lo: az_a.min(az_b),
        az_hi: az_a.max(az_b),
        el_lo: el_a.min(el_b),
        el_hi: el_a.max(el_b),
    };

    let steps: Vec<RangingMeasurement> = (0..3)
        .map(|_| RangingMeasurement {
            range: tc.draw(gs::integers::<u16>().min_value(1).max_value(500)),
            azimuth: tc.draw(gs::integers::<i16>().min_value(-180).max_value(180)),
            elevation: tc.draw(gs::integers::<i8>().min_value(-90).max_value(90)),
        })
        .collect();

    let (controller_mac, controlee_mac) = twr_mac_pair(MacAddressMode::Mode0, 1, 2);
    let estimator = PairwiseEstimator::default();
    let mut harness = PicaHarness::new(Box::new(estimator.clone()));
    let controller = harness.add_reset_device();
    let controlee = harness.add_reset_device();

    harness.init_and_configure(
        controller,
        session_id,
        SessionType::FiraRangingSession,
        twr_session_tlvs(
            DeviceRole::Initiator,
            DeviceType::Controller,
            MacAddressMode::Mode0,
            controller_mac,
            controlee_mac,
            55,
            vec![
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::SessionInfoNtfConfig,
                    v: vec![ntf_config as u8],
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::AoaResultReq,
                    v: vec![aoa_req as u8],
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::NearProximityConfig,
                    v: bounds.near.to_le_bytes().to_vec(),
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::FarProximityConfig,
                    v: bounds.far.to_le_bytes().to_vec(),
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::AoaBoundConfig,
                    v: bounds.encode_aoa_bounds(),
                },
            ],
        ),
    );
    harness.init_and_configure(
        controlee,
        session_id,
        SessionType::FiraRangingSession,
        twr_session_tlvs(
            DeviceRole::Responder,
            DeviceType::Controlee,
            MacAddressMode::Mode0,
            controlee_mac,
            controller_mac,
            55,
            vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::SessionInfoNtfConfig,
                v: vec![SessionInfoNtfConfig::Disable as u8],
            }],
        ),
    );
    harness.start_session(controlee, session_id);
    harness.start_session(controller, session_id);

    let edge_mode = is_edge_mode(ntf_config);
    let mut was_in_bounds = false;
    for meas in steps {
        estimator.insert(controller, controlee, meas);
        estimator.insert(controlee, controller, meas);
        harness.now += Duration::from_millis(55);
        harness.pica.tick(harness.now);

        let in_bounds = bounds.matches_trigger(meas, aoa_req, ntf_config);
        let expect_emit = if edge_mode {
            let changed = in_bounds != was_in_bounds;
            was_in_bounds = in_bounds;
            changed
        } else {
            in_bounds
        };

        let emitted: Vec<_> = harness
            .pica
            .drain_packets()
            .filter(|(h, _)| *h == controller)
            .collect();
        if expect_emit {
            assert_eq!(
                emitted.len(),
                1,
                "expected SessionInfoNtf for {ntf_config:?}"
            );
            let (_, pkt) = emitted.first().expect("checked len");
            let ntf = ShortMacTwoWaySessionInfoNtf::decode_full(pkt)
                .expect("decode ShortMacTwoWaySessionInfoNtf");
            assert_eq!(ntf.two_way_ranging_measurements.len(), 1);
            let reported = ntf
                .two_way_ranging_measurements
                .first()
                .expect("checked len");
            assert_eq!(reported.distance, meas.range);
        } else {
            assert!(
                emitted.is_empty(),
                "expected no SessionInfoNtf for {ntf_config:?}"
            );
        }
    }

    harness.stop_and_deinit_session(controller, session_id);
    harness.stop_and_deinit_session(controlee, session_id);
}

#[test]
fn twr_aoa_disabled_falls_back_to_proximity_or_silence() {
    let bounds = NtfBounds {
        near: 50,
        far: 150,
        az_lo: -10,
        az_hi: 10,
        el_lo: -10,
        el_hi: 10,
    };
    let in_prox_outside_aoa = RangingMeasurement {
        range: 100,
        azimuth: 45,
        elevation: 45,
    };
    let out_of_prox_in_aoa = RangingMeasurement {
        range: 250,
        azimuth: 0,
        elevation: 0,
    };
    let steps = [in_prox_outside_aoa, in_prox_outside_aoa, out_of_prox_in_aoa];
    let cases = [
        (
            SessionInfoNtfConfig::EnableAoaTrigger,
            [false, false, false],
        ),
        (
            SessionInfoNtfConfig::EnableAoaEdgeTrigger,
            [false, false, false],
        ),
        (
            SessionInfoNtfConfig::EnableProximityAoaTrigger,
            [true, true, false],
        ),
        (
            SessionInfoNtfConfig::EnableProximityAoaEdgeTrigger,
            [true, false, true],
        ),
    ];

    let (controller_mac, controlee_mac) = twr_mac_pair(MacAddressMode::Mode0, 3, 4);
    for (idx, (ntf_config, expected_emits)) in cases.into_iter().enumerate() {
        let session_id = 0xA000 + idx as u32;
        let estimator = PairwiseEstimator::default();
        let mut harness = PicaHarness::new(Box::new(estimator.clone()));
        let controller = harness.add_reset_device();
        let controlee = harness.add_reset_device();
        harness.init_and_configure(
            controller,
            session_id,
            SessionType::FiraRangingSession,
            twr_session_tlvs(
                DeviceRole::Initiator,
                DeviceType::Controller,
                MacAddressMode::Mode0,
                controller_mac,
                controlee_mac,
                55,
                vec![
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::SessionInfoNtfConfig,
                        v: vec![ntf_config as u8],
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::AoaResultReq,
                        v: vec![AoaResultReq::AoaDisabled as u8],
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::NearProximityConfig,
                        v: bounds.near.to_le_bytes().to_vec(),
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::FarProximityConfig,
                        v: bounds.far.to_le_bytes().to_vec(),
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::AoaBoundConfig,
                        v: bounds.encode_aoa_bounds(),
                    },
                ],
            ),
        );
        harness.init_and_configure(
            controlee,
            session_id,
            SessionType::FiraRangingSession,
            twr_session_tlvs(
                DeviceRole::Responder,
                DeviceType::Controlee,
                MacAddressMode::Mode0,
                controlee_mac,
                controller_mac,
                55,
                vec![AppConfigTlv {
                    cfg_id: AppConfigTlvType::SessionInfoNtfConfig,
                    v: vec![SessionInfoNtfConfig::Disable as u8],
                }],
            ),
        );
        harness.start_session(controlee, session_id);
        harness.start_session(controller, session_id);

        for (meas, expect_emit) in steps.into_iter().zip(expected_emits) {
            estimator.insert(controller, controlee, meas);
            estimator.insert(controlee, controller, meas);
            harness.now += Duration::from_millis(55);
            harness.pica.tick(harness.now);
            let emitted_count = harness
                .pica
                .drain_packets()
                .filter(|(h, _)| *h == controller)
                .count();
            assert_eq!(
                emitted_count == 1,
                expect_emit,
                "unexpected emission for {ntf_config:?} with AoA disabled"
            );
        }

        harness.stop_and_deinit_session(controller, session_id);
        harness.stop_and_deinit_session(controlee, session_id);
    }
}

#[hegel::test]
fn session_sequence_number_persists_across_stop_and_restart(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let rounds_before = tc.draw(gs::integers::<u32>().min_value(1).max_value(4));
    let rounds_after = tc.draw(gs::integers::<u32>().min_value(1).max_value(4));
    let mac_mode = tc.draw(gs::sampled_from(vec![
        MacAddressMode::Mode0,
        MacAddressMode::Mode2,
    ]));

    let (controller_mac, controlee_mac) = twr_mac_pair(mac_mode, 5, 6);
    let estimator = PairwiseEstimator::default();
    let mut harness = PicaHarness::new(Box::new(estimator.clone()));
    let controller = harness.add_reset_device();
    let controlee = harness.add_reset_device();
    let sample = RangingMeasurement {
        range: 120,
        azimuth: 10,
        elevation: -5,
    };
    estimator.insert(controller, controlee, sample);
    estimator.insert(controlee, controller, sample);

    harness.init_and_configure(
        controller,
        session_id,
        SessionType::FiraRangingSession,
        twr_session_tlvs(
            DeviceRole::Initiator,
            DeviceType::Controller,
            mac_mode,
            controller_mac,
            controlee_mac,
            55,
            vec![],
        ),
    );
    harness.init_and_configure(
        controlee,
        session_id,
        SessionType::FiraRangingSession,
        twr_session_tlvs(
            DeviceRole::Responder,
            DeviceType::Controlee,
            mac_mode,
            controlee_mac,
            controller_mac,
            55,
            vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::SessionInfoNtfConfig,
                v: vec![SessionInfoNtfConfig::Disable as u8],
            }],
        ),
    );

    harness.start_session(controlee, session_id);
    harness.start_session(controller, session_id);

    let next_seq = |h: &mut PicaHarness| -> u32 {
        if mac_mode == MacAddressMode::Mode0 {
            h.tick_until::<ShortMacTwoWaySessionInfoNtf>(controller)
                .sequence_number
        } else {
            h.tick_until::<ExtendedMacTwoWaySessionInfoNtf>(controller)
                .sequence_number
        }
    };

    for expected_seq in 0..rounds_before {
        assert_eq!(next_seq(&mut harness), expected_seq);
    }

    harness.send_control(controller, SessionStopCmd { session_id });
    assert_eq!(
        harness.pop::<SessionStopRsp>(controller).status,
        uci::Status::Ok
    );
    assert_eq!(
        harness.pop::<SessionStatusNtf>(controller).session_state,
        SessionState::SessionStateIdle
    );
    assert_eq!(
        harness.pop::<CoreDeviceStatusNtf>(controller).device_state,
        DeviceState::DeviceStateReady
    );

    harness.send_control(controller, SessionGetRangingCountCmd { session_id });
    let stopped_cnt = harness.pop::<SessionGetRangingCountRsp>(controller);
    assert_eq!(stopped_cnt.status, uci::Status::Ok);
    assert_eq!(stopped_cnt.count, 0);

    harness.start_session(controller, session_id);
    for offset in 0..rounds_after {
        assert_eq!(next_seq(&mut harness), rounds_before + offset);
    }

    harness.send_control(controller, SessionGetRangingCountCmd { session_id });
    let restarted_cnt = harness.pop::<SessionGetRangingCountRsp>(controller);
    assert_eq!(restarted_cnt.status, uci::Status::Ok);
    assert_eq!(restarted_cnt.count, rounds_after);

    harness.stop_and_deinit_session(controller, session_id);
    harness.stop_and_deinit_session(controlee, session_id);
}
