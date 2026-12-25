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

use bytes::Bytes;
use pdl_runtime::Packet;

use crate::device::Device;
use crate::packets::uci::{self, *};
use crate::session::Session;
use crate::{Handle, MacAddress, Pica, UciPacket};

const fn is_broadcast_address(mac: MacAddress) -> bool {
    matches!(
        mac,
        MacAddress::Short([0xFF, 0xFF])
            | MacAddress::Extended([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
    )
}

pub struct DataTransfer {
    pub sequence_number: u16,
    pub dst_mac_address: MacAddress,
    pub payload: Bytes,
    pub tx_count: u8,
}

impl DataTransfer {
    fn new(
        sequence_number: u16,
        dst_mac_address: u64,
        mac_address_mode: MacAddressMode,
        payload: Bytes,
    ) -> Option<Self> {
        let dst_mac_address = match mac_address_mode {
            MacAddressMode::Mode0 => u16::try_from(dst_mac_address)
                .ok()
                .map(|addr| MacAddress::Short(addr.to_le_bytes()))?,
            MacAddressMode::Mode2 => MacAddress::Extended(dst_mac_address.to_le_bytes()),
            MacAddressMode::Mode1 => return None,
        };
        Some(Self {
            sequence_number,
            dst_mac_address,
            payload,
            tx_count: 0,
        })
    }
}

impl Session {
    pub fn is_session_data_transfer_status_ntf_enabled(&self) -> bool {
        self.app_config.session_data_transfer_status_ntf_config()
            != uci::SessionDataTransferStatusNtfConfig::Disable
    }

    pub fn supports_data_transfer(&self) -> bool {
        matches!(
            self.session_type,
            SessionType::FiraRangingAndInBandDataSession | SessionType::FiraDataTransferSession
        )
    }

    pub fn can_start_data_transfer(&self) -> bool {
        self.state == SessionState::SessionStateActive
            && self.supports_data_transfer()
            && self.app_config.can_start_data_transfer()
    }

    pub fn can_receive_data_from(&self, sender_role: uci::DeviceRole) -> bool {
        self.state == SessionState::SessionStateActive
            && self.supports_data_transfer()
            && matches!(
                (self.app_config.device_role(), sender_role),
                (Some(uci::DeviceRole::Initiator), uci::DeviceRole::Responder)
                    | (Some(uci::DeviceRole::Responder), uci::DeviceRole::Initiator)
            )
    }

    pub fn can_receive_data_transfer(
        &self,
        dst_mac_address: MacAddress,
        sender_role: uci::DeviceRole,
    ) -> bool {
        self.can_receive_data_from(sender_role)
            && self.app_config.device_mac_address() == Some(dst_mac_address)
    }

    pub fn clear_data(&mut self) {
        self.pending_data.clear();
        self.data_transfer = None;
    }

    pub fn has_pending_data(&self) -> bool {
        !self.pending_data.is_empty()
    }

    pub fn data_message_snd(
        &mut self,
        data: DataPacket,
    ) -> Result<ControlPacket, pdl_runtime::EncodeError> {
        tracing::debug!("[{}] data_message_snd", self.device_handle);
        let session_token = self.id;
        let uci_sequence_number = self
            .pending_data
            .get(12..)
            .and_then(|bytes| bytes.first_chunk::<2>())
            .or_else(|| {
                data.payload
                    .get(12..)
                    .and_then(|bytes| bytes.first_chunk::<2>())
            })
            .copied()
            .map_or(0, u16::from_le_bytes);

        let status_ntf = |status| {
            SessionDataTransferStatusNtf {
                session_token,
                status,
                tx_count: 1,
                uci_sequence_number,
            }
            .try_into()
        };

        if !self.supports_data_transfer() {
            self.pending_data.clear();
            return status_ntf(
                DataTransferNtfStatusCode::UciDataTransferStatusSessionTypeNotSupported,
            );
        }

        if !self.can_start_data_transfer() {
            self.pending_data.clear();
            return status_ntf(DataTransferNtfStatusCode::UciDataTransferStatusErrorRejected);
        }

        if self.data_transfer.is_some() {
            self.pending_data.clear();
            return status_ntf(
                DataTransferNtfStatusCode::UciDataTransferStatusErrorNoCreditAvailable,
            );
        }

        if data.payload.len() > MAX_DATA_PACKET_PAYLOAD_SIZE
            || (self.pending_data.len() + data.payload.len())
                .saturating_sub(DATA_MESSAGE_SND_HEADER_SIZE)
                > MAX_DATA_MESSAGE_SIZE
        {
            self.pending_data.clear();
            return status_ntf(DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat);
        }

        self.pending_data.extend_from_slice(&data.payload);
        if data.pbf == PacketBoundaryFlag::Complete {
            let raw_bytes = self.pending_data.split().to_vec();
            let data_packet = DataPacket {
                dpf: DataPacketFormat::DataSnd,
                pbf: PacketBoundaryFlag::Complete,
                mt: MessageType::Data,
                payload: raw_bytes,
            };
            let Ok(DataPacketChild::DataMessageSnd(data_msg_snd)) = data_packet.specialize() else {
                return status_ntf(DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat);
            };
            let Some(data_transfer) = DataTransfer::new(
                data_msg_snd.data_sequence_number,
                data_msg_snd.destination_address,
                self.app_config.mac_address_mode(),
                data_msg_snd.application_data.into(),
            ) else {
                return status_ntf(DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat);
            };
            self.data_transfer = Some(data_transfer);
        }

        let credit_availability = if self.data_transfer.is_some() {
            CreditAvailability::CreditNotAvailable
        } else {
            CreditAvailability::CreditAvailable
        };

        SessionDataCreditNtf {
            credit_availability,
            session_token,
        }
        .try_into()
    }

    pub fn step_data_transfer(
        &mut self,
        session_id: u32,
        peer_handles: &[Handle],
    ) -> (Vec<(Handle, UciPacket)>, Vec<UciPacket>) {
        let mut peer_data_packets: Vec<(Handle, UciPacket)> = Vec::new();
        let mut local_packets: Vec<UciPacket> = Vec::new();

        if let Some(data_transfer) = self.data_transfer.as_mut() {
            data_transfer.tx_count = data_transfer.tx_count.saturating_add(1);
            let tx_count = data_transfer.tx_count;
            let sequence_number = data_transfer.sequence_number;
            let payload = data_transfer.payload.clone();
            let repetition_count = self.app_config.data_repetition_count();
            let is_status_ntf_enabled = self.is_session_data_transfer_status_ntf_enabled();

            let (status, is_complete) = if !peer_handles.is_empty()
                && let Some(source_address) = self.app_config.device_mac_address()
            {
                let packet = DataMessageRcv {
                    application_data: payload.into(),
                    data_sequence_number: sequence_number,
                    pbf: PacketBoundaryFlag::Complete,
                    session_handle: session_id,
                    source_address: source_address.into(),
                    status: uci::DataRcvStatusCode::UciStatusSuccess,
                }
                .encode_to_vec()
                .expect("failed to encode DataMessageRcv");

                peer_data_packets.extend(
                    peer_handles
                        .iter()
                        .copied()
                        .map(|peer_handle| (peer_handle, packet.clone())),
                );

                if tx_count <= repetition_count {
                    (
                        DataTransferNtfStatusCode::UciDataTransferStatusRepetitionOk,
                        false,
                    )
                } else {
                    (DataTransferNtfStatusCode::UciDataTransferStatusOk, true)
                }
            } else {
                (
                    DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer,
                    true,
                )
            };

            if is_complete {
                self.clear_data();
                local_packets.push(
                    SessionDataCreditNtf {
                        credit_availability: CreditAvailability::CreditAvailable,
                        session_token: session_id,
                    }
                    .encode_to_vec()
                    .expect("failed to encode SessionDataCreditNtf"),
                );
            }

            if is_status_ntf_enabled || is_complete {
                local_packets.push(
                    SessionDataTransferStatusNtf {
                        session_token: session_id,
                        uci_sequence_number: sequence_number,
                        status,
                        tx_count,
                    }
                    .encode_to_vec()
                    .expect("failed to encode SessionDataTransferStatusNtf"),
                );
            }
        }

        (peer_data_packets, local_packets)
    }
}

impl Device {
    pub fn can_receive_data_transfer(
        &self,
        session_id: u32,
        dst_mac_address: MacAddress,
        sender_role: uci::DeviceRole,
    ) -> bool {
        self.session(session_id)
            .is_some_and(|session| session.can_receive_data_transfer(dst_mac_address, sender_role))
    }

    pub fn data_message_snd(
        &mut self,
        data: DataPacket,
    ) -> Result<ControlPacket, pdl_runtime::EncodeError> {
        tracing::debug!("[{}] data_message_send", self.handle);
        let session_token = data
            .payload
            .first_chunk::<4>()
            .copied()
            .map_or(0, u32::from_le_bytes);

        let (status, uci_sequence_number) = match data.dpf {
            DataPacketFormat::DataSnd => {
                if let Some(session) = self.sessions.values_mut().find(|s| s.has_pending_data()) {
                    return session.data_message_snd(data);
                }

                if data.payload.len() < DATA_MESSAGE_SND_HEADER_SIZE {
                    (
                        DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat,
                        0,
                    )
                } else {
                    if let Some(session) = self.session_mut(session_token) {
                        return session.data_message_snd(data);
                    }
                    let uci_sequence_number = data
                        .payload
                        .get(12..)
                        .and_then(|s| s.first_chunk::<2>())
                        .copied()
                        .map_or(0, u16::from_le_bytes);
                    (
                        DataTransferNtfStatusCode::UciDataTransferStatusErrorRejected,
                        uci_sequence_number,
                    )
                }
            }
            DataPacketFormat::DataRcv => (
                DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat,
                0,
            ),
        };

        SessionDataTransferStatusNtf {
            session_token,
            status,
            tx_count: 1,
            uci_sequence_number,
        }
        .try_into()
    }
}

impl Pica {
    pub(super) fn resolve_data_transfer_peers(
        &self,
        device_handle: Handle,
        session_id: u32,
        session: &Session,
    ) -> Vec<Handle> {
        let Some(data_transfer) = session.data_transfer.as_ref() else {
            return Vec::new();
        };
        if !session.can_start_data_transfer() {
            return Vec::new();
        }
        let Some(sender_role) = session.app_config.device_role() else {
            return Vec::new();
        };
        let dst_mac_address = data_transfer.dst_mac_address;
        let is_o2m_controller_broadcast = is_broadcast_address(dst_mac_address)
            && session.app_config.multi_node_mode() == Some(uci::MultiNodeMode::OneToMany)
            && session.app_config.device_type() == Some(uci::DeviceType::Controller);

        if is_o2m_controller_broadcast {
            let mut peers: Vec<Handle> = self
                .devices
                .values()
                .filter(|peer_entry| {
                    peer_entry.device.handle != device_handle
                        && peer_entry
                            .device
                            .session(session_id)
                            .is_some_and(|peer_sess| {
                                peer_sess.can_receive_data_from(sender_role)
                                    && peer_sess.app_config.device_mac_address().is_some_and(
                                        |mac| session.get_dst_mac_address().any(|a| a == mac),
                                    )
                            })
                })
                .map(|peer_entry| peer_entry.device.handle)
                .collect();
            peers.sort_unstable();
            peers
        } else {
            self.devices
                .values()
                .find(|peer_entry| {
                    peer_entry.device.handle != device_handle
                        && peer_entry.device.can_receive_data_transfer(
                            session_id,
                            dst_mac_address,
                            sender_role,
                        )
                })
                .map(|peer_entry| peer_entry.device.handle)
                .into_iter()
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::RangingMeasurement;
    use crate::test_support::{
        FiraSessionConfig, FixedEstimator, add_reset_device, start_fira_session,
    };

    const DATA_SESSION_ID: u32 = 0x4242;
    const CONTROLLER_MAC: [u8; 2] = [0x34, 0x12];
    const CONTROLLER_ADDR: u64 = 0x1234;
    const RESPONDER_MAC: [u8; 2] = [0x78, 0x56];
    const RESPONDER_ADDR: u64 = 0x5678;
    const RANGING_DURATION_MS: u32 = 200;
    const SAMPLE_MEASUREMENT: RangingMeasurement = RangingMeasurement {
        range: 210,
        azimuth: 14,
        elevation: -6,
    };

    fn start_data_session(
        pica: &mut Pica,
        session_id: u32,
        session_type: SessionType,
        role: DeviceRole,
        dev_type: DeviceType,
    ) -> Handle {
        let handle = add_reset_device(pica);
        start_fira_session(
            pica,
            handle,
            &FiraSessionConfig {
                session_id,
                session_type,
                role,
                dev_type,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToOne,
                local_mac: &CONTROLLER_MAC,
                dst_mac: Some(&RESPONDER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );
        handle
    }

    fn send_complete_data_to(
        pica: &mut Pica,
        handle: Handle,
        session_id: u32,
        dst_addr: u64,
        seq: u16,
        payload: &[u8],
    ) {
        let msg = DataMessageSnd {
            pbf: PacketBoundaryFlag::Complete,
            session_handle: session_id,
            destination_address: dst_addr,
            data_sequence_number: seq,
            application_data: payload.to_vec(),
        }
        .encode_to_vec()
        .unwrap();
        let pkt = DataPacket {
            dpf: DataPacketFormat::DataSnd,
            pbf: PacketBoundaryFlag::Complete,
            mt: MessageType::Data,
            payload: msg[HEADER_SIZE..].to_vec(),
        }
        .encode_to_vec()
        .unwrap();
        pica.handle_packet(handle, &pkt, Instant::now());
    }

    fn send_complete_data(
        pica: &mut Pica,
        handle: Handle,
        session_id: u32,
        seq: u16,
        payload: &[u8],
    ) {
        send_complete_data_to(pica, handle, session_id, RESPONDER_ADDR, seq, payload);
    }

    fn send_fragmented_data(pica: &mut Pica, dev: Handle, data: &[u8]) -> Vec<Vec<u8>> {
        let full = DataMessageSnd {
            pbf: PacketBoundaryFlag::Complete,
            session_handle: DATA_SESSION_ID,
            destination_address: RESPONDER_ADDR,
            data_sequence_number: 1,
            application_data: data.to_vec(),
        }
        .encode_to_vec()
        .unwrap();
        let chunks: Vec<&[u8]> = full[HEADER_SIZE..]
            .chunks(MAX_DATA_PACKET_PAYLOAD_SIZE)
            .collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let pbf = if idx + 1 == chunks.len() {
                PacketBoundaryFlag::Complete
            } else {
                PacketBoundaryFlag::NotComplete
            };
            let pkt = DataPacket {
                dpf: DataPacketFormat::DataSnd,
                pbf,
                mt: MessageType::Data,
                payload: chunk.to_vec(),
            }
            .encode_to_vec()
            .unwrap();
            pica.handle_packet(dev, &pkt, Instant::now());
        }
        pica.drain_packets().map(|(_, p)| p).collect()
    }

    fn take_packet<T: Packet>(packets: &mut Vec<Vec<u8>>) -> T {
        let idx = packets
            .iter()
            .position(|bytes| T::decode_full(bytes).is_ok())
            .expect("expected matching UCI packet");
        T::decode_full(&packets.remove(idx)).unwrap()
    }

    #[test]
    fn missing_peer_emits_error_data_transfer() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        send_complete_data(&mut pica, controller, DATA_SESSION_ID, 7, b"ping");
        let _ = pica.drain_packets().count();

        pica.ranging(controller, DATA_SESSION_ID);
        let mut packets: Vec<_> = pica.drain_packets().map(|(_, p)| p).collect();
        assert_eq!(
            take_packet::<SessionDataCreditNtf>(&mut packets).credit_availability,
            CreditAvailability::CreditAvailable
        );
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut packets).status,
            DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer
        );
        assert!(packets.is_empty());
    }

    #[test]
    fn data_rcv_dpf_emits_invalid_format() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let bad_pkt = DataPacket {
            dpf: DataPacketFormat::DataRcv,
            pbf: PacketBoundaryFlag::Complete,
            mt: MessageType::Data,
            payload: vec![0x01; 16],
        }
        .encode_to_vec()
        .unwrap();
        pica.handle_packet(controller, &bad_pkt, Instant::now());
        let err_pkt = pica.drain_packets().next().unwrap().1;
        assert_eq!(
            SessionDataTransferStatusNtf::decode_full(&err_pkt)
                .unwrap()
                .status,
            DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat
        );
    }

    #[test]
    fn data_send_on_ranging_only_session_emits_not_supported() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraRangingSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        send_complete_data(&mut pica, controller, DATA_SESSION_ID, 3, b"nope");
        let err_pkt = pica.drain_packets().next().unwrap().1;
        assert_eq!(
            SessionDataTransferStatusNtf::decode_full(&err_pkt)
                .unwrap()
                .status,
            DataTransferNtfStatusCode::UciDataTransferStatusSessionTypeNotSupported
        );
    }

    #[test]
    fn data_send_from_responder_delivers_to_initiator() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let initiator = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let responder = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            responder,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Responder,
                dev_type: DeviceType::Controlee,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToOne,
                local_mac: &RESPONDER_MAC,
                dst_mac: Some(&CONTROLLER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );

        send_complete_data_to(
            &mut pica,
            responder,
            DATA_SESSION_ID,
            CONTROLLER_ADDR,
            5,
            b"reply",
        );
        let credit =
            SessionDataCreditNtf::decode_full(&pica.drain_packets().next().unwrap().1).unwrap();
        assert_eq!(
            credit.credit_availability,
            CreditAvailability::CreditNotAvailable
        );

        pica.ranging(responder, DATA_SESSION_ID);
        let mut initiator_pkts = Vec::new();
        let mut responder_pkts = Vec::new();
        for (handle, pkt) in pica.drain_packets() {
            if handle == initiator {
                initiator_pkts.push(pkt);
            } else if handle == responder {
                responder_pkts.push(pkt);
            }
        }
        let rcv: DataMessageRcv = take_packet(&mut initiator_pkts);
        assert_eq!(rcv.session_handle, DATA_SESSION_ID);
        assert_eq!(rcv.source_address, RESPONDER_ADDR);
        assert_eq!(rcv.data_sequence_number, 5);
        assert_eq!(rcv.application_data, b"reply");
        assert_eq!(
            take_packet::<SessionDataCreditNtf>(&mut responder_pkts).credit_availability,
            CreditAvailability::CreditAvailable
        );
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut responder_pkts).status,
            DataTransferNtfStatusCode::UciDataTransferStatusOk
        );
    }

    #[test]
    fn data_send_from_non_twr_role_emits_rejected() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let advertiser = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Advertiser,
            DeviceType::Controller,
        );
        send_complete_data(&mut pica, advertiser, DATA_SESSION_ID, 5, b"blocked");
        let err_pkt = pica.drain_packets().next().unwrap().1;
        assert_eq!(
            SessionDataTransferStatusNtf::decode_full(&err_pkt)
                .unwrap()
                .status,
            DataTransferNtfStatusCode::UciDataTransferStatusErrorRejected
        );
    }

    #[test]
    fn data_send_does_not_deliver_to_same_role_peer() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let sender = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let same_role_peer = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            same_role_peer,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Initiator,
                dev_type: DeviceType::Controller,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToOne,
                local_mac: &RESPONDER_MAC,
                dst_mac: Some(&CONTROLLER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );

        send_complete_data(&mut pica, sender, DATA_SESSION_ID, 9, b"loop");
        let _ = pica.drain_packets().count();

        pica.ranging(sender, DATA_SESSION_ID);
        let mut sender_pkts = Vec::new();
        for (handle, pkt) in pica.drain_packets() {
            assert_ne!(
                handle, same_role_peer,
                "same-role peer must not receive data"
            );
            sender_pkts.push(pkt);
        }
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut sender_pkts).status,
            DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer
        );
    }

    #[test]
    fn data_send_oversized_fragment_emits_invalid_format() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let valid_oversized = DataMessageSnd {
            pbf: PacketBoundaryFlag::Complete,
            session_handle: DATA_SESSION_ID,
            destination_address: RESPONDER_ADDR,
            data_sequence_number: 1,
            application_data: vec![
                0x5A;
                MAX_DATA_PACKET_PAYLOAD_SIZE + 1 - DATA_MESSAGE_SND_HEADER_SIZE
            ],
        }
        .encode_to_vec()
        .unwrap();
        let oversized_pkt = DataPacket {
            dpf: DataPacketFormat::DataSnd,
            pbf: PacketBoundaryFlag::Complete,
            mt: MessageType::Data,
            payload: valid_oversized[HEADER_SIZE..].to_vec(),
        }
        .encode_to_vec()
        .unwrap();
        pica.handle_packet(controller, &oversized_pkt, Instant::now());
        let err_pkt = pica.drain_packets().next().unwrap().1;
        assert_eq!(
            SessionDataTransferStatusNtf::decode_full(&err_pkt)
                .unwrap()
                .status,
            DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat
        );
    }

    #[test]
    fn data_send_while_in_flight_emits_no_credit_available() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        send_complete_data(&mut pica, controller, DATA_SESSION_ID, 1, b"first");
        let _ = pica.drain_packets().count();

        send_complete_data(&mut pica, controller, DATA_SESSION_ID, 2, b"second");
        let err_pkt = pica.drain_packets().next().unwrap().1;
        assert_eq!(
            SessionDataTransferStatusNtf::decode_full(&err_pkt)
                .unwrap()
                .status,
            DataTransferNtfStatusCode::UciDataTransferStatusErrorNoCreditAvailable
        );
    }

    #[test]
    fn o2m_controller_broadcast_delivers_to_listed_controlees_only() {
        const PEER_A_MAC: [u8; 2] = [0x11, 0x22];
        const PEER_B_MAC: [u8; 2] = [0x33, 0x44];
        const UNLISTED_MAC: [u8; 2] = [0x55, 0x66];
        const SHORT_BROADCAST: u64 = 0xFFFF;

        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            controller,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Initiator,
                dev_type: DeviceType::Controller,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToMany,
                local_mac: &CONTROLLER_MAC,
                dst_mac: None,
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::NumberOfControlees,
                        v: vec![2],
                    },
                    AppConfigTlv {
                        cfg_id: AppConfigTlvType::DstMacAddress,
                        v: [PEER_A_MAC, PEER_B_MAC].concat(),
                    },
                ],
            },
        );

        let peer_a = start_o2m_controlee(&mut pica, &PEER_A_MAC);
        let peer_b = start_o2m_controlee(&mut pica, &PEER_B_MAC);
        let unlisted = start_o2m_controlee(&mut pica, &UNLISTED_MAC);

        send_complete_data_to(
            &mut pica,
            controller,
            DATA_SESSION_ID,
            SHORT_BROADCAST,
            11,
            b"bcast",
        );
        let _ = pica.drain_packets().count();

        pica.ranging(controller, DATA_SESSION_ID);
        let mut by_handle: std::collections::HashMap<Handle, Vec<Vec<u8>>> =
            std::collections::HashMap::new();
        for (h, pkt) in pica.drain_packets() {
            by_handle.entry(h).or_default().push(pkt);
        }

        for peer in [peer_a, peer_b] {
            let pkts = by_handle.get_mut(&peer).expect("broadcast delivery");
            let rcv: DataMessageRcv = take_packet(pkts);
            assert_eq!(rcv.session_handle, DATA_SESSION_ID);
            assert_eq!(rcv.source_address, CONTROLLER_ADDR);
            assert_eq!(rcv.data_sequence_number, 11);
            assert_eq!(rcv.application_data, b"bcast");
        }
        assert!(!by_handle.contains_key(&unlisted));

        let ctrl_pkts = by_handle.get_mut(&controller).expect("controller NTFs");
        assert_eq!(
            take_packet::<SessionDataCreditNtf>(ctrl_pkts).credit_availability,
            CreditAvailability::CreditAvailable
        );
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(ctrl_pkts).status,
            DataTransferNtfStatusCode::UciDataTransferStatusOk
        );
    }

    #[test]
    fn o2o_controller_broadcast_address_emits_error_data_transfer() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let responder = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            responder,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Responder,
                dev_type: DeviceType::Controlee,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToOne,
                local_mac: &RESPONDER_MAC,
                dst_mac: Some(&CONTROLLER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );

        send_complete_data_to(&mut pica, controller, DATA_SESSION_ID, 0xFFFF, 12, b"no");
        let _ = pica.drain_packets().count();

        pica.ranging(controller, DATA_SESSION_ID);
        let mut ctrl_pkts = Vec::new();
        for (h, pkt) in pica.drain_packets() {
            assert_ne!(h, responder, "OneToOne must not broadcast");
            ctrl_pkts.push(pkt);
        }
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut ctrl_pkts).status,
            DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer
        );
    }

    #[test]
    fn o2m_controlee_broadcast_address_emits_error_data_transfer() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            controller,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Initiator,
                dev_type: DeviceType::Controller,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToMany,
                local_mac: &CONTROLLER_MAC,
                dst_mac: Some(&RESPONDER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );
        let controlee = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            controlee,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Responder,
                dev_type: DeviceType::Controlee,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToMany,
                local_mac: &RESPONDER_MAC,
                dst_mac: Some(&CONTROLLER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );

        send_complete_data_to(&mut pica, controlee, DATA_SESSION_ID, 0xFFFF, 13, b"no");
        let _ = pica.drain_packets().count();

        pica.ranging(controlee, DATA_SESSION_ID);
        let mut clee_pkts = Vec::new();
        for (h, pkt) in pica.drain_packets() {
            assert_ne!(h, controller, "Controlee must not broadcast");
            clee_pkts.push(pkt);
        }
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut clee_pkts).status,
            DataTransferNtfStatusCode::UciDataTransferStatusErrorDataTransfer
        );
    }

    fn start_o2m_controlee(pica: &mut Pica, mac: &[u8; 2]) -> Handle {
        let handle = add_reset_device(pica);
        start_fira_session(
            pica,
            handle,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Responder,
                dev_type: DeviceType::Controlee,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToMany,
                local_mac: mac,
                dst_mac: Some(&CONTROLLER_MAC),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![],
            },
        );
        handle
    }

    #[test]
    fn o2m_controller_unicast_delivers_only_to_target() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let c2_mac = [0x9A, 0xBC];
        let controller = add_reset_device(&mut pica);
        start_fira_session(
            &mut pica,
            controller,
            &FiraSessionConfig {
                session_id: DATA_SESSION_ID,
                session_type: SessionType::FiraDataTransferSession,
                role: DeviceRole::Initiator,
                dev_type: DeviceType::Controller,
                mac_mode: MacAddressMode::Mode0,
                multi_node_mode: MultiNodeMode::OneToMany,
                local_mac: &CONTROLLER_MAC,
                dst_mac: Some(&[RESPONDER_MAC, c2_mac].concat()),
                ranging_round_usage: RangingRoundUsage::DsTwrDeferredMode,
                ranging_duration_ms: RANGING_DURATION_MS,
                extra_tlvs: vec![AppConfigTlv {
                    cfg_id: AppConfigTlvType::NumberOfControlees,
                    v: vec![2],
                }],
            },
        );
        let c1 = start_o2m_controlee(&mut pica, &RESPONDER_MAC);
        let c2 = start_o2m_controlee(&mut pica, &c2_mac);

        send_complete_data_to(
            &mut pica,
            controller,
            DATA_SESSION_ID,
            RESPONDER_ADDR,
            1,
            b"only-c1",
        );
        let _ = pica.drain_packets().count();

        pica.ranging(controller, DATA_SESSION_ID);
        let drained: Vec<_> = pica.drain_packets().collect();
        assert!(drained.iter().all(|(h, _)| *h != c2));
        let mut c1_pkts: Vec<_> = drained
            .into_iter()
            .filter_map(|(h, p)| (h == c1).then_some(p))
            .collect();
        assert_eq!(
            take_packet::<DataMessageRcv>(&mut c1_pkts).application_data,
            b"only-c1"
        );
    }

    #[test]
    fn data_send_accepts_second_message_after_delivery() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let controller = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        send_complete_data(&mut pica, controller, DATA_SESSION_ID, 1, b"first");
        let _ = pica.drain_packets().count();
        pica.ranging(controller, DATA_SESSION_ID);
        let _ = pica.drain_packets().count();

        send_complete_data(&mut pica, controller, DATA_SESSION_ID, 2, b"second");
        let mut ack: Vec<_> = pica.drain_packets().map(|(_, p)| p).collect();
        assert_eq!(
            take_packet::<SessionDataCreditNtf>(&mut ack).credit_availability,
            CreditAvailability::CreditNotAvailable
        );
    }

    #[test]
    fn data_send_below_header_size_emits_invalid_format() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let dev = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let short_pkt = DataPacket {
            dpf: DataPacketFormat::DataSnd,
            pbf: PacketBoundaryFlag::Complete,
            mt: MessageType::Data,
            payload: vec![0xAA; DATA_MESSAGE_SND_HEADER_SIZE - 1],
        }
        .encode_to_vec()
        .unwrap();
        pica.handle_packet(dev, &short_pkt, Instant::now());
        let mut out: Vec<_> = pica.drain_packets().map(|(_, p)| p).collect();
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut out).status,
            DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat
        );
    }

    #[test]
    fn data_send_header_only_is_accepted() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let dev = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let mut out = send_fragmented_data(&mut pica, dev, &[]);
        assert_eq!(
            take_packet::<SessionDataCreditNtf>(&mut out).credit_availability,
            CreditAvailability::CreditNotAvailable
        );
    }

    #[test]
    fn data_send_at_max_message_size_is_accepted() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let dev = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let out = send_fragmented_data(&mut pica, dev, &vec![0x11; MAX_DATA_MESSAGE_SIZE]);
        assert!(
            out.iter()
                .all(|p| SessionDataTransferStatusNtf::decode_full(p).is_err())
        );
        assert_eq!(
            out.iter()
                .filter_map(|p| SessionDataCreditNtf::decode_full(p).ok())
                .next_back()
                .unwrap()
                .credit_availability,
            CreditAvailability::CreditNotAvailable
        );
    }

    #[test]
    fn data_send_over_max_message_size_emits_invalid_format() {
        let mut pica = Pica::new(Box::new(FixedEstimator(SAMPLE_MEASUREMENT)));
        let dev = start_data_session(
            &mut pica,
            DATA_SESSION_ID,
            SessionType::FiraDataTransferSession,
            DeviceRole::Initiator,
            DeviceType::Controller,
        );
        let mut out = send_fragmented_data(&mut pica, dev, &vec![0x11; MAX_DATA_MESSAGE_SIZE + 1]);
        assert_eq!(
            take_packet::<SessionDataTransferStatusNtf>(&mut out).status,
            DataTransferNtfStatusCode::UciDataTransferStatusInvalidFormat
        );
    }
}
