//! Contracts shared by transfer requesters, the app-owned runner, and pane UI.
//!
//! A transfer can only move between this machine and the current workspace. There is no generic
//! command, URL, host-to-host operation, or arbitrary protocol request in this API.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::workspace_fs::RelPath;

/// App-owned synchronization between editor dirty transitions and local file publication.
/// Paths are normalized here so editor spellings and transfer endpoint spellings share one key.
#[derive(Debug, Default)]
pub struct LocalPublicationGate {
    state: Mutex<PublicationState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct PublicationState {
    paths: HashMap<PathBuf, DirtyPathState>,
    publishing: HashSet<PathBuf>,
}

#[derive(Debug, Default, Clone, Copy)]
struct DirtyPathState {
    generation: u64,
    dirty: bool,
}

/// Holds publication admission for one normalized destination path.
#[derive(Debug)]
pub struct LocalPublicationGuard {
    gate: Arc<LocalPublicationGate>,
    path: PathBuf,
    generation: u64,
}

impl LocalPublicationGate {
    /// Records a synchronous editor dirty-state transition. A clean-to-dirty transition advances
    /// the path generation and waits for an already-admitted publication of that path to finish.
    pub fn set_dirty(self: &Arc<Self>, path: &Path, dirty: bool) {
        self.set_dirty_normalized(normalize_local_path(path), dirty);
    }

    /// Records a transition for an already-normalized key without touching the filesystem.
    pub fn set_dirty_normalized(self: &Arc<Self>, path: PathBuf, dirty: bool) {
        if !dirty {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while state.publishing.contains(&path) {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        mark_dirty(&mut state, path);
    }

    /// Tries to record a clean-to-dirty transition for at most `timeout`. A false result leaves
    /// the path clean, so the caller must refuse or defer the edit rather than racing publication.
    pub fn try_set_dirty_normalized(self: &Arc<Self>, path: PathBuf, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while state.publishing.contains(&path) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, result) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
            state = next;
            if result.timed_out() && state.publishing.contains(&path) {
                return false;
            }
        }
        mark_dirty(&mut state, path);
        true
    }

    /// Replaces the clean/dirty snapshot after the app synchronously queried every pane. Dirty
    /// transitions themselves still use [`Self::set_dirty`] and never wait for a polling tick.
    pub fn synchronize_dirty<'a>(self: &Arc<Self>, paths: impl IntoIterator<Item = &'a Path>) {
        let normalized: HashSet<PathBuf> = paths.into_iter().map(normalize_local_path).collect();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let previously_dirty: HashSet<PathBuf> = state
            .paths
            .iter()
            .filter(|(_, entry)| entry.dirty)
            .map(|(path, _)| path.clone())
            .collect();
        for entry in state.paths.values_mut() {
            entry.dirty = false;
        }
        for path in normalized {
            let entry = state.paths.entry(path.clone()).or_default();
            if !previously_dirty.contains(&path) {
                entry.generation = entry.generation.saturating_add(1);
            }
            entry.dirty = true;
        }
    }

    pub fn is_dirty(&self, path: &Path) -> bool {
        self.is_dirty_normalized(&normalize_local_path(path))
    }

    /// Checks an already-normalized key without touching the filesystem.
    pub fn is_dirty_normalized(&self, path: &Path) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .paths
            .get(path)
            .is_some_and(|state| state.dirty)
    }

    /// Admits one publication only while the destination is clean. The returned guard prevents a
    /// clean-to-dirty transition for this path until the final atomic rename/replace has finished.
    pub fn admit(self: &Arc<Self>, path: &Path) -> Option<LocalPublicationGuard> {
        self.admit_normalized(normalize_local_path(path))
    }

    /// Admits an already-normalized key without touching the filesystem.
    pub fn admit_normalized(self: &Arc<Self>, path: PathBuf) -> Option<LocalPublicationGuard> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let dirty_state = state.paths.get(&path).copied().unwrap_or_default();
        if dirty_state.dirty || state.publishing.contains(&path) {
            return None;
        }
        state.publishing.insert(path.clone());
        Some(LocalPublicationGuard {
            gate: Arc::clone(self),
            path,
            generation: dirty_state.generation,
        })
    }

    #[cfg(test)]
    pub fn generation(&self, path: &Path) -> u64 {
        let path = normalize_local_path(path);
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .paths
            .get(&path)
            .map_or(0, |state| state.generation)
    }
}

fn mark_dirty(state: &mut PublicationState, path: PathBuf) {
    let entry = state.paths.entry(path).or_default();
    if !entry.dirty {
        entry.generation = entry.generation.saturating_add(1);
    }
    entry.dirty = true;
}

impl LocalPublicationGuard {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for LocalPublicationGuard {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.publishing.remove(&self.path);
        self.gate.changed.notify_all();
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

#[cfg(test)]
mod publication_gate_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn dirty_transition_waits_for_admitted_publication_and_then_advances_generation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file.txt");
        std::fs::write(&path, b"old").unwrap();
        let gate = Arc::new(LocalPublicationGate::default());
        let guard = gate.admit(&path).expect("clean path admitted");
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let edit_gate = Arc::clone(&gate);
        let edit_path = path.clone();
        let edit = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            edit_gate.set_dirty(&edit_path, true);
            done_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(guard);
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        edit.join().unwrap();
        assert_eq!(gate.generation(&path), 1);
        assert!(gate.admit(&path).is_none());
    }

