use std::{collections::HashMap, ops::RangeInclusive};

use bytes::Bytes;
use pdl_runtime::Packet;
use thiserror::Error;

use crate::MacAddress;
use crate::dl_tdoa::DlTdoaAnchorLocation;
use crate::packets::uci;

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum AppConfigError {
    #[error("invalid {id:?} length: expected {expected}, got {actual}")]
    InvalidLength {
        id: uci::AppConfigTlvType,
        expected: usize,
        actual: usize,
    },
    #[error("invalid {id:?} length: expected 16 or 32, got {actual}")]
    InvalidKeyLength {
        id: uci::AppConfigTlvType,
        actual: usize,
    },
    #[error("invalid CccHopModeKey length: expected 4 or 16, got {actual}")]
    InvalidCccHopModeKeyLength { actual: usize },
    #[error("invalid {id:?} enum value: {value:#x}")]
    InvalidEnumValue {
        id: uci::AppConfigTlvType,
        value: u8,
    },
    #[error("{id:?} value out of allowed range")]
    OutOfRange { id: uci::AppConfigTlvType },
    #[error("mac_address_mode {0:?} is not supported")]
    UnsupportedMacAddressMode(uci::MacAddressMode),
    #[error("ranging_round_usage {0:?} is not supported")]
    UnsupportedRangingRoundUsage(uci::RangingRoundUsage),
    #[error("unsupported app config parameter {0:?}")]
    UnsupportedParameter(uci::AppConfigTlvType),
}

const DEFAULT_STS_CONFIG: uci::StsConfig = uci::StsConfig::Static;
const DEFAULT_CHANNEL_NUMBER: uci::ChannelNumber = uci::ChannelNumber::ChannelNumber9;
const DEFAULT_NUMBER_OF_CONTROLEES: u8 = 1;
const DEFAULT_SLOT_DURATION: u16 = 2400;
const DEFAULT_SLOTS_PER_RR: u8 = 25;
const DEFAULT_RESPONDER_SLOT_INDEX: u8 = 1;
const DEFAULT_RANGING_DURATION: u32 = 200;
const DEFAULT_SESSION_INFO_NTF_CONFIG: uci::SessionInfoNtfConfig =
    uci::SessionInfoNtfConfig::Enable;
const DEFAULT_NEAR_PROXIMITY_CONFIG: u16 = 0;
const DEFAULT_FAR_PROXIMITY_CONFIG: u16 = 20000;
const DEFAULT_MAC_ADDRESS_MODE: uci::MacAddressMode = uci::MacAddressMode::Mode0;
const DEFAULT_IN_BAND_TERMINATION_ATTEMPT_COUNT: u8 = 1;
const DEFAULT_MAX_NUMBER_OF_MEASUREMENTS: u16 = 0;
const DEFAULT_SESSION_DATA_TRANSFER_STATUS_NTF_CONFIG: uci::SessionDataTransferStatusNtfConfig =
    uci::SessionDataTransferStatusNtfConfig::Disable;
const DEFAULT_SUSPEND_RANGING_ROUNDS: uci::SuspendRangingRounds =
    uci::SuspendRangingRounds::Disable;
const DEFAULT_RSSI_REPORTING: uci::RssiReporting = uci::RssiReporting::Disable;
const DEFAULT_DATA_REPETITION_COUNT: u8 = 0;
const DEFAULT_BLOCK_STRIDE_LENGTH: u8 = 0;
const DEFAULT_AOA_RESULT_REQ: uci::AoaResultReq = uci::AoaResultReq::AoaEnabled;
const Q9_7_AZIMUTH_MAX: i16 = 180 * 128;
const Q9_7_ELEVATION_MAX: i16 = 90 * 128;

const DEFAULT_AOA_BOUNDS: AoaBounds = AoaBounds {
    min_azimuth: -Q9_7_AZIMUTH_MAX,
    max_azimuth: Q9_7_AZIMUTH_MAX,
    min_elevation: -Q9_7_ELEVATION_MAX,
    max_elevation: Q9_7_ELEVATION_MAX,
};
const DEFAULT_AOA_BOUND_CONFIG: [u8; 8] = DEFAULT_AOA_BOUNDS.to_le_bytes();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AoaBounds {
    min_azimuth: i16,
    max_azimuth: i16,
    min_elevation: i16,
    max_elevation: i16,
}

impl TryFrom<[u8; 8]> for AoaBounds {
    type Error = ();

    fn try_from(
        [
            min_az_lo,
            min_az_hi,
            max_az_lo,
            max_az_hi,
            min_el_lo,
            min_el_hi,
            max_el_lo,
            max_el_hi,
        ]: [u8; 8],
    ) -> Result<Self, Self::Error> {
        let bounds = Self {
            min_azimuth: i16::from_le_bytes([min_az_lo, min_az_hi]),
            max_azimuth: i16::from_le_bytes([max_az_lo, max_az_hi]),
            min_elevation: i16::from_le_bytes([min_el_lo, min_el_hi]),
            max_elevation: i16::from_le_bytes([max_el_lo, max_el_hi]),
        };
        let az_range = -Q9_7_AZIMUTH_MAX..=Q9_7_AZIMUTH_MAX;
        let el_range = -Q9_7_ELEVATION_MAX..=Q9_7_ELEVATION_MAX;
        let az_valid = az_range.contains(&bounds.min_azimuth)
            && az_range.contains(&bounds.max_azimuth)
            && bounds.min_azimuth <= bounds.max_azimuth;
        let el_valid = el_range.contains(&bounds.min_elevation)
            && el_range.contains(&bounds.max_elevation)
            && bounds.min_elevation <= bounds.max_elevation;
        if !az_valid || !el_valid {
            return Err(());
        }
        Ok(bounds)
    }
}

impl AoaBounds {
    const fn to_le_bytes(self) -> [u8; 8] {
        let [min_az_lo, min_az_hi] = self.min_azimuth.to_le_bytes();
        let [max_az_lo, max_az_hi] = self.max_azimuth.to_le_bytes();
        let [min_el_lo, min_el_hi] = self.min_elevation.to_le_bytes();
        let [max_el_lo, max_el_hi] = self.max_elevation.to_le_bytes();
        [
            min_az_lo, min_az_hi, max_az_lo, max_az_hi, min_el_lo, min_el_hi, max_el_lo, max_el_hi,
        ]
    }

    fn contains(&self, azimuth: i16, elevation: i16, req: uci::AoaResultReq) -> bool {
        match req {
            uci::AoaResultReq::AoaDisabled => false,
            uci::AoaResultReq::AoaEnabled => {
                (self.min_azimuth..=self.max_azimuth).contains(&azimuth)
                    && (self.min_elevation..=self.max_elevation).contains(&elevation)
            }
            uci::AoaResultReq::AoaEnabledAzimuthOnly => {
                (self.min_azimuth..=self.max_azimuth).contains(&azimuth)
            }
            uci::AoaResultReq::AoaEnabledElevationOnly => {
                (self.min_elevation..=self.max_elevation).contains(&elevation)
            }
        }
    }
}
const DEFAULT_CCC_TLVS: [(uci::AppConfigTlvType, Bytes); 4] = [
    (
        uci::AppConfigTlvType::RangingDuration,
        Bytes::from_static(const { &96u32.to_le_bytes() }),
    ),
    (
        uci::AppConfigTlvType::SessionInfoNtfConfig,
        Bytes::from_static(&[uci::SessionInfoNtfConfig::Disable as u8]),
    ),
    (uci::AppConfigTlvType::SlotsPerRr, Bytes::from_static(&[6])),
    (
        uci::AppConfigTlvType::CccHopModeKey,
        Bytes::from_static(&[0, 0, 0, 0]),
    ),
];

/// [UCI] 8.3 Application Configuration Parameters.
/// The configuration is initially filled with default values from the
/// specification.
/// See [UCI] Table 45: APP Configuration Parameters IDs
/// for the format of each parameter and the default value.
/// Mandatory APP configuration parameters are declared as optional,
/// and must be set before moving the session from SESSION_STATE_INIT to
/// SESSION_STATE_IDLE.
#[derive(Clone, PartialEq, Eq)]
pub struct AppConfig {
    session_type: uci::SessionType,
    tlvs: HashMap<uci::AppConfigTlvType, Bytes>,
}

impl AppConfig {
    fn try_parse_bytes(
        id: uci::AppConfigTlvType,
        value: &[u8],
        expected: usize,
    ) -> Result<Bytes, AppConfigError> {
        if value.len() != expected {
            return Err(AppConfigError::InvalidLength {
                id,
                expected,
                actual: value.len(),
            });
        }
        Ok(Bytes::copy_from_slice(value))
    }

    fn try_parse_u8(id: uci::AppConfigTlvType, value: &[u8]) -> Result<u8, AppConfigError> {
        let &[byte] = value else {
            return Err(AppConfigError::InvalidLength {
                id,
                expected: 1,
                actual: value.len(),
            });
        };
        Ok(byte)
    }

    fn try_parse_enum<T: TryFrom<u8, Error = u8>>(
        id: uci::AppConfigTlvType,
        value: &[u8],
    ) -> Result<Bytes, AppConfigError> {
        let byte = Self::try_parse_u8(id, value)?;
        T::try_from(byte).map_err(|value| AppConfigError::InvalidEnumValue { id, value })?;
        Ok(Bytes::copy_from_slice(value))
    }

    fn try_parse_bool(id: uci::AppConfigTlvType, value: &[u8]) -> Result<Bytes, AppConfigError> {
        match Self::try_parse_u8(id, value)? {
            0 | 1 => Ok(Bytes::copy_from_slice(value)),
            byte => Err(AppConfigError::InvalidEnumValue { id, value: byte }),
        }
    }

    fn try_parse_u8_range(
        id: uci::AppConfigTlvType,
        value: &[u8],
        range: RangeInclusive<u8>,
    ) -> Result<Bytes, AppConfigError> {
        let byte = Self::try_parse_u8(id, value)?;
        if !range.contains(&byte) {
            return Err(AppConfigError::OutOfRange { id });
        }
        Ok(Bytes::copy_from_slice(value))
    }

    fn try_parse_u16(id: uci::AppConfigTlvType, value: &[u8]) -> Result<Bytes, AppConfigError> {
        Self::try_parse_bytes(id, value, size_of::<u16>())
    }

    fn try_parse_u32(id: uci::AppConfigTlvType, value: &[u8]) -> Result<Bytes, AppConfigError> {
        Self::try_parse_bytes(id, value, size_of::<u32>())
    }

    fn try_parse_u64(id: uci::AppConfigTlvType, value: &[u8]) -> Result<Bytes, AppConfigError> {
        Self::try_parse_bytes(id, value, size_of::<u64>())
    }

