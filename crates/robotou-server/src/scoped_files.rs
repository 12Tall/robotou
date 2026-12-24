//! Root-handle-pinned host file operations for recursive transfers and file previews.

use std::io::{self, Write as _};
use std::path::Path;

#[cfg(windows)]
use std::collections::{HashMap, VecDeque};
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use std::time::{Duration, Instant};

use robotou_core::scoped_fs::{
    is_git_metadata, CheckedCommitBase, CheckedCommitError, EndpointPlatform, EntryKind,
    ScopedEntryErrorKind, ScopedFileVersion, ScopedFsError, ScopedListItem as CoreListItem,
    ScopedPath, ScopedRoot, StagingFile,
};

use crate::files::NotWritten;
use crate::proto::{
    FileVersion, ScopedFileKind, ScopedIssueCode, ScopedListItem, ScopedListReply, ScopedMetadata,
    ScopedMkdirReply, WriteBase,
};

pub const MAX_SCOPED_ENTRIES: usize = 100_000;
pub const MAX_SCOPED_FILE: u64 = 256 * 1024 * 1024;
const MAX_RELATIVE_PATH: usize = 32 * 1024;

#[cfg(windows)]
const NAME_CACHE_PARENTS: usize = 256;
#[cfg(windows)]
const NAME_CACHE_AGE: Duration = Duration::from_secs(1);

#[cfg(windows)]
struct CachedNames {
    at: Instant,
    names: HashMap<String, Option<String>>,
}

#[cfg(windows)]
#[derive(Default)]
struct NameCache {
    parents: HashMap<(String, String), CachedNames>,
    order: VecDeque<(String, String)>,
}

#[cfg(windows)]
static NAME_CACHE: OnceLock<Mutex<NameCache>> = OnceLock::new();

#[cfg(windows)]
const PLATFORM: EndpointPlatform = EndpointPlatform::Windows;
#[cfg(not(windows))]
const PLATFORM: EndpointPlatform = EndpointPlatform::Unix;

/// Every supported build uses an OS root handle and component-relative no-follow operations.
pub const fn supported() -> bool {
    cfg!(any(unix, windows))
}

pub trait ScopedFileSystem: Send + Sync {
    fn list(&self, root: &str, dir: &str, cap: usize) -> io::Result<ScopedListReply>;
    fn stat(&self, root: &str, path: &str) -> io::Result<Option<ScopedMetadata>>;
    fn read(&self, root: &str, path: &str, limit: u64) -> io::Result<(Vec<u8>, FileVersion)>;
    fn mkdir(&self, root: &str, path: &str) -> io::Result<ScopedMkdirReply>;
    fn start_write(&self, root: &str, path: &str, base: WriteBase) -> io::Result<ScopedUpload>;
}

pub struct LocalScopedFiles;

impl ScopedFileSystem for LocalScopedFiles {
    fn list(&self, root: &str, dir: &str, cap: usize) -> io::Result<ScopedListReply> {
        list(root, dir, cap)
    }

    fn stat(&self, root: &str, path: &str) -> io::Result<Option<ScopedMetadata>> {
        stat(root, path)
    }

    fn read(&self, root: &str, path: &str, limit: u64) -> io::Result<(Vec<u8>, FileVersion)> {
        read(root, path, limit)
    }

    fn mkdir(&self, root: &str, path: &str) -> io::Result<ScopedMkdirReply> {
        mkdir(root, path)
    }

