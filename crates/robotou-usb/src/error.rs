use crate::JournalId;
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use thiserror::Error;

pub const MAX_FAILURE_LABEL_BYTES: usize = 255;

/// Bounded display-only data. Control characters are replaced before crossing the UI boundary.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SafeLabel(String);

impl SafeLabel {
    pub fn new(value: &str) -> Self {
        let mut clean = String::with_capacity(value.len().min(MAX_FAILURE_LABEL_BYTES));
        for character in value.chars() {
            let character = if character.is_control() {
                '\u{fffd}'
            } else {
                character
            };
            if clean.len() + character.len_utf8() > MAX_FAILURE_LABEL_BYTES {
                break;
            }
            clean.push(character);
        }
        Self(clean)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SafeLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::ops::Deref for SafeLabel {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl<'de> Deserialize<'de> for SafeLabel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        let label = Self::new(&value);
        if label.as_str() != value {
            return Err(serde::de::Error::custom(
                "failure label is not sanitized and bounded",
            ));
        }
        Ok(label)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    OperationFailed,
    DeviceUnavailable,
    AuthenticationFailed,
}

/// Stable categories used by reducers, backends, and eventually helper messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UsbErrorKind {
    Unsupported,
    InvalidId,
    InvalidBusId,
    Inventory,
    DeviceGone,
    IncarnationChanged,
    NotConnected,
    HostUnsupported,
    Unavailable,
    AlreadyExists,
    Busy,
    SudoRequired,
    SudoRejected,
    Cancelled,
    Bind,
    Endpoint,
    Handshake,
    Attach,
    ConnectionLost,
    Restore,
    RecoveryRequired,
    Command,
    CommandTimeout,
    Unsettled,
    TooManyUnsettled,
    MissingTool,
    MissingModule,
    UntrustedTool,
    Protocol,
    Journal,
    ForeignExporter,
    InvalidTransition,
}

/// A typed, secret-free USB failure.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[error("{kind:?}: {message}")]
pub struct UsbError {
    pub kind: UsbErrorKind,
    pub message: String,
}

/// Structured, secret-free detail used by the application localization boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "code", rename_all = "snake_case")]
pub enum UsbFailureDetail {
    Unsupported,
    PidfdUnsupported {
        endpoint: SafeLabel,
    },
    MissingUsbip {
        endpoint: SafeLabel,
    },
    MissingSudo {
        endpoint: SafeLabel,
    },
    CannotLoadModule {
        module: SafeLabel,
        endpoint: SafeLabel,
    },
    MissingDriver {
        endpoint: SafeLabel,
    },
    SudoPrompt {
        endpoint: SafeLabel,
    },
    SudoMemoryNotice,
    WrongPassword {
        endpoint: SafeLabel,
    },
    UnsupportedSudoAuth {
        endpoint: SafeLabel,
    },
    SudoPolicy {
        endpoint: SafeLabel,
    },
    CancelledRestoring,
    DeviceBusy {
        device: SafeLabel,
    },
    DeviceSafetyBlocked {
        device: SafeLabel,
    },
    DeviceSafetyUnknown {
        device: SafeLabel,
    },
    ForeignExporter,
    ForeignOwner {
        device: SafeLabel,
    },
    InstanceBusy,
    DeviceUnplugged {
        device: SafeLabel,
    },
    DeviceChanged {
        device: SafeLabel,
    },
    InvalidJournalNoChanges,
    IncompatibleProtocol {
        endpoint: SafeLabel,
    },
    OperationFailed {
        endpoint: SafeLabel,
        reason: FailureReason,
    },
    Restored {
        device: SafeLabel,
    },
    RecoveryRequired {
        device: SafeLabel,
        journal: JournalId,
    },
    CleanupRunning,
}

impl UsbError {
    pub fn new(kind: UsbErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn unsupported() -> Self {
        Self::new(
            UsbErrorKind::Unsupported,
            "USB forwarding is available only from Linux to Linux",
        )
    }
}
