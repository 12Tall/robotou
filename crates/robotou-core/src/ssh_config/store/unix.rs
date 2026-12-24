use super::SaveOutcome;
use crate::ssh_config::inventory::{probe_matches, DependencyState, UnixFileIdentity};
use crate::ssh_config::{CleanupReport, ConfigError, PreparedChange, WriteBlock};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const CONFIG: &CStr = c"config";
const SSH: &CStr = c".ssh";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct HomeKey {
    dev: u64,
    ino: u64,
}

fn locks() -> &'static Mutex<HashMap<HomeKey, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<HomeKey, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum PublicationFailure {
    Unchanged,
    Committed,
    Indeterminate,
    SubstitutedSource,
    RemovedSource,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum MetadataChange {
    Owner,
    Group,
    Device,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectorySetup {
    DenyChmod,
    ForceProc,
    DenyProc,
    FailMetadata,
    FailReopen,
}

#[cfg(test)]
type PathHook = Box<dyn Fn(&Path)>;

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestHooks {
    pub before_compare: Option<Box<dyn Fn()>>,
    pub before_publish: Option<Box<dyn Fn()>>,
    pub waiting_for_lock: Option<Box<dyn Fn()>>,
    pub holding_lock: Option<Box<dyn Fn()>>,
    pub short_write: bool,
    pub flush_failure: bool,
    pub rename_failure: bool,
    pub publication_failure: Option<PublicationFailure>,
    pub recovery_destination_lookup_failure: Option<i32>,
    pub recovery_source_lookup_failure: Option<i32>,
    pub cleanup_lookup_failure: bool,
    pub cleanup_unlink_failure: bool,
    pub stage_identity_failure: bool,
    pub stage_privacy_failure: bool,
    pub home_fsync_failure: bool,
    pub after_stage_unlink: Option<Box<dyn Fn()>>,
    pub before_stage_cleanup: Option<PathHook>,
    pub dependency_lookup_failure: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub directory_setup: Option<DirectorySetup>,
    pub created_handle_failure: Option<Box<dyn Fn()>>,
    pub operation_log: Option<Arc<Mutex<Vec<&'static str>>>>,
    pub metadata_change: Option<MetadataChange>,
    pub rename_errno: Option<i32>,
    pub metadata_failure: bool,
    pub directory_fsync_failure: bool,
    pub home_fsync_count: std::cell::Cell<usize>,
}

fn require_security_metadata_platform(supported: bool) -> Result<(), ConfigError> {
    if supported {
        Ok(())
    } else {
        Err(ConfigError::CannotCheckSecurityMetadata)
    }
}

#[cfg_attr(all(target_os = "linux", not(test)), allow(dead_code))]
pub(super) fn refuse_unsupported_platform() -> Result<SaveOutcome, ConfigError> {
    Err(ConfigError::CannotCheckSecurityMetadata)
}

pub(super) fn save<F>(prepared: PreparedChange, admission: F) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (prepared, admission);
        refuse_unsupported_platform()
    }
    #[cfg(target_os = "linux")]
    {
        require_security_metadata_platform(true)?;
        save_with_hooks(prepared, admission, None)
    }
}

fn save_with_hooks<F>(
    prepared: PreparedChange,
    admission: F,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] _hooks: Option<&()>,
) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    let snapshot = &prepared.snapshot;
    let home =
        open_home_directory(&snapshot.home).map_err(|source| save_error(snapshot, source))?;
    let identity = file_identity(&home).map_err(|source| save_error(snapshot, source))?;
    let key = HomeKey {
        dev: identity.dev,
        ino: identity.ino,
    };
    let lock = {
        let mut map = locks().lock().unwrap_or_else(|p| p.into_inner());
        map.entry(key).or_default().clone()
    };
    let _guard = match lock.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            #[cfg(test)]
            if let Some(callback) = hooks.and_then(|hooks| hooks.waiting_for_lock.as_ref()) {
                callback();
            }
            lock.lock().unwrap_or_else(|p| p.into_inner())
        }
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    #[cfg(test)]
    if let Some(callback) = hooks.and_then(|hooks| hooks.holding_lock.as_ref()) {
        callback();
    }
    #[cfg(test)]
    {
        save_locked(prepared, admission, home, hooks)
    }
    #[cfg(not(test))]
    {
        save_locked(prepared, admission, home, None)
    }
}

fn save_locked<F>(
    prepared: PreparedChange,
    admission: F,
    home: File,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] hooks: Option<&()>,
) -> Result<SaveOutcome, ConfigError>
where
    F: FnOnce() -> Result<(), ConfigError>,
{
    let snapshot = &prepared.snapshot;
    let mut created_dir = false;
    let mut created_identity = None;
    let mut created_pin = None;

    let ssh_dir = match openat_dir(home.as_raw_fd(), SSH) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !snapshot.existed => {
            mkdirat(home.as_raw_fd(), SSH, 0o700).map_err(|source| save_error(snapshot, source))?;
            created_dir = true;
            let setup = (|| {
                #[cfg(test)]
                if let Some(callback) =
                    hooks.and_then(|hooks| hooks.created_handle_failure.as_ref())
                {
                    callback();
                    return Err(save_error(
                        snapshot,
                        io::Error::other("injected handle acquisition failure"),
                    ));
                }
                created_pin = Some(
                    openat_path(home.as_raw_fd(), SSH)
                        .map_err(|source| save_error(snapshot, source))?,
                );
                let created = created_pin.as_ref().expect("created handle just stored");
                let mut identity =
                    file_identity(created).map_err(|source| save_error(snapshot, source))?;
                created_identity = Some(identity);
                if entry_identity(home.as_raw_fd(), SSH)
                    .map_err(|source| save_error(snapshot, source))?
                    != Some(identity)
                {
                    return Err(ConfigError::CreatedDirectoryChanged {
                        path: snapshot.home.join(".ssh"),
                    });
                }
                if identity.uid != unsafe { libc::geteuid() }
                    || !created.metadata().is_ok_and(|meta| meta.is_dir())
                {
                    return Err(ConfigError::ReadOnly(WriteBlock::UnsafeSshDirectory));
                }
                #[cfg(test)]
                let setup = hooks.and_then(|h| h.directory_setup);
                establish_directory_mode(
                    created,
                    0o700,
                    #[cfg(test)]
                    setup,
                )?;
                #[cfg(test)]
                if setup == Some(DirectorySetup::FailMetadata) {
                    return Err(ConfigError::CannotPreserveMetadata);
                }
                identity =
                    file_identity(created).map_err(|_| ConfigError::CannotPreserveMetadata)?;
                created_identity = Some(identity);
                #[cfg(test)]
                if setup == Some(DirectorySetup::FailReopen) {
                    return Err(save_error(
                        snapshot,
                        io::Error::other("directory reopen failed"),
                    ));
                }
                let dir = reopen_directory_handle(created)
                    .map_err(|source| save_error(snapshot, source))?;
                if file_identity(&dir).map_err(|_| ConfigError::CannotPreserveMetadata)? != identity
                {
                    return Err(ConfigError::SnapshotMismatch);
                }
                Ok(dir)
            })();
            match setup {
                Ok(dir) => dir,
                Err(error) => {
                    return Err(finish_created_directory_error(
                        &home,
                        created_pin.as_ref(),
                        created_identity,
                        error,
                        &snapshot.home.join(".ssh"),
                    ));
                }
            }
        }
        Err(source) => return Err(save_error(snapshot, source)),
    };

    let result = (|| {
        let directory_baseline = check_safe_directory(&ssh_dir).map_err(ConfigError::ReadOnly)?;
        if !created_dir
            && snapshot.ssh_dir_identity.is_some_and(|expected| {
                file_identity(&ssh_dir).map_or(true, |identity| identity != expected)
            })
        {
            return Err(ConfigError::SnapshotMismatch);
        }
        compare_main(snapshot, &ssh_dir)?;
        compare_dependencies(snapshot, hooks)?;

        let mut stage = create_stage(snapshot, &ssh_dir, hooks)?;
        let mut publication_succeeded = false;
        let mut cleanup_warning = None;
        let staged_result = (|| {
            let target = snapshot.identity;
            let (uid, gid, mode) = target.map(|id| (id.uid, id.gid, id.mode)).unwrap_or((
                unsafe { libc::geteuid() },
                unsafe { libc::getegid() },
                0o600,
            ));
            #[cfg(all(test, target_os = "linux"))]
            {
                assert_eq!(stage.file.metadata().unwrap().len(), 0);
                assert_eq!(file_identity(&stage.file).unwrap().mode, 0o600);
                assert!(!has_posix_acl(stage.file.as_raw_fd()).unwrap());
            }
            record_operation(hooks, "write");
            #[cfg(test)]
            if hooks.is_some_and(|hooks| hooks.short_write) {
                let partial = prepared.bytes.len().saturating_sub(1);
                stage
                    .file
                    .write_all(&prepared.bytes[..partial])
                    .map_err(|source| save_error(snapshot, source))?;
                return Err(save_error(
                    snapshot,
                    io::Error::other("injected short write"),
                ));
            }
            stage
                .file
                .write_all(&prepared.bytes)
                .map_err(|source| save_error(snapshot, source))?;
            apply_and_verify_final_metadata(&stage.file, uid, gid, mode, hooks)?;
            sync_stage_file(&stage.file, snapshot, hooks)?;

            #[cfg(test)]
            if let Some(callback) = hooks.and_then(|hooks| hooks.before_compare.as_ref()) {
                callback();
            }
            compare_ssh_directory_path(&home, &ssh_dir, directory_baseline)?;
            compare_main_with_seam(
                snapshot,
                &ssh_dir,
                #[cfg(test)]
                hooks.and_then(|hooks| hooks.metadata_change),
            )?;
            compare_dependencies(snapshot, hooks)?;
            record_operation(hooks, "final_compare");
            admission()?;
            #[cfg(test)]
            if let Some(callback) = hooks.and_then(|hooks| hooks.before_publish.as_ref()) {
                callback();
            }
            #[cfg(test)]
            if hooks.is_some_and(|hooks| hooks.rename_failure) {
                return Err(save_error(
                    snapshot,
                    io::Error::other("injected rename failure"),
                ));
            }
            record_operation(hooks, "publish");
            if let Err(source) = publish(
                ssh_dir.as_raw_fd(),
                &stage.name,
                snapshot.existed,
                #[cfg(test)]
                hooks,
            ) {
                return match reconcile_publication_error(
                    &ssh_dir,
                    &stage.name,
                    stage.identity,
                    source,
                    #[cfg(test)]
                    hooks,
                ) {
                    Reconciled::Committed(error) => Ok(SaveOutcome::CommittedWithWarning(error)),
                    Reconciled::Indeterminate => Err(ConfigError::Indeterminate {
                        path: snapshot.path.clone(),
                        cleanup: CleanupReport::none(),
                    }),
                };
            }
            publication_succeeded = true;

            cleanup_warning = stage.finalize_name(&ssh_dir, snapshot, hooks).report();

            #[cfg(test)]
            if hooks.is_some_and(|hooks| hooks.directory_fsync_failure) {
                let error = io::Error::other("injected directory fsync failure");
                return Ok(SaveOutcome::CommittedWithWarning(combine_warnings(
                    error,
                    cleanup_warning.take(),
                )));
            }
            if let Err(error) = sync_directory(&ssh_dir, hooks) {
                return Ok(SaveOutcome::CommittedWithWarning(combine_warnings(
                    error,
                    cleanup_warning.take(),
                )));
            }
            if created_dir {
                #[cfg(test)]
                if let Some(hooks) = hooks {
                    hooks.home_fsync_count.set(hooks.home_fsync_count.get() + 1);
                    if hooks.home_fsync_failure {
                        return Ok(SaveOutcome::CommittedWithWarning(combine_warnings(
                            io::Error::other("injected home fsync failure"),
                            cleanup_warning.take(),
                        )));
                    }
                }
                if let Err(error) = home.sync_all() {
                    return Ok(SaveOutcome::CommittedWithWarning(combine_warnings(
                        error,
                        cleanup_warning.take(),
                    )));
                }
            }
            Ok(match cleanup_warning.take() {
                Some(error) => SaveOutcome::CommittedWithWarning(error),
                None => SaveOutcome::Committed,
            })
        })();

        let cleanup = if stage.cleanup_attempted {
            None
        } else {
            stage.finalize_name(&ssh_dir, snapshot, hooks).report()
        };
        let staging_path = snapshot
            .path
            .parent()
            .unwrap()
            .join(stage.name.to_string_lossy().as_ref());
        drop(stage.file);
        match (staged_result, cleanup) {
            (Ok(SaveOutcome::Committed), Some(error)) if publication_succeeded => {
                Ok(SaveOutcome::CommittedWithWarning(error))
            }
            (Ok(SaveOutcome::CommittedWithWarning(original)), Some(cleanup)) => {
                Ok(SaveOutcome::CommittedWithWarning(io::Error::other(
                    format!("{original}; staging cleanup also failed: {cleanup}"),
                )))
            }
            (Ok(outcome), _) => Ok(outcome),
            (Err(ConfigError::Indeterminate { path, .. }), Some(error)) => {
                Err(ConfigError::Indeterminate {
                    path,
                    cleanup: CleanupReport::leftover(error),
                })
            }
            (Err(error), Some(cleanup)) => Err(ConfigError::StagingCleanup {
                path: staging_path,
                cleanup: CleanupReport::leftover(cleanup),
                original: Box::new(error),
            }),
            (Err(error), None) => Err(error),
        }
    })();

    if created_dir {
        match result {
            Err(error) => Err(finish_created_directory_error(
                &home,
                // Keep the original O_PATH handle alive through cleanup. The
                // reopened descriptor cannot stand in for a missing pin.
                created_pin.as_ref(),
                created_identity,
                error,
                &snapshot.home.join(".ssh"),
            )),
            success => success,
        }
    } else {
        result
    }
}

