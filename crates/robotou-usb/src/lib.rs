//! USB forwarding's portable model and read-only inventory boundary.
//!
//! This crate deliberately contains no binding, elevation, or forwarding implementation yet.

mod backend;
mod error;
mod identity;
mod inventory;
mod protocol;
mod state;
mod unsupported;

#[cfg(target_os = "linux")]
pub mod linux;

pub use backend::{
    Clock, CommandOutput, CommandRunner, FakeCommandRunner, FakeSysfs, Privilege, RunningCommand,
    SystemCommand, VirtualClock,
};
pub use error::{UsbError, UsbErrorKind};
pub use identity::{
    BootIdentity, BootIdentityValue, BusId, DescriptorEvidence, DeviceIncarnation,
    KernelObjectIdentity, UsbId,
};
pub use inventory::{DriverSnapshot, InterfaceDriver, Safety, SysfsRead, UsbDevice, VhciPort};
pub use protocol::{
    ControlFrame, Endpoint, HelperFrame, HelperRole, OperationId, MAX_CONTROL_FRAME, MAX_DATA_FRAME,
};
pub use state::{
    reduce, AcquisitionScope, Effect, EffectKind, Event, GenerationCoverage, LeaseKey, Lifecycle,
    LocalObligation, OpId, OperationRecord, PreparationOutcome, PreparationStage,
    PreparedObligation, ReconcileOutcome, RemoteDetachOutcome, RemoteObligation, StopReason,
    SudoFailure, SudoOutcome, UnexpectedAcquisition, UsbState,
};
pub use unsupported::UnsupportedSysfs;

#[cfg(test)]
mod tests;

/// Construct the read-only inventory backend for this build target.
#[cfg(target_os = "linux")]
pub fn platform_inventory() -> Box<dyn SysfsRead> {
    let boot = linux::SystemBootIdentity.identity();
    Box::new(linux::LinuxSysfs::new(boot))
}

/// Construct an actionable unsupported backend on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub fn platform_inventory() -> Box<dyn SysfsRead> {
    Box::new(UnsupportedSysfs)
}
