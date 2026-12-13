use serde::{Deserialize, Serialize};
use thiserror::Error;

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
