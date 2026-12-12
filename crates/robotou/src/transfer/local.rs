use super::inventory::{InventoryListing, InventorySource, ListIssue};
use super::progress::Cancellation;
use super::runner::{CommitResult, CreateDirResult, ExistingEntry, TransferEndpoint};
use super::{EntrySnapshot, EntryType, TransferError};
use crate::publication_gate::PublicationGate;
use robotou_core::scoped_fs::{
    CheckedCommitBase, CheckedCommitError, EndpointPlatform, EntryKind, ScopedFileVersion,
    ScopedFsError, ScopedListItem, ScopedMetadata, ScopedPath, ScopedRoot,
};
use robotou_core::TransferTargetVersion;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

enum CachedNames {
    Complete(HashSet<String>),
    Unavailable,
}

pub(crate) struct LocalEndpoint {
    root: PathBuf,
    scoped: ScopedRoot,
    platform: EndpointPlatform,
    protected: Vec<ScopedPath>,
    dynamic_protected: Option<Arc<RwLock<Vec<PathBuf>>>>,
    publication_gate: PublicationGate,
    cancellation: Option<Arc<Cancellation>>,
    name_cache: Mutex<HashMap<ScopedPath, CachedNames>>,
}

impl LocalEndpoint {
    pub fn open(root: &Path) -> Result<Self, TransferError> {
        let root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()?.join(root)
        };
        let scoped = ScopedRoot::open(&root).map_err(scoped_error)?;
        let root = normalize_local_path(&root);
        Ok(Self {
            root,
            scoped,
            platform: if cfg!(windows) {
                EndpointPlatform::Windows
            } else {
                EndpointPlatform::Unix
            },
            protected: Vec::new(),
            dynamic_protected: None,
            publication_gate: PublicationGate::default(),
            cancellation: None,
            name_cache: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn protect(&mut self, paths: Vec<ScopedPath>) {
        self.protected = paths;
    }

    pub(crate) fn protect_dynamic(&mut self, paths: Arc<RwLock<Vec<PathBuf>>>) {
        self.dynamic_protected = Some(paths);
    }

    pub(crate) fn set_publication_gate(&mut self, gate: PublicationGate) {
        self.publication_gate = gate;
    }

    pub(crate) fn set_cancellation(&mut self, cancellation: Arc<Cancellation>) {
        self.cancellation = Some(cancellation);
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    fn inventory_snapshot(&self, path: &ScopedPath) -> Result<EntrySnapshot, TransferError> {
        self.scoped
            .metadata_no_follow(path)
            .map(metadata_snapshot)
            .map_err(scoped_error)
    }

    fn current_snapshot(&self, path: &ScopedPath) -> Result<EntrySnapshot, TransferError> {
        let metadata = self.scoped.metadata_no_follow(path).map_err(scoped_error)?;
        let mut snapshot = metadata_snapshot(metadata);
        if snapshot.kind == EntryType::RegularFile {
            const VERSION_LIMIT: usize = 256 * 1024 * 1024;
            let read = self
                .scoped
                .read_stable(path, VERSION_LIMIT)
                .map_err(scoped_error)?;
            snapshot.len = read.version.size;
            snapshot.version = Some(transfer_version(read.version));
        }
        Ok(snapshot)
    }
}

impl InventorySource for LocalEndpoint {
    fn platform(&self) -> EndpointPlatform {
        self.platform
    }

    fn stat(&self, path: &ScopedPath) -> Result<EntrySnapshot, TransferError> {
        self.inventory_snapshot(path)
    }

    fn list(
        &self,
        directory: &ScopedPath,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<InventoryListing, TransferError> {
        const LIST_LIMIT: usize = 100_000;
        let listed = self
            .scoped
            .list_detailed_interruptible(directory, LIST_LIMIT, cancelled)
            .map_err(scoped_error)?;
        let mut entries = Vec::new();
        let mut issues = Vec::new();
        for item in listed.items {
            match item {
                ScopedListItem::Entry(entry) => {
                    entries.push((entry.name, metadata_snapshot(entry.metadata)));
                }
                ScopedListItem::Error { name, message, .. } => {
                    issues.push(ListIssue { name, message });
                }
            }
        }
        let was_cancelled = cancelled();
        Ok(InventoryListing {
            entries,
            issues,
            complete: listed.complete && !was_cancelled,
            cancelled: was_cancelled,
        })
    }
}

impl TransferEndpoint for LocalEndpoint {
    fn stat(&self, path: &ScopedPath) -> Result<Option<ExistingEntry>, TransferError> {
        match self.current_snapshot(path) {
            Ok(snapshot) => {
                let actual_name = self.existing_name(path)?;
                let mut names: Vec<String> = path.components().map(str::to_owned).collect();
                if let Some(leaf) = names.last_mut() {
                    *leaf = actual_name;
                }
                let actual =
                    ScopedPath::from_names(names, self.platform, ScopedPath::DEFAULT_MAX_BYTES)
                        .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
                Ok(Some(ExistingEntry {
                    path: actual,
                    snapshot,
                }))
            }
            Err(TransferError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_stable(
        &self,
        path: &ScopedPath,
        expected: &EntrySnapshot,
        limit: u64,
    ) -> Result<Vec<u8>, TransferError> {
        if expected.kind != EntryType::RegularFile || expected.len > limit {
            return Err(TransferError::FileTooLarge { limit });
        }
        let before = self.current_snapshot(path)?;
        if matches!(before.kind, EntryType::Link | EntryType::Junction) {
            return Err(TransferError::UnsafePath(format!(
                "link source refused: {path}"
            )));
        }
        if before.kind != expected.kind
            || before.len != expected.len
            || expected
                .version
                .and_then(|version| version.modified_ns)
                .is_some_and(|mtime| before.version.and_then(|v| v.modified_ns) != Some(mtime))
        {
            return Err(TransferError::SourceChanged(path.to_string()));
        }
        let read_limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let read = self
            .scoped
            .read_stable(path, read_limit)
            .map_err(|error| match error {
                ScopedFsError::ReadLimit { .. } => TransferError::FileTooLarge { limit },
                other => scoped_error(other),
            })?;
        let observed = transfer_version(read.version);
        if observed.size != expected.len
            || expected.version.is_some_and(|expected| {
                expected
                    .modified_ns
                    .is_some_and(|mtime| observed.modified_ns != Some(mtime))
                    || expected
                        .content_hash
                        .is_some_and(|hash| observed.content_hash != Some(hash))
            })
        {
            return Err(TransferError::SourceChanged(path.to_string()));
        }
        Ok(read.bytes)
    }

    fn create_dir(&self, path: &ScopedPath) -> Result<CreateDirResult, TransferError> {
        let mut current = ScopedPath::root();
        let mut leaf_created = false;
        for component in path.components() {
            current = current
                .join_name(
                    component.as_ref(),
                    self.platform,
                    ScopedPath::DEFAULT_MAX_BYTES,
                )
                .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
            let created = match self.scoped.create_dir(&current) {
                Ok(created) => created,
                Err(error) if current == *path => {
                    if let Some(existing) = TransferEndpoint::stat(self, path)? {
                        return Ok(CreateDirResult::Conflict(existing));
                    }
                    return Err(scoped_error(error));
                }
                Err(error) => return Err(scoped_error(error)),
            };
            if current == *path {
                leaf_created = created;
            }
        }
        if leaf_created {
            Ok(CreateDirResult::Created)
        } else {
            let existing =
                TransferEndpoint::stat(self, path)?.ok_or(TransferError::DestinationChanged)?;
            Ok(CreateDirResult::Conflict(existing))
        }
    }

    fn overwrite_allowed(&self, path: &ScopedPath) -> bool {
        !self.protected.iter().any(|protected| {
            protected.collision_key(self.platform) == path.collision_key(self.platform)
        }) && !self.dynamic_path_protected(path)
            && !self
                .publication_gate
                .is_dirty(&self.root.join(path.to_path_buf()))
    }

    fn display_path(&self, path: &ScopedPath) -> robotou_core::TransferPath {
        robotou_core::TransferPath::Local(self.root.join(path.to_path_buf()))
    }

    fn commit_file(
        &self,
        path: &ScopedPath,
        bytes: &[u8],
        expected: Option<TransferTargetVersion>,
        limit: u64,
    ) -> Result<CommitResult, TransferError> {
        self.commit_file_with_hooks(path, bytes, expected, limit, || {}, || {})
    }
}

impl LocalEndpoint {
    fn commit_file_with_hooks(
        &self,
        path: &ScopedPath,
        bytes: &[u8],
        expected: Option<TransferTargetVersion>,
        limit: u64,
        after_staging: impl FnOnce(),
        after_admission: impl FnOnce(),
    ) -> Result<CommitResult, TransferError> {
        if bytes.len() as u64 > limit {
            return Err(TransferError::FileTooLarge { limit });
        }
        let mut staging = self
            .scoped
            .open_sibling_staging(path)
            .map_err(scoped_error)?;
        staging.file_mut().write_all(bytes)?;
        after_staging();
        let creating = expected.is_none();
        let base = match expected {
            None => CheckedCommitBase::New,
            Some(expected) => CheckedCommitBase::Version(scoped_version(expected)?),
        };
        let destination = self.root.join(path.to_path_buf());
        match staging.commit_checked_admitted(
            base,
            usize::try_from(limit).unwrap_or(usize::MAX),
            || {
                if self.dynamic_path_protected(path) {
                    return None;
                }
                let admission = self.publication_gate.admit(&destination)?;
                after_admission();
                Some(admission)
            },
        ) {
            Ok(_) => Ok(CommitResult::Committed),
            Err(CheckedCommitError::Conflict) if creating => {
                match TransferEndpoint::stat(self, path)? {
                    Some(existing) => Ok(CommitResult::Conflict(existing)),
                    None => Err(TransferError::DestinationChanged),
                }
            }
            Err(CheckedCommitError::Conflict) => Err(TransferError::DestinationChanged),
            Err(CheckedCommitError::AdmissionDenied) => match TransferEndpoint::stat(self, path)? {
                Some(existing) => Ok(CommitResult::Conflict(existing)),
                None => Err(TransferError::ProtectedDestination),
            },
            Err(CheckedCommitError::Fs(error)) => Err(scoped_error(error)),
        }
    }

    fn existing_name(&self, path: &ScopedPath) -> Result<String, TransferError> {
        let requested = path
            .file_name()
            .ok_or_else(|| TransferError::UnsafePath("destination root has no leaf name".into()))?;
        let parent = ScopedPath::from_names(
            path.components()
                .take(path.components().len().saturating_sub(1)),
            self.platform,
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
        let cancelled = || {
            self.cancellation
                .as_ref()
                .is_some_and(|cancellation| cancellation.requested())
        };
        let cached_exact = {
            let mut cache = self
                .name_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !cache.contains_key(&parent) {
                let recovery = match self
                    .scoped
                    .list_detailed_interruptible(&parent, 100_000, &cancelled)
                {
                    Ok(listed)
                        if listed.complete
                            && !listed
                                .items
                                .iter()
                                .any(|item| matches!(item, ScopedListItem::Error { .. })) =>
                    {
                        CachedNames::Complete(
                            listed
                                .items
                                .into_iter()
                                .filter_map(|item| match item {
                                    ScopedListItem::Entry(entry) => Some(entry.name),
                                    ScopedListItem::Error { .. } => None,
                                })
                                .collect(),
                        )
                    }
                    Ok(_) if cancelled() => {
                        return Err(TransferError::Io(
                            "destination name recovery was cancelled".into(),
                        ));
                    }
                    Err(error) if cancelled() => return Err(scoped_error(error)),
                    Ok(_) | Err(_) => CachedNames::Unavailable,
                };
                cache.insert(parent.clone(), recovery);
            }
            match cache.get(&parent) {
                Some(CachedNames::Complete(names)) => Some(names.contains(requested)),
                Some(CachedNames::Unavailable) | None => None,
            }
        };
        match cached_exact {
            Some(true) | None => Ok(requested.to_owned()),
            Some(false) => self
                .scoped
                .existing_name_interruptible(path, &cancelled)
                .map_err(scoped_error),
        }
    }

    fn dynamic_path_protected(&self, path: &ScopedPath) -> bool {
        let Some(protected) = &self.dynamic_protected else {
            return false;
        };
        let candidate = normalize_local_path(&self.root.join(path.to_path_buf()));
        protected
            .read()
            .map(|paths| {
                paths
                    .iter()
                    .any(|protected| normalize_local_path(protected) == candidate)
            })
            .unwrap_or(true)
    }
}

fn normalize_local_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(mut resolved) = std::fs::canonicalize(existing) {
            for component in suffix.iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        let Some(name) = existing.file_name() else {
            return absolute;
        };
        suffix.push(name.to_owned());
        let Some(parent) = existing.parent() else {
            return absolute;
        };
        existing = parent;
    }
}

fn scoped_error(error: ScopedFsError) -> TransferError {
    match error {
        ScopedFsError::Link { path } => TransferError::UnsafePath(path),
        ScopedFsError::Special { .. } => TransferError::TypeMismatch,
        ScopedFsError::ReadLimit { limit } => TransferError::FileTooLarge {
            limit: limit as u64,
        },
        ScopedFsError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
            TransferError::NotFound
        }
        other => TransferError::Io(other.to_string()),
    }
}

fn metadata_snapshot(metadata: ScopedMetadata) -> EntrySnapshot {
    let kind = match metadata.kind {
        EntryKind::File => EntryType::RegularFile,
        EntryKind::Directory => EntryType::Directory,
        EntryKind::Link => EntryType::Link,
        EntryKind::Other => EntryType::Special,
    };
    EntrySnapshot {
        kind,
        len: metadata.len,
        version: (kind == EntryType::RegularFile).then(|| TransferTargetVersion {
            size: metadata.len,
            modified_ns: metadata
                .modified
                .map(|seconds| i128::from(seconds) * 1_000_000_000),
            content_hash: None,
        }),
    }
}

fn transfer_version(version: ScopedFileVersion) -> TransferTargetVersion {
    TransferTargetVersion {
        size: version.size,
        modified_ns: version
            .modified
            .map(|seconds| i128::from(seconds) * 1_000_000_000),
        content_hash: Some(version.hash),
    }
}

fn scoped_version(version: TransferTargetVersion) -> Result<ScopedFileVersion, TransferError> {
    let modified = version
        .modified_ns
        .map(|nanoseconds| nanoseconds / 1_000_000_000)
        .map(u32::try_from)
        .transpose()
        .map_err(|_| TransferError::DestinationChanged)?;
    let hash = version
        .content_hash
        .ok_or(TransferError::DestinationChanged)?;
    Ok(ScopedFileVersion {
        size: version.size,
        modified,
        hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::runner::TransferEndpoint;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn path(names: &[&str]) -> ScopedPath {
        ScopedPath::from_names(names, EndpointPlatform::Unix, 1024).unwrap()
    }

    #[test]
    fn copies_bytes_and_creates_empty_folders() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        endpoint.create_dir(&path(&["a", "empty"])).unwrap();
        endpoint
            .commit_file(&path(&["a", "file"]), b"hello", None, 5)
            .unwrap();
        endpoint
            .commit_file(&path(&["日本語.txt"]), b"jp", None, 5)
            .unwrap();
        endpoint
            .commit_file(&path(&["中文.md"]), b"zh", None, 5)
            .unwrap();
        assert!(temp.path().join("a/empty").is_dir());
        assert_eq!(fs::read(temp.path().join("a/file")).unwrap(), b"hello");
        assert_eq!(fs::read(temp.path().join("日本語.txt")).unwrap(), b"jp");
        assert_eq!(fs::read(temp.path().join("中文.md")).unwrap(), b"zh");
    }

    #[test]
    fn inventory_metadata_does_not_read_or_reject_oversized_files() {
        let temp = tempfile::tempdir().unwrap();
        let file = fs::File::create(temp.path().join("large")).unwrap();
        file.set_len(300 * 1024 * 1024).unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let entries = InventorySource::list(&endpoint, &ScopedPath::root(), &|| false)
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.len, 300 * 1024 * 1024);
        assert!(entries[0].1.version.is_some());
        assert_eq!(entries[0].1.version.unwrap().content_hash, None);
    }

    #[cfg(unix)]
    #[test]
    fn listing_preserves_valid_peers_and_reports_invalid_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("good"), b"ok").unwrap();
        fs::write(
            temp.path().join(OsString::from_vec(b"bad\xff".to_vec())),
            b"bad",
        )
        .unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let listing = InventorySource::list(&endpoint, &ScopedPath::root(), &|| false).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].0, "good");
        assert_eq!(listing.issues.len(), 1);
        assert!(listing.complete);
    }

    #[cfg(unix)]
    #[test]
    fn stat_uses_the_requested_hard_link_name_and_ignores_unrelated_link() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), b"same").unwrap();
        fs::hard_link(temp.path().join("a.txt"), temp.path().join("b.txt")).unwrap();
        symlink("a.txt", temp.path().join("unrelated-link")).unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let existing = TransferEndpoint::stat(&endpoint, &path(&["b.txt"]))
            .unwrap()
            .unwrap();
        assert_eq!(existing.path, path(&["b.txt"]));
    }

    #[test]
    fn name_recovery_caches_one_parent_listing_and_is_cancellable() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..20 {
            fs::write(temp.path().join(format!("file-{index}")), b"x").unwrap();
        }
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        TransferEndpoint::stat(&endpoint, &path(&["file-1"])).unwrap();
        TransferEndpoint::stat(&endpoint, &path(&["file-2"])).unwrap();
        assert_eq!(endpoint.name_cache.lock().unwrap().len(), 1);

        let mut cancelled_endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let cancellation = Arc::new(Cancellation::default());
        cancellation.request();
        cancelled_endpoint.set_cancellation(cancellation);
        assert!(matches!(
            TransferEndpoint::stat(&cancelled_endpoint, &path(&["file-3"])),
            Err(TransferError::Io(message)) if message.contains("cancelled")
        ));
    }

    #[test]
    fn unavailable_name_recovery_is_memoized_for_the_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"x").unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        endpoint
            .name_cache
            .lock()
            .unwrap()
            .insert(ScopedPath::root(), CachedNames::Unavailable);
        for _ in 0..2 {
            let existing = TransferEndpoint::stat(&endpoint, &path(&["file"]))
                .unwrap()
                .unwrap();
            assert_eq!(existing.path, path(&["file"]));
        }
        assert!(matches!(
            endpoint.name_cache.lock().unwrap().get(&ScopedPath::root()),
            Some(CachedNames::Unavailable)
        ));
    }

    #[test]
    fn listing_observes_cancellation_during_enumeration() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        for index in 0..100 {
            fs::write(temp.path().join(format!("file-{index}")), b"x").unwrap();
        }
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let polls = AtomicUsize::new(0);
        let listing = InventorySource::list(&endpoint, &ScopedPath::root(), &|| {
            polls.fetch_add(1, Ordering::Relaxed) > 5
        })
        .unwrap();
        assert!(listing.cancelled);
        assert!(!listing.complete);
        assert!(listing.entries.len() < 100);
    }

    #[test]
    fn growth_cap_and_source_change_are_detected() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"12345").unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let original = endpoint.current_snapshot(&path(&["file"])).unwrap();
        assert!(matches!(
            endpoint.read_stable(&path(&["file"]), &original, 4),
            Err(TransferError::FileTooLarge { .. })
        ));
        fs::write(temp.path().join("file"), b"abcde").unwrap();
        assert!(matches!(
            endpoint.read_stable(&path(&["file"]), &original, 5),
            Err(TransferError::SourceChanged(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn checked_overwrite_preserves_existing_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("tool");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let observed = endpoint.current_snapshot(&path(&["tool"])).unwrap().version;
        endpoint
            .commit_file(&path(&["tool"]), b"new", observed, 3)
            .unwrap();
        assert_eq!(
            fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn commit_revalidates_files_that_become_dirty_after_start() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("file");
        fs::write(&target, b"old").unwrap();
        let mut endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let protected = Arc::new(RwLock::new(Vec::new()));
        endpoint.protect_dynamic(Arc::clone(&protected));
        let observed = endpoint.current_snapshot(&path(&["file"])).unwrap().version;
        protected.write().unwrap().push(target.clone());
        assert!(matches!(
            endpoint.commit_file(&path(&["file"]), b"new", observed, 10),
            Ok(CommitResult::Conflict(_))
        ));
        assert_eq!(fs::read(target).unwrap(), b"old");
    }

    #[test]
    fn publication_gate_refuses_an_edit_after_overwrite_authorization() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("file");
        fs::write(&target, b"old").unwrap();
        let mut endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let gate = PublicationGate::default();
        endpoint.set_publication_gate(gate.clone());
        let observed = endpoint.current_snapshot(&path(&["file"])).unwrap().version;
        gate.mark_dirty(&target);
        assert!(matches!(
            endpoint.commit_file(&path(&["file"]), b"new", observed, 10),
            Ok(CommitResult::Conflict(_))
        ));
        assert_eq!(fs::read(target).unwrap(), b"old");
    }

    #[test]
    fn edit_during_staging_is_seen_before_publication_admission() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("file");
        fs::write(&target, b"old").unwrap();
        let mut endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let gate = PublicationGate::default();
        endpoint.set_publication_gate(gate.clone());
        let observed = endpoint.current_snapshot(&path(&["file"])).unwrap().version;
        assert!(matches!(
            endpoint.commit_file_with_hooks(
                &path(&["file"]),
                b"new",
                observed,
                10,
                || gate.mark_dirty(&target),
                || {},
            ),
            Ok(CommitResult::Conflict(_))
        ));
        assert_eq!(fs::read(target).unwrap(), b"old");
    }

    #[test]
    fn edit_between_admission_and_publication_waits_for_the_atomic_publish() {
        use std::sync::mpsc;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("file");
        fs::write(&target, b"old").unwrap();
        let mut endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let gate = PublicationGate::default();
        endpoint.set_publication_gate(gate.clone());
        let observed = endpoint.current_snapshot(&path(&["file"])).unwrap().version;
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut edit = None;
        endpoint
            .commit_file_with_hooks(
                &path(&["file"]),
                b"new",
                observed,
                10,
                || {},
                || {
                    let edit_gate = gate.clone();
                    let edit_target = target.clone();
                    edit = Some(std::thread::spawn(move || {
                        started_tx.send(()).unwrap();
                        edit_gate.mark_dirty(&edit_target);
                        done_tx.send(()).unwrap();
                    }));
                    started_rx.recv().unwrap();
                    assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
                },
            )
            .unwrap();
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        edit.unwrap().join().unwrap();
        assert_eq!(fs::read(target).unwrap(), b"new");
        assert!(gate.admit(temp.path().join("file").as_path()).is_none());
    }

    #[test]
    fn failed_checked_staging_preserves_original_and_cleans_temp() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"old").unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let stale = TransferTargetVersion {
            size: 3,
            modified_ns: None,
            content_hash: Some(1),
        };
        assert!(matches!(
            endpoint.commit_file(&path(&["file"]), b"new", Some(stale), 10),
            Err(TransferError::DestinationChanged)
        ));
        assert_eq!(fs::read(temp.path().join("file")).unwrap(), b"old");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn same_size_and_timestamp_cannot_hide_changed_destination() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"one").unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let observed = endpoint
            .current_snapshot(&path(&["file"]))
            .unwrap()
            .version
            .unwrap();
        fs::write(temp.path().join("file"), b"two").unwrap();
        assert!(matches!(
            endpoint.commit_file(&path(&["file"]), b"new", Some(observed), 10),
            Err(TransferError::DestinationChanged)
        ));
    }

    #[test]
    fn type_mismatch_and_links_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("dir")).unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        assert!(matches!(
            endpoint.commit_file(&path(&["dir"]), b"x", None, 10),
            Err(TransferError::TypeMismatch)
        ));
        #[cfg(unix)]
        {
            fs::write(temp.path().join("real"), b"secret").unwrap();
            symlink("real", temp.path().join("link")).unwrap();
            assert!(matches!(
                endpoint.read_stable(
                    &path(&["link"]),
                    &EntrySnapshot {
                        kind: EntryType::RegularFile,
                        len: 6,
                        version: None
                    },
                    10
                ),
                Err(TransferError::UnsafePath(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_roots_never_open_through_links() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("real")).unwrap();
        symlink(temp.path().join("real"), temp.path().join("alias")).unwrap();
        assert!(matches!(
            LocalEndpoint::open(&temp.path().join("alias/child")),
            Err(TransferError::UnsafePath(_))
        ));
        assert!(matches!(
            LocalEndpoint::open(&temp.path().join("alias")),
            Err(TransferError::UnsafePath(_))
        ));
    }
}
