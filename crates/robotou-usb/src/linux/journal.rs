//! Root-owned, same-boot USB lease journals.
//!
//! Production opens only [`ROOT_PATH`]. Tests inject only a fixture root and the expected owner;
//! all type, mode, ownership, link-count, and no-follow checks are shared. Before any existing
//! record or lock is opened for data, its directory entry is checked with `fstatat` and the opened
//! descriptor must retain that device/inode identity. The remaining replacement window requires
//! write access to the already-verified root-owned `0700` directory, which only root has.

pub mod guardian;

use crate::{
    BootIdentityValue, DriverSnapshot, GenerationCoverage, JournalId, JournalStore, LeaseKey, OpId,
    SessionId, UsbError, UsbErrorKind,
};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use super::locks::{DeviceLock, RootLeaseLocks};

pub const ROOT_PATH: &str = "/run/robotou-usb/v1";
pub const JOURNAL_SCHEMA: u32 = 1;
pub const MAX_JOURNAL_BYTES: usize = 64 * 1024;
const ROOT_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;
const JOURNAL_OPEN_FLAGS: i32 =
    libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalPhase {
    Prepared,
    BindIntent,
    Bound,
    SocketIntent,
    Exporting,
    ReleaseIntent,
    RestoreIntent,
    LocallyRestored,
    RecoveryRequired,
    Complete,
}

