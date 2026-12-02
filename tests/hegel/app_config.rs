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

use hegel::TestCase;
use hegel::generators as gs;
use pica::MacAddress;
use pica::packets::uci::{
    self, AppConfigTlv, AppConfigTlvType, CapTlvType, CoreGetCapsInfoCmd, CoreGetCapsInfoRsp,
    DeviceRole, DeviceType, MacAddressMode, MultiNodeMode, PsduDataRate, RangingRoundUsage,
    ReasonCode, ScheduleMode, SessionGetAppConfigCmd, SessionGetAppConfigRsp, SessionGetStateCmd,
    SessionGetStateRsp, SessionInitCmd, SessionInitRsp, SessionSetAppConfigCmd,
    SessionSetAppConfigRsp, SessionStartCmd, SessionStartRsp, SessionState, SessionStatusNtf,
    SessionType, ShortMacTwoWaySessionInfoNtf,
};

use crate::common::{FixedEstimator, PicaHarness};
use crate::config::{SAMPLE_MEASUREMENT, twr_session_tlvs};

fn setup_idle_controller(session_id: u32, schedule_mode: ScheduleMode) -> (PicaHarness, usize) {
    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();
    let mut tlvs = twr_session_tlvs(
        DeviceRole::Initiator,
        DeviceType::Controller,
        MacAddressMode::Mode0,
        MacAddress::Short([0x10, 0x01]),
        MacAddress::Short([0x20, 0x02]),
        200,
        vec![],
    );
    for tlv in &mut tlvs {
        if tlv.cfg_id == AppConfigTlvType::ScheduleMode {
            tlv.v = vec![schedule_mode as u8];
        }
    }
    harness.init_and_configure(handle, session_id, SessionType::FiraRangingSession, tlvs);
    (harness, handle)
}

#[hegel::test]
fn u8_app_config_bounds_match_fira_ranges(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let min_frames = tc.draw(gs::integers::<u8>());
    let priority = tc.draw(gs::integers::<u8>());
    let rotation_rate = tc.draw(gs::integers::<u8>());
    let termination_attempts = tc.draw(gs::integers::<u8>());
    let psdu_rate = tc.draw(gs::integers::<u8>());

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    let checks = [
        (
            AppConfigTlvType::MinFramesPerRr,
            min_frames,
            (1..=15).contains(&min_frames),
        ),
        (
            AppConfigTlvType::SessionPriority,
            priority,
            (1..=100).contains(&priority),
        ),
        (
            AppConfigTlvType::KeyRotationRate,
            rotation_rate,
            rotation_rate <= 15,
        ),
        (
            AppConfigTlvType::InBandTerminationAttemptCount,
            termination_attempts,
            termination_attempts <= 0x0A,
        ),
        (
            AppConfigTlvType::PsduDataRate,
            psdu_rate,
            psdu_rate <= PsduDataRate::DataRate850k as u8,
        ),
    ];

    for (cfg_id, value, expect_ok) in checks {
        harness.send_control(
            handle,
            SessionSetAppConfigCmd {
                session_token: session_id,
                tlvs: vec![AppConfigTlv {
                    cfg_id,
                    v: vec![value],
                }],
            },
        );
        let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
        if expect_ok {
            assert_eq!(rsp.status, uci::Status::Ok, "{cfg_id:?}={value}");
            assert!(rsp.cfg_status.is_empty());
        } else {
            assert_eq!(rsp.status, uci::Status::InvalidParam, "{cfg_id:?}={value}");
            assert_eq!(
                rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
                Some((cfg_id, uci::Status::InvalidParam))
            );
        }
    }
}

#[hegel::test]
fn session_key_length_accepts_only_16_or_32_bytes(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let key = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(40));
    let expect_ok = key.len() == 16 || key.len() == 32;

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::SessionKey,
                v: key.clone(),
            }],
        },
    );
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    if expect_ok {
        assert_eq!(rsp.status, uci::Status::Ok);
        assert!(rsp.cfg_status.is_empty());
    } else {
        assert_eq!(rsp.status, uci::Status::InvalidParam);
        assert_eq!(
            rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
            Some((AppConfigTlvType::SessionKey, uci::Status::InvalidParam))
        );
    }
}

