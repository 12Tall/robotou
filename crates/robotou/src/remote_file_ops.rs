//! The single gate for operations that copy or change a remote workspace's files.
//!
//! The raw backend stays here. Callers can list it through [`RemoteReadFiles`], but fetching,
//! uploading, moving and deleting need a private permit made after every held path is checked.
//! Results come back to this owner, not to a pane, so replacing panes cannot strand a hold.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use robotou_core::scoped_fs::ScopedPath;
use robotou_core::t;
use robotou_core::workspace_fs::{write_local, DirEntry, FileSystemBackend, RelPath};
use robotou_core::{TransferJobRef, TransferTargetVersion};
use robotou_remote::{
    Base, Fetched, RemoteFiles, ScopedCapabilities, ScopedError, ScopedListing, ScopedMetadata,
    ScopedMkdir, StoreError, Version,
};
use serde_json::Value;

use crate::remote_files::{connection_lost, DATABASE_FETCH_LIMIT, FETCH_LIMIT};
use crate::replace_files::{process_remote_replace_fetch, ReplaceFetchPlan, ReplaceFetchResult};

/// What a fetch into the cache is for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FetchPurpose {
    #[cfg(feature = "desktop")]
    EditMarkdown,
    Open,
    Preview,
    Layout,
    /// One fetch started by a marked palette open.
    OpenBatch {
        batch: u64,
        index: usize,
    },
    /// Open, then put the cursor here (a language server's jump).
    OpenAt {
        line: u32,
        col: u32,
    },
    /// Take the host's file, replacing the copy (`remote revert`).
    Revert,
    /// The host's watch saw the open copy change.
    Follow {
        base: Version,
        text: String,
    },
    /// A SQLite database for the DB box.
    Database,
    /// Neither pass publishes a copy until the confirmed version has been checked.
    Review(Box<crate::agent_remote::ReviewRead>),
    Restore(u64, Box<robotou_core::pane::AgentFileChange>),
    /// An agent tool call that needs the file first.
    Agent {
        chat_id: u64,
        call_id: String,
        tool: String,
        input: Value,
    },
}

pub(crate) enum AgentSave {
    Uploaded,
    Queued,
    Failed(String),
}

/// An agent or plugin call waiting for its saved text to reach the host.
#[derive(Debug, Clone)]
pub(crate) enum AgentWait {
    Tool {
        chat_id: u64,
        call_id: String,
        done: String,
        change: Option<Box<robotou_core::pane::AgentFileChange>>,
    },
    Restore {
        chat_id: u64,
        change: Box<robotou_core::pane::AgentFileChange>,
    },
}

/// An I/O error that can be kept while an uncertain move is reconciled.
#[derive(Debug, Clone)]
pub(crate) struct OpError {
    pub kind: std::io::ErrorKind,
    pub message: String,
}

