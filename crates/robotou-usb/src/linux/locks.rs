//! Descriptor-owned, nonblocking USB lease locks.
//!
//! Lock order is `ExporterLock` (session lifetime), then a `DeviceLock` reservation, with
//! `MutationLock` taken only for one short mutation lane. Every acquisition uses `LOCK_NB`, so
//! code never waits for another lock while holding one. Lock files are retained permanently;
//! release only closes the descriptor and never unlinks or recreates the inode.
//!
//! robotou never forks without exec. Every lock descriptor is `O_CLOEXEC`, so an exec'd child
//! cannot inherit one. A fork-only inherited copy is never explicitly unlocked: closing one copy
//! cannot release the parent's shared open-file-description lock. If foreign code nevertheless
//! keeps an inherited copy alive, recovery errs toward "live owner" and refuses; it never steals.

use crate::{BusId, LeaseLockGuard, LeaseLocks, UsbError, UsbErrorKind};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::Arc;

use super::journal::{fd_identity, path_identity, precheck_regular, RootTree};

const LOCK_OPEN_FLAGS: i32 =
    libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK;

#[derive(Debug)]
pub struct RootLeaseLocks {
    tree: Arc<RootTree>,
}

impl RootLeaseLocks {
    /// Open the fixed production root. No caller in unit 2c1 invokes this constructor.
    pub fn production() -> Result<Self, UsbError> {
        // RootTree's constructor is intentionally shared through RootJournalStore.
        let store = super::journal::RootJournalStore::production()?;
        Ok(Self::from_tree(store.tree))
    }

    pub(crate) fn from_tree(tree: Arc<RootTree>) -> Self {
        Self { tree }
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: &std::path::Path, expected_uid: u32) -> Result<Self, UsbError> {
        let store = super::journal::RootJournalStore::for_test(path, expected_uid)?;
        Ok(Self::from_tree(store.tree))
    }

    pub fn acquire_export_typed(&self) -> Result<ExporterLock, UsbError> {
        Ok(ExporterLock {
            _owned: acquire(
                &self.tree,
                self.tree.root.as_raw_fd(),
                c"export.lock",
                true,
                |_| {},
            )?,
        })
    }

    pub fn acquire_mutation_typed(&self) -> Result<MutationLock, UsbError> {
        Ok(MutationLock {
            _owned: acquire(
                &self.tree,
                self.tree.root.as_raw_fd(),
                c"mutation.lock",
                true,
                |_| {},
            )?,
        })
    }

    pub fn acquire_device_typed(&self, busid: &BusId) -> Result<DeviceLock, UsbError> {
        self.acquire_device_inner(busid, true, |_| {})
    }

    pub(crate) fn probe_device_typed(&self, busid: &BusId) -> Result<DeviceLock, LockProbeError> {
        self.acquire_device_inner(busid, false, |_| {})
            .map_err(|error| {
                if error.kind == UsbErrorKind::Unavailable {
                    LockProbeError::Missing
                } else {
                    LockProbeError::Other(error)
                }
            })
    }

    fn acquire_device_inner(
        &self,
        busid: &BusId,
        create: bool,
        hook: impl FnOnce(RawFd),
    ) -> Result<DeviceLock, UsbError> {
        let name = device_name(busid)?;
        Ok(DeviceLock {
            _owned: acquire(
                &self.tree,
                self.tree.devices.as_raw_fd(),
                &name,
                create,
                hook,
            )?,
        })
    }

    #[cfg(test)]
    fn acquire_export_with_hook(&self, hook: impl FnOnce(RawFd)) -> Result<ExporterLock, UsbError> {
        Ok(ExporterLock {
            _owned: acquire_with_hooks(
                &self.tree,
                self.tree.root.as_raw_fd(),
                c"export.lock",
                true,
                || {},
                |_| {},
                hook,
            )?,
        })
    }

    #[cfg(test)]
    fn acquire_export_with_open_hooks(
        &self,
        before_open: impl FnOnce(),
        after_open: impl FnOnce(RawFd),
    ) -> Result<ExporterLock, UsbError> {
        Ok(ExporterLock {
            _owned: acquire_with_hooks(
                &self.tree,
                self.tree.root.as_raw_fd(),
                c"export.lock",
                true,
                before_open,
                after_open,
                |_| {},
            )?,
        })
    }
}

