use super::{
    fnv1a, CheckedCommitBase, CheckedCommitError, EndpointPlatform, EntryKind, ScopedDirEntry,
    ScopedEntryErrorKind, ScopedFileVersion, ScopedFsError, ScopedList, ScopedListItem,
    ScopedMetadata, ScopedPath, ScopedRead,
};
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

mod sys {
    use std::ffi::c_int;

    // Flag and errno values differ by OS and by CPU architecture (for example O_NOFOLLOW and
    // O_DIRECTORY on aarch64 Linux), so they come from libc rather than being written here.
    pub use libc::{
        AT_FDCWD, ELOOP, ENOTDIR, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_RDWR,
    };
    #[cfg(target_os = "linux")]
    pub const CAPABILITY_OPEN: c_int = libc::O_PATH;
    #[cfg(not(target_os = "linux"))]
    pub const CAPABILITY_OPEN: c_int = libc::O_RDONLY | libc::O_NONBLOCK;

    // Use the target ABI, particularly the variadic mode argument to
    // openat on Apple Silicon and the platform-specific mode_t for mkdirat.
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    pub use libc::linkat;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub use libc::renameatx_np;
    pub use libc::{geteuid, mkdirat, openat, renameat, unlinkat};
}

/// A directory capability pinned by an open descriptor. Every descendant is opened relative to a
/// chain of pinned descriptors; replacing a parent pathname cannot redirect an operation.
pub struct ScopedRoot {
    root: File,
}

fn staging_name_conflicts(candidate: &str, destination: &str) -> bool {
    candidate.eq_ignore_ascii_case(destination)
}

