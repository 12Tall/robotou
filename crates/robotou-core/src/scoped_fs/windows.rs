//! Windows root-handle-relative scoped filesystem primitives.
//!
//! Descendants are opened with `NtCreateFile` relative to a held directory handle. Every opened
//! component uses `FILE_OPEN_REPARSE_POINT` and is rejected if it has a reparse tag.

use super::{
    fnv1a, CheckedCommitBase, CheckedCommitError, EndpointPlatform, EntryKind, ScopedDirEntry,
    ScopedEntryErrorKind, ScopedFileVersion, ScopedFsError, ScopedList, ScopedListItem,
    ScopedMetadata, ScopedPath, ScopedRead,
};
use std::ffi::{c_void, OsStr};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};

type Handle = *mut c_void;
type NtStatus = i32;
const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const FILE_SHARE_ALL: u32 = 0x0000_0007;
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const OPEN_EXISTING: u32 = 3;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
// FILE_INFO_BY_HANDLE_CLASS::FileAttributeTagInfo. This is the Win32
// information-class value, not the native NT FILE_INFORMATION_CLASS value.
const FILE_ATTRIBUTE_TAG_INFO_CLASS: u32 = 9;
const FILE_DIRECTORY_INFORMATION_CLASS: u32 = 1;
const FILE_NAME_INFORMATION_CLASS: u32 = 9;
const FILE_RENAME_INFORMATION_CLASS: u32 = 10;
const FILE_RENAME_INFORMATION_EX_CLASS: u32 = 65;
const STATUS_INVALID_INFO_CLASS: NtStatus = 0xC000_0003u32 as i32;
const STATUS_INVALID_PARAMETER: NtStatus = 0xC000_000Du32 as i32;
const STATUS_NOT_SUPPORTED: NtStatus = 0xC000_00BBu32 as i32;
const FILE_DISPOSITION_INFO_CLASS: u32 = 4;
const FILE_RENAME_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
const STATUS_NO_MORE_FILES: NtStatus = 0x8000_0006u32 as i32;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: Handle,
    object_name: *mut UnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: usize,
    information: usize,
}

#[repr(C)]
struct FileAttributeTagInfo {
    file_attributes: u32,
    reparse_tag: u32,
}

#[repr(C)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time_low: u32,
    creation_time_high: u32,
    last_access_time_low: u32,
    last_access_time_high: u32,
    last_write_time_low: u32,
    last_write_time_high: u32,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[repr(C)]
struct FileDispositionInfo {
    delete_file: i32,
}