impl LeaseLocks for RootLeaseLocks {
    fn acquire_export(&self) -> Result<Box<dyn LeaseLockGuard>, UsbError> {
        Ok(Box::new(self.acquire_export_typed()?))
    }

    fn acquire_mutation(&self) -> Result<Box<dyn LeaseLockGuard>, UsbError> {
        Ok(Box::new(self.acquire_mutation_typed()?))
    }

    fn acquire_device(&self, busid: &BusId) -> Result<Box<dyn LeaseLockGuard>, UsbError> {
        Ok(Box::new(self.acquire_device_typed(busid)?))
    }
}

#[derive(Debug)]
struct OwnedFlock {
    _file: File,
    _identity: (u64, u64),
}

impl OwnedFlock {
    #[cfg(test)]
    fn identity(&self) -> (u64, u64) {
        self._identity
    }
}

#[derive(Debug)]
pub struct ExporterLock {
    _owned: OwnedFlock,
}
#[derive(Debug)]
pub struct MutationLock {
    _owned: OwnedFlock,
}
#[derive(Debug)]
pub struct DeviceLock {
    _owned: OwnedFlock,
}

#[derive(Debug)]
pub(crate) enum LockProbeError {
    Missing,
    Other(UsbError),
}

impl LeaseLockGuard for ExporterLock {}
impl LeaseLockGuard for MutationLock {}
impl LeaseLockGuard for DeviceLock {}

#[cfg(test)]
impl DeviceLock {
    pub(crate) fn set_open_file_description_offset(&self, offset: i64) {
        assert_eq!(
            unsafe { libc::lseek(self._owned._file.as_raw_fd(), offset, libc::SEEK_SET) },
            offset
        );
    }

    pub(crate) fn open_file_description_offset(&self) -> i64 {
        let offset = unsafe { libc::lseek(self._owned._file.as_raw_fd(), 0, libc::SEEK_CUR) };
        assert!(offset >= 0, "cannot inspect device-lock description offset");
        offset
    }
}

fn acquire(
    tree: &RootTree,
    directory: RawFd,
    name: &CStr,
    create: bool,
    after_flock: impl FnOnce(RawFd),
) -> Result<OwnedFlock, UsbError> {
    acquire_with_hooks(tree, directory, name, create, || {}, |_| {}, after_flock)
}

fn acquire_with_hooks(
    tree: &RootTree,
    directory: RawFd,
    name: &CStr,
    create: bool,
    before_open: impl FnOnce(),
    after_open: impl FnOnce(RawFd),
    after_flock: impl FnOnce(RawFd),
) -> Result<OwnedFlock, UsbError> {
    let (mut expected_identity, create_flags) =
        match precheck_regular(directory, name, "lease lock") {
            Ok(identity) => (Some(identity), 0),
            Err(_) if entry_is_missing(directory, name) && create => {
                (None, libc::O_CREAT | libc::O_EXCL)
            }
            Err(_) if entry_is_missing(directory, name) => {
                return Err(UsbError::new(
                    UsbErrorKind::Unavailable,
                    "lease lock has no ownership evidence",
                ));
            }
            Err(error) => return Err(error),
        };
    before_open();
    // SAFETY: valid owned directory/name. O_NOFOLLOW rejects a symlink and O_EXCL never replaces.
    let mut fd = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            LOCK_OPEN_FLAGS | create_flags,
            0o600,
        )
    };
    if fd < 0
        && create_flags != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST)
    {
        // A cooperating caller created the first inode after our missing-entry check. Take the
        // checked existing-entry path once; never weaken exclusive creation into an unchecked open.
        expected_identity = Some(precheck_regular(directory, name, "lease lock")?);
        // SAFETY: the entry was just checked, and O_NOFOLLOW still rejects a final symlink.
        fd = unsafe { libc::openat(directory, name.as_ptr(), LOCK_OPEN_FLAGS, 0) };
    }
    if fd < 0 {
        return Err(UsbError::new(
            UsbErrorKind::Journal,
            format!(
                "cannot open lease lock: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }
    // SAFETY: successful openat returns one owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    after_open(file.as_raw_fd());
    validate_lock_file(tree, &file)?;
    let identity = fd_identity(file.as_raw_fd())?;
    if expected_identity.is_some_and(|expected| expected != identity) {
        return Err(UsbError::new(
            UsbErrorKind::Journal,
            "lease lock changed before open",
        ));
    }
    clear_nonblock(file.as_raw_fd())?;
    // SAFETY: flock acts on our valid descriptor and is explicitly nonblocking.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(UsbError::new(UsbErrorKind::Busy, "lease lock is busy"));
        }
        return Err(lock_io_error("cannot acquire lease lock"));
    }
    after_flock(file.as_raw_fd());
    if path_identity(directory, name)? != identity {
        return Err(UsbError::new(
            UsbErrorKind::Journal,
            "lease lock path changed during acquisition",
        ));
    }
    Ok(OwnedFlock {
        _file: file,
        _identity: identity,
    })
}

fn entry_is_missing(directory: RawFd, name: &CStr) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory/name and output storage are valid.
    let result = unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)
}

