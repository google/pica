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
use pica::packets::uci::{
    self, COMMON_HEADER_SIZE, CommonPacketHeader, ConfigParameter, ConfigParameterId,
    CoreDeviceResetCmd, CoreDeviceResetRsp, CoreDeviceStatusNtf, CoreGetDeviceInfoCmd,
    CoreGetDeviceInfoRsp, CoreQueryTimeStampCmd, CoreQueryTimeStampRsp, CoreSetConfigCmd,
    CoreSetConfigRsp, DeviceRole, DeviceState, DeviceType, HEADER_SIZE, MacAddressMode,
    MessageType, ResetConfig, SessionInitCmd, SessionInitRsp, SessionSetAppConfigCmd,
    SessionSetAppConfigRsp, SessionState, SessionStatusNtf, SessionType,
};
use pica::{Handle, MacAddress};

use crate::common::{FixedEstimator, PicaHarness};
use crate::config::{SAMPLE_MEASUREMENT, encode_control_fragments, twr_session_tlvs};

fn init_fira_harness(session_id: u32) -> (PicaHarness, Handle) {
    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();
    harness.send_control(
        handle,
        SessionInitCmd {
            session_id,
            session_type: SessionType::FiraRangingSession,
        },
    );
    let init_rsp = harness.pop::<SessionInitRsp>(handle);
    assert_eq!(init_rsp.status, uci::Status::Ok);
    let init_ntf = harness.pop::<SessionStatusNtf>(handle);
    assert_eq!(init_ntf.session_state, SessionState::SessionStateInit);
    (harness, handle)
}

#[hegel::test]
fn fragmented_control_command_matches_unfragmented(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let mac0 = tc.draw(gs::integers::<u8>().min_value(1));
    let mac1 = tc.draw(gs::integers::<u8>().min_value(1));
    let duration_ms = tc.draw(gs::integers::<u32>().min_value(10).max_value(500));

    let cmd = SessionSetAppConfigCmd {
        session_token: session_id,
        tlvs: twr_session_tlvs(
            DeviceRole::Initiator,
            DeviceType::Controller,
            MacAddressMode::Mode0,
            MacAddress::Short([mac0, mac1]),
            MacAddress::Short([mac0.wrapping_add(1), mac1.wrapping_add(1)]),
            duration_ms,
            vec![],
        ),
    };
    let payload_len = cmd
        .encode_to_vec()
        .expect("encode SessionSetAppConfigCmd")
        .len()
        .saturating_sub(HEADER_SIZE);
    let chunk_size = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(payload_len.max(1)),
    );

    let (mut unfragmented, h_unfrag) = init_fira_harness(session_id);
    let (mut fragmented, h_frag) = init_fira_harness(session_id);
    let fragments = encode_control_fragments(&cmd, chunk_size);

    unfragmented.send_control(h_unfrag, cmd);
    let expected_rsp = unfragmented.pop::<SessionSetAppConfigRsp>(h_unfrag);
    assert_eq!(expected_rsp.status, uci::Status::Ok);
    let expected_ntf = unfragmented.pop::<SessionStatusNtf>(h_unfrag);
    assert_eq!(expected_ntf.session_state, SessionState::SessionStateIdle);

    for frag in fragments {
        fragmented.pica.handle_packet(h_frag, &frag, fragmented.now);
    }

    let actual_rsp = fragmented.pop::<SessionSetAppConfigRsp>(h_frag);
    let actual_ntf = fragmented.pop::<SessionStatusNtf>(h_frag);
    assert_eq!(actual_rsp.status, expected_rsp.status);
    assert_eq!(actual_rsp.cfg_status, expected_rsp.cfg_status);
    assert_eq!(actual_ntf.session_state, expected_ntf.session_state);
}

#[hegel::test]
fn non_command_message_types_are_ignored(tc: TestCase) {
    let mt = tc.draw(gs::sampled_from(vec![2u8, 3, 4, 5, 6, 7]));
    let pbf = tc.draw(gs::integers::<u8>().min_value(0).max_value(1));
    let gid = tc.draw(gs::integers::<u8>().max_value(15));
    let oid = tc.draw(gs::integers::<u8>().max_value(63));
    let payload = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(32));

    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();

    let mut frame = Vec::with_capacity(HEADER_SIZE + payload.len());
    frame.push((mt << 5) | (pbf << 4) | gid);
    frame.push(oid);
    frame.push(0);
    frame.push(payload.len() as u8);
    frame.extend_from_slice(&payload);

    harness.pica.handle_packet(handle, &frame, harness.now);
    assert!(
        harness.pica.drain_packets().next().is_none(),
        "non-Command MT={mt} PBF={pbf} frame must be discarded silently"
    );

    harness.send_control(handle, CoreGetDeviceInfoCmd {});
    let info = harness.pop::<CoreGetDeviceInfoRsp>(handle);
    assert_eq!(info.status, uci::Status::Ok);
}