impl From<std::io::Error> for OpError {
    fn from(error: std::io::Error) -> Self {
        OpError {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

pub(crate) type FetchError = OpError;
pub(crate) type FetchResult = Result<Fetched, FetchError>;

#[derive(Debug, Clone)]
pub(crate) struct FileWebPreviewRead {
    pub bytes: Vec<u8>,
    pub version: Version,
}

struct FileWebPermitState {
    workspace_generation: u64,
    session_generation: u64,
    active: AtomicBool,
}

/// A host-only FileWeb acquisition capability. It never exposes the cache root or a local path.
#[derive(Clone)]
pub(crate) struct FileWebPreviewPermit {
    id: u64,
    parent: RelPath,
    files: Arc<dyn RemoteFiles>,
    state: Arc<FileWebPermitState>,
    registry: Arc<Mutex<HashMap<u64, Arc<FileWebPermitState>>>>,
}

impl FileWebPreviewPermit {
    fn check_path(&self, path: &ScopedPath) -> Result<(), String> {
        if self.state.workspace_generation == 0
            || self.state.session_generation == 0
            || !self.state.active.load(Ordering::Acquire)
        {
            return Err("the FileWeb preview permit was revoked".into());
        }
        let relative_text = path
            .to_path_buf()
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let relative = RelPath::parse(&relative_text)
            .map_err(|error| format!("invalid host preview path: {error}"))?;
        if !self.parent.is_root() && !is_under(&relative, &self.parent) && relative != self.parent {
            return Err("the host preview asset is outside the permitted parent".into());
        }
        Ok(())
    }
    pub(crate) fn active(&self) -> bool {
        self.state.active.load(Ordering::Acquire)
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    pub(crate) fn media_block(
        &self,
        path: &ScopedPath,
        offset: u64,
    ) -> Result<Option<(Vec<u8>, robotou_server::proto::BlockStamp)>, String> {
        self.check_path(path)?;
        let data = self
            .files
            .scoped_block(path, offset)
            .map_err(|e| e.to_string())?;
        self.check_path(path)?;
        Ok(data)
    }

    pub(crate) fn image_frame(
        &self,
        path: &ScopedPath,
        view: robotou_server::pixels::View,
        previous: Option<&robotou_server::pixels::Previous>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<(robotou_server::pixels::Frame, Version)>, String> {
        self.check_path(path)?;
        if previous.is_none()
            && self
                .files
                .scoped_stat(path)
                .map_err(|e| e.to_string())?
                .is_some_and(|m| m.size <= 2 << 20)
        {
            return Ok(None);
        }
        let result = self
            .files
            .scoped_image(path, view, previous, &|| cancel() || !self.active())
            .map_err(|e| e.to_string())?;
        self.check_path(path)?;
        Ok(result)
    }

    pub(crate) fn read(&self, path: &ScopedPath, limit: u64) -> Result<FileWebPreviewRead, String> {
        self.check_path(path)?;
        let fetched = self
            .files
            .scoped_fetch(path, limit)
            .map_err(|error| format!("cannot read host preview asset: {error}"))?;
        if !self.state.active.load(Ordering::Acquire) {
            return Err("the FileWeb preview permit was revoked during acquisition".into());
        }
        Ok(FileWebPreviewRead {
            bytes: fetched.data,
            version: fetched.version,
        })
    }

    pub(crate) fn revoke(&self) {
        self.state.active.store(false, Ordering::Release);
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.id);
    }
}

impl Drop for FileWebPreviewPermit {
    fn drop(&mut self) {
        if Arc::strong_count(&self.state) == 2 {
            self.revoke();
        }
    }
}

pub(crate) enum ReplaceFetchPurpose {
    Candidate {
        allowed: Option<BTreeSet<usize>>,
        order: usize,
    },
    Protected,
}

pub(crate) struct ReplaceFetchTask {
    pub index: usize,
    pub rel: RelPath,
    pub purpose: ReplaceFetchPurpose,
}

impl ReplaceFetchTask {
    /// Only the version of a protected file is read, and it must be known also while something
    /// else uses the file.
    fn holds_its_path(&self) -> bool {
        matches!(self.purpose, ReplaceFetchPurpose::Candidate { .. })
    }

    fn set_order(&mut self, next: &mut usize) {
        if let ReplaceFetchPurpose::Candidate { order, .. } = &mut self.purpose {
            *order = *next;
            *next += 1;
        }
    }
}

pub(crate) struct ReplaceWriteTask {
    pub index: usize,
    pub rel: RelPath,
    pub data: Vec<u8>,
    pub version: Version,
}

pub(crate) struct ReplaceStart {
    pub busy: Vec<(usize, Busy)>,
    pub started: bool,
}

/// A checked agent or plugin call.
#[derive(Debug, Clone)]
pub(crate) struct CheckedTool {
    pub chat_id: u64,
    pub call_id: String,
    pub name: String,
    pub input: Value,
}

/// Identity attached to every recursive-transfer request and completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteTransferRef {
    pub workspace_generation: u64,
    pub job: TransferJobRef,
    pub entry: u64,
    pub entry_generation: u64,
}

/// One confined host operation. Paths are workspace-root-relative and have already been checked
/// by [`ScopedPath`]; no cache or SSH path is exposed in this contract.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum RemoteTransferRequest {
    Capabilities,
    List {
        dir: ScopedPath,
        cap: usize,
    },
    Stat {
        path: ScopedPath,
    },
    Read {
        path: ScopedPath,
        limit: u64,
    },
    Mkdir {
        path: ScopedPath,
    },
    Write {
        path: ScopedPath,
        data: Vec<u8>,
        observed: Option<TransferTargetVersion>,
        limit: u64,
    },
}

/// Typed answer to a confined host operation. The lifecycle permit remains held until the app
/// reconciles this answer with the matching job/entry generation.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum RemoteTransferResult {
    Capabilities(Result<ScopedCapabilities, ScopedError>),
    List(Result<ScopedListing, ScopedError>),
    Stat(Result<Option<ScopedMetadata>, ScopedError>),
    Read(Result<Fetched, ScopedError>),
    Mkdir(Result<ScopedMkdir, ScopedError>),
    Write(Result<Version, ScopedError>),
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct RemoteTransferCompletion {
    permit: u64,
    pub operation: RemoteTransferRef,
    pub result: RemoteTransferResult,
}

/// One result delivered to the app.
pub(crate) enum Finished {
    Fetch {
        path: PathBuf,
        purpose: FetchPurpose,
        generation: u64,
        result: FetchResult,
    },
    Upload {
        path: PathBuf,
        generation: u64,
        result: Result<Version, StoreError>,
    },
    Overwrite {
        path: PathBuf,
        generation: u64,
        result: Result<Version, StoreError>,
    },
    Diff {
        path: PathBuf,
        result: Result<Vec<u8>, String>,
    },
    MoveUncertain {
        from: RelPath,
        to: RelPath,
        queued: Option<(u64, u64)>,
        connection_lost: bool,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
        from_rel: RelPath,
        to_rel: RelPath,
        queued: Option<(u64, u64)>,
        result: Result<(), OpError>,
    },
    Delete {
        path: PathBuf,
        rel: RelPath,
        queued: Option<(u64, u64)>,
        result: Result<(), OpError>,
    },
    Create {
        path: PathBuf,
        rel: RelPath,
        folder: bool,
        result: Result<(), OpError>,
    },
    TreeUpload {
        source: PathBuf,
        target: PathBuf,
        rel: RelPath,
        queued: Option<(u64, u64)>,
        result: Result<Version, StoreError>,
    },
    Download {
        source: PathBuf,
        rel: RelPath,
        target: PathBuf,
        queued: Option<(u64, u64)>,
        result: Result<(), OpError>,
    },
    Checked {
        tool: CheckedTool,
        result: std::io::Result<()>,
    },
    ReplaceFetch {
        operation: u64,
        result: ReplaceFetchResult,
    },
    ReplaceFetchDone {
        operation: u64,
        batch: u64,
    },
    ReplaceWrite {
        operation: u64,
        index: usize,
        data: Vec<u8>,
        result: Result<Version, StoreError>,
    },
    ReplaceWriteDone {
        operation: u64,
        batch: u64,
    },
    Transfer(RemoteTransferCompletion),
}

/// A path held by an operation. A subtree hold also covers every descendant.
#[derive(Debug, Clone)]
struct HeldPath {
    path: RelPath,
    subtree: bool,
}

impl HeldPath {
    fn file(path: RelPath) -> HeldPath {
        HeldPath {
            path,
            subtree: false,
        }
    }

    fn subtree(path: RelPath) -> HeldPath {
        HeldPath {
            path,
            subtree: true,
        }
    }

    fn overlaps(&self, other: &HeldPath) -> bool {
        self.path == other.path
            || (self.subtree && is_under(&other.path, &self.path))
            || (other.subtree && is_under(&self.path, &other.path))
    }
}

fn is_under(path: &RelPath, parent: &RelPath) -> bool {
    parent.is_root()
        || path
            .as_str()
            .strip_prefix(parent.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Why an operation could not start.
#[derive(Debug, Clone)]
pub(crate) struct Busy {
    pub path: RelPath,
}

#[derive(Clone)]
struct Permit {
    id: u64,
    answers: SyncSender<WorkerResult>,
}

struct Running {
    holds: Vec<HeldPath>,
    local: Option<PathBuf>,
    kind: RunningKind,
    queued: Option<(u64, u64)>,
}

struct MoveState {
    from: PathBuf,
    to: PathBuf,
    from_rel: RelPath,
    to_rel: RelPath,
    uncertain: Option<OpError>,
    probing: bool,
    retry_at: Instant,
}

enum RunningKind {
    Fetch,
    Upload(PathBuf, bool),
    Write,
    ReplaceFetch,
    ReplaceWrite,
    Transfer(RemoteTransferRef),
    RelayRead(Weak<()>),
    Move(MoveState),
    /// The host says whether a path stays in the workspace.
    Check,
    Delete,
    Other,
}

enum WorkerResult {
    Finished(u64, Finished),
    ReplaceItem(u64, Finished),
    ReplaceDone(u64, Finished),
    Transfer(u64, RemoteTransferRef, RemoteTransferResult),
    Move(u64, Result<(), OpError>),
    MoveProbe(u64, Result<(bool, bool), OpError>),
}

#[derive(Default)]
struct PendingSave {
    generation: u64,
    waits: Vec<(u64, AgentWait)>,
}

/// What remains queued after one upload result is applied.
pub(crate) struct SaveCompletion {
    pub again: bool,
    pub waits: Vec<AgentWait>,
}

/// Read-only access used by the files tree and project listings.
///
/// It intentionally does not implement the changing methods of [`FileSystemBackend`].
pub(crate) struct RemoteReadFiles {
    files: Arc<dyn RemoteFiles>,
}

impl RemoteReadFiles {
    pub(crate) fn properties(&self, path: &ScopedPath) -> Result<ScopedMetadata, String> {
        self.files
            .scoped_stat(path)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| t!("Not available now"))
    }

    pub(crate) fn search(
        &self,
        dir: &RelPath,
        pattern: &str,
        max: usize,
    ) -> Option<std::io::Result<String>> {
        self.files.search(dir, pattern, max)
    }
}

impl FileSystemBackend for RemoteReadFiles {
    fn list_dir(&self, dir: &RelPath) -> std::io::Result<Vec<DirEntry>> {
        self.files.list_dir(dir)
    }

    fn list_dir_all(&self, dir: &RelPath) -> std::io::Result<Vec<DirEntry>> {
        self.files.list_dir_all(dir)
    }

    fn list_files(&self, cap: usize) -> std::io::Result<Vec<RelPath>> {
        self.files.list_files(cap)
    }

    fn watch(&self) -> std::io::Result<Option<robotou_core::watch::Watch<RelPath>>> {
        self.files.watch()
    }
}

/// All content-changing or copying operations of one remote workspace.
pub(crate) struct RemoteFileOps {
    files: Arc<dyn RemoteFiles>,
    read_files: Arc<RemoteReadFiles>,
    cache_root: PathBuf,
    answers: SyncSender<WorkerResult>,
    results: Receiver<WorkerResult>,
    running: HashMap<u64, Running>,
    copy_operations: HashMap<PathBuf, HeldPath>,
    generated_holds: Vec<HeldPath>,
    databases: HashSet<PathBuf>,
    pending_saves: HashMap<PathBuf, PendingSave>,
    next_save_generation: u64,
    next_id: u64,
    /// Jobs started since [`RemoteFileOps::take_jobs`], for the jobs list.
    new_jobs: Vec<robotou_core::jobs::JobWatch>,
    file_web_permits: Arc<Mutex<HashMap<u64, Arc<FileWebPermitState>>>>,
}

impl RemoteFileOps {
    pub(crate) fn new(files: Arc<dyn RemoteFiles>, cache_root: PathBuf) -> RemoteFileOps {
        // Full-file preview results can be large. Back pressure keeps workers and memory bounded.
        let (answers, results) = sync_channel(32);
        RemoteFileOps {
            read_files: Arc::new(RemoteReadFiles {
                files: Arc::clone(&files),
            }),
            files,
            cache_root: crate::remote_files::normalize_local_path(&cache_root),
            answers,
            results,
            running: HashMap::new(),
            copy_operations: HashMap::new(),
            generated_holds: Vec::new(),
            databases: HashSet::new(),
            pending_saves: HashMap::new(),
            next_save_generation: 0,
            next_id: 1,
            new_jobs: Vec::new(),
            file_web_permits: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn issue_file_web_preview(
        &mut self,
        workspace_generation: u64,
        session_generation: u64,
        root: &RelPath,
    ) -> Result<FileWebPreviewPermit, String> {
        let wanted = HeldPath::file(root.clone());
        if self
            .running
            .values()
            .flat_map(|running| &running.holds)
            .chain(self.copy_operations.values())
            .chain(&self.generated_holds)
            .any(|held| held.overlaps(&wanted))
        {
            return Err("another host operation is using the preview source".into());
        }
        let parent = root
            .as_str()
            .rsplit_once('/')
            .map_or_else(RelPath::root, |(parent, _)| {
                RelPath::parse(parent).expect("a relative path parent remains valid")
            });
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let state = Arc::new(FileWebPermitState {
            workspace_generation,
            session_generation,
            active: AtomicBool::new(true),
        });
        self.file_web_permits
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id, Arc::clone(&state));
        Ok(FileWebPreviewPermit {
            id,
            parent,
            files: Arc::clone(&self.files),
            state,
            registry: Arc::clone(&self.file_web_permits),
        })
    }

    /// A job for the jobs list, which shows it until the worker drops it.
    fn job(&mut self, title: String) -> robotou_core::jobs::Job {
        let job = robotou_core::jobs::Job::new(title);
        self.new_jobs.push(job.watch());
        job
    }

    /// The jobs started since the last call.
    pub(crate) fn take_jobs(&mut self) -> Vec<robotou_core::jobs::JobWatch> {
        std::mem::take(&mut self.new_jobs)
    }

    pub(crate) fn read_files(&self) -> Arc<RemoteReadFiles> {
        Arc::clone(&self.read_files)
    }

    pub(crate) fn host_link(&self) -> Option<Arc<robotou_remote::HostLink>> {
        self.files.host_link()
    }

    /// Fetching-like and uploading-like work for the status line.
    pub(crate) fn busy(&self) -> (usize, usize) {
        let mut fetching = 0;
        let mut uploading = 0;
        for running in self.running.values() {
            match running.kind {
                RunningKind::Fetch | RunningKind::ReplaceFetch | RunningKind::RelayRead(_) => {
                    fetching += 1
                }
                RunningKind::Upload(_, _) | RunningKind::Write | RunningKind::ReplaceWrite => {
                    uploading += 1
                }
                RunningKind::Transfer(_)
                | RunningKind::Move(_)
                | RunningKind::Check
                | RunningKind::Delete
                | RunningKind::Other => {}
            }
        }
        (fetching, uploading)
    }

    pub(crate) fn has_running(&self) -> bool {
        !self.running.is_empty() || !self.copy_operations.is_empty()
    }

    /// Work whose result is not already safe in the journal.
    pub(crate) fn blocks_leave(&self) -> bool {
        !self.copy_operations.is_empty()
            || !self.generated_holds.is_empty()
            || self
                .running
                .values()
                .any(|running| !matches!(&running.kind, RunningKind::Upload(_, true)))
    }

    /// The source of a move whose answer was lost, when only such moves keep robotou from leaving.
    /// That can take as long as the host is away.
    pub(crate) fn only_unanswered_moves(&self) -> Option<&RelPath> {
        if !self.copy_operations.is_empty() || !self.generated_holds.is_empty() {
            return None;
        }
        let mut unanswered = None;
        for running in self.running.values() {
            match &running.kind {
                RunningKind::Upload(_, true) => {}
                RunningKind::Move(state) if state.uncertain.is_some() => {
                    unanswered = Some(&state.from_rel);
                }
                _ => return None,
            }
        }
        unanswered
    }

    #[cfg(test)]
    pub(crate) fn move_in_progress(&self) -> bool {
        self.running
            .values()
            .any(|running| matches!(running.kind, RunningKind::Move(_)))
    }

    pub(crate) fn queued_operation(&self) -> Option<(u64, u64)> {
        self.running.values().find_map(|running| running.queued)
    }

    pub(crate) fn held(&self, path: &RelPath) -> bool {
        let wanted = HeldPath::file(path.clone());
        self.running
            .values()
            .flat_map(|running| &running.holds)
            .chain(self.copy_operations.values())
            .chain(&self.generated_holds)
            .any(|held| held.overlaps(&wanted))
    }

    /// The files and folders being deleted.
    pub(crate) fn deletes(&self) -> impl Iterator<Item = &RelPath> {
        self.running
            .values()
            .filter(|running| matches!(running.kind, RunningKind::Delete))
            .flat_map(|running| &running.holds)
            .map(|held| &held.path)
    }

    /// Whether `path` is held only until a copy or a check of it ends, not by a move or a delete.
    pub(crate) fn held_briefly(&self, path: &RelPath) -> bool {
        let wanted = HeldPath::file(path.clone());
        let mut holders = self
            .running
            .values()
            .filter(|running| running.holds.iter().any(|held| held.overlaps(&wanted)))
            .peekable();
        holders.peek().is_some()
            && holders.all(|running| {
                !matches!(
                    running.kind,
                    RunningKind::Move(_) | RunningKind::Delete | RunningKind::Other
                )
            })
    }

    /// Keeps pane-owned work on copies in the same lifecycle gate until its result is applied.
    pub(crate) fn sync_copy_operations(
        &mut self,
        operations: impl IntoIterator<Item = (PathBuf, RelPath)>,
    ) {
        self.copy_operations = operations
            .into_iter()
            .map(|(path, rel)| {
                (
                    crate::remote_files::normalize_local_path(&path),
                    HeldPath::file(rel),
                )
            })
            .collect();
    }

    /// Claims a generated kept-copy name, or says that an operation already occupies it.
    pub(crate) fn claim_generated(&mut self, path: &RelPath) -> bool {
        let wanted = HeldPath::subtree(path.clone());
        if self
            .running
            .values()
            .flat_map(|running| &running.holds)
            .chain(self.copy_operations.values())
            .chain(&self.generated_holds)
            .any(|held| held.overlaps(&wanted))
        {
            return true;
        }
        self.generated_holds.push(wanted);
        false
    }

    pub(crate) fn release_generated(&mut self) {
        self.generated_holds.clear();
    }

    pub(crate) fn uploading(&self, path: &Path) -> bool {
        let path = crate::remote_files::normalize_local_path(path);
        self.running.values().any(
            |running| matches!(&running.kind, RunningKind::Upload(upload, _) if upload == &path),
        )
    }

    pub(crate) fn pending_paths(&self) -> Vec<PathBuf> {
        self.pending_saves.keys().cloned().collect()
    }

    pub(crate) fn record_database(&mut self, path: PathBuf) {
        self.databases
            .insert(crate::remote_files::normalize_local_path(&path));
    }

    pub(crate) fn has_database(&self, path: &Path) -> bool {
        self.databases
            .contains(&crate::remote_files::normalize_local_path(path))
    }

    pub(crate) fn database_paths(&self) -> HashSet<PathBuf> {
        self.databases.clone()
    }

    pub(crate) fn database_under(&self, path: &Path) -> bool {
        let path = crate::remote_files::normalize_local_path(path);
        self.databases
            .iter()
            .any(|database| database.starts_with(&path))
    }

    fn next_save_generation(&mut self) -> u64 {
        self.next_save_generation = self.next_save_generation.wrapping_add(1).max(1);
        self.next_save_generation
    }

    pub(crate) fn note_save(&mut self, path: &Path, wait: Option<AgentWait>) -> u64 {
        let path = crate::remote_files::normalize_local_path(path);
        let generation = self.next_save_generation();
        let pending = self.pending_saves.entry(path).or_default();
        pending.generation = generation;
        if let Some(wait) = wait {
            pending.waits.push((generation, wait));
        }
        generation
    }

    pub(crate) fn ensure_save(&mut self, path: &Path) -> u64 {
        let path = crate::remote_files::normalize_local_path(path);
        if let Some(generation) = self
            .pending_saves
            .get(&path)
            .map(|pending| pending.generation)
            .filter(|generation| *generation != 0)
        {
            return generation;
        }
        let generation = self.next_save_generation();
        self.pending_saves.entry(path).or_default().generation = generation;
        generation
    }

    pub(crate) fn pending_generation(&self, path: &Path) -> Option<u64> {
        self.pending_saves
            .get(&crate::remote_files::normalize_local_path(path))
            .map(|pending| pending.generation)
    }

    pub(crate) fn finish_save(
        &mut self,
        path: &Path,
        generation: u64,
        success: bool,
    ) -> SaveCompletion {
        let path = crate::remote_files::normalize_local_path(path);
        let Some(mut pending) = self.pending_saves.remove(&path) else {
            return SaveCompletion {
                again: false,
                waits: Vec::new(),
            };
        };
        let again = success && pending.generation > generation;
        let mut waits = Vec::new();
        pending.waits.retain(|(at, wait)| {
            let done = !success || *at <= generation;
            if done {
                waits.push(wait.clone());
            }
            !done
        });
        if again {
            self.pending_saves.insert(path.clone(), pending);
        } else if success && !pending.waits.is_empty() {
            // A wait can only be newer than the generation, which means another upload is due.
            self.pending_saves.insert(path, pending);
        }
        SaveCompletion { again, waits }
    }

    pub(crate) fn take_save_waits(&mut self, path: &Path) -> Vec<AgentWait> {
        self.pending_saves
            .get_mut(&crate::remote_files::normalize_local_path(path))
            .map(|pending| {
                std::mem::take(&mut pending.waits)
                    .into_iter()
                    .map(|(_, wait)| wait)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn cancel_save(&mut self, path: &Path) -> Vec<AgentWait> {
        self.pending_saves
            .remove(&crate::remote_files::normalize_local_path(path))
            .map(|pending| pending.waits.into_iter().map(|(_, wait)| wait).collect())
            .unwrap_or_default()
    }

    pub(crate) fn cancel_saves_under(&mut self, path: &Path) -> Vec<(PathBuf, Vec<AgentWait>)> {
        let path = crate::remote_files::normalize_local_path(path);
        let paths: Vec<PathBuf> = self
            .pending_saves
            .keys()
            .filter(|pending| pending.starts_with(&path))
            .cloned()
            .collect();
        paths
            .into_iter()
            .map(|pending| {
                let waits = self.cancel_save(&pending);
                (pending, waits)
            })
            .collect()
    }

    pub(crate) fn remap_saves(&mut self, moved: &[(PathBuf, PathBuf)]) {
        let moved: Vec<(PathBuf, PathBuf)> = moved
            .iter()
            .map(|(from, to)| {
                (
                    crate::remote_files::normalize_local_path(from),
                    crate::remote_files::normalize_local_path(to),
                )
            })
            .collect();
        let saves = std::mem::take(&mut self.pending_saves);
        for (path, mut pending) in saves {
            let path = moved
                .iter()
                .find_map(|(from, to)| (from == &path).then(|| to.clone()))
                .unwrap_or(path);
            let at = self.pending_saves.entry(path).or_default();
            at.generation = at.generation.max(pending.generation);
            at.waits.append(&mut pending.waits);
        }
    }

    fn reserve(
        &mut self,
        holds: Vec<HeldPath>,
        local: Option<PathBuf>,
        kind: RunningKind,
    ) -> Result<Permit, Busy> {
        let local = local.map(|path| crate::remote_files::normalize_local_path(&path));
        for wanted in &holds {
            if let Some(held) = self
                .running
                .values()
                .flat_map(|running| &running.holds)
                .chain(self.copy_operations.values())
                .chain(&self.generated_holds)
                .find(|held| held.overlaps(wanted))
            {
                return Err(Busy {
                    path: held.path.clone(),
                });
            }
        }
        if local.as_ref().is_some_and(|wanted| {
            self.running
                .values()
                .filter_map(|running| running.local.as_ref())
                .chain(self.copy_operations.keys())
                .any(|held| held == wanted)
        }) {
            return Err(Busy {
                path: holds[0].path.clone(),
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        self.running.insert(
            id,
            Running {
                holds,
                local,
                kind,
                queued: None,
            },
        );
        Ok(Permit {
            id,
            answers: self.answers.clone(),
        })
    }

    /// Starts one confined transfer operation. A completion does not release its hold; callers
    /// must first reconcile it and then call [`RemoteFileOps::finish_transfer`].
    #[allow(dead_code)]
    pub(crate) fn start_transfer(
        &mut self,
        operation: RemoteTransferRef,
        request: RemoteTransferRequest,
    ) -> Result<(), String> {
        let holds = transfer_holds(&request)?;
        let permit = self.reserve_transfer(holds, RunningKind::Transfer(operation))?;
        let files = Arc::clone(&self.files);
        spawn_worker(permit, move |id| {
            let result = run_transfer_request(&*files, request);
            WorkerResult::Transfer(id, operation, result)
        });
        Ok(())
    }

    /// Pin only the selected subtrees, for the lifetime of the reader on the
    /// destination's transfer thread. The clipboard itself holds no file locks.
    pub(crate) fn relay_reader(&mut self, sources: &[RelPath]) -> Result<RelayReader, String> {
        if sources.is_empty() || sources.iter().any(RelPath::is_root) {
            return Err(t!("select a file or a folder"));
        }
        let roots: Vec<_> = sources.iter().cloned().map(HeldPath::subtree).collect();
        let lease = Arc::new(());
        self.reserve_transfer(
            roots.clone(),
            RunningKind::RelayRead(Arc::downgrade(&lease)),
        )?;
        Ok(RelayReader {
            files: Arc::clone(&self.files),
            roots,
            _lease: lease,
        })
    }

    fn reserve_transfer(
        &mut self,
        holds: Vec<HeldPath>,
        kind: RunningKind,
    ) -> Result<Permit, String> {
        for local in self.pending_saves.keys().chain(self.databases.iter()) {
            let Ok(rel) = RelPath::from_local(&self.cache_root, local) else {
                continue;
            };
            let protected = HeldPath::file(rel);
            if holds.iter().any(|wanted| wanted.overlaps(&protected)) {
                return Err(robotou_core::t!(
                    "{path}: wait for the operation to finish first",
                    path = protected.path.as_str()
                ));
            }
        }
        self.reserve(holds, None, kind).map_err(|busy| {
            robotou_core::t!(
                "{path}: wait for the operation to finish first",
                path = busy.path.as_str()
            )
        })
    }

    /// Releases exactly the generation-qualified completion that the coordinator reconciled.
    #[allow(dead_code)]
    pub(crate) fn finish_transfer(&mut self, completion: &RemoteTransferCompletion) -> bool {
        let matches = self.running.get(&completion.permit).is_some_and(|running| {
            matches!(running.kind, RunningKind::Transfer(operation) if operation == completion.operation)
        });
        if matches {
            self.running.remove(&completion.permit);
        }
        matches
    }

    pub(crate) fn start_replace_fetches(
        &mut self,
        operation: u64,
        tasks: Vec<ReplaceFetchTask>,
        plan: ReplaceFetchPlan,
        limit: u64,
        workers: usize,
    ) -> ReplaceStart {
        let mut ready = Vec::new();
        let mut busy = Vec::new();
        let mut order = 0;
        for mut task in tasks {
            if task.holds_its_path() && self.held(&task.rel) {
                busy.push((
                    task.index,
                    Busy {
                        path: task.rel.clone(),
                    },
                ));
            } else {
                task.set_order(&mut order);
                ready.push(task);
            }
        }
        if ready.is_empty() {
            return ReplaceStart {
                busy,
                started: false,
            };
        }
        let holds = ready
            .iter()
            .filter(|task| task.holds_its_path())
            .map(|task| HeldPath::file(task.rel.clone()))
            .collect();
        let permit = self
            .reserve(holds, None, RunningKind::ReplaceFetch)
            .expect("free replace paths stay free on the app thread");
        let files = Arc::clone(&self.files);
        spawn_replace_fetches(permit, operation, ready, files, plan, limit, workers);
        ReplaceStart {
            busy,
            started: true,
        }
    }

    pub(crate) fn start_replace_writes(
        &mut self,
        operation: u64,
        tasks: Vec<ReplaceWriteTask>,
        workers: usize,
    ) -> ReplaceStart {
        let mut ready = Vec::new();
        let mut busy = Vec::new();
        for task in tasks {
            if self.held(&task.rel) {
                busy.push((
                    task.index,
                    Busy {
                        path: task.rel.clone(),
                    },
                ));
            } else {
                ready.push(task);
            }
        }
        if ready.is_empty() {
            return ReplaceStart {
                busy,
                started: false,
            };
        }
        let holds = ready
            .iter()
            .map(|task| HeldPath::file(task.rel.clone()))
            .collect();
        let permit = self
            .reserve(holds, None, RunningKind::ReplaceWrite)
            .expect("free replace paths stay free on the app thread");
        let files = Arc::clone(&self.files);
        spawn_replace_writes(permit, operation, ready, files, workers);
        ReplaceStart {
            busy,
            started: true,
        }
    }

    /// Releases a replace batch after the app has reconciled every copy and journal entry.
    pub(crate) fn finish_replace_batch(&mut self, batch: u64) {
        if self.running.get(&batch).is_some_and(|running| {
            matches!(
                running.kind,
                RunningKind::ReplaceFetch | RunningKind::ReplaceWrite
            )
        }) {
            self.running.remove(&batch);
        }
    }

    pub(crate) fn start_fetch(&mut self, rel: RelPath, purpose: FetchPurpose) -> Result<(), Busy> {
        let limit = if matches!(
            purpose,
            FetchPurpose::Database | FetchPurpose::Preview | FetchPurpose::OpenBatch { .. }
        ) {
            DATABASE_FETCH_LIMIT
        } else {
            FETCH_LIMIT
        };
        let path = rel.to_local(&self.cache_root);
        let generation = self.pending_generation(&path).unwrap_or(0);
        let permit = self.reserve(vec![HeldPath::file(rel.clone())], None, RunningKind::Fetch)?;
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || {
            let result = if matches!(
                purpose,
                FetchPurpose::Review(_) | FetchPurpose::Restore(..) | FetchPurpose::Layout
            ) {
                // A failed path check is never evidence that a new file can be created.
                files
                    .check_inside(&rel, !matches!(purpose, FetchPurpose::Layout))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))
                    .and_then(|()| files.fetch(&rel, limit))
            } else {
                files.fetch(&rel, limit)
            };
            Finished::Fetch {
                path,
                purpose,
                generation,
                result: result.map_err(|error| FetchError {
                    message: robotou_core::t!(
                        "cannot open {rel}: {e}",
                        rel = rel.as_str(),
                        e = error
                    ),
                    kind: error.kind(),
                }),
            }
        });
        Ok(())
    }

    pub(crate) fn start_upload(
        &mut self,
        path: PathBuf,
        rel: RelPath,
        base: Base,
        generation: u64,
    ) -> Result<(), Busy> {
        let path = crate::remote_files::normalize_local_path(&path);
        let permit = self.reserve(
            vec![HeldPath::file(rel.clone())],
            Some(path.clone()),
            RunningKind::Upload(path.clone(), true),
        )?;
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || Finished::Upload {
            path: path.clone(),
            generation,
            result: std::fs::read(&path)
                .map_err(StoreError::Failed)
                .and_then(|data| files.store(&rel, &data, base)),
        });
        Ok(())
    }

    pub(crate) fn start_overwrite(&mut self, path: PathBuf, rel: RelPath) -> Result<(), Busy> {
        let path = crate::remote_files::normalize_local_path(&path);
        let permit = self.reserve(
            vec![HeldPath::file(rel.clone())],
            Some(path.clone()),
            RunningKind::Upload(path.clone(), false),
        )?;
        let generation = self.ensure_save(&path);
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || Finished::Overwrite {
            path: path.clone(),
            generation,
            result: std::fs::read(&path)
                .map_err(StoreError::Failed)
                .and_then(|data| files.store(&rel, &data, Base::Any)),
        });
        Ok(())
    }

    pub(crate) fn start_diff(&mut self, path: PathBuf, rel: RelPath) -> Result<(), Busy> {
        let path = crate::remote_files::normalize_local_path(&path);
        let permit = self.reserve(vec![HeldPath::file(rel.clone())], None, RunningKind::Fetch)?;
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || Finished::Diff {
            path,
            result: match files.fetch(&rel, FETCH_LIMIT) {
                Ok(fetched) => Ok(fetched.data),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(error) => Err(robotou_core::t!(
                    "cannot read {rel} from the host: {e}",
                    rel = rel.as_str(),
                    e = error
                )),
            },
        });
        Ok(())
    }

    pub(crate) fn start_move(
        &mut self,
        from: PathBuf,
        to: PathBuf,
        from_rel: RelPath,
        to_rel: RelPath,
        queued: Option<(u64, u64)>,
    ) -> Result<(), Busy> {
        let from = crate::remote_files::normalize_local_path(&from);
        let to = crate::remote_files::normalize_local_path(&to);
        let state = MoveState {
            from,
            to,
            from_rel: from_rel.clone(),
            to_rel: to_rel.clone(),
            uncertain: None,
            probing: false,
            retry_at: Instant::now(),
        };
        let permit = self.reserve(
            vec![
                HeldPath::subtree(from_rel.clone()),
                HeldPath::subtree(to_rel.clone()),
            ],
            None,
            RunningKind::Move(state),
        )?;
        self.running
            .get_mut(&permit.id)
            .expect("reserved move")
            .queued = queued;
        let files = Arc::clone(&self.files);
        spawn_worker(permit, move |id| {
            WorkerResult::Move(id, files.rename(&from_rel, &to_rel).map_err(OpError::from))
        });
        Ok(())
    }

    pub(crate) fn start_delete(
        &mut self,
        path: PathBuf,
        rel: RelPath,
        queued: Option<(u64, u64)>,
    ) -> Result<(), Busy> {
        let path = crate::remote_files::normalize_local_path(&path);
        let permit = self.reserve(
            vec![HeldPath::subtree(rel.clone())],
            None,
            RunningKind::Delete,
        )?;
        self.running
            .get_mut(&permit.id)
            .expect("reserved delete")
            .queued = queued;
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || Finished::Delete {
            path,
            rel: rel.clone(),
            queued,
            result: files.remove(&rel).map_err(OpError::from),
        });
        Ok(())
    }

    pub(crate) fn start_create(
        &mut self,
        path: PathBuf,
        rel: RelPath,
        folder: bool,
    ) -> Result<(), Busy> {
        let path = crate::remote_files::normalize_local_path(&path);
        let hold = if folder {
            HeldPath::subtree(rel.clone())
        } else {
            HeldPath::file(rel.clone())
        };
        let permit = self.reserve(
            vec![hold],
            None,
            if folder {
                RunningKind::Other
            } else {
                RunningKind::Write
            },
        )?;
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || Finished::Create {
            path,
            rel: rel.clone(),
            folder,
            result: if folder {
                files.create_dir(&rel).map_err(OpError::from)
            } else {
                files
                    .store(&rel, b"", Base::New)
                    .map(|_| ())
                    .map_err(store_as_io)
            },
        });
        Ok(())
    }

    /// Sends the local file `source`, read by the path as it was given; `held` is where that really
    /// is, for telling whether another operation uses it.
    pub(crate) fn start_tree_upload(
        &mut self,
        source: PathBuf,
        held: PathBuf,
        target: PathBuf,
        rel: RelPath,
        source_copy: Option<RelPath>,
        options: TreeUploadOptions,
    ) -> Result<(), Busy> {
        let TreeUploadOptions { overwrite, queued } = options;
        let target = crate::remote_files::normalize_local_path(&target);
        let mut holds = vec![HeldPath::file(rel.clone())];
        if let Some(source) = source_copy {
            holds.push(HeldPath::file(source));
        }
        let permit = self.reserve(holds, Some(held), RunningKind::Write)?;
        self.running
            .get_mut(&permit.id)
            .expect("reserved upload")
            .queued = queued;
        let files = Arc::clone(&self.files);
        let result_source = source.clone();
        let job = self.job(t!("uploading {name}", name = shown_name(&source)));
        spawn_finished(permit, move || Finished::TreeUpload {
            source: result_source,
            target,
            rel: rel.clone(),
            queued,
            result: robotou_core::workspace_fs::read_local(&source, 256 << 20)
                .map_err(StoreError::Failed)
                .and_then(|data| {
                    job.phase(robotou_core::jobs::bytes(data.len() as u64));
                    let stored =
                        files.store(&rel, &data, if overwrite { Base::Any } else { Base::New });
                    drop(job);
                    stored
                }),
        });
        Ok(())
    }

    pub(crate) fn start_download(
        &mut self,
        source: PathBuf,
        rel: RelPath,
        target: PathBuf,
        overwrite: bool,
        queued: Option<(u64, u64)>,
    ) -> Result<(), Busy> {
        let source = crate::remote_files::normalize_local_path(&source);
        let permit = self.reserve(
            vec![HeldPath::file(rel.clone())],
            Some(target.clone()),
            RunningKind::Fetch,
        )?;
        self.running
            .get_mut(&permit.id)
            .expect("reserved download")
            .queued = queued;
        let files = Arc::clone(&self.files);
        let job = self.job(t!("downloading {name}", name = shown_name(&source)));
        spawn_finished(permit, move || {
            let result = files
                .fetch(&rel, 256 << 20)
                .and_then(|fetched| write_local(&target, &fetched.data, overwrite))
                .map_err(OpError::from);
            drop(job);
            Finished::Download {
                source,
                rel: rel.clone(),
                target: target.clone(),
                queued,
                result,
            }
        });
        Ok(())
    }

    pub(crate) fn start_check(
        &mut self,
        rel: RelPath,
        writing: bool,
        tool: CheckedTool,
    ) -> Result<(), Busy> {
        let permit = self.reserve(vec![HeldPath::file(rel.clone())], None, RunningKind::Check)?;
        let files = Arc::clone(&self.files);
        spawn_finished(permit, move || Finished::Checked {
            tool,
            result: files.check_inside(&rel, writing),
        });
        Ok(())
    }

    /// Applies one worker answer and starts due reconciliation probes. Keeping later completed
    /// operations reserved until the app applies this result protects names chosen by that result.
    pub(crate) fn poll(&mut self) -> (Vec<Finished>, bool) {
        self.running.retain(|_, running| !matches!(&running.kind, RunningKind::RelayRead(lease) if lease.strong_count() == 0));
        let mut finished = Vec::new();
        let mut lost_connection = false;
        for _ in 0..64 {
            let Ok(result) = self.results.try_recv() else {
                break;
            };
            let replace = matches!(
                &result,
                WorkerResult::ReplaceItem(_, _)
                    | WorkerResult::ReplaceDone(_, _)
                    | WorkerResult::Transfer(_, _, _)
            );
            self.apply_result(result, &mut finished, &mut lost_connection);
            // Other results choose names or move copies as they are applied. Keep later operations
            // reserved until the app has applied this one, as before replace batches existed.
            if !replace {
                break;
            }
        }
        self.start_due_probes();
        (finished, lost_connection)
    }

    fn apply_result(
        &mut self,
        result: WorkerResult,
        finished: &mut Vec<Finished>,
        lost_connection: &mut bool,
    ) {
        match result {
            WorkerResult::Finished(id, result) => {
                if self.running.remove(&id).is_some() {
                    finished.push(result);
                }
            }
            WorkerResult::ReplaceItem(id, result) if self.running.contains_key(&id) => {
                finished.push(result);
            }
            WorkerResult::ReplaceDone(id, result) if self.running.contains_key(&id) => {
                finished.push(result);
            }
            WorkerResult::Transfer(id, operation, result)
                if self.running.get(&id).is_some_and(|running| {
                    matches!(running.kind, RunningKind::Transfer(expected) if expected == operation)
                }) =>
            {
                finished.push(Finished::Transfer(RemoteTransferCompletion {
                    permit: id,
                    operation,
                    result,
                }));
            }
            WorkerResult::Move(id, result) if self.running.contains_key(&id) => {
                self.move_answer(id, result, finished, lost_connection);
            }
            WorkerResult::MoveProbe(id, result) if self.running.contains_key(&id) => {
                self.move_probe_answer(id, result, finished, lost_connection);
            }
            WorkerResult::ReplaceItem(_, _)
            | WorkerResult::ReplaceDone(_, _)
            | WorkerResult::Transfer(_, _, _)
            | WorkerResult::Move(_, _)
            | WorkerResult::MoveProbe(_, _) => {}
        }
    }

    fn move_answer(
        &mut self,
        id: u64,
        result: Result<(), OpError>,
        finished: &mut Vec<Finished>,
        lost_connection: &mut bool,
    ) {
        match result {
            Ok(()) => self.finish_move(id, Ok(()), finished),
            Err(error)
                if connection_lost(error.kind)
                    || error.kind == std::io::ErrorKind::AlreadyExists =>
            {
                *lost_connection |= connection_lost(error.kind);
                let Some(Running {
                    kind: RunningKind::Move(state),
                    queued,
                    ..
                }) = self.running.get_mut(&id)
                else {
                    return;
                };
                if state.uncertain.is_none() {
                    finished.push(Finished::MoveUncertain {
                        from: state.from_rel.clone(),
                        to: state.to_rel.clone(),
                        queued: *queued,
                        connection_lost: connection_lost(error.kind),
                    });
                }
                state.uncertain = Some(error);
                state.retry_at = Instant::now();
            }
            Err(error) => self.finish_move(id, Err(error), finished),
        }
    }

    fn move_probe_answer(
        &mut self,
        id: u64,
        result: Result<(bool, bool), OpError>,
        finished: &mut Vec<Finished>,
        lost_connection: &mut bool,
    ) {
        let Some(Running {
            kind: RunningKind::Move(state),
            ..
        }) = self.running.get_mut(&id)
        else {
            return;
        };
        state.probing = false;
        match result {
            Ok((source, destination)) => {
                let result = if !source && destination {
                    Ok(())
                } else {
                    Err(state.uncertain.clone().unwrap_or(OpError {
                        kind: std::io::ErrorKind::Other,
                        message: robotou_core::t!("the move did not finish"),
                    }))
                };
                self.finish_move(id, result, finished);
            }
            Err(error) if connection_lost(error.kind) => {
                *lost_connection = true;
                state.retry_at = Instant::now() + MOVE_RETRY;
            }
            Err(error) => self.finish_move(id, Err(error), finished),
        }
    }

    fn finish_move(&mut self, id: u64, result: Result<(), OpError>, finished: &mut Vec<Finished>) {
        let Some(Running {
            kind: RunningKind::Move(state),
            queued,
            ..
        }) = self.running.remove(&id)
        else {
            return;
        };
        finished.push(Finished::Move {
            from: state.from,
            to: state.to,
            from_rel: state.from_rel,
            to_rel: state.to_rel,
            queued,
            result,
        });
    }

    fn start_due_probes(&mut self) {
        let due: Vec<(u64, RelPath, RelPath)> = self
            .running
            .iter_mut()
            .filter_map(|(id, running)| {
                let RunningKind::Move(state) = &mut running.kind else {
                    return None;
                };
                if state.uncertain.is_none() || state.probing || Instant::now() < state.retry_at {
                    return None;
                }
                state.probing = true;
                Some((*id, state.from_rel.clone(), state.to_rel.clone()))
            })
            .collect();
        for (id, from, to) in due {
            let files = Arc::clone(&self.files);
            let answers = self.answers.clone();
            std::thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let source = exists(&*files, &from)?;
                    let destination = exists(&*files, &to)?;
                    Ok((source, destination))
                }))
                .unwrap_or_else(|_| {
                    Err(OpError {
                        kind: std::io::ErrorKind::Other,
                        message: robotou_core::t!("the move check stopped"),
                    })
                });
                let _ = answers.send(WorkerResult::MoveProbe(id, result));
            });
        }
    }
}

