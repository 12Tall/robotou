//! Linux USB inventory and fixed privileged process backends.

mod command;
pub mod export;
pub mod import;
pub mod journal;
mod launcher;
pub mod locks;
pub(crate) mod process;
pub mod safety;
mod sysfs;
mod transport;

pub use transport::UsbPump;

pub(crate) use command::resolve_system_tool;
pub use command::{
    classify_c_locale_diagnostic, probe_tools, LinuxCommandRunner, SystemTool, ToolDiagnostic,
    ToolProbe, COMMAND_TIMEOUT, TOOL_OUTPUT_LIMIT, TRUSTED_TOOL_PATH, VERSION_OUTPUT_LIMIT,
};
pub use journal::{
    ConnectedSocketMetadata, DriverTargetEvidence, GuardianIdentity, JournalOperation,
    JournalPhase, LeaseJournal, OwnedExportEvidence, RecoveryClass, RecoveryInspection,
    RootJournalStore, VerifiedRecovery, JOURNAL_SCHEMA, MAX_JOURNAL_BYTES, ROOT_PATH,
};
pub use launcher::{HelperChild, LinuxHelperSpawner, SudoMode};
pub use locks::{DeviceLock, ExporterLock, MutationLock, RootLeaseLocks};
pub use safety::{
    parse_match_busid, parse_usbip_status, CdcAssociationEvidence, CdcEthernetEvidence,
    DescendantEvidence, DescendantKind, EndpointCompanionEvidence, EndpointEvidence, IadEvidence,
    PrivilegedSysfs, RootInterfaceDescriptor, RootSnapshot, SavedDriverTarget, UsbSpeed,
    UsbipStatus,
};
pub use sysfs::{LinuxSysfs, SystemBootIdentity};

#[cfg(test)]
pub(crate) use sysfs::test_root_hub_name;