impl ScopedRoot {
    pub fn open(path: &Path) -> Result<Self, ScopedFsError> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| ScopedFsError::io(path.display().to_string(), error))?
                .join(path)
        };
        let slash = CString::new("/").expect("literal");
        let fd = unsafe {
            sys::openat(
                sys::AT_FDCWD,
                slash.as_ptr(),
                sys::CAPABILITY_OPEN | sys::O_DIRECTORY | sys::O_NOFOLLOW | sys::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(map_open_error(
                absolute.display().to_string(),
                io::Error::last_os_error(),
            ));
        }
        let mut current = unsafe { File::from_raw_fd(fd) };
        for component in absolute.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => {
                    let name = name.to_str().ok_or_else(|| {
                        ScopedFsError::io(
                            absolute.display().to_string(),
                            invalid_input("root path is not valid UTF-8"),
                        )
                    })?;
                    current = open_component(current.as_raw_fd(), name, true)
                        .map_err(|error| map_open_error(absolute.display().to_string(), error))?;
                }
                Component::ParentDir | Component::Prefix(_) => {
                    return Err(ScopedFsError::io(
                        absolute.display().to_string(),
                        invalid_input("root path contains an unresolved component"),
                    ));
                }
            }
        }
        Ok(Self { root: current })
    }

    /// Returns the leaf spelling stored by the filesystem for an existing lookup path.
    pub fn existing_name(&self, path: &ScopedPath) -> Result<String, ScopedFsError> {
        self.existing_name_interruptible(path, &|| false)
    }

    pub fn existing_name_interruptible(
        &self,
        path: &ScopedPath,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, ScopedFsError> {
        if cancelled() {
            return Err(ScopedFsError::io(
                path.to_string(),
                io::Error::new(io::ErrorKind::Interrupted, "name recovery cancelled"),
            ));
        }
        let requested = path.file_name().ok_or_else(|| {
            ScopedFsError::io(path.to_string(), invalid_input("root has no leaf name"))
        })?;
        let parent = self.open_parent(path)?;
        open_component(parent.as_raw_fd(), requested, false)
            .map_err(|error| map_open_error(path.to_string(), error))?;
        Ok(requested.to_owned())
    }

    pub fn metadata(&self, path: &ScopedPath) -> Result<ScopedMetadata, ScopedFsError> {
        let metadata = self.metadata_no_follow(path)?;
        match metadata.kind {
            EntryKind::Link => Err(ScopedFsError::Link {
                path: path.to_string(),
            }),
            EntryKind::Other => Err(ScopedFsError::Special {
                path: path.to_string(),
            }),
            _ => Ok(metadata),
        }
    }

    pub fn metadata_no_follow(&self, path: &ScopedPath) -> Result<ScopedMetadata, ScopedFsError> {
        if path.is_root() {
            return metadata_value(
                &self
                    .root
                    .metadata()
                    .map_err(|error| ScopedFsError::io(path.to_string(), error))?,
            );
        }
        let parent = self.open_parent(path)?;
        let name = path.file_name().expect("non-root path");
        let metadata =
            std::fs::symlink_metadata(Path::new(&descriptor_path(parent.as_raw_fd())).join(name))
                .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
        metadata_value(&metadata)
    }

    pub fn list_detailed(
        &self,
        path: &ScopedPath,
        max_entries: usize,
    ) -> Result<ScopedList, ScopedFsError> {
        self.list_detailed_interruptible(path, max_entries, &|| false)
    }

    pub fn list_detailed_interruptible(
        &self,
        path: &ScopedPath,
        max_entries: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<ScopedList, ScopedFsError> {
        let directory = self.open_capability(path)?;
        if metadata_for(&directory, path)?.kind != EntryKind::Directory {
            return Err(ScopedFsError::Special {
                path: path.to_string(),
            });
        }
        let mut items = Vec::new();
        let proc_path = descriptor_path(directory.as_raw_fd());
        let mut entries = std::fs::read_dir(&proc_path)
            .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
        let mut examined = 0usize;
        while examined < max_entries {
            if cancelled() {
                return Ok(ScopedList {
                    items,
                    complete: false,
                });
            }
            let Some(entry) = entries.next() else { break };
            examined += 1;
            match entry {
                Err(error) => items.push(ScopedListItem::Error {
                    name: None,
                    kind: entry_error_kind(&error),
                    message: error.to_string(),
                }),
                Ok(entry) => {
                    let os_name = entry.file_name();
                    let Some(name) = os_name.to_str().map(str::to_owned) else {
                        items.push(ScopedListItem::Error {
                            name: Some(os_name.to_string_lossy().into_owned()),
                            kind: ScopedEntryErrorKind::InvalidName,
                            message: "the entry name is not valid UTF-8".into(),
                        });
                        continue;
                    };
                    let child = match path.join_name(
                        &os_name,
                        EndpointPlatform::Unix,
                        ScopedPath::DEFAULT_MAX_BYTES,
                    ) {
                        Ok(child) => child,
                        Err(error) => {
                            items.push(ScopedListItem::Error {
                                name: Some(name),
                                kind: ScopedEntryErrorKind::InvalidName,
                                message: error.to_string(),
                            });
                            continue;
                        }
                    };
                    match std::fs::symlink_metadata(entry.path()) {
                        Ok(metadata) => match metadata_value(&metadata) {
                            Ok(metadata) => {
                                items.push(ScopedListItem::Entry(ScopedDirEntry { name, metadata }))
                            }
                            Err(error) => items.push(ScopedListItem::Error {
                                name: Some(name),
                                kind: ScopedEntryErrorKind::Io,
                                message: error.to_string(),
                            }),
                        },
                        Err(error) => items.push(ScopedListItem::Error {
                            name: Some(child.file_name().expect("child name").to_owned()),
                            kind: entry_error_kind(&error),
                            message: error.to_string(),
                        }),
                    }
                }
            }
        }
        let complete = entries.next().is_none();
        items.sort_by(|a, b| list_name(a).as_bytes().cmp(list_name(b).as_bytes()));
        Ok(ScopedList { items, complete })
    }

    pub fn list(
        &self,
        path: &ScopedPath,
        max_entries: usize,
    ) -> Result<Vec<ScopedDirEntry>, ScopedFsError> {
        let listed = self.list_detailed(path, max_entries)?;
        if !listed.complete {
            return Err(ScopedFsError::io(
                path.to_string(),
                invalid_input("directory entry limit exceeded"),
            ));
        }
        listed
            .items
            .into_iter()
            .map(|item| match item {
                ScopedListItem::Entry(entry)
                    if matches!(entry.metadata.kind, EntryKind::File | EntryKind::Directory) =>
                {
                    Ok(entry)
                }
                ScopedListItem::Entry(entry) if entry.metadata.kind == EntryKind::Link => {
                    Err(ScopedFsError::Link { path: entry.name })
                }
                ScopedListItem::Entry(entry) => Err(ScopedFsError::Special { path: entry.name }),
                ScopedListItem::Error { message, .. } => Err(ScopedFsError::io(
                    path.to_string(),
                    io::Error::other(message),
                )),
            })
            .collect()
    }

    pub fn read_stable(
        &self,
        path: &ScopedPath,
        limit: usize,
    ) -> Result<ScopedRead, ScopedFsError> {
        self.read_stable_with_after(path, limit, || {})
    }

    fn read_stable_with_after(
        &self,
        path: &ScopedPath,
        limit: usize,
        after_read: impl FnOnce(),
    ) -> Result<ScopedRead, ScopedFsError> {
        self.with_stable_file(path, |file| {
            let read = stable_read(file, path, limit)?;
            after_read();
            Ok(read)
        })
    }

    /// Bounded random access for media. Never instantiate a special file or follow a link.
    pub fn read_block(
        &self,
        path: &ScopedPath,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, [u64; 7]), ScopedFsError> {
        use std::os::unix::fs::{FileExt, MetadataExt};
        self.with_stable_file(path, |file| {
            let error = |e| ScopedFsError::io(path.to_string(), e);
            let meta = file.metadata().map_err(error)?;
            if offset > meta.len() || len > 1024 * 1024 {
                return Err(error(invalid_input("invalid media block")));
            }
            let mut data = vec![0; (meta.len() - offset).min(len as u64) as usize];
            file.read_exact_at(&mut data, offset).map_err(error)?;
            Ok((
                data,
                [
                    meta.len(),
                    meta.dev(),
                    meta.ino(),
                    meta.mtime() as u64,
                    meta.mtime_nsec() as u64,
                    meta.ctime() as u64,
                    meta.ctime_nsec() as u64,
                ],
            ))
        })
    }

    fn with_stable_file<T>(
        &self,
        path: &ScopedPath,
        read: impl FnOnce(&mut File) -> Result<T, ScopedFsError>,
    ) -> Result<T, ScopedFsError> {
        use std::os::unix::fs::MetadataExt as _;
        let capability = self.open_capability(path)?;
        let metadata = metadata_for(&capability, path)?;
        if metadata.kind == EntryKind::Link {
            return Err(ScopedFsError::Link {
                path: path.to_string(),
            });
        }
        if metadata.kind != EntryKind::File {
            return Err(ScopedFsError::Special {
                path: path.to_string(),
            });
        }
        let identity = capability
            .metadata()
            .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
        let mut file = File::open(descriptor_path(capability.as_raw_fd()))
            .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
        let read = read(&mut file)?;
        let current = self.open_capability(path)?;
        let current = current
            .metadata()
            .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
        if identity.dev() != current.dev()
            || identity.ino() != current.ino()
            || identity.len() != current.len()
            || identity.modified().ok() != current.modified().ok()
            || identity.ctime() != current.ctime()
            || identity.ctime_nsec() != current.ctime_nsec()
        {
            return Err(ScopedFsError::io(
                path.to_string(),
                io::Error::new(io::ErrorKind::InvalidData, "file changed while it was read"),
            ));
        }
        Ok(read)
    }

    pub fn read(&self, path: &ScopedPath, limit: usize) -> Result<Vec<u8>, ScopedFsError> {
        Ok(self.read_stable(path, limit)?.bytes)
    }

    pub fn create_dir(&self, path: &ScopedPath) -> Result<bool, ScopedFsError> {
        let name = path.file_name().ok_or_else(|| {
            ScopedFsError::io(path.to_string(), invalid_input("root already exists"))
        })?;
        let parent = self.open_parent(path)?;
        match open_component(parent.as_raw_fd(), name, true) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                mkdir_at(parent.as_raw_fd(), name)
                    .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
                Ok(true)
            }
            Err(error) => Err(map_open_error(path.to_string(), error)),
        }
    }

    pub fn create_dir_all(&self, path: &ScopedPath) -> Result<(), ScopedFsError> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| ScopedFsError::io(".", error))?;
        let mut display = ScopedPath::root();
        for component in path.components() {
            display = display.join_name(
                component.as_ref(),
                EndpointPlatform::Unix,
                ScopedPath::DEFAULT_MAX_BYTES,
            )?;
            match open_component(current.as_raw_fd(), component, true) {
                Ok(next) => current = next,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    mkdir_at(current.as_raw_fd(), component)
                        .map_err(|error| ScopedFsError::io(display.to_string(), error))?;
                    current = open_component(current.as_raw_fd(), component, true)
                        .map_err(|error| map_open_error(display.to_string(), error))?;
                }
                Err(error) => return Err(map_open_error(display.to_string(), error)),
            }
        }
        Ok(())
    }

    /// Creates a uniquely named regular file beside `destination`. Dropping it before `keep`
    /// removes the name relative to the still-pinned parent directory.
    pub fn open_sibling_staging(
        &self,
        destination: &ScopedPath,
    ) -> Result<StagingFile, ScopedFsError> {
        let destination_name = destination.file_name().ok_or_else(|| {
            ScopedFsError::io(
                destination.to_string(),
                invalid_input("root has no sibling"),
            )
        })?;
        let parent = self.open_parent(destination)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..128 {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let directory_name = format!(".rt-{:x}-{serial:x}", std::process::id());
            // The private staging directory must never occupy the requested destination name.
            // The generated name is ASCII, so ASCII folding covers every case variant of it on
            // case-insensitive destinations; non-ASCII destination names cannot be equal.
            if staging_name_conflicts(&directory_name, destination_name) {
                continue;
            }
            match mkdir_private_at(parent.as_raw_fd(), &directory_name) {
                Ok(()) => {
                    let staging_parent = open_component(parent.as_raw_fd(), &directory_name, true)
                        .map_err(|error| map_open_error(destination.to_string(), error))?;
                    let directory_identity = match verify_private_directory(
                        parent.as_raw_fd(),
                        &directory_name,
                        &staging_parent,
                    ) {
                        Ok(identity) => identity,
                        Err(error) => {
                            remove_directory_if_same_as_file(
                                parent.as_raw_fd(),
                                &directory_name,
                                &staging_parent,
                            );
                            return Err(ScopedFsError::io(destination.to_string(), error));
                        }
                    };
                    let name = "f".to_owned();
                    let file = create_file_at(staging_parent.as_raw_fd(), &name)
                        .map_err(|error| ScopedFsError::io(destination.to_string(), error))?;
                    return Ok(StagingFile {
                        file,
                        staging_parent,
                        destination_parent: parent,
                        directory_name,
                        directory_identity,
                        name,
                        destination: destination_name.to_owned(),
                        keep: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(ScopedFsError::io(destination.to_string(), error)),
            }
        }
        Err(ScopedFsError::io(
            destination.to_string(),
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate staging name",
            ),
        ))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn move_entry(
        &self,
        name: &str,
        into: &Self,
        new_name: &str,
    ) -> Result<(), ScopedFsError> {
        commit_at(
            self.root.as_raw_fd(),
            name,
            into.root.as_raw_fd(),
            new_name,
            false,
        )
        .map_err(|error| ScopedFsError::io(new_name, error))
    }

    fn open_parent(&self, path: &ScopedPath) -> Result<File, ScopedFsError> {
        let count = path.components().len();
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| ScopedFsError::io(".", error))?;
        for component in path.components().take(count.saturating_sub(1)) {
            current = open_component(current.as_raw_fd(), component, true)
                .map_err(|error| map_open_error(path.to_string(), error))?;
        }
        Ok(current)
    }

    fn open_capability(&self, path: &ScopedPath) -> Result<File, ScopedFsError> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| ScopedFsError::io(".", error))?;
        for component in path.components() {
            current = open_component(current.as_raw_fd(), component, false)
                .map_err(|error| map_open_error(path.to_string(), error))?;
        }
        Ok(current)
    }
}

