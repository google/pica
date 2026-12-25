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

use std::collections::hash_map::Entry;
use std::time::Instant;

use pdl_runtime::Packet;

use crate::{
    MacAddress,
    app_config::AppConfig,
    packets::uci::{self, *},
    session::Session,
};

use super::{CommandOutput, Device, DeviceEffect, MAX_NUMBER_OF_CONTROLEES, MAX_SESSION};

impl Device {
    pub fn session_init(&mut self, cmd: SessionInitCmd) -> CommandOutput {
        let session_id = cmd.session_id;
        let session_type = cmd.session_type;

        tracing::debug!("[{}] Session init", self.handle);
        tracing::debug!("  session_id=0x{session_id:x}");
        tracing::debug!("  session_type={session_type:?}");

        if self.sessions.len() >= MAX_SESSION {
            return SessionInitRsp {
                status: uci::Status::ErrorMaxSessionsExceeded,
            }
            .into();
        }

        match self.sessions.entry(session_id) {
            Entry::Occupied(_) => SessionInitRsp {
                status: uci::Status::ErrorSessionDuplicate,
            }
            .into(),
            Entry::Vacant(entry) => {
                let mut session = Session::new(session_id, session_type, self.handle);
                let effects = session.init().into_iter().map(DeviceEffect::send_control);
                entry.insert(session);
                CommandOutput::with_effects(
                    SessionInitRsp {
                        status: uci::Status::Ok,
                    },
                    effects,
                )
            }
        }
    }

    pub fn session_deinit(&mut self, cmd: SessionDeinitCmd) -> CommandOutput {
        let session_id = cmd.session_token;
        tracing::debug!("[{}] Session deinit", self.handle);
        tracing::debug!("  session_id=0x{session_id:x}");

        let Some(mut session) = self.sessions.remove(&session_id) else {
            return SessionDeinitRsp {
                status: uci::Status::ErrorSessionNotExist,
            }
            .into();
        };

        let was_active = session.state == SessionState::SessionStateActive;
        let session_ntf = session
            .set_state(
                SessionState::SessionStateDeinit,
                ReasonCode::StateChangeWithSessionManagementCommands,
            )
            .map(DeviceEffect::send_control);
        let device_ntf = if was_active {
            self.on_session_deactivated()
                .map(DeviceEffect::send_control)
        } else {
            None
        };
        let effects = session_ntf.into_iter().chain(device_ntf);

        CommandOutput::with_effects(
            SessionDeinitRsp {
                status: uci::Status::Ok,
            },
            effects,
        )
    }

    pub fn session_get_count(&self, _cmd: SessionGetCountCmd) -> SessionGetCountRsp {
        tracing::debug!("[{}] Session get count", self.handle);

        SessionGetCountRsp {
            status: uci::Status::Ok,
            session_count: self.sessions.len() as u8,
        }
    }

    pub fn session_query_max_data_size_in_ranging(
        &self,
        cmd: SessionQueryMaxDataSizeInRangingCmd,
    ) -> SessionQueryMaxDataSizeInRangingRsp {
        if self.session(cmd.session_token).is_some() {
            SessionQueryMaxDataSizeInRangingRsp {
                session_token: cmd.session_token,
                status: uci::Status::Ok,
                max_data_size: MAX_DATA_PACKET_PAYLOAD_SIZE as u16,
            }
        } else {
            SessionQueryMaxDataSizeInRangingRsp {
                session_token: cmd.session_token,
                status: uci::Status::ErrorSessionNotExist,
                max_data_size: 0,
            }
        }
    }