const MOVE_RETRY: Duration = Duration::from_millis(250);

/// No writable backend or local cache path is exposed to a receiving workspace.
pub(crate) struct RelayReader {
    files: Arc<dyn RemoteFiles>,
    roots: Vec<HeldPath>,
    _lease: Arc<()>,
}

impl RelayReader {
    pub(crate) fn read(
        &self,
        request: RemoteTransferRequest,
    ) -> Result<RemoteTransferResult, String> {
        match &request {
            RemoteTransferRequest::Capabilities => {}
            RemoteTransferRequest::List { dir: path, .. }
            | RemoteTransferRequest::Stat { path }
            | RemoteTransferRequest::Read { path, .. } => {
                let item = HeldPath::file(transfer_rel(path)?);
                if !self.roots.iter().any(|root| root.overlaps(&item)) {
                    return Err(t!("Not available now"));
                }
            }
            RemoteTransferRequest::Mkdir { .. } | RemoteTransferRequest::Write { .. } => {
                return Err(t!("Not available now"))
            }
        }
        Ok(run_transfer_request(&*self.files, request))
    }
}

fn transfer_rel(path: &ScopedPath) -> Result<RelPath, String> {
    let wire = path.components().collect::<Vec<_>>().join("/");
    RelPath::parse(&wire).map_err(|error| {
        robotou_core::t!(
            "{path}: the host name cannot be represented safely by this client: {error}",
            path = path.to_string(),
            error = error.to_string()
        )
    })
}