    fn start_write(&self, root: &str, path: &str, base: WriteBase) -> io::Result<ScopedUpload> {
        ScopedUpload::start(root, path, base)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn open_root(root: &str) -> io::Result<ScopedRoot> {
    let path = Path::new(root);
    if !path.is_absolute() {
        return Err(invalid("the scoped root is not absolute"));
    }
    ScopedRoot::open(path).map_err(fs_error)
}

fn relative(path: &str, allow_empty: bool) -> io::Result<ScopedPath> {
    if path.len() > MAX_RELATIVE_PATH {
        return Err(invalid("the scoped path is too long"));
    }
    if path.is_empty() {
        return if allow_empty {
            Ok(ScopedPath::root())
        } else {
            Err(invalid("an empty scoped path"))
        };
    }
    if path.starts_with('/')
        || path.contains('\0')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid("an unsafe scoped path component"));
    }
    #[cfg(windows)]
    if path.starts_with('\\') || path.contains('\\') {
        return Err(invalid("an unsafe Windows scoped path"));
    }
    let path = ScopedPath::parse_checked(Path::new(path), PLATFORM, MAX_RELATIVE_PATH)
        .map_err(|error| invalid(error.to_string()))?;
    if path
        .components()
        .any(|component| is_git_metadata(component, PLATFORM))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            ".git is excluded from scoped file operations",
        ));
    }
    Ok(path)
}

fn protocol_metadata(
    metadata: robotou_core::scoped_fs::ScopedMetadata,
    actual_name: Option<String>,
) -> ScopedMetadata {
    ScopedMetadata {
        kind: match metadata.kind {
            EntryKind::File => ScopedFileKind::File,
            EntryKind::Directory => ScopedFileKind::Directory,
            EntryKind::Link => ScopedFileKind::Link,
            EntryKind::Other => ScopedFileKind::Other,
        },
        size: metadata.len,
        mtime: metadata.modified,
        actual_name,
    }
}

fn protocol_version(version: ScopedFileVersion) -> FileVersion {
    FileVersion {
        size: version.size,
        mtime: version.modified,
        hash: version.hash,
    }
}

fn core_version(version: FileVersion) -> ScopedFileVersion {
    ScopedFileVersion {
        size: version.size,
        modified: version.mtime,
        hash: version.hash,
    }
}

pub fn list(root: &str, dir: &str, cap: usize) -> io::Result<ScopedListReply> {
    if cap == 0 || cap > MAX_SCOPED_ENTRIES {
        return Err(invalid(format!(
            "the scoped listing cap must be between 1 and {MAX_SCOPED_ENTRIES}"
        )));
    }
    let root = open_root(root)?;
    let dir = relative(dir, true)?;
    let listed = root.list_detailed(&dir, cap).map_err(fs_error)?;
    let mut items = Vec::with_capacity(listed.items.len() + usize::from(!listed.complete));
    for item in listed.items {
        match item {
            CoreListItem::Entry(entry) if is_git_metadata(&entry.name, PLATFORM) => {
                items.push(ScopedListItem::Error {
                    name: Some(entry.name),
                    code: ScopedIssueCode::Excluded,
                    message: ".git is excluded from folder transfers".into(),
                });
            }
            CoreListItem::Entry(entry) => items.push(ScopedListItem::Entry {
                name: entry.name,
                metadata: protocol_metadata(entry.metadata, None),
            }),
            CoreListItem::Error {
                name,
                kind,
                message,
            } => items.push(ScopedListItem::Error {
                name,
                code: match kind {
                    ScopedEntryErrorKind::InvalidName => ScopedIssueCode::InvalidName,
                    ScopedEntryErrorKind::PermissionDenied => ScopedIssueCode::PermissionDenied,
                    ScopedEntryErrorKind::Io => ScopedIssueCode::Io,
                },
                message,
            }),
        }
    }
    if !listed.complete {
        items.push(ScopedListItem::Error {
            name: None,
            code: ScopedIssueCode::LimitExceeded,
            message: format!("the directory has more than {cap} entries"),
        });
    }
    Ok(ScopedListReply {
        items,
        complete: listed.complete,
    })
}

pub fn stat(root: &str, path: &str) -> io::Result<Option<ScopedMetadata>> {
    stat_interruptible(root, path, &|| false)
}

