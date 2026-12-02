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
use pdl_runtime::Packet;
use pica::MacAddress;
use pica::packets::uci::{
    self, AppConfigTlv, AppConfigTlvType, ChannelNumber, Controlee, Controlee_V2_0_16_Byte_Version,
    Controlee_V2_0_32_Byte_Version, ControleeStatus, DeviceRole, DeviceType, MacAddressMode,
    MultiNodeMode, MulticastUpdateStatus, RangingRoundUsage, SessionGetAppConfigCmd,
    SessionGetAppConfigRsp, SessionType, SessionUpdateControllerMulticastListCmd,
    SessionUpdateControllerMulticastListCmd_2_0_16_Byte_Payload,
    SessionUpdateControllerMulticastListCmd_2_0_32_Byte_Payload,
    SessionUpdateControllerMulticastListCmdPayload, SessionUpdateControllerMulticastListNtf,
    SessionUpdateControllerMulticastListRsp, StsConfig, UpdateMulticastListAction,
};

use crate::common::{FixedEstimator, PicaHarness};
use crate::config::{SAMPLE_MEASUREMENT, TwrSessionSpec, twr_session_tlvs, twr_spec_to_tlvs};

fn setup_multicast_controller(session_id: u32, initial_count: usize) -> (PicaHarness, usize) {
    assert!((1..=8).contains(&initial_count));
    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();
    let mut tlvs = twr_session_tlvs(
        DeviceRole::Initiator,
        DeviceType::Controller,
        MacAddressMode::Mode0,
        MacAddress::Short([0x10, 0x00]),
        MacAddress::Short([0x20, 0x01]),
        200,
        vec![],
    );
    for tlv in &mut tlvs {
        if tlv.cfg_id == AppConfigTlvType::MultiNodeMode {
            tlv.v = vec![MultiNodeMode::OneToMany as u8];
        }
    }
    harness.init_and_configure(handle, session_id, SessionType::FiraRangingSession, tlvs);

    if initial_count > 1 {
        let controlees: Vec<Controlee> = (2..=initial_count as u8)
            .map(|idx| Controlee {
                short_address: [0x20, idx],
                subsession_id: u32::from(idx),
            })
            .collect();
        harness.send_control(
            handle,
            SessionUpdateControllerMulticastListCmd {
                session_token: session_id,
                action: UpdateMulticastListAction::AddControlee,
                payload: SessionUpdateControllerMulticastListCmdPayload { controlees }
                    .encode_to_vec()
                    .expect("encode initial multicast batch"),
            },
        );
        let rsp = harness.pop::<SessionUpdateControllerMulticastListRsp>(handle);
        assert_eq!(rsp.status, uci::Status::Ok);
        assert!(rsp.controlee_status.is_empty());
    }
    (harness, handle)
}

#[hegel::test]
fn multicast_add_response_follows_fira_status_and_list_rules(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let initial_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(8));
    let add_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));

    let (mut harness, handle) = setup_multicast_controller(session_id, initial_count);
    let batch: Vec<Controlee> = (0..add_count as u8)
        .map(|i| Controlee {
            short_address: [0x30, i + 1],
            subsession_id: u32::from(i) + 100,
        })
        .collect();
    harness.send_control(
        handle,
        SessionUpdateControllerMulticastListCmd {
            session_token: session_id,
            action: UpdateMulticastListAction::AddControlee,
            payload: SessionUpdateControllerMulticastListCmdPayload {
                controlees: batch.clone(),
            }
            .encode_to_vec()
            .expect("encode add batch"),
        },
    );
    let rsp = harness.pop::<SessionUpdateControllerMulticastListRsp>(handle);

    if initial_count == 8 {
        assert_eq!(rsp.status, uci::Status::ErrorMulticastListFull);
        assert!(rsp.controlee_status.is_empty());
    } else if initial_count + add_count <= 8 {
        assert_eq!(rsp.status, uci::Status::Ok);
        assert!(rsp.controlee_status.is_empty());
    } else {
        assert_eq!(rsp.status, uci::Status::Failed);
        let free_slots = 8 - initial_count;
        let expected: Vec<ControleeStatus> = batch
            .iter()
            .enumerate()
            .map(|(idx, c)| ControleeStatus {
                mac_address: c.short_address,
                status: if idx < free_slots {
                    MulticastUpdateStatus::OkMulticastListUpdate
                } else {
                    MulticastUpdateStatus::ErrorMulticastListFull
                },
            })
            .collect();
        assert_eq!(rsp.controlee_status, expected);
    }

    let expected_total = (initial_count + add_count).min(8) as u8;
    harness.send_control(
        handle,
        SessionGetAppConfigCmd {
            session_token: session_id,
            app_cfg: vec![AppConfigTlvType::NumberOfControlees],
        },
    );
    let cfg_rsp = harness.pop::<SessionGetAppConfigRsp>(handle);
    assert_eq!(cfg_rsp.status, uci::Status::Ok);
    assert_eq!(
        cfg_rsp.tlvs.first().map(|t| t.v.as_slice()),
        Some(&[expected_total][..])
    );
}