#[repr(C)]
struct FileRenameInfo {
    flags: u32,
    root_directory: Handle,
    file_name_length: u32,
    file_name: [u16; 1],
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        creation: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn GetFileInformationByHandle(handle: Handle, info: *mut ByHandleFileInformation) -> i32;
    fn GetFileInformationByHandleEx(
        handle: Handle,
        class: u32,
        info: *mut c_void,
        size: u32,
    ) -> i32;
    fn SetFileInformationByHandle(handle: Handle, class: u32, info: *mut c_void, size: u32) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtCreateFile(
        handle: *mut Handle,
        access: u32,
        attributes: *mut ObjectAttributes,
        status: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share: u32,
        disposition: u32,
        options: u32,
        ea_buffer: *mut c_void,
        ea_length: u32,
    ) -> NtStatus;
    fn NtQueryInformationFile(
        handle: Handle,
        status: *mut IoStatusBlock,
        information: *mut c_void,
        length: u32,
        information_class: u32,
    ) -> NtStatus;
    fn NtQueryDirectoryFile(
        handle: Handle,
        event: Handle,
        apc_routine: *mut c_void,
        apc_context: *mut c_void,
        status: *mut IoStatusBlock,
        information: *mut c_void,
        length: u32,
        information_class: u32,
        return_single_entry: u8,
        file_name: *mut UnicodeString,
        restart_scan: u8,
    ) -> NtStatus;
    fn NtSetInformationFile(
        handle: Handle,
        status: *mut IoStatusBlock,
        information: *mut c_void,
        length: u32,
        information_class: u32,
    ) -> NtStatus;
    fn RtlNtStatusToDosError(status: NtStatus) -> u32;
}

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
        let mut anchor = PathBuf::new();
        let mut names = Vec::new();
        for component in absolute.components() {
            match component {
                Component::Prefix(prefix) => anchor.push(prefix.as_os_str()),
                Component::RootDir => anchor.push(component.as_os_str()),
                Component::CurDir => {}
                Component::Normal(name) => names.push(name.to_owned()),
                Component::ParentDir => {
                    return Err(ScopedFsError::io(
                        absolute.display().to_string(),
                        invalid_data("root path contains an unresolved component"),
                    ));
                }
            }
        }
        let wide = wide_nul(anchor.as_os_str());
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_SHARE_ALL,
                null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(ScopedFsError::io(
                absolute.display().to_string(),
                io::Error::last_os_error(),
            ));
        }
        let mut root = unsafe { File::from_raw_handle(handle as RawHandle) };
        for name in names {
            let name = name.to_str().ok_or_else(|| {
                ScopedFsError::io(
                    absolute.display().to_string(),
                    invalid_data("root path is not valid UTF-16"),
                )
            })?;
            root = open_relative(&root, name, true, FILE_OPEN)?;
        }
        Ok(Self { root })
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
        self.existing_name_interruptible_with_query(path, cancelled, queried_file_name)
    }

    /// Queries the opened target itself, without enumerating its parent. `None` means the
    /// filesystem/provider did not support the direct name query.
    pub fn existing_name_direct_interruptible(
        &self,
        path: &ScopedPath,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<String>, ScopedFsError> {
        let requested = path.file_name().ok_or_else(|| {
            ScopedFsError::io(path.to_string(), invalid_data("root has no leaf name"))
        })?;
        if cancelled() {
            return Err(ScopedFsError::io(
                path.to_string(),
                io::Error::new(io::ErrorKind::Interrupted, "name recovery cancelled"),
            ));
        }
        let parent = self.open_parent(path)?;
        let target_file = open_relative(&parent, requested, false, FILE_OPEN)?;
        Ok(queried_file_name(&target_file))
    }

    fn existing_name_interruptible_with_query(
        &self,
        path: &ScopedPath,
        cancelled: &dyn Fn() -> bool,
        query: impl FnOnce(&File) -> Option<String>,
    ) -> Result<String, ScopedFsError> {
        let requested = path.file_name().ok_or_else(|| {
            ScopedFsError::io(path.to_string(), invalid_data("root has no leaf name"))
        })?;
        if cancelled() {
            return Err(ScopedFsError::io(
                path.to_string(),
                io::Error::new(io::ErrorKind::Interrupted, "name recovery cancelled"),
            ));
        }
        let parent = self.open_parent(path)?;
        let target_file = open_relative(&parent, requested, false, FILE_OPEN)?;
        if let Some(exact) = query(&target_file) {
            return Ok(exact);
        }
        let target = file_information(&target_file, &path.to_string())?;
        let parent_path = ScopedPath::from_names(
            path.components()
                .take(path.components().len().saturating_sub(1)),
            EndpointPlatform::Windows,
            ScopedPath::DEFAULT_MAX_BYTES,
        )?;
        let listed = self.list_detailed_interruptible(&parent_path, 100_000, cancelled)?;
        // A listing stopped by cancellation is incomplete too; report the cancellation rather
        // than falling back to the requested spelling as if recovery had finished.
        if !listed.complete && cancelled() {
            return Err(ScopedFsError::io(
                path.to_string(),
                io::Error::new(io::ErrorKind::Interrupted, "name recovery cancelled"),
            ));
        }
        if !listed.complete
            || listed
                .items
                .iter()
                .any(|item| matches!(item, ScopedListItem::Error { .. }))
        {
            return Ok(requested.to_owned());
        }
        let mut identity_match = None;
        for item in listed.items {
            if cancelled() {
                return Err(ScopedFsError::io(
                    path.to_string(),
                    io::Error::new(io::ErrorKind::Interrupted, "name recovery cancelled"),
                ));
            }
            let ScopedListItem::Entry(entry) = item else {
                return Ok(requested.to_owned());
            };
            if entry.name == requested {
                return Ok(requested.to_owned());
            }
            let candidate = match open_relative(&parent, &entry.name, false, FILE_OPEN)
                .and_then(|file| file_information(&file, &entry.name))
            {
                Ok(candidate) => candidate,
                Err(_) => continue,
            };
            if candidate.volume_serial_number == target.volume_serial_number
                && candidate.file_index_high == target.file_index_high
                && candidate.file_index_low == target.file_index_low
            {
                if identity_match.is_some() {
                    return Ok(requested.to_owned());
                }
                identity_match = Some(entry.name);
            }
        }
        Ok(identity_match.unwrap_or_else(|| requested.to_owned()))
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
            return metadata_value(&self.root, &path.to_string());
        }
        let parent = self.open_parent(path)?;
        let file = open_relative_raw(
            &parent,
            path.file_name().expect("non-root path"),
            false,
            FILE_OPEN,
        )?;
        metadata_value(&file, &path.to_string())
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
        let directory = self.open_capability(path, true)?;
        if metadata_for(&directory, &path.to_string())?.kind != EntryKind::Directory {
            return Err(ScopedFsError::Special {
                path: path.to_string(),
            });
        }
        let mut items = Vec::new();
        let mut restart = 1;
        let mut complete = true;
        let mut examined = 0usize;
        'outer: loop {
            if cancelled() {
                complete = false;
                break;
            }
            let mut buffer = vec![0u8; 64 * 1024];
            let mut iosb = IoStatusBlock {
                status: 0,
                information: 0,
            };
            let status = unsafe {
                NtQueryDirectoryFile(
                    directory.as_raw_handle() as Handle,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    &mut iosb,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    FILE_DIRECTORY_INFORMATION_CLASS,
                    0,
                    null_mut(),
                    restart,
                )
            };
            restart = 0;
            if status == STATUS_NO_MORE_FILES {
                break;
            }
            nt_result(status).map_err(|error| ScopedFsError::io(path.to_string(), error))?;
            let mut offset = 0usize;
            while offset < iosb.information {
                if cancelled() {
                    complete = false;
                    break 'outer;
                }
                let base = unsafe { buffer.as_ptr().add(offset) };
                let next = unsafe { base.cast::<u32>().read_unaligned() } as usize;
                let attributes = unsafe { base.add(56).cast::<u32>().read_unaligned() };
                let length = unsafe { base.add(40).cast::<i64>().read_unaligned() }.max(0) as u64;
                let name_bytes = unsafe { base.add(60).cast::<u32>().read_unaligned() } as usize;
                let name_slice = unsafe {
                    std::slice::from_raw_parts(base.add(64).cast::<u16>(), name_bytes / 2)
                };
                let decoded = String::from_utf16(name_slice);
                let is_dot = matches!(decoded.as_deref(), Ok(".") | Ok(".."));
                if !is_dot {
                    if examined == max_entries {
                        complete = false;
                        break 'outer;
                    }
                    examined += 1;
                }
                match decoded {
                    Err(_) => items.push(ScopedListItem::Error {
                        name: Some(String::from_utf16_lossy(name_slice)),
                        kind: ScopedEntryErrorKind::InvalidName,
                        message: "the entry name is not valid UTF-16".into(),
                    }),
                    Ok(name) if name != "." && name != ".." => {
                        match path.join_name(
                            OsStr::new(&name),
                            EndpointPlatform::Windows,
                            ScopedPath::DEFAULT_MAX_BYTES,
                        ) {
                            Err(error) => items.push(ScopedListItem::Error {
                                name: Some(name),
                                kind: ScopedEntryErrorKind::InvalidName,
                                message: error.to_string(),
                            }),
                            Ok(_) => items.push(ScopedListItem::Entry(ScopedDirEntry {
                                name,
                                metadata: ScopedMetadata {
                                    kind: if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                                        EntryKind::Link
                                    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                                        EntryKind::Directory
                                    } else {
                                        EntryKind::File
                                    },
                                    len: length,
                                    modified: None,
                                },
                            })),
                        }
                    }
                    Ok(_) => {}
                }
                if next == 0 {
                    break;
                }
                offset += next;
            }
        }
        items.sort_by_key(|item| list_name(item).to_lowercase());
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
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "directory entry limit exceeded",
                ),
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
        let mut file = self.open_capability(path, false)?;
        let identity = file_information(&file, &path.to_string())?;
        let read = stable_read(&mut file, &path.to_string(), limit)?;
        after_read();
        let current = self.open_capability(path, false)?;
        let current = file_information(&current, &path.to_string())?;
        if identity.volume_serial_number != current.volume_serial_number
            || identity.file_index_high != current.file_index_high
            || identity.file_index_low != current.file_index_low
            || identity.file_size_high != current.file_size_high
            || identity.file_size_low != current.file_size_low
            || identity.last_write_time_high != current.last_write_time_high
            || identity.last_write_time_low != current.last_write_time_low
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
            ScopedFsError::io(path.to_string(), invalid_data("root already exists"))
        })?;
        let parent = self.open_parent(path)?;
        match open_relative(&parent, name, true, FILE_OPEN) {
            Ok(_) => Ok(false),
            Err(ScopedFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                open_relative(&parent, name, true, FILE_CREATE)?;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    pub fn create_dir_all(&self, path: &ScopedPath) -> Result<(), ScopedFsError> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|e| ScopedFsError::io(".", e))?;
        for component in path.components() {
            current = match open_relative(&current, component, true, FILE_OPEN) {
                Ok(next) => next,
                Err(ScopedFsError::Io { source, .. })
                    if source.kind() == io::ErrorKind::NotFound =>
                {
                    open_relative(&current, component, true, FILE_CREATE)?
                }
                Err(error) => return Err(error),
            };
        }
        Ok(())
    }

    pub fn open_sibling_staging(
        &self,
        destination: &ScopedPath,
    ) -> Result<StagingFile, ScopedFsError> {
        let destination_name = destination.file_name().ok_or_else(|| {
            ScopedFsError::io(destination.to_string(), invalid_data("root has no sibling"))
        })?;
        let parent = self.open_parent(destination)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..128 {
            let name = format!(
                ".rt-{:x}-{:x}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            if staging_name_conflicts(&name, destination_name) {
                continue;
            }
            match open_relative(&parent, &name, false, FILE_CREATE) {
                Ok(file) => {
                    return Ok(StagingFile {
                        file,
                        parent: parent
                            .try_clone()
                            .map_err(|error| ScopedFsError::io(destination.to_string(), error))?,
                        name,
                        destination: destination_name.to_owned(),
                        keep: false,
                    })
                }
                Err(ScopedFsError::Io { source, .. })
                    if source.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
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

    pub(super) fn move_entry(
        &self,
        name: &str,
        into: &Self,
        new_name: &str,
    ) -> Result<(), ScopedFsError> {
        // Open the entry itself, not its target if it is a link.
        let file = open_with_access(&self.root, name, false, FILE_OPEN, DELETE | SYNCHRONIZE)?;
        rename_entry(&file, &into.root, new_name, false)
    }

    fn open_parent(&self, path: &ScopedPath) -> Result<File, ScopedFsError> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|e| ScopedFsError::io(".", e))?;
        for component in path
            .components()
            .take(path.components().len().saturating_sub(1))
        {
            current = open_relative(&current, component, true, FILE_OPEN)?;
        }
        Ok(current)
    }

    fn open_capability(&self, path: &ScopedPath, directory: bool) -> Result<File, ScopedFsError> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|e| ScopedFsError::io(".", e))?;
        let count = path.components().len();
        for (index, component) in path.components().enumerate() {
            current = open_relative(
                &current,
                component,
                directory || index + 1 < count,
                FILE_OPEN,
            )?;
        }
        Ok(current)
    }
}