pub struct StagingFile {
    file: File,
    staging_parent: File,
    destination_parent: File,
    directory_name: String,
    directory_identity: DirectoryIdentity,
    name: String,
    destination: String,
    keep: bool,
}

impl StagingFile {
    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn keep(mut self) -> File {
        self.keep = true;
        self.file.try_clone().expect("staging file clone")
    }

    /// Atomically publishes the staging file only if the destination does not exist.
    pub fn commit_no_replace(mut self) -> Result<(), ScopedFsError> {
        self.verify_candidate_entry()?;
        commit_at(
            self.staging_parent.as_raw_fd(),
            &self.name,
            self.destination_parent.as_raw_fd(),
            &self.destination,
            false,
        )
        .map_err(|error| ScopedFsError::io(&self.destination, error))?;
        self.cleanup_staging();
        self.keep = true;
        Ok(())
    }

    /// Atomically replaces the destination with the staging file.
    pub fn commit_replace(mut self) -> Result<(), ScopedFsError> {
        self.verify_candidate_entry()?;
        commit_at(
            self.staging_parent.as_raw_fd(),
            &self.name,
            self.destination_parent.as_raw_fd(),
            &self.destination,
            true,
        )
        .map_err(|error| ScopedFsError::io(&self.destination, error))?;
        self.cleanup_staging();
        self.keep = true;
        Ok(())
    }

