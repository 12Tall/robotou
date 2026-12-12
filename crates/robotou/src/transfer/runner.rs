use super::conflict::{ConflictAction, ConflictDecisionChannel, ConflictPolicy};
use super::destination::{compatible_target, DestinationPlan};
use super::inventory::InventoryReport;
use super::progress::{Cancellation, TransferProgress};
use super::{EntryDisposition, EntrySnapshot, EntryType, TransferError};
use robotou_core::scoped_fs::ScopedPath;
use robotou_core::{
    TransferCollisionPolicy, TransferConflict, TransferConflictGeneration, TransferConflictId,
    TransferConflictRef, TransferFileOutcome, TransferJobRef, TransferPath, TransferTargetKind,
    TransferTargetVersion,
};
use std::path::PathBuf;

/// Implement this trait for the remote adapter using scoped host operations and lifecycle permits.
/// Implementations must bound each read/write, reject links and path escapes, and never retry an
/// unknown commit outcome. The runner intentionally has no access to a raw remote backend.
pub(crate) trait TransferEndpoint {
    fn stat(&self, path: &ScopedPath) -> Result<Option<ExistingEntry>, TransferError>;
    fn read_stable(
        &self,
        path: &ScopedPath,
        expected: &EntrySnapshot,
        limit: u64,
    ) -> Result<Vec<u8>, TransferError>;
    fn create_dir(&self, path: &ScopedPath) -> Result<CreateDirResult, TransferError>;
    fn commit_file(
        &self,
        path: &ScopedPath,
        bytes: &[u8],
        expected: Option<TransferTargetVersion>,
        limit: u64,
    ) -> Result<CommitResult, TransferError>;
    fn overwrite_allowed(&self, _path: &ScopedPath) -> bool {
        true
    }
    fn display_path(&self, path: &ScopedPath) -> TransferPath {
        TransferPath::Local(PathBuf::from(path.to_string()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExistingEntry {
    pub path: ScopedPath,
    pub snapshot: EntrySnapshot,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CreateDirResult {
    Created,
    ExistingExact,
    Conflict(ExistingEntry),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CommitResult {
    Committed,
    Conflict(ExistingEntry),
}

pub(crate) struct RunnerConfig {
    pub job: TransferJobRef,
    pub collision_policy: TransferCollisionPolicy,
    pub file_limit: u64,
}

pub(crate) fn run_transfer(
    source: &dyn TransferEndpoint,
    destination: &dyn TransferEndpoint,
    inventory: &InventoryReport,
    plan: &DestinationPlan,
    decisions: &mut dyn ConflictDecisionChannel,
    cancellation: &Cancellation,
    config: RunnerConfig,
) -> Result<TransferProgress, TransferError> {
    if !inventory.complete() || !plan.collisions.is_empty() {
        return Err(TransferError::UnsafePath(
            "writes require a complete, collision-free inventory".to_owned(),
        ));
    }
    let mut progress = TransferProgress::new(inventory.regular_files, true);
    progress.skipped_git = inventory.skipped_git;
    progress.skipped_links = inventory.skipped_links;
    progress.skipped_special = inventory.skipped_special;
    let mut policy = ConflictPolicy::new(config.job, config.collision_policy);
    let mut failed_directories: Vec<(usize, ScopedPath)> = Vec::new();
    let mut skipped_directories: Vec<(usize, ScopedPath)> = Vec::new();
    let mut stop = false;

    for mapped in &plan.entries {
        let entry = &inventory.entries[mapped.entry];
        if cancellation.requested() || stop {
            progress.stopping_after_current_file = true;
            break;
        }
        if entry.disposition != EntryDisposition::Copy {
            continue;
        }
        if skipped_directories.iter().any(|(root, parent)| {
            *root == entry.root
                && (parent.collision_key(robotou_core::scoped_fs::EndpointPlatform::Unix)
                    == entry
                        .relative
                        .collision_key(robotou_core::scoped_fs::EndpointPlatform::Unix)
                    || parent.is_ancestor_of(
                        &entry.relative,
                        robotou_core::scoped_fs::EndpointPlatform::Unix,
                    ))
        }) {
            if entry.snapshot.kind == EntryType::RegularFile {
                progress.account(TransferFileOutcome::Skipped, 0);
                decisions.progress(None, None, progress.counts, progress.completed_bytes);
            }
            continue;
        }
        if failed_directories.iter().any(|(root, parent)| {
            *root == entry.root
                && (parent.collision_key(robotou_core::scoped_fs::EndpointPlatform::Unix)
                    == entry
                        .relative
                        .collision_key(robotou_core::scoped_fs::EndpointPlatform::Unix)
                    || parent.is_ancestor_of(
                        &entry.relative,
                        robotou_core::scoped_fs::EndpointPlatform::Unix,
                    ))
        }) {
            if entry.snapshot.kind == EntryType::RegularFile {
                progress.account(TransferFileOutcome::NotStarted, 0);
                decisions.progress(None, None, progress.counts, progress.completed_bytes);
            }
            continue;
        }

        match entry.snapshot.kind {
            EntryType::Directory => {
                decisions.progress(
                    Some(source.display_path(&entry.source)),
                    None,
                    progress.counts,
                    progress.completed_bytes,
                );
                let mut directory_skipped = false;
                let mut directory_created = false;
                let target = destination.stat(&mapped.path);
                let result = match target {
                    Ok(Some(existing)) if existing.snapshot.kind == EntryType::Directory => Ok(()),
                    Ok(Some(existing)) => {
                        let action = resolve_conflict(
                            &mut policy,
                            decisions,
                            source,
                            destination,
                            entry,
                            &existing.path,
                            &existing.snapshot,
                            false,
                        );
                        match action {
                            ConflictAction::Cancel | ConflictAction::RejectedReply => {
                                stop = true;
                                Ok(())
                            }
                            ConflictAction::Skip => {
                                directory_skipped = true;
                                progress.directories_skipped += 1;
                                skipped_directories.push((entry.root, entry.relative.clone()));
                                Ok(())
                            }
                            ConflictAction::Overwrite(_) | ConflictAction::MergeDirectory => {
                                Err(TransferError::TypeMismatch)
                            }
                        }
                    }
                    Ok(None) => match destination.create_dir(&mapped.path) {
                        Ok(CreateDirResult::Created) => {
                            directory_created = true;
                            Ok(())
                        }
                        Ok(CreateDirResult::ExistingExact) => Ok(()),
                        Ok(CreateDirResult::Conflict(existing)) => {
                            match resolve_conflict(
                                &mut policy,
                                decisions,
                                source,
                                destination,
                                entry,
                                &existing.path,
                                &existing.snapshot,
                                true,
                            ) {
                                ConflictAction::MergeDirectory
                                    if existing.snapshot.kind == EntryType::Directory =>
                                {
                                    Ok(())
                                }
                                ConflictAction::Skip => {
                                    directory_skipped = true;
                                    progress.directories_skipped += 1;
                                    skipped_directories.push((entry.root, entry.relative.clone()));
                                    Ok(())
                                }
                                ConflictAction::Cancel | ConflictAction::RejectedReply => {
                                    stop = true;
                                    Ok(())
                                }
                                ConflictAction::Overwrite(_) | ConflictAction::MergeDirectory => {
                                    Err(TransferError::TypeMismatch)
                                }
                            }
                        }
                        Err(error) => Err(error),
                    },
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    let fatal = matches!(
                        &error,
                        TransferError::ConnectionLost | TransferError::UnknownWriteResult
                    );
                    progress.errors.push(error.to_string());
                    failed_directories.push((entry.root, entry.relative.clone()));
                    stop |= fatal;
                } else if !stop && !directory_skipped {
                    progress.directories_succeeded += 1;
                    if directory_created {
                        progress.directories_created += 1;
                    }
                }
                decisions.progress(None, None, progress.counts, progress.completed_bytes);
            }
            EntryType::RegularFile => {
                decisions.progress(
                    Some(source.display_path(&entry.source)),
                    Some(entry.snapshot.len),
                    progress.counts,
                    progress.completed_bytes,
                );
                let outcome = run_file(
                    source,
                    destination,
                    entry,
                    &mapped.path,
                    decisions,
                    cancellation,
                    &mut policy,
                    config.file_limit,
                );
                match outcome {
                    FileRun::Outcome(outcome, error) => {
                        let bytes = if outcome == TransferFileOutcome::Copied {
                            entry.snapshot.len
                        } else {
                            0
                        };
                        progress.account(outcome, bytes);
                        if let Some(error) = error {
                            progress.errors.push(error.to_string());
                        }
                        decisions.progress(None, None, progress.counts, progress.completed_bytes);
                    }
                    FileRun::Stop(outcome, error) => {
                        progress.account(outcome, 0);
                        if let Some(error) = error {
                            progress.errors.push(error.to_string());
                        }
                        decisions.progress(None, None, progress.counts, progress.completed_bytes);
                        stop = true;
                    }
                }
            }
            EntryType::Link | EntryType::Junction | EntryType::Special => {}
        }
    }
    if stop || cancellation.requested() {
        progress.stopping_after_current_file = true;
    }
    progress.finish_unstarted();
    Ok(progress)
}

enum FileRun {
    Outcome(TransferFileOutcome, Option<TransferError>),
    Stop(TransferFileOutcome, Option<TransferError>),
}

#[allow(clippy::too_many_arguments)]
fn run_file(
    source: &dyn TransferEndpoint,
    destination: &dyn TransferEndpoint,
    entry: &super::InventoryEntry,
    target_path: &ScopedPath,
    decisions: &mut dyn ConflictDecisionChannel,
    cancellation: &Cancellation,
    policy: &mut ConflictPolicy,
    limit: u64,
) -> FileRun {
    let mut force_prompt = false;
    loop {
        let target = match destination.stat(target_path) {
            Ok(target) => target,
            Err(error) => return classify_error(error),
        };
        let expected = match target {
            None => None,
            Some(existing) if existing.snapshot.kind != EntryType::RegularFile => {
                let action = resolve_conflict(
                    policy,
                    decisions,
                    source,
                    destination,
                    entry,
                    &existing.path,
                    &existing.snapshot,
                    false,
                );
                return match action {
                    ConflictAction::Cancel | ConflictAction::RejectedReply => {
                        FileRun::Stop(TransferFileOutcome::NotStarted, None)
                    }
                    ConflictAction::Skip
                    | ConflictAction::Overwrite(_)
                    | ConflictAction::MergeDirectory => {
                        FileRun::Outcome(TransferFileOutcome::Skipped, None)
                    }
                };
            }
            Some(existing) => match resolve_conflict(
                policy,
                decisions,
                source,
                destination,
                entry,
                &existing.path,
                &existing.snapshot,
                force_prompt,
            ) {
                ConflictAction::Overwrite(version) => Some(version),
                ConflictAction::Skip => {
                    return FileRun::Outcome(TransferFileOutcome::Skipped, None)
                }
                ConflictAction::Cancel
                | ConflictAction::RejectedReply
                | ConflictAction::MergeDirectory => {
                    return FileRun::Stop(TransferFileOutcome::NotStarted, None)
                }
            },
        };
        if cancellation.requested() {
            return FileRun::Stop(TransferFileOutcome::NotStarted, None);
        }
        let bytes = match source.read_stable(&entry.source, &entry.snapshot, limit) {
            Ok(bytes) => bytes,
            Err(error) => return classify_error(error),
        };
        match destination.commit_file(target_path, &bytes, expected, limit) {
            Ok(CommitResult::Committed) => {
                return FileRun::Outcome(TransferFileOutcome::Copied, None)
            }
            Ok(CommitResult::Conflict(existing)) => {
                force_prompt = true;
                policy.invalidate_prompt();
                match resolve_conflict(
                    policy,
                    decisions,
                    source,
                    destination,
                    entry,
                    &existing.path,
                    &existing.snapshot,
                    true,
                ) {
                    ConflictAction::Overwrite(version) => {
                        match destination.commit_file(target_path, &bytes, Some(version), limit) {
                            Ok(CommitResult::Committed) => {
                                return FileRun::Outcome(TransferFileOutcome::Copied, None)
                            }
                            Ok(CommitResult::Conflict(_)) => continue,
                            Err(error) => return classify_error(error),
                        }
                    }
                    ConflictAction::Skip => {
                        return FileRun::Outcome(TransferFileOutcome::Skipped, None)
                    }
                    ConflictAction::Cancel
                    | ConflictAction::RejectedReply
                    | ConflictAction::MergeDirectory => {
                        return FileRun::Stop(TransferFileOutcome::NotStarted, None)
                    }
                }
            }
            Err(TransferError::DestinationChanged) => {
                force_prompt = true;
                policy.invalidate_prompt();
            }
            Err(error) => return classify_error(error),
        }
    }
}

fn classify_error(error: TransferError) -> FileRun {
    match error {
        TransferError::ConnectionLost => FileRun::Stop(TransferFileOutcome::Failed, Some(error)),
        TransferError::UnknownWriteResult => {
            FileRun::Stop(TransferFileOutcome::OutcomeUnknown, Some(error))
        }
        _ => FileRun::Outcome(TransferFileOutcome::Failed, Some(error)),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_conflict(
    policy: &mut ConflictPolicy,
    decisions: &mut dyn ConflictDecisionChannel,
    source: &dyn TransferEndpoint,
    destination: &dyn TransferEndpoint,
    entry: &super::InventoryEntry,
    target_path: &ScopedPath,
    existing: &EntrySnapshot,
    force_prompt: bool,
) -> ConflictAction {
    let target_kind = match existing.kind {
        EntryType::RegularFile => TransferTargetKind::RegularFile,
        EntryType::Directory => TransferTargetKind::Directory,
        _ => TransferTargetKind::Other,
    };
    policy.resolve(
        TransferConflict {
            job: TransferJobRef {
                id: robotou_core::TransferJobId(0),
                generation: robotou_core::TransferJobGeneration(0),
            },
            conflict: TransferConflictRef {
                id: TransferConflictId(0),
                generation: TransferConflictGeneration(0),
            },
            source: source.display_path(&entry.source),
            target: destination.display_path(target_path),
            target_kind,
            observed_version: existing.version,
            overwrite_allowed: compatible_target(entry.snapshot.kind, existing.kind)
                && destination.overwrite_allowed(target_path),
        },
        decisions,
        force_prompt,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::conflict::ConflictDecisionChannel;
    use crate::transfer::destination::{DestinationCollision, PlannedDestination};
    use crate::transfer::{EntryDisposition, InventoryEntry, RootSpec};
    use robotou_core::scoped_fs::EndpointPlatform;
    use robotou_core::{
        TransferConflictDecision, TransferConflictReply, TransferCounts, TransferJobGeneration,
        TransferJobId,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};

    fn path(names: &[&str]) -> ScopedPath {
        ScopedPath::from_names(names, EndpointPlatform::Unix, 1024).unwrap()
    }
    fn version(bytes: &[u8]) -> TransferTargetVersion {
        TransferTargetVersion {
            size: bytes.len() as u64,
            modified_ns: Some(1),
            content_hash: Some(robotou_server::proto::fnv1a(bytes)),
        }
    }
    fn snapshot(bytes: &[u8]) -> EntrySnapshot {
        EntrySnapshot {
            kind: EntryType::RegularFile,
            len: bytes.len() as u64,
            version: Some(version(bytes)),
        }
    }

    struct FakeEndpoint<'a> {
        files: RefCell<HashMap<String, Vec<u8>>>,
        dirs: RefCell<Vec<String>>,
        started: RefCell<Vec<String>>,
        active: Cell<usize>,
        max_active: Cell<usize>,
        cancel_on_read: Option<&'a Cancellation>,
        read_error: RefCell<HashMap<String, TransferError>>,
        commit_error: RefCell<HashMap<String, TransferError>>,
        create_error: RefCell<HashMap<String, TransferError>>,
        create_result: RefCell<HashMap<String, CreateDirResult>>,
        case_insensitive: Cell<bool>,
    }
    impl<'a> FakeEndpoint<'a> {
        fn new(files: &[(&str, &[u8])]) -> Self {
            Self {
                files: RefCell::new(
                    files
                        .iter()
                        .map(|(p, b)| ((*p).to_owned(), b.to_vec()))
                        .collect(),
                ),
                dirs: RefCell::new(Vec::new()),
                started: RefCell::new(Vec::new()),
                active: Cell::new(0),
                max_active: Cell::new(0),
                cancel_on_read: None,
                read_error: RefCell::new(HashMap::new()),
                commit_error: RefCell::new(HashMap::new()),
                create_error: RefCell::new(HashMap::new()),
                create_result: RefCell::new(HashMap::new()),
                case_insensitive: Cell::new(false),
            }
        }

        fn case_insensitive(self) -> Self {
            self.case_insensitive.set(true);
            self
        }

        fn existing_key(&self, path: &ScopedPath) -> Option<String> {
            let wanted = path.to_string();
            self.files
                .borrow()
                .keys()
                .find(|name| {
                    **name == wanted
                        || (self.case_insensitive.get() && name.eq_ignore_ascii_case(&wanted))
                })
                .cloned()
        }
    }
    impl TransferEndpoint for FakeEndpoint<'_> {
        fn stat(&self, path: &ScopedPath) -> Result<Option<ExistingEntry>, TransferError> {
            let requested = path.to_string();
            let existing = if self.files.borrow().contains_key(&requested) {
                requested
            } else {
                return Ok(None);
            };
            let actual = ScopedPath::from_names(
                existing.split('/'),
                EndpointPlatform::Unix,
                ScopedPath::DEFAULT_MAX_BYTES,
            )
            .unwrap();
            Ok(self.files.borrow().get(&existing).map(|b| ExistingEntry {
                path: actual,
                snapshot: snapshot(b),
            }))
        }
        fn read_stable(
            &self,
            path: &ScopedPath,
            expected: &EntrySnapshot,
            limit: u64,
        ) -> Result<Vec<u8>, TransferError> {
            self.started.borrow_mut().push(path.to_string());
            let active = self.active.get() + 1;
            self.active.set(active);
            self.max_active.set(self.max_active.get().max(active));
            if let Some(cancel) = self.cancel_on_read {
                cancel.request();
            }
            let result = if let Some(error) = self.read_error.borrow_mut().remove(&path.to_string())
            {
                Err(error)
            } else {
                let bytes = self.files.borrow().get(&path.to_string()).cloned().unwrap();
                if bytes.len() as u64 > limit {
                    Err(TransferError::FileTooLarge { limit })
                } else if snapshot(&bytes) != *expected {
                    Err(TransferError::SourceChanged(path.to_string()))
                } else {
                    Ok(bytes)
                }
            };
            self.active.set(self.active.get() - 1);
            result
        }
        fn create_dir(&self, path: &ScopedPath) -> Result<CreateDirResult, TransferError> {
            if let Some(error) = self.create_error.borrow_mut().remove(&path.to_string()) {
                return Err(error);
            }
            if let Some(result) = self.create_result.borrow_mut().remove(&path.to_string()) {
                return Ok(result);
            }
            self.dirs.borrow_mut().push(path.to_string());
            Ok(CreateDirResult::Created)
        }
        fn commit_file(
            &self,
            path: &ScopedPath,
            bytes: &[u8],
            expected: Option<TransferTargetVersion>,
            _limit: u64,
        ) -> Result<CommitResult, TransferError> {
            if let Some(error) = self.commit_error.borrow_mut().remove(&path.to_string()) {
                return Err(error);
            }
            let existing = self.existing_key(path);
            let current = existing
                .as_ref()
                .and_then(|name| self.files.borrow().get(name).map(|b| version(b)));
            if current != expected {
                if let Some(existing) = existing.as_ref() {
                    let actual = ScopedPath::from_names(
                        existing.split('/'),
                        EndpointPlatform::Unix,
                        ScopedPath::DEFAULT_MAX_BYTES,
                    )
                    .unwrap();
                    let snapshot = snapshot(self.files.borrow().get(existing).unwrap());
                    return Ok(CommitResult::Conflict(ExistingEntry {
                        path: actual,
                        snapshot,
                    }));
                }
                return Err(TransferError::DestinationChanged);
            }
            let key = existing.unwrap_or_else(|| path.to_string());
            self.files.borrow_mut().insert(key, bytes.to_vec());
            Ok(CommitResult::Committed)
        }
    }

    struct Decisions<'a> {
        replies: VecDeque<(TransferConflictDecision, bool)>,
        cancel: Option<&'a Cancellation>,
    }
    impl ConflictDecisionChannel for Decisions<'_> {
        fn decide(&mut self, conflict: &TransferConflict) -> Option<TransferConflictReply> {
            if let Some(cancel) = self.cancel {
                cancel.request();
            }
            let (decision, apply_to_all) = self
                .replies
                .pop_front()
                .unwrap_or((TransferConflictDecision::Overwrite, false));
            Some(TransferConflictReply {
                job: conflict.job,
                conflict: conflict.conflict,
                decision,
                apply_to_all,
            })
        }
    }

    fn fixture() -> (InventoryReport, DestinationPlan) {
        let files = [("root/a", b"a".as_slice()), ("root/b", b"bb".as_slice())];
        let entries: Vec<_> = files
            .iter()
            .map(|(name, bytes)| InventoryEntry {
                root: 0,
                source: path(&name.split('/').collect::<Vec<_>>()),
                relative: path(&[name.rsplit('/').next().unwrap()]),
                snapshot: snapshot(bytes),
                disposition: EntryDisposition::Copy,
            })
            .collect();
        (
            InventoryReport {
                roots: vec![RootSpec {
                    path: path(&["root"]),
                    basename: "root".into(),
                }],
                regular_files: 2,
                regular_file_bytes: 3,
                entries,
                ..InventoryReport::default()
            },
            DestinationPlan {
                entries: vec![
                    PlannedDestination {
                        entry: 0,
                        path: path(&["out", "a"]),
                    },
                    PlannedDestination {
                        entry: 1,
                        path: path(&["out", "b"]),
                    },
                ],
                collisions: Vec::<DestinationCollision>::new(),
            },
        )
    }
    fn config() -> RunnerConfig {
        RunnerConfig {
            job: TransferJobRef {
                id: TransferJobId(1),
                generation: TransferJobGeneration(1),
            },
            collision_policy: TransferCollisionPolicy::Ask,
            file_limit: 10,
        }
    }

    #[test]
    fn sequential_runner_preserves_order_identity_and_never_buffers_a_folder() {
        let (inventory, plan) = fixture();
        let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        let destination = FakeEndpoint::new(&[]);
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!(&*source.started.borrow(), &["root/a", "root/b"]);
        assert_eq!(source.max_active.get(), 1);
        assert_eq!(destination.files.borrow().get("out/b").unwrap(), b"bb");
        assert_eq!(progress.counts.copied, 2);
    }

    #[test]
    fn no_replace_creation_turns_a_filesystem_alias_into_a_named_conflict() {
        struct Recording {
            targets: Vec<TransferPath>,
        }
        impl ConflictDecisionChannel for Recording {
            fn decide(&mut self, conflict: &TransferConflict) -> Option<TransferConflictReply> {
                self.targets.push(conflict.target.clone());
                Some(TransferConflictReply {
                    job: conflict.job,
                    conflict: conflict.conflict,
                    decision: TransferConflictDecision::Skip,
                    apply_to_all: false,
                })
            }
        }

        let (inventory, mut plan) = fixture();
        plan.entries[0].path = path(&["out", "Readme"]);
        plan.entries[1].path = path(&["out", "README"]);
        let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        let destination = FakeEndpoint::new(&[]).case_insensitive();
        let mut recording = Recording { targets: vec![] };
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut recording,
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!((progress.counts.copied, progress.counts.skipped), (1, 1));
        assert_eq!(
            recording.targets,
            [TransferPath::Local(PathBuf::from("out/Readme"))]
        );
        assert_eq!(destination.files.borrow().len(), 1);
    }

    #[test]
    fn file_and_byte_progress_is_emitted_at_every_file_boundary() {
        struct Recording {
            updates: Vec<(Option<TransferPath>, Option<u64>, TransferCounts, u64)>,
        }
        impl ConflictDecisionChannel for Recording {
            fn decide(&mut self, _conflict: &TransferConflict) -> Option<TransferConflictReply> {
                None
            }

            fn progress(
                &mut self,
                current: Option<TransferPath>,
                current_size: Option<u64>,
                counts: TransferCounts,
                completed_bytes: u64,
            ) {
                self.updates
                    .push((current, current_size, counts, completed_bytes));
            }
        }

        let (inventory, plan) = fixture();
        let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        let destination = FakeEndpoint::new(&[]);
        let mut recording = Recording { updates: vec![] };
        run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut recording,
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!(recording.updates.len(), 4);
        assert_eq!(recording.updates[0].1, Some(1));
        assert_eq!(recording.updates[1].2.copied, 1);
        assert_eq!(recording.updates[1].3, 1);
        assert_eq!(recording.updates[2].1, Some(2));
        assert_eq!(recording.updates[3].2.copied, 2);
        assert_eq!(recording.updates[3].3, 3);
    }

    #[test]
    fn cancel_before_first_during_active_and_while_awaiting_conflict_starts_no_later_file() {
        let (inventory, plan) = fixture();
        let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        let destination = FakeEndpoint::new(&[]);
        let before = Cancellation::default();
        before.request();
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &before,
            config(),
        )
        .unwrap();
        assert_eq!(progress.counts.not_started, 2);
        assert!(source.started.borrow().is_empty());

        let during = Cancellation::default();
        let mut source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        source.cancel_on_read = Some(&during);
        let destination = FakeEndpoint::new(&[]);
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &during,
            config(),
        )
        .unwrap();
        assert_eq!(
            (progress.counts.copied, progress.counts.not_started),
            (1, 1)
        );
        assert_eq!(&*source.started.borrow(), &["root/a"]);

        let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        let destination = FakeEndpoint::new(&[("out/a", b"old")]);
        let awaiting = Cancellation::default();
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: Some(&awaiting),
            },
            &awaiting,
            config(),
        )
        .unwrap();
        assert_eq!(progress.counts.not_started, 2);
        assert!(source.started.borrow().is_empty());
    }

    #[test]
    fn ordinary_failures_continue_but_connection_loss_and_unknown_commit_stop() {
        let (inventory, plan) = fixture();
        let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
        source
            .read_error
            .borrow_mut()
            .insert("root/a".into(), TransferError::Io("denied".into()));
        let destination = FakeEndpoint::new(&[]);
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!((progress.counts.failed, progress.counts.copied), (1, 1));
        assert_eq!(progress.errors.len(), 1);

        let source = FakeEndpoint::new(&[("root/a", b"changed"), ("root/b", b"bb")]);
        let destination = FakeEndpoint::new(&[]);
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!((progress.counts.failed, progress.counts.copied), (1, 1));
        assert!(progress.errors[0].contains("source changed"));

        for (error, failed, unknown) in [
            (TransferError::ConnectionLost, 1, 0),
            (TransferError::UnknownWriteResult, 0, 1),
        ] {
            let source = FakeEndpoint::new(&[("root/a", b"a"), ("root/b", b"bb")]);
            let destination = FakeEndpoint::new(&[]);
            destination
                .commit_error
                .borrow_mut()
                .insert("out/a".into(), error);
            let progress = run_transfer(
                &source,
                &destination,
                &inventory,
                &plan,
                &mut Decisions {
                    replies: VecDeque::new(),
                    cancel: None,
                },
                &Cancellation::default(),
                config(),
            )
            .unwrap();
            assert_eq!(
                (
                    progress.counts.failed,
                    progress.counts.outcome_unknown,
                    progress.counts.not_started
                ),
                (failed, unknown, 1)
            );
        }
    }

    #[test]
    fn empty_roots_distinguish_success_failure_and_cancellation() {
        let directory = EntrySnapshot {
            kind: EntryType::Directory,
            len: 0,
            version: None,
        };
        let inventory = InventoryReport {
            roots: vec![RootSpec {
                path: path(&["empty"]),
                basename: "empty".into(),
            }],
            entries: vec![InventoryEntry {
                root: 0,
                source: path(&["empty"]),
                relative: ScopedPath::root(),
                snapshot: directory,
                disposition: EntryDisposition::Copy,
            }],
            ..InventoryReport::default()
        };
        let plan = DestinationPlan {
            entries: vec![PlannedDestination {
                entry: 0,
                path: path(&["out", "empty"]),
            }],
            collisions: vec![],
        };
        let source = FakeEndpoint::new(&[]);
        let destination = FakeEndpoint::new(&[]);
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert!(progress.successful());

        let destination = FakeEndpoint::new(&[("out/empty", b"blocker")]);
        let skipped = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::from([(TransferConflictDecision::Skip, false)]),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!(skipped.directories_skipped, 1);
        assert!(!skipped.successful());

        let destination = FakeEndpoint::new(&[]);
        destination.create_error.borrow_mut().insert(
            "out/empty".into(),
            TransferError::Io("cannot create empty root".into()),
        );
        let failed = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert!(!failed.successful());
        assert!(failed.summary().contains("cannot create empty root"));

        let cancelled = Cancellation::default();
        cancelled.request();
        let stopped = run_transfer(
            &source,
            &FakeEndpoint::new(&[]),
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::new(),
                cancel: None,
            },
            &cancelled,
            config(),
        )
        .unwrap();
        assert!(!stopped.successful());
    }