#[hegel::test]
fn multicast_remove_ok_omits_status_list(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let initial_count = tc.draw(gs::integers::<usize>().min_value(2).max_value(6));

    let (mut harness, handle) = setup_multicast_controller(session_id, initial_count);
    harness.send_control(
        handle,
        SessionUpdateControllerMulticastListCmd {
            session_token: session_id,
            action: UpdateMulticastListAction::RemoveControlee,
            payload: SessionUpdateControllerMulticastListCmdPayload {
                controlees: vec![Controlee {
                    short_address: [0x20, 1],
                    subsession_id: 1,
                }],
            }
            .encode_to_vec()
            .expect("encode remove batch"),
        },
    );
    let rsp = harness.pop::<SessionUpdateControllerMulticastListRsp>(handle);
    assert_eq!(rsp.status, uci::Status::Ok);
    assert!(rsp.controlee_status.is_empty());
}

#[hegel::test]
fn multicast_remove_missing_returns_failed_with_status_list(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let initial_count = tc.draw(gs::integers::<usize>().min_value(2).max_value(6));

    let (mut harness, handle) = setup_multicast_controller(session_id, initial_count);
    harness.send_control(
        handle,
        SessionUpdateControllerMulticastListCmd {
            session_token: session_id,
            action: UpdateMulticastListAction::RemoveControlee,
            payload: SessionUpdateControllerMulticastListCmdPayload {
                controlees: vec![
                    Controlee {
                        short_address: [0x20, 1],
                        subsession_id: 1,
                    },
                    Controlee {
                        short_address: [0x99, 0x99],
                        subsession_id: 99,
                    },
                ],
            }
            .encode_to_vec()
            .expect("encode remove batch"),
        },
    );
    let rsp = harness.pop::<SessionUpdateControllerMulticastListRsp>(handle);
    assert_eq!(rsp.status, uci::Status::Failed);
    assert_eq!(
        rsp.controlee_status,
        vec![
            ControleeStatus {
                mac_address: [0x20, 1],
                status: MulticastUpdateStatus::OkMulticastListUpdate,
            },
            ControleeStatus {
                mac_address: [0x99, 0x99],
                status: MulticastUpdateStatus::ErrorAddressNotFound,
            },
        ]
    );
}

#[hegel::test]
fn multicast_subsession_key_without_provisioned_sts_reports_error_in_rsp_and_ntf(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let sts_config = tc.draw(gs::sampled_from(vec![
        StsConfig::Static,
        StsConfig::Dynamic,
        StsConfig::DynamicForResponderSubSessionKey,
        StsConfig::Provisioned,
    ]));
    let use_extended_key = tc.draw(gs::booleans());
    let count = tc.draw(gs::integers::<u8>().min_value(1).max_value(4));

    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let controller = harness.add_reset_device();
    let mut tlvs = twr_spec_to_tlvs(&TwrSessionSpec {
        role: DeviceRole::Initiator,
        dev_type: DeviceType::Controller,
        mac_mode: MacAddressMode::Mode0,
        multi_node_mode: MultiNodeMode::OneToMany,
        ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
        channel: ChannelNumber::ChannelNumber9,
        local_mac: MacAddress::Short([0x10, 0x00]),
        dst_macs: vec![MacAddress::Short([0x20, 0x01])],
        duration_ms: 200,
        max_measurements: 0,
        block_stride: 0,
    });
    tlvs.push(AppConfigTlv {
        cfg_id: AppConfigTlvType::StsConfig,
        v: vec![sts_config as u8],
    });
    harness.init_and_configure(
        controller,
        session_id,
        SessionType::FiraRangingSession,
        tlvs,
    );

    let addrs: Vec<[u8; 2]> = (1..=count).map(|i| [0x50, i]).collect();
    let (action, payload) = if use_extended_key {
        let controlees = addrs
            .iter()
            .enumerate()
            .map(|(idx, &short_address)| Controlee_V2_0_32_Byte_Version {
                short_address,
                subsession_id: idx as u32 + 1,
                subsession_key: [0x33; 32],
            })
            .collect();
        (
            UpdateMulticastListAction::AddControleeWithExtendedSubSessionKey,
            SessionUpdateControllerMulticastListCmd_2_0_32_Byte_Payload { controlees }
                .encode_to_vec()
                .expect("encode 32B subsession payload"),
        )
    } else {
        let controlees = addrs
            .iter()
            .enumerate()
            .map(|(idx, &short_address)| Controlee_V2_0_16_Byte_Version {
                short_address,
                subsession_id: idx as u32 + 1,
                subsession_key: [0x22; 16],
            })
            .collect();
        (
            UpdateMulticastListAction::AddControleeWithShortSubSessionKey,
            SessionUpdateControllerMulticastListCmd_2_0_16_Byte_Payload { controlees }
                .encode_to_vec()
                .expect("encode 16B subsession payload"),
        )
    };

    harness.send_control(
        controller,
        SessionUpdateControllerMulticastListCmd {
            session_token: session_id,
            action,
            payload,
        },
    );

    let expected: Vec<ControleeStatus> = addrs
        .into_iter()
        .map(|mac_address| ControleeStatus {
            mac_address,
            status: MulticastUpdateStatus::ErrorSubSessionKeyNotApplicable,
        })
        .collect();
    let rsp = harness.pop::<SessionUpdateControllerMulticastListRsp>(controller);
    assert_eq!(rsp.status, uci::Status::Failed);
    assert_eq!(rsp.controlee_status, expected);
    let ntf = harness.pop::<SessionUpdateControllerMulticastListNtf>(controller);
    assert_eq!(ntf.session_token, session_id);
    assert_eq!(ntf.controlee_status, expected);
}
