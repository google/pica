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
    self, AppConfigTlvType, Controlee, ControleeStatus, DeviceRole, DeviceType, MacAddressMode,
    MultiNodeMode, MulticastUpdateStatus, SessionGetAppConfigCmd, SessionGetAppConfigRsp,
    SessionType, SessionUpdateControllerMulticastListCmd,
    SessionUpdateControllerMulticastListCmdPayload, SessionUpdateControllerMulticastListRsp,
    UpdateMulticastListAction,
};

use crate::common::{FixedEstimator, PicaHarness};
use crate::config::{SAMPLE_MEASUREMENT, twr_session_tlvs};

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