fn transfer_holds(request: &RemoteTransferRequest) -> Result<Vec<HeldPath>, String> {
    Ok(match request {
        RemoteTransferRequest::Capabilities => Vec::new(),
        RemoteTransferRequest::List { dir, .. } => vec![HeldPath::subtree(transfer_rel(dir)?)],
        RemoteTransferRequest::Stat { path }
        | RemoteTransferRequest::Read { path, .. }
        | RemoteTransferRequest::Write { path, .. } => vec![HeldPath::file(transfer_rel(path)?)],
        RemoteTransferRequest::Mkdir { path } => vec![HeldPath::subtree(transfer_rel(path)?)],
    })
}

fn run_transfer_request(
    files: &dyn RemoteFiles,
    request: RemoteTransferRequest,
) -> RemoteTransferResult {
    match request {
        RemoteTransferRequest::Capabilities => {
            RemoteTransferResult::Capabilities(files.scoped_capabilities())
        }
        RemoteTransferRequest::List { dir, cap } => {
            RemoteTransferResult::List(files.scoped_list(&dir, cap))
        }
        RemoteTransferRequest::Stat { path } => {
            RemoteTransferResult::Stat(files.scoped_stat(&path))
        }
        RemoteTransferRequest::Read { path, limit } => {
            RemoteTransferResult::Read(files.scoped_fetch(&path, limit))
        }
        RemoteTransferRequest::Mkdir { path } => {
            RemoteTransferResult::Mkdir(files.scoped_create_dir(&path))
        }
        RemoteTransferRequest::Write {
            path,
            data,
            observed,
            limit,
        } => {
            let result = if data.len() as u64 > limit {
                Err(ScopedError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("file exceeded the {limit}-byte limit"),
                )))
            } else {
                let base = match observed {
                    None => Ok(Base::New),
                    Some(version) => Version::from_transfer_target(version)
                        .map(Base::Version)
                        .ok_or_else(|| {
                            ScopedError::Conflict(
                                "destination version cannot be checked by this host".into(),
                            )
                        }),
                };
                base.and_then(|base| files.scoped_store(&path, &data, base))
            };
            RemoteTransferResult::Write(result)
        }
    }
}