pub fn stat_interruptible(
    root_path: &str,
    path: &str,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<ScopedMetadata>> {
    let root = open_root(root_path)?;
    let path = relative(path, true)?;
    match root.metadata_no_follow(&path) {
        Ok(metadata) => Ok(Some(protocol_metadata(
            metadata,
            actual_name(root_path, &root, &path, cancelled)?,
        ))),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(fs_error(error)),
    }
}

#[cfg(not(windows))]
fn actual_name(
    _root_path: &str,
    root: &ScopedRoot,
    path: &ScopedPath,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<String>> {
    if path.file_name().is_none() {
        return Ok(None);
    }
    match root.existing_name_interruptible(path, cancelled) {
        Ok(name) => Ok(Some(name)),
        Err(error) => {
            let error = fs_error(error);
            if error.kind() == io::ErrorKind::Interrupted {
                Err(error)
            } else {
                Ok(None)
            }
        }
    }
}

#[cfg(windows)]
fn actual_name(
    root_path: &str,
    root: &ScopedRoot,
    path: &ScopedPath,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<String>> {
    let Some(requested) = path.file_name() else {
        return Ok(None);
    };
    match root.existing_name_direct_interruptible(path, cancelled) {
        Ok(Some(name)) => return Ok(Some(name)),
        Ok(None) => {}
        Err(error) => {
            let error = fs_error(error);
            if error.kind() == io::ErrorKind::Interrupted {
                return Err(error);
            }
            // Reparse-point leaves cannot be opened as ordinary files. Their successful
            // no-follow metadata remains authoritative; spelling recovery is optional.
        }
    }
    let parent = ScopedPath::from_names(
        path.components()
            .take(path.components().len().saturating_sub(1)),
        EndpointPlatform::Windows,
        ScopedPath::DEFAULT_MAX_BYTES,
    )
    .map_err(|error| invalid(error.to_string()))?;
    let key = (root_path.to_owned(), parent.to_string());
    let folded = requested.to_uppercase();
    let cache = NAME_CACHE.get_or_init(|| Mutex::new(NameCache::default()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .parents
        .get(&key)
        .filter(|cached| cached.at.elapsed() <= NAME_CACHE_AGE)
    {
        return Ok(cached
            .names
            .get(&folded)
            .cloned()
            .flatten()
            .or_else(|| Some(requested.to_owned())));
    }
    let listed = match root.list_detailed_interruptible(&parent, MAX_SCOPED_ENTRIES, cancelled) {
        Ok(listed) => listed,
        Err(error) => {
            let error = fs_error(error);
            if error.kind() == io::ErrorKind::Interrupted {
                return Err(error);
            }
            cache_names(key, HashMap::new());
            return Ok(Some(requested.to_owned()));
        }
    };
    if !listed.complete
        || listed
            .items
            .iter()
            .any(|item| matches!(item, CoreListItem::Error { .. }))
    {
        cache_names(key, HashMap::new());
        return Ok(Some(requested.to_owned()));
    }
    let mut names = HashMap::new();
    for item in listed.items {
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "name recovery cancelled",
            ));
        }
        let CoreListItem::Entry(entry) = item else {
            return Ok(Some(requested.to_owned()));
        };
        let folded = entry.name.to_uppercase();
        names
            .entry(folded)
            .and_modify(|name| *name = None)
            .or_insert(Some(entry.name));
    }
    let answer = names
        .get(&folded)
        .cloned()
        .flatten()
        .unwrap_or_else(|| requested.to_owned());
    cache_names(key, names);
    Ok(Some(answer))
}

#[cfg(windows)]
fn cache_names(key: (String, String), names: HashMap<String, Option<String>>) {
    let cache = NAME_CACHE.get_or_init(|| Mutex::new(NameCache::default()));
    let mut cache = cache.lock().unwrap_or_else(|error| error.into_inner());
    if !cache.parents.contains_key(&key) {
        cache.order.push_back(key.clone());
    }
    cache.parents.insert(
        key,
        CachedNames {
            at: Instant::now(),
            names,
        },
    );
    while cache.parents.len() > NAME_CACHE_PARENTS {
        if let Some(oldest) = cache.order.pop_front() {
            cache.parents.remove(&oldest);
        }
    }
}

#[cfg(unix)]
pub(crate) fn block(
    root: &str,
    path: &str,
    offset: u64,
) -> io::Result<(Vec<u8>, crate::proto::BlockStamp)> {
    let root = open_root(root)?;
    let path = relative(path, false)?;
    root.read_block(&path, offset, crate::proto::MEDIA_BLOCK)
        .map_err(fs_error)
}

pub fn read(root: &str, path: &str, limit: u64) -> io::Result<(Vec<u8>, FileVersion)> {
    if limit > MAX_SCOPED_FILE {
        return Err(invalid(format!(
            "the scoped read limit is over {MAX_SCOPED_FILE} bytes"
        )));
    }
    let limit =
        usize::try_from(limit).map_err(|_| invalid("the scoped read limit is too large"))?;
    let root = open_root(root)?;
    let path = relative(path, false)?;
    let read = root.read_stable(&path, limit).map_err(fs_error)?;
    Ok((read.bytes, protocol_version(read.version)))
}

pub fn mkdir(root: &str, path: &str) -> io::Result<ScopedMkdirReply> {
    let root = open_root(root)?;
    let path = relative(path, false)?;
    match root.metadata(&path) {
        Ok(metadata) if metadata.kind == EntryKind::Directory => {
            return Ok(ScopedMkdirReply { created: false });
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a non-directory already exists at the scoped destination",
            ));
        }
        Err(error) if is_not_found(&error) => {}
        Err(error) => return Err(fs_error(error)),
    }
    match root.create_dir(&path) {
        Ok(created) => Ok(ScopedMkdirReply { created }),
        Err(error) if is_already_exists(&error) => match root.metadata(&path) {
            Ok(metadata) if metadata.kind == EntryKind::Directory => {
                Ok(ScopedMkdirReply { created: false })
            }
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a non-directory already exists at the scoped destination",
            )),
            Err(error) => Err(fs_error(error)),
        },
        Err(error) => Err(fs_error(error)),
    }
}