fn send_partial_set_app_config(tc: &TestCase) -> (PicaHarness, Handle) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let cmd = SessionSetAppConfigCmd {
        session_token: session_id,
        tlvs: twr_session_tlvs(
            DeviceRole::Initiator,
            DeviceType::Controller,
            MacAddressMode::Mode0,
            MacAddress::Short([0x11, 0x22]),
            MacAddress::Short([0x33, 0x44]),
            100,
            vec![],
        ),
    };
    let fragments = encode_control_fragments(&cmd, 8);
    assert!(fragments.len() >= 2);
    let prefix_len = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(fragments.len() - 1),
    );

    let (mut harness, handle) = init_fira_harness(session_id);
    for frag in fragments.iter().take(prefix_len) {
        harness.pica.handle_packet(handle, frag, harness.now);
    }
    assert!(harness.pica.drain_packets().next().is_none());
    (harness, handle)
}

#[hegel::test]
fn interrupted_control_command_recovers_on_device_reset(tc: TestCase) {
    let (mut harness, handle) = send_partial_set_app_config(&tc);

    harness.send_control(
        handle,
        CoreDeviceResetCmd {
            reset_config: ResetConfig::UwbsReset,
        },
    );
    let rsp = harness.pop::<CoreDeviceResetRsp>(handle);
    assert_eq!(rsp.status, uci::Status::Ok);
    let ntf = harness.pop::<CoreDeviceStatusNtf>(handle);
    assert_eq!(ntf.device_state, DeviceState::DeviceStateReady);
}

#[hegel::test]
fn interrupted_control_command_recovers_on_new_command(tc: TestCase) {
    let (mut harness, handle) = send_partial_set_app_config(&tc);

    harness.send_control(handle, CoreGetDeviceInfoCmd {});
    let info = harness.pop::<CoreGetDeviceInfoRsp>(handle);
    assert_eq!(info.status, uci::Status::Ok);
}

#[hegel::test]
fn interrupted_control_command_recovers_on_new_segmented_command(tc: TestCase) {
    let (mut harness, handle) = send_partial_set_app_config(&tc);

    let cfg_cmd = CoreSetConfigCmd {
        parameters: vec![ConfigParameter {
            id: ConfigParameterId::LowPowerMode,
            value: vec![0],
        }],
    };
    for frag in encode_control_fragments(&cfg_cmd, 2) {
        harness.pica.handle_packet(handle, &frag, harness.now);
    }
    let rsp = harness.pop::<CoreSetConfigRsp>(handle);
    assert_eq!(rsp.status, uci::Status::Ok);
}

#[hegel::test]
fn interleaved_non_command_frame_preserves_segmented_command(tc: TestCase) {
    let session_id = tc.draw(gs::integers::<u32>().min_value(1));
    let mt = tc.draw(gs::sampled_from(vec![2u8, 3]));
    let pbf = tc.draw(gs::integers::<u8>().min_value(0).max_value(1));
    let gid = tc.draw(gs::integers::<u8>().max_value(15));
    let oid = tc.draw(gs::integers::<u8>().max_value(63));
    let noise_payload = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(16));

    let cmd = SessionSetAppConfigCmd {
        session_token: session_id,
        tlvs: twr_session_tlvs(
            DeviceRole::Initiator,
            DeviceType::Controller,
            MacAddressMode::Mode0,
            MacAddress::Short([0x11, 0x22]),
            MacAddress::Short([0x33, 0x44]),
            100,
            vec![],
        ),
    };
    let fragments = encode_control_fragments(&cmd, 8);
    assert!(fragments.len() >= 2);
    let split = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(fragments.len() - 1),
    );

    let (mut harness, handle) = init_fira_harness(session_id);
    let (prefix, suffix) = fragments.split_at(split);
    for frag in prefix {
        harness.pica.handle_packet(handle, frag, harness.now);
    }

    let mut non_cmd = Vec::with_capacity(HEADER_SIZE + noise_payload.len());
    non_cmd.push((mt << 5) | (pbf << 4) | gid);
    non_cmd.push(oid);
    non_cmd.push(0);
    non_cmd.push(noise_payload.len() as u8);
    non_cmd.extend_from_slice(&noise_payload);
    harness.pica.handle_packet(handle, &non_cmd, harness.now);
    assert!(harness.pica.drain_packets().next().is_none());

    for frag in suffix {
        harness.pica.handle_packet(handle, frag, harness.now);
    }
    let rsp = harness.pop::<SessionSetAppConfigRsp>(handle);
    assert_eq!(rsp.status, uci::Status::Ok);
    let ntf = harness.pop::<SessionStatusNtf>(handle);
    assert_eq!(ntf.session_state, SessionState::SessionStateIdle);
}