impl JournalPhase {
    pub fn possible_mutation(self) -> bool {
        matches!(
            self,
            Self::BindIntent
                | Self::Bound
                | Self::SocketIntent
                | Self::Exporting
                | Self::ReleaseIntent
                | Self::RestoreIntent
                | Self::RecoveryRequired
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardianIdentity {
    pub pid: u32,
    pub start_time_ticks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverTargetEvidence {
    pub target: String,
    pub driver: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalOperation {
    pub op: OpId,
    pub covers: GenerationCoverage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedExportEvidence {
    pub match_entry_added: bool,
    pub export_binding_owned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectedSocketMetadata {
    pub local_port: u16,
    pub peer_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseJournal {
    pub schema: u32,
    pub journal_id: JournalId,
    pub session_id: SessionId,
    pub boot_id: String,
    pub initiating_uid: u32,
    pub key: LeaseKey,
    pub profile_id: String,
    pub guardian: GuardianIdentity,
    pub heartbeat_counter: u64,
    pub observed_incarnation: crate::DeviceIncarnation,
    pub original_drivers: DriverSnapshot,
    pub configuration_value: u8,
    pub interface_set: Vec<String>,
    pub driver_targets: Vec<DriverTargetEvidence>,
    pub export_entry_absent: bool,
    pub match_entry_absent: bool,
    pub owned_export: OwnedExportEvidence,
    pub connected_socket: Option<ConnectedSocketMetadata>,
    pub command_worker: Option<GuardianIdentity>,
    pub pending_operation: Option<JournalOperation>,
    pub last_observed_operation: Option<JournalOperation>,
    pub phase: JournalPhase,
}

impl LeaseJournal {
    pub fn validate(&self) -> Result<(), UsbError> {
        if self.schema != JOURNAL_SCHEMA {
            return Err(journal_error("unknown journal schema"));
        }
        if self.journal_id.as_str().is_empty()
            || self.session_id.as_str().is_empty()
            || self.boot_id.is_empty()
            || self.profile_id.len() > crate::MAX_PROFILE_BYTES
            || self.interface_set.len() > crate::MAX_INTERFACES_PER_DEVICE
            || self.driver_targets.len() > crate::MAX_INTERFACES_PER_DEVICE + 1
            || self.key.incarnation != self.observed_incarnation
            || self.original_drivers.busid.as_ref() != Some(&self.key.incarnation.busid)
            || self
                .interface_set
                .iter()
                .chain(self.driver_targets.iter().map(|target| &target.target))
                .any(|value| value.is_empty() || value.len() > crate::MAX_TOPOLOGY_BYTES)
            || self
                .pending_operation
                .iter()
                .chain(self.last_observed_operation.iter())
                .any(|operation| operation.op.owner != self.key)
            || (matches!(
                self.phase,
                JournalPhase::BindIntent
                    | JournalPhase::SocketIntent
                    | JournalPhase::ReleaseIntent
                    | JournalPhase::RestoreIntent
            ) != self.pending_operation.is_some())
        {
            return Err(journal_error("invalid journal record"));
        }
        if !matches!(self.key.incarnation.boot, BootIdentityValue::Known(ref value) if value == &self.boot_id)
        {
            return Err(journal_error("journal boot evidence is inconsistent"));
        }
        crate::validate_lease_key(&self.key).map_err(|_| journal_error("invalid journal lease"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryClass {
    LiveOwner,
    ChangedDuringInspection,
    UnverifiableDuringInspection,
    AbandonedSameUser,
    DifferentUser { initiating_uid: u32 },
    DifferentBoot,
    CorruptOrUnknownSchema,
    NoOwnershipEvidence,
    NeedsRecovery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryInspection {
    pub journal_id: JournalId,
    pub class: RecoveryClass,
}

#[derive(Debug)]
pub struct VerifiedRecovery {
    pub journal: LeaseJournal,
    device_lock: DeviceLock,
}

impl VerifiedRecovery {
    #[allow(dead_code)]
    pub(crate) fn into_parts(self) -> (LeaseJournal, DeviceLock) {
        (self.journal, self.device_lock)
    }
}

#[derive(Debug)]
pub struct RootJournalStore {
    pub(crate) tree: Arc<RootTree>,
    effects: Arc<dyn JournalEffects>,
}

impl RootJournalStore {
    /// Open the fixed production root. No caller in unit 2c1 invokes this constructor.
    pub fn production() -> Result<Self, UsbError> {
        Self::open_anchor(Path::new("/"), 0, Arc::new(OsJournalEffects))
    }

    fn open_anchor(
        anchor: &Path,
        expected_uid: u32,
        effects: Arc<dyn JournalEffects>,
    ) -> Result<Self, UsbError> {
        Ok(Self {
            tree: Arc::new(RootTree::open_anchor(anchor, expected_uid)?),
            effects,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(anchor: &Path, expected_uid: u32) -> Result<Self, UsbError> {
        Self::open_anchor(anchor, expected_uid, Arc::new(OsJournalEffects))
    }

    #[cfg(test)]
    fn for_test_effects(
        anchor: &Path,
        expected_uid: u32,
        effects: Arc<dyn JournalEffects>,
    ) -> Result<Self, UsbError> {
        Self::open_anchor(anchor, expected_uid, effects)
    }

    pub fn random_id() -> Result<JournalId, UsbError> {
        let mut bytes = [0_u8; 16];
        getrandom::getrandom(&mut bytes)
            .map_err(|_| journal_error("cannot obtain journal randomness"))?;
        let mut encoded = String::with_capacity(32);
        for byte in bytes {
            use std::fmt::Write as _;
            write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
        }
        JournalId::parse(&encoded)
    }

    pub fn create_record(&self, journal: &LeaseJournal) -> Result<(), UsbError> {
        journal.validate()?;
        self.create(&journal.journal_id, &serialize_record(journal)?)
    }

    pub fn read_record(&self, id: &JournalId) -> Result<LeaseJournal, UsbError> {
        let record = parse_record(&self.read(id)?)?;
        if &record.journal_id != id {
            return Err(journal_error("journal id does not match its file name"));
        }
        Ok(record)
    }

    /// Durably records write-ahead intent before a possible side effect.
    pub fn write_intent(
        &self,
        journal: &mut LeaseJournal,
        phase: JournalPhase,
        operation: JournalOperation,
    ) -> Result<(), UsbError> {
        if !matches!(
            phase,
            JournalPhase::BindIntent
                | JournalPhase::SocketIntent
                | JournalPhase::ReleaseIntent
                | JournalPhase::RestoreIntent
        ) {
            return Err(journal_error("phase is not a write-ahead intent"));
        }
        let old_pending = journal.pending_operation.replace(operation);
        let result = self.update_phase(journal, phase);
        if result.is_err() {
            journal.pending_operation = old_pending;
        }
        result
    }

    /// Durably records an observed result after the attempted side effect.
    pub fn commit_observation(
        &self,
        journal: &mut LeaseJournal,
        phase: JournalPhase,
    ) -> Result<(), UsbError> {
        if matches!(
            phase,
            JournalPhase::BindIntent
                | JournalPhase::SocketIntent
                | JournalPhase::ReleaseIntent
                | JournalPhase::RestoreIntent
        ) {
            return Err(journal_error("observation cannot be an intent phase"));
        }
        let pending = journal
            .pending_operation
            .take()
            .ok_or_else(|| journal_error("observation has no matching durable intent"))?;
        let old_observed = journal.last_observed_operation.replace(pending);
        let result = self.update_phase(journal, phase);
        if result.is_err() {
            journal.pending_operation = journal.last_observed_operation.take();
            journal.last_observed_operation = old_observed;
        }
        result
    }

    fn update_phase(
        &self,
        journal: &mut LeaseJournal,
        phase: JournalPhase,
    ) -> Result<(), UsbError> {
        let old = journal.phase;
        journal.phase = phase;
        let result = journal
            .validate()
            .and_then(|()| self.replace(&journal.journal_id, &serialize_record(journal)?));
        if result.is_err() {
            journal.phase = old;
        }
        result
    }

    pub fn inspect_recovery(
        &self,
        current_boot: &str,
        caller_uid: u32,
    ) -> Result<Vec<RecoveryInspection>, UsbError> {
        self.inspect_recovery_with_hook(current_boot, caller_uid, || {})
    }

    fn inspect_recovery_with_hook(
        &self,
        current_boot: &str,
        caller_uid: u32,
        before_lock: impl FnMut(),
    ) -> Result<Vec<RecoveryInspection>, UsbError> {
        self.inspect_recovery_with_hooks(current_boot, caller_uid, before_lock, entry_metadata)
    }

    fn inspect_recovery_with_hooks(
        &self,
        current_boot: &str,
        caller_uid: u32,
        mut before_lock: impl FnMut(),
        mut inspect_entry: impl FnMut(RawFd, &CStr) -> Result<(), std::io::Error>,
    ) -> Result<Vec<RecoveryInspection>, UsbError> {
        let mut result = Vec::new();
        for id in self.list_record_ids()? {
            let class = match self.read_record(&id) {
                Err(_) => Some(RecoveryClass::CorruptOrUnknownSchema),
                Ok(initial) => {
                    before_lock();
                    let locks = RootLeaseLocks::from_tree(Arc::clone(&self.tree));
                    match locks.probe_device_typed(&initial.key.incarnation.busid) {
                        Err(super::locks::LockProbeError::Other(error))
                            if error.kind == UsbErrorKind::Busy =>
                        {
                            match self.reread_busy(&id, &initial, &mut inspect_entry) {
                                BusyReread::Current => Some(RecoveryClass::LiveOwner),
                                BusyReread::Disappeared => None,
                                BusyReread::Changed => Some(RecoveryClass::ChangedDuringInspection),
                                BusyReread::Unverifiable => {
                                    Some(RecoveryClass::UnverifiableDuringInspection)
                                }
                            }
                        }
                        Err(super::locks::LockProbeError::Other(_)) => {
                            Some(RecoveryClass::CorruptOrUnknownSchema)
                        }
                        probe => match self.reread_current(&id, &initial) {
                            Err(_) => Some(RecoveryClass::CorruptOrUnknownSchema),
                            Ok(current) => Some(classify_unowned(
                                &current,
                                current_boot,
                                caller_uid,
                                matches!(probe, Err(super::locks::LockProbeError::Missing)),
                            )),
                        },
                    }
                }
            };
            if let Some(class) = class {
                result.push(RecoveryInspection {
                    journal_id: id,
                    class,
                });
            }
        }
        Ok(result)
    }

    /// Verifies recovery authority and pins the owner lock. Restoration is implemented in 2c3.
    pub fn authorize_recovery(
        &self,
        id: &JournalId,
        current_boot: &str,
        caller_uid: u32,
        administrator: bool,
    ) -> Result<VerifiedRecovery, UsbError> {
        self.authorize_recovery_with_hook(id, current_boot, caller_uid, administrator, || {})
    }

    fn authorize_recovery_with_hook(
        &self,
        id: &JournalId,
        current_boot: &str,
        caller_uid: u32,
        administrator: bool,
        before_lock: impl FnOnce(),
    ) -> Result<VerifiedRecovery, UsbError> {
        let initial = self.read_record(id)?;
        before_lock();
        let lock = RootLeaseLocks::from_tree(Arc::clone(&self.tree))
            .acquire_device_typed(&initial.key.incarnation.busid)
            .map_err(|error| {
                if error.kind == UsbErrorKind::Busy {
                    UsbError::new(UsbErrorKind::Busy, "lease owner is still live")
                } else {
                    error
                }
            })?;
        let journal = self.reread_current(id, &initial)?;
        if journal.key.incarnation.busid != initial.key.incarnation.busid {
            return Err(journal_error(
                "journal names a different device than the held lock",
            ));
        }
        if journal.boot_id != current_boot {
            return Err(journal_error("journal belongs to a different boot"));
        }
        if journal.initiating_uid != caller_uid && !administrator {
            return Err(UsbError::new(
                UsbErrorKind::RecoveryRequired,
                "journal belongs to a different user and needs an administrator",
            ));
        }
        Ok(VerifiedRecovery {
            journal,
            device_lock: lock,
        })
    }

    fn reread_current(
        &self,
        id: &JournalId,
        initial: &LeaseJournal,
    ) -> Result<LeaseJournal, UsbError> {
        let current = self.read_record(id)?;
        if !same_journal_identity(&current, initial) {
            return Err(journal_error(
                "journal identity changed before ownership was acquired",
            ));
        }
        Ok(current)
    }

    fn reread_busy(
        &self,
        id: &JournalId,
        initial: &LeaseJournal,
        inspect_entry: &mut impl FnMut(RawFd, &CStr) -> Result<(), std::io::Error>,
    ) -> BusyReread {
        match self.read_record(id) {
            Ok(current) if same_journal_identity(&current, initial) => BusyReread::Current,
            Ok(_) => BusyReread::Changed,
            Err(_) => match entry_presence_from_metadata(inspect_entry(
                self.tree.leases.as_raw_fd(),
                &record_name(id).expect("validated journal ID produces a valid file name"),
            )) {
                Ok(EntryPresence::Missing) => BusyReread::Disappeared,
                Ok(EntryPresence::Present) => BusyReread::Changed,
                Err(_) => BusyReread::Unverifiable,
            },
        }
    }

    fn list_record_ids(&self) -> Result<Vec<JournalId>, UsbError> {
        let listing = open_dir_at(self.tree.leases.as_raw_fd(), c".")?;
        // SAFETY: listing is a valid owned directory fd transferred to fdopendir.
        let directory = unsafe { libc::fdopendir(listing.into_raw_fd()) };
        if directory.is_null() {
            return Err(last_journal_error("cannot list lease journals"));
        }
        let mut ids = Vec::new();
        loop {
            // SAFETY: directory remains valid until closed below.
            let entry = unsafe { libc::readdir(directory) };
            if entry.is_null() {
                break;
            }
            // SAFETY: d_name is NUL-terminated by readdir.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            let Some(stem) = name.strip_suffix(b".json") else {
                continue;
            };
            if let Ok(text) = std::str::from_utf8(stem) {
                if let Ok(id) = JournalId::parse(text) {
                    ids.push(id);
                }
            }
        }
        // SAFETY: fdopendir owns the descriptor and closedir closes it once.
        if unsafe { libc::closedir(directory) } != 0 {
            return Err(last_journal_error("cannot close lease journal directory"));
        }
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(ids)
    }

    fn atomic_write(
        &self,
        id: &JournalId,
        bytes: &[u8],
        create_only: bool,
    ) -> Result<(), UsbError> {
        if bytes.len() > MAX_JOURNAL_BYTES {
            return Err(journal_error("journal is oversized"));
        }
        let final_name = record_name(id)?;
        let temp_name = self.random_temp_name()?;
        let temp = self.effects.create_temp(
            self.tree.leases.as_raw_fd(),
            &temp_name,
            self.tree.expected_uid,
        )?;
        let outcome = (|| {
            self.effects.write_all(&temp, bytes)?;
            self.effects.fsync_file(&temp)?;
            self.effects.publish(
                self.tree.leases.as_raw_fd(),
                &temp_name,
                &final_name,
                create_only,
            )?;
            self.effects.fsync_dir(&self.tree.leases)
        })();
        if outcome.is_err() {
            unlinkat_ignore(self.tree.leases.as_raw_fd(), &temp_name);
        }
        outcome
    }

    fn random_temp_name(&self) -> Result<CString, UsbError> {
        let id = Self::random_id()?;
        CString::new(format!(".{}.tmp", id.as_str()))
            .map_err(|_| journal_error("invalid temporary journal name"))
    }
}

impl JournalStore for RootJournalStore {
    fn create(&self, journal: &JournalId, bytes: &[u8]) -> Result<(), UsbError> {
        self.atomic_write(journal, bytes, true)
    }

    fn read(&self, journal: &JournalId) -> Result<Vec<u8>, UsbError> {
        let name = record_name(journal)?;
        let file = self.tree.open_regular(&self.tree.leases, &name, false)?;
        let metadata = file
            .metadata()
            .map_err(|_| last_journal_error("cannot inspect journal"))?;
        if metadata.len() > MAX_JOURNAL_BYTES as u64 {
            return Err(journal_error("journal is oversized"));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take((MAX_JOURNAL_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| last_journal_error("cannot read journal"))?;
        if bytes.len() > MAX_JOURNAL_BYTES {
            return Err(journal_error("journal is oversized"));
        }
        Ok(bytes)
    }

    fn replace(&self, journal: &JournalId, bytes: &[u8]) -> Result<(), UsbError> {
        let name = record_name(journal)?;
        let existing = self.tree.open_regular(&self.tree.leases, &name, false)?;
        drop(existing);
        self.atomic_write(journal, bytes, false)
    }

    fn remove(&self, journal: &JournalId) -> Result<(), UsbError> {
        let name = record_name(journal)?;
        let existing = self.tree.open_regular(&self.tree.leases, &name, false)?;
        drop(existing);
        // SAFETY: names are validated single components and the directory fd is owned.
        if unsafe { libc::unlinkat(self.tree.leases.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(last_journal_error("cannot remove journal"));
        }
        fsync_fd(
            self.tree.leases.as_raw_fd(),
            "cannot sync journal directory",
        )
    }
}

#[derive(Debug)]
pub(crate) struct RootTree {
    _anchor: OwnedFd,
    _run: OwnedFd,
    _robotou: OwnedFd,
    pub(crate) root: OwnedFd,
    pub(crate) leases: OwnedFd,
    pub(crate) devices: OwnedFd,
    pub(crate) expected_uid: u32,
}

impl RootTree {
    fn open_anchor(anchor: &Path, expected_uid: u32) -> Result<Self, UsbError> {
        let anchor = open_anchor(anchor)?;
        validate_ancestor(anchor.as_raw_fd(), expected_uid)?;
        let run = open_or_create_dir(anchor.as_raw_fd(), c"run", expected_uid, false)?;
        let robotou = open_or_create_dir(run.as_raw_fd(), c"robotou-usb", expected_uid, true)?;
        let root = open_or_create_dir(robotou.as_raw_fd(), c"v1", expected_uid, true)?;
        let leases = open_or_create_dir(root.as_raw_fd(), c"leases", expected_uid, true)?;
        let devices = open_or_create_dir(root.as_raw_fd(), c"devices", expected_uid, true)?;
        Ok(Self {
            _anchor: anchor,
            _run: run,
            _robotou: robotou,
            root,
            leases,
            devices,
            expected_uid,
        })
    }

    pub(crate) fn open_regular(
        &self,
        directory: &OwnedFd,
        name: &CStr,
        writable: bool,
    ) -> Result<File, UsbError> {
        self.open_regular_with_hook(directory, name, writable, || {})
    }

    fn open_regular_with_hook(
        &self,
        directory: &OwnedFd,
        name: &CStr,
        writable: bool,
        before_open: impl FnOnce(),
    ) -> Result<File, UsbError> {
        let identity = precheck_regular(directory.as_raw_fd(), name, "root-state file")?;
        before_open();
        let flags = if writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        // SAFETY: directory and name are valid; O_NOFOLLOW rejects final symlinks.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                flags | JOURNAL_OPEN_FLAGS,
            )
        };
        if fd < 0 {
            return Err(last_journal_error("cannot open root-state file"));
        }
        // SAFETY: successful openat returns one owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        validate_fd(
            file.as_raw_fd(),
            self.expected_uid,
            FILE_MODE,
            libc::S_IFREG,
            true,
        )?;
        if fd_identity(file.as_raw_fd())? != identity {
            return Err(journal_error("root-state file changed before open"));
        }
        clear_nonblock(file.as_raw_fd())?;
        Ok(file)
    }
}

trait JournalEffects: std::fmt::Debug + Send + Sync {
    fn create_temp(
        &self,
        directory: RawFd,
        name: &CStr,
        expected_uid: u32,
    ) -> Result<File, UsbError>;
    fn write_all(&self, file: &File, bytes: &[u8]) -> Result<(), UsbError>;
    fn fsync_file(&self, file: &File) -> Result<(), UsbError>;
    fn publish(
        &self,
        directory: RawFd,
        old: &CStr,
        new: &CStr,
        create_only: bool,
    ) -> Result<(), UsbError>;
    fn fsync_dir(&self, directory: &OwnedFd) -> Result<(), UsbError>;
}

#[derive(Debug)]
struct OsJournalEffects;

impl JournalEffects for OsJournalEffects {
    fn create_temp(
        &self,
        directory: RawFd,
        name: &CStr,
        expected_uid: u32,
    ) -> Result<File, UsbError> {
        create_temp_checked(directory, name, expected_uid, || Ok(()))
    }

    fn write_all(&self, file: &File, bytes: &[u8]) -> Result<(), UsbError> {
        let mut file = file;
        file.write_all(bytes)
            .map_err(|_| last_journal_error("cannot write journal"))
    }

    fn fsync_file(&self, file: &File) -> Result<(), UsbError> {
        fsync_fd(file.as_raw_fd(), "cannot sync journal")
    }

    fn publish(
        &self,
        directory: RawFd,
        old: &CStr,
        new: &CStr,
        create_only: bool,
    ) -> Result<(), UsbError> {
        // SAFETY: both names are validated components in the same owned directory.
        let result = if create_only {
            unsafe {
                libc::renameat2(
                    directory,
                    old.as_ptr(),
                    directory,
                    new.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            }
        } else {
            unsafe { libc::renameat(directory, old.as_ptr(), directory, new.as_ptr()) }
        };
        if result == 0 {
            return Ok(());
        }
        map_publish_error(std::io::Error::last_os_error(), create_only)
    }

    fn fsync_dir(&self, directory: &OwnedFd) -> Result<(), UsbError> {
        fsync_fd(directory.as_raw_fd(), "cannot sync journal directory")
    }
}

fn map_publish_error(error: std::io::Error, create_only: bool) -> Result<(), UsbError> {
    match error.raw_os_error() {
        Some(libc::EEXIST) if create_only => Err(UsbError::new(
            UsbErrorKind::AlreadyExists,
            "journal already exists",
        )),
        Some(libc::ENOSYS) | Some(libc::EINVAL) if create_only => Err(UsbError::new(
            UsbErrorKind::Unsupported,
            "no-clobber journal publication is unsupported",
        )),
        _ => Err(journal_error(format!("cannot rename journal: {error}"))),
    }
}

fn create_temp_checked(
    directory: RawFd,
    name: &CStr,
    expected_uid: u32,
    after_create: impl FnOnce() -> Result<(), UsbError>,
) -> Result<File, UsbError> {
    // SAFETY: valid directory/name; O_EXCL and O_NOFOLLOW prevent precreation/link attacks.
    let fd = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_CLOEXEC
                | libc::O_NOFOLLOW
                | libc::O_NOCTTY
                | libc::O_NONBLOCK,
            FILE_MODE,
        )
    };
    if fd < 0 {
        return Err(last_journal_error("cannot create temporary journal"));
    }
    // SAFETY: successful openat returns one owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let validation = after_create().and_then(|()| {
        validate_fd(
            file.as_raw_fd(),
            expected_uid,
            FILE_MODE,
            libc::S_IFREG,
            true,
        )?;
        clear_nonblock(file.as_raw_fd())
    });
    if let Err(error) = validation {
        drop(file);
        unlinkat_ignore(directory, name);
        return Err(error);
    }
    Ok(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusyReread {
    Current,
    Disappeared,
    Changed,
    Unverifiable,
}

fn same_journal_identity(left: &LeaseJournal, right: &LeaseJournal) -> bool {
    left.journal_id == right.journal_id
        && left.session_id == right.session_id
        && left.boot_id == right.boot_id
        && left.initiating_uid == right.initiating_uid
        && left.key == right.key
}

fn classify_unowned(
    record: &LeaseJournal,
    current_boot: &str,
    caller_uid: u32,
    missing_lock: bool,
) -> RecoveryClass {
    if record.boot_id != current_boot {
        RecoveryClass::DifferentBoot
    } else if record.initiating_uid != caller_uid {
        RecoveryClass::DifferentUser {
            initiating_uid: record.initiating_uid,
        }
    } else if record.pending_operation.is_some() || record.phase.possible_mutation() {
        RecoveryClass::NeedsRecovery
    } else if missing_lock {
        RecoveryClass::NoOwnershipEvidence
    } else {
        RecoveryClass::AbandonedSameUser
    }
}

fn serialize_record(record: &LeaseJournal) -> Result<Vec<u8>, UsbError> {
    let bytes = serde_json::to_vec(record).map_err(|_| journal_error("cannot encode journal"))?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        return Err(journal_error("journal is oversized"));
    }
    Ok(bytes)
}

fn parse_record(bytes: &[u8]) -> Result<LeaseJournal, UsbError> {
    if bytes.len() > MAX_JOURNAL_BYTES {
        return Err(journal_error("journal is oversized"));
    }
    let record: LeaseJournal =
        serde_json::from_slice(bytes).map_err(|_| journal_error("corrupt journal"))?;
    record.validate()?;
    Ok(record)
}

fn record_name(id: &JournalId) -> Result<CString, UsbError> {
    CString::new(format!("{}.json", id.as_str())).map_err(|_| journal_error("invalid journal id"))
}

fn open_anchor(path: &Path) -> Result<OwnedFd, UsbError> {
    let bytes = path.as_os_str().as_bytes();
    let path = CString::new(bytes).map_err(|_| journal_error("invalid fixture anchor"))?;
    // SAFETY: path is NUL-terminated and flags reject a final symlink.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(last_journal_error("cannot open root-state anchor"));
    }
    // SAFETY: successful open returns one owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_or_create_dir(
    parent: RawFd,
    name: &CStr,
    expected_uid: u32,
    exact_private_mode: bool,
) -> Result<OwnedFd, UsbError> {
    match open_dir_at(parent, name) {
        Ok(directory) => {
            validate_directory(directory.as_raw_fd(), expected_uid, exact_private_mode)?;
            Ok(directory)
        }
        Err(open_error) => {
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: parent/name and output storage are valid.
            let result = unsafe {
                libc::fstatat(
                    parent,
                    name.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT) {
                return Err(open_error);
            }
            // SAFETY: creation is descriptor-relative beneath an already checked parent.
            if unsafe { libc::mkdirat(parent, name.as_ptr(), ROOT_MODE) } != 0 {
                return Err(last_journal_error("cannot create root-state directory"));
            }
            let directory = open_dir_at(parent, name)?;
            validate_directory(directory.as_raw_fd(), expected_uid, exact_private_mode)?;
            Ok(directory)
        }
    }
}

fn validate_directory(
    fd: RawFd,
    expected_uid: u32,
    exact_private_mode: bool,
) -> Result<(), UsbError> {
    if exact_private_mode {
        validate_fd(fd, expected_uid, ROOT_MODE, libc::S_IFDIR, false)?;
    } else {
        validate_ancestor(fd, expected_uid)?;
    }
    Ok(())
}

fn validate_ancestor(fd: RawFd, expected_uid: u32) -> Result<(), UsbError> {
    let stat = validate_any_fd(fd)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
        || stat.st_uid != expected_uid
        || stat.st_mode & 0o022 != 0
    {
        return Err(journal_error("root-state ancestor is unsafe"));
    }
    Ok(())
}

fn open_dir_at(directory: RawFd, name: &CStr) -> Result<OwnedFd, UsbError> {
    // SAFETY: directory/name are valid and O_NOFOLLOW rejects a symlinked component.
    let fd = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(last_journal_error("cannot open root-state directory"));
    }
    // SAFETY: successful openat returns one owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn validate_fd(
    fd: RawFd,
    expected_uid: u32,
    expected_mode: u32,
    expected_type: u32,
    require_single_link: bool,
) -> Result<libc::stat, UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fd is valid and stat points to writable initialized-on-success storage.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(last_journal_error("cannot inspect root-state object"));
    }
    // SAFETY: fstat succeeded.
    let stat = unsafe { stat.assume_init() };
    let mode = stat.st_mode;
    if mode & libc::S_IFMT != expected_type
        || mode & 0o7777 != expected_mode
        || stat.st_uid != expected_uid
        || (require_single_link && stat.st_nlink != 1)
    {
        return Err(journal_error(
            "root-state object has unsafe type, mode, owner, or link count",
        ));
    }
    Ok(stat)
}

pub(crate) fn fd_identity(fd: RawFd) -> Result<(u64, u64), UsbError> {
    let stat = validate_any_fd(fd)?;
    Ok((stat.st_dev, stat.st_ino))
}

pub(crate) fn precheck_regular(
    directory: RawFd,
    name: &CStr,
    description: &str,
) -> Result<(u64, u64), UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory/name and output storage are valid; the named entry itself is inspected.
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(last_journal_error("cannot inspect root-state entry"));
    }
    // SAFETY: fstatat succeeded.
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(journal_error(format!(
            "{description} is not a regular file"
        )));
    }
    Ok((stat.st_dev, stat.st_ino))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryPresence {
    Present,
    Missing,
}

fn entry_metadata(directory: RawFd, name: &CStr) -> Result<(), std::io::Error> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory/name and output storage are valid.
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn entry_presence_from_metadata(
    metadata: Result<(), std::io::Error>,
) -> Result<EntryPresence, std::io::Error> {
    match metadata {
        Ok(()) => Ok(EntryPresence::Present),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(EntryPresence::Missing),
        Err(error) => Err(error),
    }
}

pub(crate) fn path_identity(directory: RawFd, name: &CStr) -> Result<(u64, u64), UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: arguments are valid and AT_SYMLINK_NOFOLLOW checks the named object itself.
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(last_journal_error("cannot recheck lock path"));
    }
    // SAFETY: fstatat succeeded.
    let stat = unsafe { stat.assume_init() };
    Ok((stat.st_dev, stat.st_ino))
}

fn validate_any_fd(fd: RawFd) -> Result<libc::stat, UsbError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fd and output pointer are valid.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(last_journal_error("cannot inspect descriptor"));
    }
    // SAFETY: fstat succeeded.
    Ok(unsafe { stat.assume_init() })
}

fn clear_nonblock(fd: RawFd) -> Result<(), UsbError> {
    // SAFETY: F_GETFL/F_SETFL operate on the valid owned descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(last_journal_error("cannot configure root-state file"));
    }
    Ok(())
}

fn fsync_fd(fd: RawFd, message: &'static str) -> Result<(), UsbError> {
    // SAFETY: fd is valid for fsync.
    if unsafe { libc::fsync(fd) } != 0 {
        return Err(last_journal_error(message));
    }
    Ok(())
}

fn unlinkat_ignore(directory: RawFd, name: &CStr) {
    // SAFETY: best-effort cleanup of our exclusive temporary name.
    unsafe {
        libc::unlinkat(directory, name.as_ptr(), 0);
    }
}

fn journal_error(message: impl Into<String>) -> UsbError {
    UsbError::new(UsbErrorKind::Journal, message)
}

fn last_journal_error(message: &'static str) -> UsbError {
    let error = std::io::Error::last_os_error();
    journal_error(format!("{message}: {error}"))
}

use std::os::fd::IntoRawFd;

#[cfg(test)]
mod tests {
    mod guardian_tests;
    use super::*;
    use crate::{
        BusId, DescriptorEvidence, DeviceIncarnation, KernelObjectIdentity, OperationId, UsbId,
    };
    use std::collections::{BTreeMap, HashSet};
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Mutex;
    use tempfile::TempDir;

    fn uid() -> u32 {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() }
    }

    fn fixture() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().join("anchor");
        fs::create_dir(&anchor).unwrap();
        fs::set_permissions(&anchor, fs::Permissions::from_mode(ROOT_MODE)).unwrap();
        let root = anchor.join("run/robotou-usb/v1");
        (temp, anchor, root)
    }

    fn isolated_test_name(helper: &str) -> String {
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        format!("{module}::{helper}")
    }

    fn run_isolated(helper: &str, marker: &str, extra_env: Option<(&str, String)>) {
        let name = isolated_test_name(helper);
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &name,
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("ROBOTOU_USB_JOURNAL_ISOLATED_HELPER", helper);
        if let Some((key, value)) = extra_env {
            command.env(key, value);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "isolated helper {name} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(marker),
            "isolated helper {name} omitted result marker {marker:?}:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    fn is_isolated_helper(name: &str) -> bool {
        std::env::var("ROBOTOU_USB_JOURNAL_ISOLATED_HELPER").as_deref() == Ok(name)
    }

    fn watchdog<T: Send + 'static>(action: impl FnOnce() -> T + Send + 'static) -> T {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(action()).ok());
        receive
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("nonblocking lock acquisition hung until the watchdog")
    }

