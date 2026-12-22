use crate::{GenerationCoverage, LeaseKey, OpId, UsbError};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const HELPER_PROTOCOL: u16 = 1;
pub const MAX_CONTROL_FRAME: usize = 4 * 1024;
pub const MAX_DATA_FRAME: usize = 64 * 1024;
pub const MAX_LEASES_PER_SESSION: usize = 16;
pub const MAX_INTERFACES_PER_DEVICE: usize = 32;
pub const MAX_DESTINATION_BYTES: usize = 255;
pub const MAX_PROFILE_BYTES: usize = 64;
pub const MAX_TOPOLOGY_BYTES: usize = 512;
pub const MAX_SERIAL_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperRole {
    Export,
    Import,
    Recover,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Endpoint {
    Local,
    Remote { destination: String },
}

macro_rules! hex_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: &str) -> Result<Self, UsbError> {
                if value.len() == 32
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    Ok(Self(value.to_owned()))
                } else {
                    Err(UsbError::new(
                        crate::UsbErrorKind::InvalidId,
                        concat!(
                            stringify!($name),
                            " must be 32 lowercase hexadecimal characters"
                        ),
                    ))
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::parse(&value).map_err(serde::de::Error::custom)
            }
        }
    };
}

hex_id!(SessionId);
hex_id!(JournalId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LeaseHandle(pub [u8; 16]);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperCapabilities {
    pub protocol: u16,
    pub os: String,
    pub roles: Vec<HelperRole>,
    pub sudo_available: bool,
    pub usbip_available: bool,
    pub modprobe_available: bool,
    pub max_leases: u8,
    pub max_control_frame: u32,
    pub max_data_frame: u32,
}

impl HelperCapabilities {
    pub fn current(roles: Vec<HelperRole>) -> Self {
        Self {
            protocol: HELPER_PROTOCOL,
            os: std::env::consts::OS.to_owned(),
            roles,
            sudo_available: false,
            usbip_available: false,
            modprobe_available: false,
            max_leases: MAX_LEASES_PER_SESSION as u8,
            max_control_frame: MAX_CONTROL_FRAME as u32,
            max_data_frame: MAX_DATA_FRAME as u32,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub protocol: u16,
    pub role: HelperRole,
    pub session_id: SessionId,
    pub capabilities: HelperCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperRequest {
    PrepareExport { key: LeaseKey, profile: String },
    BindOwned { lease: LeaseHandle },
    ConnectExport { lease: LeaseHandle },
    ReleasePrepared { lease: LeaseHandle },
    RestoreOwned { lease: LeaseHandle },
    InspectOwned { lease: LeaseHandle },
    RecoverOwned { journal: JournalId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureDetail {
    pub error: UsbError,
    pub recovery_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperReply {
    Capabilities(HelperCapabilities),
    Prepared {
        lease: LeaseHandle,
        journal: JournalId,
        incarnation: crate::DeviceIncarnation,
        covers: GenerationCoverage,
    },
    Bound {
        lease: LeaseHandle,
        incarnation: crate::DeviceIncarnation,
        covers: GenerationCoverage,
    },
    ExportReady {
        lease: LeaseHandle,
        covers: GenerationCoverage,
    },
    PreparationReleased {
        lease: LeaseHandle,
        covers: GenerationCoverage,
    },
    Restored {
        lease: LeaseHandle,
        incarnation: crate::DeviceIncarnation,
        covers: GenerationCoverage,
    },
    RecoveryRequired {
        journal: JournalId,
        detail: FailureDetail,
    },
    Inspected {
        journals: Vec<JournalId>,
    },
    Failed(FailureDetail),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub session_id: SessionId,
    pub op: OpId,
    pub covers: GenerationCoverage,
    pub request: HelperRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultEnvelope {
    pub session_id: SessionId,
    pub op: OpId,
    pub covers: GenerationCoverage,
    pub reply: HelperReply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Renew {
    pub session_id: SessionId,
    pub lease: LeaseHandle,
    pub key: LeaseKey,
    pub counter: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopLease {
    pub session_id: SessionId,
    pub lease: LeaseHandle,
    pub key: LeaseKey,
    pub counter: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "notice", rename_all = "snake_case", deny_unknown_fields)]
pub enum LeaseNotice {
    SocketHandedOff {
        session_id: SessionId,
        lease: LeaseHandle,
        key: LeaseKey,
        covers: GenerationCoverage,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "message",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ControlFrame {
    Hello(Hello),
    #[cfg(target_os = "linux")]
    ImportOffer {
        protocol: u16,
        session_id: SessionId,
        offer: crate::linux::import::ImportOffer,
    },
    Operation(Operation),
    Result(ResultEnvelope),
    Renew(Renew),
    StopLease(StopLease),
    Notice(LeaseNotice),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperFrame {
    Control(Box<ControlFrame>),
    Data { lease: LeaseHandle, bytes: Vec<u8> },
}

impl ControlFrame {
    pub fn validate(&self) -> Result<(), UsbError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::ImportOffer {
                protocol, offer, ..
            } => {
                if *protocol != HELPER_PROTOCOL {
                    return Err(protocol_error("unsupported USB import offer version"));
                }
                offer.validate()?;
            }
            Self::Hello(value) => {
                if value.protocol != HELPER_PROTOCOL
                    || value.capabilities.protocol != HELPER_PROTOCOL
                {
                    return Err(protocol_error("unsupported helper protocol"));
                }
                if value.capabilities.roles.len() > 3
                    || value.capabilities.max_leases as usize > MAX_LEASES_PER_SESSION
                    || value.capabilities.max_control_frame as usize > MAX_CONTROL_FRAME
                    || value.capabilities.max_data_frame as usize > MAX_DATA_FRAME
                    || value.capabilities.os.is_empty()
                    || value.capabilities.os.len() > 16
                {
                    return Err(protocol_error("invalid helper capabilities"));
                }
            }
            Self::Operation(value) => {
                validate_lease_key(&value.op.owner)?;
                if value.op.owner != value.request_owner()? {
                    return Err(protocol_error("operation request owner mismatch"));
                }
                if let HelperRequest::PrepareExport { profile, .. } = &value.request {
                    validate_text(profile, MAX_PROFILE_BYTES, "profile")?;
                }
            }
            Self::Result(value) => {
                validate_lease_key(&value.op.owner)?;
                validate_reply(&value.reply)?;
            }
            Self::Renew(value) => validate_lease_key(&value.key)?,
            Self::StopLease(value) => validate_lease_key(&value.key)?,
            Self::Notice(LeaseNotice::SocketHandedOff { key, .. }) => validate_lease_key(key)?,
        }
        Ok(())
    }
}

impl Operation {
    fn request_owner(&self) -> Result<LeaseKey, UsbError> {
        match &self.request {
            HelperRequest::PrepareExport { key, .. } => Ok(key.clone()),
            _ => Ok(self.op.owner.clone()),
        }
    }
}

fn validate_reply(reply: &HelperReply) -> Result<(), UsbError> {
    match reply {
        HelperReply::Capabilities(capabilities) => {
            if capabilities.roles.len() > 3
                || capabilities.max_leases as usize > MAX_LEASES_PER_SESSION
                || capabilities.max_control_frame as usize > MAX_CONTROL_FRAME
                || capabilities.max_data_frame as usize > MAX_DATA_FRAME
            {
                return Err(protocol_error("invalid helper capabilities"));
            }
        }
        HelperReply::Prepared { incarnation, .. }
        | HelperReply::Bound { incarnation, .. }
        | HelperReply::Restored { incarnation, .. } => validate_incarnation(incarnation)?,
        HelperReply::Inspected { journals } if journals.len() > MAX_LEASES_PER_SESSION => {
            return Err(protocol_error("too many journal records"));
        }
        _ => {}
    }
    Ok(())
}

pub fn validate_lease_key(key: &LeaseKey) -> Result<(), UsbError> {
    validate_text(&key.instance, MAX_PROFILE_BYTES, "instance")?;
    validate_text(&key.destination, MAX_DESTINATION_BYTES, "destination")?;
    validate_incarnation(&key.incarnation)
}

fn validate_incarnation(incarnation: &crate::DeviceIncarnation) -> Result<(), UsbError> {
    validate_text(&incarnation.topology_path, MAX_TOPOLOGY_BYTES, "topology")?;
    if incarnation
        .serial
        .as_ref()
        .is_some_and(|serial| serial.len() > MAX_SERIAL_BYTES)
    {
        return Err(protocol_error("serial evidence exceeds protocol bound"));
    }
    match &incarnation.boot {
        crate::BootIdentityValue::Known(value) => validate_text(value, 64, "boot identity")?,
        crate::BootIdentityValue::Uncertain => {
            return Err(protocol_error("uncertain boot identity is not reusable"));
        }
    }
    if incarnation.serial_truncated {
        return Err(protocol_error("truncated serial evidence is not reusable"));
    }
    Ok(())
}

fn validate_text(value: &str, maximum: usize, name: &str) -> Result<(), UsbError> {
    if value.is_empty() || value.len() > maximum || value.contains('\0') {
        Err(protocol_error(format!("invalid {name}")))
    } else {
        Ok(())
    }
}

fn protocol_error(message: impl Into<String>) -> UsbError {
    UsbError::new(crate::UsbErrorKind::Handshake, message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerDecision {
    Execute,
    Pending,
    Replay(Box<ResultEnvelope>),
    ProtocolViolation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperPhase {
    Admitted,
    Prepared,
    Bound,
    ExportReady,
    Fenced,
    Restored,
}

pub fn request_allowed(role: HelperRole, phase: HelperPhase, request: &HelperRequest) -> bool {
    matches!(
        (role, phase, request),
        (
            HelperRole::Export,
            HelperPhase::Admitted,
            HelperRequest::PrepareExport { .. }
        ) | (
            HelperRole::Export,
            HelperPhase::Prepared,
            HelperRequest::BindOwned { .. }
        ) | (
            HelperRole::Export,
            HelperPhase::Bound,
            HelperRequest::ConnectExport { .. }
        ) | (
            HelperRole::Export,
            HelperPhase::Prepared | HelperPhase::Bound | HelperPhase::ExportReady,
            HelperRequest::ReleasePrepared { .. } | HelperRequest::RestoreOwned { .. },
        ) | (
            HelperRole::Export,
            HelperPhase::Prepared
                | HelperPhase::Bound
                | HelperPhase::ExportReady
                | HelperPhase::Fenced
                | HelperPhase::Restored,
            HelperRequest::InspectOwned { .. },
        ) | (HelperRole::Recover, _, HelperRequest::RecoverOwned { .. })
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LedgerEntry {
    operation: Operation,
    result: Option<ResultEnvelope>,
}

#[derive(Debug, Clone, Default)]
pub struct RequestLedger {
    entries: HashMap<OpId, LedgerEntry>,
}

impl RequestLedger {
    pub fn admit(&mut self, operation: &Operation) -> LedgerDecision {
        match self.entries.get(&operation.op) {
            Some(entry) if entry.operation == *operation => entry
                .result
                .clone()
                .map(Box::new)
                .map_or(LedgerDecision::Pending, LedgerDecision::Replay),
            Some(_) => LedgerDecision::ProtocolViolation,
            None => {
                self.entries.insert(
                    operation.op.clone(),
                    LedgerEntry {
                        operation: operation.clone(),
                        result: None,
                    },
                );
                LedgerDecision::Execute
            }
        }
    }

    pub fn complete(&mut self, result: ResultEnvelope) -> Result<(), UsbError> {
        let entry = self
            .entries
            .get_mut(&result.op)
            .ok_or_else(|| protocol_error("unsolicited helper result"))?;
        if entry.operation.session_id != result.session_id
            || entry.operation.covers != result.covers
            || entry
                .result
                .as_ref()
                .is_some_and(|stored| stored != &result)
        {
            return Err(protocol_error(
                "helper result does not match request ledger",
            ));
        }
        entry.result = Some(result);
        Ok(())
    }
}