fn parent_and_name(path: &RelPath) -> (RelPath, &str) {
    match path.as_str().rsplit_once('/') {
        Some((parent, name)) => (
            RelPath::parse(parent).expect("part of a relative path"),
            name,
        ),
        None => (RelPath::root(), path.as_str()),
    }
}

fn exists(files: &dyn RemoteFiles, path: &RelPath) -> Result<bool, OpError> {
    let (parent, name) = parent_and_name(path);
    match files.list_dir_all(&parent) {
        Ok(entries) => Ok(entries.iter().any(|entry| entry.name == name)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TreeUploadOptions {
    pub overwrite: bool,
    pub queued: Option<(u64, u64)>,
}

fn store_as_io(error: StoreError) -> OpError {
    match error {
        StoreError::Conflict(why) => OpError {
            kind: std::io::ErrorKind::AlreadyExists,
            message: why,
        },
        StoreError::Failed(error) => error.into(),
    }
}

fn spawn_replace_fetches(
    permit: Permit,
    operation: u64,
    tasks: Vec<ReplaceFetchTask>,
    files: Arc<dyn RemoteFiles>,
    plan: ReplaceFetchPlan,
    limit: u64,
    workers: usize,
) {
    std::thread::spawn(move || {
        let queue = Arc::new(Mutex::new(VecDeque::from(tasks)));
        let count = workers.max(1).min(queue.lock().unwrap().len());
        std::thread::scope(|scope| {
            for _ in 0..count {
                let queue = Arc::clone(&queue);
                let files = Arc::clone(&files);
                let permit = permit.clone();
                let plan = plan.clone();
                scope.spawn(move || loop {
                    let task = queue
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .pop_front();
                    let Some(task) = task else { break };
                    let fetched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        files.fetch(&task.rel, limit)
                    }))
                    .unwrap_or_else(|_| {
                        Err(std::io::Error::other(robotou_core::t!(
                            "the replace preview stopped unexpectedly"
                        )))
                    });
                    let result = process_remote_replace_fetch(task, fetched, &plan);
                    let _ = permit.answers.send(WorkerResult::ReplaceItem(
                        permit.id,
                        Finished::ReplaceFetch { operation, result },
                    ));
                });
            }
        });
        let _ = permit.answers.send(WorkerResult::ReplaceDone(
            permit.id,
            Finished::ReplaceFetchDone {
                operation,
                batch: permit.id,
            },
        ));
    });
}

