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

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use hegel::TestCase;
use hegel::generators as gs;
use hegel::stateful::{Pool, machine, pool};
use pdl_runtime::Packet;
use pica::packets::uci::{
    self, AppConfigTlv, AppConfigTlvType, CapTlvType, ChannelNumber, ConfigParameter,
    ConfigParameterId, Controlee, Controlee_V2_0_16_Byte_Version, ControleeStatus,
    CoreDeviceResetCmd, CoreGetCapsInfoCmd, CoreGetCapsInfoRsp, CoreGetConfigCmd, CoreGetConfigRsp,
    CoreGetDeviceInfoCmd, CoreGetDeviceInfoRsp, CoreQueryTimeStampCmd, CoreQueryTimeStampRsp,
    CoreSetConfigCmd, CoreSetConfigRsp, CreditAvailability, DataTransferNtfStatusCode, DeviceRole,
    DeviceType, DtAnchorActingRole, DtAnchorRangingRound, GroupId, MacAddressMode, MultiNodeMode,
    MulticastUpdateStatus, RangingRoundUsage, ReasonCode, ResetConfig, SessionDataCreditNtf,
    SessionDeinitCmd, SessionDeinitRsp, SessionGetAppConfigCmd, SessionGetAppConfigRsp,
    SessionGetCountCmd, SessionGetRangingCountCmd, SessionGetRangingCountRsp, SessionGetStateCmd,
    SessionGetStateRsp, SessionInfoNtfConfig, SessionInitCmd, SessionInitRsp,
    SessionSetAppConfigCmd, SessionSetAppConfigRsp, SessionStartCmd, SessionStartRsp, SessionState,
    SessionStatusNtf, SessionStopCmd, SessionStopRsp, SessionType,
    SessionUpdateControllerMulticastListCmd,
    SessionUpdateControllerMulticastListCmd_2_0_16_Byte_Payload,
    SessionUpdateControllerMulticastListCmdPayload, SessionUpdateControllerMulticastListRsp,
    SessionUpdateDtAnchorRangingRoundsCmd, SessionUpdateDtAnchorRangingRoundsRsp,
    SessionUpdateDtTagRangingRoundsCmd, SessionUpdateDtTagRangingRoundsRsp, Status,
    SuspendRangingRounds, UpdateMulticastListAction,
};
use pica::{AlreadyExists, Handle, MacAddress, Pica, RangingMeasurement};

use crate::config::{
    PairwiseEstimator, SAMPLE_MEASUREMENT, TwrSessionSpec, dl_tdoa_tlvs, encode_data_snd_fragments,
    twr_spec_to_tlvs,
};
use crate::monitor::UciMonitor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionKind {
    Twr {
        is_controller: bool,
        session_type: SessionType,
        mac_mode: MacAddressMode,
        multi_node: MultiNodeMode,
        local_mac: MacAddress,
        controlees: [Option<MacAddress>; 8],
        controlee_len: usize,
        max_measurements: u16,
        peer_handle: Handle,
        peer_mac: MacAddress,
    },
    DlTdoaTag,
    CccOrAliro {
        is_initiator: bool,
        sts_index: u32,
        peer_handle: Option<Handle>,
        rounds: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DataExpectation {
    DeliverToPeer,
    BroadcastRejected,
    BestEffort,
}

#[derive(Clone)]
struct PendingDataTransfer {
    seq_num: u16,
    payload: Vec<u8>,
    src_mac: MacAddress,
    peer_handle: Handle,
    expectation: DataExpectation,
}

struct HostModel {
    pica: Pica,
    estimator: PairwiseEstimator,
    monitor: UciMonitor,
    now: Instant,
    devices: Pool<Handle>,
    anchors: Pool<(Handle, MacAddress)>,
    live_devices: BTreeSet<Handle>,
    active_anchors: BTreeMap<Handle, MacAddress>,
    seen_handles: BTreeSet<Handle>,
    sessions: BTreeMap<(Handle, u32), SessionKind>,
    suspended_sessions: BTreeSet<(Handle, u32)>,
    in_flight_data: BTreeMap<(Handle, u32), PendingDataTransfer>,
    last_timestamp: BTreeMap<Handle, u64>,
    next_mac_suffix: u16,
}

impl HostModel {
    fn new(tc: &TestCase) -> Self {
        let estimator = PairwiseEstimator::default();
        Self {
            pica: Pica::new(Box::new(estimator.clone())),
            estimator,
            monitor: UciMonitor::default(),
            now: Instant::now(),
            devices: pool(tc),
            anchors: pool(tc),
            live_devices: BTreeSet::new(),
            active_anchors: BTreeMap::new(),
            seen_handles: BTreeSet::new(),
            sessions: BTreeMap::new(),
            suspended_sessions: BTreeSet::new(),
            in_flight_data: BTreeMap::new(),
            last_timestamp: BTreeMap::new(),
            next_mac_suffix: 1,
        }
    }

    fn alloc_short_mac(&mut self) -> [u8; 2] {
        let id = self.next_mac_suffix;
        self.next_mac_suffix = self.next_mac_suffix.wrapping_add(1).max(1);
        id.to_le_bytes()
    }

    fn alloc_mac(&mut self, mode: MacAddressMode) -> MacAddress {
        let short = self.alloc_short_mac();
        match mode {
            MacAddressMode::Mode2 => {
                let [lo, hi] = short;
                MacAddress::Extended([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, lo, hi])
            }
            _ => MacAddress::Short(short),
        }
    }

    fn ensure_anchor(&mut self, mac: MacAddress) -> Handle {
        let existing = self
            .active_anchors
            .iter()
            .find_map(|(&h, &addr)| (addr == mac).then_some(h));

        match existing {
            Some(expected) => {
                assert_eq!(self.pica.create_anchor(mac), Err(AlreadyExists(expected)));
                expected
            }
            None => {
                let handle = self
                    .pica
                    .create_anchor(mac)
                    .expect("new anchor should succeed");
                assert!(
                    self.seen_handles.insert(handle),
                    "Handle {handle} was reused for anchor"
                );
                self.active_anchors.insert(handle, mac);
                self.anchors.add((handle, mac));
                handle
            }
        }
    }

    fn verify_core_info(&mut self, handle: Handle) {
        let info_pkts =
            self.monitor
                .send_control(&mut self.pica, handle, CoreGetDeviceInfoCmd {}, self.now);
        let info: CoreGetDeviceInfoRsp = UciMonitor::decode_response(&info_pkts, handle);
        assert_eq!(info.status, Status::Ok);
        assert_eq!(info.uci_version, 0x0002);
        assert_eq!(info.mac_version, 0x0002);
        assert_eq!(info.phy_version, 0x0002);

        let caps_pkts =
            self.monitor
                .send_control(&mut self.pica, handle, CoreGetCapsInfoCmd {}, self.now);
        let caps: CoreGetCapsInfoRsp = UciMonitor::decode_response(&caps_pkts, handle);
        assert_eq!(caps.status, Status::Ok);
        assert!(
            caps.tlvs
                .iter()
                .any(|t| t.t == CapTlvType::SupportedFiraPhyVersionRange && t.v.len() == 4)
        );

        let ts_pkts =
            self.monitor
                .send_control(&mut self.pica, handle, CoreQueryTimeStampCmd {}, self.now);
        let ts: CoreQueryTimeStampRsp = UciMonitor::decode_response(&ts_pkts, handle);
        assert_eq!(ts.status, Status::Ok);
        assert_eq!(ts.timeStamp, 0);
        self.last_timestamp.insert(handle, ts.timeStamp);
    }

    fn cleanup_device_sessions(&mut self, handle: Handle) {
        self.sessions.retain(|&(h, _), _| h != handle);
        self.suspended_sessions.retain(|&(h, _)| h != handle);
        self.in_flight_data.retain(|&(h, _), _| h != handle);
        self.last_timestamp.remove(&handle);
    }

    fn sync_session_presence(&mut self) {
        let monitor = &self.monitor;
        self.sessions
            .retain(|&(h, sid), _| monitor.has_session(h, sid));
        self.suspended_sessions
            .retain(|&(h, sid)| monitor.has_session(h, sid));
        self.in_flight_data.retain(|&(h, sid), _| {
            monitor
                .device(h)
                .and_then(|d| d.sessions.get(&sid))
                .is_some_and(|s| s.state == SessionState::SessionStateActive)
        });
    }

    fn probe_unconfigured_fira_session(&mut self, handle: Handle, session_id: u32) {
        let init_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionInitCmd {
                session_id,
                session_type: SessionType::FiraRangingSession,
            },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionInitRsp>(&init_pkts, handle).status,
            Status::Ok
        );
        let start_init = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionStartCmd { session_id },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionStartRsp>(&start_init, handle).status,
            Status::ErrorSessionNotConfigured
        );
        let stop_init = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionStopCmd { session_id },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionStopRsp>(&stop_init, handle).status,
            Status::Rejected
        );
        let missing_mandatory = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionSetAppConfigCmd {
                session_token: session_id,
                tlvs: vec![AppConfigTlv {
                    cfg_id: AppConfigTlvType::DeviceRole,
                    v: vec![DeviceRole::Initiator as u8],
                }],
            },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionSetAppConfigRsp>(&missing_mandatory, handle)
                .status,
            Status::Rejected
        );

        let local_mac = self.alloc_mac(MacAddressMode::Mode0);
        let dst_mac = self.alloc_mac(MacAddressMode::Mode0);
        let short_dur_tlvs = twr_spec_to_tlvs(&TwrSessionSpec {
            role: DeviceRole::Initiator,
            dev_type: DeviceType::Controller,
            mac_mode: MacAddressMode::Mode0,
            multi_node_mode: MultiNodeMode::OneToOne,
            ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
            channel: ChannelNumber::ChannelNumber9,
            local_mac,
            dst_macs: vec![dst_mac],
            duration_ms: 10,
            max_measurements: 0,
            block_stride: 0,
        });
        let cfg_ok = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionSetAppConfigCmd {
                session_token: session_id,
                tlvs: short_dur_tlvs,
            },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionSetAppConfigRsp>(&cfg_ok, handle).status,
            Status::Ok
        );
        let bad_start = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionStartCmd { session_id },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionStartRsp>(&bad_start, handle).status,
            Status::Ok
        );
        let err_ntf: SessionStatusNtf = UciMonitor::decode_response(&bad_start, handle);
        assert_eq!(err_ntf.session_state, SessionState::SessionStateIdle);
        assert_eq!(err_ntf.reason_code, ReasonCode::ErrorInvalidRangingDuration);
        let deinit_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionDeinitCmd {
                session_token: session_id,
            },
            self.now,
        );
        assert_eq!(
            UciMonitor::decode_response::<SessionDeinitRsp>(&deinit_pkts, handle).status,
            Status::Ok
        );
    }
}

