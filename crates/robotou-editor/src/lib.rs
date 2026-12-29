//! The text editor pane. Each open file is a sub-tab. The pane handles editing keys and the
//! `editor.*` commands; the text logic lives in [`buffer`] and the drawing in `view`.

pub mod buffer;
mod complete;
mod find;
pub mod highlight;
mod lsp;
mod notebook;
pub mod search;
mod snippet;
mod tabs;
mod view;
pub mod web_edit;

pub use view::WELCOME_ACTIONS;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use robotou_core::t;
use robotou_core::{
    find_url_at, CommandId, Ctx, DocSync, Handled, LspPos, MenuItem, Pane, PaneEvent, PaneKind,
};
use robotou_git::LineMark;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use buffer::Buffer;
use complete::{Actions, Completion, Signature};
use find::{FindState, GotoPrompt};
use highlight::Language;
use robotou_core::clipboard::{Clipboard, Copied, EditorCopy};

/// Saved form of the open files: their paths with cursor and scroll, and the active index.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedState {
    #[serde(default)]
    files: Vec<SavedFile>,
    #[serde(default)]
    active: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedFile {
    path: String,
    #[serde(default)]
    line: usize,
    #[serde(default)]
    col: usize,
    #[serde(default)]
    scroll_top: usize,
    #[serde(default)]
    scroll_left: usize,
}

/// `Ln 3, Col 7` for the cursor of a buffer, counted from 1.
fn cursor_position(buf: &Buffer) -> String {
    let (line, col) = buf.cursor;
    let mut text = t!("Ln {line}, Col {col}", line = line + 1, col = col + 1);
    if buf.has_multiple_cursors() {
        text.push_str(" · ");
        text.push_str(&t!("{count} cursors", count = buf.cursor_count()));
    }
    text
}

pub(crate) struct PreparedWorkspaceEdit {
    admissions: Vec<buffer::DirtyTransition>,
    unopened: Vec<Buffer>,
}

/// The editor pane: a list of open buffers, one of them active.
pub struct EditorPane {
    workspace_key: String,
    /// An embedding pane owns a single draft, so no file-tab controls are shown.
    embedded: bool,
    buffers: Vec<Buffer>,
    // Stable identities survive tab reorder. A read-only placeholder owns the tab until
    // the source is loaded. On an existing buffer only the view changes.
    visual_edits: std::collections::HashSet<u64>,
    previews: HashMap<u64, (PathBuf, Box<dyn Pane>)>,
    dirty_path_hook: Option<robotou_core::DirtyPathHook>,
    active: usize,
    clipboard: Clipboard,
    /// The find and replace bar and its matches.
    find: FindState,
    /// The go-to-line prompt, when open, with the text typed so far.
    goto: GotoPrompt,
    /// First tab column shown by the strip, and the active index the strip last scrolled to.
    strip_offset: usize,
    strip_shown: Option<usize>,
    /// Width of the strip at the last render, for clicks.
    strip_width: usize,
    /// Text lines shown at the last render, used by PgUp and PgDn.
    page_height: usize,
    /// A scrollbar moved the viewport without moving the cursor.
    keep_scroll: bool,
    /// Git gutter marks by file, filled by threads started in [`EditorPane::request_marks`].
    git_marks: HashMap<PathBuf, Vec<LineMark>>,
    /// Breakpoints and the paused line of the debug session, from the app.
    debug_marks: Arc<robotou_core::DebugMarks>,
    /// Trigger characters per language, as each language's server declared them.
    triggers: HashMap<String, complete::Triggers>,
    /// The stops of a completion snippet being filled in.
    snippet: Option<snippet::Session>,
    mark_tx: Sender<(PathBuf, Vec<LineMark>)>,
    mark_rx: Receiver<(PathBuf, Vec<LineMark>)>,
    /// The one-time "read-only" notice was shown for the scratch buffer in view.
    read_only_warned: bool,
    /// Documentation popup of the last hover request.
    hover: Option<lsp::Hover>,
    hover_content: robotou_core::scrollbar::ScrollContent,
    /// Where the pointer rested to ask for documentation, until the answer comes.
    pointer_hover: Option<buffer::Pos>,
    /// Completion candidates popup.
    completion: Option<Completion>,
    completion_content: robotou_core::scrollbar::ScrollContent,
    /// The last completion request was typed by the user (Ctrl+Space): say when nothing came.
    completion_explicit: bool,
    /// Parameter help popup.
    signature: Option<Signature>,
    /// Code actions list.
    actions: Option<Actions>,
    actions_content: robotou_core::scrollbar::ScrollContent,
    /// The rename prompt, with the new name typed so far.
    rename: Option<String>,
    /// Completions for a buffer without a file (a draft), where no language server can answer.
    completer: Option<Completer>,
    /// Open files changed on disk while they had unsaved changes, already said; said again
    /// once they are saved or reloaded.
    disk_warned: std::collections::HashSet<PathBuf>,
    /// Files of the session that could not be asked for, since no server answered: kept for the
    /// next start.
    unopened: Vec<SavedFile>,
    /// Opaque document bindings and version-bound save decisions for web previews.
    web_edit: web_edit::WebEditState,
}

/// Gives the completion candidates of a draft: called with its text and the cursor's byte
/// offset. The editor ranks them against the word before the cursor and replaces that word
/// with the accepted one, so each item's `insert.range` is ignored.
pub type Completer = Box<dyn Fn(&str, usize) -> Vec<robotou_core::CompletionItem>>;

