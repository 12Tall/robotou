use crate::{BusId, DeviceIncarnation, UsbError};
use serde::{Deserialize, Serialize};

pub const MAX_CONTROL_FRAME: usize = 4 * 1024;
pub const MAX_DATA_FRAME: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperRole {
    Export,
    Import,
    Recover,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Endpoint {
    Local,
    Remote { destination: String },
}

/// Typed control records reserved for the helper stream. No codec/process exists in Pass 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlFrame {
    Hello {
        version: u16,
        role: HelperRole,
    },
    Prepare {
        operation: OperationId,
        busid: BusId,
        incarnation: DeviceIncarnation,
    },
    Ready {
        operation: OperationId,
    },
    Stop {
        operation: OperationId,
    },
    Error {
        operation: OperationId,
        error: UsbError,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperFrame {
    Control(ControlFrame),
    Data(Vec<u8>),
}