pub struct StagingFile {
    file: File,
    parent: File,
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
        self.commit(false)?;
        self.keep = true;
        Ok(())
    }

    /// Atomically replaces the destination. Sharing violations remain visible errors.
    pub fn commit_replace(mut self) -> Result<(), ScopedFsError> {
        self.commit(true)?;
        self.keep = true;
        Ok(())
    }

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
            .map_err(|error| ScopedFsError::io(&self.name, op_error("FlushFileBuffers", error)))?;
        let mut candidate_file = self
            .file
            .try_clone()
            .map_err(|error| ScopedFsError::io(&self.name, error))?;
        let candidate = stable_read(&mut candidate_file, &self.name, limit)?;
        let current = match open_relative(&self.parent, &self.destination, false, FILE_OPEN) {
            Ok(mut file) => Some(stable_read(&mut file, &self.destination, limit)?),
            Err(ScopedFsError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                None
            }
            Err(error) => return Err(error.into()),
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
        let admission = admit().ok_or(CheckedCommitError::AdmissionDenied)?;
        if let Err(error) = self.commit(current.is_some()) {
            if matches!(&error, ScopedFsError::Io { source, .. }
                if source.kind() == io::ErrorKind::AlreadyExists)
            {
                return Err(CheckedCommitError::Conflict);
            }
            return Err(error.into());
        }
        drop(admission);
        self.keep = true;
        // The candidate was read and versioned through its held handle before publication.
        Ok(candidate.version)
    }

    fn commit(&mut self, replace: bool) -> Result<(), ScopedFsError> {
        rename_entry(&self.file, &self.parent, &self.destination, replace)
    }
}