    pub fn session_set_app_config(
        &mut self,
        cmd: SessionSetAppConfigCmd,
        now: Instant,
    ) -> CommandOutput {
        let session_handle = cmd.session_token;

        tracing::debug!(
            "[{}:0x{session_handle:x}] Session Set App Config",
            self.handle
        );

        let Some(session) = self.sessions.get_mut(&session_handle) else {
            return SessionSetAppConfigRsp {
                cfg_status: Vec::new(),
                status: uci::Status::ErrorSessionNotExist,
            }
            .into();
        };

        let valid_state = matches!(
            session.state,
            SessionState::SessionStateInit
                | SessionState::SessionStateIdle
                | SessionState::SessionStateActive
        );
        if !session.is_supported_session_type() || !valid_state {
            return SessionSetAppConfigRsp {
                status: uci::Status::Rejected,
                cfg_status: Vec::new(),
            }
            .into();
        }

        const IMMUTABLE_ACTIVE_PARAMETERS: &[AppConfigTlvType] = &[AppConfigTlvType::AoaResultReq];
        if session.state == SessionState::SessionStateActive
            && cmd
                .tlvs
                .iter()
                .any(|cfg| IMMUTABLE_ACTIVE_PARAMETERS.contains(&cfg.cfg_id))
        {
            return SessionSetAppConfigRsp {
                status: uci::Status::ErrorSessionActive,
                cfg_status: Vec::new(),
            }
            .into();
        }

        let applied = session.app_config.apply_tlvs(session.state, cmd.tlvs);

        if !applied.app_config.has_mandatory_parameters() {
            tracing::error!(
                "[{}:0x{session_handle:x}] missing mandatory APP config parameters",
                self.handle
            );
            return SessionSetAppConfigRsp {
                status: uci::Status::Rejected,
                cfg_status: Vec::new(),
            }
            .into();
        }

        if !applied.invalid_parameters.is_empty() {
            return SessionSetAppConfigRsp {
                status: uci::Status::InvalidParam,
                cfg_status: applied.invalid_parameters,
            }
            .into();
        }

        if applied.resets_ccc_sts {
            session.ccc_last_sts_index_used = None;
        }
        session.set_app_config(applied.app_config, now);
        let effects = if session.state == SessionState::SessionStateInit {
            session
                .set_state(
                    SessionState::SessionStateIdle,
                    ReasonCode::StateChangeWithSessionManagementCommands,
                )
                .map(DeviceEffect::send_control)
        } else {
            None
        };
        CommandOutput::with_effects(
            SessionSetAppConfigRsp {
                status: uci::Status::Ok,
                cfg_status: Vec::new(),
            },
            effects,
        )
    }

    pub fn session_get_app_config(&self, cmd: SessionGetAppConfigCmd) -> SessionGetAppConfigRsp {
        let session_handle = cmd.session_token;

        tracing::debug!(
            "[{}:0x{session_handle:x}] Session Get App Config",
            self.handle
        );

        let Some(session) = self.sessions.get(&session_handle) else {
            return SessionGetAppConfigRsp {
                tlvs: vec![],
                status: uci::Status::ErrorSessionNotExist,
            };
        };

        let ccc_last_sts_index_used = session.app_config.is_ccc_or_aliro().then(|| {
            session
                .ccc_last_sts_index_used
                .unwrap_or(0)
                .to_le_bytes()
                .to_vec()
        });

        let (status, tlvs) = if cmd.app_cfg.is_empty() {
            let tlvs = session
                .app_config
                .to_tlvs()
                .into_iter()
                .chain(ccc_last_sts_index_used.map(|v| AppConfigTlv {
                    cfg_id: AppConfigTlvType::CccLastIndexUsed,
                    v,
                }))
                .collect();
            (uci::Status::Ok, tlvs)
        } else {
            let mut valid_parameters = vec![];
            let mut invalid_parameters = vec![];
            for id in cmd.app_cfg {
                let value = if id == AppConfigTlvType::CccLastIndexUsed {
                    ccc_last_sts_index_used.clone()
                } else {
                    session.app_config.get(id).map(|v| v.to_vec())
                };
                match value {
                    Some(v) => valid_parameters.push(AppConfigTlv { cfg_id: id, v }),
                    None => invalid_parameters.push(AppConfigTlv {
                        cfg_id: id,
                        v: vec![],
                    }),
                }
            }

            if invalid_parameters.is_empty() {
                (uci::Status::Ok, valid_parameters)
            } else {
                (uci::Status::InvalidParam, invalid_parameters)
            }
        };

        SessionGetAppConfigRsp { status, tlvs }
    }