    fn try_parse_aoa_bound_config(
        id: uci::AppConfigTlvType,
        value: &[u8],
    ) -> Result<Bytes, AppConfigError> {
        let bytes = <[u8; 8]>::try_from(value).map_err(|_| AppConfigError::InvalidLength {
            id,
            expected: 8,
            actual: value.len(),
        })?;
        AoaBounds::try_from(bytes).map_err(|()| AppConfigError::OutOfRange { id })?;
        Ok(Bytes::copy_from_slice(value))
    }

    pub fn new(session_type: uci::SessionType) -> Self {
        let mut tlvs = HashMap::from([
            (
                uci::AppConfigTlvType::ChannelNumber,
                Bytes::from_static(&[DEFAULT_CHANNEL_NUMBER as u8]),
            ),
            (
                uci::AppConfigTlvType::NumberOfControlees,
                Bytes::from_static(&[DEFAULT_NUMBER_OF_CONTROLEES]),
            ),
            (
                uci::AppConfigTlvType::SlotDuration,
                Bytes::from_static(const { &DEFAULT_SLOT_DURATION.to_le_bytes() }),
            ),
            (
                uci::AppConfigTlvType::StsIndex,
                Bytes::from_static(const { &0u32.to_le_bytes() }),
            ),
            (
                uci::AppConfigTlvType::NearProximityConfig,
                Bytes::from_static(const { &DEFAULT_NEAR_PROXIMITY_CONFIG.to_le_bytes() }),
            ),
            (
                uci::AppConfigTlvType::FarProximityConfig,
                Bytes::from_static(const { &DEFAULT_FAR_PROXIMITY_CONFIG.to_le_bytes() }),
            ),
            (
                uci::AppConfigTlvType::PreambleCodeIndex,
                Bytes::from_static(&[10]),
            ),
            (
                uci::AppConfigTlvType::AoaBoundConfig,
                Bytes::from_static(&DEFAULT_AOA_BOUND_CONFIG),
            ),
            (
                uci::AppConfigTlvType::UwbInitiationTime,
                Bytes::from_static(&[0u8; 8]),
            ),
            (
                uci::AppConfigTlvType::HoppingMode,
                Bytes::from_static(&[uci::HoppingMode::Disable as u8]),
            ),
        ]);

        match session_type {
            uci::SessionType::FiraRangingSession
            | uci::SessionType::FiraRangingAndInBandDataSession
            | uci::SessionType::FiraDataTransferSession
            | uci::SessionType::FiraRangingOnlyPhase
            | uci::SessionType::FiraInBandDataPhase
            | uci::SessionType::FiraRangingWithDataPhase => tlvs.extend([
                (
                    uci::AppConfigTlvType::RangingDuration,
                    Bytes::from_static(const { &DEFAULT_RANGING_DURATION.to_le_bytes() }),
                ),
                (
                    uci::AppConfigTlvType::SessionInfoNtfConfig,
                    Bytes::from_static(&[DEFAULT_SESSION_INFO_NTF_CONFIG as u8]),
                ),
                (
                    uci::AppConfigTlvType::SlotsPerRr,
                    Bytes::from_static(&[DEFAULT_SLOTS_PER_RR]),
                ),
                (
                    uci::AppConfigTlvType::StsConfig,
                    Bytes::from_static(&[DEFAULT_STS_CONFIG as u8]),
                ),
                (uci::AppConfigTlvType::DstMacAddress, Bytes::new()),
                (
                    uci::AppConfigTlvType::MacFcsType,
                    Bytes::from_static(&[uci::MacFcsType::Crc16 as u8]),
                ),
                // The default is 0x03 when Time Scheduled Ranging is used,
                // 0x06 when Contention-based Ranging is used.
                (
                    uci::AppConfigTlvType::RangingRoundControl,
                    Bytes::from_static(&[0x06]),
                ),
                (
                    uci::AppConfigTlvType::AoaResultReq,
                    Bytes::from_static(&[DEFAULT_AOA_RESULT_REQ as u8]),
                ),
                (
                    uci::AppConfigTlvType::RframeConfig,
                    Bytes::from_static(&[uci::RframeConfig::Sp3 as u8]),
                ),
                (
                    uci::AppConfigTlvType::RssiReporting,
                    Bytes::from_static(&[DEFAULT_RSSI_REPORTING as u8]),
                ),
                (uci::AppConfigTlvType::SfdId, Bytes::from_static(&[2])),
                (
                    uci::AppConfigTlvType::PsduDataRate,
                    Bytes::from_static(&[uci::PsduDataRate::DataRate6m81 as u8]),
                ),
                (
                    uci::AppConfigTlvType::PreambleDuration,
                    Bytes::from_static(&[uci::PreambleDuration::Duration64Symbols as u8]),
                ),
                (
                    uci::AppConfigTlvType::LinkLayerMode,
                    Bytes::from_static(&[uci::LinkLayerMode::BypassMode as u8]),
                ),
                (
                    uci::AppConfigTlvType::DataRepetitionCount,
                    Bytes::from_static(&[DEFAULT_DATA_REPETITION_COUNT]),
                ),
                (
                    uci::AppConfigTlvType::RangingTimeStruct,
                    Bytes::from_static(&[uci::RangingTimeStruct::BlockBasedScheduling as u8]),
                ),
                (
                    uci::AppConfigTlvType::PrfMode,
                    Bytes::from_static(&[uci::PrfMode::BprfMode as u8]),
                ),
                (
                    uci::AppConfigTlvType::TxJitterWindowSize,
                    Bytes::from_static(&[0]),
                ),
                (
                    uci::AppConfigTlvType::KeyRotation,
                    Bytes::from_static(&[uci::KeyRotation::Disable as u8]),
                ),
                (
                    uci::AppConfigTlvType::KeyRotationRate,
                    Bytes::from_static(&[0]),
                ),
                (
                    uci::AppConfigTlvType::SessionPriority,
                    Bytes::from_static(&[50]),
                ),
                (
                    uci::AppConfigTlvType::MacAddressMode,
                    Bytes::from_static(&[DEFAULT_MAC_ADDRESS_MODE as u8]),
                ),
                (
                    uci::AppConfigTlvType::VendorId,
                    Bytes::from_static(const { &0u16.to_le_bytes() }),
                ),
                (
                    uci::AppConfigTlvType::StaticStsIv,
                    Bytes::from_static(&[0u8; 6]),
                ),
                (
                    uci::AppConfigTlvType::NumberOfStsSegments,
                    Bytes::from_static(&[1]),
                ),
                (
                    uci::AppConfigTlvType::MaxRrRetry,
                    Bytes::from_static(const { &0u16.to_le_bytes() }),
                ),
                (
                    uci::AppConfigTlvType::BlockStrideLength,
                    Bytes::from_static(&[DEFAULT_BLOCK_STRIDE_LENGTH]),
                ),
                (
                    uci::AppConfigTlvType::ResultReportConfig,
                    Bytes::from_static(&[0x01]),
                ),
                (
                    uci::AppConfigTlvType::InBandTerminationAttemptCount,
                    Bytes::from_static(&[DEFAULT_IN_BAND_TERMINATION_ATTEMPT_COUNT]),
                ),
                (
                    uci::AppConfigTlvType::SubSessionId,
                    Bytes::from_static(const { &0u32.to_le_bytes() }),
                ),
                (
                    uci::AppConfigTlvType::BprfPhrDataRate,
                    Bytes::from_static(&[uci::BprfPhrDataRate::DataRate850k as u8]),
                ),
                (
                    uci::AppConfigTlvType::MaxNumberOfMeasurements,
                    Bytes::from_static(const { &DEFAULT_MAX_NUMBER_OF_MEASUREMENTS.to_le_bytes() }),
                ),
                (
                    uci::AppConfigTlvType::StsLength,
                    Bytes::from_static(&[uci::StsLength::Length64Symbols as u8]),
                ),
                (
                    uci::AppConfigTlvType::SuspendRangingRounds,
                    Bytes::from_static(&[DEFAULT_SUSPEND_RANGING_ROUNDS as u8]),
                ),
                (
                    uci::AppConfigTlvType::SecureRangingNefaLevel,
                    Bytes::from_static(&[0]),
                ),
                (
                    uci::AppConfigTlvType::SecureRangingCswLength,
                    Bytes::from_static(&[4]),
                ),
                (
                    uci::AppConfigTlvType::MinFramesPerRr,
                    Bytes::from_static(&[4]),
                ),
                (
                    uci::AppConfigTlvType::MtuSize,
                    Bytes::from_static(const { &0u16.to_le_bytes() }),
                ),
                (
                    uci::AppConfigTlvType::InterFrameInterval,
                    Bytes::from_static(&[1]),
                ),
                (uci::AppConfigTlvType::SessionKey, Bytes::new()),
                (uci::AppConfigTlvType::SubSessionKey, Bytes::new()),
                (
                    uci::AppConfigTlvType::SessionDataTransferStatusNtfConfig,
                    Bytes::from_static(&[DEFAULT_SESSION_DATA_TRANSFER_STATUS_NTF_CONFIG as u8]),
                ),
                (
                    uci::AppConfigTlvType::SessionTimeBase,
                    Bytes::from_static(&[0u8; 9]),
                ),
                (
                    uci::AppConfigTlvType::ApplicationDataEndpoint,
                    Bytes::from_static(&[0]),
                ),
            ]),
            uci::SessionType::Ccc => tlvs.extend(DEFAULT_CCC_TLVS),
            uci::SessionType::Aliro => tlvs.extend(DEFAULT_CCC_TLVS.into_iter().chain([(
                uci::AppConfigTlvType::AliroMacMode,
                Bytes::from_static(&[0]),
            )])),
            uci::SessionType::DeviceTestMode => {
                return Self {
                    session_type,
                    tlvs: HashMap::new(),
                };
            }
        }

        Self { session_type, tlvs }
    }

    pub fn is_ccc_or_aliro(&self) -> bool {
        matches!(
            self.session_type,
            uci::SessionType::Ccc | uci::SessionType::Aliro
        )
    }

    fn is_fira_session(&self) -> bool {
        matches!(
            self.session_type,
            uci::SessionType::FiraRangingSession
                | uci::SessionType::FiraRangingAndInBandDataSession
                | uci::SessionType::FiraDataTransferSession
                | uci::SessionType::FiraRangingOnlyPhase
                | uci::SessionType::FiraInBandDataPhase
                | uci::SessionType::FiraRangingWithDataPhase
        )
    }

    fn default_cap_size_range(&self) -> Option<[u8; 2]> {
        self.is_fira_session()
            .then(|| [self.slots_per_rr().saturating_sub(1), 5])
    }