    /// Checks the destination through the pinned parent and publishes this sibling staging file.
    /// A conflicting destination containing exactly the candidate bytes is reconciled as a lost
    /// acknowledgement without replacing it again.
    pub fn commit_checked(
        self,
        base: CheckedCommitBase,
        limit: usize,
    ) -> Result<ScopedFileVersion, CheckedCommitError> {
        self.commit_checked_admitted(base, limit, || Some(()))
    }

    /// Checks mutable publication admission after the destination/version check and immediately
    /// before the atomic no-replace or replace operation.
    pub fn commit_checked_admitted<G>(
        mut self,
        base: CheckedCommitBase,
        limit: usize,
        admit: impl FnOnce() -> Option<G>,
    ) -> Result<ScopedFileVersion, CheckedCommitError> {
        self.file
            .sync_all()
            .map_err(|error| ScopedFsError::io(&self.name, error))?;
        let candidate = stable_read(
            &mut self.file,
            &ScopedPath::from_names([self.name.as_str()], EndpointPlatform::Unix, usize::MAX)
                .map_err(ScopedFsError::from)?,
            limit,
        )?;
        let mut current_permissions = None;
        let current = match open_component(
            self.destination_parent.as_raw_fd(),
            &self.destination,
            false,
        ) {
            Ok(file) => {
                let metadata = file
                    .metadata()
                    .map_err(|error| ScopedFsError::io(&self.destination, error))?;
                if !metadata.is_file() {
                    return Err(ScopedFsError::Special {
                        path: self.destination.clone(),
                    }
                    .into());
                }
                current_permissions = Some(metadata.permissions());
                let mut readable = File::open(descriptor_path(file.as_raw_fd()))
                    .map_err(|error| ScopedFsError::io(&self.destination, error))?;
                Some(stable_read(
                    &mut readable,
                    &ScopedPath::from_names(
                        [self.destination.as_str()],
                        EndpointPlatform::Unix,
                        usize::MAX,
                    )
                    .map_err(ScopedFsError::from)?,
                    limit,
                )?)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(map_open_error(self.destination.clone(), error).into()),
        };
        let matches_base = match (base, current.as_ref()) {
            (CheckedCommitBase::Any, _) | (CheckedCommitBase::New, None) => true,
            (CheckedCommitBase::New, Some(_)) | (CheckedCommitBase::Version(_), None) => false,
            (CheckedCommitBase::Version(expected), Some(current)) => expected == current.version,
        };
        if !matches_base {
            if !matches!(base, CheckedCommitBase::New)
                && current
                    .as_ref()
                    .is_some_and(|current| current.bytes == candidate.bytes)
            {
                return Ok(current.expect("checked Some").version);
            }
            return Err(CheckedCommitError::Conflict);
        }
        let replace = current.is_some();
        if let Some(permissions) = current_permissions {
            self.file
                .set_permissions(permissions)
                .map_err(|error| ScopedFsError::io(&self.name, error))?;
        }
        self.verify_candidate_entry()?;
        let admission = admit().ok_or(CheckedCommitError::AdmissionDenied)?;
        if let Err(error) = commit_at(
            self.staging_parent.as_raw_fd(),
            &self.name,
            self.destination_parent.as_raw_fd(),
            &self.destination,
            replace,
        ) {
            if error.kind() == io::ErrorKind::AlreadyExists {
                return Err(CheckedCommitError::Conflict);
            }
            return Err(ScopedFsError::io(&self.destination, error).into());
        }
        drop(admission);
        self.cleanup_staging();
        self.keep = true;
        // Publication succeeded. Returning the already verified candidate version avoids turning
        // a later reopen/share/disappearance failure into the false claim that nothing was written.
        Ok(candidate.version)
    }

    fn verify_candidate_entry(&self) -> Result<(), ScopedFsError> {
        use std::os::unix::fs::MetadataExt as _;

        let held = self
            .file
            .metadata()
            .map_err(|error| ScopedFsError::io(&self.name, error))?;
        let named = open_component(self.staging_parent.as_raw_fd(), &self.name, false)
            .and_then(|file| file.metadata())
            .map_err(|error| ScopedFsError::io(&self.name, error))?;
        if held.dev() != named.dev() || held.ino() != named.ino() {
            return Err(ScopedFsError::io(
                &self.name,
                io::Error::new(io::ErrorKind::InvalidData, "staging candidate was replaced"),
            ));
        }
        Ok(())
    }

    fn cleanup_staging(&self) {
        let _ = unlink_at(self.staging_parent.as_raw_fd(), &self.name);
        if directory_entry_matches(
            self.destination_parent.as_raw_fd(),
            &self.directory_name,
            self.directory_identity,
        ) {
            let _ = remove_dir_at(self.destination_parent.as_raw_fd(), &self.directory_name);
        }
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if !self.keep {
            self.cleanup_staging();
        }
    }
}

#[derive(Clone, Copy)]
struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

fn verify_private_directory(
    parent: RawFd,
    name: &str,
    directory: &File,
) -> io::Result<DirectoryIdentity> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let held = directory.metadata()?;
    if !held.is_dir()
        || held.uid() != unsafe { sys::geteuid() }
        || held.permissions().mode() & 0o777 != 0o700
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "staging directory is not private and owned by this process",
        ));
    }
    let identity = DirectoryIdentity {
        device: held.dev(),
        inode: held.ino(),
    };
    if !directory_entry_matches(parent, name, identity) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staging directory changed while it was acquired",
        ));
    }
    Ok(identity)
}