    pub fn session_get_state(&self, cmd: SessionGetStateCmd) -> SessionGetStateRsp {
        let session_handle = cmd.session_token;

        tracing::debug!("[{}:0x{session_handle:x}] Session Get State", self.handle);

        let Some(session) = self.sessions.get(&session_handle) else {
            return SessionGetStateRsp {
                session_state: SessionState::SessionStateInit,
                status: uci::Status::ErrorSessionNotExist,
            };
        };

        SessionGetStateRsp {
            status: uci::Status::Ok,
            session_state: session.state,
        }
    }

    pub fn session_update_controller_multicast_list(
        &mut self,
        cmd: SessionUpdateControllerMulticastListCmd,
    ) -> CommandOutput {
        let session_handle = cmd.session_token;

        tracing::debug!(
            "[{}:0x{session_handle:x}] Session Update Controller Multicast List",
            self.handle
        );

        let Some(session) = self.sessions.get_mut(&session_handle) else {
            return SessionUpdateControllerMulticastListRsp {
                status: uci::Status::ErrorSessionNotExist,
                controlee_status: vec![],
            }
            .into();
        };

        let valid_session = matches!(
            session.state,
            SessionState::SessionStateActive | SessionState::SessionStateIdle
        ) && session.app_config.device_type() == Some(DeviceType::Controller)
            && session.app_config.multi_node_mode() == Some(MultiNodeMode::OneToMany)
            && session.app_config.mac_address_mode() == MacAddressMode::Mode0;
        if !valid_session {
            return SessionUpdateControllerMulticastListRsp {
                status: uci::Status::Rejected,
                controlee_status: vec![],
            }
            .into();
        }

        let Some(controlees) = cmd.controlee_short_addresses() else {
            return SessionUpdateControllerMulticastListRsp {
                status: uci::Status::SyntaxError,
                controlee_status: vec![],
            }
            .into();
        };

        let mut dst_addresses: Vec<MacAddress> = session.app_config.dst_mac_address().collect();
        let mut result = match cmd.action {
            UpdateMulticastListAction::RemoveControlee => {
                session.remove_multicast_controlees(&mut dst_addresses, &controlees)
            }
            UpdateMulticastListAction::AddControlee
            | UpdateMulticastListAction::AddControleeWithShortSubSessionKey
            | UpdateMulticastListAction::AddControleeWithExtendedSubSessionKey => {
                match session.add_multicast_controlees(cmd.action, &mut dst_addresses, &controlees)
                {
                    Ok(result) => result,
                    Err(status) => {
                        return SessionUpdateControllerMulticastListRsp {
                            status,
                            controlee_status: vec![],
                        }
                        .into();
                    }
                }
            }
        };

        session
            .app_config
            .set_number_of_controlees(dst_addresses.len() as u8);
        session.app_config.set_dst_mac_address(&dst_addresses);

        // If the multicast list becomes empty, the UWBS shall move the session to
        // SESSION_STATE_IDLE by sending the SESSION_STATUS_NTF with Reason Code
        // set to ERROR_INVALID_NUM_OF_CONTROLEES.
        let deactivated =
            dst_addresses.is_empty() && session.state == SessionState::SessionStateActive;
        if deactivated {
            session.stop_ranging();
            result.effects.extend(
                session
                    .set_state(
                        SessionState::SessionStateIdle,
                        ReasonCode::ErrorInvalidNumOfControlees,
                    )
                    .map(DeviceEffect::send_control),
            );
        }

        if !result.controlee_status_ntf.is_empty() {
            result.effects.push(DeviceEffect::send_control(
                SessionUpdateControllerMulticastListNtf {
                    controlee_status: result.controlee_status_ntf,
                    session_token: session_handle,
                },
            ));
        }

        if deactivated {
            result.effects.extend(
                self.on_session_deactivated()
                    .map(DeviceEffect::send_control),
            );
        }

        let controlee_status = if result.status == uci::Status::Ok {
            vec![]
        } else {
            result.controlee_status_rsp
        };

        CommandOutput::with_effects(
            SessionUpdateControllerMulticastListRsp {
                status: result.status,
                controlee_status,
            },
            result.effects,
        )
    }
}