    /// Retrieve the APP configuration value with the selected identifier
    /// Returns `Some` if the identifier is set, `None` otherwise.
    pub fn get(&self, id: uci::AppConfigTlvType) -> Option<Bytes> {
        if let Some(value) = self.tlvs.get(&id) {
            return Some(value.clone());
        }
        if id == uci::AppConfigTlvType::CapSizeRange {
            return self
                .default_cap_size_range()
                .map(|default| Bytes::copy_from_slice(&default));
        }
        None
    }

    pub fn to_tlvs(&self) -> Vec<uci::AppConfigTlv> {
        let mut tlvs: Vec<_> = self
            .tlvs
            .iter()
            .map(|(&cfg_id, v)| uci::AppConfigTlv {
                cfg_id,
                v: v.to_vec(),
            })
            .collect();
        if !self.tlvs.contains_key(&uci::AppConfigTlvType::CapSizeRange)
            && let Some(default) = self.default_cap_size_range()
        {
            tlvs.push(uci::AppConfigTlv {
                cfg_id: uci::AppConfigTlvType::CapSizeRange,
                v: default.to_vec(),
            });
        }
        tlvs
    }

    fn parse_tlv(&self, id: uci::AppConfigTlvType, value: &[u8]) -> Result<Bytes, AppConfigError> {
        match id {
            uci::AppConfigTlvType::CccHopModeKey
            | uci::AppConfigTlvType::CccUwbTime0
            | uci::AppConfigTlvType::CccRangingProtocolVer
            | uci::AppConfigTlvType::CccUwbConfigId
            | uci::AppConfigTlvType::CccPulseshapeCombo
            | uci::AppConfigTlvType::CccUrskTtl
                if !self.is_ccc_or_aliro() =>
            {
                return Err(AppConfigError::UnsupportedParameter(id));
            }
            uci::AppConfigTlvType::AliroMacMode if self.session_type != uci::SessionType::Aliro => {
                return Err(AppConfigError::UnsupportedParameter(id));
            }
            _ => {}
        }

        match id {
            uci::AppConfigTlvType::DeviceType => Self::try_parse_enum::<uci::DeviceType>(id, value),
            uci::AppConfigTlvType::RangingRoundUsage => {
                let byte = Self::try_parse_u8(id, value)?;
                let usage = uci::RangingRoundUsage::try_from(byte)
                    .map_err(|value| AppConfigError::InvalidEnumValue { id, value })?;
                if !crate::device::capabilities::DEFAULT_CAPS_INFO
                    .ranging_methods
                    .contains(&usage)
                {
                    return Err(AppConfigError::UnsupportedRangingRoundUsage(usage));
                }
                Ok(Bytes::copy_from_slice(value))
            }
            uci::AppConfigTlvType::StsConfig => Self::try_parse_enum::<uci::StsConfig>(id, value),
            uci::AppConfigTlvType::MultiNodeMode => {
                Self::try_parse_enum::<uci::MultiNodeMode>(id, value)
            }
            uci::AppConfigTlvType::ChannelNumber => {
                Self::try_parse_enum::<uci::ChannelNumber>(id, value)
            }
            uci::AppConfigTlvType::DlTdoaRangingMethod => {
                Self::try_parse_enum::<uci::DlTdoaRangingMethod>(id, value)
            }
            uci::AppConfigTlvType::DlTdoaAnchorCfo => {
                Self::try_parse_enum::<uci::DlTdoaAnchorCfo>(id, value)
            }
            uci::AppConfigTlvType::DlTdoaTxTimestampConf => {
                let byte = Self::try_parse_u8(id, value)?;
                uci::DlTdoaTxTimestampConf::decode_full(value)
                    .map(|_| Bytes::copy_from_slice(value))
                    .map_err(|_| AppConfigError::InvalidEnumValue { id, value: byte })
            }
            uci::AppConfigTlvType::DlTdoaAnchorLocation => {
                DlTdoaAnchorLocation::parse(value)?;
                Ok(Bytes::copy_from_slice(value))
            }
            uci::AppConfigTlvType::NumberOfControlees
            | uci::AppConfigTlvType::RangingRoundControl
            | uci::AppConfigTlvType::PreambleCodeIndex
            | uci::AppConfigTlvType::SfdId
            | uci::AppConfigTlvType::DataRepetitionCount
            | uci::AppConfigTlvType::SlotsPerRr
            | uci::AppConfigTlvType::TxJitterWindowSize
            | uci::AppConfigTlvType::NumberOfStsSegments
            | uci::AppConfigTlvType::BlockStrideLength
            | uci::AppConfigTlvType::ResultReportConfig
            | uci::AppConfigTlvType::AliroMacMode
            | uci::AppConfigTlvType::InterFrameInterval
            | uci::AppConfigTlvType::SecureRangingNefaLevel
            | uci::AppConfigTlvType::SecureRangingCswLength
            | uci::AppConfigTlvType::ApplicationDataEndpoint
            | uci::AppConfigTlvType::CccPulseshapeCombo
            | uci::AppConfigTlvType::DlTdoaBlockSkipping
            | uci::AppConfigTlvType::DlTdoaHopCount => Self::try_parse_bytes(id, value, 1),
            uci::AppConfigTlvType::KeyRotationRate => Self::try_parse_u8_range(id, value, 0..=15),
            uci::AppConfigTlvType::SessionPriority => Self::try_parse_u8_range(id, value, 1..=100),
            uci::AppConfigTlvType::InBandTerminationAttemptCount => {
                Self::try_parse_u8_range(id, value, 0..=0x0A)
            }
            uci::AppConfigTlvType::MinFramesPerRr => Self::try_parse_u8_range(id, value, 1..=15),
            uci::AppConfigTlvType::DlTdoaTxActiveRangingRounds
            | uci::AppConfigTlvType::DlTdoaTimeReferenceAnchor
            | uci::AppConfigTlvType::DlTdoaResponderTof => Self::try_parse_bool(id, value),
            uci::AppConfigTlvType::HoppingMode => match self.session_type {
                uci::SessionType::Ccc | uci::SessionType::Aliro => {
                    Self::try_parse_enum::<uci::CccHoppingMode>(id, value)
                }
                _ => Self::try_parse_enum::<uci::HoppingMode>(id, value),
            },
            uci::AppConfigTlvType::DeviceMacAddress | uci::AppConfigTlvType::DstMacAddress => {
                let mac_size = self.mac_address_size().ok_or_else(|| {
                    AppConfigError::UnsupportedMacAddressMode(self.mac_address_mode())
                })?;
                let expected = if id == uci::AppConfigTlvType::DstMacAddress {
                    usize::from(self.number_of_controlees()) * mac_size
                } else {
                    mac_size
                };
                Self::try_parse_bytes(id, value, expected)
            }
            uci::AppConfigTlvType::SlotDuration
            | uci::AppConfigTlvType::NearProximityConfig
            | uci::AppConfigTlvType::FarProximityConfig
            | uci::AppConfigTlvType::VendorId
            | uci::AppConfigTlvType::MaxRrRetry
            | uci::AppConfigTlvType::MaxNumberOfMeasurements
            | uci::AppConfigTlvType::MtuSize
            | uci::AppConfigTlvType::CccUwbConfigId
            | uci::AppConfigTlvType::CccUrskTtl => Self::try_parse_u16(id, value),
            uci::AppConfigTlvType::RangingDuration
            | uci::AppConfigTlvType::StsIndex
            | uci::AppConfigTlvType::SubSessionId => Self::try_parse_u32(id, value),
            uci::AppConfigTlvType::MacFcsType => Self::try_parse_enum::<uci::MacFcsType>(id, value),
            uci::AppConfigTlvType::AoaResultReq => {
                Self::try_parse_enum::<uci::AoaResultReq>(id, value)
            }
            uci::AppConfigTlvType::SessionInfoNtfConfig => {
                Self::try_parse_enum::<uci::SessionInfoNtfConfig>(id, value)
            }
            uci::AppConfigTlvType::DeviceRole => Self::try_parse_enum::<uci::DeviceRole>(id, value),
            uci::AppConfigTlvType::RframeConfig => {
                Self::try_parse_enum::<uci::RframeConfig>(id, value)
            }
            uci::AppConfigTlvType::RssiReporting => {
                Self::try_parse_enum::<uci::RssiReporting>(id, value)
            }
            uci::AppConfigTlvType::PsduDataRate => {
                Self::try_parse_enum::<uci::PsduDataRate>(id, value)
            }
            uci::AppConfigTlvType::PreambleDuration => {
                Self::try_parse_enum::<uci::PreambleDuration>(id, value)
            }
            uci::AppConfigTlvType::LinkLayerMode => {
                Self::try_parse_enum::<uci::LinkLayerMode>(id, value)
            }
            uci::AppConfigTlvType::RangingTimeStruct => {
                Self::try_parse_enum::<uci::RangingTimeStruct>(id, value)
            }
            uci::AppConfigTlvType::AoaBoundConfig => Self::try_parse_aoa_bound_config(id, value),
            uci::AppConfigTlvType::ResponderSlotIndex => match Self::try_parse_u8(id, value)? {
                0 => Err(AppConfigError::InvalidEnumValue { id, value: 0 }),
                _ => Ok(Bytes::copy_from_slice(value)),
            },
            uci::AppConfigTlvType::PrfMode => Self::try_parse_enum::<uci::PrfMode>(id, value),
            uci::AppConfigTlvType::CapSizeRange | uci::AppConfigTlvType::CccRangingProtocolVer => {
                Self::try_parse_bytes(id, value, 2)
            }
            uci::AppConfigTlvType::ScheduleMode => {
                Self::try_parse_enum::<uci::ScheduleMode>(id, value)
            }
            uci::AppConfigTlvType::KeyRotation => {
                Self::try_parse_enum::<uci::KeyRotation>(id, value)
            }
            uci::AppConfigTlvType::MacAddressMode => {
                let mode = Self::try_parse_enum::<uci::MacAddressMode>(id, value)?;
                if value == [uci::MacAddressMode::Mode1 as u8] {
                    return Err(AppConfigError::UnsupportedMacAddressMode(
                        uci::MacAddressMode::Mode1,
                    ));
                }
                Ok(mode)
            }
            uci::AppConfigTlvType::StaticStsIv => Self::try_parse_bytes(id, value, 6),
            uci::AppConfigTlvType::UwbInitiationTime => {
                // Implement backward compatibility for UCI 1.0
                // where the value is 4 bytes instead of 8.
                if let Ok(bytes) = <[u8; 4]>::try_from(value) {
                    let v = u64::from(u32::from_le_bytes(bytes));
                    Ok(Bytes::copy_from_slice(&v.to_le_bytes()))
                } else {
                    Self::try_parse_u64(id, value)
                }
            }
            uci::AppConfigTlvType::BprfPhrDataRate => {
                Self::try_parse_enum::<uci::BprfPhrDataRate>(id, value)
            }
            uci::AppConfigTlvType::StsLength => Self::try_parse_enum::<uci::StsLength>(id, value),
            uci::AppConfigTlvType::SuspendRangingRounds => {
                Self::try_parse_enum::<uci::SuspendRangingRounds>(id, value)
            }
            uci::AppConfigTlvType::SessionKey | uci::AppConfigTlvType::SubSessionKey => {
                if value.len() != 16 && value.len() != 32 {
                    return Err(AppConfigError::InvalidKeyLength {
                        id,
                        actual: value.len(),
                    });
                }
                Ok(Bytes::copy_from_slice(value))
            }
            uci::AppConfigTlvType::SessionDataTransferStatusNtfConfig => {
                Self::try_parse_enum::<uci::SessionDataTransferStatusNtfConfig>(id, value)
            }
            uci::AppConfigTlvType::SessionTimeBase => Self::try_parse_bytes(id, value, 9),
            uci::AppConfigTlvType::CccHopModeKey => {
                if value.len() != 4 && value.len() != 16 {
                    return Err(AppConfigError::InvalidCccHopModeKeyLength {
                        actual: value.len(),
                    });
                }
                Ok(Bytes::copy_from_slice(value))
            }
            uci::AppConfigTlvType::CccUwbTime0 => Self::try_parse_u64(id, value),
            _ => Err(AppConfigError::UnsupportedParameter(id)),
        }
    }