#[hegel::test]
fn proximity_bounds_enforce_near_le_far_across_single_command(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let near = tc.draw(gs::integers::<u16>());
    let far = tc.draw(gs::integers::<u16>());

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::NearProximityConfig,
                    v: near.to_le_bytes().to_vec(),
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::FarProximityConfig,
                    v: far.to_le_bytes().to_vec(),
                },
            ],
        },
    );
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    if near <= far {
        assert_eq!(rsp.status, uci::Status::Ok);
        assert!(rsp.cfg_status.is_empty());
    } else {
        assert_eq!(rsp.status, uci::Status::InvalidParam);
        assert_eq!(rsp.cfg_status.len(), 2);
        for cfg_id in [
            AppConfigTlvType::NearProximityConfig,
            AppConfigTlvType::FarProximityConfig,
        ] {
            assert!(
                rsp.cfg_status
                    .iter()
                    .any(|s| s.cfg_id == cfg_id && s.status == uci::Status::InvalidParam),
                "expected {cfg_id:?} in cfg_status: {:?}",
                rsp.cfg_status
            );
        }
        // Rejected update must leave previous valid defaults intact.
        harness.send_control(
            handle,
            SessionGetAppConfigCmd {
                session_token: session_id,
                app_cfg: vec![
                    AppConfigTlvType::NearProximityConfig,
                    AppConfigTlvType::FarProximityConfig,
                ],
            },
        );
        let get_rsp = harness.pop::<SessionGetAppConfigRsp>(handle);
        assert_eq!(get_rsp.status, uci::Status::Ok);
        assert_eq!(
            get_rsp.tlvs.first().map(|t| t.v.as_slice()),
            Some(0u16.to_le_bytes().as_slice())
        );
        assert_eq!(
            get_rsp.tlvs.get(1).map(|t| t.v.as_slice()),
            Some(20000u16.to_le_bytes().as_slice())
        );
    }
}

#[hegel::test]
fn aoa_bound_config_enforces_q9_7_range_and_order(tc: TestCase) {
    const AZ_MAX: i16 = 180 * 128;
    const EL_MAX: i16 = 90 * 128;

    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let min_az = tc.draw(gs::integers::<i16>());
    let max_az = tc.draw(gs::integers::<i16>());
    let min_el = tc.draw(gs::integers::<i16>());
    let max_el = tc.draw(gs::integers::<i16>());

    let expect_ok = (-AZ_MAX..=AZ_MAX).contains(&min_az)
        && (-AZ_MAX..=AZ_MAX).contains(&max_az)
        && min_az <= max_az
        && (-EL_MAX..=EL_MAX).contains(&min_el)
        && (-EL_MAX..=EL_MAX).contains(&max_el)
        && min_el <= max_el;

    let payload: Vec<u8> = [min_az, max_az, min_el, max_el]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::AoaBoundConfig,
                v: payload,
            }],
        },
    );
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    if expect_ok {
        assert_eq!(rsp.status, uci::Status::Ok);
        assert!(rsp.cfg_status.is_empty());
    } else {
        assert_eq!(rsp.status, uci::Status::InvalidParam);
        assert_eq!(
            rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
            Some((AppConfigTlvType::AoaBoundConfig, uci::Status::InvalidParam))
        );
    }
}

#[hegel::test]
fn far_only_update_below_stored_near_reports_far_invalid(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let near = tc.draw(gs::integers::<u16>().min_value(1).max_value(10_000));
    let bad_far = tc.draw(gs::integers::<u16>().max_value(near - 1));

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::NearProximityConfig,
                v: near.to_le_bytes().to_vec(),
            }],
        },
    );
    assert_eq!(
        harness.pop::<SessionSetAppConfigRsp>(handle).status,
        uci::Status::Ok
    );

    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::FarProximityConfig,
                v: bad_far.to_le_bytes().to_vec(),
            }],
        },
    );
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    assert_eq!(rsp.status, uci::Status::InvalidParam);
    assert_eq!(
        rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
        Some((
            AppConfigTlvType::FarProximityConfig,
            uci::Status::InvalidParam
        ))
    );
}

#[hegel::test]
fn contention_controller_start_checks_cap_size_against_slots_per_rr(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let slots_per_rr = tc.draw(gs::integers::<u8>().min_value(1).max_value(30));
    let cap_max = tc.draw(gs::integers::<u8>().min_value(0).max_value(40));
    let cap_first = tc.draw(gs::booleans());

    let slots_tlv = AppConfigTlv {
        cfg_id: AppConfigTlvType::SlotsPerRr,
        v: vec![slots_per_rr],
    };
    let cap_tlv = AppConfigTlv {
        cfg_id: AppConfigTlvType::CapSizeRange,
        v: vec![cap_max, 1],
    };
    let tlvs = if cap_first {
        vec![cap_tlv, slots_tlv]
    } else {
        vec![slots_tlv, cap_tlv]
    };

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::ContentionBased);
    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs,
        },
    );
    assert_eq!(
        harness.pop::<SessionSetAppConfigRsp>(handle).status,
        uci::Status::Ok
    );

    harness.send_control(handle, SessionStartCmd { session_id });
    assert_eq!(
        harness.pop::<SessionStartRsp>(handle).status,
        uci::Status::Ok
    );
    let ntf = harness.pop::<SessionStatusNtf>(handle);
    if cap_max <= slots_per_rr {
        assert_eq!(ntf.session_state, SessionState::SessionStateActive);
    } else {
        assert_eq!(ntf.session_state, SessionState::SessionStateIdle);
        assert_eq!(ntf.reason_code, ReasonCode::ErrorInsufficientSlotsPerRr);
    }
}

