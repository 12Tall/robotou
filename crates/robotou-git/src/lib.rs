//! The git panel: a log with a branch graph and a changes list, as two sub-tabs. Git runs on a
//! worker thread ([`worker`]); the pane sends jobs, polls results in `tick`, and asks the app for
//! diffs (read-only editor buffers) and for broadcasts of the status (files tree, gutter).
//!
//! Git is shelled out to through [`repo::GitRepo`], so a library reader can replace the read
//! paths later without touching this pane.

pub mod changes;
pub mod graph;
pub mod history;
pub mod repo;
pub mod worker;

mod view;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use robotou_core::marking::Marking;
use robotou_core::t;
use robotou_core::{CommandId, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use changes::{Row, RowKind, Section};
pub use graph::{branch_color, layout_graph, GraphRow};
pub use history::HistoryPane;
#[cfg(any(test, feature = "testing"))]
pub use repo::{git_available, LocalGit};
pub use repo::{
    line_marks_for, local_host, parse_hunks, parse_log, parse_porcelain, register_marks_host,
    use_local_host, use_marks_host, Change, Commit, GitHost, GitOutput, GitRepo, LineMark,
    MarkKind,
};
pub use view::relative_time;
pub use worker::{BatchWrite, GitJob, GitResult, GitWorker};

/// How often the status is refreshed while the panel is on screen.
pub const REFRESH_EVERY: Duration = Duration::from_secs(5);

/// How often the status is refreshed while the panel is hidden: the files tree still shows it.
pub const HIDDEN_REFRESH_EVERY: Duration = Duration::from_secs(15);

/// Saved form of the panel: the directory the repository is found from, the sub-tab, the
/// tree/flat choice and the folded folders.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedState {
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    sub: String,
    #[serde(default)]
    flat: bool,
    #[serde(default)]
    collapsed: Vec<String>,
}

/// The two sub-tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubTab {
    Log,
    Changes,
}

/// A changed file in one side of the index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ChangeKey {
    section: Section,
    path: String,
}

impl ChangeKey {
    fn of(row: &Row) -> Self {
        Self {
            section: row.section,
            path: row.path.clone(),
        }
    }
}

#[derive(Debug, Default)]
struct MarkedWrite {
    remaining: usize,
    done: usize,
    failed: usize,
    first_error: Option<String>,
    parts: HashMap<u64, HashMap<PathBuf, ChangeKey>>,
}

/// Whether the repository is known yet.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RepoState {
    /// The worker has not reported yet.
    Starting,
    /// The repository root.
    Ready(PathBuf),
    /// No repository, no git, or no worker; the text says which.
    Unavailable(String),
}

/// The git panel pane.
pub struct GitPane {
    /// Directory the repository is found from (the files root).
    root: PathBuf,
    /// Where git runs: this machine, or a remote host seen through a local cache.
    host: std::sync::Arc<dyn GitHost>,
    state: RepoState,
    /// The worker thread; started on the first render.
    worker: Option<GitWorker>,
    started: bool,
    sub: SubTab,
    /// Changes shown as a flat list instead of a folder tree.
    flat: bool,
    /// Keys of folded folders, see [`changes::folder_key`].
    collapsed: HashSet<String>,
    commits: Vec<Commit>,
    log_content: robotou_core::scrollbar::ScrollContent,
    graph: Vec<GraphRow>,
    changes: Vec<Change>,
    rows: Vec<Row>,
    changes_content: robotou_core::scrollbar::ScrollContent,
    log_sel: usize,
    log_top: usize,
    changes_sel: usize,
    changes_top: usize,
    sticky: robotou_core::StickyRows,
    /// A refresh job is queued or running.
    refresh_pending: bool,
    last_refresh: Option<Instant>,
    /// When the pane was last drawn; the timer refreshes only a visible panel.
    last_render: Option<Instant>,
    /// The status last broadcast, so that unchanged status is not sent again.
    last_status: HashMap<PathBuf, char>,
    /// Last failure of a refresh, shown in the strip.
    error: Option<String>,
    /// Rows of the body at the last render, for PgUp and PgDn.
    page: usize,
    /// Files marked independently of the ordinary selection.
    marks: Marking<ChangeKey>,
    /// The paths a first "discard" was asked for; a second one for the same paths does it.
    discard_armed: Option<(u64, Vec<ChangeKey>)>,
    /// Marked write batches still waiting for their own replies.
    marked_writes: HashMap<u64, MarkedWrite>,
    next_marked_write: u64,
}

impl GitPane {
    /// A panel for the repository containing `root`. Nothing runs until the first render.
    pub fn new(root: &Path) -> Self {
        GitPane::with_host(root, local_host())
    }

    /// A panel whose git runs on `host`, for the repository containing the local path `root`
    /// (a remote workspace's cache root, say). Nothing runs until the first render.
    pub fn with_host(root: &Path, host: std::sync::Arc<dyn GitHost>) -> Self {
        GitPane {
            root: root.to_path_buf(),
            host,
            state: RepoState::Starting,
            worker: None,
            started: false,
            sub: SubTab::Log,
            flat: false,
            collapsed: HashSet::new(),
            commits: Vec::new(),
            log_content: robotou_core::scrollbar::ScrollContent::new(),
            graph: Vec::new(),
            changes: Vec::new(),
            rows: Vec::new(),
            changes_content: robotou_core::scrollbar::ScrollContent::new(),
            log_sel: 0,
            log_top: 0,
            changes_sel: 0,
            changes_top: 0,
            sticky: Default::default(),
            refresh_pending: false,
            last_refresh: None,
            last_render: None,
            last_status: HashMap::new(),
            error: None,
            page: 10,
            marks: Marking::default(),
            discard_armed: None,
            marked_writes: HashMap::new(),
            next_marked_write: 1,
        }
    }