    /// Set the APP configuration value with the selected identifier
    /// and value. Returns `Ok` if the identifier is known and the value
    /// well formatted, `Err` otherwise.
    pub fn set(&mut self, id: uci::AppConfigTlvType, value: &[u8]) -> Result<(), AppConfigError> {
        let bytes = self
            .parse_tlv(id, value)
            .inspect_err(|err| tracing::error!("{err}"))?;
        if self.is_ccc_or_aliro() && id == uci::AppConfigTlvType::UwbInitiationTime {
            self.tlvs
                .insert(uci::AppConfigTlvType::CccUwbTime0, bytes.clone());
        }
        self.tlvs.insert(id, bytes);
        Ok(())
    }

    pub fn get_enum<T: TryFrom<u8>>(&self, id: uci::AppConfigTlvType) -> Option<T> {
        self.get(id)
            .and_then(|v| v.first().copied())
            .and_then(|b| T::try_from(b).ok())
    }

    pub fn get_u8(&self, id: uci::AppConfigTlvType) -> Option<u8> {
        self.get(id).and_then(|v| v.first().copied())
    }

    pub fn get_bool(&self, id: uci::AppConfigTlvType) -> Option<bool> {
        self.get_u8(id).map(|v| v != 0)
    }

    fn get_u16(&self, id: uci::AppConfigTlvType) -> Option<u16> {
        self.get(id)
            .and_then(|v| v.first_chunk::<2>().copied().map(u16::from_le_bytes))
    }

    fn get_u32(&self, id: uci::AppConfigTlvType) -> Option<u32> {
        self.get(id)
            .and_then(|v| v.first_chunk::<4>().copied().map(u32::from_le_bytes))
    }

    pub fn device_type(&self) -> Option<uci::DeviceType> {
        self.get_enum(uci::AppConfigTlvType::DeviceType)
    }

    pub fn sts_index(&self) -> u32 {
        self.get_u32(uci::AppConfigTlvType::StsIndex).unwrap_or(0)
    }

    pub fn ranging_round_usage(&self) -> Option<uci::RangingRoundUsage> {
        self.get_enum(uci::AppConfigTlvType::RangingRoundUsage)
    }

    pub fn multi_node_mode(&self) -> Option<uci::MultiNodeMode> {
        self.get_enum(uci::AppConfigTlvType::MultiNodeMode)
    }

    pub fn device_mac_address(&self) -> Option<MacAddress> {
        let v = self.tlvs.get(&uci::AppConfigTlvType::DeviceMacAddress)?;
        match v.len() {
            2 => Some(MacAddress::Short(v.first_chunk::<2>().copied()?)),
            8 => Some(MacAddress::Extended(v.first_chunk::<8>().copied()?)),
            _ => None,
        }
    }

    pub fn device_role(&self) -> Option<uci::DeviceRole> {
        self.get_enum(uci::AppConfigTlvType::DeviceRole)
    }

    pub fn schedule_mode(&self) -> Option<uci::ScheduleMode> {
        self.get_enum(uci::AppConfigTlvType::ScheduleMode)
    }

    pub fn sts_config(&self) -> uci::StsConfig {
        self.get_enum(uci::AppConfigTlvType::StsConfig)
            .unwrap_or(DEFAULT_STS_CONFIG)
    }

    pub fn suspend_ranging_rounds(&self) -> uci::SuspendRangingRounds {
        self.get_enum(uci::AppConfigTlvType::SuspendRangingRounds)
            .unwrap_or(DEFAULT_SUSPEND_RANGING_ROUNDS)
    }

    pub fn aoa_result_req(&self) -> uci::AoaResultReq {
        self.get_enum(uci::AppConfigTlvType::AoaResultReq)
            .unwrap_or(DEFAULT_AOA_RESULT_REQ)
    }

    pub fn rssi_reporting(&self) -> uci::RssiReporting {
        self.get_enum(uci::AppConfigTlvType::RssiReporting)
            .unwrap_or(DEFAULT_RSSI_REPORTING)
    }

    pub fn set_number_of_controlees(&mut self, value: u8) {
        self.tlvs.insert(
            uci::AppConfigTlvType::NumberOfControlees,
            Bytes::copy_from_slice(&[value]),
        );
    }