struct AppliedAppConfig {
    app_config: AppConfig,
    invalid_parameters: Vec<AppConfigStatus>,
    resets_ccc_sts: bool,
}

struct CrossParamValidationFlags {
    has_near: bool,
    has_far: bool,
    has_ranging_duration: bool,
    has_responder_slot_index: bool,
    has_slots_per_rr: bool,
    has_device_role: bool,
}

impl CrossParamValidationFlags {
    fn from_tlvs(tlvs: &[AppConfigTlv]) -> Self {
        Self {
            has_near: tlvs
                .iter()
                .any(|cfg| cfg.cfg_id == AppConfigTlvType::NearProximityConfig),
            has_far: tlvs
                .iter()
                .any(|cfg| cfg.cfg_id == AppConfigTlvType::FarProximityConfig),
            has_ranging_duration: tlvs
                .iter()
                .any(|cfg| cfg.cfg_id == AppConfigTlvType::RangingDuration),
            has_responder_slot_index: tlvs
                .iter()
                .any(|cfg| cfg.cfg_id == AppConfigTlvType::ResponderSlotIndex),
            has_slots_per_rr: tlvs
                .iter()
                .any(|cfg| cfg.cfg_id == AppConfigTlvType::SlotsPerRr),
            has_device_role: tlvs
                .iter()
                .any(|cfg| cfg.cfg_id == AppConfigTlvType::DeviceRole),
        }
    }
}

impl AppConfig {
    fn apply_tlvs(&self, session_state: SessionState, tlvs: Vec<AppConfigTlv>) -> AppliedAppConfig {
        let mut app_config = self.clone();
        let mut invalid_parameters = Vec::new();
        let resets_ccc_sts = tlvs
            .iter()
            .any(|cfg| cfg.cfg_id == AppConfigTlvType::StsIndex);
        let flags = CrossParamValidationFlags::from_tlvs(&tlvs);

        // Defer DeviceMacAddress and DstMacAddress so MacAddressMode and
        // NumberOfControlees take effect first regardless of TLV order in the command.
        let (deferred_tlvs, immediate_tlvs): (Vec<_>, Vec<_>) = tlvs.into_iter().partition(|cfg| {
            matches!(
                cfg.cfg_id,
                AppConfigTlvType::DeviceMacAddress | AppConfigTlvType::DstMacAddress
            )
        });
        for cfg in immediate_tlvs.into_iter().chain(deferred_tlvs) {
            if app_config.set(cfg.cfg_id, &cfg.v).is_err() {
                invalid_parameters.push(AppConfigStatus {
                    cfg_id: cfg.cfg_id,
                    status: uci::Status::InvalidParam,
                });
            }
        }

        app_config.validate_cross_params(session_state, &flags, &mut invalid_parameters);

        AppliedAppConfig {
            app_config,
            invalid_parameters,
            resets_ccc_sts,
        }
    }