fn rename_entry(
    file: &File,
    parent: &File,
    destination: &str,
    replace: bool,
) -> Result<(), ScopedFsError> {
    let name: Vec<u16> = OsStr::new(destination).encode_wide().collect();
    let name_offset = std::mem::offset_of!(FileRenameInfo, file_name);
    // FILE_RENAME_INFORMATION is passed to NtSetInformationFile directly: the native call
    // takes RootDirectory plus a relative name, which the Win32 wrapper does not reliably do.
    let mut buffer = vec![0u8; size_of::<FileRenameInfo>() + name.len() * 2];
    unsafe {
        let info = buffer.as_mut_ptr().cast::<FileRenameInfo>();
        std::ptr::addr_of_mut!((*info).flags).write_unaligned(if replace {
            FILE_RENAME_REPLACE_IF_EXISTS
        } else {
            0
        });
        std::ptr::addr_of_mut!((*info).root_directory)
            .write_unaligned(parent.as_raw_handle() as Handle);
        std::ptr::addr_of_mut!((*info).file_name_length).write_unaligned((name.len() * 2) as u32);
        std::ptr::copy_nonoverlapping(
            name.as_ptr().cast::<u8>(),
            buffer.as_mut_ptr().add(name_offset),
            name.len() * 2,
        );
    }
    let mut rename = |class| {
        let mut iosb = IoStatusBlock {
            status: 0,
            information: 0,
        };
        unsafe {
            NtSetInformationFile(
                file.as_raw_handle() as Handle,
                &mut iosb,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                class,
            )
        }
    };
    let status = rename(FILE_RENAME_INFORMATION_EX_CLASS);
    if status >= 0 {
        return Ok(());
    }
    // Filesystems without the extended class get the classic one; its leading BOOLEAN
    // ReplaceIfExists shares the low byte of the flags written above.
    if !matches!(
        status,
        STATUS_INVALID_INFO_CLASS | STATUS_INVALID_PARAMETER | STATUS_NOT_SUPPORTED
    ) {
        return Err(ScopedFsError::io(
            destination,
            op_error("rename (FileRenameInformationEx)", nt_error(status)),
        ));
    }
    let classic = rename(FILE_RENAME_INFORMATION_CLASS);
    if classic < 0 {
        return Err(ScopedFsError::io(
            destination,
            op_error(
                &format!(
                    "rename (FileRenameInformation; extended class gave {:#x})",
                    status as u32
                ),
                nt_error(classic),
            ),
        ));
    }
    Ok(())
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if !self.keep {
            let mut info = FileDispositionInfo { delete_file: 1 };
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle() as Handle,
                    FILE_DISPOSITION_INFO_CLASS,
                    (&mut info as *mut FileDispositionInfo).cast(),
                    size_of::<FileDispositionInfo>() as u32,
                );
            }
        }
    }
}