    #[test]
    fn directory_appearing_during_create_can_be_merged_or_skipped() {
        let directory = EntrySnapshot {
            kind: EntryType::Directory,
            len: 0,
            version: None,
        };
        let inventory = InventoryReport {
            roots: vec![RootSpec {
                path: path(&["root"]),
                basename: "root".into(),
            }],
            entries: vec![
                InventoryEntry {
                    root: 0,
                    source: path(&["root", "dir"]),
                    relative: path(&["dir"]),
                    snapshot: directory.clone(),
                    disposition: EntryDisposition::Copy,
                },
                InventoryEntry {
                    root: 0,
                    source: path(&["root", "dir", "child"]),
                    relative: path(&["dir", "child"]),
                    snapshot: snapshot(b"x"),
                    disposition: EntryDisposition::Copy,
                },
            ],
            regular_files: 1,
            regular_file_bytes: 1,
            ..InventoryReport::default()
        };
        let plan = DestinationPlan {
            entries: vec![
                PlannedDestination {
                    entry: 0,
                    path: path(&["out", "dir"]),
                },
                PlannedDestination {
                    entry: 1,
                    path: path(&["out", "dir", "child"]),
                },
            ],
            collisions: vec![],
        };
        let source = FakeEndpoint::new(&[("root/dir/child", b"x")]);
        for (decision, copied, skipped) in [
            (TransferConflictDecision::Overwrite, 1, 0),
            (TransferConflictDecision::Skip, 0, 1),
        ] {
            let destination = FakeEndpoint::new(&[]);
            destination.create_result.borrow_mut().insert(
                "out/dir".into(),
                CreateDirResult::Conflict(ExistingEntry {
                    path: path(&["out", "DIR"]),
                    snapshot: directory.clone(),
                }),
            );
            let progress = run_transfer(
                &source,
                &destination,
                &inventory,
                &plan,
                &mut Decisions {
                    replies: VecDeque::from([(decision, false)]),
                    cancel: None,
                },
                &Cancellation::default(),
                config(),
            )
            .unwrap();
            assert_eq!(
                (progress.counts.copied, progress.counts.skipped),
                (copied, skipped)
            );
        }
    }