fn spawn_replace_writes(
    permit: Permit,
    operation: u64,
    tasks: Vec<ReplaceWriteTask>,
    files: Arc<dyn RemoteFiles>,
    workers: usize,
) {
    std::thread::spawn(move || {
        let queue = Arc::new(Mutex::new(VecDeque::from(tasks)));
        let count = workers.max(1).min(queue.lock().unwrap().len());
        std::thread::scope(|scope| {
            for _ in 0..count {
                let queue = Arc::clone(&queue);
                let files = Arc::clone(&files);
                let permit = permit.clone();
                scope.spawn(move || loop {
                    let task = queue
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .pop_front();
                    let Some(task) = task else { break };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        files.store(&task.rel, &task.data, Base::Version(task.version))
                    }))
                    .unwrap_or_else(|_| {
                        Err(StoreError::Failed(std::io::Error::other(robotou_core::t!(
                            "the replace write stopped unexpectedly"
                        ))))
                    });
                    let _ = permit.answers.send(WorkerResult::ReplaceItem(
                        permit.id,
                        Finished::ReplaceWrite {
                            operation,
                            index: task.index,
                            data: task.data,
                            result,
                        },
                    ));
                });
            }
        });
        let _ = permit.answers.send(WorkerResult::ReplaceDone(
            permit.id,
            Finished::ReplaceWriteDone {
                operation,
                batch: permit.id,
            },
        ));
    });
}