fn open_relative(
    parent: &File,
    name: &str,
    directory: bool,
    disposition: u32,
) -> Result<File, ScopedFsError> {
    let file = open_relative_raw(parent, name, directory, disposition)?;
    metadata_for(&file, name)?;
    Ok(file)
}

fn open_relative_raw(
    parent: &File,
    name: &str,
    directory: bool,
    disposition: u32,
) -> Result<File, ScopedFsError> {
    let access = if disposition == FILE_CREATE {
        GENERIC_READ | GENERIC_WRITE | DELETE | SYNCHRONIZE
    } else {
        GENERIC_READ | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE
    };
    open_with_access(parent, name, directory, disposition, access)
}

fn open_with_access(
    parent: &File,
    name: &str,
    directory: bool,
    disposition: u32,
    access: u32,
) -> Result<File, ScopedFsError> {
    let mut wide: Vec<u16> = OsStr::new(name).encode_wide().collect();
    if wide.len() > usize::from(u16::MAX) / 2 {
        return Err(ScopedFsError::io(
            name,
            invalid_data("entry name is too long"),
        ));
    }
    let mut unicode = UnicodeString {
        length: (wide.len() * 2) as u16,
        maximum_length: (wide.len() * 2) as u16,
        buffer: wide.as_mut_ptr(),
    };
    let mut attributes = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle() as Handle,
        object_name: &mut unicode,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: null_mut(),
        security_quality_of_service: null_mut(),
    };
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    let mut handle = null_mut();
    let options = FILE_OPEN_REPARSE_POINT
        | FILE_SYNCHRONOUS_IO_NONALERT
        | if directory { FILE_DIRECTORY_FILE } else { 0 };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &mut attributes,
            &mut iosb,
            null(),
            0,
            FILE_SHARE_ALL,
            disposition,
            options,
            null_mut(),
            0,
        )
    };
    nt_result(status).map_err(|error| ScopedFsError::io(name, op_error("NtCreateFile", error)))?;
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