#[hegel::test]
fn active_reconfigure_rejects_zero_ranging_duration(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.start_session(handle, session_id);

    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::RangingDuration,
                v: 0u32.to_le_bytes().to_vec(),
            }],
        },
    );
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    assert_eq!(rsp.status, uci::Status::InvalidParam);
    assert_eq!(
        rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
        Some((AppConfigTlvType::RangingDuration, uci::Status::InvalidParam))
    );

    let report = harness.tick_until::<ShortMacTwoWaySessionInfoNtf>(handle);
    assert_eq!(report.current_ranging_interval, 200);
    harness.stop_and_deinit_session(handle, session_id);
}

#[hegel::test]
fn missing_any_mandatory_fira_twr_tlv_stays_in_init(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let mask = tc.draw(gs::integers::<u8>().min_value(1).max_value(62));

    let mandatory = [
        AppConfigTlv {
            cfg_id: AppConfigTlvType::DeviceRole,
            v: vec![DeviceRole::Initiator as u8],
        },
        AppConfigTlv {
            cfg_id: AppConfigTlvType::DeviceType,
            v: vec![DeviceType::Controller as u8],
        },
        AppConfigTlv {
            cfg_id: AppConfigTlvType::MultiNodeMode,
            v: vec![MultiNodeMode::OneToOne as u8],
        },
        AppConfigTlv {
            cfg_id: AppConfigTlvType::RangingRoundUsage,
            v: vec![RangingRoundUsage::DsTwrDeferredMode as u8],
        },
        AppConfigTlv {
            cfg_id: AppConfigTlvType::DeviceMacAddress,
            v: vec![0x10, 0x01],
        },
        AppConfigTlv {
            cfg_id: AppConfigTlvType::ScheduleMode,
            v: vec![ScheduleMode::TimeScheduled as u8],
        },
    ];
    let subset: Vec<AppConfigTlv> = mandatory
        .iter()
        .enumerate()
        .filter(|&(bit, _)| (mask & (1u8 << bit)) != 0)
        .map(|(_, tlv)| tlv.clone())
        .collect();

    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();
    harness.send_control(
        handle,
        SessionInitCmd {
            session_id,
            session_type: SessionType::FiraRangingSession,
        },
    );
    assert_eq!(
        harness.pop::<SessionInitRsp>(handle).status,
        uci::Status::Ok
    );
    assert_eq!(
        harness.pop::<SessionStatusNtf>(handle).session_state,
        SessionState::SessionStateInit
    );

    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: subset,
        },
    );
    assert_eq!(
        harness.pop::<SessionSetAppConfigRsp>(handle).status,
        uci::Status::Rejected
    );

    harness.send_control(
        handle,
        SessionGetStateCmd {
            session_token: session_id,
        },
    );
    assert_eq!(
        harness.pop::<SessionGetStateRsp>(handle).session_state,
        SessionState::SessionStateInit
    );

    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: mandatory.to_vec(),
        },
    );
    assert_eq!(
        harness.pop::<SessionSetAppConfigRsp>(handle).status,
        uci::Status::Ok
    );
    assert_eq!(
        harness.pop::<SessionStatusNtf>(handle).session_state,
        SessionState::SessionStateIdle
    );
}

#[hegel::test]
fn dl_tdoa_config_succeeds_without_device_type(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let role = tc.draw(gs::sampled_from(vec![
        DeviceRole::DtAnchor,
        DeviceRole::DtTag,
    ]));

    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();
    harness.init_and_configure(
        handle,
        session_id,
        SessionType::FiraRangingSession,
        vec![
            AppConfigTlv {
                cfg_id: AppConfigTlvType::DeviceRole,
                v: vec![role as u8],
            },
            AppConfigTlv {
                cfg_id: AppConfigTlvType::MultiNodeMode,
                v: vec![MultiNodeMode::OneToMany as u8],
            },
            AppConfigTlv {
                cfg_id: AppConfigTlvType::RangingRoundUsage,
                v: vec![RangingRoundUsage::OneWayRangingDlTdoa as u8],
            },
            AppConfigTlv {
                cfg_id: AppConfigTlvType::DeviceMacAddress,
                v: vec![0x20, 0x01],
            },
            AppConfigTlv {
                cfg_id: AppConfigTlvType::ScheduleMode,
                v: vec![ScheduleMode::TimeScheduled as u8],
            },
        ],
    );
}