/// The name of the file `path`, to show.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl Default for EditorPane {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorPane {
    /// An editor with no file open, using the system clipboard when there is one.
    pub fn new() -> Self {
        Self::with_clipboard(Clipboard::new())
    }

    /// Display the workspace picker binding for the active keymap.
    pub fn set_workspace_key(&mut self, key: String) {
        self.workspace_key = key;
    }

    /// An editor with no file open and the given clipboard.
    fn with_clipboard(clipboard: Clipboard) -> Self {
        let (mark_tx, mark_rx) = channel();
        EditorPane {
            workspace_key: String::new(),
            embedded: false,
            buffers: Vec::new(),
            visual_edits: Default::default(),
            previews: HashMap::new(),
            dirty_path_hook: None,
            active: 0,
            clipboard,
            find: FindState::default(),
            goto: None,
            strip_offset: 0,
            strip_shown: None,
            strip_width: 0,
            page_height: 1,
            keep_scroll: false,
            git_marks: HashMap::new(),
            disk_warned: std::collections::HashSet::new(),
            unopened: Vec::new(),
            debug_marks: Arc::default(),
            triggers: HashMap::new(),
            snippet: None,
            mark_tx,
            mark_rx,
            read_only_warned: false,
            hover: None,
            hover_content: robotou_core::scrollbar::ScrollContent::new(),
            pointer_hover: None,
            completion: None,
            completion_content: robotou_core::scrollbar::ScrollContent::new(),
            completion_explicit: false,
            signature: None,
            actions: None,
            actions_content: robotou_core::scrollbar::ScrollContent::new(),
            rename: None,
            completer: None,
            web_edit: web_edit::WebEditState::default(),
        }
    }

    /// Completes the drafts of this pane with `completer` (Ctrl+Space, and while typing a word
    /// or after a `.`, as a language server would).
    pub fn set_completer(&mut self, completer: Completer) {
        self.completer = Some(completer);
    }

    /// Computes the git gutter marks of `path` on a short-lived thread. The result arrives in
    /// [`Pane::tick`].
    fn request_marks(&self, path: &Path) {
        let tx = self.mark_tx.clone();
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let marks = robotou_git::line_marks_for(&path);
            let _ = tx.send((path, marks));
        });
    }

    /// Asks for the marks of every open file.
    fn request_all_marks(&self) {
        for buf in &self.buffers {
            if let Some(path) = &buf.path {
                self.request_marks(path);
            }
        }
    }

    /// Open a writable recovery copy without reading or creating its destination.
    pub fn open_recovered(&mut self, path: PathBuf, text: &str, cursor: (usize, usize)) {
        self.insert_after_active(Buffer::recovered(path, text, cursor));
    }

    fn preview(&self) -> Option<&dyn Pane> {
        self.previews
            .get(&self.active_buffer()?.identity())
            .map(|(_, p)| p.as_ref())
    }

    fn preview_mut(&mut self) -> Option<&mut (dyn Pane + 'static)> {
        let id = self.active_buffer()?.identity();
        self.previews.get_mut(&id).map(|(_, p)| p.as_mut())
    }

    pub fn select_preview(&mut self, path: &Path) -> bool {
        if let Some(index) = self.buffers.iter().position(|b| {
            self.previews
                .get(&b.identity())
                .is_some_and(|(open, _)| open == path)
        }) {
            self.activate(index);
            return true;
        }
        false
    }

    pub fn show_preview(&mut self, path: PathBuf, view: Box<dyn Pane>) {
        self.close_popups();
        if !self.select_preview(&path) {
            if let Some(i) = self
                .buffers
                .iter()
                .position(|b| b.path.as_deref() == Some(&path))
            {
                self.activate(i);
            } else {
                self.open_scratch(&file_name(&path), "", None);
            }
        }
        let id = self.buffers[self.active].identity();
        self.previews.insert(id, (path, view));
        self.strip_shown = None;
    }

    pub fn release_preview(&mut self, path: &Path) {
        let Some((index, buf)) = self.buffers.iter().enumerate().find(|(_, buf)| {
            self.previews
                .get(&buf.identity())
                .is_some_and(|(open, _)| open == path)
        }) else {
            return;
        };
        let placeholder = buf.path.is_none();
        if self.previews.remove(&buf.identity()).is_some() && placeholder {
            self.close_at(index, &mut Ctx::new(), false);
        }
    }

    /// Opens a read-only buffer (a diff or other generated text) as a new sub-tab. `language`
    /// is an extension such as `diff` for highlighting.
    pub fn open_scratch(&mut self, title: &str, text: &str, language: Option<&str>) {
        let mut buf = Buffer::from_text(None, text);
        buf.title = Some(title.to_string());
        buf.read_only = true;
        buf.language = language.and_then(Language::from_extension);
        self.insert_after_active(buf);
        self.read_only_warned = false;
    }

    /// Replaces the diagnostics of the active buffer: a draft's own, since no language server
    /// reports on it. They are underlined, and the one under the cursor shows in the status line.
    pub fn set_diagnostics(&mut self, diagnostics: Vec<robotou_core::Diagnostic>) {
        if let Some(buf) = self.buffers.get_mut(self.active) {
            buf.diagnostics = diagnostics;
        }
    }

    /// Highlights the active buffer as `language` (a draft has no file name to judge by).
    pub fn set_language(&mut self, language: Language) {
        if let Some(buf) = self.buffers.get_mut(self.active) {
            buf.language = Some(language);
        }
    }

    /// A writable, pathless draft owned and persisted by an embedding pane (for example SQL).
    /// This does not open files, start language servers or create an undo entry.
    pub fn draft(title: &str, text: &str) -> Self {
        Self::draft_at(title, text, 0)
    }

    /// Open an embedded draft at a character index in this exact text revision.
    pub fn draft_at(title: &str, text: &str, cursor: usize) -> Self {
        let mut pane = Self::new();
        pane.embedded = true;
        let mut buffer = Buffer::from_text(None, text);
        if cursor > 0 && cursor <= buffer.rope.len_chars() {
            buffer.move_to(buffer.pos_at(cursor), false);
        }
        buffer.title = Some(title.to_owned());
        buffer.language = Path::new(title)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(Language::from_extension);
        pane.insert_after_active(buffer);
        pane
    }

    /// Update a standalone draft in place without adopting another editor's view.
    pub fn sync_draft(&mut self, text: &str) -> Result<bool, buffer::EditRefused> {
        let buf = self
            .buffers
            .get_mut(self.active)
            .ok_or(buffer::EditRefused)?;
        if !self.embedded || buf.path.is_some() {
            return Err(buffer::EditRefused);
        }
        buf.apply_peer_text(text)
    }

    /// Only scratch diffs accept draft shortcuts. Editable patch files keep normal typing.
    pub fn is_diff_tab(&self) -> bool {
        self.active_buffer().is_some_and(|b| {
            b.read_only && b.path.is_none() && matches!(b.language, Some(Language::Diff))
        })
    }

    /// Read the displayed diff, never a newer working tree or a wider selection.
    pub fn diff_for_agent(&self, limit: usize) -> Result<(String, String), String> {
        let b = self
            .active_buffer()
            .filter(|_| self.is_diff_tab())
            .ok_or_else(|| t!("Open a read-only diff first."))?;
        if b.cursor_count() > 1 {
            return Err(t!("Use a single selection to quote a diff."));
        }
        let title = b.title.as_deref().unwrap_or_default();
        let mut label = title.strip_prefix("diff: ").unwrap_or(title).to_owned();
        let text = if let Some((from, to)) = b.selection() {
            let (first, last) = b.line_range();
            label.push_str(&format!(" · L{}–{}", first + 1, last + 1));
            b.rope.slice(b.char_index(from)..b.char_index(to))
        } else {
            b.rope.slice(..)
        };
        if text.len_bytes() > limit {
            return Err(t!(
                "Diff exceeds {kb} KiB. Select fewer lines.",
                kb = limit / 1024
            ));
        }
        let text = text.to_string();
        if text.trim().is_empty() {
            return Err(t!("No diff text to add."));
        }
        Ok((label, text))
    }

    /// True when the active buffer is read-only.
    fn active_read_only(&self) -> bool {
        self.active_buffer().is_some_and(|b| b.read_only)
    }

    /// Starts one operation-scoped edit admission, or reports why the edit must not happen.
    fn edit_admission(&mut self, ctx: &mut Ctx) -> Option<buffer::DirtyTransition> {
        if self.active_read_only() {
            if !self.read_only_warned {
                self.read_only_warned = true;
                ctx.notify(t!("read-only"));
            }
            return None;
        }
        match self
            .buffers
            .get_mut(self.active)
            .map(Buffer::request_dirty_transition)
        {
            Some(Ok(admission)) => Some(admission),
            Some(Err(_)) => {
                ctx.notify(t!("file publication is finishing; try editing again"));
                None
            }
            None => None,
        }
    }

    fn refuse_read_only(&mut self, ctx: &mut Ctx) -> bool {
        if !self.active_read_only() {
            return false;
        }
        if !self.read_only_warned {
            self.read_only_warned = true;
            ctx.notify(t!("read-only"));
        }
        true
    }

    /// Do not discard deferred files whose server was unavailable at startup.
    pub fn empty_for_layout(&self) -> bool {
        self.buffers.is_empty() && self.unopened.is_empty() && !self.embedded
    }

    /// Reopen freshly fetched remote copies without making them local session files.
    pub fn restore_remote_position(
        &mut self,
        path: &Path,
        cursor: (usize, usize),
        scroll: (usize, usize),
    ) -> bool {
        if self.try_open(path).is_err() {
            return false;
        }
        let b = &mut self.buffers[self.active];
        b.remote_copy = true;
        Self::place_remote_cursor(b, cursor, scroll);
        true
    }

    /// Only clean, ordinary editor tabs can move between historical split groups.
    pub fn can_regroup_remote_tabs(&self) -> bool {
        !self.embedded
            && self.unopened.is_empty()
            && self.previews.is_empty()
            && !self.web_edit.has_bindings()
            && self.buffers.iter().all(|b| {
                b.remote_copy
                    && !b.read_only
                    && !b.dirty()
                    && !b.has_selection()
                    && !b.has_multiple_cursors()
            })
    }

    pub fn take_remote_tabs(&mut self) -> Vec<Buffer> {
        assert!(self.can_regroup_remote_tabs());
        self.active = 0;
        std::mem::take(&mut self.buffers)
    }

    pub fn insert_remote_tab(
        &mut self,
        mut buffer: Buffer,
        cursor: (usize, usize),
        scroll: (usize, usize),
    ) {
        Self::place_remote_cursor(&mut buffer, cursor, scroll);
        self.insert_after_active(buffer);
    }

    /// History may move a clean copy without replacing the buffer or its undo stack.
    pub fn reposition_synced_copy(
        &mut self,
        path: &Path,
        cursor: (usize, usize),
        scroll: (usize, usize),
    ) -> bool {
        let Some(b) = self
            .buffers
            .iter_mut()
            .find(|b| b.path.as_deref() == Some(path))
        else {
            return false;
        };
        if !b.remote_copy
            || b.read_only
            || b.dirty()
            || b.has_selection()
            || b.has_multiple_cursors()
        {
            return false;
        }
        Self::place_remote_cursor(b, cursor, scroll);
        true
    }

    fn place_remote_cursor(b: &mut Buffer, cursor: (usize, usize), scroll: (usize, usize)) {
        b.cursor = b.clamp(cursor);
        b.scroll = (
            scroll.0.min(b.line_count() - 1),
            scroll.1.min(b.line_len(b.cursor.0)),
        );
    }

    pub fn select_restored_file(&mut self, index: usize) {
        self.active = index.min(self.buffers.len().saturating_sub(1));
    }

    /// Rebuilds the open files from a saved state. Files that no longer exist are skipped.
    pub fn from_state(state: &Value) -> Self {
        let mut pane = EditorPane::new();
        let saved: SavedState = serde_json::from_value(state.clone()).unwrap_or_default();
        for file in &saved.files {
            if let Err(err) = pane.try_open(Path::new(&file.path)) {
                if err.no_server() {
                    pane.unopened.push(file.clone());
                }
                continue;
            }
            let index = pane.active;
            let buf = &mut pane.buffers[index];
            buf.cursor = buf.clamp((file.line, file.col));
            buf.scroll = (file.scroll_top, file.scroll_left);
        }
        if !pane.buffers.is_empty() {
            pane.active = saved.active.min(pane.buffers.len() - 1);
        }
        pane
    }

    /// Opens a file as a sub-tab, or switches to it when it is already open. The error text
    /// is ready to show to the user.
    pub fn open(&mut self, path: &Path) -> Result<(), String> {
        self.try_open(path).map_err(|err| {
            let name = file_name(path);
            t!("cannot open {name}: {err}", name, err)
        })
    }

    fn try_open(&mut self, path: &Path) -> Result<(), buffer::OpenError> {
        if let Some(index) = self.buffers.iter().position(|b| {
            b.path
                .as_deref()
                .is_some_and(|p| robotou_core::same_file(p, path))
        }) {
            self.previews.remove(&self.buffers[index].identity());
            self.active = index;
            return Ok(());
        }
        let mut buffer = Buffer::open(path)?;
        if self.select_preview(path) {
            self.previews.remove(&self.buffers[self.active].identity());
            buffer.set_dirty_path_hook(self.dirty_path_hook.clone());
            self.buffers[self.active] = buffer;
            self.request_marks(path);
            return Ok(());
        }
        self.unopened.retain(|f| Path::new(&f.path) != path);
        self.insert_after_active(buffer);
        self.request_marks(path);
        Ok(())
    }

    fn open_remote_batch(&mut self, paths: &[String], ctx: &mut Ctx) {
        for path in paths {
            match self.open(Path::new(path)) {
                Ok(()) => self.buffers[self.active].remote_copy = true,
                Err(message) => ctx.notify(message),
            }
        }
        let mut at = self.buffers.len();
        let mut ordered = Vec::new();
        for path in paths {
            if let Some(index) = self.buffers.iter().position(|buffer| {
                buffer
                    .path
                    .as_deref()
                    .is_some_and(|open| robotou_core::same_file(open, Path::new(path)))
            }) {
                at = at.min(index);
                ordered.push(self.buffers.remove(index));
            }
        }
        at = at.min(self.buffers.len());
        for (offset, buffer) in ordered.into_iter().enumerate() {
            self.buffers.insert(at + offset, buffer);
            self.active = at + offset;
        }
    }

    /// Reads the open file `path` from disk again, replacing its text, keeping the cursor where it
    /// can be. Refused while it has unsaved changes; a file that is not open is left alone.
    fn reload(&mut self, path: &Path) -> Result<(), String> {
        let Some(index) = self.buffers.iter().position(|b| {
            b.path
                .as_deref()
                .is_some_and(|p| robotou_core::same_file(p, path))
        }) else {
            return Ok(());
        };
        if self.buffers[index].dirty() {
            return Err(t!(
                "{path} has unsaved changes; not reloaded",
                path = path.display()
            ));
        }
        let mut fresh = Buffer::open(path)
            .map_err(|err| t!("cannot reload {path}: {err}", path = path.display(), err))?;
        let old = &self.buffers[index];
        fresh.remote_copy = old.remote_copy;
        fresh.read_only = old.read_only;
        fresh.inherit_reload_identity(old);
        fresh.set_dirty_path_hook(self.dirty_path_hook.clone());
        let last = fresh.line_count().saturating_sub(1);
        fresh.cursor = (old.cursor.0.min(last), 0);
        fresh.scroll = (old.scroll.0.min(last), 0);
        self.buffers[index] = fresh;
        self.request_marks(path);
        Ok(())
    }

    /// Follows a change of the open file `path` on disk (M8-3b's watch): reloaded when its text
    /// there differs and nothing here is unsaved, keeping the cursor; with unsaved changes it is
    /// left alone and said once. Robotou's own saves change nothing (the text is the same).
    fn follow_disk(&mut self, path: &Path, ctx: &mut Ctx) {
        let Some(index) = self.buffers.iter().position(|b| {
            b.path
                .as_deref()
                .is_some_and(|p| robotou_core::same_file(p, path))
        }) else {
            return;
        };
        // Gone or unreadable (being written, say): the next change says more.
        let Ok((on_disk, version)) = buffer::read_file(path) else {
            return;
        };
        let buffer = &mut self.buffers[index];
        if buffer.rope == on_disk.as_str() {
            let _ = buffer.take_from_disk(&on_disk, version);
            self.disk_warned.remove(path);
            return;
        }
        // As it was opened or last saved: what differs was typed here.
        if buffer.is_on_disk(version) {
            return;
        }
        if buffer.dirty() {
            if self.disk_warned.insert(path.to_path_buf()) {
                let name = file_name(path);
                ctx.notify(t!(
                    "{name} changed on disk; you have unsaved changes here",
                    name
                ));
            }
            return;
        }
        let (line, col) = buffer.cursor;
        if self.reload(path).is_ok() {
            let buffer = &mut self.buffers[index];
            let last = buffer.line_count().saturating_sub(1);
            let line = line.min(last);
            buffer.cursor = (line, col.min(buffer.line_len(line)));
            self.disk_warned.remove(path);
        }
    }

    /// A writable buffer candidate for an agent change, without changing pane state.
    fn agent_buffer_candidate(&self, path: &Path) -> Result<(Option<usize>, Buffer), String> {
        if let Some(index) = self.buffers.iter().position(|buffer| {
            buffer
                .path
                .as_deref()
                .is_some_and(|open| robotou_core::same_file(open, path))
        }) {
            if self.buffers[index].read_only {
                return Err(t!("{path} is read-only", path = path.display()));
            }
            return Ok((Some(index), Buffer::untitled()));
        }
        let buffer = match Buffer::open(path) {
            Ok(buffer) => buffer,
            Err(buffer::OpenError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Buffer::from_text(Some(path.to_path_buf()), "")
            }
            Err(error) => {
                return Err(t!(
                    "cannot open {name}: {err}",
                    name = path.display(),
                    err = error
                ))
            }
        };
        Ok((None, buffer))
    }

    fn insert_agent_buffer(&mut self, buffer: Buffer) -> usize {
        let at = if self.buffers.is_empty() {
            0
        } else {
            self.active + 1
        };
        self.buffers.insert(at, buffer);
        self.active = at;
        at
    }

    /// Applies an agent's exact edit to the text that is current when the editor opens the file.
    fn edit_text(
        &mut self,
        path: &Path,
        old_text: &str,
        new_text: &str,
        changed: &[usize],
        ctx: &mut Ctx,
    ) -> Result<(String, String), String> {
        let (index, candidate) = self.agent_buffer_candidate(path)?;
        let old = index.map_or_else(
            || candidate.rope.to_string(),
            |index| self.buffers[index].rope.to_string(),
        );
        let count = old.matches(old_text).count();
        if count != 1 {
            return Err(format!(
                "old_text occurs {count} times in {}; it must occur exactly once",
                path.display()
            ));
        }
        let new = old.replacen(old_text, new_text, 1);
        self.write_text(path, &new, changed, ctx)?;
        Ok((old, new))
    }

    /// Replaces the text of the file at `path` with `text` for an agent change: the buffer is opened
    /// (or created when the file does not exist yet), only the changed part is replaced, as one undo
    /// step, the file is saved and `changed` lines are flashed.
    fn write_text(
        &mut self,
        path: &Path,
        text: &str,
        changed: &[usize],
        ctx: &mut Ctx,
    ) -> Result<(), String> {
        let (existing, mut candidate) = self.agent_buffer_candidate(path)?;
        let old: Vec<char> = existing.map_or_else(
            || candidate.rope.to_string().chars().collect(),
            |index| self.buffers[index].rope.to_string().chars().collect(),
        );
        let new: Vec<char> = text.chars().collect();
        if old == new {
            let index = existing.unwrap_or_else(|| {
                candidate.set_dirty_path_hook(self.dirty_path_hook.clone());
                self.insert_agent_buffer(candidate)
            });
            self.buffers[index].flash_lines(changed.to_vec());
            return Ok(());
        }
        let shortest = old.len().min(new.len());
        let prefix = (0..shortest).take_while(|&i| old[i] == new[i]).count();
        let suffix = (0..shortest - prefix)
            .take_while(|&i| old[old.len() - 1 - i] == new[new.len() - 1 - i])
            .count();
        let old_end = old.len() - suffix;
        let new_end = new.len() - suffix;
        let piece: String = new[prefix..new_end].iter().collect();
        let (index, _admission) = match existing {
            Some(index) => {
                let admission = self.buffers[index]
                    .request_dirty_transition()
                    .map_err(|_| t!("file publication is finishing; try editing again"))?;
                (index, admission)
            }
            None => {
                candidate.set_dirty_path_hook(self.dirty_path_hook.clone());
                let admission = candidate
                    .request_dirty_transition()
                    .map_err(|_| t!("file publication is finishing; try editing again"))?;
                (self.insert_agent_buffer(candidate), admission)
            }
        };
        // Admission precedes flushing too: a refused agent operation leaves pending LSP changes
        // untouched. The successful replacement itself reuses this admission.
        self.flush_lsp(ctx);
        let buf = &mut self.buffers[index];
        buf.replace_char_ranges(&[(prefix..old_end, piece)])
            .map_err(|_| t!("file publication is finishing; try editing again"))?;
        buf.save(false)
            .map_err(|err| t!("save failed: {err}", err))?;
        if buf.lsp_opened() {
            ctx.lsp_sync(DocSync::Save {
                path: path.to_path_buf(),
            });
        }
        self.request_marks(path);
        self.buffers[index].flash_lines(changed.to_vec());
        Ok(())
    }

    /// Inserts pasted text at the cursor, replacing the selection.
    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.with_buf(|b| b.insert_text(text));
    }

    /// Puts `text` on the clipboard, which every pane shares, and says where it went.
    pub fn copy_to_clipboard(&mut self, text: &str) -> Copied {
        self.clipboard.set(text)
    }

    /// Pin the source tab until its external visual editor releases it.
    pub fn set_visual_edit(&mut self, id: u64, active: bool) {
        if active {
            self.visual_edits.insert(id);
        } else {
            self.visual_edits.remove(&id);
        }
    }

    /// The active buffer, if any file is open.
    pub fn active_buffer(&self) -> Option<&Buffer> {
        self.buffers.get(self.active)
    }

    /// All open buffers in sub-tab order.
    pub fn buffers(&self) -> &[Buffer] {
        &self.buffers
    }

    /// Only ordinary editor tabs can be backed up. Embedded editors (SQL, settings,
    /// peer views) and generated text have separate owners. The host must map
    /// opted-in remote copies to the active workspace's real relative paths.
    pub fn checkpoint_buffers(&self, include_remote: bool) -> impl Iterator<Item = &Buffer> {
        self.buffers.iter().filter(move |buf| {
            !self.embedded
                && buf.dirty()
                && (include_remote || !buf.remote_copy)
                && !buf.read_only
                && buf.title.is_none()
        })
    }

    /// Active ordinary untitled tab, never an embedding pane's pathless draft.
    pub fn untitled_tab(&self) -> Option<&Buffer> {
        self.active_buffer().filter(|buf| {
            !self.embedded
                && buf.path.is_none()
                && buf.title.is_none()
                && !buf.remote_copy
                && !buf.read_only
        })
    }

    /// First save of an untitled tab; the host checks the workspace and reserves the path.
    pub fn save_untitled(&mut self, path: PathBuf, ctx: &mut Ctx) -> Result<(), String> {
        if self.untitled_tab().is_none() {
            return Err(t!("Select an untitled editor tab first."));
        }
        self.buffers[self.active]
            .save_untitled(path.clone())
            .map_err(|err| match err {
                buffer::SaveError::Conflict(_) => t!("File already exists"),
                buffer::SaveError::Io(err) => t!("save failed: {err}", err),
            })?;
        self.request_marks(&path);
        ctx.notify(t!("saved {path}", path = path.display()));
        ctx.file_saved(path);
        Ok(())
    }

    /// `name  Ln 3, Col 7` for the active buffer; empty when nothing is open.
    pub fn cursor_info(&self) -> String {
        match self.active_buffer() {
            Some(buf) => format!("{}  {}", buf.name(), cursor_position(buf)),
            None => String::new(),
        }
    }

    /// Adds a new buffer as the tab to the right of the active one (or first, when none is open)
    /// and makes it active.
    fn insert_after_active(&mut self, mut buf: Buffer) {
        buf.set_dirty_path_hook(self.dirty_path_hook.clone());
        let at = if self.buffers.is_empty() {
            0
        } else {
            self.active + 1
        };
        self.buffers.insert(at, buf);
        self.active = at;
    }

    /// Makes the tab at `index` the active one. Clears the pending close confirmation.
    fn activate(&mut self, index: usize) {
        if index >= self.buffers.len() {
            return;
        }
        self.close_popups();
        self.active = index;
    }

    /// Moves to the tab `delta` places along, wrapping around.
    fn step_tab(&mut self, delta: i64) {
        let count = self.buffers.len() as i64;
        if count > 0 {
            let index = (self.active as i64 + delta).rem_euclid(count) as usize;
            self.activate(index);
        }
    }

    fn with_buf(&mut self, f: impl FnOnce(&mut Buffer)) {
        if let Some(buf) = self.buffers.get_mut(self.active) {
            f(buf);
        }
    }

    /// `editor.revert`: takes the active file as it is on disk instead of the text here, which undo
    /// brings back.
    fn revert(&mut self, ctx: &mut Ctx) {
        let Some(_admission) = self.edit_admission(ctx) else {
            return;
        };
        let Some(path) = self.active_buffer().and_then(|b| b.path.clone()) else {
            return ctx.notify(t!("untitled file: nothing on disk to take"));
        };
        let name = file_name(&path);
        match buffer::read_file(&path) {
            Ok((text, version)) => {
                let mut applied = Ok(());
                self.with_buf(|b| applied = b.take_from_disk(&text, version));
                if applied.is_err() {
                    return ctx.notify(t!("file publication is finishing; try editing again"));
                }
                self.disk_warned.remove(&path);
                self.request_marks(&path);
                ctx.notify(t!("{name}: as on disk; undo brings yours back", name));
            }
            Err(err) => ctx.notify(t!("cannot open {name}: {err}", name, err)),
        }
    }

    /// `editor.save`, or with `over` `editor.overwrite`: saves the active file, also over changes
    /// another program made to it.
    fn save(&mut self, over: bool, ctx: &mut Ctx) {
        if self.buffers.get(self.active).is_none() {
            return;
        }
        if self.active_read_only() {
            ctx.notify(t!("read-only: cannot save"));
            return;
        }
        if !over && self.untitled_tab().is_some() {
            ctx.run("editor.save_new", vec![]);
            return;
        }
        // The servers must see the text that is written, so the pending edits go first.
        self.flush_lsp(ctx);
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return;
        };
        match buf.path.clone() {
            None => ctx.notify(t!("untitled file: no file name to save to")),
            Some(path) => match buf.save(over) {
                Ok(()) => {
                    self.disk_warned.remove(&path);
                    ctx.notify(t!("saved {path}", path = path.display()));
                    if buf.lsp_opened() {
                        ctx.lsp_sync(DocSync::Save { path: path.clone() });
                    }
                    ctx.file_saved(path.clone());
                    self.request_marks(&path);
                }
                Err(err) => ctx.alert(t!("save failed: {err}", err)),
            },
        }
    }

    fn copy(&mut self) {
        if let Some(buf) = self.buffers.get(self.active) {
            let copy = EditorCopy {
                text: buf.copy_text(),
                parts: buf.copy_parts(),
                cursor_count: buf.cursor_count(),
                whole_line: !buf.has_selection(),
            };
            self.clipboard.set_editor(copy);
        }
    }

    fn cut(&mut self) {
        if let Some(buf) = self.buffers.get_mut(self.active) {
            let whole_line = !buf.has_selection();
            let parts = buf.copy_parts();
            let cursor_count = buf.cursor_count();
            let text = buf.cut_text();
            self.clipboard.set_editor(EditorCopy {
                text,
                parts,
                cursor_count,
                whole_line,
            });
        }
    }

    fn paste(&mut self) {
        let Some((text, copied)) = self.clipboard.get_editor() else {
            return;
        };
        self.with_buf(|buffer| {
            let split = copied.as_ref().filter(|copy| {
                copy.cursor_count == buffer.cursor_count()
                    && copy.parts.len() == buffer.cursor_count()
                    && copy.text.split_terminator('\n').count() == buffer.cursor_count()
            });
            if let Some(copy) = split {
                let inserted = if copy.whole_line && !buffer.has_selection() {
                    buffer.insert_texts_at_line_starts(&copy.parts)
                } else {
                    buffer.insert_texts(&copy.parts)
                };
                if inserted {
                    return;
                }
            }
            if copied.as_ref().is_some_and(|copy| copy.whole_line) && !buffer.has_selection() {
                buffer.move_to_line_start();
            }
            buffer.insert_text(&text);
        });
    }

    fn cursor_command(&mut self, action: impl FnOnce(&mut Buffer) -> bool, ctx: &mut Ctx) {
        self.close_popups();
        self.snippet = None;
        let mut accepted = true;
        self.with_buf(|buffer| accepted = action(buffer));
        if !accepted {
            ctx.notify(t!("at most {count} cursors", count = buffer::MAX_CURSORS));
        }
    }

    fn undo(&mut self) {
        self.with_buf(|buffer| {
            let _ = buffer.undo();
        });
    }

    fn redo(&mut self) {
        self.with_buf(|buffer| {
            let _ = buffer.redo();
        });
    }

    /// Closes the tab at `index`. A dirty buffer is asked about in the confirm box first,
    /// unless `confirmed`. The active tab stays on the same buffer, or the one that moved into
    /// its place.
    fn close_at(&mut self, index: usize, ctx: &mut Ctx, confirmed: bool) {
        let Some(buf) = self.buffers.get(index) else {
            return;
        };
        if self.visual_edits.contains(&buf.identity()) {
            ctx.notify(t!("Close the visual editor with Esc first."));
            return;
        }
        if buf.dirty() && !confirmed {
            let item = buf
                .path
                .as_ref()
                .map_or_else(|| buf.name(), |p| p.display().to_string());
            ctx.confirm(robotou_core::Confirm {
                title: t!("Close {name} without saving?", name = buf.name()),
                message: t!("It has unsaved changes; closing the tab loses them."),
                items: vec![item],
                yes: t!("Close and discard"),
                command: "editor.close_tab".into(),
                args: vec![index.to_string()],
            });
            return;
        }
        let removed = self.buffers.remove(index);
        self.previews.remove(&removed.identity());
        if let Some(path) = removed.path.clone().filter(|_| removed.lsp_opened()) {
            ctx.lsp_sync(DocSync::Close { path });
        }
        if index < self.active {
            self.active -= 1;
        }
        if self.active >= self.buffers.len() {
            self.active = self.buffers.len().saturating_sub(1);
        }
    }

    /// Keys taken by an open bar or popup before bindings. Esc with several cursors goes first:
    /// it closes the popups and keeps only the main cursor, as before bars took their keys.
    fn priority_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.code == KeyCode::Esc
            && self
                .active_buffer()
                .is_some_and(Buffer::has_multiple_cursors)
        {
            self.close_popups();
            self.with_buf(|buffer| {
                buffer.clear_extra_cursors();
            });
            return Handled::Yes;
        }
        if self.hover.is_some() && self.hover_key(key) {
            return Handled::Yes;
        }
        if let Some(handled) = self.language_popup_key(key, ctx) {
            return handled;
        }
        if self.goto.is_some() {
            return self.goto_key(key, ctx).unwrap_or(Handled::No);
        }
        if self.find.open {
            return self.find_key(key, ctx).unwrap_or(Handled::No);
        }
        Handled::No
    }

    fn priority_paste(&mut self, text: &str) -> Handled {
        if let Some(rename) = self.rename.as_mut() {
            rename.extend(text.chars().filter(|c| !c.is_control()));
            return Handled::Yes;
        }
        if let Some(goto) = self.goto.as_mut() {
            goto.extend(text.chars().filter(|c| c.is_ascii_digit() || *c == ':'));
            return Handled::Yes;
        }
        if self.find.open {
            self.edit_field(|field| field.extend(text.chars().filter(|c| !c.is_control())));
            return Handled::Yes;
        }
        Handled::No
    }

    /// Editing keys. Returns `No` for keys the editor does not use, such as Alt+arrows.
    fn key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if let Some(handled) = self.snippet_key(&key) {
            return handled;
        }
        let before = self.active_buffer().map_or(0, Buffer::version);
        let snippet = self.snippet_before();
        let handled = self.edit_key(key, ctx);
        self.snippet_after(snippet);
        self.after_key(&key, before, ctx);
        handled
    }

    /// The keys that edit or move in the text, after the bars and popups had their turn.
    fn edit_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.code == KeyCode::Char('a') && key.modifiers.is_empty() && self.is_diff_tab() {
            if key.kind == ratatui::crossterm::event::KeyEventKind::Press {
                ctx.run("agent.add_diff", vec![]);
            }
            return Handled::Yes;
        }
        if is_edit_key(&key) && self.refuse_read_only(ctx) {
            return Handled::Yes;
        }
        let _admission = if is_text_edit_key(&key) {
            let Some(admission) = self.edit_admission(ctx) else {
                return Handled::Yes;
            };
            Some(admission)
        } else {
            None
        };
        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let shift = mods.contains(KeyModifiers::SHIFT);
        let extend = shift;
        let is_z = matches!(key.code, KeyCode::Char('z' | 'Z'));
        if alt && !(shift && is_z) {
            return Handled::No;
        }
        let page = self.page_height.max(1) as isize;
        match key.code {
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'c' => self.copy(),
                'x' => self.cut(),
                'v' => self.paste(),
                'z' if shift => self.redo(),
                'z' => self.undo(),
                'y' => self.with_buf(Buffer::delete_lines),
                's' => self.save(false, ctx),
                'd' => self.with_buf(Buffer::duplicate_line),
                'a' => self.with_buf(Buffer::select_all),
                '/' | '_' => self.with_buf(Buffer::toggle_comment),
                _ => return Handled::No,
            },
            KeyCode::Char(c) => {
                if self.buffers.is_empty() {
                    return Handled::No;
                }
                if alt {
                    self.redo();
                } else {
                    self.with_buf(|b| b.insert_char(c));
                }
            }
            KeyCode::Enter => self.with_buf(Buffer::newline),
            KeyCode::Tab => self.with_buf(Buffer::tab),
            KeyCode::Backspace => self.with_buf(Buffer::backspace),
            KeyCode::Delete => self.with_buf(Buffer::delete),
            KeyCode::Esc => {
                if self
                    .active_buffer()
                    .is_some_and(Buffer::has_multiple_cursors)
                {
                    self.with_buf(|buffer| {
                        buffer.clear_extra_cursors();
                    });
                } else if self.active_buffer().is_some_and(Buffer::has_selection) {
                    self.with_buf(Buffer::clear_selection);
                } else {
                    return Handled::No;
                }
            }
            KeyCode::Left if ctrl => self.with_buf(|b| b.word_left(extend)),
            KeyCode::Right if ctrl => self.with_buf(|b| b.word_right(extend)),
            KeyCode::Left => self.with_buf(|b| b.move_left(extend)),
            KeyCode::Right => self.with_buf(|b| b.move_right(extend)),
            KeyCode::Up => self.with_buf(|b| b.move_vertical(-1, extend)),
            KeyCode::Down => self.with_buf(|b| b.move_vertical(1, extend)),
            KeyCode::PageUp => self.with_buf(|b| b.move_vertical(-page, extend)),
            KeyCode::PageDown => self.with_buf(|b| b.move_vertical(page, extend)),
            KeyCode::Home if ctrl => self.with_buf(|b| b.move_all_to((0, 0), extend)),
            KeyCode::End if ctrl => self.with_buf(|b| {
                let end = b.end_of_text();
                b.move_all_to(end, extend);
            }),
            KeyCode::Home => self.with_buf(|b| b.home(extend)),
            KeyCode::End => self.with_buf(|b| b.end(extend)),
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