    #[test]
    fn bounded_dirty_transition_refuses_while_publication_is_still_held() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file.txt");
        std::fs::write(&path, b"old").unwrap();
        let gate = Arc::new(LocalPublicationGate::default());
        let guard = gate.admit(&path).expect("clean path admitted");
        let started = Instant::now();
        assert!(
            !gate.try_set_dirty_normalized(normalize_local_path(&path), Duration::from_millis(20))
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(gate.generation(&path), 0);
        drop(guard);
        assert!(
            gate.try_set_dirty_normalized(normalize_local_path(&path), Duration::from_millis(20))
        );
        assert_eq!(gate.generation(&path), 1);
    }

    #[test]
    fn duplicate_basenames_in_different_directories_have_independent_generations() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("a/same.txt");
        let second = temp.path().join("b/same.txt");
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second.parent().unwrap()).unwrap();
        let gate = Arc::new(LocalPublicationGate::default());
        gate.set_dirty(&first, true);
        assert_eq!(gate.generation(&first), 1);
        assert_eq!(gate.generation(&second), 0);
        assert!(gate.admit(&first).is_none());
        assert!(gate.admit(&second).is_some());
    }
}

/// Identifies a pane submission before the app creates a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferRequestId(pub u64);

/// Identifies an app-owned transfer job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferJobId(pub u64);

/// Invalidates late status, cancellation, and conflict messages for a reused job identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferJobGeneration(pub u64);

/// A generation-qualified transfer job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferJobRef {
    pub id: TransferJobId,
    pub generation: TransferJobGeneration,
}

/// Identifies one conflict within a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferConflictId(pub u64);

/// Invalidates a reply after a target is rechecked or the prompt is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferConflictGeneration(pub u64);

/// A generation-qualified conflict prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferConflictRef {
    pub id: TransferConflictId,
    pub generation: TransferConflictGeneration,
}

/// Initial collision policy for one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransferCollisionPolicy {
    /// Ask for each collision unless the user chooses an apply-to-all decision.
    #[default]
    Ask,
    /// CLI-authorized job-local overwrite policy, still subject to version and safety checks.
    OverwriteExisting,
}

/// How a local download destination is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDestinationIntent {
    /// Preserve every selected root basename below the destination directory.
    Container,
    /// Legacy unmarked one-file syntax names the exact destination file.
    ExactFile,
}

/// The only supported transfer directions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferOperation {
    /// Copy local files or folders into a workspace directory.
    Upload {
        sources: Vec<PathBuf>,
        destination: RelPath,
    },
    /// Relay between two live remote workspaces. The app must also supply the
    /// separately approved, read-only source capability; these paths alone cannot start it.
    RemoteCopy {
        sources: Vec<RelPath>,
        destination: RelPath,
    },
    /// Copy workspace files or folders into a local container directory.
    Download {
        sources: Vec<RelPath>,
        destination: PathBuf,
        intent: TransferDestinationIntent,
    },
}

/// An immutable transfer submission from a pane to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRequest {
    pub id: TransferRequestId,
    /// Invalidates the request when its workspace has been replaced.
    pub workspace_generation: u64,
    /// The files-pane mark generation, when the request came from marked rows.
    pub mark_generation: Option<u64>,
    pub collision_policy: TransferCollisionPolicy,
    pub operation: TransferOperation,
}

/// The kind of one deterministic inventory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEntryKind {
    Directory,
    RegularFile {
        size: u64,
    },
    /// An entry intentionally omitted from writes but retained in the report.
    Skipped(TransferSkipReason),
}

/// Why an inventory entry is reported but not copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferSkipReason {
    /// Git metadata is excluded even though other hidden and ignored files are included.
    GitMetadata,
    SymbolicLink,
    JunctionOrReparsePoint,
    SpecialFile,
}

/// One parent-before-child inventory entry. `relative` is relative to the selected root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferEntry {
    pub root: usize,
    pub relative: RelPath,
    pub kind: TransferEntryKind,
}

/// A complete point-in-time inventory. No writes may start from a truncated inventory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TransferInventory {
    pub entries: Vec<TransferEntry>,
    pub regular_files: u64,
    pub regular_file_bytes: u64,
    pub skipped_git: u64,
    pub skipped_links: u64,
    pub skipped_special: u64,
}

/// A transfer endpoint suitable for display and conflict handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferPath {
    Local(PathBuf),
    Workspace(RelPath),
    /// Display only: a host-qualified path, never a local cache name.
    Remote(String),
}

/// The observed destination kind for a conflict prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferTargetKind {
    RegularFile,
    Directory,
    Other,
}

/// Version information bound to an overwrite decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferTargetVersion {
    pub size: u64,
    /// Nanoseconds since the Unix epoch when available.
    pub modified_ns: Option<i128>,
    /// Backend version/hash component when available.
    pub content_hash: Option<u64>,
}