#[hegel::test]
fn unknown_gid_command_returns_matching_unknown_gid_response(tc: TestCase) {
    let gid = tc.draw(gs::integers::<u8>().min_value(4).max_value(8));
    let oid = tc.draw(gs::integers::<u8>().max_value(63));
    let payload = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(16));

    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();

    let mut frame = Vec::with_capacity(HEADER_SIZE + payload.len());
    frame.push((u8::from(MessageType::Command) << 5) | gid);
    frame.push(oid);
    frame.push(0);
    frame.push(payload.len() as u8);
    frame.extend_from_slice(&payload);
    harness.pica.handle_packet(handle, &frame, harness.now);

    let (_, rsp) = harness
        .pica
        .drain_packets()
        .next()
        .expect("expected UnknownGid response");
    assert_eq!(
        rsp,
        vec![
            (u8::from(MessageType::Response) << 5) | gid,
            oid,
            0,
            1,
            u8::from(uci::Status::UnknownGid),
        ]
    );
}

#[hegel::test]
fn unknown_core_oid_returns_matching_unknown_oid_response(tc: TestCase) {
    let oid = tc.draw(gs::integers::<u8>().min_value(9).max_value(63));
    let payload = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(16));

    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();

    let mut frame = Vec::with_capacity(HEADER_SIZE + payload.len());
    frame.push(u8::from(MessageType::Command) << 5);
    frame.push(oid);
    frame.push(0);
    frame.push(payload.len() as u8);
    frame.extend_from_slice(&payload);
    harness.pica.handle_packet(handle, &frame, harness.now);

    let (_, rsp) = harness
        .pica
        .drain_packets()
        .next()
        .expect("expected UnknownOid response");
    assert_eq!(
        rsp,
        vec![
            u8::from(MessageType::Response) << 5,
            oid,
            0,
            1,
            u8::from(uci::Status::UnknownOid),
        ]
    );
}

#[hegel::test]
fn arbitrary_wire_frames_never_panic_or_wedge_device(tc: TestCase) {
    let frame_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let mut harness = PicaHarness::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
    let handle = harness.add_reset_device();

    let mut pending_cmd_key: Option<(u8, u8)> = None;
    for _ in 0..frame_count {
        let mt = tc.draw(gs::integers::<u8>().max_value(7));
        let pbf = tc.draw(gs::integers::<u8>().max_value(1));
        let gid = tc.draw(gs::integers::<u8>().max_value(15));
        let oid = tc.draw(gs::integers::<u8>().max_value(63));
        let payload = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(32));
        if mt == u8::from(MessageType::Command) {
            pending_cmd_key = (pbf == 1).then_some((gid, oid));
        }

        let mut frame = Vec::with_capacity(HEADER_SIZE + payload.len());
        frame.push((mt << 5) | (pbf << 4) | gid);
        frame.push(oid);
        if mt == u8::from(MessageType::Data) {
            let [len_lo, len_hi] = (payload.len() as u16).to_le_bytes();
            frame.push(len_lo);
            frame.push(len_hi);
        } else {
            frame.push(0);
            frame.push(payload.len() as u8);
        }
        frame.extend_from_slice(&payload);
        harness.pica.handle_packet(handle, &frame, harness.now);

        for (_, out) in harness.pica.drain_packets() {
            let &[_, _, len_lo, len_hi] = out
                .first_chunk::<HEADER_SIZE>()
                .expect("outbound packet shorter than UCI header");
            let hdr = CommonPacketHeader::decode_full(
                out.get(..COMMON_HEADER_SIZE).expect("common header"),
            )
            .expect("valid outbound common header");
            let expected_len = if hdr.mt == MessageType::Data {
                usize::from(u16::from_le_bytes([len_lo, len_hi]))
            } else {
                usize::from(len_hi)
            };
            assert_eq!(out.len() - HEADER_SIZE, expected_len);
        }
    }

    // Use a recovery command whose (GID, OID) differs from any pending PBF=1 command
    // fragment so it cleanly discards the stale partial buffer.
    if pending_cmd_key == Some((0, 2)) {
        harness.send_control(handle, CoreQueryTimeStampCmd {});
        assert_eq!(
            harness.pop::<CoreQueryTimeStampRsp>(handle).status,
            uci::Status::Ok
        );
    } else {
        harness.send_control(handle, CoreGetDeviceInfoCmd {});
        assert_eq!(
            harness.pop::<CoreGetDeviceInfoRsp>(handle).status,
            uci::Status::Ok
        );
    }
}