fn metadata_for(file: &File, path: &str) -> Result<ScopedMetadata, ScopedFsError> {
    let metadata = metadata_value(file, path)?;
    match metadata.kind {
        EntryKind::Link => Err(ScopedFsError::Link { path: path.into() }),
        EntryKind::Other => Err(ScopedFsError::Special { path: path.into() }),
        _ => Ok(metadata),
    }
}

fn metadata_value(file: &File, path: &str) -> Result<ScopedMetadata, ScopedFsError> {
    let mut tag: FileAttributeTagInfo = unsafe { zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as Handle,
            FILE_ATTRIBUTE_TAG_INFO_CLASS,
            (&mut tag as *mut FileAttributeTagInfo).cast(),
            size_of::<FileAttributeTagInfo>() as u32,
        )
    } == 0
    {
        return Err(ScopedFsError::io(
            path,
            op_error("GetFileInformationByHandleEx", io::Error::last_os_error()),
        ));
    }
    if tag.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || tag.reparse_tag != 0 {
        return Ok(ScopedMetadata {
            kind: EntryKind::Link,
            len: 0,
            modified: None,
        });
    }
    let mut info: ByHandleFileInformation = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as Handle, &mut info) } == 0 {
        return Err(ScopedFsError::io(
            path,
            op_error("GetFileInformationByHandle", io::Error::last_os_error()),
        ));
    }
    let kind = if info.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        EntryKind::Directory
    } else {
        EntryKind::File
    };
    Ok(ScopedMetadata {
        kind,
        len: ((info.file_size_high as u64) << 32) | info.file_size_low as u64,
        modified: filetime_to_unix(info.last_write_time_high, info.last_write_time_low),
    })
}