fn validate_lock_file(tree: &RootTree, file: &File) -> Result<(), UsbError> {
    let metadata = file
        .metadata()
        .map_err(|_| lock_io_error("cannot inspect lease lock"))?;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !metadata.file_type().is_file()
        || metadata.permissions().mode() & 0o7777 != 0o600
        || metadata.uid() != tree.expected_uid
        || metadata.nlink() != 1
    {
        return Err(UsbError::new(
            UsbErrorKind::Journal,
            "lease lock has unsafe type, mode, owner, or link count",
        ));
    }
    Ok(())
}

fn clear_nonblock(fd: RawFd) -> Result<(), UsbError> {
    // SAFETY: F_GETFL/F_SETFL operate on the valid owned descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(lock_io_error("cannot configure lease lock"));
    }
    Ok(())
}

fn device_name(busid: &BusId) -> Result<CString, UsbError> {
    CString::new(format!("{}.lock", busid.as_str()))
        .map_err(|_| UsbError::new(UsbErrorKind::InvalidBusId, "invalid device lock name"))
}

fn lock_io_error(message: &'static str) -> UsbError {
    UsbError::new(
        UsbErrorKind::Journal,
        format!("{message}: {}", std::io::Error::last_os_error()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::Duration;
    use tempfile::TempDir;

    fn uid() -> u32 {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() }
    }

    fn watchdog<T: Send + 'static>(action: impl FnOnce() -> T + Send + 'static) -> T {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(action()).ok());
        receive
            .recv_timeout(Duration::from_secs(30))
            .expect("nonblocking lock acquisition hung until the watchdog")
    }

    fn assert_busy_with_watchdog(action: impl FnOnce() -> Result<(), UsbError> + Send + 'static) {
        let result = watchdog(action);
        assert!(
            result.is_err(),
            "contended acquisition unexpectedly succeeded"
        );
        assert_eq!(result.unwrap_err().kind, UsbErrorKind::Busy);
    }

    fn fixture() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().join("anchor");
        fs::create_dir(&anchor).unwrap();
        fs::set_permissions(&anchor, fs::Permissions::from_mode(0o700)).unwrap();
        let root = anchor.join("run/robotou-usb/v1");
        (temp, anchor, root)
    }

    fn isolated_test_name(helper: &str) -> String {
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        format!("{module}::{helper}")
    }

    fn run_isolated(helper: &str, marker: &str) {
        let name = isolated_test_name(helper);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &name,
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("ROBOTOU_USB_LOCK_ISOLATED_HELPER", helper)
            .output()
            .unwrap();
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
        std::env::var("ROBOTOU_USB_LOCK_ISOLATED_HELPER").as_deref() == Ok(name)
    }

    #[test]
    fn exporter_and_device_contention_are_busy_without_waiting() {
        let (_temp, anchor, _root) = fixture();
        let first = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let exporter = first.acquire_export_typed().unwrap();
        assert_busy_with_watchdog(move || second.acquire_export_typed().map(drop));

        let busid = BusId::parse("1-2.3").unwrap();
        let device = first.acquire_device_typed(&busid).unwrap();
        let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        assert_busy_with_watchdog(move || second.acquire_device_typed(&busid).map(drop));
        drop((exporter, device));
    }

    #[test]
    fn concurrent_first_creator_is_reported_as_busy() {
        watchdog(|| {
            let (_temp, anchor, _root) = fixture();
            let first = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
            let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
            let held = std::cell::RefCell::new(None);
            let result = second.acquire_export_with_open_hooks(
                || {
                    *held.borrow_mut() = Some(first.acquire_export_typed().unwrap());
                },
                |_| {},
            );
            assert_eq!(result.unwrap_err().kind, UsbErrorKind::Busy);
            assert!(held.borrow().is_some(), "the racing creator lost its lock");
        });
    }

    #[test]
    fn lock_inode_persists_across_release_and_reacquire() {
        run_isolated(
            "isolated_lock_inode_persists_across_release_and_reacquire",
            "ROBOTOU_RESULT lock-inode-ok",
        );
    }

    #[test]
    #[ignore]
    fn isolated_lock_inode_persists_across_release_and_reacquire() {
        if !is_isolated_helper("isolated_lock_inode_persists_across_release_and_reacquire") {
            return;
        }
        let (_temp, anchor, root) = fixture();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let first = locks.acquire_export_typed().unwrap();
        let identity = first._owned.identity();
        let path = root.join("export.lock");
        assert_eq!(fs::metadata(&path).unwrap().ino(), identity.1);
        let pinned = fs::OpenOptions::new().read(true).open(&path).unwrap();
        let pinned_fd = pinned.as_raw_fd();
        assert!(
            fd_identity(pinned_fd).is_ok(),
            "the independent original-inode descriptor must remain open"
        );
        assert_eq!(fd_identity(pinned_fd).unwrap(), identity);
        drop(first);
        assert!(path.exists());
        let second = locks.acquire_export_typed().unwrap();
        assert_eq!(second._owned.identity(), identity);
        assert_eq!(fd_identity(pinned_fd).unwrap(), identity);
        assert_eq!(fs::metadata(&path).unwrap().ino(), identity.1);
        println!("ROBOTOU_RESULT lock-inode-ok");
    }

    #[test]
    fn lock_file_attacks_are_rejected_without_repair() {
        let (_temp, anchor, root) = fixture();
        RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let path = root.join("export.lock");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        assert!(locks.acquire_export_typed().is_err());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o666
        );

        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert!(locks.acquire_export_typed().is_err());

        fs::remove_file(&path).unwrap();
        let other = root.join("other");
        fs::write(&other, b"").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&other, &path).unwrap();
        assert!(locks.acquire_export_typed().is_err());
    }

    #[test]
    fn inode_is_rechecked_after_flock() {
        let (_temp, anchor, root) = fixture();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let path = root.join("export.lock");
        let moved = root.join("moved.lock");
        let result = locks.acquire_export_with_hook(|_| {
            fs::rename(&path, &moved).unwrap();
            fs::write(&path, b"").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        });
        assert!(result.is_err());
    }

    #[test]
    fn device_names_can_only_come_from_validated_busids() {
        assert!(BusId::parse("../../escape").is_err());
        let (_temp, anchor, root) = fixture();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let busid = BusId::parse("12-3.4").unwrap();
        let guard = locks.acquire_device_typed(&busid).unwrap();
        assert!(root.join("devices/12-3.4.lock").exists());
        drop(guard);
    }

    #[test]
    fn every_lock_kind_is_nonblocking_so_nested_attempts_never_wait() {
        let (_temp, anchor, _root) = fixture();
        let first = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let _export = first.acquire_export_typed().unwrap();
        let _mutation = first.acquire_mutation_typed().unwrap();
        assert_busy_with_watchdog(move || second.acquire_mutation_typed().map(drop));
    }

    #[test]
    fn fork_child_closing_inherited_descriptor_does_not_unlock_parent() {
        run_isolated(
            "isolated_fork_child_closing_inherited_descriptor_does_not_unlock_parent",
            "ROBOTOU_RESULT fork-close-ok",
        );
    }

    #[test]
    #[ignore]
    fn isolated_fork_child_closing_inherited_descriptor_does_not_unlock_parent() {
        if !is_isolated_helper(
            "isolated_fork_child_closing_inherited_descriptor_does_not_unlock_parent",
        ) {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let first = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let guard = first.acquire_export_typed().unwrap();
        let lock_fd = guard._owned._file.as_raw_fd();
        let mut pipe = [0; 2];
        // SAFETY: storage is valid and both returned descriptors are owned below.
        assert_eq!(
            unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        // SAFETY: fork is immediately followed in the child only by async-signal-safe calls.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            // SAFETY: child closes its inherited copy, signals one byte, then exits directly.
            unsafe {
                libc::close(lock_fd);
                libc::close(pipe[0]);
                let byte = [1_u8];
                libc::write(pipe[1], byte.as_ptr().cast(), 1);
                libc::_exit(0);
            }
        }
        // SAFETY: parent owns both pipe descriptors and waits for its known child.
        unsafe {
            libc::close(pipe[1]);
            let mut byte = [0_u8];
            assert_eq!(libc::read(pipe[0], byte.as_mut_ptr().cast(), 1), 1);
            libc::close(pipe[0]);
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
        }
        assert_busy_with_watchdog(move || second.acquire_export_typed().map(drop));
        drop(guard);
        println!("ROBOTOU_RESULT fork-close-ok");
    }

    #[test]
    fn inherited_child_copy_retains_lock_after_parent_guard_closes() {
        run_isolated(
            "isolated_inherited_child_copy_retains_lock_after_parent_guard_closes",
            "ROBOTOU_RESULT inherited-copy-ok",
        );
    }

    #[test]
    #[ignore]
    fn isolated_inherited_child_copy_retains_lock_after_parent_guard_closes() {
        if !is_isolated_helper(
            "isolated_inherited_child_copy_retains_lock_after_parent_guard_closes",
        ) {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let first = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let guard = first.acquire_export_typed().unwrap();
        let lock_fd = guard._owned._file.as_raw_fd();
        let mut ready = [0; 2];
        let mut release = [0; 2];
        // SAFETY: both arrays provide storage for two newly owned descriptors.
        assert_eq!(
            unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        // SAFETY: both arrays provide storage for two newly owned descriptors.
        assert_eq!(
            unsafe { libc::pipe2(release.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        // SAFETY: the child uses only async-signal-safe operations before _exit.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            // SAFETY: the child signals that its inherited lock copy is retained, waits for the
            // parent, then closes that copy and exits without running Rust destructors.
            unsafe {
                libc::close(ready[0]);
                libc::close(release[1]);
                let byte = [1_u8];
                libc::write(ready[1], byte.as_ptr().cast(), 1);
                libc::close(ready[1]);
                let mut command = [0_u8];
                libc::read(release[0], command.as_mut_ptr().cast(), 1);
                libc::close(release[0]);
                libc::close(lock_fd);
                libc::_exit(0);
            }
        }
        // SAFETY: the parent owns its pipe ends and coordinates with its known child.
        unsafe {
            libc::close(ready[1]);
            libc::close(release[0]);
            let mut byte = [0_u8];
            assert_eq!(libc::read(ready[0], byte.as_mut_ptr().cast(), 1), 1);
            libc::close(ready[0]);
        }
        drop(guard);
        assert_busy_with_watchdog(move || second.acquire_export_typed().map(drop));
        // SAFETY: one byte releases the child, then waitpid reaps that exact child.
        unsafe {
            let byte = [1_u8];
            assert_eq!(libc::write(release[1], byte.as_ptr().cast(), 1), 1);
            libc::close(release[1]);
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
        }
        RootLeaseLocks::for_test(&anchor, uid())
            .unwrap()
            .acquire_export_typed()
            .unwrap();
        println!("ROBOTOU_RESULT inherited-copy-ok");
    }

    #[test]
    fn closing_a_duplicate_guard_never_explicitly_unlocks_the_shared_description() {
        run_isolated(
            "isolated_closing_a_duplicate_guard_never_explicitly_unlocks_the_shared_description",
            "ROBOTOU_RESULT duplicate-close-ok",
        );
    }

    #[test]
    #[ignore]
    fn isolated_closing_a_duplicate_guard_never_explicitly_unlocks_the_shared_description() {
        if !is_isolated_helper(
            "isolated_closing_a_duplicate_guard_never_explicitly_unlocks_the_shared_description",
        ) {
            return;
        }
        let (_temp, anchor, _root) = fixture();
        let first = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let second = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let guard = first.acquire_export_typed().unwrap();
        // SAFETY: F_DUPFD_CLOEXEC atomically creates a CLOEXEC descriptor for the same open file
        // description.
        let duplicate_fd =
            unsafe { libc::fcntl(guard._owned._file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        assert!(duplicate_fd >= 0);
        // SAFETY: F_GETFD reads descriptor flags from the live duplicate.
        let duplicate_flags = unsafe { libc::fcntl(duplicate_fd, libc::F_GETFD) };
        assert!(duplicate_flags >= 0);
        assert_ne!(
            duplicate_flags & libc::FD_CLOEXEC,
            0,
            "the duplicate lock descriptor must be close-on-exec"
        );
        // SAFETY: duplicate_fd is newly owned.
        let duplicate_file = unsafe { File::from_raw_fd(duplicate_fd) };
        let duplicate = OwnedFlock {
            _file: duplicate_file,
            _identity: guard._owned.identity(),
        };
        drop(duplicate);
        assert_busy_with_watchdog(move || second.acquire_export_typed().map(drop));
        drop(guard);
        println!("ROBOTOU_RESULT duplicate-close-ok");
    }

    #[test]
    fn command_exec_does_not_receive_lock_descriptor() {
        let (_temp, anchor, _root) = fixture();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let guard = locks.acquire_export_typed().unwrap();
        let fd = guard._owned._file.as_raw_fd().to_string();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "test ! -e /proc/self/fd/$1", "robotou-lock-test", &fd])
            .status()
            .unwrap();
        assert!(
            status.success(),
            "exec'd child inherited lock descriptor {fd}"
        );
    }

    #[test]
    fn lock_type_is_checked_before_the_data_open() {
        let (_temp, anchor, root) = fixture();
        RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let path = root.join("export.lock");
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: fixture path is valid and private to this test.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let hook_called = std::cell::Cell::new(false);
        let result = locks.acquire_export_with_open_hooks(|| hook_called.set(true), |_| {});
        assert_eq!(result.unwrap_err().kind, UsbErrorKind::Journal);
        assert!(
            !hook_called.get(),
            "special file reached the data-open hook"
        );
    }

    #[test]
    fn lock_identity_must_match_the_pre_open_check() {
        let (_temp, anchor, root) = fixture();
        RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let path = root.join("export.lock");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let moved = root.join("prechecked.lock");
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let result = locks.acquire_export_with_open_hooks(
            || {
                fs::rename(&path, &moved).unwrap();
                fs::write(&path, b"").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            },
            |_| {},
        );
        assert!(result.is_err());
    }

    #[test]
    fn lock_opener_retains_required_flags() {
        assert_eq!(LOCK_OPEN_FLAGS & libc::O_NONBLOCK, libc::O_NONBLOCK);
        assert_eq!(LOCK_OPEN_FLAGS & libc::O_NOFOLLOW, libc::O_NOFOLLOW);
        assert_eq!(LOCK_OPEN_FLAGS & libc::O_CLOEXEC, libc::O_CLOEXEC);
        assert_eq!(LOCK_OPEN_FLAGS & libc::O_NOCTTY, libc::O_NOCTTY);
        let (_temp, anchor, _root) = fixture();
        let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        locks
            .acquire_export_with_open_hooks(
                || {},
                |fd| {
                    // SAFETY: callback receives the live descriptor before flags are adjusted.
                    let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                    let descriptor = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                    assert!(status >= 0 && descriptor >= 0);
                    assert_ne!(status & libc::O_NONBLOCK, 0);
                    assert_ne!(descriptor & libc::FD_CLOEXEC, 0);
                },
            )
            .unwrap();
    }

    #[test]
    fn fifo_lock_is_refused_without_blocking() {
        let (_temp, anchor, root) = fixture();
        RootLeaseLocks::for_test(&anchor, uid()).unwrap();
        let path = root.join("devices/1-2.3.lock");
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: fixture path is valid and private to this test.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let locks = RootLeaseLocks::for_test(&anchor, uid()).unwrap();
            let busid = BusId::parse("1-2.3").unwrap();
            send.send(locks.acquire_device_typed(&busid).map(drop))
                .unwrap();
        });
        let received = receive.recv_timeout(Duration::from_secs(30));
        assert!(received.is_ok(), "FIFO lock open hung until the watchdog");
        let error = received.unwrap().unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Journal);
    }

    #[test]
    fn fixed_production_root_is_not_used_by_fixture_tests() {
        assert_eq!(super::super::journal::ROOT_PATH, "/run/robotou-usb/v1");
    }
}