impl Drop for RemoteFileOps {
    fn drop(&mut self) {
        for state in self
            .file_web_permits
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
        {
            state.active.store(false, Ordering::Release);
        }
    }
}

/// A path's last part, for a job's title.
fn shown_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn spawn_worker(permit: Permit, work: impl FnOnce(u64) -> WorkerResult + Send + 'static) {
    std::thread::spawn(move || {
        let _ = permit.answers.send(work(permit.id));
    });
}

fn spawn_finished(permit: Permit, work: impl FnOnce() -> Finished + Send + 'static) {
    spawn_worker(permit, move |id| WorkerResult::Finished(id, work()));
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use robotou_core::scoped_fs::EndpointPlatform;
    use robotou_core::workspace_fs::FileSystemBackend;
    use robotou_core::{TransferJobGeneration, TransferJobId};
    use robotou_remote::{ScopedEntryKind, ScopedMetadata};
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeFiles {
        writes: AtomicUsize,
        fail_read: bool,
    }

    impl FileSystemBackend for FakeFiles {
        fn list_dir(&self, _dir: &RelPath) -> io::Result<Vec<DirEntry>> {
            Ok(Vec::new())
        }

        fn list_files(&self, _cap: usize) -> io::Result<Vec<RelPath>> {
            Ok(Vec::new())
        }
    }

    impl RemoteFiles for FakeFiles {
        fn fetch(&self, _path: &RelPath, _limit: u64) -> io::Result<Fetched> {
            unreachable!("transfer reads use scoped_fetch")
        }

        fn store(&self, _path: &RelPath, _data: &[u8], _base: Base) -> Result<Version, StoreError> {
            unreachable!("transfer writes use scoped_store")
        }

        fn check_inside(&self, _path: &RelPath, _writing: bool) -> io::Result<()> {
            Ok(())
        }

        fn scoped_stat(&self, _path: &ScopedPath) -> Result<Option<ScopedMetadata>, ScopedError> {
            Ok(Some(ScopedMetadata {
                kind: ScopedEntryKind::File,
                size: 3,
                mtime: Some(4),
                actual_name: None,
            }))
        }

        fn scoped_fetch(&self, _path: &ScopedPath, limit: u64) -> Result<Fetched, ScopedError> {
            if self.fail_read {
                return Err(ScopedError::PermissionDenied("denied".into()));
            }
            if limit < 3 {
                return Err(ScopedError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "limit",
                )));
            }
            Ok(Fetched {
                data: b"abc".to_vec(),
                version: Version::of(b"abc", Some(4)),
            })
        }

        fn scoped_store(
            &self,
            _path: &ScopedPath,
            data: &[u8],
            base: Base,
        ) -> Result<Version, ScopedError> {
            assert!(!matches!(base, Base::Any));
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(Version::of(data, Some(5)))
        }
    }

    fn path(name: &str) -> ScopedPath {
        ScopedPath::from_names([name], EndpointPlatform::Unix, 1024).unwrap()
    }

    fn operation(workspace_generation: u64, entry_generation: u64) -> RemoteTransferRef {
        RemoteTransferRef {
            workspace_generation,
            job: TransferJobRef {
                id: TransferJobId(7),
                generation: TransferJobGeneration(8),
            },
            entry: 9,
            entry_generation,
        }
    }

    fn completion(ops: &mut RemoteFileOps) -> RemoteTransferCompletion {
        for _ in 0..100 {
            let (mut finished, _) = ops.poll();
            if let Some(Finished::Transfer(completion)) = finished.pop() {
                return completion;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("transfer worker did not answer")
    }

    fn ops(fail_read: bool) -> RemoteFileOps {
        RemoteFileOps::new(
            Arc::new(FakeFiles {
                writes: AtomicUsize::new(0),
                fail_read,
            }),
            PathBuf::from("/private/cache/not-exposed"),
        )
    }

    #[test]
    fn file_web_preview_permit_is_scoped_versioned_bounded_and_revocable() {
        let mut ops = ops(false);
        let permit = ops
            .issue_file_web_preview(7, 9, &RelPath::parse("docs/page.html").unwrap())
            .unwrap();
        let nested = ScopedPath::parse(Path::new("docs/pic.png"), EndpointPlatform::Unix).unwrap();
        let read = permit.read(&nested, 3).unwrap();
        assert_eq!(read.bytes, b"abc");
        assert_eq!(read.version, Version::of(b"abc", Some(4)));
        assert!(permit.read(&path("outside.png"), 3).is_err());
        assert!(permit.read(&nested, 2).is_err());
        permit.revoke();
        assert!(permit.read(&nested, 3).is_err());
    }

    #[test]
    fn remote_relay_reader_is_confined_read_only_and_releases_subtrees() {
        let mut ops = ops(false);
        let root = RelPath::parse("selected").unwrap();
        let nested = RelPath::parse("selected/a").unwrap();
        let read = ops.relay_reader(std::slice::from_ref(&root)).unwrap();
        assert!(ops.held(&nested));
        assert!(ops.relay_reader(std::slice::from_ref(&nested)).is_err());
        let entry =
            ScopedPath::from_names(["selected", "a"], EndpointPlatform::Unix, 1024).unwrap();
        assert!(matches!(
            read.read(RemoteTransferRequest::Read {
                path: entry.clone(),
                limit: 3
            }),
            Ok(RemoteTransferResult::Read(Ok(_)))
        ));
        for forbidden in [
            RemoteTransferRequest::Read {
                path: path("unselected"),
                limit: 3,
            },
            RemoteTransferRequest::List {
                dir: ScopedPath::root(),
                cap: 5,
            },
            RemoteTransferRequest::Mkdir {
                path: entry.clone(),
            },
            RemoteTransferRequest::Write {
                path: entry,
                data: vec![],
                observed: None,
                limit: 3,
            },
        ] {
            assert!(read.read(forbidden).is_err());
        }
        drop(read);
        ops.poll();
        assert!(!ops.held(&nested));
        assert!(!ops.blocks_leave());
    }

    #[test]
    fn transfer_completion_keeps_generation_and_hold_until_reconciled() {
        let mut ops = ops(false);
        let identity = operation(11, 12);
        ops.start_transfer(
            identity,
            RemoteTransferRequest::Read {
                path: path("file"),
                limit: 3,
            },
        )
        .unwrap();
        assert!(ops.held(&RelPath::parse("file").unwrap()));
        assert!(ops
            .start_delete(
                PathBuf::from("/private/cache/not-exposed/file"),
                RelPath::parse("file").unwrap(),
                None,
            )
            .is_err());

        let answer = completion(&mut ops);
        assert_eq!(answer.operation, identity);
        assert!(
            matches!(answer.result, RemoteTransferResult::Read(Ok(ref fetched)) if fetched.data == b"abc")
        );
        assert!(ops.held(&RelPath::parse("file").unwrap()));
        assert!(ops.finish_transfer(&answer));
        assert!(!ops.held(&RelPath::parse("file").unwrap()));
    }

    #[test]
    fn stale_generation_cannot_release_successor_permit() {
        let mut ops = ops(false);
        ops.start_transfer(
            operation(2, 3),
            RemoteTransferRequest::Stat { path: path("file") },
        )
        .unwrap();
        let mut answer = completion(&mut ops);
        answer.operation.entry_generation += 1;
        assert!(!ops.finish_transfer(&answer));
        assert!(ops.held(&RelPath::parse("file").unwrap()));
    }

    #[test]
    fn errors_stay_typed_and_release_after_reconciliation() {
        let mut ops = ops(true);
        ops.start_transfer(
            operation(1, 1),
            RemoteTransferRequest::Read {
                path: path("secret"),
                limit: 3,
            },
        )
        .unwrap();
        let answer = completion(&mut ops);
        assert!(matches!(
            answer.result,
            RemoteTransferResult::Read(Err(ScopedError::PermissionDenied(_)))
        ));
        assert!(ops.held(&RelPath::parse("secret").unwrap()));
        assert!(ops.finish_transfer(&answer));
        assert!(!ops.held(&RelPath::parse("secret").unwrap()));
    }

    #[test]
    fn failed_save_retry_gets_a_fresh_attempt_identity() {
        let mut ops = ops(false);
        let path = Path::new("/private/cache/not-exposed/file");
        assert_eq!(ops.note_save(path, None), 1);
        assert_eq!(ops.note_save(path, None), 2);
        assert!(ops.finish_save(path, 1, true).again);
        assert!(!ops.finish_save(path, 2, false).again);
        assert_eq!(ops.ensure_save(path), 3);
    }

    #[test]
    fn pending_save_protects_transfer_destination() {
        let mut ops = ops(false);
        ops.note_save(Path::new("/private/cache/not-exposed/file"), None);
        let refused = ops.start_transfer(
            operation(1, 1),
            RemoteTransferRequest::Write {
                path: path("file"),
                data: b"new".to_vec(),
                observed: None,
                limit: 3,
            },
        );
        assert!(refused.is_err());
    }

    #[test]
    fn host_names_outside_rel_path_contract_are_reported_without_panicking() {
        let scoped =
            ScopedPath::from_names(["x:"], robotou_core::scoped_fs::EndpointPlatform::Unix, 100)
                .unwrap();
        let error = transfer_holds(&RemoteTransferRequest::Stat { path: scoped }).unwrap_err();
        assert!(error.contains("cannot be represented safely"), "{error}");
    }

    #[test]
    fn checked_write_enforces_limit_and_never_uses_unconditional_base() {
        let mut ops = ops(false);
        ops.start_transfer(
            operation(1, 2),
            RemoteTransferRequest::Write {
                path: path("file"),
                data: b"toolarge".to_vec(),
                observed: None,
                limit: 3,
            },
        )
        .unwrap();
        let answer = completion(&mut ops);
        assert!(matches!(
            answer.result,
            RemoteTransferResult::Write(Err(ScopedError::Io(_)))
        ));
        assert!(ops.finish_transfer(&answer));
    }
}
