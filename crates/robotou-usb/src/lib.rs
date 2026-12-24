//! USB forwarding's portable model, framing, helper entry points, and backend seams.

mod backend;
mod codec;
mod error;
pub mod helper;
mod identity;
mod inventory;
mod protocol;
mod state;
pub mod sudo;
mod unsupported;

#[cfg(target_os = "linux")]
pub mod linux;

pub use backend::{
    BindReceipt, Clock, CommandOutput, CommandRunner, CommandSettlement, ConnectedSocketPair,
    FakeCommandRunner, FakeSysfs, HelperPollFds, HelperProcess, HelperSpawner, JournalStore,
    KernelRequest, LeaseLockGuard, LeaseLocks, OperationAdmission, Privilege, ProcessSettlement,
    RealClock, RestorationDisposition, RestorationReceipt, RunningCommand, SafetyProbe,
    SocketFactory, SocketStream, SpawnBinding, StrictFakeJournalStore, StrictFakeLeaseLocks,
    StrictFakeSafetyProbe, StrictFakeSocketFactory, StrictFakeUsbKernel, SystemCommand, UsbKernel,
    VirtualClock, WorkerIdentity, LOOPBACK_ANY_PORT,
};
pub use codec::{read_helper_frame, write_helper_frame, FrameDecoder, FrameEncoder};
pub use error::{
    FailureReason, SafeLabel, UsbError, UsbErrorKind, UsbFailureDetail, MAX_FAILURE_LABEL_BYTES,
};
pub use helper::{dispatch_internal, parse_internal_request, InternalRequest};
pub use identity::{
    BootIdentity, BootIdentityValue, BusId, DescriptorEvidence, DeviceIncarnation,
    KernelObjectIdentity, UsbId,
};
pub use inventory::{DriverSnapshot, InterfaceDriver, Safety, SysfsRead, UsbDevice, VhciPort};
pub use protocol::{
    request_allowed, validate_lease_key, ControlFrame, Endpoint, FailureDetail, Hello,
    HelperCapabilities, HelperFrame, HelperPhase, HelperReply, HelperRequest, HelperRole,
    JournalId, LeaseHandle, LeaseNotice, LedgerDecision, Operation, OperationId, Renew,
    RequestLedger, ResultEnvelope, SessionId, StopLease, HELPER_PROTOCOL, MAX_CONTROL_FRAME,
    MAX_DATA_FRAME, MAX_DESTINATION_BYTES, MAX_INTERFACES_PER_DEVICE, MAX_LEASES_PER_SESSION,
    MAX_PROFILE_BYTES, MAX_SERIAL_BYTES, MAX_TOPOLOGY_BYTES,
};
pub use state::{
    reduce, AcquisitionScope, Effect, EffectKind, Event, GenerationCoverage, LeaseKey, Lifecycle,
    LocalObligation, OpId, OperationRecord, PreparationOutcome, PreparationStage,
    PreparedObligation, ReconcileOutcome, RemoteDetachOutcome, RemoteObligation, StopReason,
    SudoFailure, SudoOutcome, UnexpectedAcquisition, UsbState,
};
pub use sudo::{
    AttemptCanceller, AttemptTicket, CredentialScope, GrantedSudoSession, SettlementStatus,
    SudoAnswer, SudoAnswerSource, SudoAttempt, SudoAttemptState, SudoBroker, SudoChallenge,
    SudoLaunchOutcome, SudoRunResult, SudoSecret, CHALLENGE_LIFETIME, MAX_SUDO_SECRET,
    STARTUP_LIFETIME, SUDO_PROMPT_MARKER,
};
pub use unsupported::UnsupportedSysfs;

#[cfg(test)]
pub use backend::StrictFakeHelperSpawner;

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