#[hegel::test]
fn ranging_round_usage_matches_advertised_capabilities(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let usage = tc.draw(gs::integers::<u8>());

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.send_control(handle, CoreGetCapsInfoCmd {});
    let caps = harness.pop::<CoreGetCapsInfoRsp>(handle);
    assert_eq!(caps.status, uci::Status::Ok);
    let mask_bytes = caps
        .tlvs
        .iter()
        .find(|t| t.t == CapTlvType::SupportedRangingMethod)
        .and_then(|t| t.v.first_chunk::<2>().copied())
        .expect("2-byte SupportedRangingMethod capability");
    let supported_mask = u16::from_le_bytes(mask_bytes);
    let advertised = usage < 16 && (supported_mask & (1u16 << usage)) != 0;

    harness.send_control(
        handle,
        SessionSetAppConfigCmd {
            session_token: session_id,
            tlvs: vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::RangingRoundUsage,
                v: vec![usage],
            }],
        },
    );
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    if advertised {
        assert_eq!(rsp.status, uci::Status::Ok);
        assert!(rsp.cfg_status.is_empty());
    } else {
        assert_eq!(rsp.status, uci::Status::InvalidParam);
        assert_eq!(
            rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
            Some((
                AppConfigTlvType::RangingRoundUsage,
                uci::Status::InvalidParam
            ))
        );
    }
}

#[hegel::test]
fn advertised_capabilities_match_app_config_acceptance(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let sts_value = tc.draw(gs::integers::<u8>());
    let multi_node_value = tc.draw(gs::integers::<u8>());
    let time_struct_value = tc.draw(gs::integers::<u8>());
    let schedule_value = tc.draw(gs::integers::<u8>());
    let rframe_value = tc.draw(gs::integers::<u8>());
    let channel_value = tc.draw(gs::integers::<u8>());

    let (mut harness, handle) = setup_idle_controller(session_id, ScheduleMode::TimeScheduled);
    harness.send_control(handle, CoreGetCapsInfoCmd {});
    let caps = harness.pop::<CoreGetCapsInfoRsp>(handle);
    assert_eq!(caps.status, uci::Status::Ok);

    let cap_u8 = |tag: CapTlvType| -> u8 {
        caps.tlvs
            .iter()
            .find(|t| t.t == tag)
            .and_then(|t| t.v.first().copied())
            .expect("1-byte capability mask")
    };

    let bit_flag = |mask: u8, v: u8| v < 8 && (mask & (1u8 << v)) != 0;
    let channel_bit = match channel_value {
        5 => Some(0u8),
        6 => Some(1),
        8 => Some(2),
        9 => Some(3),
        10 => Some(4),
        12 => Some(5),
        13 => Some(6),
        14 => Some(7),
        _ => None,
    };
    let channel_mask = cap_u8(CapTlvType::SupportedChannels);

    let checks = [
        (
            AppConfigTlvType::StsConfig,
            sts_value,
            bit_flag(cap_u8(CapTlvType::SupportedStsConfig), sts_value),
        ),
        (
            AppConfigTlvType::MultiNodeMode,
            multi_node_value,
            bit_flag(
                cap_u8(CapTlvType::SupportedMultiNodeModes),
                multi_node_value,
            ),
        ),
        (
            AppConfigTlvType::RangingTimeStruct,
            time_struct_value,
            bit_flag(
                cap_u8(CapTlvType::SupportedRangingTimeStruct),
                time_struct_value,
            ),
        ),
        (
            AppConfigTlvType::ScheduleMode,
            schedule_value,
            bit_flag(cap_u8(CapTlvType::SupportedScheduledMode), schedule_value),
        ),
        (
            AppConfigTlvType::RframeConfig,
            rframe_value,
            bit_flag(cap_u8(CapTlvType::SupportedRframeConfig), rframe_value),
        ),
        (
            AppConfigTlvType::ChannelNumber,
            channel_value,
            channel_bit.is_some_and(|bit| (channel_mask & (1u8 << bit)) != 0),
        ),
    ];

    for (cfg_id, value, advertised) in checks {
        harness.send_control(
            handle,
            SessionSetAppConfigCmd {
                session_token: session_id,
                tlvs: vec![AppConfigTlv {
                    cfg_id,
                    v: vec![value],
                }],
            },
        );
        let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
        if advertised {
            assert_eq!(rsp.status, uci::Status::Ok, "{cfg_id:?}={value}");
            assert!(rsp.cfg_status.is_empty());
        } else {
            assert_eq!(rsp.status, uci::Status::InvalidParam, "{cfg_id:?}={value}");
            assert_eq!(
                rsp.cfg_status.first().map(|s| (s.cfg_id, s.status)),
                Some((cfg_id, uci::Status::InvalidParam))
            );
        }
    }
}