fn remove_directory_if_same_as_file(parent: RawFd, name: &str, directory: &File) {
    use std::os::unix::fs::MetadataExt as _;

    let Ok(metadata) = directory.metadata() else {
        return;
    };
    let identity = DirectoryIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    if directory_entry_matches(parent, name, identity) {
        let _ = remove_dir_at(parent, name);
    }
}

fn directory_entry_matches(parent: RawFd, name: &str, expected: DirectoryIdentity) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    open_component(parent, name, true)
        .and_then(|file| file.metadata())
        .is_ok_and(|metadata| metadata.dev() == expected.device && metadata.ino() == expected.inode)
}

fn metadata_for(file: &File, path: &ScopedPath) -> Result<ScopedMetadata, ScopedFsError> {
    let metadata = file
        .metadata()
        .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
    metadata_value(&metadata)
}

fn metadata_value(metadata: &std::fs::Metadata) -> Result<ScopedMetadata, ScopedFsError> {
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Link
    } else if file_type.is_file() {
        EntryKind::File
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    };
    Ok(ScopedMetadata {
        kind,
        len: metadata.len(),
        modified: modified(metadata),
    })
}

fn modified(metadata: &std::fs::Metadata) -> Option<u32> {
    let seconds = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    u32::try_from(seconds).ok()
}

fn stable_read(
    file: &mut File,
    path: &ScopedPath,
    limit: usize,
) -> Result<ScopedRead, ScopedFsError> {
    use std::os::unix::fs::MetadataExt as _;
    let before = file
        .metadata()
        .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
    let metadata = metadata_value(&before)?;
    if metadata.kind != EntryKind::File {
        return Err(match metadata.kind {
            EntryKind::Link => ScopedFsError::Link {
                path: path.to_string(),
            },
            _ => ScopedFsError::Special {
                path: path.to_string(),
            },
        });
    }
    if metadata.len > limit as u64 {
        return Err(ScopedFsError::ReadLimit { limit });
    }
    // A staged file and any descriptor duplicated from it can share an
    // offset at EOF. A version must cover the entire file on every platform.
    file.rewind()
        .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
    let bytes = read_bounded(file, limit)?;
    let after = file
        .metadata()
        .map_err(|error| ScopedFsError::io(path.to_string(), error))?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || after.len() != bytes.len() as u64
    {
        return Err(ScopedFsError::io(
            path.to_string(),
            io::Error::new(io::ErrorKind::InvalidData, "file changed while it was read"),
        ));
    }
    Ok(ScopedRead {
        version: ScopedFileVersion {
            size: bytes.len() as u64,
            modified: modified(&after),
            hash: fnv1a(&bytes),
        },
        bytes,
    })
}

fn list_name(item: &ScopedListItem) -> &str {
    match item {
        ScopedListItem::Entry(entry) => &entry.name,
        ScopedListItem::Error { name, .. } => name.as_deref().unwrap_or(""),
    }
}