fn stable_read(file: &mut File, path: &str, limit: usize) -> Result<ScopedRead, ScopedFsError> {
    let before = file_information(file, path)?;
    if before.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(ScopedFsError::Link { path: path.into() });
    }
    if before.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(ScopedFsError::Special { path: path.into() });
    }
    let size = ((before.file_size_high as u64) << 32) | before.file_size_low as u64;
    if size > limit as u64 {
        return Err(ScopedFsError::ReadLimit { limit });
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ScopedFsError::io(path, op_error("seek", error)))?;
    let mut bytes = Vec::with_capacity(limit.min(64 * 1024));
    file.by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ScopedFsError::io(path, op_error("read", error)))?;
    if bytes.len() > limit {
        return Err(ScopedFsError::ReadLimit { limit });
    }
    let after = file_information(file, path)?;
    if before.volume_serial_number != after.volume_serial_number
        || before.file_index_high != after.file_index_high
        || before.file_index_low != after.file_index_low
        || before.file_size_high != after.file_size_high
        || before.file_size_low != after.file_size_low
        || before.last_write_time_high != after.last_write_time_high
        || before.last_write_time_low != after.last_write_time_low
        || bytes.len() as u64 != size
    {
        return Err(ScopedFsError::io(
            path,
            io::Error::new(io::ErrorKind::InvalidData, "file changed while it was read"),
        ));
    }
    Ok(ScopedRead {
        version: ScopedFileVersion {
            size,
            modified: filetime_to_unix(after.last_write_time_high, after.last_write_time_low),
            hash: fnv1a(&bytes),
        },
        bytes,
    })
}

fn queried_file_name(file: &File) -> Option<String> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut status: IoStatusBlock = unsafe { zeroed() };
    let result = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle() as Handle,
            &mut status,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            FILE_NAME_INFORMATION_CLASS,
        )
    };
    if result < 0 {
        return None;
    }
    let byte_len = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<u32>()) } as usize;
    let bytes = buffer[size_of::<u32>()..].get(..byte_len)?;
    let (pairs, tail) = bytes.as_chunks::<2>();
    if pairs.is_empty() || !tail.is_empty() {
        return None;
    }
    let units: Vec<u16> = pairs.iter().copied().map(u16::from_ne_bytes).collect();
    let full = String::from_utf16(&units).ok()?;
    full.rsplit(['\\', '/'])
        .find(|name| !name.is_empty())
        .map(str::to_owned)
}

fn file_information(file: &File, path: &str) -> Result<ByHandleFileInformation, ScopedFsError> {
    let mut info: ByHandleFileInformation = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as Handle, &mut info) } == 0 {
        return Err(ScopedFsError::io(
            path,
            op_error("GetFileInformationByHandle", io::Error::last_os_error()),
        ));
    }
    Ok(info)
}

fn filetime_to_unix(high: u32, low: u32) -> Option<u32> {
    const WINDOWS_TO_UNIX_100NS: u64 = 116_444_736_000_000_000;
    let ticks = (u64::from(high) << 32) | u64::from(low);
    let unix_ticks = ticks.checked_sub(WINDOWS_TO_UNIX_100NS)?;
    u32::try_from(unix_ticks / 10_000_000).ok()
}

fn list_name(item: &ScopedListItem) -> &str {
    match item {
        ScopedListItem::Entry(entry) => &entry.name,
        ScopedListItem::Error { name, .. } => name.as_deref().unwrap_or(""),
    }
}

fn nt_result(status: NtStatus) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(nt_error(status))
    }
}

fn nt_error(status: NtStatus) -> io::Error {
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) as i32 })
}