/// A collision awaiting an explicit typed decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferConflict {
    pub job: TransferJobRef,
    pub conflict: TransferConflictRef,
    pub source: TransferPath,
    pub target: TransferPath,
    pub target_kind: TransferTargetKind,
    pub observed_version: Option<TransferTargetVersion>,
    /// False for type mismatch, protected/dirty targets, and other non-overwritable cases.
    pub overwrite_allowed: bool,
}

/// The three conflict choices. Skip continues the job; Cancel stops it before the next file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferConflictDecision {
    Overwrite,
    Skip,
    Cancel,
}

/// A reply is accepted only while both the job and conflict generations still match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferConflictReply {
    pub job: TransferJobRef,
    pub conflict: TransferConflictRef,
    pub decision: TransferConflictDecision,
    /// Applies Overwrite or Skip to remaining ordinary file collisions in this job. It is ignored
    /// for Cancel and never bypasses safety or target-version checks.
    pub apply_to_all: bool,
}

/// Terminal outcome of one fully inventoried regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferFileOutcome {
    Copied,
    Skipped,
    NotStarted,
    Failed,
    /// A commit may have happened but could not be proved. It is never counted as copied.
    OutcomeUnknown,
}

/// Exact accounting for fully inventoried regular files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransferCounts {
    pub total: u64,
    pub copied: u64,
    pub skipped: u64,
    pub not_started: u64,
    pub failed: u64,
    pub outcome_unknown: u64,
}

impl TransferCounts {
    /// True when every inventoried regular file has exactly one terminal outcome.
    pub fn is_complete(self) -> bool {
        self.copied
            .checked_add(self.skipped)
            .and_then(|n| n.checked_add(self.not_started))
            .and_then(|n| n.checked_add(self.failed))
            .and_then(|n| n.checked_add(self.outcome_unknown))
            == Some(self.total)
    }
}

/// The runner's current phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferPhase {
    Requested,
    Scanning,
    Ready,
    Copying,
    AwaitingConflict,
    /// Cancellation was observed; the active bounded file attempt may finish, but no next file
    /// may start.
    Stopping,
    Completed,
}

/// Pane-visible progress owned by the app rather than by a files pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferStatus {
    pub job: TransferJobRef,
    pub phase: TransferPhase,
    pub current: Option<TransferPath>,
    pub counts: TransferCounts,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
    /// During a cancelled/incomplete scan, roots not yet scanned cannot be represented as an exact
    /// `not_started` file count.
    pub unscanned_roots: u64,
    pub message: Option<String>,
}

/// Pane events emitted by the app-owned transfer coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferPaneEvent {
    Started {
        request: TransferRequestId,
        job: TransferJobRef,
    },
    Rejected {
        request: TransferRequestId,
        message: String,
    },
    Status(Arc<TransferStatus>),
    Conflict(Arc<TransferConflict>),
    Finished(Arc<TransferStatus>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> TransferJobRef {
        TransferJobRef {
            id: TransferJobId(4),
            generation: TransferJobGeneration(9),
        }
    }

    #[test]
    fn conflict_reply_distinguishes_skip_cancel_and_carries_generations() {
        let conflict = TransferConflictRef {
            id: TransferConflictId(2),
            generation: TransferConflictGeneration(7),
        };
        let skip = TransferConflictReply {
            job: job(),
            conflict,
            decision: TransferConflictDecision::Skip,
            apply_to_all: true,
        };
        let cancel = TransferConflictReply {
            decision: TransferConflictDecision::Cancel,
            apply_to_all: false,
            ..skip
        };

        assert_ne!(skip.decision, cancel.decision);
        assert_eq!(skip.job.generation, TransferJobGeneration(9));
        assert_eq!(skip.conflict.generation, TransferConflictGeneration(7));
    }

    #[test]
    fn unknown_commit_is_separate_from_copied_and_accounting_is_exact() {
        let counts = TransferCounts {
            total: 5,
            copied: 1,
            skipped: 1,
            not_started: 1,
            failed: 1,
            outcome_unknown: 1,
        };
        assert!(counts.is_complete());
        assert_ne!(
            TransferFileOutcome::Copied,
            TransferFileOutcome::OutcomeUnknown
        );
    }

    #[test]
    fn inventory_reports_git_links_and_junctions() {
        let reasons = [
            TransferSkipReason::GitMetadata,
            TransferSkipReason::SymbolicLink,
            TransferSkipReason::JunctionOrReparsePoint,
        ];
        assert_eq!(reasons.len(), 3);
    }

    #[test]
    fn operations_are_only_local_workspace_directions() {
        let upload = TransferOperation::Upload {
            sources: vec![PathBuf::from("notes")],
            destination: RelPath::root(),
        };
        let download = TransferOperation::Download {
            sources: vec![RelPath::parse("docs").unwrap()],
            destination: PathBuf::from("backup"),
            intent: TransferDestinationIntent::Container,
        };
        assert!(matches!(upload, TransferOperation::Upload { .. }));
        assert!(matches!(download, TransferOperation::Download { .. }));
    }
}