fn entry_error_kind(error: &io::Error) -> ScopedEntryErrorKind {
    match error.kind() {
        io::ErrorKind::PermissionDenied => ScopedEntryErrorKind::PermissionDenied,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
            ScopedEntryErrorKind::InvalidName
        }
        _ => ScopedEntryErrorKind::Io,
    }
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>, ScopedFsError> {
    let mut bytes = Vec::with_capacity(limit.min(64 * 1024));
    let mut limited = reader.take(limit as u64 + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| ScopedFsError::io("read", error))?;
    if bytes.len() > limit {
        return Err(ScopedFsError::ReadLimit { limit });
    }
    Ok(bytes)
}

fn open_component(parent: RawFd, component: &str, directory: bool) -> io::Result<File> {
    let name = CString::new(component).map_err(|_| invalid_input("NUL in component"))?;
    let mut flags = sys::CAPABILITY_OPEN | sys::O_NOFOLLOW | sys::O_CLOEXEC;
    if directory {
        flags |= sys::O_DIRECTORY;
    }
    let fd = unsafe { sys::openat(parent, name.as_ptr(), flags, 0) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn mkdir_at(parent: RawFd, component: &str) -> io::Result<()> {
    mkdir_at_mode(parent, component, 0o755)
}

fn mkdir_private_at(parent: RawFd, component: &str) -> io::Result<()> {
    mkdir_at_mode(parent, component, 0o700)
}

fn mkdir_at_mode(parent: RawFd, component: &str, mode: libc::mode_t) -> io::Result<()> {
    let name = CString::new(component).map_err(|_| invalid_input("NUL in component"))?;
    if unsafe { sys::mkdirat(parent, name.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn create_file_at(parent: RawFd, component: &str) -> io::Result<File> {
    let name = CString::new(component).map_err(|_| invalid_input("NUL in component"))?;
    let fd = unsafe {
        sys::openat(
            parent,
            name.as_ptr(),
            sys::O_RDWR | sys::O_CREAT | sys::O_EXCL | sys::O_NOFOLLOW | sys::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn unlink_at(parent: RawFd, component: &str) -> io::Result<()> {
    unlink_at_flags(parent, component, 0)
}

fn remove_dir_at(parent: RawFd, component: &str) -> io::Result<()> {
    unlink_at_flags(parent, component, libc::AT_REMOVEDIR)
}

fn unlink_at_flags(parent: RawFd, component: &str, flags: i32) -> io::Result<()> {
    let name = CString::new(component).map_err(|_| invalid_input("NUL in component"))?;
    if unsafe { sys::unlinkat(parent, name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn commit_at(
    source_parent: RawFd,
    source: &str,
    destination_parent: RawFd,
    destination: &str,
    replace: bool,
) -> io::Result<()> {
    let source = CString::new(source).map_err(|_| invalid_input("NUL in staging name"))?;
    let destination =
        CString::new(destination).map_err(|_| invalid_input("NUL in destination name"))?;
    let result = if replace {
        unsafe {
            sys::renameat(
                source_parent,
                source.as_ptr(),
                destination_parent,
                destination.as_ptr(),
            )
        }
    } else {
        #[cfg(target_os = "linux")]
        {
            unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    libc::RENAME_NOREPLACE,
                ) as i32
            }
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            unsafe {
                sys::renameatx_np(
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    4,
                )
            }
        }
        #[cfg(any(
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            let linked = unsafe {
                sys::linkat(
                    source_parent,
                    source.as_ptr(),
                    destination_parent,
                    destination.as_ptr(),
                    0,
                )
            };
            if linked == 0 {
                // Publication is the success boundary. Cleanup is best-effort and must never be
                // reported as though the destination was not written.
                let _ = unsafe { sys::unlinkat(source_parent, source.as_ptr(), 0) };
                0
            } else {
                linked
            }
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        return Err(io::ErrorKind::Unsupported.into());
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn descriptor_path(fd: RawFd) -> String {
    #[cfg(target_os = "linux")]
    {
        format!("/proc/self/fd/{fd}")
    }
    #[cfg(not(target_os = "linux"))]
    {
        format!("/dev/fd/{fd}")
    }
}

fn map_open_error(path: String, error: io::Error) -> ScopedFsError {
    if matches!(error.raw_os_error(), Some(code) if code == sys::ELOOP || code == sys::ENOTDIR) {
        return ScopedFsError::Link { path };
    }
    ScopedFsError::io(path, error)
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::os::unix::fs::{symlink, FileTypeExt};

    fn rel(names: &[&str]) -> ScopedPath {
        ScopedPath::from_names(names, EndpointPlatform::Unix, 1024).unwrap()
    }

    #[test]
    fn empty_directory_lists_and_nested_file_reads() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("empty")).unwrap();
        std::fs::create_dir(temp.path().join("a")).unwrap();
        std::fs::write(temp.path().join("a/file"), b"hello").unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        assert!(root.list(&rel(&["empty"]), 10).unwrap().is_empty());
        assert_eq!(root.read(&rel(&["a", "file"]), 5).unwrap(), b"hello");
    }

    #[test]
    fn parent_and_leaf_links_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("real")).unwrap();
        std::fs::write(temp.path().join("real/file"), b"secret").unwrap();
        symlink("real", temp.path().join("parent-link")).unwrap();
        symlink("real/file", temp.path().join("leaf-link")).unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        assert!(root.read(&rel(&["parent-link", "file"]), 100).is_err());
        assert!(matches!(
            root.read(&rel(&["leaf-link"]), 100),
            Err(ScopedFsError::Link { .. })
        ));
    }

    #[test]
    fn special_files_are_rejected_without_opening_them_for_io() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(std::fs::symlink_metadata(&fifo)
            .unwrap()
            .file_type()
            .is_fifo());
        let root = ScopedRoot::open(temp.path()).unwrap();
        assert!(matches!(
            root.metadata(&rel(&["pipe"])),
            Err(ScopedFsError::Special { .. })
        ));
    }

    #[test]
    fn replacing_parent_cannot_redirect_open_outside_root() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("parent")).unwrap();
        std::fs::write(temp.path().join("parent/file"), b"inside").unwrap();
        std::fs::write(outside.path().join("file"), b"outside").unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        std::fs::rename(temp.path().join("parent"), temp.path().join("old")).unwrap();
        symlink(outside.path(), temp.path().join("parent")).unwrap();
        assert!(root.read(&rel(&["parent", "file"]), 100).is_err());
        assert_eq!(root.read(&rel(&["old", "file"]), 100).unwrap(), b"inside");
    }

    #[test]
    fn bounded_reader_detects_growth_past_cap() {
        let mut reader = Cursor::new(b"123456".to_vec());
        assert!(matches!(
            read_bounded(&mut reader, 5),
            Err(ScopedFsError::ReadLimit { limit: 5 })
        ));
    }

    #[test]
    fn native_creation_modes_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let parent = File::open(temp.path()).unwrap();
        let fd = parent.as_raw_fd();
        mkdir_private_at(fd, "dir").unwrap();
        let dir = std::fs::metadata(temp.path().join("dir")).unwrap();
        assert_eq!(dir.permissions().mode() & 0o777, 0o700);
        let file = create_file_at(fd, "file").unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn mkdir_and_staging_are_anchored_and_cleanup_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        root.create_dir_all(&rel(&["a", "b"])).unwrap();
        let destination = rel(&["a", "b", "file"]);
        let staging_directory;
        {
            let mut staging = root.open_sibling_staging(&destination).unwrap();
            staging.file_mut().write_all(b"candidate").unwrap();
            staging_directory = staging.directory_name.clone();
            assert!(temp
                .path()
                .join("a/b")
                .join(&staging_directory)
                .join(staging.name())
                .exists());
        }
        assert!(!temp.path().join("a/b").join(&staging_directory).exists());
    }

    #[test]
    fn staging_allocator_skips_the_requested_destination_name() {
        assert!(staging_name_conflicts(".rt-ab-1", ".RT-AB-1"));
        assert!(!staging_name_conflicts(".rt-ab-2", ".rt-ab-1"));
    }

    #[test]
    fn maximum_length_destination_uses_short_staging_names() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let name = "x".repeat(255);
        let destination = ScopedPath::from_names(
            [name.as_str()],
            EndpointPlatform::Unix,
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .unwrap();
        let mut staging = root.open_sibling_staging(&destination).unwrap();
        assert!(staging.name().len() < name.len());
        staging.file_mut().write_all(b"ok").unwrap();
        staging.commit_no_replace().unwrap();
        assert_eq!(std::fs::read(temp.path().join(name)).unwrap(), b"ok");
    }

    #[test]
    fn staging_commits_enforce_replace_policy() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["file"]);
        let mut first = root.open_sibling_staging(&destination).unwrap();
        first.file_mut().write_all(b"first").unwrap();
        first.commit_no_replace().unwrap();
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"first");

        let mut rejected = root.open_sibling_staging(&destination).unwrap();
        rejected.file_mut().write_all(b"rejected").unwrap();
        assert!(rejected.commit_no_replace().is_err());
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"first");

        let mut replacement = root.open_sibling_staging(&destination).unwrap();
        replacement.file_mut().write_all(b"replacement").unwrap();
        replacement.commit_replace().unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("file")).unwrap(),
            b"replacement"
        );
    }

    #[test]
    fn detailed_listing_reports_links_special_and_invalid_names_per_entry() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"x").unwrap();
        symlink("file", temp.path().join("link")).unwrap();
        std::os::unix::net::UnixListener::bind(temp.path().join("socket")).unwrap();
        std::fs::write(
            temp.path().join(OsString::from_vec(vec![b'b', 0xff])),
            b"bad",
        )
        .unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let listed = root.list_detailed(&ScopedPath::root(), 10).unwrap();
        assert!(listed.complete);
        assert!(listed.items.iter().any(|item| matches!(
            item,
            ScopedListItem::Entry(entry) if entry.name == "link" && entry.metadata.kind == EntryKind::Link
        )));
        assert!(listed.items.iter().any(|item| matches!(
            item,
            ScopedListItem::Entry(entry) if entry.name == "socket" && entry.metadata.kind == EntryKind::Other
        )));
        assert!(listed.items.iter().any(|item| matches!(
            item,
            ScopedListItem::Error {
                kind: ScopedEntryErrorKind::InvalidName,
                ..
            }
        )));
        assert!(!root.list_detailed(&ScopedPath::root(), 1).unwrap().complete);
    }

    #[test]
    fn existing_name_ignores_unrelated_links_special_and_invalid_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("target"), b"x").unwrap();
        symlink("target", temp.path().join("link")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(temp.path().join("socket")).unwrap();
        std::fs::write(
            temp.path().join(OsString::from_vec(vec![b'x', 0xff])),
            b"bad",
        )
        .unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        assert_eq!(root.existing_name(&rel(&["target"])).unwrap(), "target");
    }

    #[test]
    fn existing_name_prefers_the_requested_hard_link_entry() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"same").unwrap();
        std::fs::hard_link(temp.path().join("a.txt"), temp.path().join("b.txt")).unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        assert_eq!(root.existing_name(&rel(&["b.txt"])).unwrap(), "b.txt");
    }

    #[test]
    fn staged_bytes_are_verified_from_the_start_even_with_a_shared_offset() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(&temp.path().canonicalize().unwrap()).unwrap();
        let path = rel(&["file"]);
        let mut staging = root.open_sibling_staging(&path).unwrap();
        let bytes = "edited 草稿".as_bytes();
        staging.file_mut().write_all(bytes).unwrap();
        // Like /dev/fd/N on macOS, dup shares the writer's offset at EOF.
        let mut duplicate = staging.file_mut().try_clone().unwrap();
        let read = stable_read(&mut duplicate, &path, bytes.len()).unwrap();
        assert_eq!(read.bytes, bytes);
        assert_eq!(
            staging
                .commit_checked(CheckedCommitBase::New, bytes.len())
                .unwrap(),
            read.version
        );
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), bytes);
    }

    #[test]
    fn new_checked_commit_reports_even_an_equal_content_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["file"]);
        let mut staging = root.open_sibling_staging(&destination).unwrap();
        staging.file_mut().write_all(b"same").unwrap();
        std::fs::write(temp.path().join("file"), b"same").unwrap();
        assert!(matches!(
            staging.commit_checked(CheckedCommitBase::New, 100),
            Err(CheckedCommitError::Conflict)
        ));
    }

    #[test]
    fn stable_read_detects_growth_replacement_and_disappearance() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        std::fs::write(&path, b"old").unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let relative = rel(&["file"]);
        let read = root.read_stable(&relative, 3).unwrap();
        assert_eq!(read.bytes, b"old");
        assert_eq!(read.version.hash, fnv1a(b"old"));

        assert!(root
            .read_stable_with_after(&relative, 20, || {
                std::fs::write(&path, b"old plus growth").unwrap();
            })
            .is_err());
        std::fs::write(&path, b"old").unwrap();
        assert!(root
            .read_stable_with_after(&relative, 20, || {
                std::fs::remove_file(&path).unwrap();
            })
            .is_err());
    }

    #[test]
    fn checked_commit_rejects_special_destination_before_content_io() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["special"]);
        let mut staging = root.open_sibling_staging(&destination).unwrap();
        staging.file_mut().write_all(b"candidate").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(temp.path().join("special")).unwrap();
        assert!(matches!(
            staging.commit_checked(CheckedCommitBase::Any, 100),
            Err(CheckedCommitError::Fs(ScopedFsError::Special { .. }))
        ));
    }

    #[test]
    fn candidate_name_substitution_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["file"]);
        let mut staging = root.open_sibling_staging(&destination).unwrap();
        staging.file_mut().write_all(b"intended").unwrap();
        let private = std::fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::remove_file(private.join(staging.name())).unwrap();
        std::fs::write(private.join(staging.name()), b"substitute").unwrap();
        assert!(staging.commit_checked(CheckedCommitBase::New, 100).is_err());
        assert!(!temp.path().join("file").exists());
    }

    #[test]
    fn staging_name_substitution_cannot_change_the_published_file() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["file"]);
        let mut staging = root.open_sibling_staging(&destination).unwrap();
        staging.file_mut().write_all(b"intended").unwrap();

        let private = std::fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let moved = temp.path().join("moved-private-staging");
        std::fs::rename(&private, &moved).unwrap();
        symlink(outside.path(), &private).unwrap();
        std::fs::write(outside.path().join("candidate"), b"substitute").unwrap();

        staging.commit_checked(CheckedCommitBase::New, 100).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("file")).unwrap(),
            b"intended"
        );
        assert_eq!(
            std::fs::read(outside.path().join("candidate")).unwrap(),
            b"substitute"
        );
    }

    #[test]
    fn checked_commit_keeps_the_parent_capability_pinned() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("parent")).unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["parent", "file"]);
        let mut staging = root.open_sibling_staging(&destination).unwrap();
        staging.file_mut().write_all(b"inside").unwrap();
        std::fs::rename(temp.path().join("parent"), temp.path().join("old")).unwrap();
        symlink(outside.path(), temp.path().join("parent")).unwrap();
        staging.commit_checked(CheckedCommitBase::New, 100).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("old/file")).unwrap(),
            b"inside"
        );
        assert!(!outside.path().join("file").exists());
    }

    #[test]
    fn descriptors_are_released_after_repeated_errors() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("a")).unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        // Only descriptors open on this test's own folder: other tests in this binary open and
        // close files in parallel, which would change a count of every descriptor.
        let canonical = temp.path().canonicalize().unwrap();
        let ours = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
                .filter(|target| target.starts_with(&canonical))
                .count()
        };
        let before = ours();
        assert!(before >= 1, "the scoped root itself is not open");
        for _ in 0..100 {
            assert!(root.read(&rel(&["a", "missing"]), 10).is_err());
        }
        let after = ours();
        assert_eq!(after, before, "descriptor leak in {}", canonical.display());
    }
}