/// Names the system call in an error, keeping its kind, so a failure report says which call
/// failed rather than only "filesystem operation failed".
fn op_error(operation: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

fn wide_nul(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::windows::fs::{symlink_dir, OpenOptionsExt};

    fn rel(names: &[&str]) -> ScopedPath {
        ScopedPath::from_names(names, EndpointPlatform::Windows, 1024).unwrap()
    }

    #[test]
    fn bounded_read_list_mkdir_and_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        root.create_dir_all(&rel(&["A", "B"])).unwrap();
        std::fs::write(temp.path().join("A/B/file"), b"hello").unwrap();
        assert_eq!(root.read(&rel(&["a", "b", "FILE"]), 5).unwrap(), b"hello");
        assert!(matches!(
            root.read(&rel(&["A", "B", "file"]), 4),
            Err(ScopedFsError::ReadLimit { .. })
        ));
        assert_eq!(root.list(&rel(&["A", "B"]), 10).unwrap().len(), 1);
        let name;
        {
            let mut staging = root
                .open_sibling_staging(&rel(&["A", "B", "dest"]))
                .unwrap();
            staging.file_mut().write_all(b"x").unwrap();
            name = staging.name().to_owned();
        }
        assert!(!temp.path().join("A/B").join(name).exists());
    }

    #[test]
    fn existing_name_queries_exact_spelling_and_honors_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("StoredName.txt"), b"x").unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let path = rel(&["storedname.TXT"]);
        assert_eq!(root.existing_name(&path).unwrap(), "StoredName.txt");
        assert!(matches!(
            root.existing_name_interruptible(&path, &|| true),
            Err(ScopedFsError::Io { .. })
        ));
    }

    #[test]
    fn existing_name_fallback_is_injectable_and_cancellable() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("StoredName.txt"), b"x").unwrap();
        for index in 0..64 {
            std::fs::write(temp.path().join(format!("peer-{index}.txt")), b"x").unwrap();
        }
        let root = ScopedRoot::open(temp.path()).unwrap();
        let path = rel(&["storedname.TXT"]);
        assert_eq!(
            root.existing_name_interruptible_with_query(&path, &|| false, |_| None)
                .unwrap(),
            "StoredName.txt"
        );
        let polls = std::cell::Cell::new(0usize);
        assert!(matches!(
            root.existing_name_interruptible_with_query(
                &path,
                &|| {
                    polls.set(polls.get() + 1);
                    polls.get() > 3
                },
                |_| None,
            ),
            Err(ScopedFsError::Io { source, .. })
                if source.kind() == io::ErrorKind::Interrupted
        ));
    }

    #[test]
    fn junction_or_reparse_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink_dir(outside.path(), temp.path().join("link")).unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        assert!(matches!(
            root.metadata(&rel(&["link"])),
            Err(ScopedFsError::Link { .. })
        ));
    }

    #[test]
    fn staging_allocator_rejects_destination_aliases() {
        assert!(staging_name_conflicts(".rt-ab-1", ".RT-AB-1"));
        assert!(!staging_name_conflicts(".rt-ab-2", ".rt-ab-1"));
    }

    #[test]
    fn checked_commit_honors_collisions_and_locked_destinations() {
        let temp = tempfile::tempdir().unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        let destination = rel(&["file"]);
        let mut first = root.open_sibling_staging(&destination).unwrap();
        first.file_mut().write_all(b"first").unwrap();
        first.commit_no_replace().unwrap();

        let mut collision = root.open_sibling_staging(&destination).unwrap();
        collision.file_mut().write_all(b"collision").unwrap();
        assert!(collision.commit_no_replace().is_err());
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"first");

        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(temp.path().join("file"))
            .unwrap();
        let mut blocked = root.open_sibling_staging(&destination).unwrap();
        blocked.file_mut().write_all(b"blocked").unwrap();
        assert!(blocked.commit_replace().is_err());
        drop(locked);

        let mut replacement = root.open_sibling_staging(&destination).unwrap();
        replacement.file_mut().write_all(b"replacement").unwrap();
        replacement.commit_replace().unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("file")).unwrap(),
            b"replacement"
        );
    }

    #[test]
    fn locked_file_error_does_not_leak_handles() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"x").unwrap();
        let root = ScopedRoot::open(temp.path()).unwrap();
        for _ in 0..100 {
            let _ = root.metadata(&rel(&["missing"]));
        }
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(temp.path().join("file"))
            .unwrap();
        assert!(matches!(
            root.read(&rel(&["file"]), 1),
            Err(ScopedFsError::Io { .. })
        ));
        drop(locked);
        assert_eq!(root.read(&rel(&["file"]), 1).unwrap(), b"x");
    }
}