fn open_home_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(target_os = "linux")]
fn openat_path(parent: RawFd, name: &CStr) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(not(target_os = "linux"))]
fn openat_path(_parent: RawFd, _name: &CStr) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "security metadata handles are unsupported",
    ))
}

/// `fchmodat2(2)` (Linux 6.6). Syscalls added since Linux 5.1 share one number on every
/// architecture robotou builds for (the x32 ABI, which it does not, adds a flag), and `libc`
/// does not define this one for every target (aarch64 musl lacks it).
#[cfg(target_os = "linux")]
const SYS_FCHMODAT2: libc::c_long = 452;

#[cfg(target_os = "linux")]
fn chmod_empty_path(dir: &File, mode: u32) -> io::Result<()> {
    let result = unsafe {
        libc::syscall(
            SYS_FCHMODAT2,
            dir.as_raw_fd(),
            c"".as_ptr(),
            mode,
            libc::AT_EMPTY_PATH,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn establish_directory_mode(
    dir: &File,
    mode: u32,
    #[cfg(test)] setup: Option<DirectorySetup>,
) -> Result<(), ConfigError> {
    #[cfg(not(test))]
    let result = chmod_empty_path(dir, mode);
    #[cfg(test)]
    let result = match setup {
        Some(DirectorySetup::DenyChmod) => Err(io::Error::from_raw_os_error(libc::EACCES)),
        Some(DirectorySetup::ForceProc | DirectorySetup::DenyProc) => {
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        }
        _ => chmod_empty_path(dir, mode),
    };
    if let Err(error) = result {
        if !matches!(error.raw_os_error(), Some(code) if code == libc::ENOSYS || code == libc::EINVAL)
        {
            return Err(ConfigError::CannotPreserveMetadata);
        }
        #[cfg(test)]
        if setup == Some(DirectorySetup::DenyProc) {
            return Err(ConfigError::CannotPreserveMetadata);
        }
        let proc_path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        std::fs::set_permissions(proc_path, std::fs::Permissions::from_mode(mode))
            .map_err(|_| ConfigError::CannotPreserveMetadata)?;
    }
    if file_identity(dir)
        .map_err(|_| ConfigError::CannotPreserveMetadata)?
        .mode
        != mode
    {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn establish_directory_mode(_dir: &File, _mode: u32) -> Result<(), ConfigError> {
    Err(ConfigError::CannotCheckSecurityMetadata)
}

#[cfg(target_os = "linux")]
fn reopen_directory_handle(dir: &File) -> io::Result<File> {
    openat_dir(dir.as_raw_fd(), c".")
}

#[cfg(not(target_os = "linux"))]
fn reopen_directory_handle(_dir: &File) -> io::Result<File> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported"))
}

fn openat_dir(parent: RawFd, name: &CStr) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn mkdirat(parent: RawFd, name: &CStr, mode: u32) -> io::Result<()> {
    if unsafe { libc::mkdirat(parent, name.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn check_safe_directory(dir: &File) -> Result<UnixFileIdentity, WriteBlock> {
    let meta = dir.metadata().map_err(|_| WriteBlock::UnsafeSshDirectory)?;
    let identity = file_identity(dir).map_err(|_| WriteBlock::UnsafeSshDirectory)?;
    validate_directory(meta.is_dir(), identity)
}

fn validate_directory(
    is_dir: bool,
    identity: UnixFileIdentity,
) -> Result<UnixFileIdentity, WriteBlock> {
    if !is_dir || identity.uid != unsafe { libc::geteuid() } || identity.mode & 0o022 != 0 {
        return Err(WriteBlock::UnsafeSshDirectory);
    }
    Ok(identity)
}

fn compare_ssh_directory_path(
    home: &File,
    pinned: &File,
    baseline: UnixFileIdentity,
) -> Result<(), ConfigError> {
    let current = openat_dir(home.as_raw_fd(), SSH).map_err(|_| ConfigError::SnapshotMismatch)?;
    let current_identity = check_safe_directory(&current).map_err(ConfigError::ReadOnly)?;
    if current_identity != baseline
        || file_identity(pinned).map_err(|_| ConfigError::SnapshotMismatch)? != baseline
    {
        return Err(ConfigError::SnapshotMismatch);
    }
    Ok(())
}

/// Removes a directory created by this save only while its captured handle still identifies it.
///
/// Two accepted races remain: another same-user process can substitute the pathname between
/// `mkdirat` and acquisition of the first handle, and can substitute it between the final identity
/// check and `unlinkat`. A substituted or nonempty directory is deliberately left and reported.
fn cleanup_created_directory(home: &File, pinned: &File, expected: UnixFileIdentity) -> bool {
    let pinned_identity = file_identity(pinned);
    match openat_dir(home.as_raw_fd(), SSH) {
        Ok(current)
            if pinned_identity.is_ok_and(|identity| identity == expected)
                && file_identity(&current).is_ok_and(|identity| identity == expected) =>
        {
            unlinkat(home.as_raw_fd(), SSH, libc::AT_REMOVEDIR).is_ok()
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        _ => false,
    }
}

fn finish_created_directory_error(
    home: &File,
    pinned: Option<&File>,
    expected: Option<UnixFileIdentity>,
    mut original: ConfigError,
    path: &Path,
) -> ConfigError {
    let cleaned = pinned
        .zip(expected)
        .is_some_and(|(handle, identity)| cleanup_created_directory(home, handle, identity));
    if cleaned {
        return original;
    }
    match &mut original {
        ConfigError::Indeterminate { cleanup, .. }
        | ConfigError::StagingCleanup { cleanup, .. } => {
            // Retain both the publication outcome and any earlier staging error.
            cleanup.retained_directory = Some(path.to_owned());
            original
        }
        _ => ConfigError::CreatedDirectoryChanged {
            path: path.to_path_buf(),
        },
    }
}

fn compare_main(snapshot: &crate::ssh_config::Snapshot, dir: &File) -> Result<(), ConfigError> {
    compare_main_with_seam(
        snapshot,
        dir,
        #[cfg(test)]
        None,
    )
}

fn compare_main_with_seam(
    snapshot: &crate::ssh_config::Snapshot,
    dir: &File,
    #[cfg(test)] metadata_change: Option<MetadataChange>,
) -> Result<(), ConfigError> {
    let opened = openat_file(dir.as_raw_fd(), CONFIG);
    match (snapshot.existed, opened) {
        (false, Err(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        (false, _) | (true, Err(_)) => Err(ConfigError::SnapshotMismatch),
        (true, Ok(mut file)) => {
            validate_main(&file)?;
            let identity = file_identity(&file).map_err(|source| save_error(snapshot, source))?;
            #[cfg(test)]
            let identity = {
                let mut changed = identity;
                match metadata_change {
                    Some(MetadataChange::Owner) => changed.uid = changed.uid.wrapping_add(1),
                    Some(MetadataChange::Group) => changed.gid = changed.gid.wrapping_add(1),
                    Some(MetadataChange::Device) => changed.dev = changed.dev.wrapping_add(1),
                    None => {}
                }
                changed
            };
            if Some(identity) != snapshot.identity {
                return Err(ConfigError::SnapshotMismatch);
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|source| save_error(snapshot, source))?;
            if bytes != snapshot.bytes {
                return Err(ConfigError::SnapshotMismatch);
            }
            Ok(())
        }
    }
}

fn validate_main(file: &File) -> Result<(), ConfigError> {
    let meta = file.metadata().map_err(|_| ConfigError::SnapshotMismatch)?;
    let mode = meta.permissions().mode() & 0o7777;
    validate_main_metadata(meta.is_file(), meta.nlink(), meta.uid(), mode)?;
    if has_posix_acl(file.as_raw_fd())? {
        return Err(ConfigError::ReadOnly(WriteBlock::PosixAcl));
    }
    Ok(())
}

fn validate_main_metadata(
    regular: bool,
    links: u64,
    uid: u32,
    mode: u32,
) -> Result<(), ConfigError> {
    if !regular {
        return Err(ConfigError::ReadOnly(WriteBlock::NonRegular));
    }
    if links != 1 {
        return Err(ConfigError::ReadOnly(WriteBlock::MultipleHardLinks));
    }
    if uid != unsafe { libc::geteuid() } {
        return Err(ConfigError::ReadOnly(WriteBlock::WrongOwner));
    }
    if mode & 0o7000 != 0 {
        return Err(ConfigError::ReadOnly(WriteBlock::SpecialMode));
    }
    if mode & 0o022 != 0 {
        return Err(ConfigError::ReadOnly(WriteBlock::UnsafeMode));
    }
    if mode & 0o200 == 0 {
        return Err(ConfigError::ReadOnly(WriteBlock::ReadOnlyFile));
    }
    Ok(())
}

fn openat_file(parent: RawFd, name: &CStr) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn file_identity(file: &File) -> io::Result<UnixFileIdentity> {
    let meta = file.metadata()?;
    Ok(UnixFileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.permissions().mode() & 0o7777,
        nlink: meta.nlink(),
    })
}

#[cfg(target_os = "linux")]
fn has_posix_acl(fd: RawFd) -> Result<bool, ConfigError> {
    let name = c"system.posix_acl_access";
    let size = unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0) };
    if size >= 0 {
        return Ok(size > 0);
    }
    let error = io::Error::last_os_error();
    if matches!(error.raw_os_error(), Some(code) if code == libc::ENODATA || code == libc::EOPNOTSUPP)
    {
        Ok(false)
    } else {
        Err(ConfigError::CannotPreserveMetadata)
    }
}

#[cfg(not(target_os = "linux"))]
fn has_posix_acl(_fd: RawFd) -> Result<bool, ConfigError> {
    Err(ConfigError::CannotCheckSecurityMetadata)
}

fn compare_dependencies(
    snapshot: &crate::ssh_config::Snapshot,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] _hooks: Option<&()>,
) -> Result<(), ConfigError> {
    for probe in &snapshot.dependency_probes {
        let current = probe_matches(&probe.pattern).map_err(|_| ConfigError::SnapshotMismatch)?;
        if current != probe.matches {
            return Err(ConfigError::SnapshotMismatch);
        }
    }
    #[cfg(test)]
    let inject_failure = hooks
        .and_then(|hooks| hooks.dependency_lookup_failure.as_ref())
        .is_some_and(|failure| failure.load(std::sync::atomic::Ordering::SeqCst));
    #[cfg(not(test))]
    let inject_failure = false;
    for expected in &snapshot.dependency_states {
        if !dependency_matches(expected, inject_failure).unwrap_or(false) {
            return Err(ConfigError::SnapshotMismatch);
        }
    }
    Ok(())
}

fn dependency_matches(expected: &DependencyState, inject_failure: bool) -> io::Result<bool> {
    let current_identity = dependency_identity(&expected.path, inject_failure)?;
    if current_identity != expected.identity || current_identity.is_some() != expected.existed {
        return Ok(false);
    }
    if !expected.existed {
        return Ok(true);
    }
    Ok(std::fs::read(&expected.path).is_ok_and(|bytes| bytes == expected.bytes))
}

fn dependency_identity(path: &Path, inject_failure: bool) -> io::Result<Option<UnixFileIdentity>> {
    if inject_failure {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.raw_os_error(), Some(code) if code == libc::ENOENT || code == libc::ENOTDIR) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    Ok(Some(UnixFileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.permissions().mode() & 0o7777,
        nlink: meta.nlink(),
    }))
}

#[cfg(target_os = "linux")]
fn make_stage_private(file: &File) -> Result<(), ConfigError> {
    let removed =
        unsafe { libc::fremovexattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr()) };
    if removed != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ENODATA) {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    let identity = file_identity(file).map_err(|_| ConfigError::CannotPreserveMetadata)?;
    if identity.mode != 0o600 || identity.nlink != 1 || has_posix_acl(file.as_raw_fd())? {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn make_stage_private(_file: &File) -> Result<(), ConfigError> {
    Err(ConfigError::CannotCheckSecurityMetadata)
}

fn pattern_parent_reaches_directory(pattern: &Path, dir: &File, name: &str) -> io::Result<bool> {
    let Some(wanted_name) = pattern.file_name().and_then(|part| part.to_str()) else {
        return Ok(false);
    };
    let name_matches = if wanted_name
        .as_bytes()
        .iter()
        .any(|byte| matches!(byte, b'*' | b'?' | b'['))
    {
        crate::ssh_hosts::glob_match(wanted_name, name, true)
    } else {
        wanted_name == name
    };
    if !name_matches {
        return Ok(false);
    }
    let parent = pattern.parent().unwrap_or_else(|| Path::new("."));
    let wanted = file_identity(dir)?;
    for path in probe_matches(parent)? {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.dev() == wanted.dev && meta.ino() == wanted.ino {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn apply_and_verify_final_metadata(
    file: &File,
    uid: u32,
    gid: u32,
    mode: u32,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] hooks: Option<&()>,
) -> Result<(), ConfigError> {
    #[cfg(test)]
    if hooks.is_some_and(|h| h.metadata_failure) {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0
        || unsafe { libc::fchmod(file.as_raw_fd(), mode) } != 0
    {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    let identity = file_identity(file).map_err(|_| ConfigError::CannotPreserveMetadata)?;
    if identity.uid != uid
        || identity.gid != gid
        || identity.mode != mode
        || identity.nlink != 1
        || has_posix_acl(file.as_raw_fd())?
    {
        return Err(ConfigError::CannotPreserveMetadata);
    }
    record_operation(hooks, "metadata");
    Ok(())
}

fn sync_stage_file(
    file: &File,
    snapshot: &crate::ssh_config::Snapshot,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] hooks: Option<&()>,
) -> Result<(), ConfigError> {
    #[cfg(test)]
    if hooks.is_some_and(|hooks| hooks.flush_failure) {
        return Err(save_error(
            snapshot,
            io::Error::other("injected flush failure"),
        ));
    }
    file.sync_all()
        .map_err(|source| save_error(snapshot, source))?;
    record_operation(hooks, "file_fsync");
    Ok(())
}

fn combine_warnings(primary: io::Error, cleanup: Option<io::Error>) -> io::Error {
    match cleanup {
        Some(cleanup) => {
            io::Error::other(format!("{primary}; staging cleanup also failed: {cleanup}"))
        }
        None => primary,
    }
}

fn sync_directory(
    dir: &File,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] hooks: Option<&()>,
) -> io::Result<()> {
    dir.sync_all()?;
    record_operation(hooks, "directory_fsync");
    Ok(())
}

struct StagedFile {
    name: CString,
    file: File,
    identity: UnixFileIdentity,
    cleanup_attempted: bool,
}

impl StagedFile {
    fn finalize_name(
        &mut self,
        dir: &File,
        snapshot: &crate::ssh_config::Snapshot,
        #[cfg(test)] hooks: Option<&TestHooks>,
        #[cfg(not(test))] hooks: Option<&()>,
    ) -> StageCleanup {
        let _ = snapshot;
        debug_assert!(!self.cleanup_attempted);
        self.cleanup_attempted = true;
        #[cfg(test)]
        if let Some(callback) = hooks.and_then(|hooks| hooks.before_stage_cleanup.as_ref()) {
            use std::os::unix::ffi::OsStrExt;
            callback(
                &snapshot
                    .path
                    .parent()
                    .unwrap()
                    .join(std::ffi::OsStr::from_bytes(self.name.to_bytes())),
            );
        }
        cleanup_staging_name(dir.as_raw_fd(), &self.name, self.identity, hooks)
    }
}

fn create_stage(
    snapshot: &crate::ssh_config::Snapshot,
    dir: &File,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] hooks: Option<&()>,
) -> Result<StagedFile, ConfigError> {
    for _ in 0..128 {
        let mut random = [0u8; 12];
        getrandom::getrandom(&mut random).map_err(|error| {
            save_error(
                snapshot,
                io::Error::other(format!("random staging name: {error}")),
            )
        })?;
        let name = format!(
            ".robotou-ssh-config-{}",
            random
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        if snapshot.dependency_probes.iter().any(|probe| {
            pattern_parent_reaches_directory(&probe.pattern, dir, &name).unwrap_or(true)
        }) {
            return Err(ConfigError::TempIncluded);
        }
        let c_name = CString::new(name).expect("hex staging name");
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd >= 0 {
            // Ownership begins with this record immediately after openat creates the entry. Until
            // identity is captured, failure is reported as an unverified leftover and never causes
            // name-only deletion.
            let owned = (c_name, unsafe { File::from_raw_fd(fd) });
            #[cfg(test)]
            let identity = if hooks.is_some_and(|hooks| hooks.stage_identity_failure) {
                Err(io::Error::other("injected staging identity failure"))
            } else {
                file_identity(&owned.1)
            };
            #[cfg(not(test))]
            let identity = file_identity(&owned.1);
            let identity = match identity {
                Ok(identity) => identity,
                Err(source) => {
                    let path = snapshot
                        .path
                        .parent()
                        .unwrap()
                        .join(owned.0.to_string_lossy().as_ref());
                    return Err(ConfigError::StagingCleanup {
                        path,
                        cleanup: CleanupReport::leftover(io::Error::other(
                            "staging identity could not be established; entry left in place",
                        )),
                        original: Box::new(save_error(snapshot, source)),
                    });
                }
            };
            let mut stage = StagedFile {
                name: owned.0,
                file: owned.1,
                identity,
                cleanup_attempted: false,
            };
            #[cfg(test)]
            let privacy = if hooks.is_some_and(|hooks| hooks.stage_privacy_failure) {
                Err(ConfigError::CannotPreserveMetadata)
            } else {
                make_stage_private(&stage.file)
            };
            #[cfg(not(test))]
            let privacy = make_stage_private(&stage.file);
            if let Err(error) = privacy {
                let cleanup = stage.finalize_name(dir, snapshot, hooks).report();
                return Err(match cleanup {
                    Some(cleanup) => ConfigError::StagingCleanup {
                        path: snapshot
                            .path
                            .parent()
                            .unwrap()
                            .join(stage.name.to_string_lossy().as_ref()),
                        cleanup: CleanupReport::leftover(cleanup),
                        original: Box::new(error),
                    },
                    None => error,
                });
            }
            return Ok(stage);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(save_error(snapshot, error));
        }
    }
    Err(save_error(
        snapshot,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "staging name attempts exhausted",
        ),
    ))
}

fn publish(
    parent: RawFd,
    source: &CStr,
    replace: bool,
    #[cfg(test)] hooks: Option<&TestHooks>,
) -> io::Result<()> {
    #[cfg(test)]
    if let Some(failure) = hooks.and_then(|hooks| hooks.publication_failure) {
        match failure {
            PublicationFailure::Unchanged => {}
            PublicationFailure::Committed => {
                if replace {
                    if unsafe { libc::renameat(parent, source.as_ptr(), parent, CONFIG.as_ptr()) }
                        != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                } else if unsafe {
                    libc::linkat(parent, source.as_ptr(), parent, CONFIG.as_ptr(), 0)
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            PublicationFailure::Indeterminate => {
                let other = c".robotou-indeterminate";
                let fd = unsafe {
                    libc::openat(
                        parent,
                        other.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                        0o600,
                    )
                };
                if fd >= 0 {
                    unsafe { libc::close(fd) };
                    let _ =
                        unsafe { libc::renameat(parent, other.as_ptr(), parent, CONFIG.as_ptr()) };
                }
            }
            PublicationFailure::SubstitutedSource => {
                let _ = unlinkat(parent, source, 0);
                let fd = unsafe {
                    libc::openat(
                        parent,
                        source.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                        0o600,
                    )
                };
                if fd >= 0 {
                    let bytes = b"substituted staging entry\n";
                    let _ = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
                    unsafe { libc::close(fd) };
                }
            }
            PublicationFailure::RemovedSource => {
                let _ = unlinkat(parent, source, 0);
            }
        }
        return Err(io::Error::other("injected publication system error"));
    }
    if replace {
        if unsafe { libc::renameat(parent, source.as_ptr(), parent, CONFIG.as_ptr()) } == 0 {
            return Ok(());
        }
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    match rename_noreplace(
        parent,
        source,
        #[cfg(test)]
        hooks.and_then(|h| h.rename_errno),
    )? {
        RenameNoReplace::Published => return Ok(()),
        RenameNoReplace::CapabilityUnavailable => {}
    }
    if unsafe { libc::linkat(parent, source.as_ptr(), parent, CONFIG.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

enum RenameNoReplace {
    Published,
    /// `RENAME_NOREPLACE` is unsupported and did nothing; this is capability selection, not a
    /// publication error. The caller may safely try the no-clobber `linkat` fallback.
    CapabilityUnavailable,
}

#[cfg(target_os = "linux")]
fn rename_noreplace(
    parent: RawFd,
    source: &CStr,
    #[cfg(test)] errno: Option<i32>,
) -> io::Result<RenameNoReplace> {
    #[cfg(test)]
    if let Some(code) = errno {
        return classify_rename_failure(io::Error::from_raw_os_error(code));
    }
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            parent,
            source.as_ptr(),
            parent,
            CONFIG.as_ptr(),
            libc::RENAME_NOREPLACE,
        ) as i32
    };
    if result == 0 {
        return Ok(RenameNoReplace::Published);
    }
    classify_rename_failure(io::Error::last_os_error())
}

fn classify_rename_failure(error: io::Error) -> io::Result<RenameNoReplace> {
    if matches!(error.raw_os_error(), Some(code) if code == libc::ENOSYS || code == libc::EINVAL || code == libc::EOPNOTSUPP)
    {
        Ok(RenameNoReplace::CapabilityUnavailable)
    } else {
        Err(error)
    }
}

enum Reconciled {
    Committed(io::Error),
    Indeterminate,
}

fn reconcile_publication_error(
    dir: &File,
    temp_name: &CStr,
    staged: UnixFileIdentity,
    system_error: io::Error,
    #[cfg(test)] hooks: Option<&TestHooks>,
) -> Reconciled {
    let destination = entry_identity_maybe_injected(
        dir.as_raw_fd(),
        CONFIG,
        #[cfg(test)]
        hooks.and_then(|hooks| hooks.recovery_destination_lookup_failure),
    );
    let Ok(destination) = destination else {
        return Reconciled::Indeterminate;
    };
    if destination.is_some_and(|identity| same_inode(identity, staged)) {
        return Reconciled::Committed(io::Error::other(format!(
            "save committed although the system reported an error: {system_error}"
        )));
    }
    let source = entry_identity_maybe_injected(
        dir.as_raw_fd(),
        temp_name,
        #[cfg(test)]
        hooks.and_then(|hooks| hooks.recovery_source_lookup_failure),
    );
    let Ok(source) = source else {
        return Reconciled::Indeterminate;
    };
    let _ = source;
    Reconciled::Indeterminate
}

fn entry_identity_maybe_injected(
    parent: RawFd,
    name: &CStr,
    #[cfg(test)] errno: Option<i32>,
) -> io::Result<Option<UnixFileIdentity>> {
    #[cfg(test)]
    if let Some(code) = errno {
        return Err(io::Error::from_raw_os_error(code));
    }
    entry_identity(parent, name)
}

fn entry_identity(parent: RawFd, name: &CStr) -> io::Result<Option<UnixFileIdentity>> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            parent,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        let stat = unsafe { stat.assume_init() };
        // `st_nlink` is 64-bit on x86_64 but 32-bit on aarch64.
        #[allow(clippy::useless_conversion)]
        let nlink = u64::from(stat.st_nlink);
        return Ok(Some(UnixFileIdentity {
            dev: stat.st_dev,
            ino: stat.st_ino,
            uid: stat.st_uid,
            gid: stat.st_gid,
            mode: stat.st_mode & 0o7777,
            nlink,
        }));
    }
    let error = io::Error::last_os_error();
    if matches!(error.raw_os_error(), Some(code) if code == libc::ENOENT || code == libc::ENOTDIR) {
        Ok(None)
    } else {
        Err(error)
    }
}

fn same_inode(left: UnixFileIdentity, right: UnixFileIdentity) -> bool {
    left.dev == right.dev && left.ino == right.ino
}

enum StageCleanup {
    Clean,
    NotOurs,
    Unknown(io::Error),
    UnlinkFailed(io::Error),
}

impl StageCleanup {
    fn report(self) -> Option<io::Error> {
        match self {
            Self::Clean => None,
            Self::NotOurs => Some(io::Error::other(
                "the staging name no longer refers to our file and was left in place",
            )),
            Self::Unknown(error) => Some(io::Error::other(format!(
                "staging cleanup could not be checked and may have left an entry: {error}"
            ))),
            Self::UnlinkFailed(error) => Some(io::Error::other(format!(
                "staging cleanup failed and left an entry: {error}"
            ))),
        }
    }
}

fn cleanup_staging_name(
    parent: RawFd,
    name: &CStr,
    staged: UnixFileIdentity,
    #[cfg(test)] hooks: Option<&TestHooks>,
    #[cfg(not(test))] hooks: Option<&()>,
) -> StageCleanup {
    let current = entry_identity_maybe_injected(
        parent,
        name,
        #[cfg(test)]
        hooks
            .is_some_and(|hooks| hooks.cleanup_lookup_failure)
            .then_some(libc::EIO),
    );
    match current {
        Ok(None) => StageCleanup::Clean,
        Ok(Some(identity)) if !same_inode(identity, staged) => StageCleanup::NotOurs,
        Err(error) => StageCleanup::Unknown(error),
        Ok(Some(_)) => {
            // As with created-directory cleanup, a tiny check-to-unlink race remains. We never
            // unlink after observing a different identity and this is the sole staging cleanup.
            #[cfg(test)]
            let result = if hooks.is_some_and(|hooks| hooks.cleanup_unlink_failure) {
                Err(io::Error::other("injected staging unlink failure"))
            } else {
                unlinkat(parent, name, 0)
            };
            #[cfg(not(test))]
            let result = unlinkat(parent, name, 0);
            #[cfg(test)]
            if result.is_ok() {
                if let Some(callback) = hooks.and_then(|h| h.after_stage_unlink.as_ref()) {
                    callback();
                }
            }
            record_operation(hooks, "stage_cleanup");
            match result {
                Ok(()) => StageCleanup::Clean,
                Err(error) => StageCleanup::UnlinkFailed(error),
            }
        }
    }
}

#[cfg(test)]
fn record_operation(hooks: Option<&TestHooks>, operation: &'static str) {
    if let Some(log) = hooks.and_then(|hooks| hooks.operation_log.as_ref()) {
        log.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(operation);
    }
}

#[cfg(not(test))]
fn record_operation(_hooks: Option<&()>, _operation: &'static str) {}

fn unlinkat(parent: RawFd, name: &CStr, flags: i32) -> io::Result<()> {
    if unsafe { libc::unlinkat(parent, name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn save_error(snapshot: &crate::ssh_config::Snapshot, source: io::Error) -> ConfigError {
    ConfigError::Save {
        path: snapshot.path.clone(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh_config::{
        draft_for_entry, load_inventory_with_clock, prepare_change, ConfigError, EntryDraft,
        InventoryLimits, Mutation, SaveOutcome,
    };
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
    use std::time::Duration;
    use tempfile::TempDir;

    type DiskChange = Box<dyn Fn(&Path)>;

    fn inventory(home: &Path) -> crate::ssh_config::Inventory {
        load_inventory_with_clock(home, &|_| None, InventoryLimits::default(), &|| {
            Duration::ZERO
        })
        .unwrap()
    }

    fn add(home: &Path) -> PreparedChange {
        let inv = inventory(home);
        let mut draft = EntryDraft::new("dev");
        draft.host_name = Some("example.invalid".into());
        prepare_change(&inv.main, &inv, Mutation::Add(draft)).unwrap()
    }

    fn update(home: &Path) -> PreparedChange {
        let inv = inventory(home);
        let entry = inv
            .entries
            .iter()
            .find(|entry| entry.aliases == ["dev"])
            .unwrap();
        let mut draft = draft_for_entry(&inv, entry.id).unwrap();
        draft.user = Some("new-user".into());
        prepare_change(
            &inv.main,
            &inv,
            Mutation::Update {
                id: entry.id,
                draft,
            },
        )
        .unwrap()
    }

    fn write_config(home: &Path, bytes: &[u8], mode: u32) {
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(ssh.join("config"), bytes).unwrap();
        std::fs::set_permissions(ssh.join("config"), std::fs::Permissions::from_mode(mode))
            .unwrap();
    }

    fn temps(home: &Path) -> Vec<PathBuf> {
        let ssh = home.join(".ssh");
        std::fs::read_dir(ssh)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".robotou-ssh-config-"))
            })
            .collect()
    }

    #[test]
    fn unsupported_unix_security_metadata_policy_fails_closed() {
        assert!(matches!(
            require_security_metadata_platform(false),
            Err(ConfigError::CannotCheckSecurityMetadata)
        ));
        assert!(require_security_metadata_platform(true).is_ok());
        assert!(matches!(
            refuse_unsupported_platform(),
            Err(ConfigError::CannotCheckSecurityMetadata)
        ));
    }

    #[test]
    fn isolated_umask_establishes_private_directory_and_file_modes() {
        const MARKER: &str = "ROBOTOU_SSHCFG_UMASK_CHILD";
        if let Ok(mask) = std::env::var(MARKER) {
            let home = TempDir::new().unwrap();
            let mask = u32::from_str_radix(&mask, 8).unwrap();
            unsafe { libc::umask(mask) };
            let hooks = TestHooks::default();
            assert_eq!(
                save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)).unwrap(),
                SaveOutcome::Committed
            );
            assert_eq!(
                std::fs::metadata(home.path().join(".ssh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(home.path().join(".ssh/config"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o600
            );
            assert_eq!(hooks.home_fsync_count.get(), 1);
            return;
        }
        for mask in ["000", "0277", "0477"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ssh_config::store::unix::tests::isolated_umask_establishes_private_directory_and_file_modes",
                    "--nocapture",
                ])
                .env(MARKER, mask)
                .status()
                .unwrap();
            assert!(status.success(), "isolated umask child failed for {mask}");
        }
    }

    #[test]
    fn update_preserves_0644_owner_group_and_mode() {
        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o644);
        let before = std::fs::metadata(home.path().join(".ssh/config")).unwrap();
        assert_eq!(
            save_with_hooks(update(home.path()), || Ok(()), None).unwrap(),
            SaveOutcome::Committed
        );
        let after = std::fs::metadata(home.path().join(".ssh/config")).unwrap();
        assert_eq!(
            (
                after.uid(),
                after.gid(),
                after.permissions().mode() & 0o7777
            ),
            (before.uid(), before.gid(), 0o644)
        );
    }

    #[test]
    fn no_op_creates_nothing() {
        let home = TempDir::new().unwrap();
        let inv = inventory(home.path());
        let prepared = PreparedChange {
            snapshot: inv.main,
            bytes: Vec::new(),
            mutation: Mutation::Add(EntryDraft::new("dev")),
            changed: false,
        };
        assert_eq!(
            crate::ssh_config::save_checked(prepared, || Ok(())).unwrap(),
            SaveOutcome::Unchanged
        );
        assert!(!home.path().join(".ssh").exists());
    }

    #[test]
    fn conflicts_are_detected_by_bytes_identity_mode_dependencies_and_no_clobber() {
        let cases: Vec<DiskChange> = vec![
            Box::new(|home| {
                let path = home.join(".ssh/config");
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                let meta = file.metadata().unwrap();
                let times = std::fs::FileTimes::new()
                    .set_accessed(meta.accessed().unwrap())
                    .set_modified(meta.modified().unwrap());
                std::fs::write(&path, b"Host xxx\n    User old\n").unwrap();
                file.set_times(times).unwrap();
            }),
            Box::new(|home| std::fs::remove_file(home.join(".ssh/config")).unwrap()),
            Box::new(|home| {
                let path = home.join(".ssh/config");
                let old = File::open(&path).unwrap();
                let old_identity = file_identity(&old).unwrap();
                let bytes = std::fs::read(&path).unwrap();
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, bytes).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                let replacement = File::open(&path).unwrap();
                assert_ne!(file_identity(&replacement).unwrap(), old_identity);
            }),
            Box::new(|home| {
                std::fs::set_permissions(
                    home.join(".ssh/config"),
                    std::fs::Permissions::from_mode(0o400),
                )
                .unwrap()
            }),
            Box::new(|home| {
                let path = home.join(".ssh/config");
                let target = home.join(".ssh/target");
                std::fs::write(&target, b"Host dev\n    User old\n").unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
                std::fs::remove_file(&path).unwrap();
                symlink("target", path).unwrap();
            }),
            Box::new(|home| {
                let path = home.join(".ssh/config");
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            }),
            Box::new(|home| {
                let path = CString::new(home.join(".ssh/config").as_os_str().as_bytes()).unwrap();
                std::fs::remove_file(home.join(".ssh/config")).unwrap();
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }),
        ];
        for (case, change) in cases.into_iter().enumerate() {
            let home = TempDir::new().unwrap();
            write_config(home.path(), b"Host dev\n    User old\n", 0o600);
            let prepared = update(home.path());
            let original = std::fs::read(home.path().join(".ssh/config")).unwrap();
            let path = home.path().to_path_buf();
            let hooks = TestHooks {
                before_compare: Some(Box::new(move || change(&path))),
                ..TestHooks::default()
            };
            assert!(save_with_hooks(prepared, || Ok(()), Some(&hooks)).is_err());
            assert!(temps(home.path()).is_empty());
            let config = home.path().join(".ssh/config");
            match case {
                0 => assert_eq!(std::fs::read(&config).unwrap(), b"Host xxx\n    User old\n"),
                1 => assert!(!config.exists()),
                2..=3 => assert_eq!(std::fs::read(&config).unwrap(), original),
                4 => {
                    assert_eq!(std::fs::read_link(&config).unwrap(), Path::new("target"));
                    assert_eq!(std::fs::read(&config).unwrap(), original);
                }
                5 => assert!(std::fs::metadata(&config).unwrap().is_dir()),
                6 => assert!(std::fs::metadata(&config).unwrap().file_type().is_fifo()),
                _ => unreachable!(),
            }
        }

        let home = TempDir::new().unwrap();
        let prepared = add(home.path());
        let path = home.path().join(".ssh/config");
        let hooks = TestHooks {
            before_publish: Some(Box::new(move || std::fs::write(&path, b"racer\n").unwrap())),
            ..TestHooks::default()
        };
        assert!(save_with_hooks(prepared, || Ok(()), Some(&hooks)).is_err());
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            b"racer\n"
        );
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn include_changes_and_new_glob_matches_are_conflicts() {
        for create_new in [false, true] {
            let home = TempDir::new().unwrap();
            let ssh = home.path().join(".ssh");
            std::fs::create_dir(&ssh).unwrap();
            std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(
                ssh.join("config"),
                b"Include parts/*.conf\nHost dev\n    User old\n",
            )
            .unwrap();
            std::fs::set_permissions(ssh.join("config"), std::fs::Permissions::from_mode(0o600))
                .unwrap();
            std::fs::create_dir(ssh.join("parts")).unwrap();
            std::fs::write(ssh.join("parts/a.conf"), b"Host other\n").unwrap();
            let prepared = update(home.path());
            let main = ssh.join("config");
            let original = std::fs::read(&main).unwrap();
            let ino = std::fs::metadata(&main).unwrap().ino();
            let path = if create_new {
                ssh.join("parts/b.conf")
            } else {
                ssh.join("parts/a.conf")
            };
            let hooks = TestHooks {
                before_compare: Some(Box::new(move || {
                    std::fs::write(&path, b"Host changed\n").unwrap()
                })),
                ..TestHooks::default()
            };
            assert!(save_with_hooks(prepared, || Ok(()), Some(&hooks)).is_err());
            assert_eq!(std::fs::read(&main).unwrap(), original);
            assert_eq!(std::fs::metadata(&main).unwrap().ino(), ino);
            assert!(temps(home.path()).is_empty());
        }
    }

    #[test]
    fn admission_and_injected_prepublication_failures_clean_the_temp() {
        for kind in 0..4 {
            let home = TempDir::new().unwrap();
            write_config(home.path(), b"Host dev\n    User old\n", 0o600);
            let hooks = TestHooks {
                short_write: kind == 0,
                flush_failure: kind == 1,
                rename_failure: kind == 2,
                ..TestHooks::default()
            };
            let result = if kind == 3 {
                save_with_hooks(
                    update(home.path()),
                    || {
                        Err(ConfigError::ProfilesUsingAlias {
                            alias: "dev".into(),
                            profiles: "work".into(),
                        })
                    },
                    Some(&hooks),
                )
            } else {
                save_with_hooks(update(home.path()), || Ok(()), Some(&hooks))
            };
            assert!(result.is_err());
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                b"Host dev\n    User old\n"
            );
            assert!(temps(home.path()).is_empty());
        }
    }

    #[test]
    fn directory_flush_failure_is_a_committed_warning() {
        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let hooks = TestHooks {
            directory_fsync_failure: true,
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Ok(SaveOutcome::CommittedWithWarning(_))
        ));
        assert!(std::fs::read(home.path().join(".ssh/config"))
            .unwrap()
            .windows(8)
            .any(|w| w == b"new-user"));
    }

    #[test]
    fn include_matching_stage_is_refused_before_creation() {
        let home = TempDir::new().unwrap();
        write_config(
            home.path(),
            b"Include nested.conf\nHost dev\n    User old\n",
            0o600,
        );
        std::fs::write(
            home.path().join(".ssh/nested.conf"),
            b"Include .robotou-ssh-config-*\n",
        )
        .unwrap();
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), None),
            Err(ConfigError::TempIncluded)
        ));
        assert!(temps(home.path()).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn posix_access_acl_is_refused_without_modification() {
        for late in [false, true] {
            let home = TempDir::new().unwrap();
            write_config(home.path(), b"Host dev\n    User old\n", 0o600);
            let prepared = update(home.path());
            let path =
                CString::new(home.path().join(".ssh/config").as_os_str().as_bytes()).unwrap();
            let install = move || {
                let mut acl = 2u32.to_le_bytes().to_vec();
                for (tag, perm, id) in [
                    (0x01u16, 6u16, u32::MAX),
                    (0x02, 4, unsafe { libc::geteuid() }),
                    (0x04, 0, u32::MAX),
                    (0x10, 4, u32::MAX),
                    (0x20, 0, u32::MAX),
                ] {
                    acl.extend_from_slice(&tag.to_le_bytes());
                    acl.extend_from_slice(&perm.to_le_bytes());
                    acl.extend_from_slice(&id.to_le_bytes());
                }
                let result = unsafe {
                    libc::setxattr(
                        path.as_ptr(),
                        c"system.posix_acl_access".as_ptr(),
                        acl.as_ptr().cast(),
                        acl.len(),
                        0,
                    )
                };
                assert_eq!(
                    result,
                    0,
                    "ACL test filesystem must support POSIX ACLs: {}",
                    io::Error::last_os_error()
                );
            };
            let mut hooks = TestHooks::default();
            if late {
                hooks.before_compare = Some(Box::new(install));
            } else {
                install();
            }
            assert!(matches!(
                save_with_hooks(prepared, || Ok(()), Some(&hooks)),
                Err(ConfigError::ReadOnly(WriteBlock::PosixAcl))
            ));
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                b"Host dev\n    User old\n"
            );
            assert!(temps(home.path()).is_empty());
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn inherited_default_acl_is_removed_from_the_replacement() {
        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o640);
        let ssh = CString::new(home.path().join(".ssh").as_os_str().as_bytes()).unwrap();
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 7u16, u32::MAX),
            (0x02, 4, unsafe { libc::geteuid() }),
            (0x04, 0, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        let result = unsafe {
            libc::setxattr(
                ssh.as_ptr(),
                c"system.posix_acl_default".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(
            result,
            0,
            "ACL test filesystem must support default ACLs: {}",
            io::Error::last_os_error()
        );
        assert_eq!(
            save_with_hooks(update(home.path()), || Ok(()), None).unwrap(),
            SaveOutcome::Committed
        );
        let config = home.path().join(".ssh/config");
        assert_eq!(
            std::fs::metadata(&config).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        let config = CString::new(config.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe {
                libc::getxattr(
                    config.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    std::ptr::null_mut(),
                    0,
                )
            },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENODATA)
        );
    }

    #[test]
    fn equivalent_home_spellings_share_one_in_process_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        for spelling in ["dotdot", "symlink"] {
            let root = TempDir::new().unwrap();
            let home = root.path().join("home");
            std::fs::create_dir(&home).unwrap();
            std::fs::create_dir(home.join("sub")).unwrap();
            write_config(&home, b"Host dev\n    User old\n", 0o600);
            let alternate = if spelling == "dotdot" {
                home.join("sub/..")
            } else {
                let link = root.path().join("home-link");
                symlink(&home, &link).unwrap();
                link
            };
            let first = update(&home);
            let second = update(&alternate);
            let holding = Arc::new(AtomicBool::new(false));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let first_holding = Arc::clone(&holding);
            let first_thread = std::thread::spawn(move || {
                let clear_holding = Arc::clone(&first_holding);
                let hooks = TestHooks {
                    holding_lock: Some(Box::new(move || {
                        first_holding.store(true, Ordering::SeqCst)
                    })),
                    before_compare: Some(Box::new(move || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        clear_holding.store(false, Ordering::SeqCst);
                    })),
                    ..TestHooks::default()
                };
                save_with_hooks(first, || Ok(()), Some(&hooks))
            });
            entered_rx.recv().unwrap();
            let (waiting_tx, waiting_rx) = mpsc::channel();
            let second_holding = Arc::clone(&holding);
            let second_thread = std::thread::spawn(move || {
                let hooks = TestHooks {
                    waiting_for_lock: Some(Box::new(move || waiting_tx.send(()).unwrap())),
                    holding_lock: Some(Box::new(move || {
                        assert!(
                            !second_holding.load(Ordering::SeqCst),
                            "equivalent spelling acquired a different lock"
                        );
                    })),
                    ..TestHooks::default()
                };
                save_with_hooks(second, || Ok(()), Some(&hooks))
            });
            waiting_rx.recv().unwrap();
            release_tx.send(()).unwrap();
            assert_eq!(
                first_thread.join().unwrap().unwrap(),
                SaveOutcome::Committed
            );
            assert!(second_thread.join().unwrap().is_err());
        }
    }

    #[test]
    fn missing_main_created_before_final_comparison_is_a_conflict() {
        let home = TempDir::new().unwrap();
        let path = home.path().join(".ssh/config");
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || std::fs::write(&path, b"racer\n").unwrap())),
            ..TestHooks::default()
        };
        assert!(save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)).is_err());
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            b"racer\n"
        );
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn absent_include_leaves_are_stable_and_appearance_conflicts() {
        let home = TempDir::new().unwrap();
        write_config(
            home.path(),
            b"Include optional.conf\nHost dev\n    User old\n",
            0o600,
        );
        assert_eq!(
            save_with_hooks(update(home.path()), || Ok(()), None).unwrap(),
            SaveOutcome::Committed
        );

        let home = TempDir::new().unwrap();
        let original = b"Include optional.conf\nHost dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        let prepared = update(home.path());
        std::fs::write(home.path().join(".ssh/optional.conf"), b"Host duplicate\n").unwrap();
        assert!(matches!(
            save_with_hooks(prepared, || Ok(()), None),
            Err(ConfigError::SnapshotMismatch)
        ));
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            original
        );

        let home = TempDir::new().unwrap();
        let original = b"Include parts/*/optional.conf\nHost dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        std::fs::create_dir_all(home.path().join(".ssh/parts/a")).unwrap();
        let prepared = update(home.path());
        let optional = home.path().join(".ssh/parts/a/optional.conf");
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || {
                std::fs::write(&optional, b"Host duplicate\n").unwrap()
            })),
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(prepared, || Ok(()), Some(&hooks)),
            Err(ConfigError::SnapshotMismatch)
        ));
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            original
        );
    }

    #[test]
    fn initial_policy_rejects_wrong_owners_and_non_regular_objects_without_privileges() {
        let current = unsafe { libc::geteuid() };
        let other = current.wrapping_add(1);
        assert!(matches!(
            validate_main_metadata(true, 1, other, 0o600),
            Err(ConfigError::ReadOnly(WriteBlock::WrongOwner))
        ));
        assert!(matches!(
            validate_main_metadata(false, 1, current, 0o600),
            Err(ConfigError::ReadOnly(WriteBlock::NonRegular))
        ));
        let home = TempDir::new().unwrap();
        let mut identity = file_identity(&File::open(home.path()).unwrap()).unwrap();
        identity.uid = other;
        assert_eq!(
            validate_directory(true, identity),
            Err(WriteBlock::UnsafeSshDirectory)
        );
    }

    #[test]
    fn safe_directory_metadata_changes_are_still_conflicts() {
        let home = TempDir::new().unwrap();
        let original = b"Host dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        let dir = home.path().join(".ssh");
        let path = dir.join("config");
        let ino = std::fs::metadata(&path).unwrap().ino();
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap()
            })),
            ..Default::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::SnapshotMismatch)
        ));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn ssh_directory_policy_is_checked_initially_and_again_at_commit() {
        for mode in [0o770, 0o777] {
            let home = TempDir::new().unwrap();
            let original = b"Host dev\n    User old\n";
            write_config(home.path(), original, 0o600);
            std::fs::set_permissions(
                home.path().join(".ssh"),
                std::fs::Permissions::from_mode(mode),
            )
            .unwrap();
            assert!(matches!(
                save_with_hooks(update(home.path()), || Ok(()), None),
                Err(ConfigError::ReadOnly(WriteBlock::UnsafeSshDirectory))
            ));
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                original
            );
        }

        let home = TempDir::new().unwrap();
        let original = b"Host dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        let ssh = home.path().join(".ssh");
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || {
                std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o777)).unwrap()
            })),
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::ReadOnly(WriteBlock::UnsafeSshDirectory))
        ));
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            original
        );
    }

    #[test]
    fn publication_errors_are_reconciled_by_inode_identity() {
        for existed in [false, true] {
            for failure in [
                PublicationFailure::Unchanged,
                PublicationFailure::Committed,
                PublicationFailure::Indeterminate,
            ] {
                let home = TempDir::new().unwrap();
                let original = b"Host dev\n    User old\n";
                if existed {
                    write_config(home.path(), original, 0o600);
                }
                let hooks = TestHooks {
                    publication_failure: Some(failure),
                    ..TestHooks::default()
                };
                let prepared = if existed {
                    update(home.path())
                } else {
                    add(home.path())
                };
                let expected = prepared.bytes.clone();
                let result = save_with_hooks(prepared, || Ok(()), Some(&hooks));
                match failure {
                    PublicationFailure::Unchanged => {
                        assert!(matches!(result, Err(ConfigError::Indeterminate { .. })));
                        if existed {
                            assert_eq!(
                                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                                original
                            );
                        } else {
                            assert!(!home.path().join(".ssh/config").exists());
                        }
                        assert!(temps(home.path()).is_empty());
                    }
                    PublicationFailure::Committed => {
                        assert!(matches!(result, Ok(SaveOutcome::CommittedWithWarning(_))));
                        let bytes = std::fs::read(home.path().join(".ssh/config")).unwrap();
                        assert_eq!(bytes, expected);
                    }
                    PublicationFailure::Indeterminate => {
                        assert!(matches!(result, Err(ConfigError::Indeterminate { .. })));
                        assert!(home.path().join(".ssh/config").exists());
                    }
                    PublicationFailure::SubstitutedSource | PublicationFailure::RemovedSource => {
                        unreachable!()
                    }
                }
            }
        }
    }

    #[test]
    fn recovery_lookup_failures_never_escape_as_prepublication_errors() {
        for existed in [false, true] {
            for code in [libc::EIO, libc::ESTALE, libc::EACCES] {
                for (destination, committed) in [(true, false), (false, false), (false, true)] {
                    let home = TempDir::new().unwrap();
                    let original = b"Host dev\n    User old\n";
                    let prepared = if existed {
                        write_config(home.path(), original, 0o600);
                        update(home.path())
                    } else {
                        add(home.path())
                    };
                    let expected = prepared.bytes.clone();
                    let path = home.path().join(".ssh/config");
                    let hooks = TestHooks {
                        publication_failure: Some(if committed {
                            PublicationFailure::Committed
                        } else {
                            PublicationFailure::Unchanged
                        }),
                        recovery_destination_lookup_failure: destination.then_some(code),
                        recovery_source_lookup_failure: (!destination).then_some(code),
                        cleanup_lookup_failure: committed && existed,
                        ..Default::default()
                    };
                    let result = save_with_hooks(prepared, || Ok(()), Some(&hooks));
                    if committed {
                        assert!(matches!(result, Ok(SaveOutcome::CommittedWithWarning(_))));
                        assert_eq!(std::fs::read(&path).unwrap(), expected);
                    } else {
                        assert!(matches!(result, Err(ConfigError::Indeterminate { .. })));
                        if existed {
                            assert_eq!(std::fs::read(&path).unwrap(), original);
                        } else {
                            assert!(!path.try_exists().unwrap());
                        }
                    }
                    assert!(temps(home.path()).is_empty());
                }
            }
        }
    }

    #[test]
    fn staging_cleanup_never_removes_an_entry_it_cannot_prove_is_ours() {
        use std::sync::Mutex;

        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let observed = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&observed);
        let hooks = TestHooks {
            publication_failure: Some(PublicationFailure::SubstitutedSource),
            before_stage_cleanup: Some(Box::new(move |path| {
                let file = File::open(path).unwrap();
                *capture.lock().unwrap() =
                    Some((path.to_path_buf(), file_identity(&file).unwrap()));
            })),
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::Indeterminate { .. })
        ));
        let (path, identity) = observed.lock().unwrap().clone().unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"substituted staging entry\n"
        );
        assert_eq!(file_identity(&File::open(path).unwrap()).unwrap(), identity);

        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let observed = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&observed);
        let hooks = TestHooks {
            publication_failure: Some(PublicationFailure::RemovedSource),
            before_stage_cleanup: Some(Box::new(move |path| {
                std::fs::write(path, b"new occupant after removal\n").unwrap();
                let file = File::open(path).unwrap();
                *capture.lock().unwrap() =
                    Some((path.to_path_buf(), file_identity(&file).unwrap()));
            })),
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::Indeterminate { .. })
        ));
        let (path, identity) = observed.lock().unwrap().clone().unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"new occupant after removal\n"
        );
        assert_eq!(file_identity(&File::open(path).unwrap()).unwrap(), identity);
    }

    #[test]
    fn unknown_absent_dependency_state_refuses_before_staging_and_at_final_check() {
        use std::sync::atomic::{AtomicBool, Ordering};

        for fail_initially in [true, false] {
            let home = TempDir::new().unwrap();
            let original = b"Include optional.conf\nHost dev\n    User old\n";
            write_config(home.path(), original, 0o600);
            let failure = Arc::new(AtomicBool::new(fail_initially));
            let hooks = if fail_initially {
                TestHooks {
                    dependency_lookup_failure: Some(Arc::clone(&failure)),
                    ..TestHooks::default()
                }
            } else {
                let enable = Arc::clone(&failure);
                TestHooks {
                    before_compare: Some(Box::new(move || enable.store(true, Ordering::SeqCst))),
                    dependency_lookup_failure: Some(Arc::clone(&failure)),
                    ..TestHooks::default()
                }
            };
            assert!(matches!(
                save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
                Err(ConfigError::SnapshotMismatch)
            ));
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                original
            );
            assert!(temps(home.path()).is_empty());
        }

        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        for late in [false, true] {
            let home = TempDir::new().unwrap();
            let original = b"Include parts/optional.conf\nHost dev\n    User old\n";
            write_config(home.path(), original, 0o600);
            let parts = home.path().join(".ssh/parts");
            std::fs::create_dir(&parts).unwrap();
            let prepared = update(home.path());
            let path = parts.clone();
            let block = move || {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap()
            };
            let mut hooks = TestHooks::default();
            if late {
                hooks.before_compare = Some(Box::new(block));
            } else {
                block();
            }
            let result = save_with_hooks(prepared, || Ok(()), Some(&hooks));
            std::fs::set_permissions(&parts, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(matches!(result, Err(ConfigError::SnapshotMismatch)));
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                original
            );
        }
    }

    #[test]
    fn final_metadata_is_applied_before_file_fsync_and_publication() {
        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let log = Arc::new(Mutex::new(Vec::new()));
        let hooks = TestHooks {
            operation_log: Some(Arc::clone(&log)),
            ..TestHooks::default()
        };
        assert_eq!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)).unwrap(),
            SaveOutcome::Committed
        );
        assert_eq!(
            *log.lock().unwrap(),
            [
                "write",
                "metadata",
                "file_fsync",
                "final_compare",
                "publish",
                "directory_fsync"
            ]
        );
    }

    #[test]
    fn forced_linkat_fallback_cleans_before_directory_fsync() {
        let home = TempDir::new().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let hooks = TestHooks {
            rename_errno: Some(libc::ENOSYS),
            operation_log: Some(Arc::clone(&log)),
            ..TestHooks::default()
        };
        assert_eq!(
            save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)).unwrap(),
            SaveOutcome::Committed
        );
        assert!(home.path().join(".ssh/config").exists());
        assert!(temps(home.path()).is_empty());
        let log = log.lock().unwrap();
        let cleanup = log
            .iter()
            .position(|entry| *entry == "stage_cleanup")
            .unwrap();
        let directory_fsync = log
            .iter()
            .position(|entry| *entry == "directory_fsync")
            .unwrap();
        assert!(cleanup < directory_fsync);
    }

    #[test]
    fn fallback_unlink_failure_is_committed_with_warning() {
        let home = TempDir::new().unwrap();
        let hooks = TestHooks {
            rename_errno: Some(libc::ENOSYS),
            cleanup_unlink_failure: true,
            ..TestHooks::default()
        };
        let prepared = add(home.path());
        let expected = prepared.bytes.clone();
        let Ok(SaveOutcome::CommittedWithWarning(warning)) =
            save_with_hooks(prepared, || Ok(()), Some(&hooks))
        else {
            panic!("missing cleanup warning")
        };
        assert!(warning
            .to_string()
            .contains("injected staging unlink failure"));
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            expected
        );
        assert_eq!(temps(home.path()).len(), 1);
    }

    #[test]
    fn directory_cleanup_preserves_staging_failure_and_original_error() {
        let home = TempDir::new().unwrap();
        let hooks = TestHooks {
            short_write: true,
            cleanup_unlink_failure: true,
            ..TestHooks::default()
        };
        let error = save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)).unwrap_err();
        let ConfigError::StagingCleanup {
            ref cleanup,
            ref original,
            ..
        } = error
        else {
            panic!("lost the staging failure");
        };
        assert!(cleanup.error_kind().is_some());
        assert!(cleanup
            .retained_directory()
            .is_some_and(|p| p == home.path().join(".ssh")));
        assert!(error.to_string().contains(&original.to_string()));
        assert!(!format!("{error:?}").contains(home.path().to_str().unwrap()));
        assert_eq!(temps(home.path()).len(), 1);
        assert!(!home.path().join(".ssh/config").exists());
    }

    #[test]
    fn uncertain_publication_reports_each_retained_resource_independently() {
        for leftover in [false, true] {
            let home = TempDir::new().unwrap();
            let hooks = TestHooks {
                publication_failure: Some(PublicationFailure::Indeterminate),
                cleanup_unlink_failure: leftover,
                ..TestHooks::default()
            };
            let error = save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)).unwrap_err();
            let ConfigError::Indeterminate { ref cleanup, .. } = error else {
                panic!("lost the indeterminate publication outcome");
            };
            assert_eq!(cleanup.error_kind().is_some(), leftover);
            assert!(cleanup
                .retained_directory()
                .is_some_and(|p| p == home.path().join(".ssh")));
            assert!(error.to_string().contains("left in place"));
            assert_eq!(temps(home.path()).len(), usize::from(leftover));
            assert!(home.path().join(".ssh/config").is_file());
        }
    }

    #[test]
    fn staging_identity_and_cleanup_failures_report_leftovers() {
        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let hooks = TestHooks {
            stage_identity_failure: true,
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::StagingCleanup { .. })
        ));
        assert_eq!(temps(home.path()).len(), 1);

        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let hooks = TestHooks {
            short_write: true,
            cleanup_unlink_failure: true,
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::StagingCleanup { .. })
        ));
        assert_eq!(temps(home.path()).len(), 1);
    }

    #[test]
    fn created_directory_setup_failures_and_late_abort_clean_only_pinned_directory() {
        for setup in [
            Some(DirectorySetup::DenyChmod),
            Some(DirectorySetup::DenyProc),
            Some(DirectorySetup::FailMetadata),
            Some(DirectorySetup::FailReopen),
            None,
        ] {
            let home = TempDir::new().unwrap();
            let hooks = TestHooks {
                directory_setup: setup,
                short_write: setup.is_none(),
                ..Default::default()
            };
            let result = save_with_hooks(add(home.path()), || Ok(()), Some(&hooks));
            if setup.is_none() || setup == Some(DirectorySetup::FailReopen) {
                assert!(
                    matches!(result, Err(ConfigError::Save { .. })),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(result, Err(ConfigError::CannotPreserveMetadata)),
                    "{result:?}"
                );
            }
            // Without the original handle the finalizer must leave the entry
            // alone and report CreatedDirectoryChanged, even if it still exists.
            assert!(!home.path().join(".ssh").try_exists().unwrap());
        }
    }

    #[test]
    fn forced_proc_chmod_and_fd_relative_reopen_preserve_the_original_inode() {
        let home = TempDir::new().unwrap();
        let root = File::open(home.path()).unwrap();
        let path = home.path().join(".ssh");
        std::fs::create_dir(&path).unwrap();
        let pin = openat_path(root.as_raw_fd(), SSH).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)).unwrap();
        establish_directory_mode(&pin, 0o700, Some(DirectorySetup::ForceProc)).unwrap();
        let original = file_identity(&pin).unwrap();
        assert_eq!(original.mode, 0o700);
        std::fs::rename(&path, home.path().join("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let reopened = reopen_directory_handle(&pin).unwrap();
        assert_eq!(file_identity(&reopened).unwrap(), original);
        assert_ne!(
            file_identity(&File::open(path).unwrap()).unwrap().ino,
            original.ino
        );
    }

    #[test]
    fn substituted_created_directory_is_left_untouched() {
        let home = TempDir::new().unwrap();
        let root = home.path().to_path_buf();
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || {
                std::fs::rename(root.join(".ssh"), root.join("created-by-save")).unwrap();
                std::fs::create_dir(root.join(".ssh")).unwrap();
                std::fs::set_permissions(root.join(".ssh"), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            })),
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::CreatedDirectoryChanged { .. })
        ));
        assert!(home.path().join(".ssh").is_dir());
        assert_eq!(
            std::fs::metadata(home.path().join(".ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
    }

    #[test]
    fn created_directory_handle_failure_never_removes_an_unverified_replacement() {
        let home = TempDir::new().unwrap();
        let root = home.path().to_path_buf();
        let hooks = TestHooks {
            created_handle_failure: Some(Box::new(move || {
                std::fs::rename(root.join(".ssh"), root.join("created-by-save")).unwrap();
                std::fs::create_dir(root.join(".ssh")).unwrap();
                std::fs::set_permissions(root.join(".ssh"), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            })),
            ..TestHooks::default()
        };
        assert!(matches!(
            save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::CreatedDirectoryChanged { .. })
        ));
        assert!(home.path().join(".ssh").is_dir());
        assert_eq!(
            std::fs::metadata(home.path().join(".ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
    }

    #[test]
    fn include_stage_matching_uses_reached_parent_identity() {
        for fixture in [
            b"Include ../.ssh/.robotou-ssh-config-*\nHost dev\n    User old\n".as_slice(),
            b"Include ./sub/../.robotou-ssh-config-*\nHost dev\n    User old\n".as_slice(),
            b"Include alias/.robotou-ssh-config-*\nHost dev\n    User old\n".as_slice(),
        ] {
            let home = TempDir::new().unwrap();
            write_config(home.path(), fixture, 0o600);
            std::fs::create_dir_all(home.path().join(".ssh/sub")).unwrap();
            symlink(".", home.path().join(".ssh/alias")).unwrap();
            assert!(matches!(
                save_with_hooks(update(home.path()), || Ok(()), None),
                Err(ConfigError::TempIncluded)
            ));
            assert!(temps(home.path()).is_empty());
        }

        let home = TempDir::new().unwrap();
        write_config(
            home.path(),
            b"Include alias/nested.conf\nHost dev\n    User old\n",
            0o600,
        );
        symlink(".", home.path().join(".ssh/alias")).unwrap();
        std::fs::write(
            home.path().join(".ssh/nested.conf"),
            b"Include alias/.robotou-ssh-config-*\n",
        )
        .unwrap();
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), None),
            Err(ConfigError::TempIncluded)
        ));
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn special_permission_bits_are_read_only() {
        for mode in [0o4600, 0o2600, 0o1600] {
            let home = TempDir::new().unwrap();
            let original = b"Host dev\n    User old\n";
            write_config(home.path(), original, 0o600);
            let path = home.path().join(".ssh/config");
            let ino = std::fs::metadata(&path).unwrap().ino();
            let target = path.clone();
            let hooks = TestHooks {
                before_compare: Some(Box::new(move || {
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))
                        .unwrap()
                })),
                ..TestHooks::default()
            };
            assert!(save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)).is_err());
            assert_eq!(
                inventory(home.path()).main.eligibility,
                crate::ssh_config::Eligibility::ReadOnly(WriteBlock::SpecialMode)
            );
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino);
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert!(temps(home.path()).is_empty());
        }
    }

    #[test]
    fn late_hard_link_preserves_both_names() {
        let home = TempDir::new().unwrap();
        let original = b"Host dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        let path = home.path().join(".ssh/config");
        let link = home.path().join("copy");
        let old = std::fs::metadata(&path).unwrap().ino();
        let (target, extra) = (path.clone(), link.clone());
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || {
                std::fs::hard_link(&target, &extra).unwrap()
            })),
            ..Default::default()
        };
        assert!(save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)).is_err());
        for p in [path, link] {
            assert_eq!(std::fs::metadata(&p).unwrap().ino(), old);
            assert_eq!(std::fs::read(&p).unwrap(), original);
        }
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn include_presence_changes_are_caught_before_and_after_staging() {
        for wildcard in [false, true] {
            for initially_present in [false, true] {
                for timing in 0..3 {
                    let home = TempDir::new().unwrap();
                    let spec = if wildcard {
                        "parts/*/extra.conf"
                    } else {
                        "parts/a/extra.conf"
                    };
                    let original = format!("Include {spec}\nHost dev\n    User old\n");
                    write_config(home.path(), original.as_bytes(), 0o600);
                    let path = home.path().join(".ssh/config");
                    let old = std::fs::metadata(&path).unwrap().ino();
                    let dep = home.path().join(".ssh/parts/a/extra.conf");
                    std::fs::create_dir_all(dep.parent().unwrap()).unwrap();
                    if initially_present {
                        std::fs::write(&dep, b"# dependency\n").unwrap();
                    }
                    let prepared = update(home.path());
                    let expected = prepared.bytes.clone();
                    let change = move || {
                        if initially_present {
                            std::fs::remove_file(&dep).unwrap()
                        } else {
                            std::fs::write(&dep, b"# appeared\n").unwrap()
                        }
                    };
                    let mut hooks = TestHooks::default();
                    match timing {
                        1 => change(),
                        2 => hooks.before_compare = Some(Box::new(change)),
                        _ => (),
                    }
                    let result = save_with_hooks(prepared, || Ok(()), Some(&hooks));
                    if timing == 0 {
                        assert_eq!(result.unwrap(), SaveOutcome::Committed);
                        assert_eq!(std::fs::read(&path).unwrap(), expected);
                    } else {
                        assert!(matches!(result, Err(ConfigError::SnapshotMismatch)));
                        assert_eq!(std::fs::metadata(&path).unwrap().ino(), old);
                        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
                    }
                    assert!(temps(home.path()).is_empty());
                }
            }
        }
    }

    #[test]
    fn no_clobber_fallback_only_for_missing_kernel_capabilities() {
        for (code, fallback) in [
            (libc::ENOSYS, true),
            (libc::EINVAL, true),
            (libc::EOPNOTSUPP, true),
            (libc::EEXIST, false),
            (libc::EACCES, false),
            (libc::EIO, false),
            (libc::ESTALE, false),
        ] {
            let home = TempDir::new().unwrap();
            let prepared = add(home.path());
            let expected = prepared.bytes.clone();
            let path = home.path().join(".ssh/config");
            let hooks = TestHooks {
                rename_errno: Some(code),
                ..Default::default()
            };
            let result = save_with_hooks(prepared, || Ok(()), Some(&hooks));
            if fallback {
                assert_eq!(result.unwrap(), SaveOutcome::Committed);
                assert_eq!(std::fs::read(path).unwrap(), expected);
            } else {
                assert!(matches!(result, Err(ConfigError::Indeterminate { .. })));
                assert!(!path.try_exists().unwrap());
            }
            assert!(temps(home.path()).is_empty());
        }
        for code in [libc::ENOSYS, libc::EINVAL, libc::EOPNOTSUPP] {
            assert!(matches!(
                classify_rename_failure(io::Error::from_raw_os_error(code)),
                Ok(RenameNoReplace::CapabilityUnavailable)
            ));
        }
        for code in [libc::EEXIST, libc::EACCES, libc::EIO, libc::ESTALE] {
            assert_eq!(
                classify_rename_failure(io::Error::from_raw_os_error(code))
                    .err()
                    .unwrap()
                    .raw_os_error(),
                Some(code)
            );
        }
        let home = TempDir::new().unwrap();
        let path = home.path().join(".ssh/config");
        let competitor = path.clone();
        let hooks = TestHooks {
            rename_errno: Some(libc::ENOSYS),
            before_publish: Some(Box::new(move || {
                std::fs::write(&competitor, b"competitor").unwrap()
            })),
            ..Default::default()
        };
        assert!(save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"competitor");
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn cleanup_never_retries_an_unlinked_name_after_uncertain_publication() {
        let home = TempDir::new().unwrap();
        let name = Arc::new(Mutex::new(std::path::PathBuf::new()));
        let (before, after) = (name.clone(), name.clone());
        let hooks = TestHooks {
            publication_failure: Some(PublicationFailure::Unchanged),
            before_stage_cleanup: Some(Box::new(move |path| {
                *before.lock().unwrap() = path.to_owned()
            })),
            after_stage_unlink: Some(Box::new(move || {
                std::fs::write(&*after.lock().unwrap(), b"new occupant").unwrap()
            })),
            ..Default::default()
        };
        assert!(matches!(
            save_with_hooks(add(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::Indeterminate { .. })
        ));
        assert_eq!(
            std::fs::read(&*name.lock().unwrap()).unwrap(),
            b"new occupant"
        );
    }

    #[test]
    fn failed_metadata_change_preserves_the_original() {
        let home = TempDir::new().unwrap();
        let original = b"Host dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        let path = home.path().join(".ssh/config");
        let old = std::fs::metadata(&path).unwrap().ino();
        let hooks = TestHooks {
            metadata_failure: true,
            ..Default::default()
        };
        assert!(matches!(
            save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
            Err(ConfigError::CannotPreserveMetadata)
        ));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), old);
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(temps(home.path()).is_empty());
    }

    #[test]
    fn privacy_and_durability_failures_preserve_cleanup_details() {
        let report = CleanupReport::leftover(io::Error::other("private marker"));
        assert!(!format!("{report:?}").contains("private marker"));
        for privacy in [true, false] {
            let home = TempDir::new().unwrap();
            let hooks = TestHooks {
                stage_privacy_failure: privacy,
                short_write: !privacy,
                cleanup_lookup_failure: true,
                ..Default::default()
            };
            let result = save_with_hooks(add(home.path()), || Ok(()), Some(&hooks));
            assert!(matches!(result, Err(ConfigError::StagingCleanup { .. })));
            assert_eq!(temps(home.path()).len(), 1);
            assert!(!home.path().join(".ssh/config").exists());
        }
        for home_failure in [true, false] {
            let home = TempDir::new().unwrap();
            let prepared = add(home.path());
            let expected = prepared.bytes.clone();
            let hooks = TestHooks {
                rename_errno: Some(libc::ENOSYS),
                cleanup_unlink_failure: true,
                home_fsync_failure: home_failure,
                directory_fsync_failure: !home_failure,
                ..Default::default()
            };
            let Ok(SaveOutcome::CommittedWithWarning(warning)) =
                save_with_hooks(prepared, || Ok(()), Some(&hooks))
            else {
                panic!("lost publication status")
            };
            assert!(warning.to_string().contains("fsync"));
            assert!(warning.to_string().contains("cleanup"));
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn metadata_seam_detects_owner_group_and_device_changes() {
        for change in [
            MetadataChange::Owner,
            MetadataChange::Group,
            MetadataChange::Device,
        ] {
            let home = TempDir::new().unwrap();
            let original = b"Host dev\n    User old\n";
            write_config(home.path(), original, 0o600);
            let hooks = TestHooks {
                metadata_change: Some(change),
                ..TestHooks::default()
            };
            assert!(matches!(
                save_with_hooks(update(home.path()), || Ok(()), Some(&hooks)),
                Err(ConfigError::SnapshotMismatch)
            ));
            assert_eq!(
                std::fs::read(home.path().join(".ssh/config")).unwrap(),
                original
            );
        }
    }

    #[test]
    fn admission_reads_a_profile_dependency_changed_at_the_hook() {
        let home = TempDir::new().unwrap();
        let original = b"Host dev\n    User old\n";
        write_config(home.path(), original, 0o600);
        let profiles = home.path().join("profiles.toml");
        std::fs::write(&profiles, b"safe").unwrap();
        let changed = profiles.clone();
        let hooks = TestHooks {
            before_compare: Some(Box::new(move || {
                std::fs::write(&changed, b"uses dev").unwrap()
            })),
            ..TestHooks::default()
        };
        let admission_path = profiles.clone();
        let result = save_with_hooks(
            update(home.path()),
            move || {
                if std::fs::read(&admission_path).unwrap() == b"uses dev" {
                    Err(ConfigError::ProfileGuard)
                } else {
                    Ok(())
                }
            },
            Some(&hooks),
        );
        assert!(matches!(result, Err(ConfigError::ProfileGuard)));
        assert_eq!(
            std::fs::read(home.path().join(".ssh/config")).unwrap(),
            original
        );
    }

    #[test]
    fn debug_redacts_every_public_content_bearing_model() {
        let home = TempDir::new().unwrap();
        let marker = "SSH_SECRET_MARKER";
        write_config(
            home.path(),
            format!("Include {marker}.conf\nHost {marker}\n    User {marker}\n").as_bytes(),
            0o600,
        );
        std::fs::write(
            home.path().join(format!(".ssh/{marker}.conf")),
            format!("Host scope-{marker}\n    Include transitive.conf\n"),
        )
        .unwrap();
        std::fs::write(
            home.path().join(".ssh/transitive.conf"),
            format!("Host included\n    Password {marker}\n"),
        )
        .unwrap();
        let inv = inventory(home.path());
        let entry = inv
            .entries
            .iter()
            .find(|entry| entry.aliases == [marker])
            .unwrap();
        let draft = draft_for_entry(&inv, entry.id).unwrap();
        let prepared = prepare_change(
            &inv.main,
            &inv,
            Mutation::Update {
                id: entry.id,
                draft: draft.clone(),
            },
        )
        .unwrap();
        let marker_bytes = marker
            .as_bytes()
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let directive = &inv.document.directives[0];
        let block = &inv.document.blocks[0];
        let line = &inv.document.lines[0];
        let free = crate::ssh_config::FreeOption {
            id: None,
            keyword: marker.into(),
            value: marker.into(),
        };
        let diagnostic = crate::ssh_config::Diagnostic {
            path: PathBuf::from(marker),
            line: Some(1),
            kind: crate::ssh_config::DiagnosticKind::DynamicInclude,
            detail: marker.into(),
        };
        let alias_error =
            prepare_change(&inv.main, &inv, Mutation::Add(EntryDraft::new(marker))).unwrap_err();
        let profiles_error = save_with_hooks(
            prepared.clone(),
            || {
                Err(ConfigError::ProfilesUsingAlias {
                    alias: marker.into(),
                    profiles: format!("profile-{marker}"),
                })
            },
            None,
        )
        .unwrap_err();
        let errors = [
            alias_error,
            profiles_error,
            ConfigError::Read {
                path: PathBuf::from(marker),
                source: io::Error::other(marker),
            },
            ConfigError::Save {
                path: PathBuf::from(marker),
                source: io::Error::other(marker),
            },
            ConfigError::Indeterminate {
                path: PathBuf::from(marker),
                cleanup: CleanupReport::leftover(io::Error::other(marker)),
            },
            ConfigError::StagingCleanup {
                path: PathBuf::from(marker),
                cleanup: CleanupReport::leftover(io::Error::other(marker)),
                original: Box::new(ConfigError::ProfilesUsingAlias {
                    alias: marker.into(),
                    profiles: marker.into(),
                }),
            },
            ConfigError::CreatedDirectoryChanged {
                path: PathBuf::from(marker),
            },
        ];
        let mut values = vec![
            format!("{inv:?}"),
            format!("{diagnostic:?}"),
            format!("{:?}", inv.main),
            format!("{:?}", inv.document),
            format!("{line:?}"),
            format!("{directive:?}"),
            format!("{block:?}"),
            format!("{entry:?}"),
            format!("{:?}", inv.entries),
            format!("{:?}", entry.provenance),
            format!("{draft:?}"),
            format!("{free:?}"),
            format!("{:?}", Mutation::Add(draft)),
            format!("{prepared:?}"),
        ];
        values.extend(errors.iter().map(|error| format!("{error:?}")));
        for value in values {
            assert!(!value.contains(marker), "Debug leaked marker: {value}");
            assert!(
                !value.contains(&marker_bytes),
                "Debug leaked decimal bytes: {value}"
            );
        }
    }

    #[test]
    fn hard_links_read_only_files_and_unsafe_parents_are_refused_without_modification() {
        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let prepared = update(home.path());
        std::fs::hard_link(
            home.path().join(".ssh/config"),
            home.path().join(".ssh/other"),
        )
        .unwrap();
        assert!(save_with_hooks(prepared, || Ok(()), None).is_err());

        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o400);
        assert!(save_with_hooks(update(home.path()), || Ok(()), None).is_err());

        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let prepared = update(home.path());
        std::fs::set_permissions(
            home.path().join(".ssh"),
            std::fs::Permissions::from_mode(0o707),
        )
        .unwrap();
        assert!(save_with_hooks(prepared, || Ok(()), None).is_err());

        let home = TempDir::new().unwrap();
        write_config(home.path(), b"Host dev\n    User old\n", 0o600);
        let prepared = update(home.path());
        std::fs::rename(home.path().join(".ssh"), home.path().join("real-ssh")).unwrap();
        symlink("real-ssh", home.path().join(".ssh")).unwrap();
        assert!(save_with_hooks(prepared, || Ok(()), None).is_err());
        assert_eq!(
            std::fs::read(home.path().join("real-ssh/config")).unwrap(),
            b"Host dev\n    User old\n"
        );
    }
}
