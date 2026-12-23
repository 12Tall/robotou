//! The project file tree pane. The root is the working directory at first start and is kept
//! in the session. Keys move the selection, expand and collapse directories, and open files
//! through [`Ctx::open_file`]. Upload and download submit immutable file-or-folder requests to the
//! app-owned transfer coordinator, so the same keys work on local and remote workspaces.

pub mod icons;
pub mod tree;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use robotou_core::cmdline::expand_home;
use robotou_core::t;
use robotou_core::workspace_fs::{FileSystemBackend, LocalBackend, RelPath};
use robotou_core::{
    CommandId, Ctx, Handled, Marking, MenuItem, Pane, PaneEvent, PaneKind, TransferCollisionPolicy,
    TransferDestinationIntent, TransferJobRef, TransferOperation, TransferPaneEvent, TransferPhase,
    TransferRequest, TransferRequestId, TransferStatus, WorkspaceFileOperation,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use tree::{Row, Tree};

/// The tree's rows, and what the panel shows for them.
type ParentRows = (Arc<Vec<Row>>, Arc<Vec<Row>>);

/// Session form of the tree: root, expanded directories and selection, relative to the root.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedState {
    #[serde(default)]
    root: String,
    #[serde(default)]
    expanded: Vec<String>,
    #[serde(default)]
    selected: String,
    /// Whether files `.gitignore` excludes are shown.
    #[serde(default)]
    show_hidden: bool,
    /// Old sessions listed dotfiles by default, independently of gitignore.
    #[serde(default)]
    hide_dotfiles: bool,
}

/// What a finished copy says, and the row to select (an uploaded file).
type Copied = Result<(String, Option<PathBuf>), String>;

#[derive(Debug, Clone)]
enum QueueAction {
    Delete(PathBuf),
    Move { from: PathBuf, into: PathBuf },
}

impl QueueAction {
    fn path(&self) -> &Path {
        match self {
            QueueAction::Delete(path) => path,
            QueueAction::Move { from, .. } => from,
        }
    }
}

#[derive(Debug)]
struct RunningQueueAction {
    operation_id: u64,
    path: PathBuf,
}

#[derive(Debug)]
struct WorkQueue {
    id: u64,
    pending: VecDeque<QueueAction>,
    running: Option<RunningQueueAction>,
    next_operation_id: u64,
    done: usize,
    failed: Vec<(PathBuf, String)>,
    stop: bool,
    /// Shown in the status line and the jobs list until the queue ends; stopping it there
    /// stops the queue after the entry running now.
    job: robotou_core::jobs::Job,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingGroupKind {
    Move,
}

#[derive(Debug)]
struct PendingGroup {
    id: u64,
    paths: Vec<PathBuf>,
    kind: PendingGroupKind,
}

#[derive(Debug)]
struct PendingDownload {
    paths: Vec<PathBuf>,
    mark_generation: Option<u64>,
    selected: Option<PathBuf>,
}

#[derive(Debug)]
struct PendingTransfer {
    request: TransferRequestId,
    marked_paths: Vec<PathBuf>,
    mark_generation: Option<u64>,
}

#[derive(Debug)]
struct ActiveTransfer {
    job: TransferJobRef,
    marked_paths: Vec<PathBuf>,
    mark_generation: Option<u64>,
    status: Option<Arc<TransferStatus>>,
}

/// Auto-open only a readable SQLite file, including one with a nonstandard extension.
pub fn is_sqlite(path: &std::path::Path) -> bool {
    use std::io::Read;
    if !path.is_file() {
        return false;
    }
    let mut head = [0u8; 100];
    if std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_err()
    {
        return false;
    }
    let size = u16::from_be_bytes([head[16], head[17]]);
    &head[..16] == b"SQLite format 3\0"
        && (size == 1 || (size >= 512 && size.is_power_of_two()))
        && matches!(head[18], 1 | 2)
        && matches!(head[19], 1 | 2)
        && head[21..24] == [64, 32, 32]
}

pub fn database_name(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["db", "sqlite", "sqlite3", "db3"]
            .iter()
            .any(|x| e.eq_ignore_ascii_case(x))
    })
}

#[derive(Debug)]
struct Dragging {
    sources: Vec<PathBuf>,
    into: Option<PathBuf>,
    moved: bool,
    clear_on_release: bool,
    database_click: bool,
}

/// The files pane: a lazily read directory tree with a selection.
pub struct FilesPane {
    tree: Tree,
    /// Whether the workspace has a known parent folder, shown as `..`.
    has_parent: bool,
    /// The tree's rows and the same with `..` before them.
    rows_with_parent: RefCell<Option<ParentRows>>,
    /// Where the tree's files are, for copying files in and out.
    backend: Arc<dyn FileSystemBackend>,
    /// Remote changes are run by the app, which keeps their results if this pane goes away.
    app_file_operations: bool,
    /// A copy running on a worker thread.
    transfer: Option<Receiver<Copied>>,
    /// Full path of the selected entry.
    selected: PathBuf,
    /// Index of the first visible row.
    top: usize,
    /// Rows shown at the last render, used by PgUp and PgDn.
    page_height: usize,
    /// Git status letter of each changed file, by full path.
    git_status: HashMap<PathBuf, char>,
    /// Every directory above a changed file, tinted as containing changes.
    git_dirty_dirs: HashSet<PathBuf>,
    /// A saved selection to restore once its row has been read.
    restore_selection: Option<PathBuf>,
    /// Entries being dragged and the folder they would go into.
    dragging: Option<Dragging>,
    /// Entries marked independently of the ordinary selection.
    marks: Marking<PathBuf>,
    /// Several one-entry operations, run strictly one after another.
    queue: Option<WorkQueue>,
    /// A marked delete waiting for the app's all-at-once safety check.
    delete_check: Option<(u64, Vec<PathBuf>)>,
    /// The exact marked group named by a move command-line prompt that is open.
    pending_group: Option<PendingGroup>,
    /// The exact selected or marked roots named by a download prompt that is open.
    pending_download: Option<PendingDownload>,
    /// The workspace identity supplied by the app for immutable transfer requests.
    workspace_generation: u64,
    /// A request submitted before the app assigns it a job.
    pending_transfer: Option<PendingTransfer>,
    /// The app-owned transfer currently represented by this pane.
    active_transfer: Option<ActiveTransfer>,
    /// More than twenty marked files need Enter again with unchanged marks.
    open_armed: Option<(u64, Instant)>,
    /// A new file to open once the copy that makes it is done.
    open_when_made: Option<PathBuf>,
    /// A move to tell the app about once it is done, so editors follow it.
    moving: Option<(PathBuf, PathBuf)>,
    /// The entry Delete was pressed on once, and when it was pressed last.
    delete_armed: Option<(PathBuf, Instant)>,
    /// The unchanged marked set Delete was pressed on once.
    delete_group_armed: Option<(u64, Instant)>,
    /// An entry being deleted, to tell the app about once it is gone.
    deleting: Option<PathBuf>,
}

/// A second Delete sooner than this is the key held down.
const HELD_DOWN: Duration = Duration::from_millis(600);
/// How long the first Delete waits for the second.
const CONFIRM_WITHIN: Duration = Duration::from_secs(10);

type LocalFiles = dyn Fn(&Path) -> Arc<dyn FileSystemBackend> + Send + Sync;

static LOCAL_FILES: RwLock<Option<Box<LocalFiles>>> = RwLock::new(None);

/// Sets how the files of a folder on this machine are reached: through its robotou server.
pub fn use_local_files(
    files: impl Fn(&Path) -> Arc<dyn FileSystemBackend> + Send + Sync + 'static,
) {
    *LOCAL_FILES.write().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(files));
}

/// The files under `root` on this machine, as [`use_local_files`] says; in tests, which do not
/// call it, read by this process with the code the server uses.
pub fn local_files(root: &Path) -> Arc<dyn FileSystemBackend> {
    match &*LOCAL_FILES.read().unwrap_or_else(|e| e.into_inner()) {
        Some(files) => files(root),
        None => Arc::new(LocalBackend::new(root)),
    }
}

/// Lists every file of `files`, relative to their root and sorted, for the go-to-file popup. Stops
/// after `cap` entries have been visited, and skips `.git` and git-ignored paths. This walks the
/// disk, so the app calls it off the UI thread.
pub fn project_files(files: &dyn FileSystemBackend, cap: usize) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = files
        .list_files(cap)
        .unwrap_or_default()
        .iter()
        .map(|rel| rel.to_local(Path::new("")))
        .collect();
    files.sort();
    files
}

fn current_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn known_local_parent(root: &Path) -> bool {
    std::fs::canonicalize(root)
        .ok()
        .is_some_and(|root| root.parent().is_some())
}

impl FilesPane {
    /// A pane showing the tree under `root`, with the root expanded and its first entry
    /// selected.
    pub fn new(root: &Path) -> Self {
        FilesPane::with_backend(root, local_files(root))
    }

    /// A pane whose listings come from `backend` (a remote host's, say). The rows are named by
    /// local paths under `root`, which `backend` maps to its own files.
    pub fn with_backend(root: &Path, backend: Arc<dyn FileSystemBackend>) -> Self {
        Self::with_operations(root, backend, false, known_local_parent(root))
    }

    /// A remote tree whose content-changing operations are owned by the app.
    pub fn with_remote_backend(
        root: &Path,
        backend: Arc<dyn FileSystemBackend>,
        has_parent: bool,
    ) -> Self {
        Self::with_operations(root, backend, true, has_parent)
    }

    fn with_operations(
        root: &Path,
        backend: Arc<dyn FileSystemBackend>,
        app_file_operations: bool,
        has_parent: bool,
    ) -> Self {
        FilesPane {
            selected: root.to_path_buf(),
            tree: Tree::with_backend(root, backend.clone()),
            has_parent,
            rows_with_parent: RefCell::new(None),
            backend,
            app_file_operations,
            transfer: None,
            top: 0,
            page_height: 1,
            git_status: HashMap::new(),
            git_dirty_dirs: HashSet::new(),
            restore_selection: None,
            dragging: None,
            marks: Marking::default(),
            queue: None,
            delete_check: None,
            pending_group: None,
            pending_download: None,
            workspace_generation: 0,
            pending_transfer: None,
            active_transfer: None,
            open_armed: None,
            open_when_made: None,
            moving: None,
            delete_armed: None,
            delete_group_armed: None,
            deleting: None,
        }
    }

    /// Sets the current workspace generation used to invalidate stale transfer submissions.
    /// The app integration layer must update this whenever it replaces the workspace.
    pub fn set_workspace_generation(&mut self, generation: u64) {
        self.workspace_generation = generation;
    }

    /// Replaces the git status shown on the tree: status letter by full path. Files are coloured
    /// by letter; folders above a changed file are tinted blue.
    pub fn set_git_status(&mut self, map: HashMap<PathBuf, char>) {
        self.git_dirty_dirs = map
            .keys()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
            .collect();
        self.git_status = map;
    }

    /// Colour of a row's name: by git status letter for a changed file; folders bold blue,
    /// dotfiles and dot-folders dimmed, other files plain.
    fn row_style(&self, row: &Row) -> Style {
        if self.is_parent_row(row) {
            return Style::default()
                .fg(Color::Indexed(110))
                .add_modifier(Modifier::BOLD);
        }
        if row.is_dir && row.name.starts_with('.') {
            return Style::default().fg(Color::Indexed(245));
        }
        if row.is_dir {
            return Style::default()
                .fg(Color::Indexed(110))
                .add_modifier(Modifier::BOLD);
        }
        let colour = match self.git_status.get(&row.path) {
            Some('M') => Color::Blue,
            Some('A') => Color::Green,
            Some('?' | 'D' | 'U') => Color::Red,
            Some('R' | 'C') => Color::Cyan,
            Some('!') => Color::DarkGray,
            _ if row.name.starts_with('.') => Color::Indexed(245),
            _ => return Style::default(),
        };
        Style::default().fg(colour)
    }

    /// The git badge at the right of a row: the file's status letter in its colour, or `●` on a
    /// folder that holds changes.
    fn badge(&self, row: &Row) -> Option<(&'static str, Color)> {
        if self.is_parent_row(row) {
            return None;
        }
        if row.is_dir {
            return self
                .git_dirty_dirs
                .contains(&row.path)
                .then_some(("●", Color::Indexed(179)));
        }
        Some(match self.git_status.get(&row.path)? {
            'M' => ("M", Color::Blue),
            'A' => ("A", Color::Green),
            '?' => ("U", Color::Red),
            'D' => ("D", Color::Red),
            'U' => ("!", Color::Red),
            'R' => ("R", Color::Cyan),
            'C' => ("C", Color::Cyan),
            _ => return None,
        })
    }

    /// Rebuilds the pane from a saved state. A root that no longer exists falls back to the
    /// working directory.
    pub fn from_state(state: &Value) -> Self {
        let saved: SavedState = serde_json::from_value(state.clone()).unwrap_or_default();
        let root = PathBuf::from(&saved.root);
        let root = if saved.root.is_empty() || !root.is_dir() {
            current_root()
        } else {
            root
        };
        let mut pane = FilesPane::new(&root);
        pane.tree.set_show_ignored(saved.show_hidden);
        pane.tree.set_dotfiles_hidden(saved.hide_dotfiles);
        for rel in &saved.expanded {
            pane.tree.set_expanded(&root.join(rel), true);
        }
        if !saved.selected.is_empty() {
            pane.restore_selection = Some(root.join(&saved.selected));
        }
        pane
    }

    /// The root directory of the tree.
    pub fn root(&self) -> &Path {
        self.tree.root_path()
    }

    fn parent_path(&self) -> PathBuf {
        self.root().join("..")
    }

    fn is_parent_path(&self, path: &Path) -> bool {
        self.has_parent && path == self.parent_path()
    }

    fn is_parent_row(&self, row: &Row) -> bool {
        self.is_parent_path(&row.path)
    }

    fn parent_selected(&self) -> bool {
        self.is_parent_path(&self.selected)
    }

    /// The visible rows, including the workspace's parent when it is known.
    fn rows(&self) -> Arc<Vec<Row>> {
        let tree = self.tree.rows();
        if !self.has_parent {
            return tree;
        }
        // Kept as long as the tree keeps its rows: one drawing asks for them several times.
        if let Some((of, rows)) = self.rows_with_parent.borrow().as_ref() {
            if Arc::ptr_eq(of, &tree) {
                return Arc::clone(rows);
            }
        }
        let mut rows = Vec::with_capacity(tree.len() + 1);
        rows.push(Row {
            path: self.parent_path(),
            name: "..".into(),
            depth: 0,
            is_dir: true,
            expanded: false,
        });
        rows.extend(tree.iter().cloned());
        let rows = Arc::new(rows);
        *self.rows_with_parent.borrow_mut() = Some((tree, Arc::clone(&rows)));
        rows
    }

    /// Selects `path` once its containing folders have loaded.
    pub fn reveal(&mut self, path: PathBuf) {
        self.tree.include_path(&path);
        if let Some(dir) = path.parent().filter(|dir| dir.starts_with(self.root())) {
            self.tree.set_expanded(dir, true);
        }
        self.restore_selection = Some(path);
    }

    /// Shows or hides the files `.gitignore` excludes (`.git` stays hidden).
    pub fn toggle_hidden(&mut self, ctx: &mut Ctx) {
        let on = !self.tree.show_ignored();
        self.tree.set_show_ignored(on);
        ctx.notify(if on {
            t!("Hidden files shown: what .gitignore leaves out is listed (h hides them)")
        } else {
            t!("Hidden files hidden (h shows them)")
        });
    }

    /// Re-reads the directories that were read, keeping what is expanded. The listings arrive
    /// on later ticks; a selected entry that is gone then falls back to the root.
    pub fn refresh(&mut self) {
        self.tree.refresh();
    }