    fn validate_cross_params(
        &self,
        session_state: SessionState,
        flags: &CrossParamValidationFlags,
        invalid_parameters: &mut Vec<AppConfigStatus>,
    ) {
        let proximity_already_invalid = invalid_parameters.iter().any(|p| {
            matches!(
                p.cfg_id,
                AppConfigTlvType::NearProximityConfig | AppConfigTlvType::FarProximityConfig
            )
        });
        if !self.has_valid_proximity_bounds() && !proximity_already_invalid {
            if flags.has_near {
                invalid_parameters.push(AppConfigStatus {
                    cfg_id: AppConfigTlvType::NearProximityConfig,
                    status: uci::Status::InvalidParam,
                });
            }
            if flags.has_far {
                invalid_parameters.push(AppConfigStatus {
                    cfg_id: AppConfigTlvType::FarProximityConfig,
                    status: uci::Status::InvalidParam,
                });
            }
        }

        let ranging_duration_already_invalid = invalid_parameters
            .iter()
            .any(|p| p.cfg_id == AppConfigTlvType::RangingDuration);
        if session_state == SessionState::SessionStateActive
            && flags.has_ranging_duration
            && self.ranging_duration() == 0
            && !ranging_duration_already_invalid
        {
            invalid_parameters.push(AppConfigStatus {
                cfg_id: AppConfigTlvType::RangingDuration,
                status: uci::Status::InvalidParam,
            });
        }

        let slot_already_invalid = invalid_parameters.iter().any(|p| {
            matches!(
                p.cfg_id,
                AppConfigTlvType::ResponderSlotIndex
                    | AppConfigTlvType::SlotsPerRr
                    | AppConfigTlvType::DeviceRole
            )
        });
        if session_state == SessionState::SessionStateActive
            && self.has_invalid_responder_slot()
            && !slot_already_invalid
        {
            invalid_parameters.extend(
                [
                    (
                        flags.has_responder_slot_index,
                        AppConfigTlvType::ResponderSlotIndex,
                    ),
                    (flags.has_slots_per_rr, AppConfigTlvType::SlotsPerRr),
                    (flags.has_device_role, AppConfigTlvType::DeviceRole),
                ]
                .into_iter()
                .filter_map(|(present, cfg_id)| {
                    present.then_some(AppConfigStatus {
                        cfg_id,
                        status: uci::Status::InvalidParam,
                    })
                }),
            );
        }
    }
}

struct MulticastUpdateResult {
    status: uci::Status,
    controlee_status_rsp: Vec<ControleeStatus>,
    controlee_status_ntf: Vec<ControleeStatus>,
    effects: Vec<DeviceEffect>,
}

impl SessionUpdateControllerMulticastListCmd {
    fn controlee_short_addresses(&self) -> Option<Vec<[u8; 2]>> {
        match self.action {
            UpdateMulticastListAction::AddControlee
            | UpdateMulticastListAction::RemoveControlee => {
                SessionUpdateControllerMulticastListCmdPayload::decode_full(&self.payload)
                    .ok()
                    .map(|p| p.controlees.into_iter().map(|c| c.short_address).collect())
            }
            UpdateMulticastListAction::AddControleeWithShortSubSessionKey => {
                SessionUpdateControllerMulticastListCmd_2_0_16_Byte_Payload::decode_full(
                    &self.payload,
                )
                .ok()
                .map(|p| p.controlees.into_iter().map(|c| c.short_address).collect())
            }
            UpdateMulticastListAction::AddControleeWithExtendedSubSessionKey => {
                SessionUpdateControllerMulticastListCmd_2_0_32_Byte_Payload::decode_full(
                    &self.payload,
                )
                .ok()
                .map(|p| p.controlees.into_iter().map(|c| c.short_address).collect())
            }
        }
    }
}