#[hegel::state_machine]
impl HostModel {
    #[rule(weight = 1.5)]
    fn add_device(&mut self, tc: TestCase) {
        let handle = self.pica.add_device();
        assert!(
            self.seen_handles.insert(handle),
            "Handle {handle} was reused across devices/anchors"
        );
        self.live_devices.insert(handle);
        self.monitor.register_device(handle);
        let _ = self.monitor.observe_drain(&mut self.pica);

        if tc.draw(gs::booleans()) {
            let probe = self.monitor.send_control(
                &mut self.pica,
                handle,
                CoreGetDeviceInfoCmd {},
                self.now,
            );
            assert!(
                probe.iter().any(|(h, bytes)| *h == handle
                    && UciMonitor::contains_group_id(bytes, GroupId::Core))
            );
        }

        let reset_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            CoreDeviceResetCmd {
                reset_config: ResetConfig::UwbsReset,
            },
            self.now,
        );
        let reset_rsp: uci::CoreDeviceResetRsp = UciMonitor::decode_response(&reset_pkts, handle);
        assert_eq!(reset_rsp.status, Status::Ok);
        self.verify_core_info(handle);
        self.devices.add(handle);
    }

    #[rule(weight = 0.4)]
    fn reset_live_device(&mut self, tc: TestCase) {
        let handle = *tc.draw(self.devices.values_reusable());
        let pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            CoreDeviceResetCmd {
                reset_config: ResetConfig::UwbsReset,
            },
            self.now,
        );
        let rsp: uci::CoreDeviceResetRsp = UciMonitor::decode_response(&pkts, handle);
        assert_eq!(rsp.status, Status::Ok);
        self.cleanup_device_sessions(handle);
        self.verify_core_info(handle);
    }

    #[rule(weight = 0.4)]
    fn remove_device(&mut self, tc: TestCase) {
        let handle = tc.draw(self.devices.values_consumed());
        assert!(self.pica.remove_device(handle));
        assert!(!self.pica.remove_device(handle));
        self.live_devices.remove(&handle);
        self.monitor.remove_device(handle);
        self.cleanup_device_sessions(handle);
        let remaining = self.monitor.observe_drain(&mut self.pica);
        assert!(
            remaining.iter().all(|(pkt_h, _)| *pkt_h != handle),
            "removed device {handle} left queued outbound packets"
        );
    }

    #[rule]
    fn create_anchor(&mut self, tc: TestCase) {
        let b0 = tc.draw(gs::integers::<u8>().min_value(1).max_value(8)) | 0xF0;
        let b1 = tc.draw(gs::integers::<u8>().min_value(1).max_value(8));
        let _ = self.ensure_anchor(MacAddress::Short([b0, b1]));
    }

    #[rule(weight = 0.4)]
    fn destroy_anchor(&mut self, tc: TestCase) {
        let (handle, _) = tc.draw(self.anchors.values_consumed());
        assert!(self.pica.destroy_anchor(handle));
        assert!(!self.pica.destroy_anchor(handle));
        self.active_anchors.remove(&handle);
    }

    #[rule(weight = 2.0)]
    fn create_and_start_paired_twr_session(&mut self, tc: TestCase) {
        tc.assume(self.live_devices.len() >= 2);
        let controller = *tc.draw(self.devices.values_reusable());
        let other_devices: Vec<Handle> = self
            .live_devices
            .iter()
            .copied()
            .filter(|&h| h != controller)
            .collect();
        let controlee = tc.draw(gs::sampled_from(other_devices));
        let session_id = tc.draw(gs::integers::<u32>().min_value(1).max_value(4));
        tc.assume(
            !self.monitor.has_session(controller, session_id)
                && !self.monitor.has_session(controlee, session_id),
        );

        let session_type = tc.draw(gs::sampled_from(vec![
            SessionType::FiraRangingSession,
            SessionType::FiraRangingAndInBandDataSession,
            SessionType::FiraDataTransferSession,
        ]));
        let mac_mode = tc.draw(gs::sampled_from(vec![
            MacAddressMode::Mode0,
            MacAddressMode::Mode2,
        ]));
        let multi_node_mode = tc.draw(gs::sampled_from(vec![
            MultiNodeMode::OneToOne,
            MultiNodeMode::OneToMany,
        ]));
        let ranging_round_usage = tc.draw(gs::sampled_from(vec![
            RangingRoundUsage::SsTwrDeferredMode,
            RangingRoundUsage::DsTwrDeferredMode,
        ]));
        let channel = tc.draw(gs::sampled_from(vec![
            ChannelNumber::ChannelNumber5,
            ChannelNumber::ChannelNumber9,
        ]));
        let max_measurements = tc.draw(gs::sampled_from(vec![0u16, 1, 2]));
        let block_stride = tc.draw(gs::sampled_from(vec![0u8, 1]));
        let duration_ms = tc.draw(gs::sampled_from(vec![55u32, 100, 200]));
        let range = tc.draw(gs::integers::<u16>().min_value(1).max_value(2000));

        if tc.draw(gs::booleans()) {
            self.estimator.insert(
                controller,
                controlee,
                RangingMeasurement {
                    range,
                    azimuth: 15,
                    elevation: -6,
                },
            );
            self.estimator.insert(
                controlee,
                controller,
                RangingMeasurement {
                    range,
                    azimuth: -15,
                    elevation: 6,
                },
            );
        } else {
            self.estimator.remove(controller, controlee);
            self.estimator.remove(controlee, controller);
        }

        let controller_mac = self.alloc_mac(mac_mode);
        let controlee_mac = self.alloc_mac(mac_mode);

        for (dev, role, dev_type, local_mac, dst_mac) in [
            (
                controller,
                DeviceRole::Initiator,
                DeviceType::Controller,
                controller_mac,
                controlee_mac,
            ),
            (
                controlee,
                DeviceRole::Responder,
                DeviceType::Controlee,
                controlee_mac,
                controller_mac,
            ),
        ] {
            let init_pkts = self.monitor.send_control(
                &mut self.pica,
                dev,
                SessionInitCmd {
                    session_id,
                    session_type,
                },
                self.now,
            );
            let init_rsp: SessionInitRsp = UciMonitor::decode_response(&init_pkts, dev);
            assert_eq!(init_rsp.status, Status::Ok);

            let status_ntf_extra = (session_type != SessionType::FiraRangingSession
                && role == DeviceRole::Initiator)
                .then_some(AppConfigTlv {
                    cfg_id: AppConfigTlvType::SessionDataTransferStatusNtfConfig,
                    v: vec![uci::SessionDataTransferStatusNtfConfig::Enable as u8],
                });
            let tlvs: Vec<AppConfigTlv> = twr_spec_to_tlvs(&TwrSessionSpec {
                role,
                dev_type,
                mac_mode,
                multi_node_mode,
                ranging_round_usage,
                channel,
                local_mac,
                dst_macs: vec![dst_mac],
                duration_ms,
                max_measurements,
                block_stride,
            })
            .into_iter()
            .chain(status_ntf_extra)
            .collect();
            let cfg_pkts = self.monitor.send_control(
                &mut self.pica,
                dev,
                SessionSetAppConfigCmd {
                    session_token: session_id,
                    tlvs,
                },
                self.now,
            );
            let cfg_rsp: SessionSetAppConfigRsp = UciMonitor::decode_response(&cfg_pkts, dev);
            assert_eq!(cfg_rsp.status, Status::Ok);
            self.monitor
                .set_session_max_measurements(dev, session_id, max_measurements);

            let get_pkts = self.monitor.send_control(
                &mut self.pica,
                dev,
                SessionGetAppConfigCmd {
                    session_token: session_id,
                    app_cfg: vec![
                        AppConfigTlvType::ChannelNumber,
                        AppConfigTlvType::RangingDuration,
                    ],
                },
                self.now,
            );
            let get_rsp: SessionGetAppConfigRsp = UciMonitor::decode_response(&get_pkts, dev);
            assert_eq!(get_rsp.status, Status::Ok);
            assert_eq!(
                get_rsp.tlvs,
                vec![
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::ChannelNumber,
                        v: vec![channel as u8],
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::RangingDuration,
                        v: duration_ms.to_le_bytes().to_vec(),
                    },
                ]
            );
        }

        for dev in [controlee, controller] {
            let start_pkts = self.monitor.send_control(
                &mut self.pica,
                dev,
                SessionStartCmd { session_id },
                self.now,
            );
            let start_rsp: SessionStartRsp = UciMonitor::decode_response(&start_pkts, dev);
            assert_eq!(start_rsp.status, Status::Ok);
        }

        let mut controlees = [None; 8];
        if let Some(slot) = controlees.first_mut() {
            *slot = Some(controlee_mac);
        }
        self.sessions.insert(
            (controller, session_id),
            SessionKind::Twr {
                is_controller: true,
                session_type,
                mac_mode,
                multi_node: multi_node_mode,
                local_mac: controller_mac,
                controlees,
                controlee_len: 1,
                max_measurements,
                peer_handle: controlee,
                peer_mac: controlee_mac,
            },
        );
        let mut peer_list = [None; 8];
        if let Some(slot) = peer_list.first_mut() {
            *slot = Some(controller_mac);
        }
        self.sessions.insert(
            (controlee, session_id),
            SessionKind::Twr {
                is_controller: false,
                session_type,
                mac_mode,
                multi_node: multi_node_mode,
                local_mac: controlee_mac,
                controlees: peer_list,
                controlee_len: 1,
                max_measurements,
                peer_handle: controller,
                peer_mac: controller_mac,
            },
        );
    }

    #[rule(weight = 0.8)]
    fn send_in_band_data(&mut self, tc: TestCase) {
        self.sync_session_presence();
        let candidates: Vec<((Handle, u32), SessionKind)> = self
            .sessions
            .iter()
            .filter_map(|(&key, &kind)| {
                let SessionKind::Twr { .. } = kind else {
                    return None;
                };
                let is_active = self
                    .monitor
                    .device(key.0)
                    .and_then(|d| d.sessions.get(&key.1))
                    .is_some_and(|s| s.state == SessionState::SessionStateActive);
                (is_active && !self.in_flight_data.contains_key(&key)).then_some((key, kind))
            })
            .collect();
        tc.assume(!candidates.is_empty());

        let ((handle, session_id), kind) = tc.draw(gs::sampled_from(candidates));
        let SessionKind::Twr {
            is_controller,
            session_type,
            mac_mode,
            multi_node,
            local_mac,
            controlees,
            controlee_len,
            peer_handle,
            peer_mac,
            ..
        } = kind
        else {
            return;
        };

        let use_broadcast = tc.draw(gs::booleans());
        let dst_mac = if use_broadcast {
            match mac_mode {
                MacAddressMode::Mode2 => MacAddress::Extended([0xFF; 8]),
                _ => MacAddress::Short([0xFF, 0xFF]),
            }
        } else {
            controlees
                .get(..controlee_len)
                .and_then(|slice| slice.first())
                .and_then(|m| *m)
                .unwrap_or(MacAddress::Short([0x01, 0x02]))
        };
        let seq_num = tc.draw(gs::integers::<u16>());
        let payload_len = tc.draw(gs::integers::<usize>().min_value(1).max_value(1200));
        let seed = tc.draw(gs::integers::<u8>());
        let payload: Vec<u8> = (0..payload_len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect();
        let fragments =
            encode_data_snd_fragments(session_id, u64::from(dst_mac), seq_num, payload.clone());

        let supports_data = matches!(
            session_type,
            SessionType::FiraRangingAndInBandDataSession | SessionType::FiraDataTransferSession
        );
        if !supports_data {
            if let Some(first_frag) = fragments.first() {
                self.pica.handle_packet(handle, first_frag, self.now);
                let drained = self.monitor.observe_drain(&mut self.pica);
                let status_ntf: uci::SessionDataTransferStatusNtf =
                    UciMonitor::decode_response(&drained, handle);
                assert_eq!(
                    status_ntf.status,
                    DataTransferNtfStatusCode::UciDataTransferStatusSessionTypeNotSupported
                );
            }
            return;
        }

        for (idx, pkt) in fragments.iter().enumerate() {
            let is_last = idx + 1 == fragments.len();
            self.pica.handle_packet(handle, pkt, self.now);
            let drained = self.monitor.observe_drain(&mut self.pica);
            let credit: SessionDataCreditNtf = UciMonitor::decode_response(&drained, handle);
            assert_eq!(credit.session_token, session_id);
            assert_eq!(
                credit.credit_availability,
                if is_last {
                    CreditAvailability::CreditNotAvailable
                } else {
                    CreditAvailability::CreditAvailable
                }
            );
        }

        let broadcast_allowed = is_controller && multi_node == MultiNodeMode::OneToMany;
        let peer_listed = controlees
            .get(..controlee_len)
            .unwrap_or(&[])
            .iter()
            .flatten()
            .any(|&m| m == peer_mac);
        let peer_ready = self
            .monitor
            .device(peer_handle)
            .and_then(|d| d.sessions.get(&session_id))
            .is_some_and(|s| s.state == SessionState::SessionStateActive)
            && matches!(
                self.sessions.get(&(peer_handle, session_id)),
                Some(SessionKind::Twr {
                    is_controller: peer_is_controller,
                    peer_handle: back_peer,
                    ..
                }) if *peer_is_controller != is_controller && *back_peer == handle
            );
        let expectation = if use_broadcast && !broadcast_allowed {
            DataExpectation::BroadcastRejected
        } else if peer_ready
            && (if use_broadcast {
                peer_listed
            } else {
                dst_mac == peer_mac
            })
        {
            DataExpectation::DeliverToPeer
        } else {
            DataExpectation::BestEffort
        };
        self.in_flight_data.insert(
            (handle, session_id),
            PendingDataTransfer {
                seq_num,
                payload,
                src_mac: local_mac,
                peer_handle,
                expectation,
            },
        );
    }

    #[rule]
    fn update_multicast_list(&mut self, tc: TestCase) {
        let candidates: Vec<(Handle, u32)> = self
            .sessions
            .iter()
            .filter_map(|(&(h, sid), kind)| match kind {
                SessionKind::Twr {
                    is_controller: true,
                    multi_node: MultiNodeMode::OneToMany,
                    ..
                } if self.monitor.has_session(h, sid) => Some((h, sid)),
                _ => None,
            })
            .collect();
        tc.assume(!candidates.is_empty());
        let (handle, session_id) = tc.draw(gs::sampled_from(candidates));
        let action = tc.draw(gs::sampled_from(vec![
            UpdateMulticastListAction::AddControlee,
            UpdateMulticastListAction::RemoveControlee,
        ]));
        let batch_len = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));

        let Some(SessionKind::Twr {
            mac_mode,
            mut controlees,
            mut controlee_len,
            ..
        }) = self.sessions.get(&(handle, session_id)).copied()
        else {
            return;
        };

        let is_active = self
            .monitor
            .device(handle)
            .and_then(|d| d.sessions.get(&session_id))
            .is_some_and(|s| s.state == SessionState::SessionStateActive);

        let batch: Vec<[u8; 2]> = (0..batch_len)
            .map(|_| {
                if mac_mode == MacAddressMode::Mode0 && controlee_len > 0 && tc.draw(gs::booleans())
                {
                    let existing: Vec<[u8; 2]> = controlees
                        .get(..controlee_len)
                        .unwrap_or(&[])
                        .iter()
                        .flatten()
                        .filter_map(|&mac| match mac {
                            MacAddress::Short(bytes) => Some(bytes),
                            MacAddress::Extended(_) => None,
                        })
                        .collect();
                    match existing.as_slice() {
                        [only] => *only,
                        [] => self.alloc_short_mac(),
                        _ => tc.draw(gs::sampled_from(existing)),
                    }
                } else {
                    self.alloc_short_mac()
                }
            })
            .collect();

        let payload = SessionUpdateControllerMulticastListCmdPayload {
            controlees: batch
                .iter()
                .map(|&short_address| Controlee {
                    short_address,
                    subsession_id: 0,
                })
                .collect(),
        }
        .encode_to_vec()
        .expect("encode multicast payload");
        let pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionUpdateControllerMulticastListCmd {
                session_token: session_id,
                action,
                payload,
            },
            self.now,
        );
        let rsp: SessionUpdateControllerMulticastListRsp =
            UciMonitor::decode_response(&pkts, handle);

        if mac_mode != MacAddressMode::Mode0 {
            assert_eq!(rsp.status, Status::Rejected);
            assert!(rsp.controlee_status.is_empty());
            return;
        }

        if action == UpdateMulticastListAction::AddControlee
            && !batch.is_empty()
            && controlee_len >= 8
        {
            assert_eq!(rsp.status, Status::ErrorMulticastListFull);
            assert!(rsp.controlee_status.is_empty());
            return;
        }

        let mut expected_status = Status::Ok;
        let mut active_removed_ntf = Vec::new();
        let expected_rsp: Vec<ControleeStatus> = batch
            .iter()
            .map(|&short_bytes| {
                let mac = MacAddress::Short(short_bytes);
                let present = controlees
                    .get(..controlee_len)
                    .unwrap_or(&[])
                    .iter()
                    .flatten()
                    .any(|&m| m == mac);
                let status = match action {
                    UpdateMulticastListAction::AddControlee => {
                        if present {
                            expected_status = Status::Failed;
                            MulticastUpdateStatus::ErrorAddressAlreadyPresent
                        } else if controlee_len >= 8 {
                            expected_status = Status::Failed;
                            MulticastUpdateStatus::ErrorMulticastListFull
                        } else {
                            if let Some(slot) = controlees.get_mut(controlee_len) {
                                *slot = Some(mac);
                                controlee_len += 1;
                            }
                            MulticastUpdateStatus::OkMulticastListUpdate
                        }
                    }
                    other => {
                        assert_eq!(other, UpdateMulticastListAction::RemoveControlee);
                        if !present {
                            expected_status = Status::Failed;
                            MulticastUpdateStatus::ErrorAddressNotFound
                        } else {
                            let mut kept = [None; 8];
                            let mut new_len = 0usize;
                            for &item in controlees.get(..controlee_len).unwrap_or(&[]) {
                                if item.is_some_and(|m| m != mac)
                                    && let Some(slot) = kept.get_mut(new_len)
                                {
                                    *slot = item;
                                    new_len += 1;
                                }
                            }
                            controlees = kept;
                            controlee_len = new_len;
                            if is_active {
                                active_removed_ntf.push(ControleeStatus {
                                    mac_address: short_bytes,
                                    status: MulticastUpdateStatus::OkMulticastListUpdate,
                                });
                            }
                            MulticastUpdateStatus::OkMulticastListUpdate
                        }
                    }
                };
                ControleeStatus {
                    mac_address: short_bytes,
                    status,
                }
            })
            .collect();

        assert_eq!(rsp.status, expected_status);
        if expected_status == Status::Ok {
            assert!(rsp.controlee_status.is_empty());
        } else {
            assert_eq!(rsp.controlee_status, expected_rsp);
        }

        if !active_removed_ntf.is_empty() {
            let ntf = pkts
                .iter()
                .filter_map(|(h, bytes)| {
                    (*h == handle)
                        .then(|| UciMonitor::decode_multicast_ntf(bytes))
                        .flatten()
                })
                .next()
                .expect("expected multicast NTF when removing active controlee");
            assert_eq!(ntf.session_token, session_id);
            assert_eq!(ntf.controlee_status, active_removed_ntf);
        }

        if let Some(SessionKind::Twr {
            controlees: saved_list,
            controlee_len: saved_len,
            ..
        }) = self.sessions.get_mut(&(handle, session_id))
        {
            *saved_list = controlees;
            *saved_len = controlee_len;
        }
        self.sync_session_presence();
    }

    #[rule]
    fn start_dl_tdoa_tag_session(&mut self, tc: TestCase) {
        let handle = *tc.draw(self.devices.values_reusable());
        let session_id = tc.draw(gs::integers::<u32>().min_value(10).max_value(12));
        tc.assume(!self.monitor.has_session(handle, session_id));

        let anchor_mac = self.alloc_mac(MacAddressMode::Mode0);
        let anchor_handle = self.ensure_anchor(anchor_mac);
        self.estimator
            .insert(handle, anchor_handle, SAMPLE_MEASUREMENT);

        let init_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionInitCmd {
                session_id,
                session_type: SessionType::FiraRangingSession,
            },
            self.now,
        );
        let init_rsp: SessionInitRsp = UciMonitor::decode_response(&init_pkts, handle);
        assert_eq!(init_rsp.status, Status::Ok);

        let tag_mac = self.alloc_mac(MacAddressMode::Mode0);
        let cfg_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionSetAppConfigCmd {
                session_token: session_id,
                tlvs: dl_tdoa_tlvs(
                    DeviceRole::DtTag,
                    MacAddressMode::Mode0,
                    ChannelNumber::ChannelNumber9,
                    tag_mac,
                    100,
                    1,
                    0,
                ),
            },
            self.now,
        );
        let cfg_rsp: SessionSetAppConfigRsp = UciMonitor::decode_response(&cfg_pkts, handle);
        assert_eq!(cfg_rsp.status, Status::Ok);
        self.monitor
            .set_session_max_measurements(handle, session_id, 1);

        let rounds_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionUpdateDtTagRangingRoundsCmd {
                session_token: session_id,
                ranging_round_indexes: vec![0, 1],
            },
            self.now,
        );
        let rounds_rsp: SessionUpdateDtTagRangingRoundsRsp =
            UciMonitor::decode_response(&rounds_pkts, handle);
        assert_eq!(rounds_rsp.status, Status::Ok);

        let start_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            SessionStartCmd { session_id },
            self.now,
        );
        let start_rsp: SessionStartRsp = UciMonitor::decode_response(&start_pkts, handle);
        assert_eq!(start_rsp.status, Status::Ok);

        self.sessions
            .insert((handle, session_id), SessionKind::DlTdoaTag);
    }

    #[rule(weight = 0.6)]
    fn ccc_aliro_or_dt_anchor_lifecycle(&mut self, tc: TestCase) {
        let handle = *tc.draw(self.devices.values_reusable());
        let session_id = tc.draw(gs::integers::<u32>().min_value(20).max_value(24));
        tc.assume(!self.monitor.has_session(handle, session_id));

        if tc.draw(gs::booleans()) {
            let session_type =
                tc.draw(gs::sampled_from(vec![SessionType::Ccc, SessionType::Aliro]));
            let init_time_us = tc.draw(gs::integers::<u64>().min_value(1).max_value(50_000));
            let sts_index = tc.draw(gs::integers::<u32>().min_value(1).max_value(1_000));
            let common_tlvs = vec![
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::MultiNodeMode,
                    v: vec![MultiNodeMode::OneToMany as u8],
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::SessionInfoNtfConfig,
                    v: vec![SessionInfoNtfConfig::Enable as u8],
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::StsIndex,
                    v: sts_index.to_le_bytes().to_vec(),
                },
                AppConfigTlv {
                    cfg_id: AppConfigTlvType::UwbInitiationTime,
                    v: init_time_us.to_le_bytes().to_vec(),
                },
            ];

            let init_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionInitCmd {
                    session_id,
                    session_type,
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionInitRsp>(&init_pkts, handle).status,
                Status::Ok
            );
            let mut init_tlvs = vec![AppConfigTlv {
                cfg_id: AppConfigTlvType::DeviceRole,
                v: vec![DeviceRole::Initiator as u8],
            }];
            init_tlvs.extend(common_tlvs.clone());
            let cfg_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionSetAppConfigCmd {
                    session_token: session_id,
                    tlvs: init_tlvs,
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionSetAppConfigRsp>(&cfg_pkts, handle).status,
                Status::Ok
            );
            let get_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionGetAppConfigCmd {
                    session_token: session_id,
                    app_cfg: vec![
                        AppConfigTlvType::CccUwbTime0,
                        AppConfigTlvType::CccLastIndexUsed,
                    ],
                },
                self.now,
            );
            let get_rsp: SessionGetAppConfigRsp = UciMonitor::decode_response(&get_pkts, handle);
            assert_eq!(get_rsp.status, Status::Ok);
            assert_eq!(get_rsp.tlvs.len(), 2);
            assert_eq!(
                get_rsp.tlvs.first().map(|t| (t.cfg_id, t.v.as_slice())),
                Some((
                    AppConfigTlvType::CccUwbTime0,
                    init_time_us.to_le_bytes().as_slice()
                ))
            );
            assert_eq!(
                get_rsp.tlvs.get(1).map(|t| (t.cfg_id, t.v.as_slice())),
                Some((
                    AppConfigTlvType::CccLastIndexUsed,
                    0u32.to_le_bytes().as_slice()
                ))
            );

            let start_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionStartCmd { session_id },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionStartRsp>(&start_pkts, handle).status,
                Status::Ok
            );

            let peer_candidates: Vec<Handle> = self
                .live_devices
                .iter()
                .copied()
                .filter(|&h| h != handle && !self.monitor.has_session(h, session_id))
                .collect();
            let paired_peer = if !peer_candidates.is_empty() {
                let peer = tc.draw(gs::sampled_from(peer_candidates));
                self.estimator.insert(handle, peer, SAMPLE_MEASUREMENT);
                self.estimator.insert(peer, handle, SAMPLE_MEASUREMENT);
                let p_init = self.monitor.send_control(
                    &mut self.pica,
                    peer,
                    SessionInitCmd {
                        session_id,
                        session_type,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionInitRsp>(&p_init, peer).status,
                    Status::Ok
                );
                let mut resp_tlvs = vec![
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::DeviceRole,
                        v: vec![DeviceRole::Responder as u8],
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::ResponderSlotIndex,
                        v: vec![1],
                    },
                ];
                resp_tlvs.extend(common_tlvs);
                let p_cfg = self.monitor.send_control(
                    &mut self.pica,
                    peer,
                    SessionSetAppConfigCmd {
                        session_token: session_id,
                        tlvs: resp_tlvs,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionSetAppConfigRsp>(&p_cfg, peer).status,
                    Status::Ok
                );
                let p_start = self.monitor.send_control(
                    &mut self.pica,
                    peer,
                    SessionStartCmd { session_id },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionStartRsp>(&p_start, peer).status,
                    Status::Ok
                );
                self.sessions.insert(
                    (peer, session_id),
                    SessionKind::CccOrAliro {
                        is_initiator: false,
                        sts_index,
                        peer_handle: Some(handle),
                        rounds: 0,
                    },
                );
                Some(peer)
            } else {
                None
            };
            self.sessions.insert(
                (handle, session_id),
                SessionKind::CccOrAliro {
                    is_initiator: true,
                    sts_index,
                    peer_handle: paired_peer,
                    rounds: 0,
                },
            );
        } else {
            let init_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionInitCmd {
                    session_id,
                    session_type: SessionType::FiraRangingSession,
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionInitRsp>(&init_pkts, handle).status,
                Status::Ok
            );
            let anchor_mac = self.alloc_mac(MacAddressMode::Mode0);
            let tlvs: Vec<AppConfigTlv> = dl_tdoa_tlvs(
                DeviceRole::DtAnchor,
                MacAddressMode::Mode0,
                ChannelNumber::ChannelNumber9,
                anchor_mac,
                100,
                0,
                0,
            )
            .into_iter()
            .chain([AppConfigTlv {
                cfg_id: AppConfigTlvType::DlTdoaRangingMethod,
                v: vec![uci::DlTdoaRangingMethod::DsTwr as u8],
            }])
            .collect();
            let cfg_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionSetAppConfigCmd {
                    session_token: session_id,
                    tlvs,
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionSetAppConfigRsp>(&cfg_pkts, handle).status,
                Status::Ok
            );
            let unconfigured_start = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionStartCmd { session_id },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionStartRsp>(&unconfigured_start, handle).status,
                Status::Ok
            );
            let start_err = unconfigured_start
                .iter()
                .filter_map(|(h, bytes)| {
                    (*h == handle)
                        .then(|| SessionStatusNtf::decode_full(bytes).ok())
                        .flatten()
                })
                .next()
                .expect("expected SessionStatusNtf on DT-Anchor start without rounds");
            assert_eq!(start_err.session_state, SessionState::SessionStateIdle);
            assert_eq!(
                start_err.reason_code,
                ReasonCode::ErrorDtAnchorRangingRoundsNotConfigured
            );

            let empty_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionUpdateDtAnchorRangingRoundsCmd {
                    session_token: session_id,
                    ranging_rounds: vec![],
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionUpdateDtAnchorRangingRoundsRsp>(
                    &empty_pkts,
                    handle
                )
                .status,
                Status::InvalidParam
            );
            let overflow_rounds: Vec<DtAnchorRangingRound> = (0u8..17)
                .map(|round_index| DtAnchorRangingRound {
                    round_index,
                    role: DtAnchorActingRole::Initiator,
                })
                .collect();
            let overflow_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionUpdateDtAnchorRangingRoundsCmd {
                    session_token: session_id,
                    ranging_rounds: overflow_rounds,
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionUpdateDtAnchorRangingRoundsRsp>(
                    &overflow_pkts,
                    handle
                )
                .status,
                Status::ErrorNumberOfActiveRangingRoundsExceeded
            );
            let valid_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionUpdateDtAnchorRangingRoundsCmd {
                    session_token: session_id,
                    ranging_rounds: vec![DtAnchorRangingRound {
                        round_index: 0,
                        role: DtAnchorActingRole::Initiator,
                    }],
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionUpdateDtAnchorRangingRoundsRsp>(
                    &valid_pkts,
                    handle
                )
                .status,
                Status::Ok
            );
            let deinit_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionDeinitCmd {
                    session_token: session_id,
                },
                self.now,
            );
            assert_eq!(
                UciMonitor::decode_response::<SessionDeinitRsp>(&deinit_pkts, handle).status,
                Status::Ok
            );
        }
    }

    #[rule]
    fn reconfigure_or_query(&mut self, tc: TestCase) {
        let handle = *tc.draw(self.devices.values_reusable());
        let active_ids = self.monitor.active_session_ids(handle);
        if !active_ids.is_empty() {
            let session_id = tc.draw(gs::sampled_from(active_ids));
            match tc.draw(gs::integers::<u8>().max_value(2)) {
                0 => {
                    let stride = tc.draw(gs::integers::<u8>().min_value(0).max_value(2));
                    let pkts = self.monitor.send_control(
                        &mut self.pica,
                        handle,
                        SessionSetAppConfigCmd {
                            session_token: session_id,
                            tlvs: vec![AppConfigTlv {
                                cfg_id: AppConfigTlvType::BlockStrideLength,
                                v: vec![stride],
                            }],
                        },
                        self.now,
                    );
                    let rsp: SessionSetAppConfigRsp = UciMonitor::decode_response(&pkts, handle);
                    assert_eq!(rsp.status, Status::Ok);
                }
                1 => {
                    let next_suspend = !self.suspended_sessions.contains(&(handle, session_id));
                    let suspend_val = if next_suspend {
                        SuspendRangingRounds::Enable
                    } else {
                        SuspendRangingRounds::Disable
                    };
                    let pkts = self.monitor.send_control(
                        &mut self.pica,
                        handle,
                        SessionSetAppConfigCmd {
                            session_token: session_id,
                            tlvs: vec![AppConfigTlv {
                                cfg_id: AppConfigTlvType::SuspendRangingRounds,
                                v: vec![suspend_val as u8],
                            }],
                        },
                        self.now,
                    );
                    let rsp: SessionSetAppConfigRsp = UciMonitor::decode_response(&pkts, handle);
                    assert_eq!(rsp.status, Status::Ok);
                    if next_suspend {
                        self.suspended_sessions.insert((handle, session_id));
                    } else {
                        self.suspended_sessions.remove(&(handle, session_id));
                    }
                }
                _ => {
                    // AoaResultReq is immutable while ACTIVE.
                    let pkts = self.monitor.send_control(
                        &mut self.pica,
                        handle,
                        SessionSetAppConfigCmd {
                            session_token: session_id,
                            tlvs: vec![AppConfigTlv {
                                cfg_id: AppConfigTlvType::AoaResultReq,
                                v: vec![uci::AoaResultReq::AoaDisabled as u8],
                            }],
                        },
                        self.now,
                    );
                    let rsp: SessionSetAppConfigRsp = UciMonitor::decode_response(&pkts, handle);
                    assert_eq!(rsp.status, Status::ErrorSessionActive);
                }
            }
            // CoreSetConfig is rejected while device is ACTIVE.
            let core_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                CoreSetConfigCmd {
                    parameters: vec![ConfigParameter {
                        id: ConfigParameterId::LowPowerMode,
                        value: vec![0],
                    }],
                },
                self.now,
            );
            let core_rsp: CoreSetConfigRsp = UciMonitor::decode_response(&core_pkts, handle);
            assert_eq!(core_rsp.status, Status::Rejected);
        } else {
            let low_power = tc.draw(gs::integers::<u8>().min_value(0).max_value(1));
            let use_default_reset = tc.draw(gs::booleans());
            let include_readonly = tc.draw(gs::booleans());
            let mut parameters = vec![ConfigParameter {
                id: ConfigParameterId::LowPowerMode,
                value: if use_default_reset {
                    vec![]
                } else {
                    vec![low_power]
                },
            }];
            if include_readonly {
                parameters.push(ConfigParameter {
                    id: ConfigParameterId::DeviceState,
                    value: vec![0],
                });
            }
            let core_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                CoreSetConfigCmd { parameters },
                self.now,
            );
            let core_rsp: CoreSetConfigRsp = UciMonitor::decode_response(&core_pkts, handle);
            if include_readonly {
                assert_eq!(core_rsp.status, Status::InvalidParam);
                assert_eq!(core_rsp.parameters.len(), 1);
                assert_eq!(
                    core_rsp.parameters.first().map(|p| (p.id, p.status)),
                    Some((ConfigParameterId::DeviceState, Status::ReadOnly))
                );
            } else {
                assert_eq!(core_rsp.status, Status::Ok);
                assert!(core_rsp.parameters.is_empty());
            }

            let expected_low_power = if use_default_reset { 1 } else { low_power };
            let get_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                CoreGetConfigCmd {
                    parameter_ids: vec![ConfigParameterId::LowPowerMode],
                },
                self.now,
            );
            let get_rsp: CoreGetConfigRsp = UciMonitor::decode_response(&get_pkts, handle);
            assert_eq!(get_rsp.status, Status::Ok);
            assert_eq!(
                get_rsp.parameters.first().map(|p| p.value.as_slice()),
                Some([expected_low_power].as_slice())
            );

            let rfu_core_id = ConfigParameterId::try_from(0x7F).expect("RFU config parameter id");
            let bad_get = self.monitor.send_control(
                &mut self.pica,
                handle,
                CoreGetConfigCmd {
                    parameter_ids: vec![rfu_core_id],
                },
                self.now,
            );
            let bad_rsp: CoreGetConfigRsp = UciMonitor::decode_response(&bad_get, handle);
            assert_eq!(bad_rsp.status, Status::InvalidParam);
        }
    }

    #[rule]
    fn stop_or_deinit_session(&mut self, tc: TestCase) {
        self.sync_session_presence();
        let keys: Vec<(Handle, u32)> = self.sessions.keys().copied().collect();
        tc.assume(!keys.is_empty());
        let (handle, session_id) = tc.draw(gs::sampled_from(keys));
        let is_active = self
            .monitor
            .device(handle)
            .and_then(|d| d.sessions.get(&session_id))
            .is_some_and(|s| s.state == SessionState::SessionStateActive);

        if is_active && tc.draw(gs::booleans()) {
            let pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionStopCmd { session_id },
                self.now,
            );
            let rsp: SessionStopRsp = UciMonitor::decode_response(&pkts, handle);
            assert_eq!(rsp.status, Status::Ok);
        } else if !is_active && tc.draw(gs::booleans()) {
            let pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionStartCmd { session_id },
                self.now,
            );
            let rsp: SessionStartRsp = UciMonitor::decode_response(&pkts, handle);
            assert_eq!(rsp.status, Status::Ok);
        } else {
            let pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionDeinitCmd {
                    session_token: session_id,
                },
                self.now,
            );
            let rsp: SessionDeinitRsp = UciMonitor::decode_response(&pkts, handle);
            assert_eq!(rsp.status, Status::Ok);
            self.sessions.remove(&(handle, session_id));
        }
        self.sync_session_presence();
    }

    #[rule(weight = 0.9)]
    fn negative_lifecycle_and_config_probe(&mut self, tc: TestCase) {
        let handle = *tc.draw(self.devices.values_reusable());
        let missing_id = 0xDEAD_BEEF;
        match tc.draw(gs::integers::<u8>().min_value(0).max_value(10)) {
            0 => {
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionStartCmd {
                        session_id: missing_id,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionStartRsp>(&pkts, handle).status,
                    Status::ErrorSessionNotExist
                );
            }
            1 => {
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionStopCmd {
                        session_id: missing_id,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionStopRsp>(&pkts, handle).status,
                    Status::ErrorSessionNotExist
                );
            }
            2 => {
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionGetStateCmd {
                        session_token: missing_id,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionGetStateRsp>(&pkts, handle).status,
                    Status::ErrorSessionNotExist
                );
            }
            3 => {
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionUpdateDtTagRangingRoundsCmd {
                        session_token: missing_id,
                        ranging_round_indexes: vec![0],
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionUpdateDtTagRangingRoundsRsp>(
                        &pkts, handle
                    )
                    .status,
                    Status::ErrorSessionNotExist
                );
            }
            4 => {
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionUpdateDtAnchorRangingRoundsCmd {
                        session_token: missing_id,
                        ranging_rounds: vec![DtAnchorRangingRound {
                            round_index: 0,
                            role: DtAnchorActingRole::Initiator,
                        }],
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionUpdateDtAnchorRangingRoundsRsp>(
                        &pkts, handle
                    )
                    .status,
                    Status::ErrorSessionNotExist
                );
            }
            5 => {
                let dev_sessions: Vec<u32> = self
                    .monitor
                    .device(handle)
                    .map(|d| d.sessions.keys().copied().collect())
                    .unwrap_or_default();
                tc.assume(!dev_sessions.is_empty());
                let dup_id = tc.draw(gs::sampled_from(dev_sessions));
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionInitCmd {
                        session_id: dup_id,
                        session_type: SessionType::FiraRangingSession,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionInitRsp>(&pkts, handle).status,
                    Status::ErrorSessionDuplicate
                );
            }
            6 => {
                let temp_id = 0x7000_0001;
                tc.assume(!self.monitor.has_session(handle, temp_id));
                let init_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionInitCmd {
                        session_id: temp_id,
                        session_type: SessionType::DeviceTestMode,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionInitRsp>(&init_pkts, handle).status,
                    Status::Ok
                );
                let cfg_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionSetAppConfigCmd {
                        session_token: temp_id,
                        tlvs: vec![],
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionSetAppConfigRsp>(&cfg_pkts, handle).status,
                    Status::Rejected
                );
                let deinit_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionDeinitCmd {
                        session_token: temp_id,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionDeinitRsp>(&deinit_pkts, handle).status,
                    Status::Ok
                );
            }
            7 => {
                let set_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionSetAppConfigCmd {
                        session_token: missing_id,
                        tlvs: vec![],
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionSetAppConfigRsp>(&set_pkts, handle).status,
                    Status::ErrorSessionNotExist
                );
                let get_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionGetAppConfigCmd {
                        session_token: missing_id,
                        app_cfg: vec![],
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionGetAppConfigRsp>(&get_pkts, handle).status,
                    Status::ErrorSessionNotExist
                );
                let cnt_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionGetRangingCountCmd {
                        session_id: missing_id,
                    },
                    self.now,
                );
                assert_eq!(
                    UciMonitor::decode_response::<SessionGetRangingCountRsp>(&cnt_pkts, handle)
                        .status,
                    Status::ErrorSessionNotExist
                );
            }
            8 => {
                let dev_sessions: Vec<u32> = self
                    .monitor
                    .device(handle)
                    .map(|d| d.sessions.keys().copied().collect())
                    .unwrap_or_default();
                tc.assume(!dev_sessions.is_empty());
                let sid = tc.draw(gs::sampled_from(dev_sessions));
                let all_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionGetAppConfigCmd {
                        session_token: sid,
                        app_cfg: vec![],
                    },
                    self.now,
                );
                let all_rsp: SessionGetAppConfigRsp =
                    UciMonitor::decode_response(&all_pkts, handle);
                assert_eq!(all_rsp.status, Status::Ok);
                assert!(
                    all_rsp
                        .tlvs
                        .iter()
                        .any(|t| t.cfg_id == AppConfigTlvType::DeviceRole)
                );

                let rfu_app_id = AppConfigTlvType::try_from(0x7F).expect("RFU app config id");
                let bad_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionGetAppConfigCmd {
                        session_token: sid,
                        app_cfg: vec![rfu_app_id],
                    },
                    self.now,
                );
                let bad_rsp: SessionGetAppConfigRsp =
                    UciMonitor::decode_response(&bad_pkts, handle);
                assert_eq!(bad_rsp.status, Status::InvalidParam);
                assert_eq!(
                    bad_rsp.tlvs.first().map(|t| (t.cfg_id, t.v.len())),
                    Some((rfu_app_id, 0))
                );
            }
            9 => {
                let o2m_controllers: Vec<(Handle, u32)> = self
                    .sessions
                    .iter()
                    .filter_map(|(&(h, sid), kind)| match kind {
                        SessionKind::Twr {
                            is_controller: true,
                            multi_node: MultiNodeMode::OneToMany,
                            mac_mode: MacAddressMode::Mode0,
                            ..
                        } if self.monitor.has_session(h, sid) => Some((h, sid)),
                        _ => None,
                    })
                    .collect();
                tc.assume(!o2m_controllers.is_empty());
                let (ctrl_h, sid) = tc.draw(gs::sampled_from(o2m_controllers));
                let short_address = self.alloc_short_mac();
                let payload = SessionUpdateControllerMulticastListCmd_2_0_16_Byte_Payload {
                    controlees: vec![Controlee_V2_0_16_Byte_Version {
                        short_address,
                        subsession_id: 1,
                        subsession_key: [0x5A; 16],
                    }],
                }
                .encode_to_vec()
                .expect("encode 16B sub-session key payload");
                let pkts = self.monitor.send_control(
                    &mut self.pica,
                    ctrl_h,
                    SessionUpdateControllerMulticastListCmd {
                        session_token: sid,
                        action: UpdateMulticastListAction::AddControleeWithShortSubSessionKey,
                        payload,
                    },
                    self.now,
                );
                let rsp: SessionUpdateControllerMulticastListRsp =
                    UciMonitor::decode_response(&pkts, ctrl_h);
                assert_eq!(rsp.status, Status::Failed);
                let expected_status = vec![ControleeStatus {
                    mac_address: short_address,
                    status: MulticastUpdateStatus::ErrorSubSessionKeyNotApplicable,
                }];
                assert_eq!(rsp.controlee_status, expected_status);
                let ntf = pkts
                    .iter()
                    .filter_map(|(h, bytes)| {
                        (*h == ctrl_h)
                            .then(|| UciMonitor::decode_multicast_ntf(bytes))
                            .flatten()
                    })
                    .next()
                    .expect("expected multicast NTF for unsupported sub-session key");
                assert_eq!(ntf.controlee_status, expected_status);
            }
            _ => {
                let temp_id = 0x7000_0002;
                tc.assume(!self.monitor.has_session(handle, temp_id));
                self.probe_unconfigured_fira_session(handle, temp_id);
            }
        }
    }

    #[rule(weight = 0.5)]
    fn send_data_on_idle_session(&mut self, tc: TestCase) {
        self.sync_session_presence();
        let handle = *tc.draw(self.devices.values_reusable());
        let idle_sessions: Vec<(u32, SessionType)> = self
            .sessions
            .iter()
            .filter_map(|(&(h, sid), &kind)| {
                if h != handle {
                    return None;
                }
                let is_idle = self
                    .monitor
                    .device(h)
                    .and_then(|d| d.sessions.get(&sid))
                    .is_some_and(|s| s.state == SessionState::SessionStateIdle);
                if !is_idle {
                    return None;
                }
                let session_type = match kind {
                    SessionKind::Twr { session_type, .. } => session_type,
                    SessionKind::DlTdoaTag => SessionType::FiraRangingSession,
                    SessionKind::CccOrAliro { .. } => SessionType::Ccc,
                };
                Some((sid, session_type))
            })
            .collect();
        tc.assume(!idle_sessions.is_empty());

        let (sid, session_type) = tc.draw(gs::sampled_from(idle_sessions));
        let fragments = encode_data_snd_fragments(sid, 0x1234, 1, vec![0xAB]);
        if let Some(first_frag) = fragments.first() {
            self.pica.handle_packet(handle, first_frag, self.now);
            let drained = self.monitor.observe_drain(&mut self.pica);
            let status_ntf: uci::SessionDataTransferStatusNtf =
                UciMonitor::decode_response(&drained, handle);
            let expected = if matches!(
                session_type,
                SessionType::FiraRangingAndInBandDataSession | SessionType::FiraDataTransferSession
            ) {
                DataTransferNtfStatusCode::UciDataTransferStatusErrorRejected
            } else {
                DataTransferNtfStatusCode::UciDataTransferStatusSessionTypeNotSupported
            };
            assert_eq!(status_ntf.status, expected);
        }
    }

    #[rule(weight = 2.0)]
    fn advance_clock(&mut self, tc: TestCase) {
        let jump_to_deadline = tc.draw(gs::booleans());
        if jump_to_deadline {
            if let Some(deadline) = self.pica.next_deadline() {
                self.now = self.now.max(deadline);
            }
        } else {
            let dt_ms = tc.draw(gs::integers::<u64>().min_value(0).max_value(120));
            self.now += Duration::from_millis(dt_ms);
        }
        let active_before_tick: BTreeSet<(Handle, u32)> = self
            .sessions
            .keys()
            .copied()
            .filter(|&(h, sid)| {
                self.monitor
                    .device(h)
                    .and_then(|d| d.sessions.get(&sid))
                    .is_some_and(|s| s.state == SessionState::SessionStateActive)
            })
            .collect();
        self.pica.tick(self.now);
        let packets = self.monitor.observe_drain(&mut self.pica);
        for &(handle, ref bytes) in &packets {
            if let Some((token, is_dl_tdoa)) = UciMonitor::session_info_ntf(bytes)
                && let Some(kind) = self.sessions.get(&(handle, token)).copied()
            {
                assert!(
                    !self.suspended_sessions.contains(&(handle, token)),
                    "SessionInfoNtf emitted while session {token} on handle {handle} is suspended"
                );
                match kind {
                    SessionKind::DlTdoaTag => {
                        assert!(
                            is_dl_tdoa,
                            "expected DlTdoa SessionInfoNtf for DT-Tag session {token} on handle {handle}"
                        );
                    }
                    SessionKind::Twr {
                        is_controller,
                        controlees,
                        controlee_len,
                        peer_handle,
                        peer_mac,
                        max_measurements,
                        ..
                    } => {
                        let summary = UciMonitor::decode_two_way_ntf(bytes)
                            .expect("Twr session should emit TwoWay SessionInfoNtf");
                        assert_eq!(summary.session_token, token);
                        assert!(summary.current_ranging_interval > 0);
                        let live_expected =
                            self.estimator.get(handle, peer_handle).map(|m| m.range);
                        let allowed: Vec<MacAddress> = controlees
                            .get(..controlee_len)
                            .unwrap_or(&[])
                            .iter()
                            .flatten()
                            .copied()
                            .collect();
                        let peer_paired_and_unsuspended =
                            !self.suspended_sessions.contains(&(peer_handle, token))
                                && matches!(
                                    self.sessions.get(&(peer_handle, token)),
                                    Some(SessionKind::Twr {
                                        is_controller: peer_ctrl,
                                        peer_handle: back_peer,
                                        ..
                                    }) if *peer_ctrl != is_controller && *back_peer == handle
                                );
                        for meas in &summary.measurements {
                            assert!(
                                allowed.contains(&meas.mac),
                                "SessionInfoNtf reported unknown peer {:?} not in {:?}",
                                meas.mac,
                                allowed
                            );
                            let anchor_handle = self
                                .active_anchors
                                .iter()
                                .find_map(|(&h, &mac)| (mac == meas.mac).then_some(h));
                            let peer_was_eligible = meas.mac == peer_mac
                                && peer_paired_and_unsuspended
                                && active_before_tick.contains(&(peer_handle, token));
                            let expected_handle =
                                anchor_handle.or(peer_was_eligible.then_some(peer_handle));
                            if meas.status == Status::Ok {
                                assert_eq!(
                                    Some(meas.distance),
                                    expected_handle.and_then(|matched| self
                                        .estimator
                                        .get(handle, matched)
                                        .map(|m| m.range)),
                                    "unexpected Status::Ok for {:?} on session {token} (expected_handle={expected_handle:?})",
                                    meas.mac
                                );
                            } else {
                                assert_eq!(meas.status, Status::RangingRxTimeout);
                                assert_eq!(meas.distance, 0);
                            }
                        }
                        if is_controller
                            && let Some(expected_range) = live_expected
                            && max_measurements == 0
                            && allowed.contains(&peer_mac)
                            && peer_paired_and_unsuspended
                            && self
                                .monitor
                                .device(peer_handle)
                                .and_then(|d| d.sessions.get(&token))
                                .is_some_and(|s| s.state == SessionState::SessionStateActive)
                            && let Some(peer_meas) =
                                summary.measurements.iter().find(|m| m.mac == peer_mac)
                        {
                            assert_eq!(peer_meas.status, Status::Ok);
                            assert_eq!(peer_meas.distance, expected_range);
                        }
                    }
                    SessionKind::CccOrAliro {
                        is_initiator,
                        peer_handle,
                        ..
                    } => {
                        let summary = UciMonitor::decode_two_way_ntf(bytes)
                            .expect("CccOrAliro session should emit TwoWay SessionInfoNtf");
                        assert_eq!(summary.session_token, token);
                        assert!(summary.current_ranging_interval > 0);
                        let expected_slot = if is_initiator { 1 } else { 0 };
                        for meas in &summary.measurements {
                            assert_eq!(meas.mac, MacAddress::Short([0, 0]));
                            assert_eq!(meas.slot_index, expected_slot);
                            assert!(matches!(meas.status, Status::Ok | Status::RangingRxTimeout));
                        }
                        if is_initiator
                            && let Some(peer) = peer_handle
                            && !self.suspended_sessions.contains(&(peer, token))
                            && let Some(expected_local) = self.estimator.get(handle, peer)
                            && self.estimator.get(peer, handle).is_some()
                            && self
                                .monitor
                                .device(peer)
                                .and_then(|d| d.sessions.get(&token))
                                .is_some_and(|s| s.state == SessionState::SessionStateActive)
                            && matches!(
                                self.sessions.get(&(peer, token)),
                                Some(SessionKind::CccOrAliro {
                                    is_initiator: false,
                                    peer_handle: Some(back),
                                    ..
                                }) if *back == handle
                            )
                            && self
                                .sessions
                                .iter()
                                .filter(|&(&(_, sid), k)| {
                                    sid == token && matches!(k, SessionKind::CccOrAliro { .. })
                                })
                                .count()
                                == 2
                        {
                            assert_eq!(summary.measurements.len(), 1);
                            let meas = summary
                                .measurements
                                .first()
                                .expect("paired CCC initiator measurement");
                            assert_eq!(meas.status, Status::Ok);
                            assert_eq!(meas.slot_index, 1);
                            assert_eq!(meas.distance, expected_local.range);
                        }
                        if let Some(SessionKind::CccOrAliro { rounds, .. }) =
                            self.sessions.get_mut(&(handle, token))
                        {
                            *rounds += 1;
                        }
                    }
                }
            } else if let Some(rcv) = UciMonitor::decode_data_rcv(bytes) {
                let rejected_match = self.in_flight_data.iter().any(|(key, pending)| {
                    key.1 == rcv.session_handle
                        && pending.expectation == DataExpectation::BroadcastRejected
                        && u64::from(pending.src_mac) == rcv.source_address
                        && pending.seq_num == rcv.data_sequence_number
                });
                assert!(
                    !rejected_match,
                    "DataMessageRcv delivered for rejected broadcast on session {}",
                    rcv.session_handle
                );
                let sender_match = self
                    .in_flight_data
                    .iter()
                    .find(|(key, pending)| {
                        key.1 == rcv.session_handle
                            && pending.peer_handle == handle
                            && pending.expectation == DataExpectation::DeliverToPeer
                            && u64::from(pending.src_mac) == rcv.source_address
                    })
                    .map(|(&k, _)| k);
                if let Some(sender_key) = sender_match
                    && let Some(pending) = self.in_flight_data.get(&sender_key)
                {
                    assert_eq!(rcv.data_sequence_number, pending.seq_num);
                    assert_eq!(rcv.application_data, pending.payload);
                }
            } else if let Some(status_ntf) = UciMonitor::decode_data_status_ntf(bytes)
                && let Some(pending) = self
                    .in_flight_data
                    .remove(&(handle, status_ntf.session_token))
            {
                assert_eq!(status_ntf.uci_sequence_number, pending.seq_num);
                match pending.expectation {
                    DataExpectation::BroadcastRejected => {
                        assert_eq!(
                            status_ntf.status,
                            DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer
                        );
                    }
                    DataExpectation::DeliverToPeer => {
                        assert!(matches!(
                            status_ntf.status,
                            DataTransferNtfStatusCode::UciDataTransferStatusOk
                                | DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer
                        ));
                    }
                    DataExpectation::BestEffort => {}
                }
            }
        }
        self.sync_session_presence();
    }

    #[invariant]
    fn devices_anchors_and_deadlines_match(&mut self, _tc: TestCase) {
        let actual_devices: BTreeSet<Handle> = self.pica.devices().collect();
        assert_eq!(actual_devices, self.live_devices);
        let actual_anchors: BTreeMap<Handle, MacAddress> = self.pica.anchors().collect();
        assert_eq!(actual_anchors, self.active_anchors);
        assert_eq!(
            self.pica.next_deadline().is_some(),
            self.monitor.any_active()
        );
    }

    #[rule(weight = 0.8)]
    fn query_device_and_session_state(&mut self, tc: TestCase) {
        let handle = *tc.draw(self.devices.values_reusable());
        let _ = self
            .monitor
            .send_control(&mut self.pica, handle, SessionGetCountCmd {}, self.now);
        let cfg_pkts = self.monitor.send_control(
            &mut self.pica,
            handle,
            CoreGetConfigCmd {
                parameter_ids: vec![ConfigParameterId::DeviceState],
            },
            self.now,
        );
        let cfg_rsp: CoreGetConfigRsp = UciMonitor::decode_response(&cfg_pkts, handle);
        assert_eq!(cfg_rsp.status, Status::Ok);

        let ts_pkts =
            self.monitor
                .send_control(&mut self.pica, handle, CoreQueryTimeStampCmd {}, self.now);
        let ts_rsp: CoreQueryTimeStampRsp = UciMonitor::decode_response(&ts_pkts, handle);
        assert_eq!(ts_rsp.status, Status::Ok);
        if let Some(&prev_ts) = self.last_timestamp.get(&handle) {
            assert!(
                ts_rsp.timeStamp >= prev_ts,
                "UWBS timestamp went backwards: {} < {prev_ts}",
                ts_rsp.timeStamp
            );
        }
        self.last_timestamp.insert(handle, ts_rsp.timeStamp);
        let session_ids: Vec<u32> = self
            .monitor
            .device(handle)
            .map(|d| d.sessions.keys().copied().collect())
            .unwrap_or_default();
        for session_id in session_ids {
            let state_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionGetStateCmd {
                    session_token: session_id,
                },
                self.now,
            );
            let state_rsp: SessionGetStateRsp = UciMonitor::decode_response(&state_pkts, handle);
            self.monitor
                .observe_session_query(handle, session_id, &state_rsp);

            let cnt_pkts = self.monitor.send_control(
                &mut self.pica,
                handle,
                SessionGetRangingCountCmd { session_id },
                self.now,
            );
            let cnt_rsp: SessionGetRangingCountRsp = UciMonitor::decode_response(&cnt_pkts, handle);
            self.monitor
                .observe_ranging_count(handle, session_id, &cnt_rsp);

            if let Some(SessionKind::CccOrAliro {
                sts_index, rounds, ..
            }) = self.sessions.get(&(handle, session_id)).copied()
            {
                let sts_pkts = self.monitor.send_control(
                    &mut self.pica,
                    handle,
                    SessionGetAppConfigCmd {
                        session_token: session_id,
                        app_cfg: vec![AppConfigTlvType::CccLastIndexUsed],
                    },
                    self.now,
                );
                let sts_rsp: SessionGetAppConfigRsp =
                    UciMonitor::decode_response(&sts_pkts, handle);
                assert_eq!(sts_rsp.status, Status::Ok);
                let expected_sts = if rounds == 0 {
                    0
                } else {
                    sts_index.wrapping_add(rounds - 1)
                };
                assert_eq!(
                    sts_rsp.tlvs.first().map(|t| (t.cfg_id, t.v.as_slice())),
                    Some((
                        AppConfigTlvType::CccLastIndexUsed,
                        expected_sts.to_le_bytes().as_slice()
                    ))
                );
            }
        }
    }
}

#[hegel::test]
fn uci_host_state_machine(tc: TestCase) {
    let model = HostModel::new(&tc);
    machine(model).steps(30).run(tc);
}