pub struct ScopedUpload {
    staging: StagingFile,
    base: CheckedCommitBase,
    bytes: u64,
}

impl ScopedUpload {
    pub fn start(root: &str, path: &str, base: WriteBase) -> io::Result<Self> {
        let root = open_root(root)?;
        let path = relative(path, false)?;
        match root.metadata_no_follow(&path) {
            Ok(metadata) if metadata.kind != EntryKind::File => {
                return Err(invalid(
                    "the scoped write destination is not a regular file",
                ));
            }
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {}
            Err(error) => return Err(fs_error(error)),
        }
        let staging = root.open_sibling_staging(&path).map_err(fs_error)?;
        let base = match base {
            WriteBase::New => CheckedCommitBase::New,
            WriteBase::Version(version) => CheckedCommitBase::Version(core_version(version)),
            WriteBase::Any => CheckedCommitBase::Any,
        };
        Ok(Self {
            staging,
            base,
            bytes: 0,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let total = self
            .bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if total > MAX_SCOPED_FILE {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("the scoped write is over {MAX_SCOPED_FILE} bytes"),
            ));
        }
        self.staging.file_mut().write_all(bytes)?;
        self.bytes = total;
        Ok(())
    }

    pub fn commit(self) -> Result<FileVersion, NotWritten> {
        // Scoped and legacy writes must not both validate the same old version.
        let _guard = crate::files::commit_guard();
        match self
            .staging
            .commit_checked(self.base, MAX_SCOPED_FILE as usize)
        {
            Ok(version) => Ok(protocol_version(version)),
            Err(CheckedCommitError::Conflict) => Err(NotWritten::Conflict(
                "it changed on the host since it was observed".into(),
            )),
            Err(CheckedCommitError::AdmissionDenied) => Err(NotWritten::Failed(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "publication admission was denied",
            ))),
            Err(CheckedCommitError::Fs(error)) => Err(NotWritten::Failed(fs_error(error))),
        }
    }
}