    #[test]
    fn skipped_mismatched_directory_accounts_descendants_skipped_and_continues() {
        let dir = EntrySnapshot {
            kind: EntryType::Directory,
            len: 0,
            version: None,
        };
        let file = snapshot(b"x");
        let inventory = InventoryReport {
            roots: vec![RootSpec {
                path: path(&["root"]),
                basename: "root".into(),
            }],
            entries: vec![
                InventoryEntry {
                    root: 0,
                    source: path(&["root", "bad"]),
                    relative: path(&["bad"]),
                    snapshot: dir,
                    disposition: EntryDisposition::Copy,
                },
                InventoryEntry {
                    root: 0,
                    source: path(&["root", "bad", "child"]),
                    relative: path(&["bad", "child"]),
                    snapshot: file.clone(),
                    disposition: EntryDisposition::Copy,
                },
                InventoryEntry {
                    root: 0,
                    source: path(&["root", "good"]),
                    relative: path(&["good"]),
                    snapshot: file,
                    disposition: EntryDisposition::Copy,
                },
            ],
            regular_files: 2,
            regular_file_bytes: 2,
            ..InventoryReport::default()
        };
        let plan = DestinationPlan {
            entries: vec![
                PlannedDestination {
                    entry: 0,
                    path: path(&["out", "bad"]),
                },
                PlannedDestination {
                    entry: 1,
                    path: path(&["out", "bad", "child"]),
                },
                PlannedDestination {
                    entry: 2,
                    path: path(&["out", "good"]),
                },
            ],
            collisions: vec![],
        };
        let source = FakeEndpoint::new(&[("root/bad/child", b"x"), ("root/good", b"x")]);
        let destination = FakeEndpoint::new(&[("out/bad", b"blocker")]);
        let progress = run_transfer(
            &source,
            &destination,
            &inventory,
            &plan,
            &mut Decisions {
                replies: VecDeque::from([(TransferConflictDecision::Skip, false)]),
                cancel: None,
            },
            &Cancellation::default(),
            config(),
        )
        .unwrap();
        assert_eq!((progress.counts.skipped, progress.counts.copied), (1, 1));
        assert_eq!(progress.directories_created, 0);
    }
}