    /// A panel that never starts git. Its text says so; commands answer with that reason.
    pub fn new_detached() -> Self {
        GitPane::unavailable(t!("not started"))
    }

    /// A panel that never starts git, for the reason `why` (shown, and given to commands).
    pub fn unavailable(why: String) -> Self {
        let mut pane = GitPane::new(Path::new("."));
        pane.started = true;
        pane.state = RepoState::Unavailable(why);
        pane
    }

    /// A panel showing the given log and changes, for a repository at `root`, without a worker.
    /// Used to draw the panel from known data.
    pub fn preloaded(root: &Path, commits: Vec<Commit>, changes: Vec<Change>) -> Self {
        let mut pane = GitPane::new(root);
        pane.started = true;
        pane.state = RepoState::Ready(root.to_path_buf());
        pane.set_data(commits, changes);
        pane
    }

    /// Rebuilds the panel from a saved state. The repository is looked up from the saved root.
    pub fn from_state(state: &Value) -> Self {
        let saved: SavedState = serde_json::from_value(state.clone()).unwrap_or_default();
        let root = saved
            .root
            .filter(|r| !r.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut pane = GitPane::new(&root);
        pane.sub = if saved.sub == "changes" {
            SubTab::Changes
        } else {
            SubTab::Log
        };
        pane.flat = saved.flat;
        pane.collapsed = saved.collapsed.into_iter().collect();
        pane
    }

    /// Starts the worker thread if it is not running yet, and asks for the first refresh.
    fn ensure_started(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        self.state = RepoState::Starting;
        self.worker = Some(GitWorker::spawn_with(self.root.clone(), self.host.clone()));
        self.refresh();
    }

    /// Queues a refresh unless one is already queued.
    fn refresh(&mut self) {
        if self.refresh_pending {
            return;
        }
        let sent = self
            .worker
            .as_ref()
            .is_some_and(|w| w.send(GitJob::Refresh));
        if sent {
            self.refresh_pending = true;
            self.last_refresh = Some(Instant::now());
        }
    }

    /// Queues a job. When there is no worker, the reason is shown in the status line instead.
    fn submit(&mut self, job: GitJob, ctx: &mut Ctx) -> bool {
        if let Some(worker) = &self.worker {
            if worker.send(job) {
                return true;
            }
        }
        ctx.notify(self.unavailable_reason());
        false
    }

    fn start_marked_write(&mut self, failed: usize, first_error: Option<String>) -> u64 {
        let id = self.next_marked_write;
        self.next_marked_write = self.next_marked_write.wrapping_add(1).max(1);
        self.marked_writes.insert(
            id,
            MarkedWrite {
                failed,
                first_error,
                ..MarkedWrite::default()
            },
        );
        id
    }

    fn submit_marked(
        &mut self,
        id: u64,
        write: BatchWrite,
        keys: Vec<ChangeKey>,
        ctx: &mut Ctx,
    ) -> bool {
        let part = self
            .marked_writes
            .get(&id)
            .map_or(0, |batch| batch.remaining as u64);
        let job = GitJob::BatchWrite { id, part, write };
        if let Some(worker) = &self.worker {
            if worker.send(job) {
                if let Some(batch) = self.marked_writes.get_mut(&id) {
                    batch.remaining += 1;
                    batch.parts.insert(
                        part,
                        keys.into_iter()
                            .map(|key| (PathBuf::from(&key.path), key))
                            .collect(),
                    );
                }
                return true;
            }
        }
        ctx.notify(self.unavailable_reason());
        false
    }

    fn unavailable_reason(&self) -> String {
        match &self.state {
            RepoState::Starting => t!("git is starting"),
            RepoState::Ready(_) => t!("git is not running in this pane"),
            RepoState::Unavailable(reason) => reason.clone(),
        }
    }

    /// The repository root, when known.
    fn repo_root(&self) -> Option<&Path> {
        match &self.state {
            RepoState::Ready(root) => Some(root),
            _ => None,
        }
    }

    /// Stores a new log and status and rebuilds what is drawn from them.
    fn set_data(&mut self, commits: Vec<Commit>, changes: Vec<Change>) {
        // Focusing the dock queues a refresh, including when pressing its thumb.
        // Only a different ordered list of rows invalidates an active drag.
        if commits != self.commits {
            if !self
                .commits
                .iter()
                .map(|c| &c.hash)
                .eq(commits.iter().map(|c| &c.hash))
            {
                self.log_content.changed();
            }
            self.graph = layout_graph(&commits);
            self.commits = commits;
            self.log_sel = self.log_sel.min(self.commits.len().saturating_sub(1));
        }
        if changes != self.changes {
            self.changes = changes;
            self.rebuild_rows();
        }
    }

    /// Rebuilds the changes rows, keeping the selected row when it still exists.
    fn rebuild_rows(&mut self) {
        let old_key = self.rows.get(self.changes_sel).map(|r| r.key.clone());
        let staged = changes::entries(&self.changes, Section::Staged);
        let unstaged = changes::entries(&self.changes, Section::Changes);
        let rows = changes::build_rows(&staged, &unstaged, self.flat, &self.collapsed);
        if !self
            .rows
            .iter()
            .map(|r| &r.key)
            .eq(rows.iter().map(|r| &r.key))
        {
            self.changes_content.changed();
        }
        self.rows = rows;
        self.changes_sel = old_key
            .and_then(|key| self.rows.iter().position(|r| r.key == key))
            .unwrap_or_else(|| self.first_file_row());
        let existing: HashSet<ChangeKey> = [Section::Staged, Section::Changes]
            .into_iter()
            .flat_map(|section| {
                changes::entries(&self.changes, section)
                    .into_iter()
                    .map(move |entry| ChangeKey {
                        section,
                        path: entry.path,
                    })
            })
            .collect();
        self.marks.retain(|key| existing.contains(key));
    }

    fn visible_change_keys(&self) -> Vec<ChangeKey> {
        self.rows
            .iter()
            .filter(|row| row.kind == RowKind::File)
            .map(ChangeKey::of)
            .collect()
    }

    fn marked_keys_in_order(&self) -> Vec<ChangeKey> {
        [Section::Staged, Section::Changes]
            .into_iter()
            .flat_map(|section| {
                changes::entries(&self.changes, section)
                    .into_iter()
                    .map(move |entry| ChangeKey {
                        section,
                        path: entry.path,
                    })
            })
            .filter(|key| self.marks.contains(key))
            .collect()
    }

    fn first_file_row(&self) -> usize {
        self.rows
            .iter()
            .position(|r| r.kind == RowKind::File)
            .unwrap_or(0)
    }

    /// Broadcasts the status letters of the repository when they changed since the last time.
    fn broadcast_status(&mut self, ctx: &mut Ctx) {
        let Some(root) = self.repo_root().map(Path::to_path_buf) else {
            return;
        };
        let map: HashMap<PathBuf, char> = self
            .changes
            .iter()
            .filter_map(|c| Some((root.join(&c.path), c.unstaged.or(c.staged)?)))
            .collect();
        if map != self.last_status {
            self.last_status = map.clone();
            ctx.broadcast(PaneEvent::GitStatus(Arc::new(map)));
        }
    }

    /// Applies one result from the worker.
    fn apply(&mut self, result: GitResult, ctx: &mut Ctx) {
        match result {
            GitResult::Repo(Ok(root)) => self.state = RepoState::Ready(root),
            GitResult::Repo(Err(reason)) => self.state = RepoState::Unavailable(reason),
            GitResult::Refreshed { commits, changes } => {
                self.refresh_pending = false;
                match (commits, changes) {
                    (Ok(commits), Ok(changes)) => {
                        self.error = None;
                        self.set_data(commits, changes);
                        self.broadcast_status(ctx);
                    }
                    (Err(e), _) | (_, Err(e)) => self.error = Some(e),
                }
            }
            GitResult::Diff { path, text } => {
                let shown = slash(&path);
                match text {
                    Ok(text) if text.trim().is_empty() => {
                        ctx.notify(t!("no changes in {shown}", shown));
                    }
                    Ok(text) => ctx.open_scratch(format!("diff: {shown}"), text, Some("diff")),
                    Err(e) => ctx.notify(e),
                }
            }
            // The history view's own answers; this panel never asks for them.
            GitResult::History(_) | GitResult::Detail { .. } | GitResult::CommitFileDiff { .. } => {
            }
            GitResult::Show { hash, text } => match text {
                Ok(text) => {
                    let short: String = hash.chars().take(7).collect();
                    ctx.open_scratch(short, text, Some("diff"));
                }
                Err(e) => ctx.notify(e),
            },
            GitResult::Written { success, result } => {
                match result {
                    Ok(()) => {
                        if !success.is_empty() {
                            ctx.notify(success);
                        }
                    }
                    Err(e) => ctx.notify(e),
                }
                // A write changes the log and the status: refresh now, even if one is queued.
                self.refresh_pending = false;
                self.refresh();
            }
            GitResult::BatchWritten { id, part, results } => {
                let mut finished = false;
                if let Some(batch) = self.marked_writes.get_mut(&id) {
                    batch.remaining = batch.remaining.saturating_sub(1);
                    let keys_by_path = batch.parts.remove(&part).unwrap_or_default();
                    for result in results {
                        let keys: Vec<ChangeKey> = result
                            .paths
                            .iter()
                            .filter_map(|path| keys_by_path.get(path).cloned())
                            .collect();
                        match result.result {
                            Ok(()) => {
                                batch.done += keys.len();
                                for key in keys {
                                    self.marks.remove(&key);
                                }
                            }
                            Err(e) => {
                                batch.failed += keys.len();
                                batch.first_error.get_or_insert(e);
                            }
                        }
                    }
                    finished = batch.remaining == 0;
                }
                if finished {
                    let batch = self.marked_writes.remove(&id).expect("the batch exists");
                    let mut text = t!(
                        "{done} done, {failed} not done",
                        done = batch.done,
                        failed = batch.failed
                    );
                    if let Some(error) = batch.first_error {
                        text.push_str(": ");
                        text.push_str(&error);
                    }
                    ctx.notify(text);
                }
                self.refresh_pending = false;
                self.refresh();
            }
            GitResult::Lines { .. } => {}
        }
    }

    /// Mouse on the panel. Row 0 is the sub-tab strip; the lists start on row 1. A click
    /// selects a row, a double click activates it (Enter), and the wheel scrolls the list.
    fn mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if !matches!(self.state, RepoState::Ready(_)) {
            return Handled::No;
        }
        let double = ctx.double_click();
        if ev.row == 0 {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                if let Some(sub) = strip_sub_at(ev.column) {
                    self.sub = sub;
                }
            }
            return Handled::Yes;
        }
        let height = self.page;
        match ev.kind {
            // A right press selects the row the right-click menu then works on.
            MouseEventKind::Down(MouseButton::Right) => {
                if !self.select_at(ev.row) {
                    return Handled::No;
                }
                if self.sub == SubTab::Changes {
                    let marked = self
                        .rows
                        .get(self.changes_sel)
                        .filter(|row| row.kind == RowKind::File)
                        .map(ChangeKey::of)
                        .is_some_and(|key| self.marks.contains(&key));
                    if !marked {
                        self.marks.clear();
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let offset = (ev.row - 1) as usize;
                match self.sub {
                    SubTab::Log => {
                        let index = self.log_top + offset;
                        if index >= self.commits.len() {
                            return Handled::No;
                        }
                        if ev.modifiers.is_empty() {
                            self.marks.clear();
                        }
                        self.log_sel = index;
                    }
                    SubTab::Changes => {
                        let index = self.sticky.source(self.changes_top, offset);
                        if self.sticky.pinned(offset) && index < self.rows.len() {
                            self.marks.clear();
                            self.changes_sel = index;
                            return Handled::Yes;
                        }
                        let Some(row) = self.rows.get(index) else {
                            return Handled::No;
                        };
                        let old = self
                            .rows
                            .get(self.changes_sel)
                            .filter(|row| row.kind == RowKind::File)
                            .map(ChangeKey::of);
                        let key = (row.kind == RowKind::File).then(|| ChangeKey::of(row));
                        if ev.modifiers.contains(KeyModifiers::CONTROL) {
                            if let Some(key) = key {
                                self.marks.toggle(key);
                            }
                        } else if ev.modifiers.contains(KeyModifiers::SHIFT) {
                            if let (Some(from), Some(to)) = (old, key) {
                                self.marks.range(&self.visible_change_keys(), &from, &to);
                            }
                        } else {
                            self.marks.clear();
                        }
                        self.changes_sel = index;
                    }
                }
                if double && ev.modifiers.is_empty() {
                    self.activate(ctx);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if ev.kind == MouseEventKind::ScrollUp {
                    -WHEEL_ROWS
                } else {
                    WHEEL_ROWS
                };
                match self.sub {
                    SubTab::Log => scroll_list(
                        &mut self.log_top,
                        &mut self.log_sel,
                        self.commits.len(),
                        height,
                        delta,
                    ),
                    SubTab::Changes => {
                        self.scroll_changes(self.changes_top.saturating_add_signed(delta))
                    }
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn scroll_changes(&mut self, first: usize) {
        self.changes_top = robotou_core::StickyRows::scroll(
            first,
            self.page,
            self.rows.len(),
            &mut self.changes_sel,
            |i| self.rows[i].level(),
        );
    }

    fn move_selection(&mut self, delta: isize) {
        match self.sub {
            SubTab::Log => {
                self.log_sel = step(self.log_sel, delta, self.commits.len());
            }
            SubTab::Changes => {
                self.changes_sel = step(self.changes_sel, delta, self.rows.len());
            }
        }
    }

    fn jump(&mut self, end: bool) {
        let count = match self.sub {
            SubTab::Log => self.commits.len(),
            SubTab::Changes => self.rows.len(),
        };
        let target = if end { count.saturating_sub(1) } else { 0 };
        match self.sub {
            SubTab::Log => self.log_sel = target,
            SubTab::Changes => self.changes_sel = target,
        }
    }

    /// Enter: a commit's diff, a file's diff, or a folder's fold toggle.
    fn activate(&mut self, ctx: &mut Ctx) {
        match self.sub {
            SubTab::Log => {
                let Some(commit) = self.commits.get(self.log_sel) else {
                    return;
                };
                // The history box shows it with its files, beside the whole graph.
                ctx.run("git.history", vec![commit.hash.clone()]);
            }
            SubTab::Changes => {
                let Some(row) = self.rows.get(self.changes_sel).cloned() else {
                    return;
                };
                match row.kind {
                    RowKind::File => {
                        let job = GitJob::Diff {
                            path: PathBuf::from(&row.path),
                            staged: row.section == Section::Staged,
                        };
                        self.submit(job, ctx);
                    }
                    RowKind::Folder { .. } => self.toggle_fold(),
                    RowKind::Header => {}
                }
            }
        }
    }

    fn toggle_fold(&mut self) {
        let Some(row) = self.rows.get(self.changes_sel) else {
            return;
        };
        if !matches!(row.kind, RowKind::Folder { .. }) {
            return;
        }
        let key = row.key.clone();
        if !self.collapsed.remove(&key) {
            self.collapsed.insert(key);
        }
        self.rebuild_rows();
    }

    /// Left: fold an open folder, else go to the parent row.
    fn fold_or_parent(&mut self) {
        let Some(row) = self.rows.get(self.changes_sel).cloned() else {
            return;
        };
        if row.kind == (RowKind::Folder { collapsed: false }) {
            self.collapsed.insert(row.key);
            self.rebuild_rows();
            return;
        }
        if let Some(parent) = self.rows[..self.changes_sel]
            .iter()
            .rposition(|r| r.depth < row.depth)
        {
            self.changes_sel = parent;
        }
    }

    /// Right: open a folded folder, else step into an open one.
    fn unfold_or_enter(&mut self) {
        let Some(row) = self.rows.get(self.changes_sel).cloned() else {
            return;
        };
        match row.kind {
            RowKind::Folder { collapsed: true } => {
                self.collapsed.remove(&row.key);
                self.rebuild_rows();
            }
            RowKind::Folder { collapsed: false } => self.move_selection(1),
            _ => {}
        }
    }

    /// Stages or unstages the marks, or the selected file, folder or section when none are marked.
    fn toggle_stage(&mut self, ctx: &mut Ctx) {
        if self.sub != SubTab::Changes {
            return;
        }
        let marked = self.marked_keys_in_order();
        if !marked.is_empty() {
            let id = self.start_marked_write(0, None);
            for section in [Section::Changes, Section::Staged] {
                let keys: Vec<ChangeKey> = marked
                    .iter()
                    .filter(|key| key.section == section)
                    .cloned()
                    .collect();
                if keys.is_empty() {
                    continue;
                }
                let paths = keys.iter().map(|key| PathBuf::from(&key.path)).collect();
                let write = match section {
                    Section::Changes => BatchWrite::Stage(paths),
                    Section::Staged => BatchWrite::Unstage(paths),
                };
                self.submit_marked(id, write, keys, ctx);
            }
            if self
                .marked_writes
                .get(&id)
                .is_some_and(|batch| batch.remaining == 0)
            {
                self.marked_writes.remove(&id);
            }
            return;
        }
        let Some(row) = self.rows.get(self.changes_sel).cloned() else {
            return;
        };
        let entries = changes::entries(&self.changes, row.section);
        let list = match row.kind {
            RowKind::Header => entries,
            RowKind::Folder { .. } => changes::entries_under(&entries, &row.path),
            RowKind::File => entries.into_iter().filter(|e| e.path == row.path).collect(),
        };
        if list.is_empty() {
            ctx.notify(t!("nothing to stage here"));
            return;
        }
        let paths: Vec<PathBuf> = list.iter().map(|e| PathBuf::from(&e.path)).collect();
        let job = match row.section {
            Section::Changes => GitJob::Stage(paths),
            Section::Staged => GitJob::Unstage(paths),
        };
        self.submit(job, ctx);
    }

    /// The working-tree changes of the selected file, folder or heading of the "changes"
    /// section: `(tracked, untracked)`.
    fn discardable(&self) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
        let row = self.rows.get(self.changes_sel)?;
        if self.sub != SubTab::Changes || row.section != Section::Changes {
            return None;
        }
        let entries = changes::entries(&self.changes, Section::Changes);
        let list = match row.kind {
            RowKind::Header => entries,
            RowKind::Folder { .. } => changes::entries_under(&entries, &row.path),
            RowKind::File => entries.into_iter().filter(|e| e.path == row.path).collect(),
        };
        let (untracked, tracked): (Vec<_>, Vec<_>) = list.iter().partition(|e| e.letter == '?');
        let paths =
            |list: Vec<&changes::Entry>| list.iter().map(|e| PathBuf::from(&e.path)).collect();
        (!list.is_empty()).then(|| (paths(tracked), paths(untracked)))
    }

    /// Delete: throws away the working tree's changes to the selection, after a second press
    /// (an untracked file is deleted). Staged changes stay.
    fn discard(&mut self, ctx: &mut Ctx) {
        let marked = self.marked_keys_in_order();
        if !marked.is_empty() {
            let token = (self.marks.generation(), marked.clone());
            if self.discard_armed.as_ref() != Some(&token) {
                ctx.notify(t!(
                    "Delete again throws away the changes to {files}; new files are deleted",
                    files = worker::count_text(marked.len())
                ));
                self.discard_armed = Some(token);
                return;
            }
            self.discard_armed = None;
            let unstaged: Vec<ChangeKey> = marked
                .iter()
                .filter(|key| key.section == Section::Changes)
                .cloned()
                .collect();
            let staged = marked.len() - unstaged.len();
            let entries = changes::entries(&self.changes, Section::Changes);
            let mut tracked = Vec::new();
            let mut untracked = Vec::new();
            for key in &unstaged {
                let path = PathBuf::from(&key.path);
                if entries
                    .iter()
                    .find(|entry| entry.path == key.path)
                    .is_some_and(|entry| entry.letter == '?')
                {
                    untracked.push(path);
                } else {
                    tracked.push(path);
                }
            }
            if unstaged.is_empty() {
                ctx.notify(t!(
                    "{done} done, {failed} not done: select a change that is not staged",
                    done = 0,
                    failed = staged
                ));
                return;
            }
            let id = self.start_marked_write(
                staged,
                (staged > 0).then(|| t!("select a change that is not staged")),
            );
            self.submit_marked(
                id,
                BatchWrite::Discard { tracked, untracked },
                unstaged,
                ctx,
            );
            if self
                .marked_writes
                .get(&id)
                .is_some_and(|batch| batch.remaining == 0)
            {
                self.marked_writes.remove(&id);
            }
            return;
        }
        let Some((tracked, untracked)) = self.discardable() else {
            ctx.notify(t!("select a change that is not staged"));
            return;
        };
        let all: Vec<PathBuf> = tracked.iter().chain(&untracked).cloned().collect();
        let token = (
            u64::MAX,
            all.iter()
                .map(|path| ChangeKey {
                    section: Section::Changes,
                    path: slash(path),
                })
                .collect(),
        );
        if self.discard_armed.as_ref() != Some(&token) {
            ctx.notify(t!(
                "Delete again throws away the changes to {files}; new files are deleted",
                files = worker::count_text(all.len())
            ));
            self.discard_armed = Some(token);
            return;
        }
        self.discard_armed = None;
        self.submit(GitJob::Discard(tracked, untracked), ctx);
    }

    /// The row of the list at `row` of the pane (row 0 is the strip), selected.
    fn select_at(&mut self, row: u16) -> bool {
        let Some(offset) = (row as usize).checked_sub(1) else {
            return false;
        };
        match self.sub {
            SubTab::Log if self.log_top + offset < self.commits.len() => {
                self.log_sel = self.log_top + offset;
            }
            SubTab::Changes if self.changes_top + offset < self.rows.len() => {
                self.changes_sel = self.sticky.source(self.changes_top, offset);
            }
            _ => return false,
        }
        true
    }

    /// `v`: switches between the folder tree and the flat list.
    fn toggle_flat(&mut self) {
        self.flat = !self.flat;
        self.rebuild_rows();
    }

    /// F4: opens the selected file in the editor.
    fn open_selected(&self, ctx: &mut Ctx) {
        let Some(root) = self.repo_root() else {
            return;
        };
        if let Some(row) = self.rows.get(self.changes_sel) {
            if row.kind == RowKind::File {
                ctx.open_file(root.join(&row.path));
            }
        }
    }

    /// Pushes to the configured upstream.
    fn push(&mut self, ctx: &mut Ctx) {
        self.submit(GitJob::Push, ctx);
    }
}

/// Moves an index by `delta`, keeping it inside `0..len`.
fn step(index: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (index as isize + delta).clamp(0, len as isize - 1) as usize
}

/// A path with `/` separators, as git and the user see it.
fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

impl Pane for GitPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        vec![
            Tool::new("⟳", "git.refresh", "Refresh"),
            Tool::new("✓", "git.commit_prompt", "Commit the staged changes"),
            Tool::new("⇡", "git.push", "Push"),
        ]
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Git
    }

    fn title(&self) -> String {
        if self.marks.is_empty() {
            "git".into()
        } else {
            t!("git ({count} marked)", count = self.marks.len())
        }
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        let height = self.page.max(1);
        match part {
            robotou_core::ScrollbarPart::GitLog => set_list_top(
                &mut self.log_top,
                &mut self.log_sel,
                self.commits.len(),
                height,
                first,
            ),
            robotou_core::ScrollbarPart::GitChanges => self.scroll_changes(first),
            _ => {}
        }
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.last_render = Some(Instant::now());
        if area.is_empty() {
            return;
        }
        self.ensure_started();
        match self.state.clone() {
            RepoState::Starting => view::message(area, buf, &t!("git: starting…")),
            RepoState::Unavailable(reason) => {
                view::message(area, buf, &t!("git: {reason}", reason));
            }
            RepoState::Ready(_) => {
                let [strip, body] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
                let changes_active = self.sub == SubTab::Changes;
                view::strip(strip, buf, changes_active, self.error.as_deref());
                if body.is_empty() {
                    return;
                }
                let height = body.height as usize;
                self.page = height.max(1);
                let (total, first, part, content_id) = match self.sub {
                    SubTab::Log => (
                        self.commits.len(),
                        self.log_top,
                        robotou_core::ScrollbarPart::GitLog,
                        self.log_content.get(),
                    ),
                    SubTab::Changes => (
                        self.rows.len(),
                        self.changes_top,
                        robotou_core::ScrollbarPart::GitChanges,
                        self.changes_content.get(),
                    ),
                };
                let position = robotou_core::ScrollPosition::new(total, height, first);
                let content =
                    robotou_core::scrollbar::content_area(body, position.total > position.shown);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                match self.sub {
                    SubTab::Log => {
                        self.log_top = position.first;
                        follow(&mut self.log_top, self.log_sel, height);
                        view::draw_log(
                            content,
                            buf,
                            &self.commits,
                            &self.graph,
                            self.log_sel,
                            self.log_top,
                            now,
                        );
                    }
                    SubTab::Changes => {
                        self.changes_top = position.first;
                        self.sticky = robotou_core::StickyRows::follow(
                            &mut self.changes_top,
                            height,
                            self.rows.len(),
                            self.changes_sel,
                            |i| self.rows[i].level(),
                        );
                        if self.rows.is_empty() {
                            view::message(content, buf, &t!("no changes"));
                        } else {
                            let (rows, sel, top) = (&self.rows, self.changes_sel, self.changes_top);
                            view::draw_changes(
                                content,
                                buf,
                                rows,
                                &self.marks,
                                sel,
                                top,
                                self.sticky,
                            );
                        }
                    }
                }
                let first = match self.sub {
                    SubTab::Log => self.log_top,
                    SubTab::Changes => self.changes_top,
                };
                if let Some(region) = robotou_core::scrollbar::draw(
                    body,
                    robotou_core::ScrollPosition::new(total, height, first),
                    part,
                    content_id,
                    focused,
                    buf,
                ) {
                    scrollbars.push(region);
                }
            }
        }
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        self.mouse(ev, ctx)
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.code != KeyCode::Delete {
            self.discard_armed = None;
        }
        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let shift = mods.contains(KeyModifiers::SHIFT);
        if let KeyCode::Char(c) = key.code {
            if c.eq_ignore_ascii_case(&'k') {
                if ctrl && shift {
                    self.push(ctx);
                    return Handled::Yes;
                }
                if ctrl {
                    ctx.run("cmdline.prefill", vec!["git commit ".into()]);
                    return Handled::Yes;
                }
            }
        }
        if self.sub == SubTab::Changes && ctrl && key.code == KeyCode::Char('a') {
            let keys = self.visible_change_keys();
            let anchor = self
                .rows
                .get(self.changes_sel)
                .filter(|row| row.kind == RowKind::File)
                .map(ChangeKey::of);
            self.marks.set(keys, anchor);
            return Handled::Yes;
        }
        if ctrl || alt {
            return Handled::No;
        }
        if self.sub == SubTab::Changes && shift && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            let from = self
                .rows
                .get(self.changes_sel)
                .filter(|row| row.kind == RowKind::File)
                .map(ChangeKey::of);
            self.move_selection(if key.code == KeyCode::Up { -1 } else { 1 });
            let to = self
                .rows
                .get(self.changes_sel)
                .filter(|row| row.kind == RowKind::File)
                .map(ChangeKey::of);
            if let Some(to) = to {
                let from = from.unwrap_or_else(|| to.clone());
                self.marks
                    .anchored_range(&self.visible_change_keys(), &from, &to);
            }
            return Handled::Yes;
        }
        let page = self.page as isize;
        match key.code {
            KeyCode::Esc if !self.marks.is_empty() => self.marks.clear(),
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-page),
            KeyCode::PageDown => self.move_selection(page),
            KeyCode::Home => self.jump(false),
            KeyCode::End => self.jump(true),
            KeyCode::Enter => self.activate(ctx),
            KeyCode::Char(' ') if self.sub == SubTab::Changes => {
                if let Some(row) = self
                    .rows
                    .get(self.changes_sel)
                    .filter(|row| row.kind == RowKind::File)
                {
                    self.marks.toggle(ChangeKey::of(row));
                }
                self.move_selection(1);
            }
            KeyCode::Char('i') if self.sub == SubTab::Changes => self.toggle_stage(ctx),
            KeyCode::Char('v') => self.toggle_flat(),
            KeyCode::F(5) => {
                self.refresh_pending = false;
                self.refresh();
            }
            KeyCode::Left if self.sub == SubTab::Changes => self.fold_or_parent(),
            KeyCode::Right if self.sub == SubTab::Changes => self.unfold_or_enter(),
            KeyCode::F(4) if self.sub == SubTab::Changes => self.open_selected(ctx),
            KeyCode::Delete if self.sub == SubTab::Changes => self.discard(ctx),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::SubTab(step) = ev {
            if *step != 0 {
                self.sub = match self.sub {
                    SubTab::Log => SubTab::Changes,
                    SubTab::Changes => SubTab::Log,
                };
            }
        }
    }

    /// A commit: its subject, short hash, author, age and refs. A change: its path, and what
    /// kind of change it is and where.
    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        let offset = (row as usize).checked_sub(1)?;
        match self.sub {
            SubTab::Log => {
                let commit = self.commits.get(self.log_top + offset)?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                let mut about = format!(
                    "{} · {} · {}",
                    &commit.hash[..commit.hash.len().min(8)],
                    commit.author,
                    view::relative_time(commit.time, now)
                );
                if !commit.refs.is_empty() {
                    about.push_str(&format!(" · {}", commit.refs.join(", ")));
                }
                Some(vec![commit.subject.clone(), about])
            }
            SubTab::Changes => {
                if let Some(hint) = self.sticky.hint(offset) {
                    return Some(hint);
                }
                let row = self.rows.get(self.changes_top + offset)?;
                if row.kind != RowKind::File {
                    return None;
                }
                let what = match (row.section, row.letter) {
                    (Section::Changes, '?') => t!("new, not in git yet"),
                    (Section::Changes, 'D') => t!("deleted, not staged"),
                    (Section::Changes, _) => t!("changed, not staged"),
                    (Section::Staged, 'A') => t!("added, staged"),
                    (Section::Staged, 'D') => t!("deleted, staged"),
                    (Section::Staged, 'R') => t!("renamed, staged"),
                    (Section::Staged, _) => t!("changed, staged"),
                };
                Some(vec![
                    row.path.clone(),
                    t!("{what}: double click shows the diff", what),
                ])
            }
        }
    }

    fn menu(&self) -> Vec<MenuItem> {
        [
            ("Ctrl+K", "commit", "git.commit_prompt"),
            ("Ctrl+Shift+K", "push", "git.push"),
            ("F5", "refresh", "git.refresh"),
            ("d", "diff", "git.diff"),
            ("i", "stage / unstage", "git.toggle_stage"),
            ("v", "tree / flat", "git.toggle_tree"),
            ("F4", "open the file (F4)", "git.open_file"),
            ("Delete", "discard changes… (Delete)", "git.discard"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.to_string(),
            label: label.to_string(),
            command: CommandId::from(command),
        })
        .collect()
    }

    fn hints(&self) -> Vec<(String, String)> {
        let log = [
            ("Enter", "history"),
            (">git.commit --prompt", "commit"),
            (">subtab.prev|subtab.next", "log/changes"),
        ];
        let changes = [
            ("Space", "mark"),
            ("i", "stage / unstage"),
            ("Enter", "diff"),
            (">git.commit --prompt", "commit"),
            ("v", "tree"),
            (">subtab.prev|subtab.next", "log/changes"),
        ];
        let shown: &[(&str, &str)] = match self.sub {
            SubTab::Log => &log,
            SubTab::Changes => &changes,
        };
        shown
            .iter()
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }

    fn wants_esc(&self) -> bool {
        !self.marks.is_empty()
    }

    fn esc_hint(&self) -> String {
        t!("clear marks")
    }

    fn save_state(&self) -> Value {
        let mut collapsed: Vec<String> = self.collapsed.iter().cloned().collect();
        collapsed.sort();
        let saved = SavedState {
            root: Some(self.root.to_string_lossy().into_owned()),
            sub: match self.sub {
                SubTab::Log => "log".into(),
                SubTab::Changes => "changes".into(),
            },
            flat: self.flat,
            collapsed,
        };
        serde_json::to_value(saved).unwrap_or(Value::Null)
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        // Started even while hidden: the files tree shows the status it broadcasts.
        self.ensure_started();
        let results = self
            .worker
            .as_ref()
            .map(GitWorker::drain)
            .unwrap_or_default();
        let changed = !results.is_empty();
        for result in results {
            self.apply(result, ctx);
        }
        let visible = self
            .last_render
            .is_some_and(|at| at.elapsed() < REFRESH_EVERY);
        // Hidden, it still refreshes now and then: the files tree colours changed files.
        let every = if visible {
            REFRESH_EVERY
        } else {
            HIDDEN_REFRESH_EVERY
        };
        if self.last_refresh.is_none_or(|at| at.elapsed() >= every) {
            self.refresh();
        }
        changed
    }

    fn status(&self) -> Option<String> {
        match self.state {
            RepoState::Ready(_) => Some(t!("{n} changes", n = self.changes.len())),
            _ => None,
        }
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        match id {
            "git.commit" if args == ["--prompt"] => {
                ctx.run("cmdline.prefill", vec!["git commit ".into()])
            }
            "git.commit" => {
                let msg = args.join(" ");
                if msg.trim().is_empty() {
                    ctx.notify(t!("commit message required"));
                } else {
                    self.submit(GitJob::Commit { msg }, ctx);
                }
            }
            "git.push" if args == ["--confirm"] => {
                ctx.run("cmdline.prefill", vec!["git push".into()])
            }
            "git.push" => self.push(ctx),
            "git.refresh" => {
                self.refresh_pending = false;
                self.refresh();
            }
            "git.commit_prompt" => ctx.run("cmdline.prefill", vec!["git commit ".into()]),
            "git.diff" => self.activate(ctx),
            "git.toggle_stage" => self.toggle_stage(ctx),
            "git.toggle_tree" => self.toggle_flat(),
            "git.open_file" => self.open_selected(ctx),
            "git.discard" => self.discard(ctx),
            _ => return false,
        }
        true
    }
}

/// Rows the wheel moves a list by.
const WHEEL_ROWS: isize = 3;

/// The sub-tab a click on the strip at `column` selects: the labels of [`view::strip_labels`],
/// each followed by a space, measured in cells (a CJK character takes two).
fn strip_sub_at(column: u16) -> Option<SubTab> {
    let [log, changes] = view::strip_labels();
    let cells = |label: &str| ratatui::text::Span::raw(label).width() as u16 + 1;
    let (log, changes) = (cells(&log), cells(&changes));
    if column < log {
        Some(SubTab::Log)
    } else if column < log + changes {
        Some(SubTab::Changes)
    } else {
        None
    }
}

/// Moves the window of a list by `delta` rows. The selection is pulled into the window only
/// when the window has moved past it.
fn scroll_list(top: &mut usize, selected: &mut usize, len: usize, height: usize, delta: isize) {
    let first = top.saturating_add_signed(delta);
    set_list_top(top, selected, len, height, first);
}

fn set_list_top(top: &mut usize, selected: &mut usize, len: usize, height: usize, first: usize) {
    let Some(last) = len.checked_sub(1) else {
        return;
    };
    let height = height.max(1);
    *top = first.min(len.saturating_sub(height));
    if *selected < *top {
        *selected = *top;
    } else if *selected >= *top + height {
        *selected = (*top + height - 1).min(last);
    }
}

/// Keeps `selected` inside the window `top..top + height`, moving `top` as needed.
fn follow(top: &mut usize, selected: usize, height: usize) {
    let height = height.max(1);
    if selected < *top {
        *top = selected;
    } else if selected >= *top + height {
        *top = selected + 1 - height;
    }
}