fn is_not_found(error: &ScopedFsError) -> bool {
    matches!(error, ScopedFsError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

fn is_already_exists(error: &ScopedFsError) -> bool {
    matches!(error, ScopedFsError::Io { source, .. } if source.kind() == io::ErrorKind::AlreadyExists)
}

fn fs_error(error: ScopedFsError) -> io::Error {
    let kind = match &error {
        ScopedFsError::Path(_) => io::ErrorKind::InvalidInput,
        ScopedFsError::Link { .. } => io::ErrorKind::PermissionDenied,
        ScopedFsError::Special { .. } => io::ErrorKind::InvalidInput,
        ScopedFsError::ReadLimit { .. } => io::ErrorKind::FileTooLarge,
        ScopedFsError::Unsupported => io::ErrorKind::Unsupported,
        ScopedFsError::Io { source, .. } => source.kind(),
    };
    io::Error::new(kind, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::fnv1a;
    use std::fs;

    fn root(dir: &tempfile::TempDir) -> String {
        dir.path().to_string_lossy().into_owned()
    }

    #[test]
    fn inventory_is_unfiltered_bounded_and_reports_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("empty")).unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        fs::create_dir(dir.path().join("ignored")).unwrap();
        fs::write(dir.path().join(".hidden"), b"h").unwrap();
        fs::write(dir.path().join(".gitignore"), b"ignored/\n").unwrap();
        fs::write(dir.path().join("ignored/file"), b"x").unwrap();
        #[cfg(unix)]
        let _special = std::os::unix::net::UnixListener::bind(dir.path().join("special")).unwrap();
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;
            fs::write(
                dir.path().join(OsString::from_vec(vec![b'b', 0xff])),
                b"bad",
            )
            .unwrap();
            std::os::unix::fs::symlink("ignored", dir.path().join("link")).unwrap();
        }

        let listed = list(&root(&dir), "", 20).unwrap();
        assert!(listed.complete);
        assert!(listed.items.iter().any(|item| matches!(item,
            ScopedListItem::Entry { name, metadata } if name == ".hidden" && metadata.kind == ScopedFileKind::File)));
        assert!(listed.items.iter().any(|item| matches!(item,
            ScopedListItem::Entry { name, metadata } if name == "ignored" && metadata.kind == ScopedFileKind::Directory)));
        assert!(listed.items.iter().any(|item| matches!(item,
            ScopedListItem::Error { name: Some(name), code: ScopedIssueCode::Excluded, .. } if name == ".git")));
        #[cfg(unix)]
        {
            assert!(listed.items.iter().any(|item| matches!(
                item,
                ScopedListItem::Error {
                    code: ScopedIssueCode::InvalidName,
                    ..
                }
            )));
            assert!(listed.items.iter().any(|item| matches!(item,
                ScopedListItem::Entry { name, metadata } if name == "special" && metadata.kind == ScopedFileKind::Other)));
            assert!(listed.items.iter().any(|item| matches!(item,
                ScopedListItem::Entry { name, metadata } if name == "link" && metadata.kind == ScopedFileKind::Link)));
        }
        assert!(list(&root(&dir), "empty", 1).unwrap().items.is_empty());
        let bounded = list(&root(&dir), "", 1).unwrap();
        assert!(!bounded.complete);
        assert!(bounded.items.iter().any(|item| matches!(
            item,
            ScopedListItem::Error {
                code: ScopedIssueCode::LimitExceeded,
                ..
            }
        )));
    }

    #[test]
    fn paths_links_and_types_are_refused_without_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"secret").unwrap();
        fs::write(dir.path().join("file"), b"file").unwrap();
        for bad in ["../x", "/x", "a//b", ".", "a/./b"] {
            assert_eq!(
                stat(&root(&dir), bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            assert_eq!(
                read(&root(&dir), "link/secret", 100).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(mkdir(&root(&dir), "link/new").is_err());
        }
        assert!(mkdir(&root(&dir), "file").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_stat_preserves_file_link_and_directory_reparse_metadata() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target-file"), b"data").unwrap();
        fs::create_dir(dir.path().join("target-dir")).unwrap();
        if symlink_file(dir.path().join("target-file"), dir.path().join("file-link")).is_err() {
            return;
        }
        if symlink_dir(
            dir.path().join("target-dir"),
            dir.path().join("dir-junction"),
        )
        .is_err()
        {
            return;
        }
        for name in ["file-link", "dir-junction"] {
            let metadata = stat(&root(&dir), name).unwrap().unwrap();
            assert_eq!(metadata.kind, ScopedFileKind::Link, "{name}");
            assert!(metadata.actual_name.as_deref().is_some(), "{name}");
        }
    }

    #[test]
    fn reads_exact_bytes_and_versions_and_mkdir_distinguishes_existing() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..=255).collect();
        fs::write(dir.path().join("data"), &data).unwrap();
        assert_eq!(
            stat(&root(&dir), "data")
                .unwrap()
                .and_then(|metadata| metadata.actual_name),
            Some("data".into())
        );
        let (read_back, version) = read(&root(&dir), "data", data.len() as u64).unwrap();
        assert_eq!(read_back, data);
        assert_eq!(version.size, data.len() as u64);
        assert_eq!(version.hash, fnv1a(&data));
        assert_eq!(
            read(&root(&dir), "data", 10).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(mkdir(&root(&dir), "made").unwrap().created);
        assert!(!mkdir(&root(&dir), "made").unwrap().created);
    }

    #[test]
    fn scoped_checked_writes_preserve_original_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target"), b"old").unwrap();
        let (_, old) = read(&root(&dir), "target", 10).unwrap();
        let mut first =
            ScopedUpload::start(&root(&dir), "target", WriteBase::Version(old)).unwrap();
        first.write(b"first").unwrap();
        let mut second =
            ScopedUpload::start(&root(&dir), "target", WriteBase::Version(old)).unwrap();
        second.write(b"second").unwrap();
        first.commit().unwrap();
        assert!(matches!(second.commit(), Err(NotWritten::Conflict(_))));
        assert_eq!(fs::read(dir.path().join("target")).unwrap(), b"first");

        let mut replay =
            ScopedUpload::start(&root(&dir), "target", WriteBase::Version(old)).unwrap();
        replay.write(b"first").unwrap();
        assert_eq!(replay.commit().unwrap().hash, fnv1a(b"first"));

        let mut dropped = ScopedUpload::start(&root(&dir), "target", WriteBase::Any).unwrap();
        dropped.write(b"partial").unwrap();
        drop(dropped);
        assert_eq!(fs::read(dir.path().join("target")).unwrap(), b"first");
    }

    #[test]
    fn scoped_commit_waits_for_the_legacy_commit_guard() {
        let dir = tempfile::tempdir().unwrap();
        let mut upload = ScopedUpload::start(&root(&dir), "target", WriteBase::New).unwrap();
        upload.write(b"new").unwrap();
        let guard = crate::files::commit_guard();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(upload.commit());
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
        drop(guard);
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .is_ok());
    }

    #[test]
    fn scoped_commits_serialize_the_same_observed_version() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target"), b"base").unwrap();
        let (_, version) = read(&root(&dir), "target", 10).unwrap();
        let mut one =
            ScopedUpload::start(&root(&dir), "target", WriteBase::Version(version)).unwrap();
        one.write(b"one!").unwrap();
        let mut two =
            ScopedUpload::start(&root(&dir), "target", WriteBase::Version(version)).unwrap();
        two.write(b"two!").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let other_barrier = std::sync::Arc::clone(&barrier);
        let other = std::thread::spawn(move || {
            other_barrier.wait();
            one.commit()
        });
        barrier.wait();
        let second = two.commit();
        let first = other.join().unwrap();
        assert_ne!(first.is_ok(), second.is_ok());
    }
}