impl Session {
    fn add_multicast_controlees(
        &self,
        action: UpdateMulticastListAction,
        dst_addresses: &mut Vec<MacAddress>,
        controlees: &[[u8; 2]],
    ) -> Result<MulticastUpdateResult, uci::Status> {
        let requires_subsession_key = matches!(
            action,
            UpdateMulticastListAction::AddControleeWithShortSubSessionKey
                | UpdateMulticastListAction::AddControleeWithExtendedSubSessionKey
        );
        if requires_subsession_key
            && self.app_config.sts_config() != uci::StsConfig::ProvisionedForResponderSubSessionKey
        {
            // If Action is 0x02 or 0x03 for STS_CONFIG values other than 0x04, the UWBS shall
            // return SESSION_UPDATE_CONTROLLER_MULTICAST_LIST_NTF with Status set to
            // STATUS_ERROR_SUB_SESSION_KEY_NOT_APPLICABLE for each Controlee in the Controlee
            // List.
            let statuses: Vec<_> = controlees
                .iter()
                .map(|&mac_address| ControleeStatus {
                    mac_address,
                    status: MulticastUpdateStatus::ErrorSubSessionKeyNotApplicable,
                })
                .collect();
            let status = if statuses.is_empty() {
                uci::Status::Ok
            } else {
                uci::Status::Failed
            };
            return Ok(MulticastUpdateResult {
                status,
                controlee_status_rsp: statuses.clone(),
                controlee_status_ntf: statuses,
                effects: Vec::new(),
            });
        }

        if !controlees.is_empty() && dst_addresses.len() >= MAX_NUMBER_OF_CONTROLEES {
            return Err(uci::Status::ErrorMulticastListFull);
        }

        let mut status = uci::Status::Ok;
        let mut controlee_status_rsp = Vec::with_capacity(controlees.len());
        for &short_address in controlees {
            let address = MacAddress::Short(short_address);
            let update_status = if dst_addresses.contains(&address) {
                status = uci::Status::Failed;
                MulticastUpdateStatus::ErrorAddressAlreadyPresent
            } else if dst_addresses.len() == MAX_NUMBER_OF_CONTROLEES {
                status = uci::Status::Failed;
                MulticastUpdateStatus::ErrorMulticastListFull
            } else {
                dst_addresses.push(address);
                MulticastUpdateStatus::OkMulticastListUpdate
            };
            controlee_status_rsp.push(ControleeStatus {
                mac_address: short_address,
                status: update_status,
            });
        }

        Ok(MulticastUpdateResult {
            status,
            controlee_status_rsp,
            controlee_status_ntf: Vec::new(),
            effects: Vec::new(),
        })
    }

    fn remove_multicast_controlees(
        &self,
        dst_addresses: &mut Vec<MacAddress>,
        controlees: &[[u8; 2]],
    ) -> MulticastUpdateResult {
        let attempt_count = self.app_config.in_band_termination_attempt_count();
        let is_active = self.state == SessionState::SessionStateActive;
        let mut status = uci::Status::Ok;
        let mut controlee_status_rsp = Vec::with_capacity(controlees.len());
        let mut controlee_status_ntf = Vec::new();
        let mut effects = Vec::new();

        for &short_address in controlees {
            let address = MacAddress::Short(short_address);
            let update_status = if dst_addresses.contains(&address) {
                dst_addresses.retain(|value| *value != address);
                // If IN_BAND_TERMINATION_ATTEMPT_COUNT is not equal to 0x00, then the UWBS shall
                // transmit the RCM with the "Stop Ranging" bit set to '1' for
                // IN_BAND_TERMINATION_ATTEMPT_COUNT times to the corresponding Controlee.
                if attempt_count != 0 {
                    effects.push(DeviceEffect::StopControleeRanging {
                        mac_address: address,
                        session_id: self.id,
                    });
                }
                // When Action is Delete (0x01) while SESSION_STATE_ACTIVE, report
                // STATUS_OK_MULTICAST_LIST_UPDATE in SESSION_UPDATE_CONTROLLER_MULTICAST_LIST_NTF
                // for each controlee that was present in the multicast list.
                if is_active {
                    controlee_status_ntf.push(ControleeStatus {
                        mac_address: short_address,
                        status: MulticastUpdateStatus::OkMulticastListUpdate,
                    });
                }
                MulticastUpdateStatus::OkMulticastListUpdate
            } else {
                status = uci::Status::Failed;
                MulticastUpdateStatus::ErrorAddressNotFound
            };
            controlee_status_rsp.push(ControleeStatus {
                mac_address: short_address,
                status: update_status,
            });
        }

        MulticastUpdateResult {
            status,
            controlee_status_rsp,
            controlee_status_ntf,
            effects,
        }
    }
}