    /// Applies listings until nothing is loading or `timeout` passes; returns whether the tree
    /// settled. For callers that need the tree complete, such as tests; the UI polls on its tick.
    pub fn wait_idle(&mut self, timeout: std::time::Duration) -> bool {
        let start = std::time::Instant::now();
        loop {
            let changed = self.poll_tree();
            if !changed && !self.tree.is_loading() {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Applies directory listings that have arrived. Returns true when the tree changed.
    fn poll_tree(&mut self) -> bool {
        if !self.tree.poll() {
            return false;
        }
        let rows = self.rows();
        if let Some(path) = &self.restore_selection {
            if rows.iter().any(|r| &r.path == path) {
                self.selected = path.clone();
                self.restore_selection = None;
            }
        }
        if !self.tree.is_loading() {
            let requested_missing = self.restore_selection.take().is_some();
            if requested_missing || !rows.iter().any(|r| r.path == self.selected) {
                self.selected = self.root().to_path_buf();
            }
            let existing: HashSet<PathBuf> = self
                .tree
                .entries()
                .into_iter()
                .map(|row| row.path.clone())
                .collect();
            self.marks.retain(|path| existing.contains(path));
        }
        true
    }

    fn index_in(&self, rows: &[Row]) -> usize {
        rows.iter()
            .position(|r| r.path == self.selected)
            .unwrap_or(0)
    }

    fn select(&mut self, rows: &[Row], index: isize) {
        let index = index.clamp(0, rows.len() as isize - 1) as usize;
        self.selected = rows[index].path.clone();
    }

    fn visible_markable(&self) -> Vec<PathBuf> {
        self.rows()
            .iter()
            .filter(|row| !self.is_parent_row(row) && row.path != self.root())
            .map(|row| row.path.clone())
            .collect()
    }

    /// Marked paths in tree order, without children already taken along by a marked folder.
    fn work_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for row in self.tree.entries().into_iter().skip(1) {
            if !self.marks.contains(&row.path) {
                continue;
            }
            if paths
                .iter()
                .any(|parent: &PathBuf| row.path.starts_with(parent))
            {
                continue;
            }
            paths.push(row.path);
        }
        paths
    }

    fn row_for(&self, path: &Path) -> Option<Row> {
        self.tree.entries().into_iter().find(|row| row.path == path)
    }

    fn set_pending_group(&mut self, kind: PendingGroupKind) {
        self.pending_group = Some(PendingGroup {
            id: self.marks.generation(),
            paths: self.work_paths(),
            kind,
        });
    }

    fn take_pending_group(
        &mut self,
        kind: PendingGroupKind,
        ctx: &mut Ctx,
    ) -> Option<PendingGroup> {
        let pending = self.pending_group.take();
        let unchanged = pending.as_ref().is_some_and(|pending| {
            pending.kind == kind
                && pending.id == self.marks.generation()
                && pending.paths == self.work_paths()
                && !pending.paths.is_empty()
        });
        if !unchanged {
            ctx.notify(t!("the marked entries changed; open the prompt again"));
            return None;
        }
        pending
    }

    fn remember_download_selection(&mut self) -> Option<Vec<PathBuf>> {
        let (paths, mark_generation, selected) = if self.marks.is_empty() {
            if self.parent_selected() || self.selected == self.root() {
                return None;
            }
            (
                vec![self.selected.clone()],
                None,
                Some(self.selected.clone()),
            )
        } else {
            (self.work_paths(), Some(self.marks.generation()), None)
        };
        if paths.is_empty() {
            return None;
        }
        self.pending_download = Some(PendingDownload {
            paths: paths.clone(),
            mark_generation,
            selected,
        });
        Some(paths)
    }

    fn take_download_selection(&mut self, ctx: &mut Ctx) -> Option<PendingDownload> {
        let pending = self.pending_download.take()?;
        let unchanged = match pending.mark_generation {
            Some(generation) => {
                generation == self.marks.generation() && pending.paths == self.work_paths()
            }
            None => {
                self.marks.is_empty()
                    && pending.selected.as_ref() == Some(&self.selected)
                    && pending.paths.as_slice() == [self.selected.clone()]
            }
        };
        if !unchanged {
            ctx.notify(t!("the selected entries changed; open the prompt again"));
            return None;
        }
        Some(pending)
    }

    fn submit_transfer(
        &mut self,
        operation: TransferOperation,
        collision_policy: TransferCollisionPolicy,
        marked_paths: Vec<PathBuf>,
        mark_generation: Option<u64>,
        ctx: &mut Ctx,
    ) {
        match self.prepare_transfer(operation, collision_policy, marked_paths, mark_generation) {
            Ok(request) => ctx.start_transfer(request),
            Err(error) => ctx.notify(error),
        }
    }

    /// The app attaches a live source capability to this request after confirmation.
    pub fn prepare_remote_copy(
        &mut self,
        sources: Vec<RelPath>,
        destination: RelPath,
    ) -> Result<TransferRequest, String> {
        if !self.app_file_operations
            || self.paste_folder() != Some(destination.to_local(self.root()).as_path())
        {
            return Err(t!("Select a destination folder."));
        }
        self.prepare_transfer(
            TransferOperation::RemoteCopy {
                sources,
                destination,
            },
            TransferCollisionPolicy::Ask,
            Vec::new(),
            None,
        )
    }

    fn prepare_transfer(
        &mut self,
        operation: TransferOperation,
        collision_policy: TransferCollisionPolicy,
        marked_paths: Vec<PathBuf>,
        mark_generation: Option<u64>,
    ) -> Result<TransferRequest, String> {
        if self.operation_busy() {
            return Err(t!("another transfer is still running"));
        }
        static NEXT_TRANSFER_REQUEST_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let request_id = TransferRequestId(
            NEXT_TRANSFER_REQUEST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );
        self.pending_transfer = Some(PendingTransfer {
            request: request_id,
            marked_paths,
            mark_generation,
        });
        Ok(TransferRequest {
            id: request_id,
            workspace_generation: self.workspace_generation,
            mark_generation,
            collision_policy,
            operation,
        })
    }

    fn transfer_selection_is_current(
        &self,
        marked_paths: &[PathBuf],
        mark_generation: Option<u64>,
    ) -> bool {
        match mark_generation {
            Some(generation) => {
                self.marks.generation() == generation && self.work_paths() == marked_paths
            }
            None => true,
        }
    }

    /// Rows the wheel moves the view by.
    const WHEEL_ROWS: isize = 3;

    /// Click keeps one ordinary selection; Ctrl and Shift clicks change marks. A press on a
    /// marked row may drag all marks, but a release without a drag clears them.
    fn mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let rows = self.rows();
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(row) = rows.get(self.top + ev.row as usize).cloned() else {
                    return Handled::No;
                };
                let old_selected = self.selected.clone();
                let was_selected = row.path == old_selected;
                let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
                let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
                if ctrl {
                    if row.path != self.root() && !self.is_parent_row(&row) {
                        self.marks.toggle(row.path.clone());
                    }
                } else if shift {
                    if row.path != self.root() && !self.is_parent_row(&row) {
                        let ordered = self.visible_markable();
                        self.marks.range(&ordered, &old_selected, &row.path);
                    }
                } else if !self.marks.contains(&row.path) {
                    self.marks.clear();
                }
                self.selected = row.path.clone();
                if self.is_parent_row(&row) {
                    self.dragging = None;
                    if !ctrl && !shift {
                        if ctx.double_click() {
                            ctx.run("workspace.parent", Vec::new());
                        } else {
                            ctx.run("workspace.parent_selected", Vec::new());
                        }
                    }
                    return Handled::Yes;
                }
                let sources = if self.marks.contains(&row.path) {
                    self.work_paths()
                } else {
                    vec![row.path.clone()]
                };
                self.dragging = Some(Dragging {
                    sources,
                    into: None,
                    moved: false,
                    database_click: !ctrl
                        && !shift
                        && !ctx.double_click()
                        && !row.is_dir
                        && self.marks.is_empty()
                        && database_name(&row.path),
                    clear_on_release: !ctrl && !shift && self.marks.contains(&row.path),
                });
                if !ctrl && !shift {
                    if row.is_dir {
                        if was_selected {
                            self.tree.set_expanded(&row.path, !row.expanded);
                        }
                    } else if ctx.double_click() {
                        if self.marks.is_empty() {
                            ctx.open_file(row.path);
                        } else {
                            self.open_marked(ctx);
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.restore_selection = None;
                self.dragging = None;
                let Some(row) = rows.get(self.top + ev.row as usize).cloned() else {
                    self.marks.clear();
                    self.selected = self.root().to_owned();
                    return Handled::Yes;
                };
                if !self.marks.contains(&row.path) {
                    self.marks.clear();
                }
                self.selected = row.path;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let root = self.root().to_path_buf();
                let parent = self.parent_path();
                let has_parent = self.has_parent;
                let Some(drag) = self.dragging.as_mut() else {
                    return Handled::No;
                };
                drag.moved = true;
                let under = rows.get(self.top + ev.row as usize);
                drag.into = under
                    .filter(|row| !has_parent || row.path != parent)
                    .map(|row| {
                        if row.is_dir {
                            row.path.clone()
                        } else {
                            row.path.parent().unwrap_or(&root).to_path_buf()
                        }
                    })
                    .filter(|dir| {
                        drag.sources.iter().all(|source| !dir.starts_with(source))
                            && drag
                                .sources
                                .iter()
                                .any(|source| Some(dir.as_path()) != source.parent())
                    });
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(drag) = self.dragging.take() {
                    if drag.moved {
                        if let Some(into) = drag.into {
                            if drag.sources.len() > 1 || !self.marks.is_empty() {
                                self.move_prompt_for_group(&into, ctx);
                            } else if let Some(source) = drag.sources.first() {
                                self.move_prompt_for(source, &into, ctx);
                            }
                        }
                    } else if drag.database_click {
                        if let Some(path) = drag.sources.first() {
                            // The app checks the content again after fetching a remote copy.
                            if self.app_file_operations || is_sqlite(path) {
                                ctx.open_file(path.clone());
                            }
                        }
                    } else if drag.clear_on_release {
                        self.marks.clear();
                    }
                }
            }
            MouseEventKind::ScrollUp => self.wheel(&rows, -Self::WHEEL_ROWS),
            MouseEventKind::ScrollDown => self.wheel(&rows, Self::WHEEL_ROWS),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn wheel(&mut self, rows: &[Row], delta: isize) {
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        let height = self.page_height.max(1);
        self.top = (self.top as isize + delta).clamp(0, last as isize) as usize;
        let index = self.index_in(rows);
        if index < self.top {
            self.selected = rows[self.top].path.clone();
        } else if index >= self.top + height {
            self.selected = rows[(self.top + height - 1).min(last)].path.clone();
        }
    }

    fn key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if key.modifiers.contains(KeyModifiers::ALT)
            || (ctrl && !matches!(key.code, KeyCode::Char('a' | 'A')))
        {
            return Handled::No;
        }
        if key.code != KeyCode::Delete {
            self.delete_armed = None;
            self.delete_group_armed = None;
        }
        let rows = self.rows();
        let index = self.index_in(&rows);
        let current = &rows[index];
        let page = self.page_height.max(1) as isize;
        let here = index as isize;
        match key.code {
            KeyCode::Esc if self.active_transfer.is_some() => {
                if let Some(active) = &self.active_transfer {
                    ctx.cancel_transfer(active.job);
                }
            }
            KeyCode::Esc if self.queue.is_some() => {
                if let Some(queue) = &mut self.queue {
                    queue.stop = true;
                    if queue.running.is_none() {
                        self.finish_queue(ctx);
                    }
                }
            }
            KeyCode::Esc if !self.marks.is_empty() => self.marks.clear(),
            KeyCode::Char(' ') if !ctrl && !shift => {
                if current.path != self.root() && !self.is_parent_row(current) {
                    self.marks.toggle(current.path.clone());
                }
                self.select(&rows, here + 1);
            }
            KeyCode::Char('a' | 'A') if ctrl => {
                let root = self.root().to_path_buf();
                let folder = if current.path == root {
                    root.clone()
                } else {
                    current.path.parent().unwrap_or(&root).to_path_buf()
                };
                let keys: Vec<PathBuf> = rows
                    .iter()
                    .filter(|row| {
                        !self.is_parent_row(row)
                            && row.path != root
                            && row.path.parent() == Some(&folder)
                    })
                    .map(|row| row.path.clone())
                    .collect();
                self.marks.set(keys, Some(current.path.clone()));
            }
            KeyCode::Up | KeyCode::Down if shift => {
                let next = if key.code == KeyCode::Up {
                    here - 1
                } else {
                    here + 1
                };
                self.select(&rows, next);
                let ordered = self.visible_markable();
                let from = if current.path == self.root() || self.is_parent_row(current) {
                    self.selected.clone()
                } else {
                    current.path.clone()
                };
                self.marks.anchored_range(&ordered, &from, &self.selected);
            }
            KeyCode::Up => self.select(&rows, here - 1),
            KeyCode::Down => self.select(&rows, here + 1),
            KeyCode::PageUp => self.select(&rows, here - page),
            KeyCode::PageDown => self.select(&rows, here + page),
            KeyCode::Home => self.select(&rows, 0),
            KeyCode::End => self.select(&rows, rows.len() as isize - 1),
            KeyCode::Right => {
                if current.is_dir && !current.expanded {
                    self.tree.set_expanded(&current.path, true);
                } else if current.is_dir {
                    self.select(&rows, here + 1);
                }
            }
            KeyCode::Left => {
                if current.is_dir && current.expanded {
                    self.tree.set_expanded(&current.path, false);
                } else if let Some(parent) = rows[..index]
                    .iter()
                    .rposition(|r| r.depth + 1 == current.depth && !self.is_parent_row(r))
                {
                    self.selected = rows[parent].path.clone();
                }
            }
            KeyCode::Backspace => {
                if current.path == self.root() {
                    if self.has_parent {
                        self.selected = self.parent_path();
                    }
                } else if !self.is_parent_row(current) {
                    let parent = current.path.parent().unwrap_or(self.root());
                    self.selected = parent.to_path_buf();
                }
            }
            KeyCode::Enter if self.is_parent_row(current) => {
                ctx.run("workspace.parent", Vec::new());
            }
            KeyCode::Enter if !self.marks.is_empty() => self.open_marked(ctx),
            KeyCode::Enter => {
                if current.is_dir {
                    let expanded = current.expanded;
                    self.tree.set_expanded(&current.path, !expanded);
                } else {
                    ctx.open_file(current.path.clone());
                }
            }
            KeyCode::F(4) => {
                if !current.is_dir && !self.is_parent_row(current) {
                    ctx.open_file(current.path.clone());
                }
            }
            KeyCode::Char('p') => {
                if !current.is_dir {
                    ctx.run(
                        "file.preview",
                        vec![current.path.to_string_lossy().into_owned()],
                    );
                }
            }
            KeyCode::Char('P') => {
                if !current.is_dir {
                    ctx.run(
                        "file.preview_web",
                        vec![current.path.to_string_lossy().into_owned()],
                    );
                }
            }
            KeyCode::F(5) => self.refresh(),
            KeyCode::Char('u') => self.upload_prompt(ctx),
            KeyCode::Char('d') => self.download_prompt(ctx),
            KeyCode::Char('h') => self.toggle_hidden(ctx),
            KeyCode::Char('n') => self.new_prompt("files new_file ", ctx),
            KeyCode::Char('N') => self.new_prompt("files new_folder ", ctx),
            KeyCode::F(2) => self.rename_prompt(ctx),
            KeyCode::Char('m') => self.move_prompt(ctx),
            KeyCode::Delete => self.delete(ctx),
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

impl FilesPane {
    /// Reserve a transfer for a staged cloud selection, using the same
    /// destination and conflict policy as a local upload.
    pub fn prepare_import(
        &mut self,
        source: PathBuf,
        destination: RelPath,
    ) -> Result<TransferRequest, String> {
        if self
            .upload_dir()
            .and_then(|dir| RelPath::from_local(self.root(), &dir).ok())
            != Some(destination.clone())
        {
            return Err(t!("the selected entries changed; open the prompt again"));
        }
        self.prepare_transfer(
            TransferOperation::Upload {
                sources: vec![source],
                destination,
            },
            TransferCollisionPolicy::Ask,
            Vec::new(),
            None,
        )
    }

    /// The folder an upload goes to: the selected folder, or the selected file's.
    pub fn upload_dir(&self) -> Option<PathBuf> {
        if self.parent_selected() {
            return None;
        }
        Some(
            match self.tree.rows().iter().find(|r| r.path == self.selected) {
                Some(row) if !row.is_dir => row
                    .path
                    .parent()
                    .map_or_else(|| self.root().to_path_buf(), Path::to_path_buf),
                _ => self.selected.clone(),
            },
        )
    }

    /// The selected row when it is a file.
    fn selected_file(&self) -> Option<PathBuf> {
        self.tree
            .rows()
            .iter()
            .find(|r| r.path == self.selected && !r.is_dir)
            .map(|r| r.path.clone())
    }

    /// The selected entry as a path from the root; `None` for the root itself.
    fn selected_rel(&self) -> Option<RelPath> {
        if self.parent_selected() {
            return None;
        }
        RelPath::from_local(self.root(), &self.selected)
            .ok()
            .filter(|rel| !rel.as_str().is_empty())
    }

    /// `files new_file ` or `files new_folder `, with the folder it goes into, on the command
    /// line.
    fn new_prompt(&mut self, start: &str, ctx: &mut Ctx) {
        let Some(upload_dir) = self.upload_dir() else {
            return ctx.notify(t!("select a file or a folder"));
        };
        let dir = match RelPath::from_local(self.root(), &upload_dir) {
            // Display renders the root as ".", which is not a valid path component.
            Ok(dir) if dir.is_root() => String::new(),
            Ok(dir) => format!("{dir}/"),
            Err(error) => return ctx.notify(error.to_string()),
        };
        ctx.run("cmdline.prefill", vec![format!("{start}{dir}")]);
    }

    /// `files rename <entry> --to <its name>` on the command line, to edit the name.
    fn rename_prompt(&mut self, ctx: &mut Ctx) {
        let Some(rel) = self.selected_rel() else {
            return ctx.notify(t!("select a file or a folder"));
        };
        let name = self
            .selected
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        ctx.run(
            "cmdline.prefill",
            vec![format!("files rename {rel} --to {name}")],
        );
    }

    fn open_marked(&mut self, ctx: &mut Ctx) {
        let files: Vec<PathBuf> = self
            .work_paths()
            .into_iter()
            .filter(|path| self.row_for(path).is_some_and(|row| !row.is_dir))
            .collect();
        if files.len() > 20 {
            let generation = self.marks.generation();
            let now = Instant::now();
            let confirmed = self.open_armed.is_some_and(|(old, at)| {
                old == generation && now.duration_since(at) < CONFIRM_WITHIN
            });
            if !confirmed {
                self.open_armed = Some((generation, now));
                ctx.notify(t!(
                    "Enter again opens {count} marked files",
                    count = files.len()
                ));
                return;
            }
        }
        self.open_armed = None;
        for path in files {
            ctx.open_file(path);
        }
    }

    fn marked_summary(&self, paths: &[PathBuf]) -> (usize, usize, String) {
        let mut files = 0;
        let mut folders = 0;
        let mut names = Vec::new();
        for path in paths {
            if self.row_for(path).is_some_and(|row| row.is_dir) {
                folders += 1;
            } else {
                files += 1;
            }
            if names.len() < 3 {
                names.push(
                    RelPath::from_local(self.root(), path)
                        .map(|rel| rel.to_string())
                        .unwrap_or_else(|_| path.display().to_string()),
                );
            }
        }
        let more = paths.len().saturating_sub(names.len());
        let names = if more == 0 {
            names.join(", ")
        } else {
            t!("{names}, and {more} more", names = names.join(", "), more)
        };
        (files, folders, names)
    }

    /// Delete: asks, and a second one on the same unchanged set deletes it. The app first checks
    /// every entry together for unsaved or not-yet-on-host text.
    fn delete(&mut self, ctx: &mut Ctx) {
        if !self.marks.is_empty() {
            let paths = self.work_paths();
            let generation = self.marks.generation();
            let now = Instant::now();
            if let Some((old, last)) = &mut self.delete_group_armed {
                let since = now.duration_since(*last);
                if *old == generation && since < CONFIRM_WITHIN {
                    if since < HELD_DOWN {
                        *last = now;
                        return;
                    }
                    self.delete_group_armed = None;
                    self.delete_check = Some((generation, paths.clone()));
                    ctx.check_delete_group(generation, paths);
                    return;
                }
            }
            self.delete_group_armed = Some((generation, now));
            let (files, folders, names) = self.marked_summary(&paths);
            ctx.notify(t!(
                "Delete again deletes {files} files and {folders} folders for good: {names}",
                files,
                folders,
                names
            ));
            return;
        }
        let Some(rel) = self.selected_rel() else {
            return ctx.notify(t!("select a file or a folder"));
        };
        let now = Instant::now();
        if let Some((path, last)) = &mut self.delete_armed {
            let since = now.duration_since(*last);
            if *path == self.selected && since < CONFIRM_WITHIN {
                if since < HELD_DOWN {
                    *last = now;
                    return;
                }
                self.delete_armed = None;
                let path = self.selected.to_string_lossy().into_owned();
                return ctx.run("files.delete_now", vec![path]);
            }
        }
        self.delete_armed = Some((self.selected.clone(), now));
        let folder = self.selected_file().is_none();
        ctx.notify(if folder {
            t!(
                "Delete again deletes {path} for good, with everything in it, hidden files too",
                path = rel
            )
        } else {
            t!("Delete again deletes {path} for good", path = rel)
        });
    }

    /// Deletes the entry at `path`, as it is: no command line has split it into words.
    fn delete_now(&mut self, path: &Path, queued: Option<(u64, u64)>, ctx: &mut Ctx) {
        let rel = match RelPath::from_local(self.root(), path) {
            Ok(rel) if !rel.as_str().is_empty() => rel,
            _ => return ctx.notify(t!("select a file or a folder")),
        };
        if self.app_file_operations {
            let operation = WorkspaceFileOperation::Delete(path.to_path_buf());
            ctx.workspace_file_operation(match queued {
                Some((queue, operation_id)) => WorkspaceFileOperation::Queued {
                    queue,
                    operation_id,
                    operation: Box::new(operation),
                },
                None => operation,
            });
            return;
        }
        if self.transfer.is_none() {
            self.deleting = Some(path.to_path_buf());
        }
        let parent = path.parent().map(Path::to_path_buf);
        let backend = self.backend.clone();
        self.start(
            ctx,
            t!("deleting {path}…", path = rel),
            move || match backend.remove(&rel) {
                Ok(()) => Ok((t!("deleted {path}", path = rel), parent)),
                Err(e) => Err(t!("not deleted: {e}", e)),
            },
        );
    }

    /// Opens the move prompt for the marked group, or for the selected entry when none are marked.
    fn move_prompt(&mut self, ctx: &mut Ctx) {
        if !self.marks.is_empty() {
            self.set_pending_group(PendingGroupKind::Move);
            ctx.run("cmdline.prefill", vec!["files move_marked ".into()]);
            return;
        }
        let Some(rel) = self.selected_rel() else {
            return ctx.notify(t!("select a file or a folder"));
        };
        ctx.run("cmdline.prefill", vec![format!("files move {rel} --into ")]);
    }

    fn move_prompt_for_group(&mut self, into: &Path, ctx: &mut Ctx) {
        let Ok(dir) = RelPath::from_local(self.root(), into) else {
            return;
        };
        let dir = if dir.as_str().is_empty() {
            ".".to_string()
        } else {
            dir.to_string()
        };
        self.set_pending_group(PendingGroupKind::Move);
        ctx.run("cmdline.prefill", vec![format!("files move_marked {dir}")]);
    }

    /// A drop: the move on the command line, which Enter does and Esc leaves.
    fn move_prompt_for(&mut self, source: &Path, into: &Path, ctx: &mut Ctx) {
        let (Ok(from), Ok(dir)) = (
            RelPath::from_local(self.root(), source),
            RelPath::from_local(self.root(), into),
        ) else {
            return;
        };
        let dir = if dir.as_str().is_empty() {
            ".".to_string()
        } else {
            dir.to_string()
        };
        ctx.run(
            "cmdline.prefill",
            vec![format!("files move {from} --into {dir}")],
        );
    }

    /// A path from the root as typed, `.` or nothing being the root.
    fn typed_rel(&self, text: &str) -> Result<RelPath, String> {
        let text = text.trim().trim_end_matches('/');
        if text.is_empty() || text == "." {
            return Ok(RelPath::root());
        }
        RelPath::parse(text).map_err(|e| e.to_string())
    }

    /// `files new_file <path>` and `files new_folder <path>`: an empty file (opened) or a
    /// folder, never over something already there.
    fn create(&mut self, folder: bool, args: &[String], ctx: &mut Ctx) {
        let text = args.join(" ");
        let rel = match self.typed_rel(&text) {
            Ok(rel) if !rel.as_str().is_empty() => rel,
            Ok(_) if folder => return ctx.notify(t!("usage: files new_folder <path>")),
            Ok(_) => return ctx.notify(t!("usage: files new_file <path>")),
            Err(e) => return ctx.notify(e),
        };
        let target = rel.to_local(self.root());
        if self.app_file_operations {
            ctx.workspace_file_operation(WorkspaceFileOperation::Create {
                path: target,
                folder,
            });
            return;
        }
        let backend = self.backend.clone();
        let shown = rel.to_string();
        if self.transfer.is_none() && !folder {
            self.open_when_made = Some(target.clone());
        }
        self.start(ctx, String::new(), move || {
            let made = if folder {
                backend.create_dir(&rel)
            } else {
                backend.write_file(&rel, b"", false)
            };
            match made {
                Ok(()) => Ok((t!("created {path}", path = shown), Some(target))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(t!("{path} already exists", path = shown))
                }
                Err(e) => Err(t!("not created: {e}", e)),
            }
        });
    }

    /// `files rename <entry> --to <name>` and `files move <entry> --into <folder>`.
    fn relocate(&mut self, args: &[String], ctx: &mut Ctx) {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let Some(at) = words.iter().position(|w| *w == "--to" || *w == "--into") else {
            return ctx.notify(t!(
                "usage: files rename <path> --to <name>, files move <path> --into <folder>"
            ));
        };
        let renaming = words[at] == "--to";
        let from = match self.typed_rel(&words[..at].join(" ")) {
            Ok(rel) if !rel.as_str().is_empty() => rel,
            Ok(_) => return ctx.notify(t!("select a file or a folder")),
            Err(e) => return ctx.notify(e),
        };
        let rest = words[at + 1..].join(" ");
        let name = from
            .as_str()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        let parent = from
            .as_str()
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
            .to_string();
        let to = if renaming {
            if rest.trim().is_empty() || rest.contains('/') {
                return ctx.notify(t!("a new name, without /"));
            }
            let name = rest.trim();
            self.typed_rel(&if parent.is_empty() {
                name.to_string()
            } else {
                format!("{parent}/{name}")
            })
        } else {
            self.typed_rel(&rest).and_then(|dir| {
                let joined = if dir.as_str().is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                RelPath::parse(&joined).map_err(|e| e.to_string())
            })
        };
        let to = match to {
            Ok(to) => to,
            Err(e) => return ctx.notify(e),
        };
        if to == from {
            return;
        }
        if to.as_str().starts_with(&format!("{}/", from.as_str())) {
            return ctx.notify(t!("a folder cannot go into itself"));
        }
        self.relocate_path(
            from.to_local(self.root()),
            to.to_local(self.root()),
            None,
            ctx,
        );
    }

    fn move_marked(&mut self, args: &[String], ctx: &mut Ctx) {
        let Some(pending) = self.take_pending_group(PendingGroupKind::Move, ctx) else {
            return;
        };
        let into = match self.typed_rel(&args.join(" ")) {
            Ok(rel) => rel.to_local(self.root()),
            Err(error) => return ctx.notify(error),
        };
        self.queue_moves(pending.id, pending.paths, into, ctx);
    }

    /// Cut takes a snapshot of the deduplicated roots. Release the marks so
    /// keyboard navigation can immediately choose a destination folder.
    pub fn clear_cut_marks(&mut self) -> Result<(), String> {
        if self.operation_busy() {
            return Err(t!("another file operation is still running"));
        }
        self.marks.clear();
        self.pending_group = None;
        self.delete_armed = None;
        self.delete_group_armed = None;
        Ok(())
    }

    pub fn paste_folder(&self) -> Option<&Path> {
        (self.marks.is_empty()
            && !self.parent_selected()
            && (self.selected == self.root()
                || self.row_for(&self.selected).is_some_and(|row| row.is_dir)))
        .then_some(self.selected.as_path())
    }

    /// Typed paths, not a reconstructed command line. The app checks the slot,
    /// generation and transfer reservations before handing us the exact plan.
    pub fn paste_cut(
        &mut self,
        paths: Vec<PathBuf>,
        into: PathBuf,
        ctx: &mut Ctx,
    ) -> Result<(), String> {
        if self.operation_busy() {
            return Err(t!("another file operation is still running"));
        }
        if self.paste_folder() != Some(&into)
            || paths.is_empty()
            || paths.iter().any(|path| {
                path == self.root()
                    || !path.starts_with(self.root())
                    || into.starts_with(path)
                    || path.parent() == Some(&into)
                    || RelPath::from_local(self.root(), path).is_err()
            })
        {
            return Err(t!("select a file or a folder"));
        }
        if paths.len() == 1 {
            let source = paths.into_iter().next().unwrap();
            let target = into.join(source.file_name().unwrap());
            self.relocate_path(source, target, None, ctx);
        } else {
            // The existing queue removes marks only on success, leaving failed
            // and not-yet-started roots available to inspect or cut again.
            self.marks.set(paths.iter().cloned(), None);
            self.queue_moves(self.marks.generation(), paths, into, ctx);
        }
        Ok(())
    }

    fn queue_moves(&mut self, id: u64, paths: Vec<PathBuf>, into: PathBuf, ctx: &mut Ctx) {
        let actions = paths
            .into_iter()
            .map(|from| QueueAction::Move {
                from,
                into: into.clone(),
            })
            .collect();
        self.start_queue(id, actions, Vec::new(), ctx);
    }

    fn relocate_path(
        &mut self,
        source: PathBuf,
        target: PathBuf,
        queued: Option<(u64, u64)>,
        ctx: &mut Ctx,
    ) {
        if self.app_file_operations {
            let operation = WorkspaceFileOperation::Move {
                from: source,
                to: target,
            };
            ctx.workspace_file_operation(match queued {
                Some((queue, operation_id)) => WorkspaceFileOperation::Queued {
                    queue,
                    operation_id,
                    operation: Box::new(operation),
                },
                None => operation,
            });
            return;
        }
        if self.transfer.is_some() {
            return ctx.notify(t!("a copy is still running"));
        }
        let (Ok(from), Ok(to)) = (
            RelPath::from_local(self.root(), &source),
            RelPath::from_local(self.root(), &target),
        ) else {
            return ctx.notify(t!("the entry is outside the files root"));
        };
        self.moving = Some((source.clone(), target.clone()));
        let backend = self.backend.clone();
        let (shown_from, shown_to) = (from.to_string(), to.to_string());
        self.start(ctx, String::new(), move || {
            match backend.rename(&from, &to) {
                Ok(()) => Ok((
                    t!("moved {from} to {to}", from = shown_from, to = shown_to),
                    Some(target),
                )),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(t!("{path} already exists", path = shown_to))
                }
                Err(e) => Err(t!("not moved: {e}", e)),
            }
        });
    }

    fn upload_prompt(&mut self, ctx: &mut Ctx) {
        if self.parent_selected() {
            ctx.notify(t!("select a file or a folder"));
        } else {
            ctx.run("cmdline.prefill", vec!["files upload ".into()]);
        }
    }

    fn download_prompt(&mut self, ctx: &mut Ctx) {
        let Some(paths) = self.remember_download_selection() else {
            return ctx.notify(t!("select a file or a folder to download"));
        };
        let marked_or_folder = !self.marks.is_empty()
            || paths.len() > 1
            || paths
                .first()
                .and_then(|path| self.row_for(path))
                .is_some_and(|row| row.is_dir);
        let destination = if marked_or_folder {
            default_download_dir()
        } else {
            default_download_dir().join(paths[0].file_name().unwrap_or_default())
        };
        let command = if self.marks.is_empty() {
            "files download"
        } else {
            "files download_marked"
        };
        ctx.run(
            "cmdline.prefill",
            vec![format!("{command} {}", destination.display())],
        );
    }

    /// Submits the local file or folder `args` names into the selected workspace folder.
    fn upload(&mut self, args: &[String], ctx: &mut Ctx) {
        let (overwrite, text) = overwrite_and_path(args);
        if text.is_empty() {
            ctx.notify(t!(
                "usage: files upload [--overwrite] <local file-or-folder>"
            ));
            return;
        }
        self.upload_sources(overwrite, vec![expand_home(&text)], ctx);
    }

    fn upload_many(&mut self, args: &[String], ctx: &mut Ctx) {
        let overwrite = args.first().is_some_and(|arg| arg == "--overwrite");
        let paths = if overwrite { &args[1..] } else { args };
        if paths.is_empty() {
            ctx.notify(t!(
                "usage: files upload [--overwrite] <local file-or-folder>"
            ));
            return;
        }
        let sources = paths.iter().map(|path| expand_home(path)).collect();
        self.upload_sources(overwrite, sources, ctx);
    }

    fn upload_sources(&mut self, overwrite: bool, sources: Vec<PathBuf>, ctx: &mut Ctx) {
        if sources.iter().any(|source| source.file_name().is_none()) {
            return ctx.notify(t!("select a file or a folder to upload"));
        }
        let Some(dir) = self.upload_dir() else {
            return ctx.notify(t!("select a file or a folder"));
        };
        let destination = match RelPath::from_local(self.root(), &dir) {
            Ok(destination) => destination,
            Err(error) => return ctx.notify(error.to_string()),
        };
        self.submit_transfer(
            TransferOperation::Upload {
                sources,
                destination,
            },
            if overwrite {
                TransferCollisionPolicy::OverwriteExisting
            } else {
                TransferCollisionPolicy::Ask
            },
            Vec::new(),
            None,
            ctx,
        );
    }

    /// Submits the selected file or folder. A single file keeps the existing explicit-target
    /// syntax; folders and marked roots map into the named local container.
    fn download(&mut self, args: &[String], ctx: &mut Ctx) {
        let had_prompt = self.pending_download.is_some();
        let pending = if had_prompt {
            let Some(pending) = self.take_download_selection(ctx) else {
                return;
            };
            pending
        } else {
            if self.remember_download_selection().is_none() {
                return ctx.notify(t!("select a file or a folder to download"));
            }
            self.pending_download.take().expect("remembered selection")
        };
        self.submit_download(pending, args, ctx);
    }

    fn download_marked(&mut self, args: &[String], ctx: &mut Ctx) {
        if self.pending_download.is_none() {
            return ctx.notify(t!("the marked entries changed; open the prompt again"));
        }
        let Some(pending) = self.take_download_selection(ctx) else {
            return;
        };
        if pending.mark_generation.is_none() {
            return ctx.notify(t!("select marked files or folders"));
        }
        self.submit_download(pending, args, ctx);
    }

    fn submit_download(&mut self, pending: PendingDownload, args: &[String], ctx: &mut Ctx) {
        let (overwrite, text) = overwrite_and_path(args);
        let one_file = pending.paths.len() == 1
            && self
                .row_for(&pending.paths[0])
                .is_some_and(|row| !row.is_dir);
        let mut destination = if text.is_empty() {
            default_download_dir()
        } else {
            expand_home(&text)
        };
        if one_file && pending.mark_generation.is_none() && destination.is_dir() {
            destination.push(pending.paths[0].file_name().unwrap_or_default());
        }
        let mut sources = Vec::with_capacity(pending.paths.len());
        for source in &pending.paths {
            let rel = match RelPath::from_local(self.root(), source) {
                Ok(rel) if !rel.as_str().is_empty() => rel,
                _ => return ctx.notify(t!("select a file or a folder to download")),
            };
            sources.push(rel);
        }
        let marked_paths = if pending.mark_generation.is_some() {
            pending.paths
        } else {
            Vec::new()
        };
        self.submit_transfer(
            TransferOperation::Download {
                sources,
                destination,
                intent: if one_file && pending.mark_generation.is_none() {
                    TransferDestinationIntent::ExactFile
                } else {
                    TransferDestinationIntent::Container
                },
            },
            if overwrite {
                TransferCollisionPolicy::OverwriteExisting
            } else {
                TransferCollisionPolicy::Ask
            },
            marked_paths,
            pending.mark_generation,
            ctx,
        );
    }

    fn operation_busy(&self) -> bool {
        self.queue.is_some()
            || self.transfer.is_some()
            || self.pending_transfer.is_some()
            || self.active_transfer.is_some()
    }

    fn start_queue(
        &mut self,
        id: u64,
        pending: VecDeque<QueueAction>,
        failed: Vec<(PathBuf, String)>,
        ctx: &mut Ctx,
    ) {
        if self.operation_busy() {
            ctx.notify(t!("another file operation is still running"));
            return;
        }
        let title = match pending.front() {
            Some(QueueAction::Delete(_)) => t!("deleting {count} entries", count = pending.len()),
            Some(QueueAction::Move { .. }) => t!("moving {count} entries", count = pending.len()),
            None => t!("file operation"),
        };
        let job = robotou_core::jobs::Job::cancellable(title);
        ctx.job(&job);
        self.queue = Some(WorkQueue {
            id,
            pending,
            running: None,
            next_operation_id: 1,
            done: 0,
            failed,
            stop: false,
            job,
        });
        self.start_next(ctx);
    }

    fn start_next(&mut self, ctx: &mut Ctx) {
        let (action, queue_id, operation_id) = {
            let Some(queue) = &mut self.queue else { return };
            if queue.job.cancelled() {
                queue.stop = true;
            }
            if queue.stop || queue.pending.is_empty() {
                return self.finish_queue(ctx);
            }
            let action = queue.pending.pop_front().expect("queue entry");
            let finished = (queue.done + queue.failed.len()) as u64;
            let total = finished + queue.pending.len() as u64 + 1;
            queue.job.phase(
                action
                    .path()
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            queue
                .job
                .progress(finished, Some(total), robotou_core::jobs::Unit::Items);
            let operation_id = queue.next_operation_id;
            queue.next_operation_id += 1;
            queue.running = Some(RunningQueueAction {
                operation_id,
                path: action.path().to_path_buf(),
            });
            (action, queue.id, operation_id)
        };
        let queued = Some((queue_id, operation_id));
        match action {
            QueueAction::Delete(path) => ctx.check_delete_entry(queue_id, operation_id, path),
            QueueAction::Move { from, into } => {
                if from.parent() == Some(into.as_path()) {
                    return self.complete_queue_entry(true, String::new(), ctx);
                }
                if into.starts_with(&from) {
                    return self.complete_queue_entry(
                        false,
                        t!("a folder cannot go into itself"),
                        ctx,
                    );
                }
                let target = into.join(from.file_name().unwrap_or_default());
                self.relocate_path(from, target, queued, ctx);
            }
        }
    }

    fn complete_queue_entry(&mut self, done: bool, error: String, ctx: &mut Ctx) {
        let Some(queue) = &mut self.queue else { return };
        let path = queue
            .running
            .take()
            .map(|running| running.path)
            .unwrap_or_default();
        if done {
            queue.done += 1;
            self.marks.retain(|marked| !marked.starts_with(&path));
        } else {
            queue.failed.push((path, error));
        }
        if queue.stop || queue.pending.is_empty() {
            self.finish_queue(ctx);
        } else {
            self.start_next(ctx);
        }
    }

    fn finish_queue(&mut self, ctx: &mut Ctx) {
        let Some(mut queue) = self.queue.take() else {
            return;
        };
        for action in queue.pending.drain(..) {
            queue
                .failed
                .push((action.path().to_path_buf(), t!("stopped before it started")));
        }
        let reasons = queue
            .failed
            .iter()
            .take(3)
            .map(|(path, why)| {
                let path = RelPath::from_local(self.root(), path)
                    .map(|rel| rel.to_string())
                    .unwrap_or_else(|_| path.display().to_string());
                format!("{path}: {why}")
            })
            .collect::<Vec<_>>()
            .join("; ");
        let not_done = queue.failed.len();
        let message = if reasons.is_empty() {
            t!(
                "file operation finished: {done} done, {not_done} not done",
                done = queue.done,
                not_done
            )
        } else {
            t!(
                "file operation finished: {done} done, {not_done} not done — {reasons}",
                done = queue.done,
                not_done,
                reasons
            )
        };
        ctx.notify(message);
    }

    /// Runs `copy` on a worker thread; one copy at a time.
    fn start(
        &mut self,
        ctx: &mut Ctx,
        starting: String,
        copy: impl FnOnce() -> Copied + Send + 'static,
    ) {
        if self.transfer.is_some() {
            ctx.notify(t!("a copy is still running"));
            return;
        }
        let (tx, rx) = channel();
        // A copy that says it starts is long enough to show as a job until it ends.
        let job = (!starting.is_empty())
            .then(|| robotou_core::jobs::Job::new(starting.trim_end_matches('…').to_string()));
        if let Some(job) = &job {
            ctx.job(job);
        }
        std::thread::spawn(move || {
            let result = copy();
            drop(job);
            let _ = tx.send(result);
        });
        self.transfer = Some(rx);
        if !starting.is_empty() {
            ctx.notify(starting);
        }
    }

    /// Reports a copy that finished; an uploaded file is shown and selected.
    fn poll_transfer(&mut self, ctx: &mut Ctx) -> bool {
        let Some(rx) = &self.transfer else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(t!("the copy stopped unexpectedly")),
        };
        self.transfer = None;
        let queued = self
            .queue
            .as_ref()
            .is_some_and(|queue| queue.running.is_some());
        let open = self.open_when_made.take();
        let moved = self.moving.take();
        let deleted = self.deleting.take();
        let deleting = deleted.is_some();
        let completion = match result {
            Ok((message, select)) => {
                if !queued {
                    // First, so what the app says about a move is not overwritten by this.
                    ctx.notify(message);
                }
                if let Some(path) = deleted {
                    ctx.removed(path);
                }
                if let Some((from, to)) = moved {
                    ctx.moved(from, to);
                }
                if let Some(path) = open {
                    ctx.open_file(path);
                }
                if let Some(path) = select {
                    if let Some(dir) = path.parent().filter(|dir| dir.starts_with(self.root())) {
                        self.tree.set_expanded(dir, true);
                    }
                    self.restore_selection = Some(path);
                    self.refresh();
                }
                Some((true, String::new()))
            }
            Err(message) => {
                // Part of a folder may be gone.
                if deleting {
                    self.refresh();
                }
                if !queued {
                    ctx.notify(message.clone());
                }
                Some((false, message))
            }
        };
        if queued {
            let (done, error) = completion.expect("copy completion");
            self.complete_queue_entry(done, error, ctx);
        }
        true
    }

    /// Waits for a running copy and applies its listings; for tests.
    #[cfg(test)]
    fn wait_transfer(&mut self, ctx: &mut Ctx) {
        for _ in 0..1000 {
            if self.transfer.is_none() {
                break;
            }
            self.poll_transfer(ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(self.transfer.is_none(), "the copy did not finish");
        self.wait_idle(std::time::Duration::from_secs(10));
    }
}

/// `[--overwrite] <path…>`: whether to replace an existing file, and the path, its words joined
/// again (the command line splits at spaces).
fn overwrite_and_path(args: &[String]) -> (bool, String) {
    let overwrite = args.first().is_some_and(|a| a == "--overwrite");
    let rest = if overwrite { &args[1..] } else { args };
    (overwrite, rest.join(" ").trim().to_string())
}

#[cfg(test)]
thread_local! {
    static TEST_DOWNLOAD_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Where downloads go when no path is given: `~/Downloads`, or home when there is none.
fn default_download_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_DOWNLOAD_DIR.with(|path| path.borrow().clone()) {
        return path;
    }
    let downloads = expand_home("~/Downloads");
    if downloads.is_dir() {
        downloads
    } else {
        expand_home("~")
    }
}

impl Pane for FilesPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        vec![
            Tool::new("+", "files.new_file_prompt", "New file…"),
            Tool::new("+/", "files.new_folder_prompt", "New folder…"),
            Tool::new("⟳", "files.refresh", "Refresh the tree"),
            Tool::new(".*", "files.toggle_hidden", "Show or hide hidden files"),
        ]
    }

    fn tick(&mut self) -> bool {
        self.poll_tree()
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let copied = self.poll_transfer(ctx);
        let changed = self.poll_tree();
        // What the watch saw, for the editor's open files and the git panel (`*`: anything).
        if let Some(seen) = self.tree.take_seen() {
            let args = if seen.all {
                vec!["*".to_string()]
            } else {
                seen.paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect()
            };
            ctx.run("files.changed", args);
        }
        changed || copied
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Files
    }

    fn title(&self) -> String {
        let base = if self.marks.is_empty() {
            t!("files")
        } else {
            t!("files ({count} marked)", count = self.marks.len())
        };
        let Some(active) = &self.active_transfer else {
            return base;
        };
        let phase = match active.status.as_ref().map(|status| status.phase) {
            None | Some(TransferPhase::Requested) => t!("transfer requested"),
            Some(TransferPhase::Scanning) => t!("scanning transfer"),
            Some(TransferPhase::Ready) => t!("transfer ready"),
            Some(TransferPhase::Copying) => t!("copying files"),
            Some(TransferPhase::AwaitingConflict) => t!("waiting for conflict decision"),
            Some(TransferPhase::Stopping) => t!("stopping transfer"),
            Some(TransferPhase::Completed) => t!("transfer completed"),
        };
        format!("{base} — {phase}")
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part == robotou_core::ScrollbarPart::Files {
            let rows = self.rows();
            let height = self.page_height.max(1);
            self.top = first.min(rows.len().saturating_sub(height));
            let index = self.index_in(&rows);
            if index < self.top {
                self.selected = rows[self.top].path.clone();
            } else if index >= self.top + height {
                self.selected = rows[(self.top + height - 1).min(rows.len() - 1)]
                    .path
                    .clone();
            }
        }
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Screen,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        if area.is_empty() {
            return;
        }
        let height = usize::from(area.height);
        self.page_height = height;
        let rows = self.rows();
        let index = self.index_in(&rows);
        let position = robotou_core::ScrollPosition::new(rows.len(), height, self.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        if index < self.top {
            self.top = index;
        } else if index >= self.top + height {
            self.top = index + 1 - height;
        }
        // The selected row is a bar, so its colours stay readable: blue when focused.
        let bar = if focused {
            Style::default().bg(Color::Indexed(24))
        } else {
            Style::default().bg(Color::Indexed(237))
        };
        let guide = Style::default().fg(Color::Indexed(238));
        let fold = Style::default().fg(Color::Indexed(244));
        let width = content.width as usize;
        for (offset, row) in rows.iter().skip(self.top).take(height).enumerate() {
            let y = area.y + offset as u16;
            let selected = self.top + offset == index;
            let target = self
                .dragging
                .as_ref()
                .and_then(|drag| drag.into.as_ref())
                .is_some_and(|into| *into == row.path);
            let on = |style: Style| {
                if selected {
                    style.patch(bar)
                } else if target {
                    // The folder a dragged entry would go into.
                    style.bg(Color::Indexed(22))
                } else {
                    style
                }
            };
            screen.set_style(
                Rect {
                    x: content.x,
                    y,
                    width: content.width,
                    height: 1,
                },
                on(Style::default()),
            );
            let mut x = content.x;
            let mut put = |x: &mut u16, text: &str, style: Style| {
                let used = usize::from(*x - content.x);
                (*x, _) = screen.set_stringn(*x, y, text, width.saturating_sub(used), on(style));
            };
            // Indent guides, one per level. A shape marks rows even without colour.
            put(&mut x, &"│ ".repeat(row.depth), guide);
            if self.marks.contains(&row.path) {
                put(&mut x, "✓ ", Style::default().add_modifier(Modifier::BOLD));
            }
            let marker = if self.is_parent_row(row) {
                "  "
            } else {
                match (row.is_dir, row.expanded) {
                    (true, true) => "▾ ",
                    (true, false) => "▸ ",
                    (false, _) => "  ",
                }
            };
            put(&mut x, marker, fold);
            if icons::shown() && !self.is_parent_row(row) {
                let (icon, colour) = icons::icon(&row.name, row.is_dir, row.expanded);
                if x.saturating_add(1) < content.right() {
                    robotou_core::graphics::icon(x, y, icon, colour);
                }
                put(&mut x, &format!("{icon} "), Style::default().fg(colour));
            }
            put(&mut x, &row.name, self.row_style(row));
            // The git badge, at the right edge when there is room after the name.
            if let Some((badge, colour)) = self.badge(row) {
                let right = content.x + content.width.saturating_sub(2);
                if right > x {
                    screen.set_stringn(
                        right,
                        y,
                        badge,
                        1,
                        on(Style::default().fg(colour).add_modifier(Modifier::BOLD)),
                    );
                }
            }
        }
        if let Some(region) = robotou_core::scrollbar::draw(
            area,
            robotou_core::ScrollPosition::new(rows.len(), height, self.top),
            robotou_core::ScrollbarPart::Files,
            self.tree.content_id(),
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        self.key(key, ctx)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        self.mouse(ev, ctx)
    }

    fn handle_event(&mut self, ev: &PaneEvent, ctx: &mut Ctx) {
        match ev {
            PaneEvent::GitStatus(map) => self.set_git_status(map.as_ref().clone()),
            PaneEvent::FilesChanged(select) => {
                if let Some(path) = select.as_ref().filter(|path| path.starts_with(self.root())) {
                    self.reveal(path.clone());
                }
                self.refresh();
            }
            PaneEvent::DeleteGroupChecked { id, refused } => {
                if self
                    .delete_check
                    .as_ref()
                    .is_some_and(|(pending, _)| pending == id)
                {
                    let (_, paths) = self.delete_check.take().expect("delete check");
                    if let Some(reason) = refused {
                        ctx.notify(reason.clone());
                    } else {
                        let actions = paths.into_iter().map(QueueAction::Delete).collect();
                        self.start_queue(*id, actions, Vec::new(), ctx);
                    }
                }
            }
            PaneEvent::DeleteEntryChecked {
                queue,
                operation_id,
                path,
                refused,
            } => {
                let belongs = self.queue.as_ref().is_some_and(|running| {
                    running.id == *queue
                        && running.running.as_ref().is_some_and(|entry| {
                            entry.operation_id == *operation_id && entry.path == *path
                        })
                });
                if belongs {
                    if let Some(reason) = refused {
                        self.complete_queue_entry(false, reason.clone(), ctx);
                    } else {
                        self.delete_now(path, Some((*queue, *operation_id)), ctx);
                    }
                }
            }
            PaneEvent::WorkspaceFileOperationInterrupted {
                queue,
                operation_id,
            } => {
                if self.queue.as_ref().is_some_and(|running| {
                    running.id == *queue
                        && running
                            .running
                            .as_ref()
                            .is_some_and(|entry| entry.operation_id == *operation_id)
                }) {
                    if let Some(queue) = &mut self.queue {
                        queue.stop = true;
                    }
                }
            }
            PaneEvent::WorkspaceFileOperationFinished {
                queue,
                operation_id,
                path,
                error,
            } => {
                let belongs = self.queue.as_ref().is_some_and(|running| {
                    running.id == *queue
                        && running.running.as_ref().is_some_and(|entry| {
                            entry.operation_id == *operation_id && entry.path == *path
                        })
                });
                if belongs {
                    self.complete_queue_entry(
                        error.is_none(),
                        error.clone().unwrap_or_default(),
                        ctx,
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_transfer_event(&mut self, ev: &TransferPaneEvent, ctx: &mut Ctx) {
        match ev {
            TransferPaneEvent::Started { request, job } => {
                let Some(pending) = self
                    .pending_transfer
                    .take_if(|pending| pending.request == *request)
                else {
                    return;
                };
                if !self
                    .transfer_selection_is_current(&pending.marked_paths, pending.mark_generation)
                {
                    ctx.cancel_transfer(*job);
                    ctx.notify(t!("the selected entries changed; transfer cancelled"));
                    return;
                }
                self.active_transfer = Some(ActiveTransfer {
                    job: *job,
                    marked_paths: pending.marked_paths,
                    mark_generation: pending.mark_generation,
                    status: None,
                });
            }
            TransferPaneEvent::Rejected { request, message } => {
                if self
                    .pending_transfer
                    .as_ref()
                    .is_some_and(|pending| pending.request == *request)
                {
                    self.pending_transfer = None;
                    ctx.notify(message.clone());
                }
            }
            TransferPaneEvent::Status(status) => {
                if let Some(active) = self
                    .active_transfer
                    .as_mut()
                    .filter(|active| active.job == status.job)
                {
                    active.status = Some(Arc::clone(status));
                }
            }
            TransferPaneEvent::Conflict(conflict) => {
                if self
                    .active_transfer
                    .as_ref()
                    .is_some_and(|active| active.job == conflict.job)
                {
                    ctx.notify(t!("file transfer is waiting for a conflict decision"));
                }
            }
            TransferPaneEvent::Finished(status) => {
                if !self
                    .active_transfer
                    .as_ref()
                    .is_some_and(|active| active.job == status.job)
                {
                    return;
                }
                let active = self.active_transfer.take().expect("matching transfer");
                let counts = status.counts;
                let all_succeeded = status.phase == TransferPhase::Completed
                    && status.unscanned_roots == 0
                    && counts.is_complete()
                    && counts.copied == counts.total;
                if all_succeeded
                    && self
                        .transfer_selection_is_current(&active.marked_paths, active.mark_generation)
                {
                    for root in &active.marked_paths {
                        self.marks.retain(|marked| !marked.starts_with(root));
                    }
                }
                self.refresh();
            }
        }
    }

    /// The entry's path from the root, and its git state or what a click does.
    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        let rows = self.rows();
        let entry = rows.get(self.top + row as usize)?;
        if self.is_parent_row(entry) {
            return Some(vec!["..".into(), t!("open parent folder")]);
        }
        let rel = RelPath::from_local(self.root(), &entry.path).ok()?;
        let path = if rel.as_str().is_empty() {
            self.root().display().to_string()
        } else {
            rel.to_string()
        };
        let state = match self.git_status.get(&entry.path) {
            Some('M') => t!("modified since the last commit"),
            Some('A') => t!("added to the next commit"),
            Some('?') => t!("not in git yet"),
            Some('D') => t!("deleted"),
            _ if entry.is_dir => t!("drag an entry here to move it in"),
            _ => t!("double click opens it; drag it onto a folder to move it"),
        };
        Some(vec![path, state])
    }

    fn preview_selection(&self) -> Option<PathBuf> {
        if self.marks.is_empty() {
            self.selected_file()
        } else {
            None
        }
    }

    fn file_selection(&self) -> Vec<PathBuf> {
        if !self.marks.is_empty() {
            self.work_paths()
        } else if self.parent_selected() {
            Vec::new()
        } else {
            vec![self.selected.clone()]
        }
    }

    fn menu(&self) -> Vec<MenuItem> {
        let mut entries = Vec::new();
        let marked = !self.marks.is_empty();
        let root = !marked && self.selected == self.root();
        let folder = root || self.row_for(&self.selected).is_some_and(|row| row.is_dir);
        if self.parent_selected() && !marked {
            entries.push(("o", "open parent folder", "workspace.parent"));
        } else {
            if !marked && folder {
                entries.extend([
                    ("n", "new file…", "files.new_file_prompt"),
                    ("N", "new folder…", "files.new_folder_prompt"),
                    ("u", "upload a file or folder here", "files.upload_prompt"),
                ]);
            } else if !marked {
                entries.extend([
                    ("o", "open", "files.open_selected"),
                    ("p", "preview as text", "files.preview"),
                ]);
                if robotou_core::graphics::cell_size().is_some() {
                    let text = self
                        .selected
                        .extension()
                        .and_then(|v| v.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if matches!(
                        text.as_str(),
                        "html" | "htm" | "xhtml" | "md" | "mdown" | "markdown" | "mkd"
                    ) {
                        entries.push(("", "Edit source", "file.edit_source"));
                    }
                    entries.push(("P", "Preview in workspace", "files.preview_web"));
                } else {
                    entries.extend([
                        ("", "Preview image in terminal", "file.preview_image"),
                        ("P", "preview in web view", "files.preview_web"),
                    ]);
                }
                entries.push(("", "Preview in editor", "file.preview_window"));
            }
            if !root {
                entries.push(("a", "Add to Agent draft", "agent.add_files"));
                entries.push(("Ctrl+X", "cut", "files.cut"));
                entries.push(("Ctrl+C", "copy", "files.copy"));
            }
            if folder && !marked {
                entries.push(("Ctrl+V", "paste", "files.paste"));
            }
            entries.push(("c", "Copy path  ›", "files.path_menu"));
            if !root {
                if !marked {
                    entries.push(("F2", "rename… (F2)", "files.rename_prompt"));
                }
                entries.push(("m", "move to…", "files.move_prompt"));
                entries.push(("d", "download the file or folder", "files.download_prompt"));
            }
            if root {
                entries.extend([
                    ("Ctrl+Shift+F", "Find in files", "project.find"),
                    ("Alt+Shift+R", "Replace in files", "project.replace"),
                    ("F5", "refresh", "files.refresh"),
                    ("-", "Collapse all folders", "files.collapse_all"),
                    (
                        ".",
                        if self.tree.dotfiles_hidden() {
                            "Show dotfiles"
                        } else {
                            "Hide dotfiles"
                        },
                        "files.toggle_dotfiles",
                    ),
                    (
                        "h",
                        if self.tree.show_ignored() {
                            "Hide ignored files"
                        } else {
                            "Show ignored files"
                        },
                        "files.toggle_hidden",
                    ),
                ]);
            }
            if !marked {
                entries.push(("Alt+Enter", "Properties", "files.properties"));
            }
            if !root {
                entries.push(("Delete", "delete… (Delete twice)", "files.delete"));
            }
        }
        entries
            .into_iter()
            .map(|(key, label, command)| MenuItem {
                key: key.to_string(),
                label: label.to_string(),
                command: CommandId::from(command),
            })
            .collect()
    }

    /// For the selected entry: a file opens and downloads, a folder expands and takes uploads.
    fn hints(&self) -> Vec<(String, String)> {
        if self.parent_selected() {
            return vec![("Enter".into(), t!("open parent folder"))];
        }
        let on_folder = self
            .tree
            .rows()
            .iter()
            .find(|row| row.path == self.selected)
            .is_none_or(|row| row.is_dir);
        let here: &[(&str, &str)] = if on_folder {
            &[
                ("Space", "mark"),
                ("Enter", "expand/collapse"),
                ("d", "download folder"),
                ("u", "upload here"),
                ("F5", "refresh"),
                ("h", "hidden files"),
            ]
        } else {
            &[
                ("Space", "mark"),
                ("Enter", "open"),
                ("p", "preview"),
                ("d", "download"),
                ("u", "upload"),
                ("F5", "refresh"),
                ("h", "hidden files"),
            ]
        };
        here.iter()
            .chain(&[
                ("Ctrl+Shift+F", "Find in files"),
                ("Alt+Shift+R", "Replace in files"),
            ])
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }

    fn wants_esc(&self) -> bool {
        !self.marks.is_empty() || self.queue.is_some() || self.active_transfer.is_some()
    }

    fn esc_hint(&self) -> String {
        if self.active_transfer.is_some() {
            t!("stop before the next file")
        } else if self.queue.is_some() {
            t!("stop after this entry")
        } else {
            t!("clear marks")
        }
    }

    fn save_state(&self) -> Value {
        let root = self.tree.root_path();
        let relative = |path: &Path| {
            path.strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        };
        let saved = SavedState {
            root: root.to_string_lossy().into_owned(),
            expanded: self
                .tree
                .expanded_paths()
                .iter()
                .map(|p| relative(p.as_path()))
                .collect(),
            selected: if self.selected == root || self.parent_selected() {
                String::new()
            } else {
                relative(&self.selected)
            },
            show_hidden: self.tree.show_ignored(),
            hide_dotfiles: self.tree.dotfiles_hidden(),
        };
        let mut value = serde_json::to_value(saved).unwrap_or(Value::Null);
        if let Value::Object(state) = &mut value {
            let mut marked: Vec<String> = self
                .marks
                .keys()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            marked.sort();
            state.insert(
                "marked".into(),
                Value::Array(marked.into_iter().map(Value::String).collect()),
            );
        }
        value
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        match id {
            "files.cancel_drag" => self.dragging = None,
            "files.refresh" => self.refresh(),
            "files.open_selected" => {
                if let Some(path) = self.selected_file() {
                    ctx.open_file(path);
                }
            }
            "files.toggle_dotfiles" => self.tree.set_dotfiles_hidden(!self.tree.dotfiles_hidden()),
            "files.collapse_all" => {
                let root = self.root().to_owned();
                for folder in self.tree.expanded_paths() {
                    if folder != root {
                        self.tree.set_expanded(&folder, false);
                    }
                }
                self.restore_selection = None;
                self.selected = root;
                self.marks.clear();
            }
            "files.connection_ready" => self.tree.connection_ready(),
            "files.workspace_generation" => {
                let Some(generation) = args.first().and_then(|value| value.parse().ok()) else {
                    return false;
                };
                self.set_workspace_generation(generation);
            }
            "files.upload" => self.upload(args, ctx),
            "files.upload_many" => self.upload_many(args, ctx),
            "files.download" => self.download(args, ctx),
            "files.download_marked" => self.download_marked(args, ctx),
            "files.upload_prompt" => self.upload_prompt(ctx),
            "files.download_prompt" => self.download_prompt(ctx),
            "files.preview" => {
                if let Some(path) = self.selected_file() {
                    ctx.run("file.preview", vec![path.to_string_lossy().into_owned()]);
                } else {
                    ctx.notify(t!("select a file"));
                }
            }
            "files.preview_web" => {
                if let Some(path) = self.selected_file() {
                    ctx.run(
                        "file.preview_web",
                        vec![path.to_string_lossy().into_owned()],
                    );
                } else {
                    ctx.notify(t!("select a file"));
                }
            }
            "files.toggle_hidden" => self.toggle_hidden(ctx),
            "files.new_file" => self.create(false, args, ctx),
            "files.new_folder" => self.create(true, args, ctx),
            "files.new_file_prompt" => self.new_prompt("files new_file ", ctx),
            "files.new_folder_prompt" => self.new_prompt("files new_folder ", ctx),
            "files.rename" | "files.move" => self.relocate(args, ctx),
            "files.move_marked" => self.move_marked(args, ctx),
            "files.rename_prompt" => self.rename_prompt(ctx),
            "files.move_prompt" => self.move_prompt(ctx),
            "files.delete" => self.delete(ctx),
            "files.delete_now" => match args {
                [path] => self.delete_now(Path::new(path), None, ctx),
                _ => return false,
            },
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer as Screen;
    use robotou_core::Request;

    /// A unique temp project, removed when dropped.
    struct Project(PathBuf);

    impl Project {
        fn new(tag: &str) -> Project {
            let dir = std::env::temp_dir()
                .join(format!("robotou-files-pane-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("src").join("deep")).unwrap();
            std::fs::create_dir_all(dir.join("target")).unwrap();
            std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
            std::fs::write(dir.join("README.md"), "").unwrap();
            std::fs::write(dir.join("src").join("main.rs"), "").unwrap();
            std::fs::write(dir.join("target").join("out.bin"), "").unwrap();
            Project(dir)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct RemoveBackend {
        inner: LocalBackend,
        fail: Option<String>,
        gate: Option<std::sync::Mutex<Receiver<()>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FileSystemBackend for RemoveBackend {
        fn list_dir(
            &self,
            dir: &RelPath,
        ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
            self.inner.list_dir(dir)
        }

        fn list_files(&self, cap: usize) -> std::io::Result<Vec<RelPath>> {
            self.inner.list_files(cap)
        }

        fn remove(&self, path: &RelPath) -> std::io::Result<()> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                if let Some(gate) = &self.gate {
                    let _ = gate.lock().unwrap().recv();
                }
            }
            if self.fail.as_deref() == Some(path.as_str()) {
                Err(std::io::Error::other("refused by the test"))
            } else {
                self.inner.remove(path)
            }
        }
    }

    /// Waits until the directory listings asked for so far have been applied.
    fn settle(pane: &mut FilesPane) {
        assert!(
            pane.wait_idle(std::time::Duration::from_secs(10)),
            "listings did not arrive"
        );
    }

    /// A pane whose initial listings have arrived.
    fn ready(mut pane: FilesPane) -> FilesPane {
        settle(&mut pane);
        pane
    }

    fn press_with(pane: &mut FilesPane, code: KeyCode, modifiers: KeyModifiers) -> Vec<Request> {
        let mut ctx = Ctx::new();
        pane.handle_key(KeyEvent::new(code, modifiers), &mut ctx);
        settle(pane);
        ctx.take_requests()
    }

    fn press(pane: &mut FilesPane, code: KeyCode) -> Vec<Request> {
        press_with(pane, code, KeyModifiers::NONE)
    }

    fn selected_name(pane: &FilesPane) -> String {
        pane.selected
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    #[cfg(unix)]
    fn awkward_names() -> [(&'static str, &'static str); 9] {
        [
            (" leading.txt", "leading.txt"),
            ("trailing.txt ", "trailing.txt"),
            ("say'hi'.txt", "sayhi.txt"),
            ("-dash.txt", "dash.txt"),
            ("--into", "into"),
            ("--marked=1", "marked=1"),
            ("--queue=7", "queue=7"),
            (r"back\slash.txt", "backslash.txt"),
            ("宽字符.txt", "字符.txt"),
        ]
    }

    #[cfg(unix)]
    fn make_awkward_files(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut marked = Vec::new();
        let mut unmarked = Vec::new();
        for (wanted, other) in awkward_names() {
            let wanted = root.join(wanted);
            let other = root.join(other);
            std::fs::write(&wanted, format!("marked: {}", wanted.display())).unwrap();
            std::fs::write(&other, format!("unmarked: {}", other.display())).unwrap();
            marked.push(wanted);
            unmarked.push(other);
        }
        (marked, unmarked)
    }

    fn mouse_with(kind: MouseEventKind, row: u16, modifiers: KeyModifiers) -> MouseEvent {
        MouseEvent {
            kind,
            column: 1,
            row,
            modifiers,
        }
    }

    fn mouse(kind: MouseEventKind, row: u16) -> MouseEvent {
        mouse_with(kind, row, KeyModifiers::NONE)
    }

    fn click(pane: &mut FilesPane, row: u16, double: bool) -> Vec<Request> {
        let mut ctx = Ctx::new();
        ctx.set_double_click(double);
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), row),
            &mut ctx,
        );
        settle(pane);
        ctx.take_requests()
    }

    /// Index of the row named `name` in the visible tree.
    fn row_of(pane: &FilesPane, name: &str) -> u16 {
        pane.rows()
            .iter()
            .position(|r| r.name == name)
            .expect("row") as u16
    }

    #[test]
    fn parent_row_opens_by_key_or_double_click() {
        let project = Project::new("parent-open");
        let mut pane = ready(FilesPane::new(&project.0));
        assert_eq!(pane.rows()[0].name, "..");
        assert_eq!(
            pane.selected, project.0,
            "the initial selection stays on the root"
        );

        let requests = press(&mut pane, KeyCode::Home);
        assert!(requests.is_empty());
        assert!(pane.parent_selected());
        assert_eq!(
            press(&mut pane, KeyCode::Enter),
            vec![Request::Run {
                command: CommandId::from("workspace.parent"),
                args: Vec::new(),
            }]
        );
        assert_eq!(
            click(&mut pane, 0, true),
            vec![Request::Run {
                command: CommandId::from("workspace.parent"),
                args: Vec::new(),
            }]
        );
    }

    #[test]
    fn backspace_selects_the_containing_folder_then_parent() {
        let project = Project::new("parent-backspace");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Down);
        assert_eq!(selected_name(&pane), "main.rs");
        press(&mut pane, KeyCode::Backspace);
        assert_eq!(selected_name(&pane), "src");
        press(&mut pane, KeyCode::Backspace);
        assert_eq!(pane.selected, project.0);
        press(&mut pane, KeyCode::Backspace);
        assert!(pane.parent_selected());
        assert!(press(&mut pane, KeyCode::Backspace).is_empty());
        assert!(pane.parent_selected(), "Backspace never opens the parent");
    }

    #[test]
    fn parent_row_is_not_a_file_operation_target() {
        let project = Project::new("parent-operations");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Home);

        press_with(&mut pane, KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(pane.marks.len(), 3, "Ctrl+A leaves the parent and root out");
        assert!(!pane.marks.contains(&pane.parent_path()));
        assert!(matches!(
            press(&mut pane, KeyCode::Enter).as_slice(),
            [Request::Run { command, .. }] if command.as_str() == "workspace.parent"
        ));
        press(&mut pane, KeyCode::Esc);
        press_with(&mut pane, KeyCode::Down, KeyModifiers::SHIFT);
        assert!(!pane.marks.contains(&pane.parent_path()));
        press(&mut pane, KeyCode::Esc);
        press(&mut pane, KeyCode::Home);
        press(&mut pane, KeyCode::Char(' '));
        assert!(pane.marks.is_empty(), "Space cannot mark the parent");
        press(&mut pane, KeyCode::Home);

        for code in [
            KeyCode::F(2),
            KeyCode::Char('m'),
            KeyCode::Delete,
            KeyCode::Char('u'),
            KeyCode::Char('d'),
            KeyCode::Char('n'),
            KeyCode::Char('N'),
            KeyCode::F(4),
            KeyCode::Char('p'),
            KeyCode::Char('P'),
        ] {
            let requests = press(&mut pane, code);
            assert!(
                requests
                    .iter()
                    .all(|request| matches!(request, Request::Notify(_))),
                "{code:?} tried an operation: {requests:?}"
            );
        }
        assert_eq!(pane.menu()[0].command.as_str(), "workspace.parent");
        assert_eq!(pane.menu().len(), 1);
        for key in ['f', 'R'] {
            assert!(press(&mut pane, KeyCode::Char(key)).is_empty());
        }
        assert_eq!(pane.save_state()["selected"], "");

        let mut ctx = Ctx::new();
        pane.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0), &mut ctx);
        assert!(pane.dragging.is_none(), "the parent cannot be dragged");
        let readme = row_of(&pane, "README.md");
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), readme),
            &mut ctx,
        );
        pane.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 0), &mut ctx);
        assert!(
            pane.dragging
                .as_ref()
                .is_some_and(|drag| drag.into.is_none()),
            "the parent cannot be a drop target"
        );
    }

    #[test]
    fn a_workspace_top_has_no_parent_row() {
        let project = Project::new("no-parent");
        let backend = Arc::new(LocalBackend::new(&project.0));
        let mut pane = ready(FilesPane::with_remote_backend(&project.0, backend, false));
        assert_ne!(pane.rows()[0].name, "..");
        press(&mut pane, KeyCode::Backspace);
        assert_eq!(
            pane.selected, project.0,
            "the selection stays on a drawn row"
        );
    }

    #[test]
    fn a_requested_ignored_selection_is_the_only_ignored_entry_included() {
        let project = Project::new("parent-ignored-selection");
        std::fs::create_dir(project.0.join("another-ignored")).unwrap();
        std::fs::write(project.0.join(".gitignore"), "target/\nanother-ignored/\n").unwrap();
        let mut pane = ready(FilesPane::new(&project.0));

        pane.reveal(project.0.join("target"));
        settle(&mut pane);

        assert_eq!(pane.selected, project.0.join("target"));
        let names: Vec<String> = pane.rows().iter().map(|row| row.name.clone()).collect();
        assert!(names.iter().any(|name| name == "target"), "{names:?}");
        assert!(
            names.iter().all(|name| name != "another-ignored"),
            "{names:?}"
        );
    }

    #[test]
    fn a_requested_selection_overrides_the_sessions_selection() {
        let project = Project::new("parent-selection");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.selected = project.0.join("README.md");
        let mut ctx = Ctx::new();
        pane.handle_event(
            &PaneEvent::FilesChanged(Some(project.0.join("src"))),
            &mut ctx,
        );
        settle(&mut pane);
        assert_eq!(pane.selected, project.0.join("src"));
    }

    #[test]
    fn a_missing_requested_selection_overrides_the_sessions_selection_with_the_root() {
        let project = Project::new("missing-parent-selection");
        let state = serde_json::json!({
            "root": project.0.to_string_lossy(),
            "selected": "README.md",
        });
        let mut pane = ready(FilesPane::from_state(&state));
        assert_eq!(pane.selected, project.0.join("README.md"));

        pane.reveal(project.0.join("gone"));
        settle(&mut pane);

        assert_eq!(pane.selected, project.0);
    }

    #[test]
    fn a_requested_git_folder_stays_hidden_and_selects_the_root() {
        let project = Project::new("hidden-git-selection");
        std::fs::create_dir(project.0.join(".git")).unwrap();
        let mut pane = ready(FilesPane::new(&project.0));

        pane.reveal(project.0.join(".git"));
        settle(&mut pane);

        assert_eq!(pane.selected, project.0);
        assert!(pane.rows().iter().all(|row| row.name != ".git"));
    }

    #[test]
    fn click_selects_then_a_second_click_toggles_a_folder() {
        let project = Project::new("click-dir");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.render(
            Rect::new(0, 0, 30, 10),
            &mut Screen::empty(Rect::new(0, 0, 30, 10)),
            true,
            &mut Vec::new(),
        );
        let src = row_of(&pane, "src");
        click(&mut pane, src, false);
        assert_eq!(selected_name(&pane), "src");
        assert!(
            !pane.tree.rows().iter().any(|r| r.name == "main.rs"),
            "still folded"
        );
        click(&mut pane, src, false);
        assert!(
            pane.tree.rows().iter().any(|r| r.name == "main.rs"),
            "second click expands"
        );
    }

    #[test]
    fn only_a_database_opens_on_plain_mouse_release() {
        let project = Project::new("db-click");
        let mut head = [0u8; 100];
        head[..16].copy_from_slice(b"SQLite format 3\0");
        head[16..20].copy_from_slice(&[16, 0, 1, 1]);
        head[21..24].copy_from_slice(&[64, 32, 32]);
        for name in ["shop.db", "test.sqlite"] {
            std::fs::write(project.0.join(name), head).unwrap();
        }
        std::fs::write(project.0.join("text.db"), "text").unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        let area = Rect::new(0, 0, 40, 20);
        pane.render(area, &mut Screen::empty(area), true, &mut Vec::new());
        for name in ["text.db", "shop.db", "test.sqlite", "README.md"] {
            let row = row_of(&pane, name);
            assert!(click(&mut pane, row, false).is_empty());
            let mut ctx = Ctx::new();
            pane.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), row), &mut ctx);
            let expected = if matches!(name, "shop.db" | "test.sqlite") {
                vec![Request::OpenFile(project.0.join(name))]
            } else {
                vec![]
            };
            assert_eq!(ctx.take_requests(), expected);
        }
    }

    #[test]
    fn double_click_on_a_file_opens_it() {
        let project = Project::new("click-file");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.render(
            Rect::new(0, 0, 30, 10),
            &mut Screen::empty(Rect::new(0, 0, 30, 10)),
            true,
            &mut Vec::new(),
        );
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        let readme = row_of(&pane, "README.md");
        assert!(
            click(&mut pane, readme, false).is_empty(),
            "one click only selects"
        );
        assert_eq!(selected_name(&pane), "README.md");
        assert_eq!(
            click(&mut pane, readme, true),
            vec![Request::OpenFile(project.0.join("README.md"))]
        );
    }

    #[test]
    fn wheel_scrolls_the_view_and_keeps_the_selection_visible() {
        let project = Project::new("wheel");
        let mut pane = ready(FilesPane::new(&project.0));
        // Expand src and deep so there are more rows than the view shows.
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        pane.render(
            Rect::new(0, 0, 30, 2),
            &mut Screen::empty(Rect::new(0, 0, 30, 2)),
            true,
            &mut Vec::new(),
        );
        let before = selected_name(&pane);
        let mut ctx = Ctx::new();
        let top = pane.top;
        pane.handle_mouse(mouse(MouseEventKind::ScrollDown, 0), &mut ctx);
        assert_eq!(pane.top, (top + 3).min(pane.rows().len() - 1));
        assert_ne!(
            selected_name(&pane),
            before,
            "the selection left the view and moved"
        );
        let top = pane.top;
        pane.handle_mouse(mouse(MouseEventKind::ScrollUp, 0), &mut ctx);
        assert_eq!(pane.top, top.saturating_sub(3));
        assert!(ctx.is_empty());
    }

    #[test]
    fn enter_on_file_asks_to_open_it() {
        let project = Project::new("open");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        assert_eq!(selected_name(&pane), "src");
        press(&mut pane, KeyCode::Enter);
        assert!(pane.tree.rows().iter().any(|r| r.name == "main.rs"));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Down);
        assert_eq!(selected_name(&pane), "main.rs");
        let requests = press(&mut pane, KeyCode::Enter);
        assert_eq!(
            requests,
            vec![Request::OpenFile(project.0.join("src").join("main.rs"))]
        );
        let requests = press(&mut pane, KeyCode::F(4));
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn right_expands_then_enters_and_left_goes_to_parent() {
        let project = Project::new("nav");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Right);
        assert!(pane.tree.rows().iter().any(|r| r.name == "deep"));
        press(&mut pane, KeyCode::Right);
        assert_eq!(
            selected_name(&pane),
            "deep",
            "second Right moves into the child"
        );
        press(&mut pane, KeyCode::Left);
        assert_eq!(
            selected_name(&pane),
            "src",
            "Left on a file or collapsed dir goes to parent"
        );
        press(&mut pane, KeyCode::Left);
        assert!(!pane.tree.rows().iter().any(|r| r.name == "deep"));
        press(&mut pane, KeyCode::Left);
        assert_eq!(
            selected_name(&pane),
            project.0.file_name().unwrap().to_string_lossy()
        );
        press(&mut pane, KeyCode::Left);
        assert_eq!(pane.selected, project.0, "root stays selected");
    }

    #[test]
    fn space_and_shift_arrows_mark_ranges_both_ways() {
        let project = Project::new("marks-keys");
        let mut pane = ready(FilesPane::new(&project.0));
        press_with(&mut pane, KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(pane.marks.len(), 3, "the root folder's shown entries");
        press(&mut pane, KeyCode::Esc);
        press(&mut pane, KeyCode::Char(' '));
        assert!(pane.marks.is_empty(), "the root cannot be marked");
        assert_eq!(selected_name(&pane), "src");
        press(&mut pane, KeyCode::Char(' '));
        assert!(pane.marks.contains(&project.0.join("src")));
        assert_eq!(selected_name(&pane), ".gitignore");
        press_with(&mut pane, KeyCode::Down, KeyModifiers::SHIFT);
        assert!(pane.marks.contains(&project.0.join("README.md")));
        press_with(&mut pane, KeyCode::Up, KeyModifiers::SHIFT);
        assert!(pane.marks.contains(&project.0.join(".gitignore")));
        press(&mut pane, KeyCode::Esc);
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn ctrl_and_shift_click_mark_and_a_plain_click_clears() {
        let project = Project::new("marks-mouse");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.render(
            Rect::new(0, 0, 40, 10),
            &mut Screen::empty(Rect::new(0, 0, 40, 10)),
            true,
            &mut Vec::new(),
        );
        let src = row_of(&pane, "src");
        let readme = row_of(&pane, "README.md");
        let mut ctx = Ctx::new();
        pane.handle_mouse(
            mouse_with(
                MouseEventKind::Down(MouseButton::Left),
                src,
                KeyModifiers::CONTROL,
            ),
            &mut ctx,
        );
        assert!(pane.marks.contains(&project.0.join("src")));
        pane.handle_mouse(
            mouse_with(
                MouseEventKind::Down(MouseButton::Left),
                readme,
                KeyModifiers::SHIFT,
            ),
            &mut ctx,
        );
        assert!(pane.marks.contains(&project.0.join(".gitignore")));
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), src),
            &mut ctx,
        );
        assert_eq!(pane.marks.len(), 3, "right-clicking a mark keeps the group");
        assert_eq!(pane.selected, project.0.join("src"));
        let root = row_of(
            &pane,
            project.0.file_name().unwrap().to_string_lossy().as_ref(),
        );
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), root),
            &mut ctx,
        );
        assert!(pane.marks.is_empty(), "a plain click clears the marks");
        pane.handle_mouse(
            mouse_with(
                MouseEventKind::Down(MouseButton::Left),
                src,
                KeyModifiers::CONTROL,
            ),
            &mut ctx,
        );
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), root),
            &mut ctx,
        );
        assert!(pane.marks.is_empty());
        assert_eq!(
            pane.selected, project.0,
            "the unmarked row becomes the target"
        );
    }

    #[test]
    fn folded_and_refreshed_entries_keep_marks_until_the_entry_is_gone() {
        let project = Project::new("marks-refresh");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        let main = project.0.join("src/main.rs");
        pane.selected = main.clone();
        press(&mut pane, KeyCode::Char(' '));
        pane.selected = project.0.join("src");
        press(&mut pane, KeyCode::Left);
        assert!(pane.marks.contains(&main) && pane.title().contains("1 marked"));
        pane.refresh();
        settle(&mut pane);
        assert!(pane.marks.contains(&main));
        std::fs::remove_file(&main).unwrap();
        pane.refresh();
        settle(&mut pane);
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn marked_enter_opens_files_only_and_a_marked_folder_takes_its_children() {
        let project = Project::new("marks-open");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        pane.marks.set(
            [
                project.0.join("src"),
                project.0.join("src/main.rs"),
                project.0.join("README.md"),
            ],
            None,
        );
        let requests = press(&mut pane, KeyCode::Enter);
        assert_eq!(requests, [Request::OpenFile(project.0.join("README.md"))]);
    }

    #[test]
    fn tree_hides_gitignored_entries_and_dotgit() {
        let project = Project::new("ignore");
        std::fs::create_dir(project.0.join(".git")).unwrap();
        let pane = ready(FilesPane::new(&project.0));
        let names: Vec<String> = pane.tree.rows().iter().map(|r| r.name.clone()).collect();
        assert!(!names.contains(&"target".to_string()));
        assert!(!names.contains(&".git".to_string()));
        assert!(names.contains(&".gitignore".to_string()));
    }

    #[test]
    fn project_files_lists_relative_files_only() {
        let project = Project::new("files");
        let files = project_files(&*local_files(&project.0), 20_000);
        assert_eq!(
            files,
            vec![
                PathBuf::from(".gitignore"),
                PathBuf::from("README.md"),
                PathBuf::from("src").join("main.rs"),
            ]
        );
    }

    #[test]
    fn refresh_key_and_command_pick_up_new_files() {
        let project = Project::new("refresh");
        let mut pane = ready(FilesPane::new(&project.0));
        std::fs::write(project.0.join("NEW.txt"), "").unwrap();
        press(&mut pane, KeyCode::F(5));
        assert!(pane.tree.rows().iter().any(|r| r.name == "NEW.txt"));
        std::fs::write(project.0.join("LATER.txt"), "").unwrap();
        assert!(pane.run_command("files.refresh", &[], &mut Ctx::new()));
        settle(&mut pane);
        assert!(pane.tree.rows().iter().any(|r| r.name == "LATER.txt"));
    }

    #[test]
    fn state_round_trip_keeps_root_expansion_and_selection() {
        let project = Project::new("state");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Right);
        press(&mut pane, KeyCode::Down);
        let state = pane.save_state();
        let back = ready(FilesPane::from_state(&state));
        assert_eq!(back.root(), project.0.as_path());
        assert_eq!(back.selected, project.0.join("src").join("deep"));
        assert!(back.tree.rows().iter().any(|r| r.name == "main.rs"));
    }

    #[test]
    fn rows_show_an_icon_before_the_name() {
        let project = Project::new("icons");
        let mut pane = ready(FilesPane::new(&project.0));
        let area = Rect::new(0, 0, 40, 6);
        let mut screen = Screen::empty(area);
        pane.render(area, &mut screen, false, &mut Vec::new());
        let text: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| screen[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("▸ 🗀 src"), "{text}");
        assert!(text.contains("🗎 README.md"), "{text}");
    }

    #[test]
    fn git_status_colours_files_and_tints_their_folders() {
        let project = Project::new("colours");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        let main = project.0.join("src").join("main.rs");
        let readme = project.0.join("README.md");
        let mut map = HashMap::new();
        map.insert(main.clone(), 'M');
        map.insert(readme.clone(), '?');
        pane.handle_event(
            &PaneEvent::GitStatus(std::sync::Arc::new(map)),
            &mut Ctx::new(),
        );
        let area = Rect::new(0, 0, 60, 8);
        let mut screen = Screen::empty(area);
        pane.render(area, &mut screen, false, &mut Vec::new());
        // The colour of `name` where it is drawn (its first letter).
        let fg_of = |name: &str| {
            (0..area.height)
                .find_map(|y| {
                    let row: Vec<&str> = (0..area.width).map(|x| screen[(x, y)].symbol()).collect();
                    let text: String = row.concat();
                    let at = text.find(&format!(" {name}"))?;
                    // Byte offset to cell: count the cells whose symbols come before it.
                    let mut bytes = 0;
                    let column = row.iter().position(|s| {
                        let here = bytes > at;
                        bytes += s.len();
                        here
                    })?;
                    Some(screen[(column as u16, y)].fg)
                })
                .expect("row is drawn")
        };
        assert_eq!(fg_of("main.rs"), Color::Blue);
        assert_eq!(fg_of("README.md"), Color::Red);
        assert_eq!(
            fg_of(".gitignore"),
            Color::Indexed(245),
            "clean dotfile, dimmed"
        );
        assert_eq!(fg_of("src"), Color::Indexed(110), "folders are blue");
        // The badge at the right edge of each row: the status letter, `●` on folders.
        let badge_of = |name: &str| {
            (0..area.height)
                .find_map(|y| {
                    let text: String = (0..area.width).map(|x| screen[(x, y)].symbol()).collect();
                    text.contains(&format!(" {name}"))
                        .then(|| screen[(area.width - 2, y)].clone())
                })
                .expect("row is drawn")
        };
        assert_eq!(badge_of("main.rs").symbol(), "M");
        assert_eq!(badge_of("main.rs").fg, Color::Blue);
        assert_eq!(badge_of("README.md").symbol(), "U");
        assert_eq!(badge_of("src").symbol(), "●", "a folder holding changes");
        assert_eq!(badge_of(".gitignore").symbol(), " ", "clean");
    }

    fn notes(requests: &[Request]) -> Vec<String> {
        requests
            .iter()
            .filter_map(|r| match r {
                Request::Notify(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn transfer_request(requests: &[Request]) -> TransferRequest {
        requests
            .iter()
            .find_map(|request| match request {
                Request::StartTransfer(request) => Some(request.clone()),
                _ => None,
            })
            .expect("transfer request")
    }

    /// Runs a files command and waits for its copy; returns what it said.
    fn copy(pane: &mut FilesPane, id: &str, args: &[&str]) -> Vec<String> {
        let mut ctx = Ctx::new();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        assert!(pane.run_command(id, &args, &mut ctx));
        pane.wait_transfer(&mut ctx);
        notes(&ctx.take_requests())
    }

    fn approve_delete_checks(pane: &mut FilesPane, ctx: &mut Ctx) {
        for request in ctx.take_requests() {
            match request {
                Request::Run { command, args } => {
                    assert!(pane.run_command(command.as_str(), &args, ctx));
                }
                Request::CheckDeleteEntry {
                    queue,
                    operation_id,
                    path,
                } => pane.handle_event(
                    &PaneEvent::DeleteEntryChecked {
                        queue,
                        operation_id,
                        path,
                        refused: None,
                    },
                    ctx,
                ),
                _ => {}
            }
        }
    }

    fn drive_queue(pane: &mut FilesPane, ctx: &mut Ctx) {
        for _ in 0..100 {
            if pane.queue.is_none() {
                return;
            }
            approve_delete_checks(pane, ctx);
            if pane.transfer.is_some() {
                pane.wait_transfer(ctx);
            }
        }
        panic!("queue did not finish: {:?}", pane.queue);
    }

    /// The text a request puts on the command line.
    fn prefilled(requests: &[Request]) -> String {
        requests
            .iter()
            .find_map(|r| match r {
                Request::Run { command, args } if command.as_str() == "cmdline.prefill" => {
                    Some(args[0].clone())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn root_creation_prompts_do_not_insert_dot_components() {
        let project = Project::new("create-root");
        let mut pane = ready(FilesPane::new(&project.0));
        for selected in [project.0.clone(), project.0.join("README.md")] {
            pane.selected = selected;
            for (key, kind) in [('n', "new_file"), ('N', "new_folder")] {
                let expected = format!("files {kind} ");
                assert_eq!(prefilled(&press(&mut pane, KeyCode::Char(key))), expected);
                let mut ctx = Ctx::new();
                assert!(pane.run_command(&format!("files.{kind}_prompt"), &[], &mut ctx));
                assert_eq!(prefilled(&ctx.take_requests()), expected);
            }
        }
    }

    #[test]
    fn new_files_and_folders_are_made_in_the_selected_folder_and_never_over_one() {
        let project = Project::new("create");
        let mut pane = ready(FilesPane::new(&project.0));
        let src = row_of(&pane, "src");
        click(&mut pane, src, false);
        click(&mut pane, src, false);
        let main = row_of(&pane, "main.rs");
        click(&mut pane, main, false);
        // n and N put the selected entry's folder on the command line.
        assert_eq!(
            prefilled(&press(&mut pane, KeyCode::Char('n'))),
            "files new_file src/"
        );
        assert_eq!(
            prefilled(&press(&mut pane, KeyCode::Char('N'))),
            "files new_folder src/"
        );

        let mut ctx = Ctx::new();
        assert!(pane.run_command("files.new_file", &["src/lib.rs".into()], &mut ctx));
        pane.wait_transfer(&mut ctx);
        let made = project.0.join("src").join("lib.rs");
        assert_eq!(std::fs::read(&made).unwrap(), b"");
        let requests = ctx.take_requests();
        assert!(
            requests.contains(&Request::OpenFile(made.clone())),
            "{requests:?}"
        );
        assert_eq!(notes(&requests), ["created src/lib.rs"]);
        assert_eq!(pane.selected, made, "shown and selected");

        // Never over something there.
        std::fs::write(&made, "keep").unwrap();
        let said = copy(&mut pane, "files.new_file", &["src/lib.rs"]);
        assert_eq!(said, ["src/lib.rs already exists"]);
        assert_eq!(std::fs::read_to_string(&made).unwrap(), "keep");

        assert_eq!(
            copy(&mut pane, "files.new_folder", &["docs"]),
            ["created docs"]
        );
        assert!(project.0.join("docs").is_dir());
        assert_eq!(
            copy(&mut pane, "files.new_folder", &["docs"]),
            ["docs already exists"]
        );
        assert_eq!(
            copy(&mut pane, "files.new_folder", &["../out"]).len(),
            1,
            "outside the root is refused"
        );
        assert!(!project.0.parent().unwrap().join("out").exists());
    }

    #[test]
    fn entries_are_renamed_and_moved_and_a_drag_onto_a_folder_asks_first() {
        let project = Project::new("move");
        let mut pane = ready(FilesPane::new(&project.0));
        let readme = row_of(&pane, "README.md");
        click(&mut pane, readme, false);
        assert_eq!(
            prefilled(&press(&mut pane, KeyCode::F(2))),
            "files rename README.md --to README.md"
        );
        let said = copy(
            &mut pane,
            "files.rename",
            &["README.md", "--to", "read", "me.md"],
        );
        assert_eq!(said, ["moved README.md to read me.md"]);
        assert!(project.0.join("read me.md").is_file());
        assert_eq!(pane.selected, project.0.join("read me.md"));
        // Not over another entry, not into itself.
        let said = copy(&mut pane, "files.rename", &["read", "me.md", "--to", "src"]);
        assert_eq!(said, ["src already exists"]);
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.move",
            &["src".into(), "--into".into(), "src/deep".into()],
            &mut ctx,
        );
        assert_eq!(
            notes(&ctx.take_requests()),
            ["a folder cannot go into itself"]
        );

        // A drag from a file onto a folder: the folder is marked, and the drop asks.
        let from = row_of(&pane, "read me.md");
        click(&mut pane, from, false);
        let to = row_of(&pane, "src");
        let mut ctx = Ctx::new();
        pane.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), to), &mut ctx);
        assert_eq!(
            pane.dragging.as_ref().and_then(|drag| drag.into.clone()),
            Some(project.0.join("src"))
        );
        pane.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), to), &mut ctx);
        let line = prefilled(&ctx.take_requests());
        assert_eq!(line, "files move read me.md --into src");
        assert!(project.0.join("read me.md").is_file(), "nothing moved yet");
        let said = copy(&mut pane, "files.move", &["read", "me.md", "--into", "src"]);
        assert_eq!(said, ["moved read me.md to src/read me.md"]);
        assert!(project.0.join("src").join("read me.md").is_file());

        // Back to the top, by dropping on the root row; a drop where it already is does nothing.
        let from = row_of(&pane, "read me.md");
        click(&mut pane, from, false);
        let mut ctx = Ctx::new();
        let main = row_of(&pane, "main.rs");
        pane.handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), main),
            &mut ctx,
        );
        pane.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), main), &mut ctx);
        assert!(ctx.take_requests().is_empty(), "same folder");
        click(&mut pane, from, false);
        let root = row_of(
            &pane,
            project.0.file_name().unwrap().to_string_lossy().as_ref(),
        );
        pane.handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), root),
            &mut ctx,
        );
        pane.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), root), &mut ctx);
        assert_eq!(
            prefilled(&ctx.take_requests()),
            "files move src/read me.md --into ."
        );

        // A row's tooltip: its path and what to do with it.
        let tip = pane.tooltip(1, row_of(&pane, "main.rs")).unwrap();
        assert_eq!(tip[0], "src/main.rs");
    }

    #[cfg(unix)]
    #[test]
    fn awkward_marked_names_are_the_only_local_delete_and_move_targets() {
        let project = Project::new("awkward-local");
        let moved = project.0.join("moved");
        std::fs::create_dir(&moved).unwrap();
        let (mut marked, unmarked) = make_awkward_files(&project.0);
        let mut pane = ready(FilesPane::new(&project.0));
        pane.refresh();
        settle(&mut pane);

        pane.marks.set(marked.clone(), None);
        let actions = marked.iter().cloned().map(QueueAction::Delete).collect();
        let mut ctx = Ctx::new();
        pane.start_queue(pane.marks.generation(), actions, Vec::new(), &mut ctx);
        drive_queue(&mut pane, &mut ctx);
        assert!(marked.iter().all(|path| !path.exists()));
        assert!(unmarked.iter().all(|path| path.is_file()));

        (marked, _) = make_awkward_files(&project.0);
        pane.refresh();
        settle(&mut pane);
        pane.marks.set(marked.clone(), None);
        pane.set_pending_group(PendingGroupKind::Move);
        pane.move_marked(&["moved".into()], &mut ctx);
        drive_queue(&mut pane, &mut ctx);
        assert!(marked.iter().all(|path| !path.exists()));
        assert!(marked
            .iter()
            .all(|path| moved.join(path.file_name().unwrap()).is_file()));
        assert!(unmarked.iter().all(|path| path.is_file()));
    }

    #[test]
    fn batch_cut_moves_a_marked_folder_once_with_its_children_and_a_peer() {
        let project = Project::new("cut-folder");
        let into = project.0.join("dest");
        std::fs::create_dir(&into).unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        let folder = project.0.join("src");
        let file = project.0.join("README.md");
        pane.tree.set_expanded(&folder, true);
        settle(&mut pane);
        pane.marks
            .set([folder.join("main.rs"), file.clone(), folder.clone()], None);
        let cut = pane.file_selection();
        assert_eq!(cut, [folder, file]);
        pane.clear_cut_marks().unwrap();
        pane.selected = into.clone();
        let mut ctx = Ctx::new();
        pane.paste_cut(cut, into.clone(), &mut ctx).unwrap();
        assert!(
            pane.clear_cut_marks().is_err(),
            "cannot recut a running batch"
        );
        drive_queue(&mut pane, &mut ctx);
        assert!(into.join("src/main.rs").is_file());
        assert!(into.join("README.md").is_file());
        assert!(!into.join("main.rs").exists());
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn marked_move_keeps_exact_names_and_runs_each_existing_move() {
        let project = Project::new("move-marked");
        let quoted = project.0.join("say 'hi'.txt");
        std::fs::write(&quoted, "hello").unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        pane.refresh();
        settle(&mut pane);
        pane.marks
            .set([project.0.join("README.md"), quoted.clone()], None);
        pane.set_pending_group(PendingGroupKind::Move);
        let mut ctx = Ctx::new();
        assert!(pane.run_command("files.move_marked", &["src".into()], &mut ctx));
        drive_queue(&mut pane, &mut ctx);
        assert!(project.0.join("src/README.md").is_file());
        assert!(project.0.join("src/say 'hi'.txt").is_file());
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn an_entry_is_deleted_by_a_second_delete_and_not_by_a_key_held_down() {
        let project = Project::new("delete");
        let mut pane = ready(FilesPane::new(&project.0));
        let later = |pane: &mut FilesPane| {
            let (_, last) = pane.delete_armed.as_mut().expect("armed");
            *last = last.checked_sub(HELD_DOWN).unwrap();
        };
        let runs = |requests: &[Request]| {
            requests.iter().find_map(|r| match r {
                Request::Run { command, args } => {
                    Some((command.as_str().to_string(), args.clone()))
                }
                _ => None,
            })
        };
        // Not the project itself.
        assert_eq!(
            notes(&press(&mut pane, KeyCode::Delete)),
            ["select a file or a folder"]
        );
        let src = row_of(&pane, "src");
        click(&mut pane, src, false);
        let said = notes(&press(&mut pane, KeyCode::Delete));
        assert!(
            said[0].starts_with("Delete again deletes src for good, with"),
            "{said:?}"
        );
        // Held down: nothing. Another key, or another entry: asked again.
        assert!(press(&mut pane, KeyCode::Delete).is_empty());
        later(&mut pane);
        press(&mut pane, KeyCode::Down);
        assert!(pane.delete_armed.is_none());
        let row = row_of(&pane, "README.md");
        click(&mut pane, row, false);
        assert_eq!(
            notes(&press(&mut pane, KeyCode::Delete)),
            ["Delete again deletes README.md for good"]
        );
        later(&mut pane);
        let readme = project.0.join("README.md");
        assert_eq!(
            runs(&press(&mut pane, KeyCode::Delete)),
            Some((
                "files.delete_now".into(),
                vec![readme.display().to_string()]
            ))
        );
        assert!(readme.exists(), "the app looks for unsaved changes first");

        let mut ctx = Ctx::new();
        pane.run_command(
            "files.delete_now",
            &[readme.display().to_string()],
            &mut ctx,
        );
        pane.wait_transfer(&mut ctx);
        let requests = ctx.take_requests();
        assert!(
            requests.contains(&Request::Removed(readme.clone())),
            "{requests:?}"
        );
        assert_eq!(notes(&requests).last().unwrap(), "deleted README.md");
        assert!(!readme.exists() && project.0.join("src").exists());
        let said = copy(
            &mut pane,
            "files.delete_now",
            &[&readme.display().to_string()],
        );
        assert!(
            said.last().unwrap().starts_with("not deleted: "),
            "{said:?}"
        );
    }

    #[test]
    fn marked_delete_runs_one_entry_at_a_time_and_keeps_unmarked_entries() {
        let project = Project::new("delete-marked");
        let mut pane = ready(FilesPane::new(&project.0));
        let readme = project.0.join("README.md");
        let ignored = project.0.join(".gitignore");
        pane.marks.set([readme.clone(), ignored.clone()], None);
        assert_eq!(notes(&press(&mut pane, KeyCode::Delete)).len(), 1);
        let (_, last) = pane.delete_group_armed.as_mut().unwrap();
        *last = last.checked_sub(HELD_DOWN).unwrap();
        let requests = press(&mut pane, KeyCode::Delete);
        let Request::CheckDeleteGroup { id, paths } = &requests[0] else {
            panic!("{requests:?}");
        };
        assert_eq!(paths.len(), 2);
        let mut ctx = Ctx::new();
        pane.handle_event(
            &PaneEvent::DeleteGroupChecked {
                id: *id,
                refused: None,
            },
            &mut ctx,
        );
        drive_queue(&mut pane, &mut ctx);
        assert!(!readme.exists() && !ignored.exists());
        assert!(project.0.join("src/main.rs").exists(), "unmarked file kept");
        assert!(notes(&ctx.take_requests())
            .last()
            .is_some_and(|message| message.contains("2 done, 0 not done")));
    }

    #[test]
    fn a_failure_in_the_middle_does_not_stop_the_queue() {
        let project = Project::new("queue-failure");
        std::fs::write(project.0.join("z.txt"), "").unwrap();
        let backend = Arc::new(RemoveBackend {
            inner: LocalBackend::new(&project.0),
            fail: Some("README.md".into()),
            gate: None,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut pane = ready(FilesPane::with_backend(&project.0, backend));
        let paths = [".gitignore", "README.md", "z.txt"].map(|name| project.0.join(name));
        pane.marks.set(paths.clone(), None);
        let actions = paths.iter().cloned().map(QueueAction::Delete).collect();
        let mut ctx = Ctx::new();
        pane.start_queue(pane.marks.generation(), actions, Vec::new(), &mut ctx);
        drive_queue(&mut pane, &mut ctx);
        assert!(!paths[0].exists() && paths[1].exists() && !paths[2].exists());
        assert_eq!(
            pane.marks.keys().cloned().collect::<Vec<_>>(),
            [paths[1].clone()]
        );
        assert!(notes(&ctx.take_requests())
            .last()
            .is_some_and(|message| message.contains("2 done, 1 not done")));
    }

    #[test]
    fn esc_stops_after_the_running_entry() {
        let project = Project::new("queue-stop");
        std::fs::write(project.0.join("z.txt"), "").unwrap();
        let (release, gate) = channel();
        let backend = Arc::new(RemoveBackend {
            inner: LocalBackend::new(&project.0),
            fail: None,
            gate: Some(std::sync::Mutex::new(gate)),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut pane = ready(FilesPane::with_backend(&project.0, backend));
        let first = project.0.join("README.md");
        let second = project.0.join("z.txt");
        pane.marks.set([first.clone(), second.clone()], None);
        let actions = [first.clone(), second.clone()]
            .into_iter()
            .map(QueueAction::Delete)
            .collect();
        let mut ctx = Ctx::new();
        pane.start_queue(pane.marks.generation(), actions, Vec::new(), &mut ctx);
        approve_delete_checks(&mut pane, &mut ctx);
        press(&mut pane, KeyCode::Esc);
        release.send(()).unwrap();
        pane.wait_transfer(&mut ctx);
        assert!(!first.exists() && second.exists());
        assert!(pane.marks.contains(&second));
        assert!(notes(&ctx.take_requests())
            .last()
            .is_some_and(|message| message.contains("1 done, 1 not done")));
    }

    #[test]
    fn a_second_delete_with_other_marks_only_arms_the_new_set() {
        let project = Project::new("delete-new-marks");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([project.0.join("README.md")], None);
        press(&mut pane, KeyCode::Delete);
        let (_, last) = pane.delete_group_armed.as_mut().unwrap();
        *last = last.checked_sub(HELD_DOWN).unwrap();
        pane.marks.set([project.0.join(".gitignore")], None);
        let requests = press(&mut pane, KeyCode::Delete);
        assert!(requests
            .iter()
            .all(|request| !matches!(request, Request::CheckDeleteGroup { .. })));
        assert!(project.0.join("README.md").exists());
    }

    #[test]
    fn upload_file_and_folder_submit_one_immutable_recursive_request() {
        let project = Project::new("upload");
        let outside = Project::new("upload-src");
        let sources = [outside.0.join("notes.txt"), outside.0.join("src")];
        std::fs::write(&sources[0], "hello").unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        pane.set_workspace_generation(41);
        press(&mut pane, KeyCode::Down);
        assert_eq!(selected_name(&pane), "src");
        let mut ctx = Ctx::new();
        let args = [
            "--overwrite".to_string(),
            sources[0].display().to_string(),
            sources[1].display().to_string(),
        ];
        pane.run_command("files.upload_many", &args, &mut ctx);
        let request = transfer_request(&ctx.take_requests());
        assert_eq!(request.workspace_generation, 41);
        assert_eq!(request.mark_generation, None);
        assert_eq!(
            request.collision_policy,
            TransferCollisionPolicy::OverwriteExisting
        );
        assert_eq!(
            request.operation,
            TransferOperation::Upload {
                sources: sources.to_vec(),
                destination: RelPath::parse("src").unwrap(),
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_upload_source_link_is_submitted_without_pane_dereference() {
        use std::os::unix::fs::symlink;

        let project = Project::new("upload-link");
        let outside = Project::new("upload-link-src");
        let link = outside.0.join("notes-link");
        symlink(outside.0.join("README.md"), &link).unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        let mut ctx = Ctx::new();
        pane.run_command("files.upload", &[link.display().to_string()], &mut ctx);
        let request = transfer_request(&ctx.take_requests());
        assert!(matches!(
            request.operation,
            TransferOperation::Upload { sources, .. } if sources == vec![link]
        ));
    }

    #[test]
    fn single_file_download_keeps_explicit_target_syntax() {
        let project = Project::new("download");
        let outside = Project::new("download-dst");
        let target = outside.0.join("my copy.md");
        let mut pane = ready(FilesPane::new(&project.0));
        let mut ctx = Ctx::new();
        pane.run_command("files.download", &[target.display().to_string()], &mut ctx);
        assert_eq!(
            notes(&ctx.take_requests()),
            ["select a file or a folder to download"]
        );

        pane.selected = project.0.join("README.md");
        pane.run_command(
            "files.download",
            &["--overwrite".into(), target.display().to_string()],
            &mut ctx,
        );
        let request = transfer_request(&ctx.take_requests());
        assert_eq!(
            request.collision_policy,
            TransferCollisionPolicy::OverwriteExisting
        );
        assert_eq!(
            request.operation,
            TransferOperation::Download {
                sources: vec![RelPath::parse("README.md").unwrap()],
                destination: target,
                intent: TransferDestinationIntent::ExactFile,
            }
        );
    }

    #[test]
    fn one_marked_file_prompt_maps_once_for_absent_and_existing_targets() {
        let project = Project::new("download-one-marked");
        let outside = Project::new("download-one-marked-dst");
        let downloads = outside.0.join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        TEST_DOWNLOAD_DIR.with(|path| *path.borrow_mut() = Some(downloads.clone()));

        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([project.0.join("README.md")], None);
        for existing in [false, true] {
            let final_path = downloads.join("README.md");
            if existing {
                std::fs::write(&final_path, "old").unwrap();
            } else {
                let _ = std::fs::remove_file(&final_path);
            }
            let mut ctx = Ctx::new();
            pane.handle_key(
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
                &mut ctx,
            );
            let prefill = prefilled(&ctx.take_requests());
            assert_eq!(
                prefill,
                format!("files download_marked {}", downloads.display())
            );
            let destination = prefill
                .strip_prefix("files download_marked ")
                .expect("marked download prompt");
            pane.run_command(
                "files.download_marked",
                &[destination.to_string()],
                &mut ctx,
            );
            let request = transfer_request(&ctx.take_requests());
            let TransferOperation::Download {
                sources,
                destination,
                intent,
            } = request.operation
            else {
                panic!("not a download")
            };
            assert_eq!(sources, [RelPath::parse("README.md").unwrap()]);
            assert_eq!(intent, TransferDestinationIntent::Container);
            assert_eq!(destination.join("README.md"), final_path);
            assert_ne!(destination.join("README.md/README.md"), final_path);
            pane.pending_transfer = None;
        }
        TEST_DOWNLOAD_DIR.with(|path| *path.borrow_mut() = None);
    }

    #[test]
    fn selected_folder_download_uses_the_typed_container() {
        let project = Project::new("download-folder");
        let outside = Project::new("download-folder-dst");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.selected = project.0.join("src");
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download",
            &[outside.0.display().to_string()],
            &mut ctx,
        );
        assert_eq!(
            transfer_request(&ctx.take_requests()).operation,
            TransferOperation::Download {
                sources: vec![RelPath::parse("src").unwrap()],
                destination: outside.0.clone(),
                intent: TransferDestinationIntent::Container,
            }
        );
    }

    #[test]
    fn folder_and_folded_marked_roots_download_to_a_container_with_parent_dedup() {
        let project = Project::new("download-folded");
        let outside = Project::new("download-folded-dst");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.tree.set_expanded(&project.0.join("src"), true);
        settle(&mut pane);
        pane.marks.set(
            [
                project.0.join("src"),
                project.0.join("src/main.rs"),
                project.0.join("README.md"),
            ],
            None,
        );
        pane.tree.set_expanded(&project.0.join("src"), false);
        pane.selected = project.0.join(".gitignore");
        pane.download_prompt(&mut Ctx::new());
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download_marked",
            &[outside.0.display().to_string()],
            &mut ctx,
        );
        let request = transfer_request(&ctx.take_requests());
        assert_eq!(
            request.operation,
            TransferOperation::Download {
                sources: vec![
                    RelPath::parse("src").unwrap(),
                    RelPath::parse("README.md").unwrap(),
                ],
                destination: outside.0.clone(),
                intent: TransferDestinationIntent::Container,
            }
        );
        assert!(request.mark_generation.is_some());
    }

    #[test]
    fn menu_move_and_download_prompts_use_the_marked_group() {
        let project = Project::new("marked-menu-prompts");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([project.0.join("README.md")], None);
        let mut ctx = Ctx::new();

        pane.run_command("files.move_prompt", &[], &mut ctx);
        assert_eq!(prefilled(&ctx.take_requests()), "files move_marked ");
        assert!(pane
            .pending_group
            .as_ref()
            .is_some_and(|group| group.kind == PendingGroupKind::Move));

        pane.run_command("files.download_prompt", &[], &mut ctx);
        assert!(prefilled(&ctx.take_requests()).starts_with("files download_marked "));
        assert!(pane.pending_download.is_some());
    }

    #[test]
    fn an_unmarked_option_shaped_name_is_still_a_path() {
        let project = Project::new("option-name");
        std::fs::write(project.0.join("--queue=7"), "keep the name").unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        let mut ctx = Ctx::new();
        pane.relocate(
            &["--queue=7".into(), "--into".into(), "src".into()],
            &mut ctx,
        );
        pane.wait_transfer(&mut ctx);
        assert_eq!(
            std::fs::read_to_string(project.0.join("src/--queue=7")).unwrap(),
            "keep the name"
        );
    }

    #[test]
    fn a_marked_prompt_does_nothing_after_the_marks_change() {
        let project = Project::new("marked-token");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([project.0.join("README.md")], None);
        pane.set_pending_group(PendingGroupKind::Move);
        pane.marks.toggle(project.0.join(".gitignore"));
        let mut ctx = Ctx::new();
        pane.run_command("files.move_marked", &["src".into()], &mut ctx);
        assert!(pane.queue.is_none());
        assert!(notes(&ctx.take_requests())[0].contains("changed"));
        assert!(project.0.join("README.md").is_file());
    }

    #[test]
    fn changed_download_selection_rejects_the_prompt_generation() {
        let project = Project::new("download-generation");
        let outside = Project::new("download-generation-dst");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([project.0.join("README.md")], None);
        pane.download_prompt(&mut Ctx::new());
        pane.marks.toggle(project.0.join(".gitignore"));
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download_marked",
            &[outside.0.display().to_string()],
            &mut ctx,
        );
        let requests = ctx.take_requests();
        assert!(requests
            .iter()
            .all(|request| !matches!(request, Request::StartTransfer(_))));
        assert!(notes(&requests)[0].contains("changed"));
    }

    fn job(id: u64) -> TransferJobRef {
        TransferJobRef {
            id: robotou_core::TransferJobId(id),
            generation: robotou_core::TransferJobGeneration(1),
        }
    }

    fn finished_status(job: TransferJobRef, copied: u64, failed: u64) -> Arc<TransferStatus> {
        Arc::new(TransferStatus {
            job,
            phase: TransferPhase::Completed,
            current: None,
            counts: robotou_core::TransferCounts {
                total: copied + failed,
                copied,
                failed,
                ..robotou_core::TransferCounts::default()
            },
            completed_bytes: 0,
            total_bytes: Some(0),
            unscanned_roots: 0,
            message: None,
        })
    }

    #[test]
    fn rejected_transfer_clears_only_the_matching_pending_request() {
        let project = Project::new("download-rejected");
        let outside = Project::new("download-rejected-dst");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.selected = project.0.join("README.md");
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download",
            &[outside.0.join("copy").display().to_string()],
            &mut ctx,
        );
        let first = transfer_request(&ctx.take_requests());
        pane.handle_transfer_event(
            &TransferPaneEvent::Rejected {
                request: first.id,
                message: "rejected".into(),
            },
            &mut ctx,
        );
        assert_eq!(notes(&ctx.take_requests()), ["rejected"]);
        pane.run_command(
            "files.download",
            &[outside.0.join("copy-again").display().to_string()],
            &mut ctx,
        );
        assert!(ctx
            .take_requests()
            .iter()
            .any(|request| matches!(request, Request::StartTransfer(_))));
    }

    #[test]
    fn unsuccessful_marked_transfer_keeps_roots_and_esc_requests_stop() {
        let project = Project::new("download-status");
        let outside = Project::new("download-status-dst");
        let root = project.0.join("src");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([root.clone()], None);
        pane.download_prompt(&mut Ctx::new());
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download_marked",
            &[outside.0.display().to_string()],
            &mut ctx,
        );
        let request = transfer_request(&ctx.take_requests());
        assert_eq!(request.mark_generation, Some(pane.marks.generation()));

        let transfer = job(8);
        pane.handle_transfer_event(
            &TransferPaneEvent::Started {
                request: request.id,
                job: transfer,
            },
            &mut ctx,
        );
        pane.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut ctx);
        assert_eq!(ctx.take_requests(), [Request::CancelTransfer(transfer)]);

        pane.handle_transfer_event(
            &TransferPaneEvent::Finished(finished_status(transfer, 0, 1)),
            &mut ctx,
        );
        assert!(pane.marks.contains(&root));
        assert!(ctx.take_requests().is_empty());
    }

    #[test]
    fn successful_marked_transfer_clears_unchanged_roots() {
        let project = Project::new("download-success-status");
        let outside = Project::new("download-success-status-dst");
        let root = project.0.join("README.md");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([root.clone()], None);
        pane.download_prompt(&mut Ctx::new());
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download_marked",
            &[outside.0.display().to_string()],
            &mut ctx,
        );
        let request = transfer_request(&ctx.take_requests());
        let transfer = job(10);
        pane.handle_transfer_event(
            &TransferPaneEvent::Started {
                request: request.id,
                job: transfer,
            },
            &mut ctx,
        );
        pane.handle_transfer_event(
            &TransferPaneEvent::Finished(finished_status(transfer, 1, 0)),
            &mut ctx,
        );
        assert!(!pane.marks.contains(&root));
    }

    #[test]
    fn started_transfer_rejects_marks_changed_after_submission() {
        let project = Project::new("download-start-generation");
        let outside = Project::new("download-start-generation-dst");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.marks.set([project.0.join("README.md")], None);
        pane.download_prompt(&mut Ctx::new());
        let mut ctx = Ctx::new();
        pane.run_command(
            "files.download_marked",
            &[outside.0.display().to_string()],
            &mut ctx,
        );
        let request = transfer_request(&ctx.take_requests());
        pane.marks.toggle(project.0.join(".gitignore"));
        let transfer = job(9);
        pane.handle_transfer_event(
            &TransferPaneEvent::Started {
                request: request.id,
                job: transfer,
            },
            &mut ctx,
        );
        let requests = ctx.take_requests();
        assert!(requests.contains(&Request::CancelTransfer(transfer)));
        assert!(pane.active_transfer.is_none());
    }

    #[test]
    fn u_and_d_prefill_the_command_line() {
        let project = Project::new("prompts");
        let mut pane = ready(FilesPane::new(&project.0));
        let prefill = |requests: Vec<Request>| match requests.as_slice() {
            [Request::Run { command, args }] if command.as_str() == "cmdline.prefill" => {
                args[0].clone()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            prefill(press(&mut pane, KeyCode::Char('u'))),
            "files upload "
        );
        assert_eq!(
            notes(&press(&mut pane, KeyCode::Char('d'))),
            ["select a file or a folder to download"]
        );
        pane.selected = project.0.join("README.md");
        let line = prefill(press(&mut pane, KeyCode::Char('d')));
        assert!(
            line.starts_with("files download ") && line.ends_with("README.md"),
            "{line}"
        );
    }

    #[test]
    fn context_targets_and_dotfiles_are_independent_of_ignored_entries() {
        let project = Project::new("context-targets");
        std::fs::write(project.0.join(".env"), "").unwrap();
        std::fs::write(project.0.join(".gitignore"), "generated\n").unwrap();
        std::fs::write(project.0.join("generated"), "").unwrap();
        let mut pane = ready(FilesPane::new(&project.0));
        let has =
            |p: &FilesPane, command: &str| p.menu().iter().any(|i| i.command.as_str() == command);
        let file = row_of(&pane, "README.md");
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), file),
            &mut Ctx::new(),
        );
        assert_eq!(pane.preview_selection(), Some(project.0.join("README.md")));
        assert!(has(&pane, "file.preview_window"));
        assert!(has(&pane, "files.preview_web") && has(&pane, "files.delete"));
        assert!(!has(&pane, "files.new_file_prompt"));
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), 99),
            &mut Ctx::new(),
        );
        assert_eq!(pane.file_selection(), std::slice::from_ref(&project.0));
        assert!(has(&pane, "files.new_file_prompt") && !has(&pane, "files.delete"));
        assert_eq!(pane.preview_selection(), None);
        assert!(!has(&pane, "file.preview_window"));
        assert!(!has(&pane, "files.preview_web"));
        assert!(pane.run_command("files.toggle_dotfiles", &[], &mut Ctx::new()));
        pane.toggle_hidden(&mut Ctx::new());
        settle(&mut pane);
        let mut restored = ready(FilesPane::from_state(&pane.save_state()));
        settle(&mut restored);
        assert!(!restored.rows().iter().any(|r| r.name == ".env"));
        assert!(restored.rows().iter().any(|r| r.name == "generated"));
    }

    #[test]
    fn h_shows_what_gitignore_leaves_out_and_the_session_keeps_it() {
        let project = Project::new("hidden");
        let names = |pane: &FilesPane| -> Vec<String> {
            pane.tree.rows().iter().map(|r| r.name.clone()).collect()
        };
        let mut pane = ready(FilesPane::new(&project.0));
        assert!(!names(&pane).contains(&"target".to_string()));
        press(&mut pane, KeyCode::Char('h'));
        assert!(
            names(&pane).contains(&"target".to_string()),
            "{:?}",
            names(&pane)
        );
        assert!(!names(&pane).contains(&".git".to_string()));
        // Saved and restored with the session.
        let state = pane.save_state();
        assert_eq!(state["show_hidden"], serde_json::json!(true));
        let back = ready(FilesPane::from_state(&state));
        assert!(names(&back).contains(&"target".to_string()));
        // Again hides them.
        press(&mut pane, KeyCode::Char('h'));
        assert!(!names(&pane).contains(&"target".to_string()));
    }
}