/// Gutter marks of the buffer's file, or none for a buffer without one.
fn text_marks<'a>(
    marks: &'a HashMap<PathBuf, Vec<LineMark>>,
    buf: Option<&Buffer>,
) -> &'a [LineMark] {
    buf.and_then(|b| b.path.as_ref())
        .and_then(|path| marks.get(path))
        .map_or(&[], Vec::as_slice)
}

/// Keys that change text: typing, Enter, Tab, deletes, and the editing shortcuts. Movement,
/// copy, find and go-to keep working on read-only buffers.
fn is_text_edit_key(key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if ctrl => matches!(
            c.to_ascii_lowercase(),
            'v' | 'x' | 'y' | 'd' | '/' | '_' | 'z'
        ),
        KeyCode::Char(_) => !ctrl || alt,
        KeyCode::Enter | KeyCode::Tab | KeyCode::Backspace | KeyCode::Delete => true,
        _ => false,
    }
}

fn is_edit_key(key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if ctrl => matches!(
            c.to_ascii_lowercase(),
            'v' | 'x' | 'y' | 'd' | '/' | '_' | 's' | 'z'
        ),
        KeyCode::Char(_) => !ctrl || alt,
        KeyCode::Enter | KeyCode::Tab | KeyCode::Backspace | KeyCode::Delete => true,
        _ => false,
    }
}

/// Asks the app to show `url` in a new page tab of the browser (and to switch to the web tab).
pub(crate) fn open_in_browser(url: &str, ctx: &mut Ctx) {
    ctx.run("browser.new_tab", vec![url.to_string()]);
}

/// Lines the wheel moves the view by.
const WHEEL_LINES: usize = 3;

/// True for characters that make up a word for double-click selection.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl EditorPane {
    /// The text position under a cell of the pane's inner area, for the active buffer. Rows
    /// above the text (the find bar) count as the first text row, so a drag that leaves the top
    /// keeps extending. `None` when no buffer is open.
    fn text_pos_at(&self, column: u16, row: u16) -> Option<buffer::Pos> {
        let buf = self.buffers.get(self.active)?;
        let text_row = row.saturating_sub(self.head_rows()) as usize;
        let gutter = view::gutter_width(buf.line_count()) as usize;
        let x = (column as usize).saturating_sub(gutter) + buf.scroll.1;
        let line = (buf.scroll.0 + text_row).min(buf.line_count() - 1);
        Some((line, buf.col_at_display(line, x)))
    }

    /// The `http(s)://` URL that covers `pos` in the active buffer, if any.
    fn url_at(&self, pos: buffer::Pos) -> Option<String> {
        let buf = self.buffers.get(self.active)?;
        let (line, col) = pos;
        let text: String = buf.line_chars(line).collect();
        find_url_at(&text, col)
    }

    /// Ctrl+Enter: opens the URL under the cursor in the browser.
    fn open_url_at_cursor(&self, ctx: &mut Ctx) {
        let Some(buf) = self.buffers.get(self.active) else {
            return;
        };
        match self.url_at(buf.cursor) {
            Some(url) => open_in_browser(&url, ctx),
            None => ctx.notify(t!("no URL under the cursor")),
        }
    }

    /// Selects the word under `pos`. Nothing is selected when `pos` is not on a word.
    /// The file or folder `from` was moved to `to`: a buffer of a file there takes the new path,
    /// so a save writes it there. The language servers close the old document and open the new.
    fn follow_move(&mut self, from: &Path, to: &Path, ctx: &mut Ctx) {
        if from == to {
            return;
        }
        let mut moved = false;
        for buf in &mut self.buffers {
            let Some(path) = buf.path.clone() else {
                continue;
            };
            let Ok(rest) = path.strip_prefix(from) else {
                continue;
            };
            let new = if rest.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rest)
            };
            if buf.lsp_opened() {
                ctx.lsp_sync(DocSync::Close { path });
            }
            buf.set_path(new);
            moved = true;
        }
        if moved {
            self.request_all_marks();
            self.flush_lsp(ctx);
        }
    }

    /// The file or folder `gone` was deleted: its files close. One with unsaved changes stays, the
    /// only place they are.
    fn close_removed(&mut self, gone: &Path, ctx: &mut Ctx) {
        // A code action on show may change the file, also from another file's list.
        self.actions = None;
        for index in (0..self.buffers.len()).rev() {
            let buf = &self.buffers[index];
            if !buf.dirty() && buf.path.as_ref().is_some_and(|p| p.starts_with(gone)) {
                self.close_popups();
                self.close_at(index, ctx, false);
            }
        }
    }

    /// A triple click: the whole line, with its line break, so a drag or a copy takes lines.
    fn select_line_at(&mut self, pos: buffer::Pos) {
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return;
        };
        let (line, _) = buf.clamp(pos);
        buf.move_to((line, 0), false);
        if line + 1 < buf.line_count() {
            buf.move_to((line + 1, 0), true);
        } else {
            let end = buf.line_chars(line).count();
            buf.move_to((line, end), true);
        }
    }

    fn select_word_at(&mut self, pos: buffer::Pos) {
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return;
        };
        let (line, col) = buf.clamp(pos);
        let chars: Vec<char> = buf.line_chars(line).collect();
        if col >= chars.len() || !is_word_char(chars[col]) {
            buf.move_to((line, col), false);
            return;
        }
        let start = (0..col)
            .rev()
            .take_while(|&i| is_word_char(chars[i]))
            .last()
            .unwrap_or(col);
        let end = (col..chars.len())
            .take_while(|&i| is_word_char(chars[i]))
            .last()
            .map_or(col, |i| i + 1);
        buf.move_to((line, start), false);
        buf.move_to((line, end), true);
    }

    /// Moves the view by the wheel. The cursor follows only when the view leaves it.
    fn wheel(&mut self, up: bool) {
        let height = self.page_height.max(1);
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return;
        };
        let last = buf.line_count() - 1;
        buf.scroll.0 = if up {
            buf.scroll.0.saturating_sub(WHEEL_LINES)
        } else {
            (buf.scroll.0 + WHEEL_LINES).min(last)
        };
        let top = buf.scroll.0;
        let bottom = (top + height - 1).min(last);
        let (line, col) = buf.cursor;
        if line < top || line > bottom {
            buf.cursor = buf.clamp((line.clamp(top, bottom), col));
        }
    }
}