    pub fn dst_mac_address(&self) -> impl Iterator<Item = MacAddress> + '_ {
        let (slice, chunk_size) = match (
            self.tlvs.get(&uci::AppConfigTlvType::DstMacAddress),
            self.mac_address_size(),
        ) {
            (Some(v), Some(size)) => (v.as_ref(), size),
            _ => (&[] as &[u8], 2),
        };
        slice
            .chunks_exact(chunk_size)
            .filter_map(|c| match c.len() {
                2 => c.first_chunk::<2>().copied().map(MacAddress::Short),
                8 => c.first_chunk::<8>().copied().map(MacAddress::Extended),
                _ => None,
            })
    }

    pub fn set_dst_mac_address(&mut self, addresses: &[MacAddress]) {
        let bytes: Bytes = addresses.iter().flat_map(Vec::<u8>::from).collect();
        self.tlvs
            .insert(uci::AppConfigTlvType::DstMacAddress, bytes);
    }

    pub fn ranging_duration(&self) -> u32 {
        self.get_u32(uci::AppConfigTlvType::RangingDuration)
            .unwrap_or(DEFAULT_RANGING_DURATION)
    }

    pub fn slot_duration(&self) -> u16 {
        self.get_u16(uci::AppConfigTlvType::SlotDuration)
            .unwrap_or(DEFAULT_SLOT_DURATION)
    }

    pub fn slots_per_rr(&self) -> u8 {
        self.get_u8(uci::AppConfigTlvType::SlotsPerRr)
            .unwrap_or(DEFAULT_SLOTS_PER_RR)
    }

    pub fn responder_slot_index(&self) -> u8 {
        self.get_u8(uci::AppConfigTlvType::ResponderSlotIndex)
            .unwrap_or(DEFAULT_RESPONDER_SLOT_INDEX)
    }

    pub fn effective_session_info_ntf_config(&self) -> uci::SessionInfoNtfConfig {
        let config = self
            .get_enum(uci::AppConfigTlvType::SessionInfoNtfConfig)
            .unwrap_or(DEFAULT_SESSION_INFO_NTF_CONFIG);
        if self.aoa_result_req() == uci::AoaResultReq::AoaDisabled {
            match config {
                uci::SessionInfoNtfConfig::EnableAoaTrigger
                | uci::SessionInfoNtfConfig::EnableAoaEdgeTrigger => {
                    uci::SessionInfoNtfConfig::Disable
                }
                uci::SessionInfoNtfConfig::EnableProximityAoaTrigger => {
                    uci::SessionInfoNtfConfig::EnableProximityTrigger
                }
                uci::SessionInfoNtfConfig::EnableProximityAoaEdgeTrigger => {
                    uci::SessionInfoNtfConfig::EnableProximityEdgeTrigger
                }
                _ => config,
            }
        } else {
            config
        }
    }

    pub fn in_band_termination_attempt_count(&self) -> u8 {
        self.get_u8(uci::AppConfigTlvType::InBandTerminationAttemptCount)
            .unwrap_or(DEFAULT_IN_BAND_TERMINATION_ATTEMPT_COUNT)
    }

    pub fn data_repetition_count(&self) -> u8 {
        self.get_u8(uci::AppConfigTlvType::DataRepetitionCount)
            .unwrap_or(DEFAULT_DATA_REPETITION_COUNT)
    }

    pub fn session_data_transfer_status_ntf_config(
        &self,
    ) -> uci::SessionDataTransferStatusNtfConfig {
        self.get_enum(uci::AppConfigTlvType::SessionDataTransferStatusNtfConfig)
            .unwrap_or(DEFAULT_SESSION_DATA_TRANSFER_STATUS_NTF_CONFIG)
    }

    pub fn number_of_controlees(&self) -> u8 {
        self.get_u8(uci::AppConfigTlvType::NumberOfControlees)
            .unwrap_or(DEFAULT_NUMBER_OF_CONTROLEES)
    }

    pub fn channel_number(&self) -> uci::ChannelNumber {
        self.get_enum(uci::AppConfigTlvType::ChannelNumber)
            .unwrap_or(DEFAULT_CHANNEL_NUMBER)
    }

    fn block_stride_length(&self) -> u8 {
        self.get_u8(uci::AppConfigTlvType::BlockStrideLength)
            .unwrap_or(DEFAULT_BLOCK_STRIDE_LENGTH)
    }

    pub fn block_stride(&self) -> u32 {
        match self.dl_tdoa_role() {
            Some(uci::DeviceRole::DtTag) => u32::from(self.dl_tdoa_block_skipping()) + 1,
            None if self.device_type() == Some(uci::DeviceType::Controller) => {
                u32::from(self.block_stride_length()) + 1
            }
            _ => 1,
        }
    }

    fn near_proximity_config(&self) -> u16 {
        self.get_u16(uci::AppConfigTlvType::NearProximityConfig)
            .unwrap_or(DEFAULT_NEAR_PROXIMITY_CONFIG)
    }

    fn far_proximity_config(&self) -> u16 {
        self.get_u16(uci::AppConfigTlvType::FarProximityConfig)
            .unwrap_or(DEFAULT_FAR_PROXIMITY_CONFIG)
    }

    pub fn has_valid_proximity_bounds(&self) -> bool {
        self.near_proximity_config() <= self.far_proximity_config()
    }

    pub fn max_number_of_measurements(&self) -> u16 {
        self.get_u16(uci::AppConfigTlvType::MaxNumberOfMeasurements)
            .unwrap_or(DEFAULT_MAX_NUMBER_OF_MEASUREMENTS)
    }

    pub fn mac_address_mode(&self) -> uci::MacAddressMode {
        self.get_enum(uci::AppConfigTlvType::MacAddressMode)
            .unwrap_or(DEFAULT_MAC_ADDRESS_MODE)
    }

    fn mac_address_size(&self) -> Option<usize> {
        match self.mac_address_mode() {
            uci::MacAddressMode::Mode0 => Some(2),
            uci::MacAddressMode::Mode2 => Some(8),
            uci::MacAddressMode::Mode1 => None,
        }
    }

    fn aoa_bound_config(&self) -> AoaBounds {
        self.get(uci::AppConfigTlvType::AoaBoundConfig)
            .and_then(|v| v.first_chunk::<8>().copied())
            .and_then(|bytes| AoaBounds::try_from(bytes).ok())
            .unwrap_or(DEFAULT_AOA_BOUNDS)
    }

    pub fn is_within_bounds(&self, distance: u16, azimuth: i16, elevation: i16) -> bool {
        let within_proximity =
            (self.near_proximity_config()..=self.far_proximity_config()).contains(&distance);
        let within_aoa =
            self.aoa_bound_config()
                .contains(azimuth, elevation, self.aoa_result_req());
        match self.effective_session_info_ntf_config() {
            uci::SessionInfoNtfConfig::EnableProximityTrigger
            | uci::SessionInfoNtfConfig::EnableProximityEdgeTrigger => within_proximity,
            uci::SessionInfoNtfConfig::EnableAoaTrigger
            | uci::SessionInfoNtfConfig::EnableAoaEdgeTrigger => within_aoa,
            uci::SessionInfoNtfConfig::EnableProximityAoaTrigger
            | uci::SessionInfoNtfConfig::EnableProximityAoaEdgeTrigger => {
                within_proximity && within_aoa
            }
            uci::SessionInfoNtfConfig::Enable => true,
            uci::SessionInfoNtfConfig::Disable => false,
        }
    }

    fn is_compatible_for_ccc_or_aliro_ranging(&self, peer_config: &Self) -> bool {
        const SHARED_CCC_TLVS: &[uci::AppConfigTlvType] = &[
            uci::AppConfigTlvType::ChannelNumber,
            uci::AppConfigTlvType::PreambleCodeIndex,
            uci::AppConfigTlvType::SlotDuration,
            uci::AppConfigTlvType::SlotsPerRr,
            uci::AppConfigTlvType::RangingDuration,
            uci::AppConfigTlvType::HoppingMode,
            uci::AppConfigTlvType::CccHopModeKey,
            uci::AppConfigTlvType::StsIndex,
            uci::AppConfigTlvType::CccUwbConfigId,
            uci::AppConfigTlvType::CccPulseshapeCombo,
            uci::AppConfigTlvType::CccRangingProtocolVer,
        ];
        const SHARED_ALIRO_TLVS: &[uci::AppConfigTlvType] = &[
            uci::AppConfigTlvType::AliroMacMode,
            uci::AppConfigTlvType::SessionKey,
        ];

        let opposite_role = matches!(
            (self.device_role(), peer_config.device_role()),
            (
                Some(uci::DeviceRole::Initiator),
                Some(uci::DeviceRole::Responder)
            ) | (
                Some(uci::DeviceRole::Responder),
                Some(uci::DeviceRole::Initiator)
            )
        );
        let aliro_extra = if self.session_type == uci::SessionType::Aliro {
            SHARED_ALIRO_TLVS
        } else {
            &[]
        };

        self.session_type == peer_config.session_type
            && opposite_role
            && SHARED_CCC_TLVS
                .iter()
                .chain(aliro_extra)
                .all(|&id| self.get(id) == peer_config.get(id))
    }

    pub fn is_compatible_for_ranging(&self, peer_config: &Self) -> bool {
        if self.is_ccc_or_aliro() || peer_config.is_ccc_or_aliro() {
            self.is_compatible_for_ccc_or_aliro_ranging(peer_config)
        } else {
            self.device_role() != peer_config.device_role()
                && self.device_type() != peer_config.device_type()
                && self.mac_address_mode() == peer_config.mac_address_mode()
                && self.channel_number() == peer_config.channel_number()
                && self
                    .device_mac_address()
                    .is_some_and(|mac| peer_config.dst_mac_address().any(|a| a == mac))
                && peer_config
                    .device_mac_address()
                    .is_some_and(|mac| self.dst_mac_address().any(|a| a == mac))
        }
    }

    /// [UCI] 7.5.1 Configuration of a Session
    /// This section defines the mandatory APP Configuration Parameters to be applied
    /// by the Host for FiRa defined UWB Session types. The Host shall apply these
    /// mandatory configurations to move the Session State from SESSION_STATE_INIT
    /// to SESSION_STATE_IDLE.
    ///
    /// - DEVICE_ROLE
    /// - MULTI_NODE_MODE
    /// - RANGING_ROUND_USAGE
    /// - DEVICE_MAC_ADDRESS
    /// - DEVICE_TYPE (see Note1)
    /// - SCHEDULE_MODE
    ///
    /// For CCC and Aliro sessions (`SessionType::Ccc | SessionType::Aliro`), only
    /// `DEVICE_ROLE` and `MULTI_NODE_MODE` are required.
    pub fn has_mandatory_parameters(&self) -> bool {
        match self.session_type {
            uci::SessionType::FiraRangingSession
            | uci::SessionType::FiraRangingAndInBandDataSession
            | uci::SessionType::FiraDataTransferSession
            | uci::SessionType::FiraRangingOnlyPhase
            | uci::SessionType::FiraInBandDataPhase
            | uci::SessionType::FiraRangingWithDataPhase => {
                let device_type_required = !matches!(
                    self.ranging_round_usage(),
                    Some(
                        uci::RangingRoundUsage::OneWayRangingDlTdoa
                            | uci::RangingRoundUsage::OwrAoaMeasurement
                    )
                );
                self.device_role().is_some()
                    && (!device_type_required || self.device_type().is_some())
                    && self.multi_node_mode().is_some()
                    && self.ranging_round_usage().is_some()
                    && self.device_mac_address().is_some()
                    && self.schedule_mode().is_some()
            }
            uci::SessionType::Ccc | uci::SessionType::Aliro => {
                self.device_role().is_some() && self.multi_node_mode().is_some()
            }
            uci::SessionType::DeviceTestMode => true,
        }
    }

    pub fn can_start_data_transfer(&self) -> bool {
        matches!(
            self.device_role(),
            Some(uci::DeviceRole::Initiator | uci::DeviceRole::Responder)
        )
    }

    pub fn has_invalid_responder_slot(&self) -> bool {
        self.device_role() == Some(uci::DeviceRole::Responder)
            && (self.is_ccc_or_aliro()
                || self
                    .tlvs
                    .contains_key(&uci::AppConfigTlvType::ResponderSlotIndex))
            && self.responder_slot_index() >= self.slots_per_rr()
    }

    pub fn invalid_start_reason(&self) -> Option<uci::ReasonCode> {
        let Some(mac_size) = self.mac_address_size() else {
            return Some(uci::ReasonCode::ErrorMacAddressModeNotSupported);
        };

        if let Some(mac) = self.tlvs.get(&uci::AppConfigTlvType::DeviceMacAddress)
            && mac.len() != mac_size
        {
            return Some(uci::ReasonCode::ErrorMacAddressModeNotSupported);
        }

        if let Some(dst_macs) = self.tlvs.get(&uci::AppConfigTlvType::DstMacAddress)
            && !dst_macs.is_empty()
            && dst_macs.len() != usize::from(self.number_of_controlees()) * mac_size
        {
            return Some(uci::ReasonCode::ErrorInvalidDstAddressList);
        }

        let controlee_count = usize::from(self.number_of_controlees());
        if controlee_count == 0 || controlee_count > crate::device::MAX_NUMBER_OF_CONTROLEES {
            return Some(uci::ReasonCode::ErrorInvalidNumOfControlees);
        }

        if self.multi_node_mode() == Some(uci::MultiNodeMode::OneToOne) && controlee_count > 1 {
            return Some(uci::ReasonCode::ErrorInvalidNumOfControlees);
        }

        if self.slots_per_rr() == 0 {
            return Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr);
        }

        if self.schedule_mode() == Some(uci::ScheduleMode::ContentionBased)
            && self.device_type() == Some(uci::DeviceType::Controller)
            && let Some(cap_max) = self
                .tlvs
                .get(&uci::AppConfigTlvType::CapSizeRange)
                .and_then(|v| v.first().copied())
            && cap_max > self.slots_per_rr()
        {
            return Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr);
        }

        if self.has_invalid_responder_slot() {
            return Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr);
        }

        if self.slot_duration() == 0 {
            return Some(uci::ReasonCode::ErrorSlotLengthNotSupported);
        }

        if self.ranging_duration() == 0 {
            return Some(uci::ReasonCode::ErrorInvalidRangingDuration);
        }

        if matches!(
            self.session_type,
            uci::SessionType::FiraRangingSession
                | uci::SessionType::FiraRangingAndInBandDataSession
                | uci::SessionType::FiraDataTransferSession
        ) && u64::from(self.slot_duration()) * u64::from(self.slots_per_rr())
            > u64::from(self.ranging_duration()) * crate::ranging::RSTU_PER_MS
        {
            return Some(uci::ReasonCode::ErrorInvalidRangingDuration);
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL_SHORT_MAC: [u8; 2] = [0x12, 0x34];
    const PEER_SHORT_MAC: [u8; 2] = [0x56, 0x78];
    const EXTRA_PEER_SHORT_MAC: [u8; 2] = [0x9A, 0xBC];
    const DURATION_49_MS_LE: [u8; 4] = [0x31, 0x00, 0x00, 0x00];
    const DURATION_50_MS_LE: [u8; 4] = [0x32, 0x00, 0x00, 0x00];
    const ZERO_U32_LE: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
    const ZERO_U16_LE: [u8; 2] = [0x00, 0x00];
    const WGS84_COORDS: [u8; 12] = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C,
    ];
    const WGS84_LOCATION_TLV: [u8; 13] = [
        0x01, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C,
    ];
    const RELATIVE_COORDS: (u32, u32, u32) = (0x012_3456, 0x023_4567, 0x34_5678);
    const RELATIVE_LOCATION_TLV: [u8; 11] = [
        0x03, 0x56, 0x34, 0x12, 0x70, 0x56, 0x34, 0x02, 0x78, 0x56, 0x34,
    ];

    fn fira_config() -> AppConfig {
        let mut cfg = AppConfig::new(uci::SessionType::FiraRangingSession);
        cfg.set(
            uci::AppConfigTlvType::DeviceRole,
            &[uci::DeviceRole::Initiator as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controller as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::MultiNodeMode,
            &[uci::MultiNodeMode::OneToOne as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::ContentionBased as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::RangingRoundUsage,
            &[uci::RangingRoundUsage::DsTwrDeferredMode as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::DeviceMacAddress, &LOCAL_SHORT_MAC)
            .unwrap();
        cfg.set(uci::AppConfigTlvType::DstMacAddress, &PEER_SHORT_MAC)
            .unwrap();
        cfg
    }

    #[test]
    fn invalid_start_reason_rejects_mismatched_mac_mode() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::MacAddressMode,
            &[uci::MacAddressMode::Mode2 as u8],
        )
        .unwrap();
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorMacAddressModeNotSupported)
        );
    }

    #[test]
    fn invalid_start_reason_rejects_dst_list_length_mismatch() {
        let mut cfg = fira_config();
        cfg.set_number_of_controlees(2);
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInvalidDstAddressList)
        );
    }

    #[test]
    fn invalid_start_reason_rejects_excess_controlees_in_one_to_one() {
        let mut cfg = fira_config();
        cfg.set_number_of_controlees(2);
        cfg.set_dst_mac_address(&[
            MacAddress::Short(PEER_SHORT_MAC),
            MacAddress::Short(EXTRA_PEER_SHORT_MAC),
        ]);
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInvalidNumOfControlees)
        );
    }

    #[test]
    fn invalid_start_reason_rejects_insufficient_ranging_duration() {
        let mut cfg = fira_config();
        // Default 25 slots * 2400 RSTU = 60,000 RSTU (50 ms at 1200 RSTU/ms).
        cfg.set(uci::AppConfigTlvType::RangingDuration, &DURATION_49_MS_LE)
            .unwrap();
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInvalidRangingDuration)
        );
    }

    #[test]
    fn invalid_start_reason_accepts_exact_slot_budget() {
        let mut cfg = fira_config();
        cfg.set(uci::AppConfigTlvType::RangingDuration, &DURATION_50_MS_LE)
            .unwrap();
        assert_eq!(cfg.invalid_start_reason(), None);
    }

    #[test]
    fn set_rejects_unsupported_mac_address_mode_1() {
        let mut cfg = fira_config();
        assert_eq!(
            cfg.set(uci::AppConfigTlvType::MacAddressMode, &[0x01]),
            Err(AppConfigError::UnsupportedMacAddressMode(
                uci::MacAddressMode::Mode1
            ))
        );
    }

    #[test]
    fn invalid_start_reason_rejects_zero_controlees_with_empty_dst_list() {
        let mut cfg = fira_config();
        cfg.set(uci::AppConfigTlvType::NumberOfControlees, &[0x00])
            .unwrap();
        cfg.set(uci::AppConfigTlvType::DstMacAddress, &[]).unwrap();
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInvalidNumOfControlees)
        );
    }

    #[test]
    fn invalid_start_reason_rejects_zero_boundary_values() {
        for (id, value, expected) in [
            (
                uci::AppConfigTlvType::SlotsPerRr,
                &[0x00][..],
                uci::ReasonCode::ErrorInsufficientSlotsPerRr,
            ),
            (
                uci::AppConfigTlvType::SlotDuration,
                &ZERO_U16_LE[..],
                uci::ReasonCode::ErrorSlotLengthNotSupported,
            ),
            (
                uci::AppConfigTlvType::RangingDuration,
                &ZERO_U32_LE[..],
                uci::ReasonCode::ErrorInvalidRangingDuration,
            ),
        ] {
            let mut cfg = fira_config();
            cfg.set(id, value).unwrap();
            assert_eq!(
                cfg.invalid_start_reason(),
                Some(expected),
                "unexpected start reason for {id:?}"
            );
        }
    }

    #[test]
    fn dl_tdoa_tlvs_reject_malformed_inputs() {
        let mut cfg = fira_config();
        for (id, value) in [
            (uci::AppConfigTlvType::AoaResultReq, &[0xFF][..]),
            (uci::AppConfigTlvType::DlTdoaTxTimestampConf, &[0x04][..]),
            (uci::AppConfigTlvType::DlTdoaResponderTof, &[0x02][..]),
            (
                uci::AppConfigTlvType::DlTdoaAnchorLocation,
                &[0x01, 0x00][..],
            ),
            (uci::AppConfigTlvType::DlTdoaAnchorLocation, &[0x05][..]),
            (uci::AppConfigTlvType::DlTdoaAnchorLocation, &[0x02][..]),
            (uci::AppConfigTlvType::DlTdoaAnchorLocation, &[][..]),
            (
                uci::AppConfigTlvType::DlTdoaAnchorLocation,
                &[0x00, 0x01][..],
            ),
        ] {
            assert!(cfg.set(id, value).is_err(), "expected error for {id:?}");
        }
    }

    #[test]
    fn dl_tdoa_anchor_location_parses_wgs84() {
        let mut cfg = fira_config();
        cfg.set(uci::AppConfigTlvType::DlTdoaHopCount, &[3])
            .unwrap();
        cfg.set(uci::AppConfigTlvType::DlTdoaTxTimestampConf, &[0xFB])
            .unwrap();

        cfg.set(
            uci::AppConfigTlvType::DlTdoaAnchorLocation,
            &WGS84_LOCATION_TLV,
        )
        .unwrap();
        assert_eq!(
            cfg.dl_tdoa_anchor_location(),
            Some(DlTdoaAnchorLocation::Wgs84(uci::Wgs84Location {
                data: WGS84_COORDS,
            }))
        );
    }

    #[test]
    fn dl_tdoa_anchor_location_parses_relative() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::DlTdoaAnchorLocation,
            &RELATIVE_LOCATION_TLV,
        )
        .unwrap();
        assert_eq!(
            cfg.dl_tdoa_anchor_location(),
            Some(DlTdoaAnchorLocation::Relative(uci::RelativeLocation {
                x: RELATIVE_COORDS.0,
                y: RELATIVE_COORDS.1,
                z: RELATIVE_COORDS.2,
            }))
        );
    }

    #[test]
    fn aoa_disabled_normalizes_aoa_trigger_to_disable() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::AoaResultReq,
            &[uci::AoaResultReq::AoaDisabled as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::SessionInfoNtfConfig,
            &[uci::SessionInfoNtfConfig::EnableAoaTrigger as u8],
        )
        .unwrap();
        assert_eq!(
            cfg.effective_session_info_ntf_config(),
            uci::SessionInfoNtfConfig::Disable
        );
    }

    #[test]
    fn aoa_disabled_normalizes_proximity_aoa_trigger_to_proximity_only() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::AoaResultReq,
            &[uci::AoaResultReq::AoaDisabled as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::SessionInfoNtfConfig,
            &[uci::SessionInfoNtfConfig::EnableProximityAoaTrigger as u8],
        )
        .unwrap();
        assert_eq!(
            cfg.effective_session_info_ntf_config(),
            uci::SessionInfoNtfConfig::EnableProximityTrigger
        );
    }

    #[test]
    fn ccc_and_aliro_tlvs_are_gated_by_session_type() {
        let mut fira = fira_config();
        let fira_rejected: &[(uci::AppConfigTlvType, &[u8])] = &[
            (uci::AppConfigTlvType::CccHopModeKey, &[1, 2, 3, 4]),
            (uci::AppConfigTlvType::CccUwbTime0, &[0; 8]),
            (uci::AppConfigTlvType::CccRangingProtocolVer, &[0, 1]),
            (uci::AppConfigTlvType::CccUwbConfigId, &[1, 0]),
            (uci::AppConfigTlvType::CccPulseshapeCombo, &[0x11]),
            (uci::AppConfigTlvType::CccUrskTtl, &[0x10, 0x00]),
            (uci::AppConfigTlvType::AliroMacMode, &[0x01]),
            (uci::AppConfigTlvType::CccLastIndexUsed, &[1, 0, 0, 0]),
        ];
        for &(id, value) in fira_rejected {
            assert_eq!(
                fira.set(id, value),
                Err(AppConfigError::UnsupportedParameter(id)),
                "expected FiRa to reject {id:?}"
            );
        }

        let mut ccc = AppConfig::new(uci::SessionType::Ccc);
        assert!(
            ccc.set(uci::AppConfigTlvType::CccHopModeKey, &[1, 2, 3, 4])
                .is_ok()
        );
        assert_eq!(
            ccc.set(uci::AppConfigTlvType::AliroMacMode, &[0x01]),
            Err(AppConfigError::UnsupportedParameter(
                uci::AppConfigTlvType::AliroMacMode
            ))
        );
        assert_eq!(
            ccc.set(uci::AppConfigTlvType::CccLastIndexUsed, &[1, 0, 0, 0]),
            Err(AppConfigError::UnsupportedParameter(
                uci::AppConfigTlvType::CccLastIndexUsed
            ))
        );

        let mut aliro = AppConfig::new(uci::SessionType::Aliro);
        assert!(
            aliro
                .set(uci::AppConfigTlvType::AliroMacMode, &[0x41])
                .is_ok()
        );
        assert_eq!(
            aliro.set(uci::AppConfigTlvType::CccLastIndexUsed, &[1, 0, 0, 0]),
            Err(AppConfigError::UnsupportedParameter(
                uci::AppConfigTlvType::CccLastIndexUsed
            ))
        );
    }

    #[test]
    fn ccc_uwb_initiation_time_mirrors_to_uwb_time0() {
        const LEGACY_4B: [u8; 4] = [0x20, 0x03, 0x00, 0x00];
        const EXPECTED_8B: [u8; 8] = [0x20, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

        let mut ccc = AppConfig::new(uci::SessionType::Ccc);
        ccc.set(uci::AppConfigTlvType::UwbInitiationTime, &LEGACY_4B)
            .unwrap();
        assert_eq!(
            ccc.get(uci::AppConfigTlvType::CccUwbTime0),
            Some(Bytes::from_static(&EXPECTED_8B))
        );

        let mut fira = fira_config();
        fira.set(uci::AppConfigTlvType::UwbInitiationTime, &LEGACY_4B)
            .unwrap();
        assert!(fira.get(uci::AppConfigTlvType::CccUwbTime0).is_none());
    }

    #[test]
    fn responder_slot_index_rejects_zero_and_out_of_range_start() {
        let mut ccc = AppConfig::new(uci::SessionType::Ccc);
        ccc.set(
            uci::AppConfigTlvType::DeviceRole,
            &[uci::DeviceRole::Responder as u8],
        )
        .unwrap();
        ccc.set(
            uci::AppConfigTlvType::MultiNodeMode,
            &[uci::MultiNodeMode::OneToMany as u8],
        )
        .unwrap();
        assert_eq!(
            ccc.set(uci::AppConfigTlvType::ResponderSlotIndex, &[0]),
            Err(AppConfigError::InvalidEnumValue {
                id: uci::AppConfigTlvType::ResponderSlotIndex,
                value: 0,
            })
        );

        // Default CCC SLOTS_PER_RR is 6: slot 5 fits, slot 6 fails start validation.
        ccc.set(uci::AppConfigTlvType::ResponderSlotIndex, &[5])
            .unwrap();
        assert_eq!(ccc.invalid_start_reason(), None);

        ccc.set(uci::AppConfigTlvType::ResponderSlotIndex, &[6])
            .unwrap();
        assert_eq!(
            ccc.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr)
        );

        let mut fira_resp = fira_config();
        fira_resp
            .set(
                uci::AppConfigTlvType::DeviceRole,
                &[uci::DeviceRole::Responder as u8],
            )
            .unwrap();
        fira_resp
            .set(uci::AppConfigTlvType::ResponderSlotIndex, &[25])
            .unwrap();
        assert_eq!(
            fira_resp.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr)
        );
    }

    #[test]
    fn psdu_data_rate_accepts_850k_and_rejects_rfu() {
        let mut cfg = fira_config();
        assert_eq!(
            cfg.set(
                uci::AppConfigTlvType::PsduDataRate,
                &[uci::PsduDataRate::DataRate850k as u8],
            ),
            Ok(())
        );
        assert_eq!(
            cfg.set(uci::AppConfigTlvType::PsduDataRate, &[0x05]),
            Err(AppConfigError::InvalidEnumValue {
                id: uci::AppConfigTlvType::PsduDataRate,
                value: 0x05,
            })
        );
    }

    #[test]
    fn session_key_requires_16_or_32_bytes() {
        let mut cfg = fira_config();
        assert_eq!(
            cfg.set(uci::AppConfigTlvType::SessionKey, &[0xAA; 16]),
            Ok(())
        );
        assert_eq!(
            cfg.set(uci::AppConfigTlvType::SessionKey, &[0xBB; 32]),
            Ok(())
        );
        for bad_len in [0usize, 15, 17, 31, 33] {
            assert_eq!(
                cfg.set(uci::AppConfigTlvType::SessionKey, &vec![0xCC; bad_len]),
                Err(AppConfigError::InvalidKeyLength {
                    id: uci::AppConfigTlvType::SessionKey,
                    actual: bad_len,
                })
            );
        }
    }

    #[test]
    fn numeric_u8_app_config_bounds_enforced() {
        let mut cfg = fira_config();
        for (id, valid, invalid) in [
            (
                uci::AppConfigTlvType::MinFramesPerRr,
                &[1u8, 15][..],
                &[0u8, 16, 255][..],
            ),
            (
                uci::AppConfigTlvType::SessionPriority,
                &[1u8, 50, 100][..],
                &[0u8, 101, 255][..],
            ),
            (
                uci::AppConfigTlvType::KeyRotationRate,
                &[0u8, 15][..],
                &[16u8, 255][..],
            ),
            (
                uci::AppConfigTlvType::InBandTerminationAttemptCount,
                &[0u8, 10][..],
                &[11u8, 255][..],
            ),
        ] {
            for &v in valid {
                assert_eq!(cfg.set(id, &[v]), Ok(()), "expected {id:?}={v} to pass");
            }
            for &v in invalid {
                assert_eq!(
                    cfg.set(id, &[v]),
                    Err(AppConfigError::OutOfRange { id }),
                    "expected {id:?}={v} to fail"
                );
            }
        }
    }

    #[test]
    fn aoa_bound_config_validates_q9_7_range_and_order() {
        let encode = |bounds: [i16; 4]| -> Vec<u8> {
            bounds.into_iter().flat_map(i16::to_le_bytes).collect()
        };
        let mut cfg = fira_config();
        assert_eq!(
            cfg.set(
                uci::AppConfigTlvType::AoaBoundConfig,
                &encode([
                    -Q9_7_AZIMUTH_MAX,
                    Q9_7_AZIMUTH_MAX,
                    -Q9_7_ELEVATION_MAX,
                    Q9_7_ELEVATION_MAX
                ]),
            ),
            Ok(())
        );
        for invalid in [
            [128, 0, -128, 128],
            [-128, 128, 128, 0],
            [-Q9_7_AZIMUTH_MAX - 1, 0, 0, 0],
            [0, Q9_7_AZIMUTH_MAX + 1, 0, 0],
            [0, 0, -Q9_7_ELEVATION_MAX - 1, 0],
            [0, 0, 0, Q9_7_ELEVATION_MAX + 1],
        ] {
            assert_eq!(
                cfg.set(uci::AppConfigTlvType::AoaBoundConfig, &encode(invalid)),
                Err(AppConfigError::OutOfRange {
                    id: uci::AppConfigTlvType::AoaBoundConfig,
                }),
                "expected {invalid:?} to fail"
            );
        }
    }

    #[test]
    fn cap_size_range_accepts_max_equal_to_slots_per_rr() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::ContentionBased as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controller as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::SlotsPerRr, &[25]).unwrap();
        cfg.set(uci::AppConfigTlvType::CapSizeRange, &[25, 5])
            .unwrap();
        assert_eq!(cfg.invalid_start_reason(), None);
    }

    #[test]
    fn cap_size_range_exceeding_slots_per_rr_rejects_contention_controller() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::ContentionBased as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controller as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::SlotsPerRr, &[25]).unwrap();
        cfg.set(uci::AppConfigTlvType::CapSizeRange, &[26, 5])
            .unwrap();
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr)
        );
    }

    #[test]
    fn cap_size_range_ignored_for_time_scheduled_session() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::TimeScheduled as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controller as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::SlotsPerRr, &[25]).unwrap();
        cfg.set(uci::AppConfigTlvType::CapSizeRange, &[26, 5])
            .unwrap();
        assert_eq!(cfg.invalid_start_reason(), None);
    }

    #[test]
    fn cap_size_range_ignored_for_controlee() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::ContentionBased as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controlee as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::SlotsPerRr, &[25]).unwrap();
        cfg.set(uci::AppConfigTlvType::CapSizeRange, &[26, 5])
            .unwrap();
        assert_eq!(cfg.invalid_start_reason(), None);
    }

    #[test]
    fn default_cap_size_range_tracks_slots_per_rr_when_unset() {
        let mut cfg = fira_config();
        cfg.set(uci::AppConfigTlvType::SlotsPerRr, &[10]).unwrap();
        assert_eq!(cfg.invalid_start_reason(), None);
        assert_eq!(
            cfg.get(uci::AppConfigTlvType::CapSizeRange),
            Some(Bytes::from_static(&[9, 5]))
        );
    }

    #[test]
    fn explicit_cap_size_range_survives_later_slots_per_rr_update() {
        let mut cfg = fira_config();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::ContentionBased as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controller as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::CapSizeRange, &[20, 5])
            .unwrap();
        cfg.set(uci::AppConfigTlvType::SlotsPerRr, &[10]).unwrap();
        assert_eq!(
            cfg.get(uci::AppConfigTlvType::CapSizeRange),
            Some(Bytes::from_static(&[20, 5]))
        );
        assert_eq!(
            cfg.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInsufficientSlotsPerRr)
        );
    }

    #[test]
    fn mandatory_parameters_require_device_type_for_fira_twr() {
        let mut cfg = AppConfig::new(uci::SessionType::FiraRangingSession);
        cfg.set(
            uci::AppConfigTlvType::DeviceRole,
            &[uci::DeviceRole::Initiator as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::MultiNodeMode,
            &[uci::MultiNodeMode::OneToOne as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::TimeScheduled as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::RangingRoundUsage,
            &[uci::RangingRoundUsage::DsTwrDeferredMode as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::DeviceMacAddress, &LOCAL_SHORT_MAC)
            .unwrap();
        assert!(!cfg.has_mandatory_parameters());

        cfg.set(
            uci::AppConfigTlvType::DeviceType,
            &[uci::DeviceType::Controller as u8],
        )
        .unwrap();
        assert!(cfg.has_mandatory_parameters());
    }

    #[test]
    fn mandatory_parameters_do_not_require_device_type_for_dl_tdoa() {
        let mut cfg = AppConfig::new(uci::SessionType::FiraRangingSession);
        cfg.set(
            uci::AppConfigTlvType::DeviceRole,
            &[uci::DeviceRole::DtTag as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::MultiNodeMode,
            &[uci::MultiNodeMode::OneToMany as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::ScheduleMode,
            &[uci::ScheduleMode::TimeScheduled as u8],
        )
        .unwrap();
        cfg.set(
            uci::AppConfigTlvType::RangingRoundUsage,
            &[uci::RangingRoundUsage::OneWayRangingDlTdoa as u8],
        )
        .unwrap();
        cfg.set(uci::AppConfigTlvType::DeviceMacAddress, &LOCAL_SHORT_MAC)
            .unwrap();
        assert!(cfg.has_mandatory_parameters());
    }

    #[test]
    fn ranging_round_usage_rejects_unimplemented_modes() {
        let mut cfg = fira_config();
        for supported in [
            uci::RangingRoundUsage::SsTwrDeferredMode,
            uci::RangingRoundUsage::DsTwrDeferredMode,
            uci::RangingRoundUsage::SsTwrNonDeferredMode,
            uci::RangingRoundUsage::DsTwrNonDeferredMode,
            uci::RangingRoundUsage::OneWayRangingDlTdoa,
        ] {
            assert_eq!(
                cfg.set(uci::AppConfigTlvType::RangingRoundUsage, &[supported as u8]),
                Ok(())
            );
        }
        for unsupported in [
            uci::RangingRoundUsage::OwrAoaMeasurement,
            uci::RangingRoundUsage::EssTwrNonDeferred,
            uci::RangingRoundUsage::AdsTwrNonDeferred,
        ] {
            assert_eq!(
                cfg.set(
                    uci::AppConfigTlvType::RangingRoundUsage,
                    &[unsupported as u8],
                ),
                Err(AppConfigError::UnsupportedRangingRoundUsage(unsupported))
            );
        }
    }

    #[test]
    fn parse_tlv_round_trips_non_default_enum_and_byte_parameters() {
        let mut fira = fira_config();
        let enum_cases: &[(uci::AppConfigTlvType, u8)] = &[
            (
                uci::AppConfigTlvType::MacFcsType,
                uci::MacFcsType::Crc32 as u8,
            ),
            (
                uci::AppConfigTlvType::RframeConfig,
                uci::RframeConfig::Sp1 as u8,
            ),
            (
                uci::AppConfigTlvType::PreambleDuration,
                uci::PreambleDuration::Duration32Symbols as u8,
            ),
            (
                uci::AppConfigTlvType::PrfMode,
                uci::PrfMode::HprfMode124m8 as u8,
            ),
            (
                uci::AppConfigTlvType::KeyRotation,
                uci::KeyRotation::Enable as u8,
            ),
            (
                uci::AppConfigTlvType::BprfPhrDataRate,
                uci::BprfPhrDataRate::DataRate6m81 as u8,
            ),
            (
                uci::AppConfigTlvType::StsLength,
                uci::StsLength::Length128Symbols as u8,
            ),
        ];
        for &(id, value) in enum_cases {
            assert_eq!(fira.set(id, &[value]), Ok(()), "valid {id:?}");
            assert_eq!(fira.get(id).as_deref(), Some(&[value][..]), "get {id:?}");
            assert_eq!(
                fira.set(id, &[0xFF]),
                Err(AppConfigError::InvalidEnumValue { id, value: 0xFF }),
                "invalid {id:?}"
            );
        }

        let single_variant_enums: &[(uci::AppConfigTlvType, u8)] = &[
            (
                uci::AppConfigTlvType::LinkLayerMode,
                uci::LinkLayerMode::BypassMode as u8,
            ),
            (
                uci::AppConfigTlvType::RangingTimeStruct,
                uci::RangingTimeStruct::BlockBasedScheduling as u8,
            ),
        ];
        for &(id, value) in single_variant_enums {
            assert_eq!(fira.set(id, &[value]), Ok(()), "valid {id:?}");
            assert_eq!(
                fira.set(id, &[0xFF]),
                Err(AppConfigError::InvalidEnumValue { id, value: 0xFF }),
                "invalid {id:?}"
            );
        }

        for (id, valid, invalid) in [
            (
                uci::AppConfigTlvType::StaticStsIv,
                &[1u8; 6][..],
                &[1u8; 5][..],
            ),
            (
                uci::AppConfigTlvType::SessionTimeBase,
                &[2u8; 9][..],
                &[2u8; 8][..],
            ),
        ] {
            assert_eq!(fira.set(id, valid), Ok(()), "valid {id:?}");
            assert_eq!(fira.get(id).as_deref(), Some(valid), "get {id:?}");
            assert_eq!(
                fira.set(id, invalid),
                Err(AppConfigError::InvalidLength {
                    id,
                    expected: valid.len(),
                    actual: invalid.len(),
                }),
                "invalid {id:?}"
            );
        }
    }

    #[test]
    fn ccc_uwb_time0_accepts_u64_and_rejects_short_payload() {
        let mut ccc = AppConfig::new(uci::SessionType::Ccc);
        let time0 = 0x1122_3344_5566_7788u64.to_le_bytes();
        assert_eq!(ccc.set(uci::AppConfigTlvType::CccUwbTime0, &time0), Ok(()));
        assert_eq!(
            ccc.get(uci::AppConfigTlvType::CccUwbTime0).as_deref(),
            Some(time0.as_slice())
        );
        assert_eq!(
            ccc.set(uci::AppConfigTlvType::CccUwbTime0, &[1; 4]),
            Err(AppConfigError::InvalidLength {
                id: uci::AppConfigTlvType::CccUwbTime0,
                expected: 8,
                actual: 4,
            })
        );
    }

    #[test]
    fn ccc_hop_mode_key_accepts_4_and_16_bytes_only() {
        let mut ccc = AppConfig::new(uci::SessionType::Ccc);
        for valid_key in [&[0xAA; 4][..], &[0xBB; 16][..]] {
            assert_eq!(
                ccc.set(uci::AppConfigTlvType::CccHopModeKey, valid_key),
                Ok(())
            );
        }
        for bad_len in [3, 15, 17] {
            assert_eq!(
                ccc.set(uci::AppConfigTlvType::CccHopModeKey, &vec![0xCC; bad_len]),
                Err(AppConfigError::InvalidCccHopModeKeyLength { actual: bad_len })
            );
        }
    }

    #[test]
    fn default_aoa_bounds_encode_full_sphere() {
        let aoa_raw = fira_config()
            .get(uci::AppConfigTlvType::AoaBoundConfig)
            .unwrap();
        assert_eq!(
            aoa_raw.as_ref(),
            &[0x00, 0xA6, 0x00, 0x5A, 0x00, 0xD3, 0x00, 0x2D]
        );
    }

    #[test]
    fn to_tlvs_emits_default_cap_size_range_when_unset() {
        let cap: Vec<_> = fira_config()
            .to_tlvs()
            .into_iter()
            .filter(|t| t.cfg_id == uci::AppConfigTlvType::CapSizeRange)
            .collect();
        assert_eq!(cap.len(), 1);
        assert_eq!(cap[0].v, vec![24, 5]);
    }

    #[test]
    fn to_tlvs_does_not_duplicate_explicit_cap_size_range() {
        let mut fira = fira_config();
        fira.set(uci::AppConfigTlvType::CapSizeRange, &[5, 1])
            .unwrap();
        let cap: Vec<_> = fira
            .to_tlvs()
            .into_iter()
            .filter(|t| t.cfg_id == uci::AppConfigTlvType::CapSizeRange)
            .collect();
        assert_eq!(cap.len(), 1);
        assert_eq!(cap[0].v, vec![5, 1]);
    }

    #[test]
    fn to_tlvs_omits_cap_size_range_for_ccc_and_aliro() {
        for session_type in [uci::SessionType::Ccc, uci::SessionType::Aliro] {
            assert!(
                AppConfig::new(session_type)
                    .to_tlvs()
                    .iter()
                    .all(|t| t.cfg_id != uci::AppConfigTlvType::CapSizeRange),
                "{session_type:?} must not emit CapSizeRange"
            );
        }
    }

    #[test]
    fn fira_and_ccc_compatibility_rejects_single_field_mismatches() {
        let controller = fira_config();
        let mut base_peer = fira_config();
        base_peer
            .set(
                uci::AppConfigTlvType::DeviceRole,
                &[uci::DeviceRole::Responder as u8],
            )
            .unwrap();
        base_peer
            .set(
                uci::AppConfigTlvType::DeviceType,
                &[uci::DeviceType::Controlee as u8],
            )
            .unwrap();
        base_peer
            .set(uci::AppConfigTlvType::DeviceMacAddress, &PEER_SHORT_MAC)
            .unwrap();
        base_peer
            .set(uci::AppConfigTlvType::DstMacAddress, &LOCAL_SHORT_MAC)
            .unwrap();
        assert!(controller.is_compatible_for_ranging(&base_peer));

        let mutations: &[(&str, uci::AppConfigTlvType, &[u8])] = &[
            (
                "device_role",
                uci::AppConfigTlvType::DeviceRole,
                &[uci::DeviceRole::Initiator as u8],
            ),
            (
                "device_type",
                uci::AppConfigTlvType::DeviceType,
                &[uci::DeviceType::Controller as u8],
            ),
            (
                "mac_mode",
                uci::AppConfigTlvType::MacAddressMode,
                &[uci::MacAddressMode::Mode2 as u8],
            ),
            (
                "channel",
                uci::AppConfigTlvType::ChannelNumber,
                &[uci::ChannelNumber::ChannelNumber5 as u8],
            ),
            (
                "peer_dst",
                uci::AppConfigTlvType::DstMacAddress,
                &EXTRA_PEER_SHORT_MAC,
            ),
            (
                "peer_src",
                uci::AppConfigTlvType::DeviceMacAddress,
                &EXTRA_PEER_SHORT_MAC,
            ),
        ];
        for &(label, id, val) in mutations {
            let mut mutated = base_peer.clone();
            mutated.set(id, val).unwrap();
            assert!(
                !controller.is_compatible_for_ranging(&mutated),
                "expected mismatch for {label}"
            );
        }

        let mut ccc_peer = AppConfig::new(uci::SessionType::Ccc);
        ccc_peer
            .set(
                uci::AppConfigTlvType::DeviceRole,
                &[uci::DeviceRole::Responder as u8],
            )
            .unwrap();
        assert!(!controller.is_compatible_for_ranging(&ccc_peer));
        assert!(!ccc_peer.is_compatible_for_ranging(&controller));
    }

    #[test]
    fn ccc_mandatory_parameters_require_both_role_and_multi_node_mode() {
        let mut role_only = AppConfig::new(uci::SessionType::Ccc);
        role_only
            .set(
                uci::AppConfigTlvType::DeviceRole,
                &[uci::DeviceRole::Initiator as u8],
            )
            .unwrap();
        assert!(!role_only.has_mandatory_parameters());

        let mut mode_only = AppConfig::new(uci::SessionType::Ccc);
        mode_only
            .set(
                uci::AppConfigTlvType::MultiNodeMode,
                &[uci::MultiNodeMode::OneToMany as u8],
            )
            .unwrap();
        assert!(!mode_only.has_mandatory_parameters());

        role_only
            .set(
                uci::AppConfigTlvType::MultiNodeMode,
                &[uci::MultiNodeMode::OneToMany as u8],
            )
            .unwrap();
        assert!(role_only.has_mandatory_parameters());
    }

    #[test]
    fn invalid_start_reason_enforces_eight_controlee_limit() {
        let mut o2m = fira_config();
        o2m.set(
            uci::AppConfigTlvType::MultiNodeMode,
            &[uci::MultiNodeMode::OneToMany as u8],
        )
        .unwrap();
        let eight_macs: Vec<MacAddress> = (1u8..=8).map(|i| MacAddress::Short([0x10, i])).collect();
        o2m.set_number_of_controlees(8);
        o2m.set_dst_mac_address(&eight_macs);
        assert_eq!(o2m.invalid_start_reason(), None);

        let nine_macs: Vec<MacAddress> = (1u8..=9).map(|i| MacAddress::Short([0x10, i])).collect();
        o2m.set_number_of_controlees(9);
        o2m.set_dst_mac_address(&nine_macs);
        assert_eq!(
            o2m.invalid_start_reason(),
            Some(uci::ReasonCode::ErrorInvalidNumOfControlees)
        );
    }
}