    fn snapshot_tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn walk(base: &Path, path: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
            let mut entries: Vec<_> = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            for entry in entries {
                let relative = entry
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if entry.is_dir() {
                    out.insert(relative, None);
                    walk(base, &entry, out);
                } else {
                    out.insert(relative, Some(fs::read(&entry).unwrap()));
                }
            }
        }
        let mut result = BTreeMap::new();
        walk(root, root, &mut result);
        result
    }

    fn record(id: &str, phase: JournalPhase) -> LeaseJournal {
        let busid = BusId::parse("1-2.3").unwrap();
        let incarnation = DeviceIncarnation {
            boot: BootIdentityValue::Known("boot-a".into()),
            topology_path: "pci/usb/1-2.3".into(),
            busid: busid.clone(),
            busnum: 1,
            devnum: 2,
            id: UsbId {
                vendor: 0x1234,
                product: 0xabcd,
            },
            serial: Some(b"serial".to_vec()),
            serial_truncated: false,
            descriptors: DescriptorEvidence {
                bcd_device: 0x100,
                device_class: 0,
                configuration_count: 1,
            },
            kernel_object: KernelObjectIdentity {
                device: 7,
                inode: 9,
            },
        };
        LeaseJournal {
            schema: JOURNAL_SCHEMA,
            journal_id: JournalId::parse(id).unwrap(),
            session_id: SessionId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap(),
            boot_id: "boot-a".into(),
            initiating_uid: uid(),
            key: LeaseKey {
                instance: "instance".into(),
                destination: "host".into(),
                generation: 1,
                operation: OperationId(2),
                incarnation: incarnation.clone(),
            },
            profile_id: "profile".into(),
            guardian: GuardianIdentity {
                pid: 123,
                start_time_ticks: 456,
            },
            heartbeat_counter: 7,
            observed_incarnation: incarnation,
            original_drivers: DriverSnapshot {
                busid: Some(busid),
                device_driver: Some("driver".into()),
                interfaces: vec![],
            },
            configuration_value: 1,
            interface_set: vec!["1-2.3:1.0".into()],
            driver_targets: vec![DriverTargetEvidence {
                target: "1-2.3".into(),
                driver: Some("driver".into()),
            }],
            export_entry_absent: true,
            match_entry_absent: true,
            owned_export: OwnedExportEvidence {
                match_entry_added: false,
                export_binding_owned: false,
            },
            connected_socket: None,
            command_worker: None,
            pending_operation: None,
            last_observed_operation: None,
            phase,
        }
    }

    fn journal_operation(journal: &LeaseJournal) -> JournalOperation {
        JournalOperation {
            op: OpId {
                owner: journal.key.clone(),
                sequence: 3,
            },
            covers: GenerationCoverage {
                local: 4,
                remote: 5,
            },
        }
    }

    #[test]
    fn tree_checks_modes_symlinks_wrong_types_links_and_owner() {
        let (_temp, anchor, root) = fixture();
        assert!(RootJournalStore::for_test(&anchor, uid()).is_ok());

        fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(RootJournalStore::for_test(&anchor, uid()).is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(ROOT_MODE)).unwrap();

        fs::remove_dir(root.join("leases")).unwrap();
        std::os::unix::fs::symlink(root.join("devices"), root.join("leases")).unwrap();
        assert!(RootJournalStore::for_test(&anchor, uid()).is_err());
        fs::remove_file(root.join("leases")).unwrap();
        fs::write(root.join("leases"), b"wrong type").unwrap();
        fs::set_permissions(root.join("leases"), fs::Permissions::from_mode(ROOT_MODE)).unwrap();
        assert!(RootJournalStore::for_test(&anchor, uid()).is_err());
    }

    #[test]
    fn anchor_symlink_is_rejected_on_an_otherwise_valid_tree() {
        let (temp, anchor, _root) = fixture();
        RootJournalStore::for_test(&anchor, uid()).unwrap();
        let link = temp.path().join("anchor-link");
        std::os::unix::fs::symlink(&anchor, &link).unwrap();
        assert!(RootJournalStore::for_test(&link, uid()).is_err());
    }

    #[test]
    fn every_tree_depth_rejects_unsafe_permissions_and_symlinks() {
        for relative in [
            "",
            "run",
            "run/robotou-usb",
            "run/robotou-usb/v1",
            "run/robotou-usb/v1/leases",
            "run/robotou-usb/v1/devices",
        ] {
            let (_temp, anchor, _root) = fixture();
            RootJournalStore::for_test(&anchor, uid()).unwrap();
            let path = anchor.join(relative);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o770)).unwrap();
            assert!(
                RootJournalStore::for_test(&anchor, uid()).is_err(),
                "unsafe permissions accepted at {relative:?}"
            );
        }

        for relative in [
            "run",
            "run/robotou-usb",
            "run/robotou-usb/v1",
            "run/robotou-usb/v1/leases",
            "run/robotou-usb/v1/devices",
        ] {
            let (temp, anchor, _root) = fixture();
            RootJournalStore::for_test(&anchor, uid()).unwrap();
            let path = anchor.join(relative);
            if path.is_dir() {
                fs::remove_dir_all(&path).unwrap();
            }
            let target = temp.path().join("symlink-target");
            fs::create_dir(&target).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(ROOT_MODE)).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(
                RootJournalStore::for_test(&anchor, uid()).is_err(),
                "symlink accepted at {relative}"
            );
        }
    }

    #[test]
    fn missing_tree_is_created_and_owner_checks_are_independently_sensitive() {
        let (_temp, anchor, root) = fixture();
        assert!(!anchor.join("run").exists());
        RootJournalStore::for_test(&anchor, uid()).unwrap();
        for relative in [
            "run",
            "run/robotou-usb",
            "run/robotou-usb/v1",
            "run/robotou-usb/v1/leases",
            "run/robotou-usb/v1/devices",
        ] {
            assert!(anchor.join(relative).is_dir());
        }
        assert!(root.is_dir());

        for relative in [
            "",
            "run",
            "run/robotou-usb",
            "run/robotou-usb/v1",
            "run/robotou-usb/v1/leases",
            "run/robotou-usb/v1/devices",
        ] {
            let (_temp, anchor, _root) = fixture();
            RootJournalStore::for_test(&anchor, uid()).unwrap();
            let directory = open_anchor(&anchor.join(relative)).unwrap();
            let exact = !matches!(relative, "" | "run");
            assert!(
                validate_directory(directory.as_raw_fd(), uid().wrapping_add(1), exact,).is_err()
            );
        }

        let (_temp, anchor, _root) = fixture();
        RootJournalStore::for_test(&anchor, uid()).unwrap();
        assert!(RootJournalStore::for_test(&anchor, uid().wrapping_add(1)).is_err());
    }

    #[test]
    fn journal_file_attacks_are_rejected_without_repair() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let id = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let path = root.join("leases").join(format!("{}.json", id.as_str()));

        fs::write(&path, b"bad").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(store.read(&id).is_err());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o666
        );

        fs::remove_file(&path).unwrap();
        let symlink_target = root.join("leases/symlink-target");
        fs::write(&symlink_target, b"followed").unwrap();
        fs::set_permissions(&symlink_target, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        std::os::unix::fs::symlink("symlink-target", &path).unwrap();
        assert!(store.read(&id).is_err());

        fs::remove_file(&path).unwrap();
        let target = root.join("leases/target");
        fs::write(&target, b"bad").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        fs::hard_link(&target, &path).unwrap();
        assert!(store.read(&id).is_err());
        assert_eq!(fs::metadata(&target).unwrap().nlink(), 2);

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        assert!(store.read(&id).is_err());
    }

    #[test]
    fn journal_type_is_checked_before_the_data_open() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let id = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let name = record_name(&id).unwrap();
        let path = root.join("leases").join(format!("{}.json", id.as_str()));
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: fixture path is valid and private to this test.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), FILE_MODE) }, 0);
        let hook_called = std::cell::Cell::new(false);
        let result = store
            .tree
            .open_regular_with_hook(&store.tree.leases, &name, false, || hook_called.set(true));
        assert!(result.is_err());
        assert!(
            !hook_called.get(),
            "special file reached the data-open hook"
        );
    }

    #[test]
    fn journal_identity_must_match_the_pre_open_check() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let id = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let name = record_name(&id).unwrap();
        let path = root.join("leases").join(format!("{}.json", id.as_str()));
        let moved = root.join("leases/prechecked.json");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        let result = store
            .tree
            .open_regular_with_hook(&store.tree.leases, &name, false, || {
                fs::rename(&path, &moved).unwrap();
                fs::write(&path, b"new").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
            });
        assert!(result.is_err());
    }

    #[test]
    fn journal_opener_retains_required_flags() {
        assert_eq!(JOURNAL_OPEN_FLAGS & libc::O_NONBLOCK, libc::O_NONBLOCK);
        assert_eq!(JOURNAL_OPEN_FLAGS & libc::O_NOFOLLOW, libc::O_NOFOLLOW);
        assert_eq!(JOURNAL_OPEN_FLAGS & libc::O_CLOEXEC, libc::O_CLOEXEC);
        assert_eq!(JOURNAL_OPEN_FLAGS & libc::O_NOCTTY, libc::O_NOCTTY);
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let id = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let name = record_name(&id).unwrap();
        let path = root.join("leases").join(format!("{}.json", id.as_str()));
        fs::write(&path, b"record").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        store
            .tree
            .open_regular_with_hook(&store.tree.leases, &name, false, || {})
            .unwrap();
        let checked = std::cell::Cell::new(false);
        store
            .tree
            .open_regular_with_hook(&store.tree.leases, &name, false, || {
                checked.set(true);
            })
            .unwrap();
        assert!(checked.get());
    }

    #[test]
    fn fifo_record_is_refused_without_blocking() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let id = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let path = root.join("leases").join(format!("{}.json", id.as_str()));
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: fixture path is valid and private to this test.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), FILE_MODE) }, 0);
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(store.inspect_recovery("boot-a", uid())).unwrap());
        let received = receive.recv_timeout(std::time::Duration::from_secs(30));
        assert!(
            received.is_ok(),
            "FIFO journal open hung until the watchdog"
        );
        let result = received.unwrap().unwrap();
        assert_eq!(result[0].class, RecoveryClass::CorruptOrUnknownSchema);
    }

    #[test]
    fn embedded_id_must_match_the_selected_file_name() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let selected = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let other = record("fedcba9876543210fedcba9876543210", JournalPhase::Prepared);
        let path = root
            .join("leases")
            .join(format!("{}.json", selected.as_str()));
        fs::write(&path, serialize_record(&other).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        assert_eq!(
            store.inspect_recovery("boot-a", uid()).unwrap()[0].class,
            RecoveryClass::CorruptOrUnknownSchema
        );
        assert!(store
            .authorize_recovery(&selected, "boot-a", uid(), false)
            .is_err());
    }

    #[test]
    fn corrupt_oversized_unknown_schema_unknown_field_and_boot_are_classified() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let ids = [
            "00000000000000000000000000000001",
            "00000000000000000000000000000002",
            "00000000000000000000000000000003",
            "00000000000000000000000000000004",
        ];
        let paths: Vec<_> = ids
            .iter()
            .map(|id| root.join("leases").join(format!("{id}.json")))
            .collect();
        fs::write(&paths[0], b"not json").unwrap();
        fs::write(&paths[1], vec![b'x'; MAX_JOURNAL_BYTES + 1]).unwrap();
        let mut unknown = serde_json::to_value(record(ids[2], JournalPhase::Prepared)).unwrap();
        unknown["schema"] = serde_json::json!(999);
        fs::write(&paths[2], serde_json::to_vec(&unknown).unwrap()).unwrap();
        let mut other_boot = record(ids[3], JournalPhase::Prepared);
        other_boot.boot_id = "boot-b".into();
        if let BootIdentityValue::Known(value) = &mut other_boot.key.incarnation.boot {
            *value = "boot-b".into();
        }
        other_boot.observed_incarnation = other_boot.key.incarnation.clone();
        fs::write(&paths[3], serialize_record(&other_boot).unwrap()).unwrap();
        for path in &paths {
            fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        }

        let classes: Vec<_> = store
            .inspect_recovery("boot-a", uid())
            .unwrap()
            .into_iter()
            .map(|item| item.class)
            .collect();
        assert_eq!(
            classes,
            vec![
                RecoveryClass::CorruptOrUnknownSchema,
                RecoveryClass::CorruptOrUnknownSchema,
                RecoveryClass::CorruptOrUnknownSchema,
                RecoveryClass::DifferentBoot,
            ]
        );

        let mut value = serde_json::to_value(record(ids[0], JournalPhase::Prepared)).unwrap();
        value["password"] = serde_json::json!("sentinel-secret");
        assert!(parse_record(&serde_json::to_vec(&value).unwrap()).is_err());
        let mut nested = serde_json::to_value(record(ids[0], JournalPhase::Prepared)).unwrap();
        nested["original_drivers"]["unexpected"] = serde_json::json!(true);
        assert!(parse_record(&serde_json::to_vec(&nested).unwrap()).is_err());
    }

    #[derive(Debug)]
    struct FaultEffects {
        fail: &'static str,
        seen: Mutex<Vec<&'static str>>,
        os: OsJournalEffects,
    }

    impl FaultEffects {
        fn step(&self, name: &'static str) -> Result<(), UsbError> {
            self.seen.lock().unwrap().push(name);
            if self.fail == name {
                Err(journal_error(format!("fault at {name}")))
            } else {
                Ok(())
            }
        }
    }

    impl JournalEffects for FaultEffects {
        fn create_temp(
            &self,
            directory: RawFd,
            name: &CStr,
            expected_uid: u32,
        ) -> Result<File, UsbError> {
            self.step("create")?;
            self.os.create_temp(directory, name, expected_uid)
        }
        fn write_all(&self, file: &File, bytes: &[u8]) -> Result<(), UsbError> {
            self.step("write")?;
            self.os.write_all(file, bytes)
        }
        fn fsync_file(&self, file: &File) -> Result<(), UsbError> {
            self.step("fsync_file")?;
            self.os.fsync_file(file)
        }
        fn publish(
            &self,
            directory: RawFd,
            old: &CStr,
            new: &CStr,
            create_only: bool,
        ) -> Result<(), UsbError> {
            self.step("rename")?;
            self.os.publish(directory, old, new, create_only)
        }
        fn fsync_dir(&self, directory: &OwnedFd) -> Result<(), UsbError> {
            self.step("fsync_dir")?;
            self.os.fsync_dir(directory)
        }
    }

    #[test]
    fn atomic_faults_leave_old_or_new_and_preserve_required_order() {
        let steps = ["create", "write", "fsync_file", "rename", "fsync_dir"];
        for fail in steps {
            let (_temp, anchor, _root) = fixture();
            let base = RootJournalStore::for_test(&anchor, uid()).unwrap();
            let mut old = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
            base.create_record(&old).unwrap();
            let effects = Arc::new(FaultEffects {
                fail,
                seen: Mutex::new(Vec::new()),
                os: OsJournalEffects,
            });
            let store =
                RootJournalStore::for_test_effects(&anchor, uid(), effects.clone()).unwrap();
            let operation = journal_operation(&old);
            assert!(store
                .write_intent(&mut old, JournalPhase::BindIntent, operation)
                .is_err());
            let disk = base.read_record(&old.journal_id).unwrap();
            let expected = if fail == "fsync_dir" {
                JournalPhase::BindIntent
            } else {
                JournalPhase::Prepared
            };
            assert_eq!(disk.phase, expected, "fault at {fail}");
            let seen = effects.seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                steps[..=steps.iter().position(|step| step == &fail).unwrap()]
            );
        }
    }

    #[derive(Debug)]
    struct PublicationErrnoEffects {
        errno: i32,
        os: OsJournalEffects,
    }

    impl JournalEffects for PublicationErrnoEffects {
        fn create_temp(
            &self,
            directory: RawFd,
            name: &CStr,
            expected_uid: u32,
        ) -> Result<File, UsbError> {
            self.os.create_temp(directory, name, expected_uid)
        }
        fn write_all(&self, file: &File, bytes: &[u8]) -> Result<(), UsbError> {
            self.os.write_all(file, bytes)
        }
        fn fsync_file(&self, file: &File) -> Result<(), UsbError> {
            self.os.fsync_file(file)
        }
        fn publish(
            &self,
            _directory: RawFd,
            _old: &CStr,
            _new: &CStr,
            create_only: bool,
        ) -> Result<(), UsbError> {
            map_publish_error(std::io::Error::from_raw_os_error(self.errno), create_only)
        }
        fn fsync_dir(&self, _directory: &OwnedFd) -> Result<(), UsbError> {
            unreachable!()
        }
    }

    #[test]
    fn unsupported_no_clobber_publication_errnos_are_typed() {
        for errno in [libc::ENOSYS, libc::EINVAL] {
            let (_temp, anchor, _root) = fixture();
            let store = RootJournalStore::for_test_effects(
                &anchor,
                uid(),
                Arc::new(PublicationErrnoEffects {
                    errno,
                    os: OsJournalEffects,
                }),
            )
            .unwrap();
            let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
            let error = store.create_record(&journal).unwrap_err();
            assert_eq!(error.kind, UsbErrorKind::Unsupported, "errno {errno}");
        }
    }

    #[derive(Debug)]
    struct PostCreateValidationFault;

    impl JournalEffects for PostCreateValidationFault {
        fn create_temp(
            &self,
            directory: RawFd,
            name: &CStr,
            expected_uid: u32,
        ) -> Result<File, UsbError> {
            create_temp_checked(directory, name, expected_uid, || {
                Err(journal_error("injected post-create validation fault"))
            })
        }
        fn write_all(&self, _file: &File, _bytes: &[u8]) -> Result<(), UsbError> {
            unreachable!()
        }
        fn fsync_file(&self, _file: &File) -> Result<(), UsbError> {
            unreachable!()
        }
        fn publish(
            &self,
            _directory: RawFd,
            _old: &CStr,
            _new: &CStr,
            _create_only: bool,
        ) -> Result<(), UsbError> {
            unreachable!()
        }
        fn fsync_dir(&self, _directory: &OwnedFd) -> Result<(), UsbError> {
            unreachable!()
        }
    }

    #[test]
    fn post_create_validation_failure_removes_exclusive_temporary_file() {
        let (_temp, anchor, root) = fixture();
        let store =
            RootJournalStore::for_test_effects(&anchor, uid(), Arc::new(PostCreateValidationFault))
                .unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        assert!(store.create_record(&journal).is_err());
        let names: Vec<_> = fs::read_dir(root.join("leases"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.is_empty(), "temporary journal leaked: {names:?}");
    }

    #[derive(Debug, Default)]
    struct CreateRaceState {
        second_ready: bool,
        first_done: bool,
    }

    #[derive(Debug)]
    struct CreateRaceEffects {
        first: bool,
        state: Arc<(Mutex<CreateRaceState>, std::sync::Condvar)>,
        os: OsJournalEffects,
    }

    impl JournalEffects for CreateRaceEffects {
        fn create_temp(
            &self,
            directory: RawFd,
            name: &CStr,
            expected_uid: u32,
        ) -> Result<File, UsbError> {
            self.os.create_temp(directory, name, expected_uid)
        }
        fn write_all(&self, file: &File, bytes: &[u8]) -> Result<(), UsbError> {
            self.os.write_all(file, bytes)
        }
        fn fsync_file(&self, file: &File) -> Result<(), UsbError> {
            self.os.fsync_file(file)
        }
        fn publish(
            &self,
            directory: RawFd,
            old: &CStr,
            new: &CStr,
            create_only: bool,
        ) -> Result<(), UsbError> {
            let (mutex, changed) = &*self.state;
            if self.first {
                let mut state = mutex.lock().unwrap();
                while !state.second_ready {
                    state = changed.wait(state).unwrap();
                }
                drop(state);
                let result = self.os.publish(directory, old, new, create_only);
                let mut state = mutex.lock().unwrap();
                state.first_done = true;
                changed.notify_all();
                result
            } else {
                let mut state = mutex.lock().unwrap();
                state.second_ready = true;
                changed.notify_all();
                while !state.first_done {
                    state = changed.wait(state).unwrap();
                }
                drop(state);
                self.os.publish(directory, old, new, create_only)
            }
        }
        fn fsync_dir(&self, directory: &OwnedFd) -> Result<(), UsbError> {
            self.os.fsync_dir(directory)
        }
    }

    #[test]
    fn concurrent_creators_never_overwrite_the_first_commit() {
        let (_temp, anchor, _root) = fixture();
        let state = Arc::new((
            Mutex::new(CreateRaceState::default()),
            std::sync::Condvar::new(),
        ));
        let first_store = RootJournalStore::for_test_effects(
            &anchor,
            uid(),
            Arc::new(CreateRaceEffects {
                first: true,
                state: Arc::clone(&state),
                os: OsJournalEffects,
            }),
        )
        .unwrap();
        let second_store = RootJournalStore::for_test_effects(
            &anchor,
            uid(),
            Arc::new(CreateRaceEffects {
                first: false,
                state,
                os: OsJournalEffects,
            }),
        )
        .unwrap();
        let first = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        let mut second = first.clone();
        second.heartbeat_counter = 999;
        let id = first.journal_id.clone();
        let first_bytes = serialize_record(&first).unwrap();
        let second_bytes = serialize_record(&second).unwrap();
        let first_thread = std::thread::spawn(move || first_store.create(&id, &first_bytes));
        let second_id = second.journal_id.clone();
        let second_thread =
            std::thread::spawn(move || second_store.create(&second_id, &second_bytes));
        assert!(first_thread.join().unwrap().is_ok());
        assert!(
            matches!(
                second_thread.join().unwrap(),
                Err(UsbError {
                    kind: UsbErrorKind::AlreadyExists,
                    ..
                })
            ),
            "the second create must report AlreadyExists"
        );
        let reader = RootJournalStore::for_test(&anchor, uid()).unwrap();
        assert_eq!(reader.read_record(&first.journal_id).unwrap(), first);
    }

    #[test]
    fn intent_and_observation_retain_operation_and_generation_coverage() {
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let operation = journal_operation(&journal);
        store
            .write_intent(&mut journal, JournalPhase::BindIntent, operation.clone())
            .unwrap();
        let intent = store.read_record(&journal.journal_id).unwrap();
        assert_eq!(intent.pending_operation, Some(operation.clone()));
        assert_eq!(intent.last_observed_operation, None);
        store
            .commit_observation(&mut journal, JournalPhase::Bound)
            .unwrap();
        let observed = store.read_record(&journal.journal_id).unwrap();
        assert_eq!(observed.pending_operation, None);
        assert_eq!(observed.last_observed_operation, Some(operation));
    }

    #[test]
    fn incomplete_intent_is_possible_mutation_and_needs_recovery() {
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let operation = journal_operation(&journal);
        store
            .write_intent(&mut journal, JournalPhase::BindIntent, operation)
            .unwrap();
        assert_eq!(
            store.inspect_recovery("boot-a", uid()).unwrap()[0].class,
            RecoveryClass::NeedsRecovery
        );
    }

    #[test]
    fn independent_classifier_never_trusts_a_safe_phase_with_pending_work() {
        let mut journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Complete);
        journal.pending_operation = Some(journal_operation(&journal));
        assert_eq!(
            classify_unowned(&journal, "boot-a", uid(), false),
            RecoveryClass::NeedsRecovery
        );
    }

    #[test]
    fn pending_operations_in_non_intent_phases_are_corrupt_typed_and_raw() {
        for (index, phase) in [
            JournalPhase::Prepared,
            JournalPhase::LocallyRestored,
            JournalPhase::Complete,
        ]
        .into_iter()
        .enumerate()
        {
            let (_temp, anchor, root) = fixture();
            let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
            let id = format!("{index:032x}");
            let mut journal = record(&id, phase);
            journal.pending_operation = Some(journal_operation(&journal));
            assert!(store.create_record(&journal).is_err(), "typed {phase:?}");

            let path = root.join("leases").join(format!("{id}.json"));
            fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
            assert!(
                store.read_record(&journal.journal_id).is_err(),
                "raw {phase:?}"
            );
            assert_eq!(
                store.inspect_recovery("boot-a", uid()).unwrap()[0].class,
                RecoveryClass::CorruptOrUnknownSchema,
                "raw {phase:?} inspection"
            );
        }
    }

    #[test]
    fn verified_recovery_consumes_into_the_retained_device_lock() {
        run_isolated(
            "isolated_verified_recovery_consumes_into_lock",
            "ROBOTOU_RESULT recovery-lock-consumed",
            None,
        );
    }

    #[test]
    #[ignore]
    fn isolated_verified_recovery_consumes_into_lock() {
        if !is_isolated_helper("isolated_verified_recovery_consumes_into_lock") {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let verified = store
            .authorize_recovery(&journal.journal_id, "boot-a", uid(), false)
            .unwrap();
        let busid = verified.journal.key.incarnation.busid.clone();
        verified.device_lock.set_open_file_description_offset(37);
        let contender_anchor = anchor.clone();
        let contender_busid = busid.clone();
        let error = watchdog(move || {
            RootLeaseLocks::for_test(&contender_anchor, uid())
                .unwrap()
                .acquire_device_typed(&contender_busid)
                .unwrap_err()
        });
        assert_eq!(error.kind, UsbErrorKind::Busy);

        let (current, lock) = verified.into_parts();
        assert_eq!(current, journal);
        assert_eq!(lock.open_file_description_offset(), 37);
        let contender_anchor = anchor.clone();
        let contender_busid = busid.clone();
        let error = watchdog(move || {
            RootLeaseLocks::for_test(&contender_anchor, uid())
                .unwrap()
                .acquire_device_typed(&contender_busid)
                .unwrap_err()
        });
        assert_eq!(error.kind, UsbErrorKind::Busy);

        drop(lock);
        let released = watchdog(move || {
            RootLeaseLocks::for_test(&anchor, uid())
                .unwrap()
                .acquire_device_typed(&busid)
                .unwrap()
        });
        drop(released);
        println!("ROBOTOU_RESULT recovery-lock-consumed");
    }

    #[test]
    fn recovery_inspection_is_idempotent_and_authorization_refuses_unsafe_cases() {
        run_isolated(
            "isolated_recovery_inspection_and_authorization",
            "ROBOTOU_RESULT recovery-inspection-ok",
            None,
        );
    }

    #[test]
    #[ignore]
    fn isolated_recovery_inspection_and_authorization() {
        if !is_isolated_helper("isolated_recovery_inspection_and_authorization") {
            return;
        }
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let journal = record(id, JournalPhase::Bound);
        store.create_record(&journal).unwrap();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let live = locks
            .acquire_device_typed(&journal.key.incarnation.busid)
            .unwrap();
        let inspect_anchor = anchor.clone();
        assert_eq!(
            watchdog(move || {
                RootJournalStore::for_test(&inspect_anchor, uid())
                    .unwrap()
                    .inspect_recovery("boot-a", uid())
            })
            .unwrap()[0]
                .class,
            RecoveryClass::LiveOwner
        );
        let auth_anchor = anchor.clone();
        let auth_id = journal.journal_id.clone();
        assert!(watchdog(move || {
            RootJournalStore::for_test(&auth_anchor, uid())
                .unwrap()
                .authorize_recovery(&auth_id, "boot-a", uid(), false)
                .map(drop)
        })
        .is_err());
        drop(live);

        let first = store.inspect_recovery("boot-a", uid()).unwrap();
        let second = store.inspect_recovery("boot-a", uid()).unwrap();
        assert_eq!(first, second);
        assert_eq!(first[0].class, RecoveryClass::NeedsRecovery);
        assert!(store
            .authorize_recovery(&journal.journal_id, "other-boot", uid(), false)
            .is_err());
        assert_eq!(
            store
                .inspect_recovery("boot-a", uid().wrapping_add(1))
                .unwrap()[0]
                .class,
            RecoveryClass::DifferentUser {
                initiating_uid: uid()
            }
        );
        assert!(store
            .authorize_recovery(&journal.journal_id, "boot-a", uid().wrapping_add(1), false)
            .is_err());
        drop(
            store
                .authorize_recovery(&journal.journal_id, "boot-a", uid().wrapping_add(1), true)
                .unwrap(),
        );
        drop(
            store
                .authorize_recovery(&journal.journal_id, "boot-a", uid(), false)
                .unwrap(),
        );

        let path = root
            .join("leases")
            .join(format!("{}.json", journal.journal_id.as_str()));
        fs::write(&path, b"corrupt").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        assert!(store
            .authorize_recovery(&journal.journal_id, "boot-a", uid(), false)
            .is_err());
        println!("ROBOTOU_RESULT recovery-inspection-ok");
    }

    #[test]
    fn recovery_rereads_current_record_after_acquiring_device_lock() {
        run_isolated(
            "isolated_recovery_rereads_current_record",
            "ROBOTOU_RESULT recovery-reread-ok",
            None,
        );
    }

    #[test]
    #[ignore]
    fn isolated_recovery_rereads_current_record() {
        if !is_isolated_helper("isolated_recovery_rereads_current_record") {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let writer = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let owner = RootLeaseLocks::for_test(&anchor, uid())
            .unwrap()
            .acquire_device_typed(&journal.key.incarnation.busid)
            .unwrap();
        let operation = journal_operation(&journal);
        let selected = journal.journal_id.clone();
        let verified = store
            .authorize_recovery_with_hook(&selected, "boot-a", uid(), false, move || {
                writer
                    .write_intent(&mut journal, JournalPhase::BindIntent, operation)
                    .unwrap();
                drop(owner);
            })
            .unwrap();
        assert_eq!(verified.journal.phase, JournalPhase::BindIntent);
        assert!(verified.journal.pending_operation.is_some());
        println!("ROBOTOU_RESULT recovery-reread-ok");
    }

    #[test]
    fn recovery_refuses_a_record_removed_before_lock_acquisition() {
        run_isolated(
            "isolated_recovery_refuses_removed_record",
            "ROBOTOU_RESULT recovery-removed-ok",
            None,
        );
    }

    #[test]
    #[ignore]
    fn isolated_recovery_refuses_removed_record() {
        if !is_isolated_helper("isolated_recovery_refuses_removed_record") {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let remover = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let owner = RootLeaseLocks::for_test(&anchor, uid())
            .unwrap()
            .acquire_device_typed(&journal.key.incarnation.busid)
            .unwrap();
        let id = journal.journal_id.clone();
        let selected = id.clone();
        let result =
            store.authorize_recovery_with_hook(&selected, "boot-a", uid(), false, move || {
                remover.remove(&id).unwrap();
                drop(owner);
            });
        assert!(result.is_err(), "authorization accepted a removed record");
        println!("ROBOTOU_RESULT recovery-removed-ok");
    }

    #[test]
    fn inspection_class_comes_from_the_under_lock_reread() {
        run_isolated(
            "isolated_inspection_uses_under_lock_reread",
            "ROBOTOU_RESULT inspection-reread-ok",
            None,
        );
    }

    #[test]
    #[ignore]
    fn isolated_inspection_uses_under_lock_reread() {
        if !is_isolated_helper("isolated_inspection_uses_under_lock_reread") {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let writer = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let owner = RootLeaseLocks::for_test(&anchor, uid())
            .unwrap()
            .acquire_device_typed(&journal.key.incarnation.busid)
            .unwrap();
        let operation = journal_operation(&journal);
        let mut owner = Some(owner);
        let result = store
            .inspect_recovery_with_hook("boot-a", uid(), move || {
                writer
                    .write_intent(&mut journal, JournalPhase::BindIntent, operation.clone())
                    .unwrap();
                drop(owner.take());
            })
            .unwrap();
        assert_eq!(result[0].class, RecoveryClass::NeedsRecovery);
        println!("ROBOTOU_RESULT inspection-reread-ok");
    }

    #[test]
    fn busy_inspection_omits_a_record_removed_during_inspection() {
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let remover = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let owner = RootLeaseLocks::for_test(&anchor, uid())
            .unwrap()
            .acquire_device_typed(&journal.key.incarnation.busid)
            .unwrap();
        let id = journal.journal_id.clone();
        let result = watchdog(move || {
            let _owner = owner;
            store.inspect_recovery_with_hook("boot-a", uid(), move || {
                remover.remove(&id).unwrap();
            })
        })
        .unwrap();
        assert!(result.is_empty(), "a disappeared Busy record was reported");
    }

    #[test]
    fn busy_inspection_refuses_a_changed_journal_identity() {
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let writer = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let owner = RootLeaseLocks::for_test(&anchor, uid())
            .unwrap()
            .acquire_device_typed(&journal.key.incarnation.busid)
            .unwrap();
        let mut changed = journal.clone();
        changed.session_id = SessionId::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
        let bytes = serialize_record(&changed).unwrap();
        let id = journal.journal_id.clone();
        let result = watchdog(move || {
            let _owner = owner;
            store.inspect_recovery_with_hook("boot-a", uid(), move || {
                writer.replace(&id, &bytes).unwrap();
            })
        })
        .unwrap();
        assert_eq!(result[0].class, RecoveryClass::ChangedDuringInspection);
    }

    #[test]
    fn busy_inspection_keeps_a_record_when_metadata_is_unverifiable() {
        watchdog(|| {
            let metadata_error =
                entry_presence_from_metadata(Err(std::io::Error::from_raw_os_error(libc::EIO)));
            assert_eq!(metadata_error.unwrap_err().raw_os_error(), Some(libc::EIO));

            let (_temp, anchor, _root) = fixture();
            let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
            let writer = RootJournalStore::for_test(&anchor, uid()).unwrap();
            let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
            store.create_record(&journal).unwrap();
            let _owner = RootLeaseLocks::for_test(&anchor, uid())
                .unwrap()
                .acquire_device_typed(&journal.key.incarnation.busid)
                .unwrap();
            let id = journal.journal_id.clone();
            let result = store
                .inspect_recovery_with_hooks(
                    "boot-a",
                    uid(),
                    move || writer.replace(&id, b"{").unwrap(),
                    |_, _| Err(std::io::Error::from_raw_os_error(libc::EIO)),
                )
                .unwrap();
            assert_eq!(result.len(), 1, "an unverifiable record was omitted");
            assert_eq!(result[0].class, RecoveryClass::UnverifiableDuringInspection);
        });
    }

    #[test]
    fn recovery_refuses_identity_key_device_and_filename_changes_under_lock() {
        run_isolated(
            "isolated_recovery_refuses_changed_under_lock_evidence",
            "ROBOTOU_RESULT changed-evidence-ok",
            None,
        );
    }

    #[test]
    #[ignore]
    fn isolated_recovery_refuses_changed_under_lock_evidence() {
        if !is_isolated_helper("isolated_recovery_refuses_changed_under_lock_evidence") {
            return;
        }

        for case in ["identity", "key", "device", "filename"] {
            let (_temp, anchor, _root) = fixture();
            let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
            let writer = RootJournalStore::for_test(&anchor, uid()).unwrap();
            let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
            store.create_record(&journal).unwrap();
            let owner = RootLeaseLocks::for_test(&anchor, uid())
                .unwrap()
                .acquire_device_typed(&journal.key.incarnation.busid)
                .unwrap();
            let mut changed = journal.clone();
            match case {
                "identity" => {
                    changed.session_id =
                        SessionId::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
                }
                "key" => {
                    changed.key.generation += 1;
                }
                "device" => {
                    let busid = BusId::parse("2-4.5").unwrap();
                    changed.key.incarnation.busid = busid.clone();
                    changed.observed_incarnation = changed.key.incarnation.clone();
                    changed.original_drivers.busid = Some(busid);
                }
                "filename" => {
                    changed.journal_id =
                        JournalId::parse("fedcba9876543210fedcba9876543210").unwrap();
                }
                _ => unreachable!(),
            }
            changed.validate().unwrap();
            let bytes = serialize_record(&changed).unwrap();
            let id = journal.journal_id.clone();
            let selected = id.clone();
            let result =
                store.authorize_recovery_with_hook(&selected, "boot-a", uid(), false, move || {
                    writer.replace(&id, &bytes).unwrap();
                    drop(owner);
                });
            assert!(result.is_err(), "accepted changed {case} evidence");
        }
        println!("ROBOTOU_RESULT changed-evidence-ok");
    }

    #[test]
    fn prepared_record_with_missing_lock_has_no_ownership_evidence() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        assert_eq!(
            store.inspect_recovery("boot-a", uid()).unwrap()[0].class,
            RecoveryClass::NoOwnershipEvidence
        );
        assert!(root
            .join("leases")
            .join(format!("{}.json", journal.journal_id.as_str()))
            .exists());
    }

    #[test]
    fn recovery_liveness_ignores_both_reaped_and_live_pids() {
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let dead_pid = child.id();
        assert!(child.wait().unwrap().success());
        run_isolated(
            "isolated_recovery_liveness_ignores_pids",
            "ROBOTOU_RESULT recovery-pids-ok",
            Some(("ROBOTOU_USB_REAPED_PID", dead_pid.to_string())),
        );
    }

    #[test]
    #[ignore]
    fn isolated_recovery_liveness_ignores_pids() {
        if !is_isolated_helper("isolated_recovery_liveness_ignores_pids") {
            return;
        }
        let dead_pid = std::env::var("ROBOTOU_USB_REAPED_PID")
            .unwrap()
            .parse()
            .unwrap();
        let (_temp, anchor, _root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut dead = record("00000000000000000000000000000001", JournalPhase::Prepared);
        dead.guardian.pid = dead_pid;
        let mut live = record("00000000000000000000000000000002", JournalPhase::Prepared);
        live.guardian.pid = std::process::id();
        store.create_record(&dead).unwrap();
        store.create_record(&live).unwrap();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        drop(
            locks
                .acquire_device_typed(&dead.key.incarnation.busid)
                .unwrap(),
        );

        let classes: Vec<_> = store
            .inspect_recovery("boot-a", uid())
            .unwrap()
            .into_iter()
            .map(|item| item.class)
            .collect();
        assert_eq!(
            classes,
            vec![
                RecoveryClass::AbandonedSameUser,
                RecoveryClass::AbandonedSameUser
            ]
        );

        let held = locks
            .acquire_device_typed(&dead.key.incarnation.busid)
            .unwrap();
        let inspect_anchor = anchor.clone();
        assert_eq!(
            watchdog(move || {
                RootJournalStore::for_test(&inspect_anchor, uid())
                    .unwrap()
                    .inspect_recovery("boot-a", uid())
            })
            .unwrap()[0]
                .class,
            RecoveryClass::LiveOwner,
            "a reaped PID cannot override a held owner lock"
        );
        drop(held);
        println!("ROBOTOU_RESULT recovery-pids-ok");
    }

    #[test]
    fn inspection_changes_no_directory_entry_or_file_byte_with_missing_lock() {
        let (_temp, anchor, root) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let journal = record("0123456789abcdef0123456789abcdef", JournalPhase::Prepared);
        store.create_record(&journal).unwrap();
        let before = snapshot_tree(&root);
        assert_eq!(
            store.inspect_recovery("boot-a", uid()).unwrap()[0].class,
            RecoveryClass::NoOwnershipEvidence
        );
        assert_eq!(snapshot_tree(&root), before);
        assert!(!root.join("devices/1-2.3.lock").exists());
    }

    #[test]
    fn journal_serialization_has_no_secret_payload_path_shell_or_stderr_fields() {
        let bytes = serialize_record(&record(
            "0123456789abcdef0123456789abcdef",
            JournalPhase::Prepared,
        ))
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        for forbidden in [
            "sentinel-secret",
            "password",
            "usb_payload",
            "user_path",
            "shell_text",
            "raw_stderr",
        ] {
            assert!(!text.contains(forbidden));
        }
        let keys: HashSet<_> = serde_json::from_str::<serde_json::Value>(&text)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert!(!keys.contains("password"));
    }

    #[test]
    fn random_ids_are_valid_and_distinct() {
        let first = RootJournalStore::random_id().unwrap();
        let second = RootJournalStore::random_id().unwrap();
        assert_ne!(first, second);
        JournalId::parse(first.as_str()).unwrap();
    }
}