impl Pane for EditorPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        if self.embedded {
            return Vec::new();
        }
        vec![
            Tool::new("◫", "pane.split_right", "Split right"),
            Tool::new("⬒", "pane.split_down", "Split down"),
        ]
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Editor
    }

    fn title(&self) -> String {
        match self.active_buffer() {
            Some(buf) if buf.dirty() => "editor ●".to_string(),
            _ => "editor".to_string(),
        }
    }

    /// The name of the active file, with the dirty dot; the tab strip shows the names, so the
    /// pane title is only the label.
    fn status_title(&self) -> String {
        match self.active_buffer() {
            None => "editor".to_string(),
            Some(buf) if buf.dirty() => format!("{} ●", buf.name()),
            Some(buf) => buf.name(),
        }
    }

    fn shows_welcome(&self) -> bool {
        self.buffers.is_empty()
    }

    fn sub_tab_count(&self) -> usize {
        self.buffers.len()
    }
    fn file_tab_at(&self, column: Option<u16>) -> Option<(usize, u64)> {
        use robotou_core::tabstrip::Click;
        if self.strip_rows() == 0 {
            return None;
        }
        let index = match column {
            Some(x) => match self
                .strip()
                .click(self.strip_width, self.strip_offset, x.into())?
            {
                Click::Tab(i) | Click::Close(i) => i,
                _ => return None,
            },
            None => self.active,
        };
        Some((index, self.buffers.get(index)?.identity()))
    }
    fn active_sub_tab(&self) -> usize {
        self.active
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if let Some(p) = self.preview_mut() {
            return p.set_scrollbar(part, first);
        }
        match part {
            robotou_core::ScrollbarPart::Editor
            | robotou_core::ScrollbarPart::SqlDraft
            | robotou_core::ScrollbarPart::SettingsEditor => {
                let Some(buf) = self.buffers.get_mut(self.active) else {
                    return;
                };
                buf.scroll.0 = first.min(buf.line_count().saturating_sub(self.page_height.max(1)));
                self.keep_scroll = true;
            }
            robotou_core::ScrollbarPart::Hover => {
                if let Some(hover) = &mut self.hover {
                    hover.scroll = first;
                }
            }
            robotou_core::ScrollbarPart::Completion => {
                if let Some(completion) = &mut self.completion {
                    completion.top = first.min(completion.shown.len().saturating_sub(1));
                }
            }
            robotou_core::ScrollbarPart::CodeActions => {
                if let Some(actions) = &mut self.actions {
                    actions.top = first.min(actions.items.len().saturating_sub(1));
                }
            }
            _ => {}
        }
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Screen,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        if self.buffers.get(self.active).is_none() {
            view::welcome(area, screen, &self.workspace_key);
            return;
        }
        // Row 0 is the tab strip; the bars and the text are below it.
        let strip_height = self.strip_rows().min(area.height);
        let strip_area = Rect {
            height: strip_height,
            ..area
        };
        self.draw_strip(strip_area, screen);
        let area = Rect {
            y: area.y + strip_height,
            height: area.height - strip_height,
            ..area
        };
        if let Some(preview) = self.preview_mut() {
            preview.render(area, screen, focused, scrollbars);
            return;
        }
        if self.buffers[self.active].with_book(|b, _| {
            if b.raw {
                return false;
            }
            b.render(area, screen, focused, scrollbars);
            true
        }) == Some(true)
        {
            return;
        }
        let wanted_bar = self.bar_rows();
        let bar = if wanted_bar > area.height.saturating_sub(1) {
            // In a short pane, do not preserve a text row at the cost of hiding the active
            // find/replace field. The bar remains clipped to this pane's own rectangle.
            wanted_bar.min(area.height)
        } else {
            wanted_bar
        };
        let bar_area = Rect {
            height: bar,
            ..area
        };
        let text_area = Rect {
            y: area.y + bar,
            height: area.height - bar,
            ..area
        };
        self.refresh_matches();
        let selection = self.selection_range();
        let caret = self.caret_char();
        let current = find::current_index(&self.find.matches, selection.as_ref(), caret);
        let git = text_marks(&self.git_marks, self.buffers.get(self.active));
        let active_path = self.buffers.get(self.active).and_then(|b| b.path.clone());
        let breakpoints: &[(usize, bool)] = active_path
            .as_ref()
            .and_then(|p| self.debug_marks.breakpoints.get(p))
            .map_or(&[], Vec::as_slice);
        let stopped = match (&self.debug_marks.stopped_at, &active_path) {
            (Some((at, line)), Some(path)) if at == path => Some(*line),
            _ => None,
        };
        let content_id = self.buffers[self.active].scroll_content.get();
        let total = self.buffers[self.active].line_count();
        let position = robotou_core::ScrollPosition::new(
            total,
            text_area.height as usize,
            self.buffers[self.active].scroll.0,
        );
        let content_area =
            robotou_core::scrollbar::content_area(text_area, position.total > position.shown);
        let text = &mut self.buffers[self.active];
        let gutter = view::gutter_width(text.line_count());
        let width = (content_area.width as usize)
            .saturating_sub(gutter as usize)
            .max(1);
        let height = content_area.height as usize;
        self.page_height = height.max(1);
        if !self.keep_scroll {
            text.ensure_visible(height, width);
        }
        let first = text.scroll.0;
        text.refresh_highlights(first, first + height.max(1) - 1);
        let text: &Buffer = text;
        let marks = view::Marks {
            matches: &self.find.matches,
            current,
        };
        let decor = view::Decor {
            git,
            diagnostics: &text.diagnostics,
            flash: text.flashing(),
            breakpoints,
            stopped,
        };
        view::draw(
            content_area,
            screen,
            text,
            text.highlight_spans(),
            marks,
            decor,
            focused,
        );
        if let Some(hover) = self.hover.as_mut() {
            let (line, col) = hover.at.unwrap_or(text.cursor);
            let x = content_area.x
                + gutter
                + text.display_col(line, col).saturating_sub(text.scroll.1) as u16;
            let y = content_area.y + line.saturating_sub(text.scroll.0) as u16;
            view::hover_popup(
                content_area,
                screen,
                (x, y),
                &hover.text,
                &mut hover.scroll,
                focused,
                self.hover_content.get(),
                scrollbars,
            );
        }
        let final_first = text.scroll.0;
        self.draw_popups(content_area, screen, focused, scrollbars);
        if let Some(region) = robotou_core::scrollbar::draw(
            text_area,
            robotou_core::ScrollPosition::new(total, height, final_first),
            robotou_core::ScrollbarPart::Editor,
            content_id,
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
        if bar > 0 {
            self.draw_bar(bar_area, screen);
        }
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        self.keep_scroll = false;
        let presses = matches!(
            ev.kind,
            MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        );
        if self.buffers.get(self.active).is_none() {
            // The welcome page: its start actions are clickable.
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                if let Some(command) = view::welcome_action(ev.row) {
                    ctx.run(command, Vec::new());
                    return Handled::Yes;
                }
            }
            return Handled::No;
        }
        if ev.row == 0 && presses && self.strip_rows() > 0 {
            return self.strip_mouse(ev, ctx);
        }
        let rows = self.strip_rows();
        if let Some(preview) = self.preview_mut() {
            return preview.handle_mouse(
                MouseEvent {
                    row: ev.row.saturating_sub(rows),
                    ..ev
                },
                ctx,
            );
        }
        if self.notebook_mouse(
            MouseEvent {
                row: ev.row.saturating_sub(rows),
                ..ev
            },
            ctx,
        ) {
            return Handled::Yes;
        }
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if u32::from(ev.row) < u32::from(self.head_rows()) {
                    return Handled::No;
                }
                self.close_popups();
                let Some(pos) = self.text_pos_at(ev.column, ev.row) else {
                    return Handled::No;
                };
                if ev.modifiers.contains(KeyModifiers::ALT) {
                    let mut accepted = true;
                    if let Some(buffer) = self.buffers.get_mut(self.active) {
                        accepted = buffer.toggle_extra_cursor(pos);
                    }
                    self.snippet = None;
                    if !accepted {
                        ctx.notify(t!("at most {count} cursors", count = buffer::MAX_CURSORS));
                    }
                    return Handled::Yes;
                }
                if ev.modifiers.contains(KeyModifiers::CONTROL) {
                    if let Some(url) = self.url_at(pos) {
                        open_in_browser(&url, ctx);
                        return Handled::Yes;
                    }
                    // Ctrl+click on a name: where it is defined, as Ctrl+B.
                    if let Some(buf) = self.buffers.get_mut(self.active) {
                        buf.move_to(pos, false);
                    }
                    self.request_definition(ctx);
                    return Handled::Yes;
                }
                if ctx.triple_click() {
                    self.select_line_at(pos);
                } else if ctx.double_click() {
                    self.select_word_at(pos);
                } else if let Some(buf) = self.buffers.get_mut(self.active) {
                    buf.move_to(pos, false);
                }
            }
            // A right click moves the cursor there, unless it is in the selection, which the
            // right-click menu then works on.
            MouseEventKind::Down(MouseButton::Right) => {
                if u32::from(ev.row) < u32::from(self.head_rows()) {
                    return Handled::No;
                }
                self.close_popups();
                let Some(pos) = self.text_pos_at(ev.column, ev.row) else {
                    return Handled::No;
                };
                if let Some(buf) = self.buffers.get_mut(self.active) {
                    let inside = buf
                        .selection()
                        .is_some_and(|(start, end)| start <= pos && pos < end);
                    if !inside {
                        buf.move_to(pos, false);
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(pos) = self.text_pos_at(ev.column, ev.row) else {
                    return Handled::No;
                };
                if let Some(buf) = self.buffers.get_mut(self.active) {
                    buf.move_to(pos, true);
                }
            }
            MouseEventKind::ScrollUp => self.wheel(true),
            MouseEventKind::ScrollDown => self.wheel(false),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn pointer_rest(&mut self, column: u16, row: u16, ctx: &mut Ctx) {
        let Some(buf) = self.buffers.get(self.active) else {
            return;
        };
        if row < self.head_rows() || buf.path.is_none() {
            return;
        }
        let gutter = view::gutter_width(buf.line_count());
        if column < gutter {
            return;
        }
        let Some(pos) = self.text_pos_at(column, row) else {
            return;
        };
        // On a name only: not past the end of a line or below the last one.
        let on_word = buf.line_chars(pos.0).nth(pos.1).is_some_and(is_word_char)
            && usize::from(row - self.head_rows()) + buf.scroll.0 < buf.line_count();
        if on_word {
            self.request_hover_at(pos, ctx);
        }
    }

    fn pointer_left(&mut self) -> bool {
        self.leave_pointer_hover()
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if let Some(preview) = self.preview_mut() {
            return preview.handle_key(key, ctx);
        }
        self.keep_scroll = false;
        if self.buffers.is_empty() {
            return Handled::No;
        }
        if let Some(result) = self.notebook_key(key, ctx) {
            return result;
        }
        self.hover = None;
        self.key(key, ctx)
    }

    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.buffers.is_empty() {
            return Handled::No;
        }
        if let Some(preview) = self.preview_mut() {
            return preview.popup_key(key, ctx);
        }
        if self.book().is_some_and(|b| b.editor.is_some()) {
            let mut handled = Handled::No;
            self.buffers[self.active]
                .with_book(|b, buf| b.edit(buf, ctx, |ed, ctx| handled = ed.popup_key(key, ctx)));
            return handled;
        }
        self.priority_key(key, ctx)
    }

    fn popup_paste(&mut self, text: &str, ctx: &mut Ctx) -> Handled {
        if self.buffers.is_empty() {
            return Handled::No;
        }
        if let Some(preview) = self.preview_mut() {
            preview.popup_paste(text, ctx);
            return Handled::Yes;
        }
        if self.book().is_some_and(|b| !b.raw) {
            self.notebook_command("editor.insert_text", &[text.to_owned()], ctx);
            return Handled::Yes;
        }
        self.priority_paste(text)
    }

    fn handle_event(&mut self, ev: &PaneEvent, ctx: &mut Ctx) {
        if matches!(ev, PaneEvent::FilesChanged(_)) {
            for (_, p) in self.previews.values_mut() {
                p.handle_event(ev, ctx);
            }
        }
        match ev {
            PaneEvent::SubTab(step) => self.step_tab(i64::from(*step)),
            PaneEvent::NewSubTab => {
                self.close_popups();
                self.insert_after_active(Buffer::untitled());
            }
            PaneEvent::CloseSubTab => {
                self.close_popups();
                self.close_at(self.active, ctx, false);
            }
            PaneEvent::GitStatus(_) => self.request_all_marks(),
            PaneEvent::Lsp(reply) => self.lsp_reply(reply, ctx),
            PaneEvent::Locations { .. }
            | PaneEvent::FilesChanged(_)
            | PaneEvent::AgentDraftAdd(_)
            | PaneEvent::AgentSendExpanded { .. }
            | PaneEvent::AgentToolResult { .. }
            | PaneEvent::AgentPreview { .. }
            | PaneEvent::Debug(_)
            | PaneEvent::Sessions(_)
            | PaneEvent::SessionsEnded(_)
            | PaneEvent::DeleteGroupChecked { .. }
            | PaneEvent::DeleteEntryChecked { .. }
            | PaneEvent::WorkspaceFileOperationInterrupted { .. }
            | PaneEvent::WorkspaceFileOperationFinished { .. }
            | PaneEvent::ReplaceApplying
            | PaneEvent::ReplaceResults { .. } => {}
            PaneEvent::DebugMarks(marks) => self.debug_marks = Arc::clone(marks),
            PaneEvent::Moved { from, to } => self.follow_move(from, to, ctx),
            PaneEvent::Removed(path) => self.close_removed(path, ctx),
        }
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let mut changed = false;
        for buf in &mut self.buffers {
            changed |= buf.with_book(|b, buf| b.tick(buf, ctx)).unwrap_or(false);
        }
        self.flush_lsp(ctx);
        self.tick() || changed
    }

    fn tick(&mut self) -> bool {
        let mut changed = false;
        for (_, p) in self.previews.values_mut() {
            changed |= p.tick();
        }
        while let Ok((path, marks)) = self.mark_rx.try_recv() {
            self.git_marks.insert(path, marks);
            changed = true;
        }
        for buf in &mut self.buffers {
            // A highlight is drawn until it runs out, so the screen is redrawn until then.
            changed |= buf.expire_flash() || !buf.flashing().is_empty();
        }
        changed
    }

    fn menu(&self) -> Vec<MenuItem> {
        if let Some(p) = self.preview() {
            return p.menu();
        }
        if let Some(menu) = self.notebook_menu() {
            return menu;
        }
        [
            ("b", "save", "editor.save"),
            ("d", "duplicate line", "editor.duplicate_line"),
            ("c", "toggle comment", "editor.toggle_comment"),
            ("n", "next matching cursor", "editor.cursor_next_match"),
            ("o", "remove last cursor", "editor.cursor_remove_last"),
            ("p", "all matching cursors", "editor.cursor_all_matches"),
            ("Ctrl+Z", "undo", "editor.undo"),
            ("Ctrl+Shift+Z", "redo", "editor.redo"),
            ("i", "find", "editor.find"),
            ("x", "replace", "editor.replace"),
            ("m", "go to line", "editor.goto_line"),
            ("y", "usages", "lsp.references"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.to_string(),
            label: label.to_string(),
            command: CommandId::from(command),
        })
        .collect()
    }

    fn context_menu(&self) -> Vec<MenuItem> {
        if self.buffers.is_empty() {
            return Vec::new();
        }
        if let Some(menu) = self.notebook_menu() {
            return menu;
        }
        if self.is_diff_tab() {
            let action = if self.active_buffer().is_some_and(Buffer::has_selection) {
                "Add selected diff to Agent draft"
            } else {
                "Add entire diff to Agent draft"
            };
            return [
                ("a", action, "agent.add_diff"),
                ("Ctrl+C", "copy", "editor.copy"),
                ("Ctrl+A", "select all", "editor.select_all"),
                ("i", "find", "editor.find"),
                ("t", "File tabs…", "editor.file_tabs"),
            ]
            .into_iter()
            .map(|(key, label, command)| MenuItem {
                key: key.into(),
                label: label.into(),
                command: command.into(),
            })
            .collect();
        }
        let mut entries = vec![
            ("Ctrl+X", "cut", "editor.cut"),
            ("Ctrl+C", "copy", "editor.copy"),
            ("Ctrl+V", "paste", "editor.paste"),
            ("Ctrl+A", "select all", "editor.select_all"),
            ("d", "go to definition", "lsp.goto_definition"),
            ("y", "usages", "lsp.references"),
            ("F2", "rename symbol", "lsp.rename"),
            ("q", "quick fix", "lsp.code_action"),
            ("f", "format", "lsp.format"),
            ("m", "toggle comment", "editor.toggle_comment"),
            ("Ctrl+Z", "undo", "editor.undo"),
            ("Ctrl+Shift+Z", "redo", "editor.redo"),
            ("t", "File tabs…", "editor.file_tabs"),
        ];
        if self
            .active_buffer()
            .is_some_and(|buffer| buffer.has_selection())
        {
            entries.insert(
                3,
                ("a", "Add selection to Agent draft", "agent.add_selection"),
            );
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

    /// What is under the cursor first (a selection, a problem, a name, unsaved text), then the
    /// usual keys. `>command` keys show the key the command is bound to.
    fn hints(&self) -> Vec<(String, String)> {
        if let Some(p) = self.preview() {
            return p.hints();
        }
        if let Some(hints) = self.notebook_hints() {
            return hints;
        }
        let mut out: Vec<(String, String)> = Vec::new();
        fn add(out: &mut Vec<(String, String)>, key: &str, label: &str) {
            if !out.iter().any(|(_, l)| l == label) {
                out.push((key.to_string(), label.to_string()));
            }
        }
        if let Some(buffer) = self.active_buffer() {
            let (line, col) = buffer.cursor;
            if self.is_diff_tab() {
                add(
                    &mut out,
                    "a",
                    if buffer.has_selection() {
                        "Add selected diff to Agent draft"
                    } else {
                        "Add entire diff to Agent draft"
                    },
                );
                add(&mut out, "Ctrl+C", "copy");
                add(&mut out, "Ctrl+F", "find");
                add(&mut out, ">subtab.prev|subtab.next", "files");
                return out;
            }
            if buffer.has_selection() {
                add(&mut out, "Ctrl+C", "copy");
                add(&mut out, "Ctrl+X", "cut");
                add(&mut out, "Ctrl+/", "comment");
            }
            let here = robotou_core::LspPos {
                line: line as u32,
                col: col as u32,
            };
            let problem = buffer.diagnostics.iter().find(|d| {
                // An empty range marks its line's place: the cursor on that line counts.
                let empty = d.range.start == d.range.end;
                d.range.start <= here
                    && (here < d.range.end || empty && here.line == d.range.start.line)
            });
            if let Some(problem) = problem {
                add(&mut out, ">lsp.code_action", "quick fix");
                let kind = match problem.severity {
                    robotou_core::Severity::Error => "error",
                    _ => "warning",
                };
                let first = problem.message.lines().next().unwrap_or_default();
                let text: String = first.chars().take(60).collect();
                out.push((kind.to_string(), text));
            }
            let on_name = buffer
                .line_text(line)
                .chars()
                .nth(col)
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if on_name && buffer.language.is_some() && buffer.path.is_some() {
                add(&mut out, ">lsp.goto_definition", "definition");
                add(&mut out, ">lsp.references", "usages");
            }
            if buffer.dirty() && !buffer.read_only {
                // The editor's own key, as are the usual ones below.
                add(&mut out, "Ctrl+S", "save");
            }
        }
        for (key, label) in [
            ("Ctrl+Z", "undo"),
            ("Ctrl+D", "dup"),
            ("Ctrl+/", "comment"),
            ("Ctrl+F", "find"),
            (">subtab.prev|subtab.next", "files"),
        ] {
            add(&mut out, key, label);
        }
        out
    }

    fn save_state(&self) -> Value {
        let files = self
            .buffers
            .iter()
            // Copies of remote files are not reopened from a session.
            .filter(|b| !b.read_only && !b.remote_copy)
            .filter_map(|b| {
                b.path.as_ref().map(|path| SavedFile {
                    path: path.to_string_lossy().into_owned(),
                    line: b.cursor.0,
                    col: b.cursor.1,
                    scroll_top: b.scroll.0,
                    scroll_left: b.scroll.1,
                })
            })
            .chain(self.unopened.iter().cloned())
            .collect::<Vec<_>>();
        // The active index counts only the files that are saved; untitled buffers are skipped.
        let before = self.buffers[..self.active.min(self.buffers.len())]
            .iter()
            .filter(|b| b.path.is_some() && !b.read_only && !b.remote_copy)
            .count();
        let active = before.min(files.len().saturating_sub(1));
        serde_json::to_value(SavedState { files, active }).unwrap_or(Value::Null)
    }

    fn selection_text(&self) -> Option<String> {
        self.active_buffer()?.selected_text()
    }

    fn selection_lines(&self) -> Option<(PathBuf, usize, usize)> {
        let buffer = self.active_buffer()?;
        let (start, end) = buffer.selection()?;
        Some((buffer.path.clone()?, start.0 + 1, end.0 + 1))
    }

    fn open_file_paths(&self) -> Vec<PathBuf> {
        self.buffers
            .iter()
            .filter_map(|b| {
                b.path.clone().or_else(|| {
                    self.previews
                        .get(&b.identity())
                        .map(|(path, _)| path.clone())
                })
            })
            .collect()
    }

    fn preview_selection(&self) -> Option<PathBuf> {
        self.previews
            .get(&self.active_buffer()?.identity())
            .map(|(path, _)| path.clone())
    }

    fn fullscreen_preview(&self) -> bool {
        self.preview().is_some_and(|view| view.fullscreen_preview())
    }

    fn set_preview_visible(&mut self, visible: bool) {
        let active = self.active_buffer().map(Buffer::identity);
        for (&id, (_, p)) in &mut self.previews {
            p.set_preview_visible(visible && Some(id) == active);
        }
    }

    fn active_file_operations(&self) -> Vec<PathBuf> {
        self.previews
            .values()
            .flat_map(|(_, p)| p.active_file_operations())
            .collect()
    }

    fn prepare_close_before(&mut self, deadline: std::time::Instant) {
        for (_, p) in self.previews.values_mut() {
            p.prepare_close_before(deadline);
        }
    }

    fn active_file(&self) -> Option<(PathBuf, usize)> {
        let buf = self.buffers.get(self.active)?;
        Some((
            buf.path.clone().or_else(|| self.preview_selection())?,
            buf.cursor.0 + 1,
        ))
    }

    fn open_file_text(&self, path: &Path) -> Option<String> {
        self.buffers
            .iter()
            .find(|b| {
                b.path
                    .as_deref()
                    .is_some_and(|p| robotou_core::same_file(p, path))
            })
            .map(|b| b.rope.to_string())
    }

    fn open_file_edit_epoch(&self, path: &Path) -> Option<u64> {
        self.buffers
            .iter()
            .find(|b| {
                b.path
                    .as_deref()
                    .is_some_and(|p| robotou_core::same_file(p, path))
            })
            .map(Buffer::edit_epoch)
    }

    fn unsaved_document_versions(&self) -> Vec<(PathBuf, u64, u64, usize)> {
        self.buffers
            .iter()
            .filter(|b| b.dirty())
            .filter_map(|b| {
                Some((
                    b.path.clone()?,
                    b.identity(),
                    b.edit_epoch(),
                    b.rope.len_bytes(),
                ))
            })
            .collect()
    }

    fn unsaved_document_text(&self, id: u64, epoch: u64) -> Option<String> {
        self.buffers
            .iter()
            .find(|b| b.dirty() && b.identity() == id && b.edit_epoch() == epoch)
            .map(|b| b.rope.to_string())
    }

    fn peer_documents(&self) -> Vec<(PathBuf, u64, u64, usize)> {
        self.buffers
            .iter()
            .filter(|b| !b.read_only && !b.remote_copy)
            .filter_map(|b| {
                Some((
                    b.path.clone()?,
                    b.identity(),
                    b.edit_epoch(),
                    b.rope.len_bytes(),
                ))
            })
            .collect()
    }

    fn peer_text(&self, id: u64) -> Option<String> {
        self.buffers
            .iter()
            .find(|b| b.identity() == id && b.path.is_some() && !b.remote_copy && !b.read_only)
            .map(|b| b.rope.to_string())
    }

    fn apply_peer_text(
        &mut self,
        path: &std::path::Path,
        expected_epoch: u64,
        text: &str,
        ctx: &mut robotou_core::Ctx,
    ) -> Option<Result<bool, String>> {
        let mut matches = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, buffer)| buffer.path.as_deref() == Some(path));
        let (index, _) = matches.next()?;
        if matches.next().is_some() {
            return Some(Err(t!(
                "more than one editor buffer is open at this exact path"
            )));
        }
        if text.len() as u64 > buffer::MAX_FILE_BYTES {
            return Some(Err(t!(
                "peer text is larger than the {limit} byte editor limit",
                limit = buffer::MAX_FILE_BYTES
            )));
        }
        let buffer = &self.buffers[index];
        if buffer.read_only {
            return Some(Err(t!("cannot apply peer text to a read-only buffer")));
        }
        let actual_epoch = buffer.edit_epoch();
        if actual_epoch != expected_epoch {
            return Some(Err(t!(
                "stale peer text: expected edit epoch {expected_epoch}, current epoch is {actual_epoch}",
                expected_epoch,
                actual_epoch
            )));
        }
        let changed = match self.buffers[index].apply_peer_text(text) {
            Ok(changed) => changed,
            Err(_) => {
                return Some(Err(t!(
                    "file publication is finishing; peer edit was refused"
                )))
            }
        };
        if changed {
            if index == self.active {
                self.close_popups();
                self.hover = None;
                self.pointer_hover = None;
                self.snippet = None;
            }
            self.flush_lsp(ctx);
        }
        Some(Ok(changed))
    }

    fn bind_web_document(
        &mut self,
        document: robotou_core::web_edit::DocumentRef,
        path: &Path,
    ) -> Option<Result<robotou_core::web_edit::DocumentSnapshot, String>> {
        Some(
            EditorPane::bind_web_document(self, document, path)
                .map_err(|error| format!("{error:?}")),
        )
    }

    fn has_web_document(&self, document: robotou_core::web_edit::DocumentRef) -> bool {
        self.web_document_is_open(document)
    }

    fn web_document_snapshot(
        &self,
        document: robotou_core::web_edit::DocumentRef,
    ) -> Option<robotou_core::web_edit::DocumentSnapshot> {
        self.web_snapshot(document)
    }

    fn apply_web_document(
        &mut self,
        apply: robotou_core::web_edit::DocumentApply,
        ctx: &mut Ctx,
    ) -> Option<robotou_core::web_edit::DocumentApplyResult> {
        Some(web_edit::apply_from_contract(self, apply, ctx))
    }

    fn save_web_document(
        &mut self,
        save: robotou_core::web_edit::DocumentSave,
        ctx: &mut Ctx,
    ) -> Option<robotou_core::web_edit::DocumentSaveResult> {
        Some(web_edit::core_save_result(self.save_web_text(save, ctx)))
    }

    fn overwrite_web_document(
        &mut self,
        overwrite: robotou_core::web_edit::DocumentOverwrite,
        ctx: &mut Ctx,
    ) -> Option<robotou_core::web_edit::DocumentSaveResult> {
        Some(web_edit::overwrite_from_contract(self, overwrite, ctx))
    }

    fn revoke_web_document(&mut self, document: robotou_core::web_edit::DocumentRef) {
        EditorPane::revoke_web_document(self, document);
    }

    fn prepare_workspace_edit(
        &mut self,
        edits: &robotou_core::FileEdits,
        open_missing: &[PathBuf],
    ) -> Option<Result<Box<dyn std::any::Any>, String>> {
        Some(
            self.prepare_files(edits, open_missing)
                .map(|prepared| Box::new(prepared) as Box<dyn std::any::Any>),
        )
    }

    fn apply_prepared_workspace_edit(
        &mut self,
        edits: &robotou_core::FileEdits,
        admission: Box<dyn std::any::Any>,
        _ctx: &mut Ctx,
    ) -> Option<Result<bool, String>> {
        let Ok(prepared) = admission.downcast::<PreparedWorkspaceEdit>() else {
            return Some(Err(t!("file publication is finishing; try editing again")));
        };
        Some(
            self.apply_prepared_files(edits, *prepared)
                .map_err(|_| t!("file publication is finishing; try editing again")),
        )
    }

    fn agent_write(
        &mut self,
        path: &Path,
        text: &str,
        changed_lines: &[usize],
        ctx: &mut Ctx,
    ) -> Option<Result<(), String>> {
        Some(self.write_text(path, text, changed_lines, ctx))
    }

    fn agent_edit(
        &mut self,
        path: &Path,
        old_text: &str,
        new_text: &str,
        changed_lines: &[usize],
        ctx: &mut Ctx,
    ) -> Option<Result<(String, String), String>> {
        Some(self.edit_text(path, old_text, new_text, changed_lines, ctx))
    }

    fn wants_esc(&self) -> bool {
        if let Some(p) = self.preview() {
            return p.wants_esc();
        }
        self.find.open
            || self.goto.is_some()
            || self.hover.is_some()
            || self.completion.is_some()
            || self.signature.is_some()
            || self.actions.is_some()
            || self.rename.is_some()
            || self
                .active_buffer()
                .is_some_and(|buffer| buffer.has_multiple_cursors() || buffer.has_selection())
    }

    fn status(&self) -> Option<String> {
        if let Some(p) = self.preview() {
            return p.status();
        }
        let buf = self.active_buffer()?;
        let mut text = cursor_position(buf);
        if let Some(problem) = lsp::status_for_cursor(buf) {
            text.push_str(" · ");
            text.push_str(&problem);
        }
        Some(text)
    }

    fn location(&self) -> Option<(PathBuf, LspPos)> {
        let buf = self.active_buffer()?;
        Some((buf.path.clone()?, lsp::cursor_lsp_pos(buf)))
    }

    fn open_text_line(&self, path: &Path, line: u32) -> Option<String> {
        let buf = self.buffers.iter().find(|b| {
            b.path
                .as_deref()
                .is_some_and(|p| robotou_core::same_file(p, path))
        })?;
        ((line as usize) < buf.line_count()).then(|| buf.line_text(line as usize))
    }

    fn unsaved_texts(&self) -> Vec<(PathBuf, String)> {
        self.buffers
            .iter()
            .filter(|b| b.dirty())
            .filter_map(|b| Some((b.path.clone()?, b.rope.to_string())))
            .collect()
    }

    fn unsaved_files(&self) -> Vec<String> {
        self.buffers
            .iter()
            .filter(|b| b.dirty() || self.visual_edits.contains(&b.identity()))
            .map(Buffer::name)
            .collect()
    }

    fn set_dirty_path_hook(&mut self, hook: Option<robotou_core::DirtyPathHook>) {
        self.dirty_path_hook = hook.clone();
        for buffer in &mut self.buffers {
            buffer.set_dirty_path_hook(hook.clone());
        }
    }

    fn unsaved_paths(&self) -> Vec<PathBuf> {
        self.buffers
            .iter()
            .filter(|b| b.dirty())
            .filter_map(|b| b.path.clone())
            .collect()
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        if let Some(p) = self.preview_mut() {
            let preview_action = match id {
                "editor.find" => "preview.find",
                "editor.copy" => "preview.copy",
                "editor.find_next" | "editor.find_prev" => {
                    let mods = if id == "editor.find_prev" {
                        KeyModifiers::SHIFT
                    } else {
                        KeyModifiers::NONE
                    };
                    p.handle_key(KeyEvent::new(KeyCode::F(3), mods), ctx);
                    return true;
                }
                _ => id,
            };
            if p.run_command(preview_action, args, ctx) {
                return true;
            }
            // A preview must not pass editing commands to a hidden draft.
            if id.starts_with("editor.")
                && !matches!(
                    id,
                    "editor.next_tab"
                        | "editor.prev_tab"
                        | "editor.close_tab"
                        | "editor.close_files"
                        | "editor.open_path"
                        | "editor.open_at"
                        | "editor.open_remote_copy"
                        | "editor.open_remote_batch"
                        | "editor.follow_disk"
                        | "editor.open_scratch"
                        | "editor.reload_path"
                        | "editor.save"
                        | "editor.overwrite"
                        | "editor.new"
                )
            {
                return true;
            }
        }
        if self.notebook_command(id, args, ctx) {
            return true;
        }
        if find::run_find_command(self, id, args, ctx) {
            return true;
        }
        match id {
            "editor.save" => self.save(false, ctx),
            "editor.overwrite" => self.save(true, ctx),
            "editor.revert" => self.revert(ctx),
            "editor.next_tab" => self.step_tab(1),
            "editor.prev_tab" => self.step_tab(-1),
            "editor.close_files" => self.close_files(args, ctx),
            // `editor.close_tab [index] [--confirmed]`: the confirm box names the tab it asked
            // about.
            "editor.close_tab" => {
                let mut args = args.to_vec();
                let confirmed = robotou_core::take_confirmed(&mut args);
                let index = args
                    .first()
                    .and_then(|a| a.parse().ok())
                    .unwrap_or(self.active);
                self.close_popups();
                self.close_at(index, ctx, confirmed);
            }
            "editor.cut" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    self.cut();
                }
            }
            "editor.copy" => self.copy(),
            "editor.paste" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    self.paste();
                }
            }
            "editor.select_all" => self.with_buf(Buffer::select_all),
            "editor.cursor_next_match" => self.cursor_command(Buffer::select_next_match, ctx),
            "editor.cursor_remove_last" => {
                self.close_popups();
                self.snippet = None;
                self.with_buf(|buffer| {
                    buffer.remove_last_cursor();
                });
            }
            "editor.cursor_all_matches" => self.cursor_command(Buffer::select_all_matches, ctx),
            "editor.cursor_above" => {
                self.cursor_command(|buffer| buffer.add_cursors_vertical(-1), ctx)
            }
            "editor.cursor_below" => {
                self.cursor_command(|buffer| buffer.add_cursors_vertical(1), ctx)
            }
            "editor.undo" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    self.undo();
                }
            }
            "editor.redo" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    self.redo();
                }
            }
            "editor.duplicate_line" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    self.with_buf(Buffer::duplicate_line);
                }
            }
            "editor.toggle_comment" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    self.with_buf(Buffer::toggle_comment);
                }
            }
            "editor.open_path" => {
                if let Some(path) = args.first() {
                    if let Err(message) = self.open(Path::new(path)) {
                        ctx.notify(message);
                    }
                }
            }
            "editor.open_remote_copy" => {
                if let Some(path) = args.first() {
                    match self.open(Path::new(path)) {
                        Ok(()) => {
                            if let Some(buf) = self.buffers.get_mut(self.active) {
                                buf.remote_copy = true;
                            }
                        }
                        Err(message) => ctx.notify(message),
                    }
                }
            }
            "editor.open_remote_batch" => self.open_remote_batch(args, ctx),
            // A watch saw these change (none: every open file).
            "editor.follow_disk" => {
                let paths: Vec<PathBuf> = if args.is_empty() {
                    self.buffers.iter().filter_map(|b| b.path.clone()).collect()
                } else {
                    args.iter().map(PathBuf::from).collect()
                };
                for path in paths {
                    self.follow_disk(&path, ctx);
                }
            }
            "editor.reload_path" => {
                if let Some(path) = args.first() {
                    if let Err(message) = self.reload(Path::new(path)) {
                        ctx.notify(message);
                    }
                }
            }
            "editor.insert_text" => {
                if let Some(_admission) = self.edit_admission(ctx) {
                    if let Some(text) = args.first() {
                        let before = self.active_buffer().map_or(0, Buffer::version);
                        self.insert_text(text);
                        // Desktop IMEs commit a word (or a single period) through
                        // the paste path. Trigger once without replaying the edit.
                        if text.len() <= 64
                            && self
                                .active_path()
                                .and_then(robotou_core::lsp::language_for_path)
                                == Some("jx")
                            && text.chars().all(|c| {
                                c.is_alphanumeric() || matches!(c, '_' | '.' | '/' | '\'' | '"')
                            })
                        {
                            if let Some(last) = text.chars().next_back() {
                                self.after_key(&KeyCode::Char(last).into(), before, ctx);
                            }
                        }
                    }
                }
            }
            "editor.hover" => self.request_hover(ctx),
            "editor.open_url" => self.open_url_at_cursor(ctx),
            "lsp.goto_definition" => self.request_definition(ctx),
            "lsp.references" => self.request_references(ctx),
            "editor.complete" => self.request_completion(ctx, None, true),
            "editor.signature_help" => self.signature_help_command(ctx),
            "lsp.rename" => self.open_rename(),
            "lsp.format" => self.request_format(ctx),
            "lsp.code_action" => self.request_actions(ctx),
            "problems.next" => self.step_problem(true, ctx),
            "problems.prev" => self.step_problem(false, ctx),
            "editor.open_at" => {
                let number = |i: usize| args.get(i).and_then(|s| s.parse::<u32>().ok());
                if let Some(path) = args.first() {
                    let pos = LspPos::new(number(1).unwrap_or(0), number(2).unwrap_or(0));
                    self.open_at(Path::new(path), pos, ctx);
                }
            }
            "editor.open_scratch" => {
                let title = args.first().map_or("scratch", String::as_str);
                let language = args.get(1).map(String::as_str).filter(|l| !l.is_empty());
                let text = args.get(2).map_or("", String::as_str);
                self.open_scratch(title, text, language);
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(pane: &mut EditorPane, code: KeyCode, mods: KeyModifiers) -> Ctx {
        let mut ctx = Ctx::new();
        let key = KeyEvent::new(code, mods);
        if pane.popup_key(key, &mut ctx) == Handled::No {
            pane.handle_key(key, &mut ctx);
        }
        ctx
    }

    fn text_of(pane: &EditorPane) -> String {
        pane.active_buffer()
            .map(|b| b.rope.to_string())
            .unwrap_or_default()
    }

    #[test]
    fn untitled_checkpoint_excludes_embedded_generated_clean_and_remote_tabs() {
        let mut editor = EditorPane::new();
        editor.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        assert_eq!(editor.checkpoint_buffers(false).count(), 0);
        editor.insert_text("note");
        let id = editor.active_buffer().unwrap().identity();
        editor.with_buf(Buffer::select_all);
        editor.with_buf(Buffer::backspace);
        assert_eq!(text_of(&editor), "");
        editor.open_scratch("diff", "generated", None);
        let mut remote = Buffer::untitled();
        remote.remote_copy = true;
        remote.insert_text("remote");
        editor.insert_after_active(remote);
        assert_eq!(editor.checkpoint_buffers(true).count(), 2);
        assert_eq!(
            editor
                .checkpoint_buffers(false)
                .map(Buffer::identity)
                .collect::<Vec<_>>(),
            vec![id]
        );
        let mut embedded = EditorPane::draft("SQL", "secret");
        embedded.insert_text("hidden");
        assert!(embedded.active_buffer().unwrap().dirty());
        assert!(embedded.untitled_tab().is_none());
        assert_eq!(embedded.checkpoint_buffers(true).count(), 0);
    }

    #[test]
    fn untitled_first_save_refuses_a_race_then_preserves_undo_and_conflict_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.txt");
        let mut pane = EditorPane::new();
        pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        pane.insert_text("draft");
        let id = pane.untitled_tab().unwrap().identity();
        std::fs::write(&path, "occupied").unwrap();
        let mut ctx = Ctx::new();
        assert!(pane.save_untitled(path.clone(), &mut ctx).is_err());
        assert!(ctx.take_requests().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "occupied");
        assert!(pane.untitled_tab().unwrap().dirty());
        std::fs::remove_file(&path).unwrap();
        pane.save_untitled(path.clone(), &mut ctx).unwrap();
        assert_eq!(pane.active_buffer().unwrap().identity(), id);
        assert!(!pane.active_buffer().unwrap().dirty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "draft");
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(text_of(&pane), "");
        assert!(pane.active_buffer().unwrap().dirty());
        std::fs::write(&path, "external").unwrap();
        press(&mut pane, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        assert!(pane.active_buffer().unwrap().dirty());
    }

    #[test]
    fn clean_reload_reinstalls_the_dirty_publication_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reload.txt");
        std::fs::write(&path, "one").unwrap();
        let gate = std::sync::Arc::new(robotou_core::LocalPublicationGate::default());
        let hook = robotou_core::DirtyPathHook::new_normalized(
            |path| std::fs::canonicalize(path).unwrap(),
            {
                let gate = std::sync::Arc::clone(&gate);
                move |key, dirty| gate.set_dirty_normalized(key.to_path_buf(), dirty)
            },
        );
        let mut pane = EditorPane::new();
        pane.set_dirty_path_hook(Some(hook));
        pane.open(&path).unwrap();
        std::fs::write(&path, "two").unwrap();
        pane.reload(&path).unwrap();
        pane.insert_text("x");
        assert!(gate.admit(&path).is_none());
    }

    #[test]
    fn saving_a_peer_change_preserves_an_external_edit_and_the_unsaved_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("peer_disk_conflict.txt");
        std::fs::write(&file, "original\n").unwrap();
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.open(&file).unwrap();
        let (_, id, epoch, _) = pane.peer_documents().pop().unwrap();
        let applied = pane.apply_peer_text(&file, epoch, "协作草稿\n", &mut Ctx::new());
        assert_eq!(applied, Some(Ok(true)));
        std::fs::write(&file, "external\n").unwrap();
        let refused = said(&mut pane, "editor.save");
        assert!(refused.contains("editor overwrite"), "{refused}");
        assert!(!refused.contains("FileSaved"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "external\n");
        assert_eq!(pane.peer_text(id).as_deref(), Some("协作草稿\n"));
        assert!(pane.active_buffer().unwrap().dirty());
    }

    #[test]
    fn peer_text_targets_only_the_exact_open_buffer_and_checks_epoch() {
        let path = PathBuf::from("/peer/exact.txt");
        let mut pane = EditorPane::new();
        pane.buffers
            .push(Buffer::from_text(Some(path.clone()), "one"));
        pane.buffers.push(Buffer::from_text(
            Some(PathBuf::from("/peer/other.txt")),
            "other",
        ));
        pane.active = 1;
        let epoch = pane.buffers[0].edit_epoch();
        assert_eq!(
            pane.apply_peer_text(&path, epoch, "two", &mut Ctx::new()),
            Some(Ok(true))
        );
        assert_eq!(pane.buffers[0].rope.to_string(), "two");
        assert_eq!(pane.active, 1, "peer updates do not focus their buffer");
        assert!(pane
            .apply_peer_text(&path, epoch, "stale", &mut Ctx::new())
            .unwrap()
            .unwrap_err()
            .contains("stale"));
        assert_eq!(
            pane.apply_peer_text(Path::new("/peer/missing.txt"), 0, "x", &mut Ctx::new()),
            None
        );
    }

    #[test]
    fn peer_text_rejects_read_only_ambiguous_and_unadmitted_buffers() {
        let path = PathBuf::from("/peer/a.txt");
        let mut pane = EditorPane::new();
        let mut read_only = Buffer::from_text(Some(path.clone()), "one");
        read_only.read_only = true;
        pane.buffers.push(read_only);
        assert!(pane
            .apply_peer_text(&path, 0, "two", &mut Ctx::new())
            .unwrap()
            .unwrap_err()
            .contains("read-only"));

        pane.buffers[0].read_only = false;
        pane.buffers
            .push(Buffer::from_text(Some(path.clone()), "duplicate"));
        assert!(pane
            .apply_peer_text(&path, 0, "two", &mut Ctx::new())
            .unwrap()
            .unwrap_err()
            .contains("more than one"));

        pane.buffers.pop();
        let hook = robotou_core::DirtyPathHook::new_checked_normalized(
            |path| path.to_path_buf(),
            |_path, dirty| !dirty,
        );
        pane.buffers[0].set_dirty_path_hook(Some(hook));
        assert!(pane
            .apply_peer_text(&path, 0, "two", &mut Ctx::new())
            .unwrap()
            .unwrap_err()
            .contains("refused"));
        assert_eq!(pane.buffers[0].rope.to_string(), "one");
    }

    #[test]
    fn clean_reload_preserves_web_binding_and_advances_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "one").unwrap();
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let before = pane.open_web_document(&path).unwrap();
        std::fs::write(&path, "two").unwrap();
        pane.reload(&path).unwrap();
        let after = pane
            .web_snapshot(before.document)
            .expect("binding remains open");
        assert_eq!(after.text, "two");
        assert!(after.epoch > before.epoch);
        assert!(matches!(
            pane.apply_web_text(
                before.document,
                before.epoch,
                robotou_core::web_edit::EditOperationId(99),
                b"stale",
                &mut Ctx::new(),
            ),
            crate::web_edit::WebApplyResult::Stale { .. }
        ));
        assert_eq!(
            pane.bind_web_document(before.document, &path).unwrap(),
            after
        );
    }

    #[test]
    fn typing_undo_and_selection_escape_through_keys() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        for c in "hey".chars() {
            press(&mut pane, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert_eq!(text_of(&pane), "hey");
        assert!(!pane.wants_esc());
        press(&mut pane, KeyCode::Left, KeyModifiers::SHIFT);
        assert!(pane.wants_esc(), "a selection makes Esc belong to the pane");
        assert_eq!(
            pane.handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut Ctx::new()
            ),
            Handled::Yes
        );
        assert!(!pane.wants_esc());
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(text_of(&pane), "");
        press(
            &mut pane,
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(text_of(&pane), "hey");
    }

    #[test]
    fn escape_returns_to_the_main_cursor_before_clearing_its_selection() {
        let mut pane = EditorPane::draft("draft.txt", "abc\ndef");
        let buffer = pane.buffers.get_mut(pane.active).unwrap();
        buffer.move_to((0, 0), false);
        buffer.move_to((0, 2), true);
        assert!(buffer.toggle_extra_cursor((1, 1)));
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        let buffer = pane.active_buffer().unwrap();
        assert_eq!(buffer.cursor_count(), 1);
        assert!(buffer.has_selection());
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!pane.active_buffer().unwrap().has_selection());
    }

    #[test]
    fn a_robotou_multi_copy_distributes_only_to_the_same_cursor_count() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.embedded = true;
        let mut buffer = Buffer::from_text(None, "aa bb");
        buffer.title = Some("draft.txt".into());
        pane.insert_after_active(buffer);
        let buffer = pane.buffers.get_mut(pane.active).unwrap();
        buffer.move_to((0, 0), false);
        buffer.move_to((0, 2), true);
        assert!(buffer.toggle_extra_cursor((0, 5)));
        buffer.extra_cursors[0].anchor = Some((0, 3));
        pane.copy();

        pane.buffers[pane.active] = Buffer::from_text(None, "X\nY");
        let buffer = pane.buffers.get_mut(pane.active).unwrap();
        assert!(buffer.toggle_extra_cursor((1, 0)));
        pane.paste();
        assert_eq!(text_of(&pane), "aaX\nbbY");

        pane.buffers[pane.active] = Buffer::from_text(None, "1\n2\n3");
        let buffer = pane.buffers.get_mut(pane.active).unwrap();
        assert!(buffer.toggle_extra_cursor((1, 0)));
        assert!(buffer.toggle_extra_cursor((2, 0)));
        pane.paste();
        assert_eq!(text_of(&pane), "aa\nbb1\naa\nbb2\naa\nbb3");
    }

    #[test]
    fn distributed_whole_lines_paste_at_one_line_start_in_cursor_order() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.embedded = true;
        pane.insert_after_active(Buffer::from_text(None, "aa\nbb"));
        assert!(pane.buffers[pane.active].toggle_extra_cursor((1, 0)));
        pane.copy();

        pane.buffers[pane.active] = Buffer::from_text(None, "TARGET");
        pane.buffers[pane.active].move_to((0, 1), false);
        assert!(pane.buffers[pane.active].toggle_extra_cursor((0, 5)));
        pane.paste();
        assert_eq!(text_of(&pane), "aa\nbb\nTARGET");
        assert_eq!(pane.active_buffer().unwrap().cursor_count(), 2);
    }

    #[test]
    fn distributed_copy_metadata_follows_the_shared_clipboard() {
        let mut first = EditorPane::with_clipboard(Clipboard::internal_only());
        first.embedded = true;
        first.insert_after_active(Buffer::from_text(None, "aa bb"));
        let buffer = &mut first.buffers[first.active];
        buffer.move_to((0, 2), true);
        assert!(buffer.toggle_extra_cursor((0, 5)));
        buffer.extra_cursors[0].anchor = Some((0, 3));
        first.copy();
        let clipboard = std::mem::replace(&mut first.clipboard, Clipboard::internal_only());

        let mut second = EditorPane::with_clipboard(clipboard);
        second.embedded = true;
        second.insert_after_active(Buffer::from_text(None, "X\nY"));
        assert!(second.buffers[second.active].toggle_extra_cursor((1, 0)));
        second.paste();
        assert_eq!(text_of(&second), "aaX\nbbY");
    }

    #[test]
    fn read_only_buffers_allow_extra_cursors_and_copy_but_not_edits() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.open_scratch("diff", "one\ntwo", Some("diff"));
        let mut ctx = Ctx::new();
        assert!(pane.run_command("editor.cursor_below", &[], &mut ctx));
        assert_eq!(pane.active_buffer().unwrap().cursor_count(), 2);
        assert!(pane.run_command("editor.copy", &[], &mut ctx));
        press(&mut pane, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(text_of(&pane), "one\ntwo");
        assert!(pane.status().unwrap().contains("2 cursors"));
        assert!(pane.run_command("editor.complete", &[], &mut ctx));
        assert!(ctx.take_requests().is_empty());
    }

    #[test]
    fn visual_editor_guards_single_and_group_close_until_released() {
        let mut pane = EditorPane::new();
        let mut ctx = Ctx::new();
        pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
        let id = pane.active_buffer().unwrap().identity();
        pane.set_visual_edit(id, true);
        pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
        pane.run_command(
            "editor.close_files",
            &["all".into(), id.to_string()],
            &mut ctx,
        );
        assert_eq!(pane.unsaved_files().len(), 1);
        assert_eq!(pane.buffers().len(), 1);
        pane.set_visual_edit(id, false);
        pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
        assert!(pane.buffers().is_empty());
    }

    #[test]
    fn close_on_dirty_buffer_asks_in_the_confirm_box_first() {
        let mut pane = EditorPane::new();
        pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        press(&mut pane, KeyCode::Char('x'), KeyModifiers::NONE);
        let mut ctx = Ctx::new();
        pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
        assert_eq!(pane.buffers().len(), 1, "it only asks");
        let requests = ctx.take_requests();
        let [robotou_core::Request::Confirm(confirm)] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert_eq!(confirm.command.as_str(), "editor.close_tab");
        assert_eq!(confirm.args, vec!["0".to_string()]);
        assert!(confirm.title.contains("untitled"), "{}", confirm.title);
        // Closing again still asks; agreeing closes.
        let mut ctx = Ctx::new();
        pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
        assert_eq!(pane.buffers().len(), 1);
        let mut args = confirm.args.clone();
        args.push(robotou_core::CONFIRMED.into());
        pane.run_command("editor.close_tab", &args, &mut Ctx::new());
        assert!(pane.buffers().is_empty());
        assert_eq!(pane.title(), "editor");
    }

    #[test]
    fn a_remote_copy_is_editable_reports_saves_and_is_left_out_of_sessions() {
        let dir = tempfile_dir("remote-copy");
        let file = dir.join("remote.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let mut pane = EditorPane::new();
        let mut ctx = Ctx::new();
        assert!(pane.run_command(
            "editor.open_remote_copy",
            std::slice::from_ref(&path),
            &mut ctx
        ));
        assert!(pane.buffers[pane.active].remote_copy);
        assert!(
            pane.buffers[pane.active].lsp_next().is_some(),
            "sent to the language server (on the host)"
        );

        pane.run_command("editor.insert_text", &["// ".into()], &mut ctx);
        let mut ctx = Ctx::new();
        pane.run_command("editor.save", &[], &mut ctx);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "// fn main() {}\n");
        assert!(
            ctx.take_requests()
                .contains(&robotou_core::Request::FileSaved(file.clone())),
            "the save is reported"
        );
        let saved: SavedState = serde_json::from_value(pane.save_state()).unwrap();
        assert!(saved.files.is_empty(), "{:?}", saved.files.len());

        // Reloading takes the file's text from disk; unsaved changes are never thrown away.
        std::fs::write(&file, "fn host() {}\n").unwrap();
        let mut ctx = Ctx::new();
        pane.run_command("editor.reload_path", std::slice::from_ref(&path), &mut ctx);
        assert_eq!(pane.buffers[pane.active].line_text(0), "fn host() {}");
        assert!(pane.buffers[pane.active].remote_copy);
        pane.run_command("editor.insert_text", &["x".into()], &mut ctx);
        let mut ctx = Ctx::new();
        pane.run_command("editor.reload_path", &[path], &mut ctx);
        assert_eq!(pane.buffers[pane.active].line_text(0), "xfn host() {}");
        assert!(ctx
            .take_requests()
            .iter()
            .any(|r| matches!(r, robotou_core::Request::Notify(m) if m.contains("unsaved"))));
        let _ = std::fs::remove_dir_all(dir);
    }

    thread_local! {
        static TEST_ROOT: tempfile::TempDir = tempfile::Builder::new()
            .prefix("robotou-editor-")
            .tempdir()
            .unwrap();
    }

    fn tempfile_dir(name: &str) -> std::path::PathBuf {
        TEST_ROOT.with(|root| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        })
    }

    /// Runs `id` and gives what it said.
    fn said(pane: &mut EditorPane, id: &str) -> String {
        let mut ctx = Ctx::new();
        pane.run_command(id, &[], &mut ctx);
        format!("{:?}", ctx.take_requests())
    }

    #[test]
    fn a_save_does_not_replace_what_another_program_wrote() {
        let dir = tempfile::Builder::new()
            .prefix("robotou-conflict-")
            .tempdir()
            .unwrap();
        let file = dir.path().join("a.txt");
        let on_disk = || std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, "one\n").unwrap();
        let mut pane = EditorPane::new();
        pane.open(&file).unwrap();
        pane.insert_text("my ");

        // Written again with the same text (git can do that): no conflict.
        std::fs::write(&file, "one\n").unwrap();
        said(&mut pane, "editor.save");
        assert_eq!(on_disk(), "my one\n");

        // What is typed after a save is no change on disk.
        pane.insert_text("own ");
        let warned = said(&mut pane, "editor.follow_disk");
        assert!(!warned.contains("changed on disk"), "{warned}");

        std::fs::write(&file, "theirs\n").unwrap();
        let refused = said(&mut pane, "editor.save");
        assert!(refused.contains("editor overwrite"), "{refused}");
        assert!(!refused.contains("FileSaved"), "{refused}");
        assert_eq!(on_disk(), "theirs\n");
        assert!(pane.active_buffer().unwrap().dirty());

        // The agent's change is refused too.
        let written = pane.write_text(&file, "agent\n", &[], &mut Ctx::new());
        assert!(written.unwrap_err().contains("changed on disk"));
        assert_eq!(on_disk(), "theirs\n");
        pane.undo();

        // Theirs, then mine again by undo, which is a change of theirs and can be saved.
        said(&mut pane, "editor.revert");
        assert_eq!(text_of(&pane), "theirs\n");
        assert!(!pane.active_buffer().unwrap().dirty());
        pane.undo();
        assert_eq!(text_of(&pane), "my own one\n");
        assert!(pane.active_buffer().unwrap().dirty());
        said(&mut pane, "editor.save");
        assert_eq!(on_disk(), "my own one\n");

        // Deleted: not made again unasked.
        pane.insert_text("x");
        std::fs::remove_file(&file).unwrap();
        said(&mut pane, "editor.save");
        assert!(!file.exists());
        said(&mut pane, "editor.overwrite");
        assert!(on_disk().contains('x'));
        assert!(!pane.active_buffer().unwrap().dirty());
    }

    #[test]
    fn files_no_server_answered_for_stay_in_the_session() {
        use std::io::{Error, ErrorKind};
        assert!(buffer::OpenError::Io(Error::from(ErrorKind::TimedOut)).no_server());
        assert!(!buffer::OpenError::Io(Error::from(ErrorKind::NotFound)).no_server());
        let mut pane = EditorPane::new();
        pane.unopened.push(SavedFile {
            path: "/p/a.txt".into(),
            line: 3,
            col: 1,
            scroll_top: 0,
            scroll_left: 0,
        });
        let state = pane.save_state();
        assert_eq!(state["files"][0]["path"], "/p/a.txt", "{state}");
        assert_eq!(state["files"][0]["line"], 3, "{state}");
    }

    #[test]
    fn save_state_skips_untitled_and_keeps_active_file() {
        let dir = tempfile::Builder::new()
            .prefix("robotou-editor-lib-")
            .tempdir()
            .unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\ntwo\n").unwrap();
        let mut pane = EditorPane::new();
        pane.open(&file).unwrap();
        pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        press(&mut pane, KeyCode::Char('u'), KeyModifiers::NONE);
        pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());
        let state = pane.save_state();
        let back = EditorPane::from_state(&state);
        assert_eq!(back.buffers().len(), 1);
        assert_eq!(back.active_buffer().unwrap().name(), "a.txt");
        assert_eq!(back.active_buffer().unwrap().cursor, (0, 0));
    }

    #[test]
    fn hints_follow_what_is_under_the_cursor() {
        let dir = tempfile_dir("hints");
        let file = dir.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let mut pane = EditorPane::new();
        pane.open(&file).unwrap();
        let labels = |pane: &EditorPane| -> Vec<String> {
            pane.hints().into_iter().map(|(_, label)| label).collect()
        };
        // On a name of a saved file: definition and usages first, no save.
        let shown = labels(&pane);
        assert_eq!(shown[..2], ["definition", "usages"], "{shown:?}");
        assert!(!shown.contains(&"save".to_string()));
        // A problem under the cursor: quick fix and its message.
        pane.set_diagnostics(vec![robotou_core::Diagnostic {
            range: robotou_core::LspRange {
                start: robotou_core::LspPos { line: 0, col: 0 },
                end: robotou_core::LspPos { line: 0, col: 2 },
            },
            severity: robotou_core::Severity::Error,
            message: "boom\nmore".into(),
            source: None,
            code: None,
        }]);
        let hints = pane.hints();
        assert_eq!(hints[0], (">lsp.code_action".into(), "quick fix".into()));
        assert_eq!(hints[1], ("error".into(), "boom".into()));
        pane.set_diagnostics(Vec::new());
        // A selection: copy, cut and comment first; unsaved: save, by the command's key.
        press(&mut pane, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(labels(&pane)[..3], ["copy", "cut", "comment"]);
        press(&mut pane, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(pane
            .hints()
            .contains(&("Ctrl+S".to_string(), "save".to_string())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whole_line_copy_pastes_above_the_cursor_line() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        pane.insert_text("one\ntwo");
        press(&mut pane, KeyCode::Up, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut pane, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(text_of(&pane), "one\none\ntwo");
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(text_of(&pane), "one\ntwo");
        press(
            &mut pane,
            KeyCode::Char('z'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert_eq!(text_of(&pane), "one\none\ntwo", "Alt+Shift+Z redoes");
    }

    #[test]
    fn editor_commands_run_by_id() {
        let mut pane = EditorPane::new();
        let mut ctx = Ctx::new();
        assert!(pane.run_command("editor.undo", &[], &mut ctx));
        assert!(!pane.run_command("tab.next", &[], &mut ctx));
        assert!(!pane.wants_esc());
    }
}

#[cfg(test)]
mod find_tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use ratatui::Terminal;
    use std::path::PathBuf;

    /// A file under a per-test temp dir; the dir is removed when dropped.
    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn mouse_ctx(pane: &mut EditorPane, ev: MouseEvent, double: bool) {
        let mut ctx = Ctx::new();
        ctx.set_double_click(double);
        pane.handle_mouse(ev, &mut ctx);
    }

    /// The LSP requests a call left: `(kind, line, col)` of each position call.
    fn positions(ctx: &mut Ctx) -> Vec<(String, u32, u32)> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|r| match r {
                robotou_core::Request::Lsp(call) => match call.kind {
                    robotou_core::lsp::LspCallKind::Hover { pos } => {
                        Some(("hover".to_string(), pos.line, pos.col))
                    }
                    robotou_core::lsp::LspCallKind::Definition { pos } => {
                        Some(("definition".to_string(), pos.line, pos.col))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn triple_click_selects_a_line_and_ctrl_click_asks_for_the_definition() {
        let file = Scratch::file("mouse_more.rs", "fn main() {\n    let answer = 42;\n}\n");
        let mut pane = pane_on(&file.0);
        render(&mut pane, 40, 7);
        let mut ctx = Ctx::new();
        ctx.set_triple_click(true);
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 2),
            &mut ctx,
        );
        assert_eq!(
            pane.active_buffer().and_then(|b| b.selection()),
            Some(((1, 0), (2, 0)))
        );
        let mut ev = mouse(MouseEventKind::Down(MouseButton::Left), 12, 2);
        ev.modifiers = KeyModifiers::CONTROL;
        let mut ctx = Ctx::new();
        pane.handle_mouse(ev, &mut ctx);
        assert_eq!(pane.active_buffer().map(|b| b.cursor), Some((1, 9)));
        assert_eq!(positions(&mut ctx), [("definition".to_string(), 1, 9)]);
    }

    #[test]
    fn alt_click_adds_and_removes_a_cursor_and_plain_click_returns_to_one() {
        let file = Scratch::file("multi_mouse.txt", "abcdef\nsecond\n");
        let mut pane = pane_on(&file.0);
        render(&mut pane, 40, 6);
        let gutter = view::gutter_width(pane.active_buffer().unwrap().line_count());
        let mut alt = mouse(MouseEventKind::Down(MouseButton::Left), gutter + 3, 1);
        alt.modifiers = KeyModifiers::ALT;
        mouse_ctx(&mut pane, alt, false);
        assert_eq!(pane.active_buffer().unwrap().cursor_count(), 2);
        mouse_ctx(&mut pane, alt, false);
        assert_eq!(pane.active_buffer().unwrap().cursor_count(), 1);
        mouse_ctx(&mut pane, alt, false);
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), gutter + 1, 1),
            false,
        );
        assert_eq!(pane.active_buffer().unwrap().cursor_count(), 1);
        assert_eq!(pane.active_buffer().unwrap().cursor, (0, 1));
    }

    #[test]
    fn resting_the_pointer_on_a_name_shows_its_documentation_there_until_it_moves() {
        let file = Scratch::file("mouse_hover.rs", "fn main() {\n    let answer = 42;\n}\n");
        let mut pane = pane_on(&file.0);
        render(&mut pane, 40, 7);
        let path = pane.active_path().unwrap().to_path_buf();
        let reply = |text: &str| robotou_core::lsp::LspReply::Hover {
            path: path.clone(),
            version: 0,
            text: text.to_string(),
        };
        // Past the end of a line, on a space, or in the gutter: nothing is asked.
        for (column, row) in [(30, 2), (5, 2), (1, 2)] {
            let mut ctx = Ctx::new();
            pane.pointer_rest(column, row, &mut ctx);
            assert!(positions(&mut ctx).is_empty(), "{column},{row}");
        }
        let mut ctx = Ctx::new();
        pane.pointer_rest(12, 2, &mut ctx);
        assert_eq!(positions(&mut ctx), [("hover".to_string(), 1, 9)]);
        pane.lsp_reply(&reply("let answer: i32"), &mut ctx);
        assert_eq!(pane.hover.as_ref().and_then(|h| h.at), Some((1, 9)));
        assert_eq!(
            pane.active_buffer().map(|b| b.cursor),
            Some((0, 0)),
            "the cursor stays"
        );
        assert!(Pane::pointer_left(&mut pane));
        assert!(pane.hover.is_none());
        // Nothing to say: quietly nothing.
        pane.pointer_rest(12, 2, &mut ctx);
        pane.lsp_reply(&reply(""), &mut ctx);
        assert!(pane.hover.is_none());
        assert!(!ctx
            .take_requests()
            .iter()
            .any(|r| matches!(r, robotou_core::Request::Notify(_))));
        // Ctrl+Q's popup is not the pointer's: it stays.
        pane.request_hover(&mut ctx);
        pane.lsp_reply(&reply("fn main()"), &mut ctx);
        pane.pointer_rest(12, 2, &mut ctx);
        assert!(!Pane::pointer_left(&mut pane));
        assert!(pane.hover.as_ref().is_some_and(|h| h.at.is_none()));
    }

    #[test]
    fn a_deleted_files_buffer_closes_unless_it_has_unsaved_changes() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("src")).unwrap();
        for name in ["src/a.rs", "src/b.rs", "src.rs"] {
            std::fs::write(at(name), "x\n").unwrap();
        }
        let mut pane = pane_on(&at("src/a.rs"));
        pane.open(&at("src.rs")).unwrap();
        pane.open(&at("src/b.rs")).unwrap();
        let mut ctx = Ctx::new();
        pane.run_command("editor.insert_text", &["mine".into()], &mut ctx);
        pane.handle_event(&PaneEvent::Removed(at("src")), &mut ctx);
        let left: Vec<_> = pane.buffers.iter().filter_map(|b| b.path.clone()).collect();
        assert_eq!(left, [at("src.rs"), at("src/b.rs")]);
        assert_eq!(pane.active_path(), Some(at("src/b.rs").as_path()));
    }

    #[test]
    fn code_actions_on_show_go_when_a_file_is_closed_from_outside() {
        let file = Scratch::file("actions.rs", "fn main() {}\n");
        let other = file.0.with_file_name("other.rs");
        let mut pane = pane_on(&file.0);
        let mut ctx = Ctx::new();
        let action = robotou_core::CodeActionC {
            title: "fix".into(),
            edit: Some(vec![(other.clone(), Vec::new())]),
            command: None,
        };
        pane.handle_event(
            &PaneEvent::Lsp(std::sync::Arc::new(robotou_core::LspReply::CodeActions {
                items: vec![action],
            })),
            &mut ctx,
        );
        assert!(pane.actions.is_some());
        pane.handle_event(&PaneEvent::Removed(other), &mut ctx);
        assert!(pane.actions.is_none());
        assert_eq!(pane.active_path(), Some(file.0.as_path()));
    }

    #[test]
    fn a_moved_file_keeps_its_buffer_and_the_language_server_reopens_it() {
        let file = Scratch::file("moving.rs", "fn main() {}\n");
        let mut pane = pane_on(&file.0);
        pane.flush_lsp(&mut Ctx::new());
        let to = file.0.with_file_name("moved.py");
        std::fs::rename(&file.0, &to).unwrap();
        let mut ctx = Ctx::new();
        pane.handle_event(
            &PaneEvent::Moved {
                from: file.0.parent().unwrap().to_path_buf(),
                to: file.0.parent().unwrap().to_path_buf(),
            },
            &mut ctx,
        );
        pane.handle_event(
            &PaneEvent::Moved {
                from: file.0.clone(),
                to: to.clone(),
            },
            &mut ctx,
        );
        assert_eq!(pane.active_path(), Some(to.as_path()));
        let syncs: Vec<String> = ctx
            .take_requests()
            .into_iter()
            .filter_map(|r| match r {
                robotou_core::Request::LspSync(DocSync::Close { path }) => {
                    Some(format!("close {}", path.file_name()?.to_string_lossy()))
                }
                robotou_core::Request::LspSync(DocSync::Open { path, language, .. }) => Some(
                    format!("open {} {language}", path.file_name()?.to_string_lossy()),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(syncs, ["close moving.rs", "open moved.py python"]);
        let _ = std::fs::remove_file(&to);
    }

    #[test]
    fn click_places_the_cursor_after_the_gutter_and_scroll() {
        let file = Scratch::file("mouse_click.rs", "fn main() {\n    let answer = 42;\n}\n");
        let mut pane = pane_on(&file.0);
        // Three lines give a 3-cell gutter: git mark, line number, gap. Row 0 is the tab strip,
        // so the text starts on row 1.
        render(&mut pane, 40, 7);
        // Row 2 is line 2; column 11 is 3 + 8, the `a` of `answer`.
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 2),
            false,
        );
        assert_eq!(pane.active_buffer().map(|b| b.cursor), Some((1, 8)));
        // Clicks inside the gutter go to the start of the line.
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 0, 3),
            false,
        );
        assert_eq!(pane.active_buffer().map(|b| b.cursor), Some((2, 0)));
        // Below the text the cursor goes to the last line (the empty one after the final newline).
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 6),
            false,
        );
        assert_eq!(pane.active_buffer().map(|b| b.cursor), Some((3, 0)));
    }

    #[test]
    fn ctrl_click_on_a_url_opens_it_and_a_plain_ctrl_click_only_moves_the_cursor() {
        use robotou_core::Request;
        let file = Scratch::file("ctrl_click.md", "see https://example.org/docs now\n");
        let mut pane = pane_on(&file.0);
        render(&mut pane, 60, 7);
        let ctrl_click = |column: u16| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row: 1,
            modifiers: KeyModifiers::CONTROL,
        };
        // Row 1 is line 1; the gutter is 3 cells, so column 3 + 8 is inside the URL.
        let mut ctx = Ctx::new();
        assert_eq!(pane.handle_mouse(ctrl_click(11), &mut ctx), Handled::Yes);
        let requests = ctx.take_requests();
        assert!(
            matches!(
                &requests[..],
                [Request::Run { command, args }]
                    if command.0 == "browser.new_tab"
                        && *args == vec!["https://example.org/docs".to_string()]
            ),
            "{requests:?}"
        );
        // Ctrl+click on the word `see`: the cursor goes there and its definition is asked for.
        let mut ctx = Ctx::new();
        pane.handle_mouse(ctrl_click(4), &mut ctx);
        assert_eq!(positions(&mut ctx), [("definition".to_string(), 0, 1)]);
        assert_eq!(pane.active_buffer().map(|b| b.cursor), Some((0, 1)));
    }

    #[test]
    fn click_maps_tabs_and_scrolled_columns_to_chars() {
        let file = Scratch::file("mouse_tab.rs", "\tx = 1\n");
        let mut pane = pane_on(&file.0);
        render(&mut pane, 40, 5);
        // A tab is four cells, so the `x` after it starts at cell 4 of the text. The text is on
        // row 1, under the tab strip.
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 3 + 4, 1),
            false,
        );
        assert_eq!(pane.active_buffer().map(|b| b.cursor), Some((0, 1)));
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 3 + 2, 1),
            false,
        );
        assert_eq!(
            pane.active_buffer().map(|b| b.cursor),
            Some((0, 0)),
            "inside the tab"
        );
    }

    #[test]
    fn drag_extends_the_selection_and_double_click_selects_a_word() {
        let file = Scratch::file("mouse_drag.rs", "fn main() {\n    let answer = 42;\n}\n");
        let mut pane = pane_on(&file.0);
        render(&mut pane, 40, 7);
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 2),
            false,
        );
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Drag(MouseButton::Left), 14, 2),
            false,
        );
        assert_eq!(selected(&pane).as_deref(), Some("ans"));

        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 13, 2),
            true,
        );
        assert_eq!(selected(&pane).as_deref(), Some("answer"));
        // Double-clicking a space (char 2 of the line, cell 5) selects nothing.
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 5, 2),
            true,
        );
        assert_eq!(selected(&pane), None);
    }

    #[test]
    fn wheel_scrolls_three_lines_and_moves_the_cursor_only_out_of_view() {
        let text: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        let file = Scratch::file("mouse_wheel.txt", &text);
        let mut pane = pane_on(&file.0);
        render(&mut pane, 40, 6);
        mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollDown, 5, 2), false);
        let buf = pane.active_buffer().expect("buffer");
        assert_eq!(buf.scroll.0, 3);
        assert_eq!(
            buf.cursor,
            (3, 0),
            "the cursor was above the view and follows it"
        );
        mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollUp, 5, 2), false);
        mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollUp, 5, 2), false);
        assert_eq!(pane.active_buffer().map(|b| b.scroll.0), Some(0));
    }

    /// The text of row `y` of a rendered screen.
    fn row_text(screen: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..screen.area.width)
            .map(|x| screen[(x, y)].symbol())
            .collect()
    }

    /// The columns where `needle` starts on row `y`.
    fn columns_of(screen: &ratatui::buffer::Buffer, y: u16, needle: &str) -> Vec<u16> {
        let row = row_text(screen, y);
        row.match_indices(needle)
            .map(|(byte, _)| row[..byte].chars().count() as u16)
            .collect()
    }

    /// The first column where `needle` starts on row `y`. Panics when it is not there.
    fn column_of(screen: &ratatui::buffer::Buffer, y: u16, needle: &str) -> u16 {
        *columns_of(screen, y, needle)
            .first()
            .unwrap_or_else(|| panic!("{needle:?} is not on row {y}: {}", row_text(screen, y)))
    }

    fn names(pane: &EditorPane) -> Vec<String> {
        pane.buffers().iter().map(Buffer::name).collect()
    }

    /// Two files open, `beta` active, in the tests' temp dir.
    fn two_files(alpha: &str, beta: &str) -> (Scratch, Scratch, EditorPane) {
        let a = Scratch::file(alpha, "a\n");
        let b = Scratch::file(beta, "b\n");
        let mut pane = pane_on(&a.0);
        pane.open(&b.0).expect("open");
        (a, b, pane)
    }

    #[test]
    fn tab_strip_lists_files_with_a_dirty_dot_and_highlights_the_active_one() {
        let (_a, _b, mut pane) = two_files("strip_alpha.rs", "strip_beta.rs");
        type_into(&mut pane, "x");
        let screen = render(&mut pane, 60, 4);
        let strip = row_text(&screen, 0);
        assert!(strip.contains(" strip_alpha.rs × "), "{strip}");
        assert!(strip.contains(" strip_beta.rs ● × "), "{strip}");
        let on = &screen[(column_of(&screen, 0, "strip_beta"), 0)];
        assert_eq!(on.bg, Color::Cyan, "the active tab is highlighted");
        let off = &screen[(column_of(&screen, 0, "strip_alpha"), 0)];
        assert_ne!(off.bg, Color::Cyan, "the other tabs are not");
        assert_eq!(pane.title(), "editor ●", "the dirty dot stays in the title");
    }

    #[test]
    fn three_file_tabs_screen() {
        let one = Scratch::file("tabs_one.rs", "fn one() {}\n");
        let two = Scratch::file("tabs_two.rs", "fn two() {}\n");
        let three = Scratch::file("tabs_three.rs", "fn three() {}\n");
        let mut pane = pane_on(&one.0);
        pane.open(&two.0).expect("open");
        pane.open(&three.0).expect("open");
        pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());
        type_into(&mut pane, "x");
        let screen = render(&mut pane, 70, 6);
        insta::assert_snapshot!(screen_text(&screen));
    }

    #[test]
    fn the_strip_has_no_row_while_no_file_is_open() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        let screen = render(&mut pane, 40, 3);
        assert!(row_text(&screen, 0).contains("Welcome to robotou"));
    }

    #[test]
    fn duplicate_names_get_folders_and_read_only_tabs_are_marked() {
        let root = tempfile::Builder::new()
            .prefix("robotou-editor-tabs-")
            .tempdir()
            .unwrap();
        let core = root.path().join("core");
        let ui = root.path().join("ui");
        std::fs::create_dir_all(&core).expect("dir");
        std::fs::create_dir_all(&ui).expect("dir");
        std::fs::write(core.join("mod.rs"), "core\n").expect("file");
        std::fs::write(ui.join("mod.rs"), "ui\n").expect("file");
        let mut pane = pane_on(&core.join("mod.rs"));
        pane.open(&ui.join("mod.rs")).expect("open");
        pane.open_scratch("diff: mod.rs", "+x\n", Some("diff"));
        let screen = render(&mut pane, 80, 4);
        let strip = row_text(&screen, 0);
        assert!(strip.contains(" mod.rs · core × "), "{strip}");
        assert!(strip.contains(" mod.rs · ui × "), "{strip}");
        assert!(strip.contains(" diff: mod.rs [RO] × "), "{strip}");
    }

    #[test]
    fn a_long_strip_scrolls_to_the_active_tab_and_arrows_mark_hidden_tabs() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        for n in 0..6 {
            pane.open_scratch(&format!("scratch-{n}"), "", None);
        }
        // Each tab is 18 cells, so six do not fit in 30: the last one is active.
        let screen = render(&mut pane, 30, 4);
        let strip = row_text(&screen, 0);
        assert!(strip.starts_with('‹'), "{strip}");
        assert!(!strip.ends_with('›'), "the last tab is at the end: {strip}");
        assert!(strip.contains("scratch-5 [RO] ×"), "{strip}");

        // The left arrow scrolls back one tab.
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
            false,
        );
        let screen = render(&mut pane, 30, 4);
        let strip = row_text(&screen, 0);
        assert!(strip.contains("scratch-4"), "{strip}");
        assert!(
            strip.ends_with('›'),
            "tabs are hidden to the right: {strip}"
        );
        assert_eq!(pane.active, 5, "the arrow does not change the tab");
    }

    #[test]
    fn clicking_a_tab_switches_and_clicking_its_x_closes_it() {
        let (_a, _b, mut pane) = two_files("click_a.rs", "click_b.rs");
        let screen = render(&mut pane, 60, 4);
        let a_name = column_of(&screen, 0, "click_a");
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), a_name + 1, 0),
            false,
        );
        assert_eq!(pane.active, 0, "the click switches to the tab");
        // The second × belongs to click_b; it is clean, so it closes at once.
        let x_of_b = columns_of(&screen, 0, "×")[1];
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Left), x_of_b, 0),
            false,
        );
        assert_eq!(names(&pane), vec!["click_a.rs".to_string()]);
        assert_eq!(pane.active, 0);
    }

    #[test]
    fn the_x_of_a_dirty_tab_asks_about_that_tab() {
        let (_a, _b, mut pane) = two_files("dirty_a.rs", "dirty_b.rs");
        type_into(&mut pane, "x");
        let screen = render(&mut pane, 60, 4);
        let x_of_b = columns_of(&screen, 0, "×")[1];
        let mut ctx = Ctx::new();
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), x_of_b, 0),
            &mut ctx,
        );
        assert_eq!(pane.buffers().len(), 2, "the click only asks");
        let requests = ctx.take_requests();
        let [robotou_core::Request::Confirm(confirm)] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert!(
            confirm.items[0].ends_with("dirty_b.rs"),
            "{:?}",
            confirm.items
        );
        let mut args = confirm.args.clone();
        args.push(robotou_core::CONFIRMED.into());
        pane.run_command("editor.close_tab", &args, &mut Ctx::new());
        assert_eq!(names(&pane), vec!["dirty_a.rs".to_string()]);
    }

    #[test]
    fn the_middle_button_closes_a_tab_and_the_wheel_switches_them() {
        let (_a, _b, mut pane) = two_files("mid_a.rs", "mid_b.rs");
        let screen = render(&mut pane, 60, 4);
        assert_eq!(pane.active, 1);
        mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollUp, 3, 0), false);
        assert_eq!(pane.active, 0, "the wheel up goes to the previous tab");
        mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollDown, 3, 0), false);
        assert_eq!(pane.active, 1);
        let b_name = column_of(&screen, 0, "mid_b");
        mouse_ctx(
            &mut pane,
            mouse(MouseEventKind::Down(MouseButton::Middle), b_name, 0),
            false,
        );
        assert_eq!(names(&pane), vec!["mid_a.rs".to_string()]);
    }

    #[test]
    fn new_files_and_untitled_tabs_open_right_of_the_active_one() {
        let (a, _b, mut pane) = two_files("order_a.rs", "order_b.rs");
        let c = Scratch::file("order_c.rs", "c\n");
        pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());
        pane.open(&c.0).expect("open");
        assert_eq!(names(&pane), vec!["order_a.rs", "order_c.rs", "order_b.rs"]);
        assert_eq!(pane.active, 1, "the new file is active");
        pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());
        pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        assert_eq!(pane.active, 1);
        assert_eq!(pane.buffers()[1].name(), "untitled");
        assert_eq!(pane.buffers().len(), 4);
        drop(a);
    }

    #[test]
    fn saved_state_keeps_the_tab_order_and_the_active_tab() {
        let (_a, _b, mut pane) = two_files("saved_a.rs", "saved_b.rs");
        let c = Scratch::file("saved_c.rs", "c\n");
        pane.open(&c.0).expect("open");
        pane.handle_event(&PaneEvent::SubTab(-2), &mut Ctx::new());
        let state = pane.save_state();
        let restored = EditorPane::from_state(&state);
        assert_eq!(
            names(&restored),
            vec!["saved_a.rs", "saved_b.rs", "saved_c.rs"]
        );
        assert_eq!(restored.active, 0);
    }

    #[test]
    fn closing_the_active_tab_keeps_the_active_index_on_the_next_one() {
        let (_a, _b, mut pane) = two_files("close_a.rs", "close_b.rs");
        pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());
        let mut ctx = Ctx::new();
        pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
        assert_eq!(names(&pane), vec!["close_b.rs".to_string()]);
        assert_eq!(pane.active, 0);
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn file(name: &str, text: &str) -> Scratch {
            let dir = std::env::temp_dir()
                .join(format!("robotou-editor-find-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let path = dir.join(name);
            std::fs::write(&path, text).expect("fixture file");
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// An editor on `path` with the internal clipboard, so tests never touch the system one.
    fn pane_on(path: &std::path::Path) -> EditorPane {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.open(path).expect("open fixture");
        pane
    }

    fn press(pane: &mut EditorPane, code: KeyCode, mods: KeyModifiers) -> Ctx {
        let mut ctx = Ctx::new();
        let key = KeyEvent::new(code, mods);
        if pane.popup_key(key, &mut ctx) == Handled::No {
            pane.handle_key(key, &mut ctx);
        }
        ctx
    }

    fn type_into(pane: &mut EditorPane, text: &str) {
        for c in text.chars() {
            press(pane, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn command(pane: &mut EditorPane, id: &str, args: &[&str]) -> Ctx {
        let mut ctx = Ctx::new();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        assert!(pane.run_command(id, &args, &mut ctx), "{id} is handled");
        ctx
    }

    fn text_of(pane: &EditorPane) -> String {
        pane.active_buffer()
            .map(|b| b.rope.to_string())
            .unwrap_or_default()
    }

    /// The selected match as text, if any.
    fn selected(pane: &EditorPane) -> Option<String> {
        pane.active_buffer().and_then(Buffer::selected_text)
    }

    /// Renders the pane into a `width` x `height` test screen.
    fn render(pane: &mut EditorPane, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| pane.render(frame.area(), frame.buffer_mut(), true, &mut Vec::new()))
            .expect("draw");
        terminal.backend().buffer().clone()
    }

    fn screen_text(screen: &ratatui::buffer::Buffer) -> String {
        let area = screen.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| screen[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn overflowing_hover_reports_its_own_scrollbar() {
        let file = Scratch::file("hover.rs", "fn main() {}\n");
        let mut pane = pane_on(&file.0);
        pane.hover = Some(lsp::Hover {
            text: (0..30).map(|n| format!("documentation {n}\n")).collect(),
            scroll: 0,
            at: None,
        });
        let area = Rect::new(0, 0, 80, 20);
        let mut screen = Screen::empty(area);
        let mut bars = Vec::new();
        pane.render(area, &mut screen, true, &mut bars);
        let hover = bars
            .iter()
            .find(|region| region.part == robotou_core::ScrollbarPart::Hover)
            .expect("hover bar");
        assert!(hover.bar.position.total > hover.bar.position.shown);
    }

    #[test]
    fn hover_wraps_at_the_width_left_by_its_scrollbar() {
        let file = Scratch::file("hover-width.rs", "fn main() {}\n");
        let mut pane = pane_on(&file.0);
        let line = format!("{}Z\n", "a".repeat(57));
        pane.hover = Some(lsp::Hover {
            text: line.repeat(30),
            scroll: 0,
            at: None,
        });
        let screen = render(&mut pane, 80, 20);
        assert!(screen_text(&screen).contains('Z'));
    }

    #[test]
    fn rust_file_shows_keyword_and_string_colours_and_the_find_bar() {
        let file = Scratch::file("hello.rs", "fn main() {\n    let s = \"hi\";\n}\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find", &["let"]);
        let screen = render(&mut pane, 44, 6);
        insta::assert_snapshot!(screen_text(&screen));

        // Row 0 is the tab strip and row 1 the find bar; text row 2 is `fn main() {`, after a
        // 3-cell gutter (git mark column, line number, gap).
        assert_eq!(screen[(3, 2)].symbol(), "f");
        assert_eq!(screen[(3, 2)].fg, Color::Magenta, "fn is a keyword");
        assert_eq!(screen[(6, 2)].symbol(), "m");
        assert_eq!(screen[(6, 2)].fg, Color::Blue, "main is a function");
        // Row 3 is `    let s = "hi";`; the selected match `let` is the current one.
        assert_eq!(screen[(7, 3)].symbol(), "l");
        assert_eq!(screen[(7, 3)].bg, Color::LightMagenta);
        assert_eq!(screen[(15, 3)].symbol(), "\"");
        assert_eq!(
            screen[(15, 3)].fg,
            Color::Green,
            "string literals are green"
        );
    }

    #[test]
    fn find_is_incremental_smart_case_and_counts() {
        let file = Scratch::file("find.txt", "Foo foo FOO\nfoo\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find", &[]);
        type_into(&mut pane, "foo");
        assert_eq!(pane.find.matches.len(), 4, "lowercase query ignores case");
        assert_eq!(
            selected(&pane).as_deref(),
            Some("Foo"),
            "incremental: first match selected"
        );
        for _ in 0..3 {
            press(&mut pane, KeyCode::Backspace, KeyModifiers::NONE);
        }
        type_into(&mut pane, "Foo");
        assert_eq!(
            pane.find.matches.len(),
            1,
            "a capital makes it case sensitive"
        );
    }

    #[test]
    fn enter_and_shift_enter_step_and_wrap() {
        let file = Scratch::file("steps.txt", "ab ab ab\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find", &["ab"]);
        assert_eq!(pane.find.matches.len(), 3);
        assert_eq!(
            pane.selection_range(),
            Some(0..2),
            "the first match is selected"
        );
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pane.selection_range(), Some(3..5));
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pane.selection_range(), Some(6..8));
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pane.selection_range(), Some(0..2), "wraps to the first");
        press(&mut pane, KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(
            pane.selection_range(),
            Some(6..8),
            "Shift+Enter goes back, wrapping"
        );
        press(&mut pane, KeyCode::F(3), KeyModifiers::NONE);
        press(&mut pane, KeyCode::F(3), KeyModifiers::NONE);
        assert_eq!(pane.selection_range(), Some(3..5), "F3 goes forward too");
    }

    #[test]
    fn f3_works_with_the_bar_closed_using_the_last_query() {
        let file = Scratch::file("f3.txt", "x y x\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find_next", &[]);
        assert!(pane.find.open, "with no query yet F3 opens the bar");
        command(&mut pane, "editor.find", &["x"]);
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!pane.find.open);
        assert!(pane.wants_esc(), "the selected match still holds Esc");
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!pane.wants_esc(), "second Esc drops the selection");
        command(&mut pane, "editor.find_next", &[]);
        assert_eq!(pane.selection_range(), Some(4..5));
        command(&mut pane, "editor.find_prev", &[]);
        assert_eq!(pane.selection_range(), Some(0..1));
    }

    #[test]
    fn alt_r_toggles_regex_and_an_invalid_pattern_shows_an_error() {
        let file = Scratch::file("regex.txt", "a1 a22 b\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find", &["a(\\d+"]);
        assert_eq!(pane.find.matches.len(), 0, "literal: nothing matches");
        press(&mut pane, KeyCode::Char('r'), KeyModifiers::ALT);
        assert!(pane.find.regex);
        assert!(pane.find.error.is_some(), "invalid regex is reported");
        assert!(pane.find.matches.is_empty());
        for _ in 0.."a(\\d+".chars().count() {
            press(&mut pane, KeyCode::Backspace, KeyModifiers::NONE);
        }
        type_into(&mut pane, "\\d+");
        assert!(pane.find.error.is_none());
        assert_eq!(pane.find.matches.len(), 2, "1 and 22");
    }

    #[test]
    fn find_bar_shows_count_and_error_on_screen() {
        let file = Scratch::file("count.txt", "one two one three one\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find", &["one"]);
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        let screen = render(&mut pane, 120, 5);
        // Row 0 is the tab strip; the find bar is row 1.
        let bar = screen_text(&screen)
            .lines()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        assert!(bar.contains("2/3"), "{bar}");
        assert!(bar.contains("Esc close"), "{bar}");
    }

    #[test]
    fn short_find_replace_keeps_tab_focused_cjk_tail_and_regex_error_visible() {
        let file = Scratch::file("short-find.txt", "anything\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        type_into(&mut pane, "(");
        press(&mut pane, KeyCode::Char('r'), KeyModifiers::ALT);
        assert!(pane.find.error.is_some());

        // Three total rows leave two below the tab strip. The focused find field and its
        // independently readable error win over the inactive replacement field.
        let screen = render(&mut pane, 32, 3);
        let text = screen_text(&screen);
        assert!(
            text.lines().nth(1).unwrap_or_default().contains("Find:"),
            "{text}"
        );
        assert!(text.contains("Invalid regex:"), "{text}");

        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "前缀很长的中文替换尾部");
        assert_eq!(pane.find.field, find::Field::Replace);
        let screen = render(&mut pane, 32, 3);
        let text = screen_text(&screen);
        let mut visible_symbols = String::new();
        for y in 0..screen.area.height {
            for x in 0..screen.area.width {
                let symbol = screen[(x, y)].symbol();
                if !symbol.trim().is_empty() {
                    visible_symbols.push_str(symbol);
                }
            }
        }
        assert!(text.contains("Invalid regex:"), "{text}");
        assert!(
            text.lines().nth(2).unwrap_or_default().contains("Replace:"),
            "{text}"
        );
        assert!(visible_symbols.contains("替换尾部"), "{visible_symbols}");

        // Four total rows can show both fields and the independent error without spilling out of
        // the pane.
        let text = screen_text(&render(&mut pane, 32, 4));
        assert!(
            text.lines().nth(1).unwrap_or_default().contains("Find:"),
            "{text}"
        );
        assert!(
            text.lines()
                .nth(2)
                .unwrap_or_default()
                .contains("Invalid regex:"),
            "{text}"
        );
        assert!(
            text.lines().nth(3).unwrap_or_default().contains("Replace:"),
            "{text}"
        );

        // With only one row below the strip, Tab still lands on a visible field; the compact
        // indicator advertises the keyboard-accessible detail without clipping the input tail.
        let screen = render(&mut pane, 32, 2);
        let text = screen_text(&screen);
        let row = text.lines().nth(1).unwrap_or_default();
        assert!(row.contains("Replace:"), "{text}");
        assert!(row.contains("F1 details"), "{text}");
        press(&mut pane, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(pane.find.field, find::Field::Find);
        let text = screen_text(&render(&mut pane, 32, 2));
        let row = text.lines().nth(1).unwrap_or_default();
        assert!(row.contains("Find:"), "{text}");
        assert!(row.contains("F1 details"), "{text}");
    }

    #[test]
    fn compact_regex_error_detail_scrolls_and_restores_focus_and_inputs() {
        let file = Scratch::file("compact-error.txt", "anything\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        type_into(&mut pane, "(");
        press(&mut pane, KeyCode::Char('r'), KeyModifiers::ALT);
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "前缀很长的中文替换尾部");
        let query = pane.find.query.clone();
        let replacement = pane.find.replacement.clone();

        // F1 travels through the pane's real popup routing and replaces the sole bar row with
        // the concrete error. Arrow keys expose the end of a long diagnostic.
        press(&mut pane, KeyCode::F(1), KeyModifiers::NONE);
        let first = screen_text(&render(&mut pane, 32, 2));
        assert!(first.contains("Error:"), "{first}");
        assert!(first.contains("Esc back"), "{first}");
        for _ in 0..20 {
            press(&mut pane, KeyCode::Right, KeyModifiers::NONE);
        }
        let first_end = screen_text(&render(&mut pane, 32, 2));
        assert!(first_end.contains("unclosed group"), "{first_end}");

        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(pane.find.open, "Esc leaves the find bar open");
        assert_eq!(pane.find.field, find::Field::Replace);
        assert_eq!(pane.find.query, query);
        assert_eq!(pane.find.replacement, replacement);
        let restored = screen_text(&render(&mut pane, 32, 2));
        assert!(restored.contains("Replace:"), "{restored}");
        assert!(
            restored.contains('部'),
            "the replacement tail stays visible: {restored}"
        );

        // Tab from detail returns to the inputs and switches fields. A second invalid regex has
        // a different scrollable reason at the same two-row pane height.
        press(&mut pane, KeyCode::F(1), KeyModifiers::NONE);
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(pane.find.field, find::Field::Find);
        press(&mut pane, KeyCode::Backspace, KeyModifiers::NONE);
        type_into(&mut pane, "[");
        press(&mut pane, KeyCode::F(1), KeyModifiers::NONE);
        for _ in 0..20 {
            press(&mut pane, KeyCode::Right, KeyModifiers::NONE);
        }
        let second_end = screen_text(&render(&mut pane, 32, 2));
        assert!(second_end.contains("class"), "{second_end}");
        press(&mut pane, KeyCode::Home, KeyModifiers::NONE);
        let second_start = screen_text(&render(&mut pane, 32, 2));
        assert!(second_start.contains("unclosed"), "{second_start}");
        assert_ne!(second_start, second_end, "a long diagnostic should scroll");
        assert_ne!(
            first_end, second_end,
            "different regex reasons must be discoverable"
        );
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(pane.find.field, find::Field::Find);
        assert_eq!(pane.find.query, "[");
    }

    #[test]
    fn replace_current_then_moves_on() {
        let file = Scratch::file("replace.txt", "cat cat cat\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        type_into(&mut pane, "cat");
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "dog");
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            text_of(&pane),
            "dog cat cat\n",
            "the first match is replaced"
        );
        assert_eq!(
            selected(&pane).as_deref(),
            Some("cat"),
            "the next match is selected"
        );
        assert_eq!(pane.selection_range(), Some(4..7));
        assert_eq!(pane.find.matches.len(), 2);
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(text_of(&pane), "dog dog cat\n");
    }

    #[test]
    fn replace_all_is_one_undo_step_that_restores_the_text_before_it() {
        let file = Scratch::file("replace_undo.txt", "cat cat cat\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        type_into(&mut pane, "cat");
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "dog");
        let before = pane.active_buffer().map(|b| b.undo.len()).unwrap_or(0);
        press(
            &mut pane,
            KeyCode::Enter,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(text_of(&pane), "dog dog dog\n", "replace all");
        let after = pane.active_buffer().map(|b| b.undo.len()).unwrap_or(0);
        assert_eq!(
            after,
            before + 1,
            "all three replacements are one undo step"
        );
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(text_of(&pane), "cat cat cat\n");
    }

    #[test]
    fn replace_all_refusal_preserves_the_complete_buffer_state() {
        let file = Scratch::file("replace_refused.txt", "a-a-a\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        type_into(&mut pane, "a");
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "longer");
        let before = pane.active_buffer().unwrap().snapshot();
        let undo = pane.active_buffer().unwrap().undo.len();
        let redo = pane.active_buffer().unwrap().redo.len();
        pane.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        press(
            &mut pane,
            KeyCode::Enter,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let buffer = pane.active_buffer().unwrap();
        assert_eq!(buffer.rope, before.text);
        assert_eq!(buffer.version(), before.version);
        assert_eq!(buffer.cursor, before.cursor);
        assert_eq!(buffer.anchor, before.anchor);
        assert_eq!(buffer.extra_cursors, before.extra_cursors);
        assert_eq!(buffer.undo.len(), undo);
        assert_eq!(buffer.redo.len(), redo);
        assert!(!buffer.dirty());
    }

    fn assert_noop_admission_is_operation_scoped(
        mut pane: EditorPane,
        noop: impl FnOnce(&mut EditorPane),
    ) {
        let path = pane.active_buffer().unwrap().path.clone().unwrap();
        let gate = Arc::new(robotou_core::LocalPublicationGate::default());
        let dirty_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        pane.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            {
                let gate = Arc::clone(&gate);
                let dirty_calls = Arc::clone(&dirty_calls);
                move |path, dirty| {
                    if dirty {
                        dirty_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        gate.try_set_dirty_normalized(
                            path.to_path_buf(),
                            std::time::Duration::from_millis(1),
                        )
                    } else {
                        true
                    }
                }
            },
        )));
        noop(&mut pane);
        assert!(!pane.active_buffer().unwrap().dirty());

        // A transfer snapshot now observes this path as clean, then publication starts.
        gate.synchronize_dirty(std::iter::empty::<&Path>());
        // The hook above keys paths as given, so admission uses the same key (`admit` would
        // canonicalize, which adds a verbatim prefix on Windows).
        let publication = gate
            .admit_normalized(path.clone())
            .expect("the clean snapshot is publishable");
        let before = pane.active_buffer().unwrap().snapshot();
        let undo = pane.active_buffer().unwrap().undo.len();
        let redo = pane.active_buffer().unwrap().redo.len();
        command(&mut pane, "editor.insert_text", &["x"]);
        let buffer = pane.active_buffer().unwrap();
        assert_eq!(buffer.rope, before.text);
        assert_eq!(buffer.version(), before.version);
        assert_eq!(buffer.cursor, before.cursor);
        assert_eq!(buffer.anchor, before.anchor);
        assert_eq!(buffer.extra_cursors, before.extra_cursors);
        assert_eq!(buffer.undo.len(), undo);
        assert_eq!(buffer.redo.len(), redo);

        drop(publication);
        command(&mut pane, "editor.insert_text", &["y"]);
        assert!(pane.active_buffer().unwrap().dirty());
        assert!(gate.is_dirty_normalized(&path));
        assert_eq!(
            dirty_calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "the no-op, refused edit, and later admitted edit each notify freshly"
        );
    }

    #[test]
    fn no_op_command_key_revert_and_batch_routes_do_not_lend_admission() {
        let unchanged = Scratch::file("revert_unchanged.txt", "same\n");
        assert_noop_admission_is_operation_scoped(pane_on(&unchanged.0), |pane| {
            command(pane, "editor.revert", &[]);
        });

        let failed = Scratch::file("revert_failed.txt", "same\n");
        let failed_path = failed.0.clone();
        assert_noop_admission_is_operation_scoped(pane_on(&failed.0), move |pane| {
            std::fs::remove_file(&failed_path).unwrap();
            command(pane, "editor.revert", &[]);
        });

        let blank = Scratch::file("toggle_blank.txt", "\n");
        assert_noop_admission_is_operation_scoped(pane_on(&blank.0), |pane| {
            command(pane, "editor.toggle_comment", &[]);
        });

        let empty = Scratch::file("insert_empty.txt", "same\n");
        assert_noop_admission_is_operation_scoped(pane_on(&empty.0), |pane| {
            command(pane, "editor.insert_text", &[""]);
        });

        let key = Scratch::file("key_noop.txt", "same\n");
        assert_noop_admission_is_operation_scoped(pane_on(&key.0), |pane| {
            press(pane, KeyCode::Backspace, KeyModifiers::NONE);
        });

        let batch = Scratch::file("batch_noop.txt", "same\n");
        let batch_path = batch.0.clone();
        assert_noop_admission_is_operation_scoped(pane_on(&batch.0), move |pane| {
            let edits = vec![(
                batch_path,
                vec![robotou_core::TextEditC {
                    range: robotou_core::LspRange::new(LspPos::new(0, 0), LspPos::new(0, 4)),
                    text: "same".into(),
                }],
            )];
            pane.buffers[pane.active].read_only = true;
            assert!(!pane.apply_files(&edits).unwrap());
            pane.buffers[pane.active].read_only = false;
        });
    }

    #[test]
    fn agent_write_refusal_does_not_save_or_report_success() {
        let file = Scratch::file("agent_refused.txt", "kept\n");
        let mut pane = pane_on(&file.0);
        pane.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        let before = pane.active_buffer().unwrap().snapshot();
        let result = pane.write_text(&file.0, "changed and longer\n", &[0], &mut Ctx::new());
        assert!(result.is_err());
        let buffer = pane.active_buffer().unwrap();
        assert_eq!(buffer.rope, before.text);
        assert_eq!(buffer.version(), before.version);
        assert_eq!(buffer.cursor, before.cursor);
        assert_eq!(buffer.undo.len(), 0);
        assert_eq!(std::fs::read_to_string(&file.0).unwrap(), "kept\n");

        let mut unopened = EditorPane::new();
        unopened.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        assert!(unopened
            .write_text(&file.0, "new text\n", &[0], &mut Ctx::new())
            .is_err());
        assert!(
            unopened.buffers.is_empty(),
            "refusal must not open a buffer"
        );
        assert!(unopened
            .edit_text(&file.0, "kept", "edited", &[0], &mut Ctx::new())
            .is_err());
        assert!(
            unopened.buffers.is_empty(),
            "edit refusal must not open a buffer"
        );
        assert_eq!(std::fs::read_to_string(&file.0).unwrap(), "kept\n");
    }

    #[test]
    fn replace_all_reverts_with_a_single_undo() {
        let file = Scratch::file("replace_all.txt", "a-a-a\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        type_into(&mut pane, "a");
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "bb");
        press(
            &mut pane,
            KeyCode::Enter,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(text_of(&pane), "bb-bb-bb\n");
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(
            text_of(&pane),
            "a-a-a\n",
            "a single undo restores all three"
        );
    }

    #[test]
    fn regex_replacement_expands_groups() {
        let file = Scratch::file("groups.txt", "x1 x22\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.replace", &[]);
        press(&mut pane, KeyCode::Char('r'), KeyModifiers::ALT);
        type_into(&mut pane, "x(\\d+)");
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        type_into(&mut pane, "y$1");
        press(
            &mut pane,
            KeyCode::Enter,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert_eq!(text_of(&pane), "y1 y22\n");
    }

    #[test]
    fn esc_closes_the_bar_and_holds_esc_while_open() {
        let file = Scratch::file("esc.txt", "abc\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.find", &["b"]);
        assert!(pane.wants_esc());
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!pane.find.open);
        assert!(pane.wants_esc(), "the selected match still holds Esc");
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!pane.wants_esc());
    }

    #[test]
    fn go_to_line_clamps_and_takes_a_column() {
        let file = Scratch::file("goto.txt", "one\ntwo\nthree\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.goto_line", &["3:2"]);
        assert_eq!(pane.active_buffer().unwrap().cursor, (2, 1));
        command(&mut pane, "editor.goto_line", &["99"]);
        assert_eq!(
            pane.active_buffer().unwrap().cursor.0,
            3,
            "clamped to the last line"
        );
        command(&mut pane, "editor.goto_line", &["0"]);
        assert_eq!(
            pane.active_buffer().unwrap().cursor,
            (0, 0),
            "line 0 is the first line"
        );
        command(&mut pane, "editor.goto_line", &["2:99"]);
        assert_eq!(
            pane.active_buffer().unwrap().cursor,
            (1, 3),
            "column clamped to the line"
        );
    }

    #[test]
    fn go_to_line_prompt_takes_digits_and_escape_cancels() {
        let file = Scratch::file("prompt.txt", "one\ntwo\nthree\n");
        let mut pane = pane_on(&file.0);
        command(&mut pane, "editor.goto_line", &[]);
        assert!(pane.goto.is_some());
        assert!(pane.wants_esc());
        type_into(&mut pane, "2");
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pane.active_buffer().unwrap().cursor.0, 1);
        assert!(pane.goto.is_none());

        command(&mut pane, "editor.goto_line", &[]);
        type_into(&mut pane, "3");
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(pane.goto.is_none());
        assert_eq!(
            pane.active_buffer().unwrap().cursor.0,
            1,
            "Esc did not move"
        );
    }

    #[test]
    fn dirty_clears_on_save_and_on_undo_back_to_the_saved_text() {
        let file = Scratch::file("dirty.txt", "a\n");
        let mut pane = pane_on(&file.0);
        assert!(!pane.unsaved_files().contains(&"dirty.txt".to_string()));
        pane.insert_text("x");
        assert!(pane.title().ends_with('●'));
        command(&mut pane, "editor.save", &[]);
        assert!(!pane.title().ends_with('●'));

        // A separate edit (the cursor moved, so it is its own undo step).
        press(&mut pane, KeyCode::End, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(pane.title().ends_with('●'));
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert!(
            !pane.title().ends_with('●'),
            "undo back to the saved text is clean"
        );
        press(
            &mut pane,
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(pane.title().ends_with('●'), "redo is dirty again");
    }

    #[test]
    fn a_new_edit_after_undo_past_save_is_not_clean_even_at_the_same_depth() {
        let file = Scratch::file("branch.txt", "a\n");
        let mut pane = pane_on(&file.0);
        pane.insert_text("x"); // "xa\n"
        command(&mut pane, "editor.save", &[]);
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL); // back to "a\n": dirty
        assert!(pane.title().ends_with('●'));
        press(&mut pane, KeyCode::Char('q'), KeyModifiers::NONE); // different text, same undo depth
        assert!(pane.title().ends_with('●'), "different text is dirty");
        press(&mut pane, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert!(pane.title().ends_with('●'), "still not the saved text");
    }

    #[test]
    fn highlight_window_for_a_3000_line_file_is_measured() {
        let file = Scratch::file(
            "big.rs",
            &"pub fn compute(a: u32) -> u32 { a * 2 }\n".repeat(3000),
        );
        let mut pane = pane_on(&file.0);
        let buf = &mut pane.buffers[0];
        // The first call also compiles the grammar's query; time a warm call.
        buf.refresh_highlights(0, 0);
        let start = std::time::Instant::now();
        buf.refresh_highlights(1500, 1540);
        let elapsed = start.elapsed();
        eprintln!("visible-window highlight (40 lines + 200 context each side) in {elapsed:?}");
        let byte = buf.rope.line_to_byte(1500);
        let fn_at = byte + 4;
        let span = buf
            .highlight_spans()
            .iter()
            .find(|(r, _)| r.contains(&fn_at));
        assert_eq!(
            span.map(|(_, c)| *c),
            Some("keyword"),
            "fn on a visible line is a keyword"
        );
        assert!(buf
            .highlight_spans()
            .iter()
            .all(|(r, _)| r.start >= buf.rope.line_to_byte(1300)));
    }

    #[test]
    fn highlight_cache_is_reused_until_the_text_changes() {
        let file = Scratch::file("cache.rs", "fn a() {}\n");
        let mut pane = pane_on(&file.0);
        let buf = &mut pane.buffers[0];
        buf.refresh_highlights(0, 0);
        let before = buf.highlight_spans().len();
        assert!(before > 0);
        buf.move_to((0, 3), false);
        buf.refresh_highlights(0, 0);
        assert_eq!(
            buf.highlight_spans().len(),
            before,
            "cursor moves keep the cache"
        );
        buf.insert_char('x');
        assert!(
            buf.highlight_spans().is_empty(),
            "an edit invalidates until refreshed"
        );
        buf.refresh_highlights(0, 0);
        assert!(!buf.highlight_spans().is_empty());
    }

    #[test]
    fn copy_and_paste_work_through_the_clipboard_fallback() {
        let file = Scratch::file("clip.txt", "word\n");
        let mut pane = pane_on(&file.0);
        press(&mut pane, KeyCode::Char('a'), KeyModifiers::CONTROL);
        press(&mut pane, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut pane, KeyCode::End, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(
            text_of(&pane),
            "word\nword\n",
            "select-all copies the newline too"
        );
    }

    #[test]
    fn scratch_buffers_are_read_only_and_not_saved() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.open_scratch("diff: a.rs", "+new line\n", Some("diff"));
        assert_eq!(pane.title(), "editor", "the tab strip shows the name");
        assert_eq!(text_of(&pane), "+new line\n");

        let requests = press(&mut pane, KeyCode::Char('X'), KeyModifiers::NONE).take_requests();
        assert_eq!(
            requests,
            vec![robotou_core::Request::Notify("read-only".into())]
        );
        assert_eq!(text_of(&pane), "+new line\n", "typing changes nothing");
        let requests = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE).take_requests();
        assert!(requests.is_empty(), "the notice is shown once");

        let mut ctx = Ctx::new();
        assert!(pane.run_command("editor.insert_text", &["pasted".into()], &mut ctx));
        assert_eq!(text_of(&pane), "+new line\n");
        press(&mut pane, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(pane.unsaved_files().is_empty());
        assert_eq!(
            pane.save_state()["files"].as_array().map(Vec::len),
            Some(0),
            "scratch buffers are not restored"
        );
        // Movement and copy still work.
        press(&mut pane, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(pane.active_buffer().unwrap().cursor.0, 1);
    }

    #[test]
    fn scratch_diff_is_highlighted_line_by_line() {
        let mut pane = EditorPane::with_clipboard(Clipboard::internal_only());
        pane.open_scratch("diff: a.rs", "@@ -1 +1 @@\n-old\n+new\n", Some("diff"));
        let screen = render(&mut pane, 30, 5);
        assert_eq!(screen[(3, 1)].fg, Color::Cyan, "hunk header");
        assert_eq!(screen[(3, 2)].fg, Color::Red, "removed line");
        assert_eq!(screen[(3, 3)].fg, Color::Green, "added line");
    }

    #[test]
    fn git_marks_are_drawn_in_the_gutter_of_their_lines() {
        let file = Scratch::file("marks.txt", "a\nb\nc\nd\n");
        let mut pane = pane_on(&file.0);
        pane.git_marks.insert(
            file.0.clone(),
            vec![
                LineMark {
                    line: 0,
                    kind: robotou_git::MarkKind::Added,
                },
                LineMark {
                    line: 1,
                    kind: robotou_git::MarkKind::Modified,
                },
                LineMark {
                    line: 2,
                    kind: robotou_git::MarkKind::Deleted,
                },
            ],
        );
        let screen = render(&mut pane, 20, 6);
        // Row 0 is the tab strip; the text starts on row 1.
        assert_eq!(screen[(0, 1)].symbol(), "▎");
        assert_eq!(screen[(0, 1)].fg, Color::Green);
        assert_eq!(screen[(0, 2)].fg, Color::Blue);
        assert_eq!(screen[(0, 3)].symbol(), "▁");
        assert_eq!(screen[(0, 3)].fg, Color::Red);
        assert_eq!(screen[(0, 4)].symbol(), " ", "unchanged line has no mark");
        assert_eq!(
            screen[(1, 1)].symbol(),
            "1",
            "numbers follow the mark column"
        );
    }

    #[test]
    fn marks_arrive_from_the_background_and_are_polled_in_tick() {
        let file = Scratch::file("polled.txt", "one\n");
        let mut pane = pane_on(&file.0);
        // A temp file is not in a repository, so the thread reports no marks; tick still stores
        // the answer for that file.
        let mut polled = false;
        for _ in 0..300 {
            if pane.tick() {
                polled = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(polled, "tick picked up the thread's answer");
        assert!(pane.git_marks.contains_key(&file.0));
    }

    #[test]
    fn gutter_grows_by_one_column_for_the_mark_column() {
        assert_eq!(view::gutter_width(3), 3);
        assert_eq!(view::gutter_width(120), 5);
    }
}
