//! Text of one open file: a rope with cursor, selection, scroll position, dirty flag and undo
//! history. Nothing here knows about the screen, so it is unit tested directly.

use std::cell::Cell;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_core::{Diagnostic, LspPos, LspRange, TextEditC};
use robotou_server::files::{Direct, TextFiles};
use robotou_server::proto::{fnv1a, FileVersion, WriteBase};
use ropey::Rope;
use unicode_width::UnicodeWidthChar;

use crate::highlight::{self, Language, Span, MAX_HIGHLIGHT_BYTES};

/// Lines above and below the visible lines that are highlighted too, so that scrolling a little
/// does not need a new highlight pass.
pub const HIGHLIGHT_CONTEXT_LINES: usize = 200;

/// A position as `(line, column)`, both zero based. The column counts chars, not cells.
pub type Pos = (usize, usize);

/// Converts byte ranges in `text` to the positions an editor buffer uses.
pub fn lsp_ranges_for_bytes(text: &str, ranges: &[Range<usize>]) -> Vec<LspRange> {
    let rope = Rope::from_str(text);
    let pos = |byte| {
        let char_index = rope.byte_to_char(byte);
        let line = rope.char_to_line(char_index);
        LspPos::new(line as u32, (char_index - rope.line_to_char(line)) as u32)
    };
    ranges
        .iter()
        .map(|range| LspRange::new(pos(range.start), pos(range.end)))
        .collect()
}

/// Largest file that can be opened.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Cells a tab occupies on screen; the Tab key inserts this many spaces.
pub const TAB_WIDTH: usize = 4;
/// Undo steps kept per buffer.
const UNDO_LIMIT: usize = 1000;
/// Further cursors accepted in one buffer.
pub const MAX_CURSORS: usize = 10_000;
/// How long the lines changed by the agent stay highlighted.
pub const FLASH_FOR: Duration = Duration::from_secs(2);

static FILES: RwLock<Option<Arc<dyn TextFiles>>> = RwLock::new(None);
static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

/// Sets how files are read and written: through the robotou server on this machine.
pub fn use_files(files: Arc<dyn TextFiles>) {
    *FILES.write().unwrap_or_else(|e| e.into_inner()) = Some(files);
}

/// The files as [`use_files`] says; in tests, which do not call it, read and written by this
/// process with the code the server uses.
fn files() -> Arc<dyn TextFiles> {
    let set = FILES.read().unwrap_or_else(|e| e.into_inner());
    set.clone().unwrap_or_else(|| Arc::new(Direct))
}

/// Makes the folder `path` and those above it that are not there.
pub fn make_folders(path: &Path) -> io::Result<()> {
    files().make_folders(path)
}

/// The text of the file `path`, as it is on disk; `TooLarge` past `limit` bytes.
pub fn read_text(path: &Path, limit: u64) -> Result<String, OpenError> {
    let data = files().read(path, limit).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => OpenError::TooLarge,
        _ => OpenError::Io(e),
    })?;
    String::from_utf8(data).map_err(|_| OpenError::NotUtf8)
}

/// The version of a file with the contents `data`. Without a time: what counts for a save is
/// whether the text is still the same.
fn version_of(data: &[u8]) -> FileVersion {
    FileVersion {
        size: data.len() as u64,
        mtime: None,
        hash: fnv1a(data),
    }
}

/// The text of the file `path`, and its version.
pub(crate) fn read_file(path: &Path) -> Result<(String, FileVersion), OpenError> {
    let text = read_text(path, MAX_FILE_BYTES)?;
    let version = version_of(text.as_bytes());
    Ok((text, version))
}

/// The target version shown by a checked overwrite prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservedTarget {
    Missing,
    Present(FileVersion),
}

/// Reads only the destination identity needed to bind an overwrite decision.
pub(crate) fn observe_target(path: &Path) -> io::Result<ObservedTarget> {
    match files().read(path, MAX_FILE_BYTES) {
        Ok(data) => Ok(ObservedTarget::Present(version_of(&data))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(ObservedTarget::Missing),
        Err(err) => Err(err),
    }
}

/// Why a file was not saved.
#[derive(Debug)]
pub enum SaveError {
    /// The file on disk is not the one that was opened or last saved. It was left alone.
    Conflict(String),
    Io(io::Error),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SaveError::Conflict(why) => write!(
                f,
                "{}",
                t!(
                    "{why}. /editor overwrite saves yours; /editor revert takes the one on disk",
                    why
                )
            ),
            SaveError::Io(err) => write!(f, "{err}"),
        }
    }
}

/// Why a file could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The file is bigger than [`MAX_FILE_BYTES`].
    TooLarge,
    /// The bytes are not valid UTF-8.
    NotUtf8,
    /// Reading the file failed.
    Io(io::Error),
}

impl OpenError {
    /// Whether the robotou server could not be asked, which says nothing about the file.
    pub fn no_server(&self) -> bool {
        use io::ErrorKind::{ConnectionAborted, NotConnected, TimedOut};
        matches!(self, OpenError::Io(e)
            if matches!(e.kind(), ConnectionAborted | NotConnected | TimedOut))
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::TooLarge => write!(f, "larger than 20 MB"),
            OpenError::NotUtf8 => write!(f, "not UTF-8 text"),
            OpenError::Io(err) => write!(f, "{err}"),
        }
    }
}

/// Highlight spans of the lines `lines`, valid for one text version and language. The spans hold
/// absolute byte offsets into the whole text.
#[derive(Debug, Clone)]
struct HighlightCache {
    version: u64,
    language: Option<Language>,
    lines: Range<usize>,
    spans: Vec<Span>,
}

/// What the language servers have been told about this buffer.
#[derive(Debug, Clone, Default)]
struct LspSync {
    /// The document was opened with the server (`DocSync::Open` was sent).
    opened: bool,
    /// Sequence number of the last change handed out; the next change gets a higher one.
    seq: u64,
    /// Edits since the last hand-out, in the order they were made.
    pending: Vec<(Option<LspRange>, String)>,
    /// Undo or redo replaced the whole text: send the full text instead of the edits.
    full: bool,
}

/// A message for the language servers about this buffer, as [`Buffer::lsp_next`] returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspNext {
    /// The document is new to the servers: its full text and the version.
    Open {
        /// Version of the text.
        version: u64,
        /// The whole text.
        text: String,
    },
    /// The text changed: the edits in order, with the version of the result.
    Change {
        /// Version of the text after the edits.
        version: u64,
        /// The edits; `None` as the range means the new text replaces everything.
        changes: Vec<(Option<LspRange>, String)>,
    },
}

/// Consecutive edits of the same kind share one undo step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Typing,
    Deleting,
}

/// One cursor after the main cursor. Its position and selection are public for drawing and tests;
/// the other fields keep vertical movement and "remove last cursor" independent per cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtraCursor {
    pub cursor: Pos,
    pub anchor: Option<Pos>,
    goal_col: Option<usize>,
    add_col: Option<usize>,
    added: u64,
}

/// The state before an edit, kept on the undo or redo stack.
#[derive(Debug, Clone)]
pub struct Edit {
    pub(crate) text: Rope,
    pub(crate) cursor: Pos,
    pub(crate) anchor: Option<Pos>,
    pub(crate) extra_cursors: Vec<ExtraCursor>,
    cursor_serial: u64,
    add_col: Option<usize>,
    pub(crate) version: u64,
}

/// A text-changing editor operation was refused before it changed any buffer state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditRefused;

/// One operation's clean-to-dirty publication admission. Dropping an unused admission restores
/// the clean notification, so no command, key, error, or no-op exit can lend it to a later edit.
pub(crate) struct DirtyTransition {
    active: Rc<Cell<u64>>,
    id: u64,
    hook: Option<robotou_core::DirtyPathHook>,
    path: Option<PathBuf>,
    owner: bool,
}

impl Drop for DirtyTransition {
    fn drop(&mut self) {
        if self.owner && self.active.get() == self.id {
            if let (Some(hook), Some(path)) = (&self.hook, &self.path) {
                hook.notify(path, false);
            }
            self.active.set(0);
        }
    }
}

/// One open file and its editing state.
#[derive(Debug)]
pub struct Buffer {
    pub(crate) notebook: Option<Box<crate::notebook::Notebook>>,
    /// Stable identity of this in-memory buffer, independent of its path or tab position.
    identity: u64,
    /// File on disk; `None` for an untitled buffer.
    pub path: Option<PathBuf>,
    /// The text.
    pub rope: Rope,
    /// Cursor position.
    pub cursor: Pos,
    /// Other end of the selection, if any.
    pub anchor: Option<Pos>,
    /// Further cursors, sorted by their position in the text.
    pub extra_cursors: Vec<ExtraCursor>,
    /// Sequence used to remove the most recently added cursor.
    cursor_serial: u64,
    /// Top line and left display cell of the view.
    pub scroll: (usize, usize),
    /// Language used for highlighting; `None` means plain text.
    pub language: Option<Language>,
    /// Name shown instead of the file name, e.g. `diff: src/main.rs` for a scratch buffer.
    pub title: Option<String>,
    /// A read-only buffer (a diff): edits are refused and it cannot be saved.
    pub read_only: bool,
    /// A local copy of a remote host's file: it is not reopened from a session, since the copy
    /// means nothing without its host. (Its language server runs on the host.)
    pub remote_copy: bool,
    dirty_path_hook: Option<robotou_core::DirtyPathHook>,
    dirty_path_key: Option<PathBuf>,
    active_dirty_transition: Rc<Cell<u64>>,
    pub(crate) scroll_content: robotou_core::scrollbar::ScrollContent,
    /// Identifies the current text. Every edit gives a new value, and undo or redo gives back the
    /// value of the state it restores, so equal values always mean equal text.
    version: u64,
    /// The version at load or the last save. The buffer is dirty while the two differ.
    saved_version: u64,
    /// The file's contents at load or the last save; `None` when it is not there yet.
    on_disk: Option<FileVersion>,
    /// Last version handed out by [`Buffer::touch`].
    next_version: u64,
    /// What the language servers know about the text.
    lsp: LspSync,
    /// Diagnostics of the file, as the language server last published them. Their ranges are not
    /// moved by later edits; the next publish replaces them.
    pub diagnostics: Vec<Diagnostic>,
    /// Highlights of a window of lines, computed by [`Buffer::refresh_highlights`].
    highlight_cache: Option<HighlightCache>,
    /// Undo steps, oldest first.
    pub undo: Vec<Edit>,
    /// Redo steps, most recent undo last.
    pub redo: Vec<Edit>,
    /// Column Up and Down try to keep.
    goal_col: Option<usize>,
    /// Display column repeated cursor-add commands try to keep.
    add_col: Option<usize>,
    /// Group of the last edit, so that consecutive edits can merge.
    last_group: Option<Group>,
    /// A word selected by the matching command still uses whole-word matches on later presses.
    match_word: Option<String>,
    /// Lines (zero based) highlighted after a change by the agent, until the instant passes.
    flash: Option<(Instant, Vec<usize>)>,
}

/// Display width of one char. A tab is [`TAB_WIDTH`] cells.
pub fn char_width(c: char) -> usize {
    if c == '\t' {
        TAB_WIDTH
    } else {
        UnicodeWidthChar::width(c).unwrap_or(1)
    }
}

/// Number of leading spaces and tabs.
fn indent_len(text: &str) -> usize {
    text.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

/// Char class used by word moves: 1 for word chars, 2 for punctuation, 0 for whitespace.
fn word_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

#[derive(Clone, Copy)]
struct CursorState {
    cursor: Pos,
    anchor: Option<Pos>,
    goal_col: Option<usize>,
    add_col: Option<usize>,
    added: u64,
    main: bool,
}

#[derive(Clone, Copy)]
enum AnchorEdit {
    Transform,
    Clear,
    Result(isize),
}

#[derive(Clone, Copy)]
struct EditOwner {
    id: u64,
    cursor: isize,
    anchor: AnchorEdit,
}

struct CursorEdit {
    owners: Vec<EditOwner>,
    range: Range<usize>,
    text: String,
}

fn state_selection(state: CursorState) -> Option<(Pos, Pos)> {
    let anchor = state.anchor?;
    if anchor == state.cursor {
        None
    } else if anchor < state.cursor {
        Some((anchor, state.cursor))
    } else {
        Some((state.cursor, anchor))
    }
}

fn minimal_char_splice(old: &str, new: &str) -> (Range<usize>, String) {
    let old: Vec<char> = old.chars().collect();
    let new: Vec<char> = new.chars().collect();
    let shortest = old.len().min(new.len());
    let prefix = (0..shortest).take_while(|&i| old[i] == new[i]).count();
    let suffix = (0..shortest - prefix)
        .take_while(|&i| old[old.len() - 1 - i] == new[new.len() - 1 - i])
        .count();
    (
        prefix..old.len() - suffix,
        new[prefix..new.len() - suffix].iter().collect(),
    )
}

// One wire snapshot can contain edits on both sides of a cursor. Map through
// the unchanged islands too, without making the UI wait on a quadratic diff.
fn peer_ranges(old: &str, range: Range<usize>, replacement: &str) -> Vec<(Range<usize>, usize)> {
    let inserted = replacement.chars().count();
    if range.is_empty() || inserted == 0 {
        return vec![(range, inserted)];
    }
    let before: Vec<_> = old.chars().skip(range.start).take(range.len()).collect();
    let after: Vec<_> = replacement.chars().collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(8);
    let ops = similar::capture_diff_slices_deadline(
        similar::Algorithm::Myers,
        &before,
        &after,
        Some(deadline),
    );
    ops.into_iter()
        .filter(|op| op.tag() != similar::DiffTag::Equal)
        .map(|op| {
            let old = op.old_range();
            (
                range.start + old.start..range.start + old.end,
                op.new_range().len(),
            )
        })
        .collect()
}

fn map_peer_index(index: usize, range: &Range<usize>, inserted: usize, right_edge: bool) -> usize {
    if index < range.start || (index == range.start && (right_edge || !range.is_empty())) {
        index
    } else if index < range.end {
        range.start + inserted
    } else if inserted >= range.len() {
        index + inserted - range.len()
    } else {
        index - (range.len() - inserted)
    }
}

impl Buffer {
    /// An empty buffer with no file name.
    pub fn untitled() -> Buffer {
        Buffer::from_text(None, "")
    }

    /// A buffer holding `text`, not dirty, cursor at the start.
    pub fn from_text(path: Option<PathBuf>, text: &str) -> Buffer {
        Buffer {
            notebook: crate::notebook::Notebook::open(path.as_deref(), text),
            identity: NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            language: path.as_deref().and_then(Language::from_path),
            path,
            title: None,
            read_only: false,
            remote_copy: false,
            dirty_path_hook: None,
            dirty_path_key: None,
            active_dirty_transition: Rc::new(Cell::new(0)),
            rope: Rope::from_str(text),
            cursor: (0, 0),
            anchor: None,
            extra_cursors: Vec::new(),
            cursor_serial: 0,
            scroll: (0, 0),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            version: 0,
            saved_version: 0,
            on_disk: None,
            next_version: 0,
            lsp: LspSync::default(),
            diagnostics: Vec::new(),
            highlight_cache: None,
            undo: Vec::new(),
            redo: Vec::new(),
            goal_col: None,
            add_col: None,
            last_group: None,
            match_word: None,
            flash: None,
        }
    }

    /// Highlights `lines` (zero based) for [`FLASH_FOR`], e.g. the lines an agent changed.
    pub fn flash_lines(&mut self, lines: Vec<usize>) {
        self.flash = Some((Instant::now() + FLASH_FOR, lines));
    }

    /// The lines still highlighted by [`Buffer::flash_lines`].
    pub fn flashing(&self) -> &[usize] {
        match &self.flash {
            Some((until, lines)) if Instant::now() < *until => lines,
            _ => &[],
        }
    }

    /// Ends a highlight that has run out. Returns true when one was ended.
    pub fn expire_flash(&mut self) -> bool {
        match &self.flash {
            Some((until, _)) if Instant::now() >= *until => {
                self.flash = None;
                true
            }
            _ => false,
        }
    }

    /// An unsaved recovery copy, including when the edit deleted all text. No disk
    /// version is adopted: ordinary Save must refuse any pre-existing destination.
    pub(crate) fn recovered(path: PathBuf, text: &str, cursor: Pos) -> Self {
        let mut buf = Self::from_text(Some(path), text);
        buf.cursor = buf.clamp(cursor);
        buf.touch();
        buf
    }

    /// Reads a file. Refuses files over [`MAX_FILE_BYTES`] and files that are not UTF-8.
    pub fn open(path: &Path) -> Result<Buffer, OpenError> {
        let (text, version) = read_file(path)?;
        let mut buffer = Buffer::from_text(Some(path.to_path_buf()), &text);
        buffer.on_disk = Some(version);
        Ok(buffer)
    }

    /// Writes the text to its file and clears the dirty flag, unless the file was changed, deleted
    /// or made by another program since it was opened or last saved; with `over`, whatever is
    /// there. Untitled buffers cannot be saved.
    pub fn save(&mut self, over: bool) -> Result<(), SaveError> {
        let base = match self.on_disk {
            // The copy of a host's file is only robotou's: the text is kept in it whatever
            // happens, and then checked against the host's file.
            _ if over || self.remote_copy => WriteBase::Any,
            Some(version) => WriteBase::Version(version),
            None => WriteBase::New,
        };
        self.save_with_base(base)
    }

    /// Saves only if the destination is still the exact version shown to the user.
    pub(crate) fn save_over_observed(&mut self, observed: ObservedTarget) -> Result<(), SaveError> {
        let base = match observed {
            ObservedTarget::Missing => WriteBase::New,
            ObservedTarget::Present(version) => WriteBase::Version(version),
        };
        self.save_with_base(base)
    }

    fn save_with_base(&mut self, base: WriteBase) -> Result<(), SaveError> {
        self.write_to(base, None)
    }

    /// Adopt the filename only after exclusive creation succeeded. A conflict or
    /// I/O failure leaves an untitled buffer, its dirty state and undo history intact.
    pub(crate) fn save_untitled(&mut self, path: PathBuf) -> Result<(), SaveError> {
        debug_assert!(self.path.is_none());
        self.write_to(WriteBase::New, Some(path))
    }

    fn write_to(&mut self, base: WriteBase, new_path: Option<PathBuf>) -> Result<(), SaveError> {
        let refused = |why| Err(SaveError::Io(io::Error::other(why)));
        if self.read_only {
            return refused(t!("read-only buffer cannot be saved"));
        }
        let Some(path) = new_path.as_ref().or(self.path.as_ref()) else {
            return refused(t!("untitled buffer has no file name"));
        };
        let data = self.rope.to_string().into_bytes();
        let version = version_of(&data);
        match files().write(path, base, data) {
            Ok(Ok(_)) => {
                let was_dirty = self.dirty();
                self.saved_version = self.version;
                self.on_disk = Some(version);
                if was_dirty {
                    self.notify_dirty(false);
                }
                if let Some(path) = new_path {
                    self.set_path(path);
                }
                Ok(())
            }
            Ok(Err(why)) => Err(SaveError::Conflict(why)),
            Err(e) => Err(SaveError::Io(e)),
        }
    }

    /// Whether the file on disk was `version` when it was opened or last saved.
    pub(crate) fn is_on_disk(&self, version: FileVersion) -> bool {
        self.on_disk == Some(version)
    }

    /// Takes `text`, the file as it is on disk, as an edit: undo brings back what was here.
    pub(crate) fn take_from_disk(
        &mut self,
        text: &str,
        version: FileVersion,
    ) -> Result<(), EditRefused> {
        if self.rope != text {
            let cursor = self.cursor;
            self.replace_char_ranges(&[(0..self.rope.len_chars(), text.to_string())])?;
            self.cursor = self.clamp(cursor);
        }
        let was_dirty = self.dirty();
        self.saved_version = self.version;
        self.on_disk = Some(version);
        if was_dirty {
            self.notify_dirty(false);
        }
        Ok(())
    }

    /// True when the text differs from what was loaded or last saved. Undoing back to the saved
    /// text makes the buffer clean again.
    pub fn dirty(&self) -> bool {
        self.version != self.saved_version
    }

    /// Stable identity of this open buffer, independent of its current path or tab position.
    pub fn identity(&self) -> u64 {
        self.identity
    }

    /// Carries the logical document identity across a clean disk reload and advances its epoch.
    pub(crate) fn inherit_reload_identity(&mut self, old: &Buffer) {
        self.identity = old.identity;
        self.next_version = old.next_version.saturating_add(1);
        self.version = self.next_version;
        self.saved_version = self.version;
    }

    /// Identifier of the current text; changes with every edit.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Monotonic edit epoch; unlike [`Buffer::version`], undo never moves this backwards.
    pub fn edit_epoch(&self) -> u64 {
        self.next_version
    }

    /// Installs the app-owned dirty-state hook and synchronizes this buffer's current state.
    pub(crate) fn set_dirty_path_hook(&mut self, hook: Option<robotou_core::DirtyPathHook>) {
        self.dirty_path_key = hook
            .as_ref()
            .zip(self.path.as_deref())
            .map(|(hook, path)| hook.normalize(path));
        self.dirty_path_hook = hook;
        self.notify_dirty(self.dirty());
    }

    fn notify_dirty(&self, dirty: bool) -> bool {
        match (&self.dirty_path_hook, &self.dirty_path_key) {
            (Some(hook), Some(path)) => hook.notify(path, dirty),
            _ => true,
        }
    }

    /// Starts one editor operation's publication admission. Nested buffer mutation helpers reuse
    /// this operation only while its guard is alive.
    pub(crate) fn request_dirty_transition(&mut self) -> Result<DirtyTransition, EditRefused> {
        if self.dirty() {
            return Ok(DirtyTransition {
                active: self.active_dirty_transition.clone(),
                id: 0,
                hook: None,
                path: None,
                owner: false,
            });
        }
        let active = self.active_dirty_transition.get();
        if active != 0 {
            return Ok(DirtyTransition {
                active: self.active_dirty_transition.clone(),
                id: active,
                hook: None,
                path: None,
                owner: false,
            });
        }
        if !self.notify_dirty(true) {
            return Err(EditRefused);
        }
        let id = NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed).max(1);
        self.active_dirty_transition.set(id);
        Ok(DirtyTransition {
            active: self.active_dirty_transition.clone(),
            id,
            hook: self.dirty_path_hook.clone(),
            path: self.dirty_path_key.clone(),
            owner: true,
        })
    }

    /// Makes the admission decision for a directly invoked buffer mutation.
    fn admit_mutation(&mut self) -> Result<DirtyTransition, EditRefused> {
        self.request_dirty_transition()
    }

    /// Marks the text as changed: gives it a new version and consumes this operation's admission.
    fn touch(&mut self) {
        self.next_version += 1;
        self.version = self.next_version;
        self.active_dirty_transition.set(0);
        self.scroll_content.changed();
    }

    /// The next message for the language servers, or `None` when there is nothing new to say.
    /// The first call gives the full text as the opening; later calls give the edits made since
    /// the previous call. Untitled and read-only buffers have nothing to say.
    /// The file moved to `path`: its language follows the new name, and the next
    /// [`Buffer::lsp_next`] opens it anew (the version keeps counting up).
    pub fn set_path(&mut self, path: PathBuf) {
        if self.dirty() {
            self.notify_dirty(false);
        }
        self.language = Language::from_path(&path);
        self.dirty_path_key = self
            .dirty_path_hook
            .as_ref()
            .map(|hook| hook.normalize(&path));
        self.path = Some(path);
        if self.dirty() {
            self.notify_dirty(true);
        }
        self.lsp.opened = false;
        self.lsp.pending.clear();
        self.lsp.full = false;
        self.highlight_cache = None;
        self.diagnostics.clear();
    }

    pub fn lsp_next(&mut self) -> Option<LspNext> {
        if self.path.is_none() || self.read_only {
            return None;
        }
        if !self.lsp.opened {
            self.lsp.opened = true;
            self.lsp.pending.clear();
            self.lsp.full = false;
            return Some(LspNext::Open {
                version: self.lsp.seq,
                text: self.rope.to_string(),
            });
        }
        if !self.lsp.full && self.lsp.pending.is_empty() {
            return None;
        }
        self.lsp.seq += 1;
        let changes = if std::mem::take(&mut self.lsp.full) {
            self.lsp.pending.clear();
            vec![(None, self.rope.to_string())]
        } else {
            std::mem::take(&mut self.lsp.pending)
        };
        Some(LspNext::Change {
            version: self.lsp.seq,
            changes,
        })
    }

    /// The version the language servers have for this buffer after the last [`Buffer::lsp_next`].
    pub fn lsp_version(&self) -> u64 {
        self.lsp.seq
    }

    /// True when the language servers were told about this buffer and so should hear it closed.
    pub fn lsp_opened(&self) -> bool {
        self.lsp.opened
    }

    /// Highlights the lines `first..=last` (and [`HIGHLIGHT_CONTEXT_LINES`] around them) unless
    /// the cache already covers them for this text and language. Files of 1 MB or more and plain
    /// text get no spans.
    pub fn refresh_highlights(&mut self, first: usize, last: usize) {
        let count = self.line_count();
        let first = first.min(count - 1);
        let last = last.min(count - 1).max(first);
        let fresh = self.highlight_cache.as_ref().is_some_and(|c| {
            c.version == self.version
                && c.language == self.language
                && c.lines.start <= first
                && last < c.lines.end
        });
        if fresh {
            return;
        }
        let cache = match self.language {
            Some(lang) if self.rope.len_bytes() < MAX_HIGHLIGHT_BYTES => {
                let start = first.saturating_sub(HIGHLIGHT_CONTEXT_LINES);
                let end = (last + 1 + HIGHLIGHT_CONTEXT_LINES).min(count);
                let from = self.rope.line_to_char(start);
                let to = self.rope.line_to_char(end);
                let base = self.rope.line_to_byte(start);
                let text = self.rope.slice(from..to).to_string();
                let spans = highlight::highlight(lang, &text)
                    .into_iter()
                    .map(|(range, capture)| (range.start + base..range.end + base, capture))
                    .collect();
                HighlightCache {
                    version: self.version,
                    language: self.language,
                    lines: start..end,
                    spans,
                }
            }
            _ => HighlightCache {
                version: self.version,
                language: self.language,
                lines: 0..count,
                spans: Vec::new(),
            },
        };
        self.highlight_cache = Some(cache);
    }

    /// Highlight spans (absolute byte ranges, sorted) of the last window computed by
    /// [`Buffer::refresh_highlights`] for the current text. Empty when there is none.
    pub fn highlight_spans(&self) -> &[Span] {
        match &self.highlight_cache {
            Some(c) if c.version == self.version && c.language == self.language => &c.spans,
            _ => &[],
        }
    }

    /// The file name, or `untitled`.
    pub fn name(&self) -> String {
        if let Some(title) = &self.title {
            return title.clone();
        }
        match &self.path {
            Some(path) => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            None => "untitled".to_string(),
        }
    }

    /// Number of lines. An empty text has one line.
    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    /// Length of a line in chars, without its line break.
    pub fn line_len(&self, line: usize) -> usize {
        let slice = self.rope.line(line);
        let n = slice.len_chars();
        if n >= 1 && slice.char(n - 1) == '\n' {
            if n >= 2 && slice.char(n - 2) == '\r' {
                n - 2
            } else {
                n - 1
            }
        } else {
            n
        }
    }

    /// The chars of a line, without its line break.
    pub fn line_chars(&self, line: usize) -> impl Iterator<Item = char> + '_ {
        let n = self.line_len(line);
        self.rope.line(line).chars().take(n)
    }

    /// A line as text, without its line break.
    pub fn line_text(&self, line: usize) -> String {
        self.line_chars(line).collect()
    }

    /// The position after the last char.
    pub fn end_of_text(&self) -> Pos {
        let last = self.line_count() - 1;
        (last, self.line_len(last))
    }

    /// Clamps a position into the text.
    pub fn clamp(&self, (line, col): Pos) -> Pos {
        let line = line.min(self.line_count() - 1);
        (line, col.min(self.line_len(line)))
    }

    /// Char index in the rope of a position.
    pub fn char_index(&self, (line, col): Pos) -> usize {
        self.rope.line_to_char(line) + col
    }

    /// Position of a char index in the rope.
    pub fn pos_at(&self, index: usize) -> Pos {
        let line = self.rope.char_to_line(index);
        (line, index - self.rope.line_to_char(line))
    }

    fn cursor_states(&self) -> Vec<CursorState> {
        let mut states = Vec::with_capacity(self.extra_cursors.len() + 1);
        states.push(CursorState {
            cursor: self.cursor,
            anchor: self.anchor,
            goal_col: self.goal_col,
            add_col: self.add_col,
            added: 0,
            main: true,
        });
        states.extend(self.extra_cursors.iter().map(|cursor| CursorState {
            cursor: cursor.cursor,
            anchor: cursor.anchor,
            goal_col: cursor.goal_col,
            add_col: cursor.add_col,
            added: cursor.added,
            main: false,
        }));
        states
    }

    fn set_cursor_states(&mut self, states: Vec<CursorState>) {
        self.extra_cursors.clear();
        for state in states {
            if state.main {
                self.cursor = state.cursor;
                self.anchor = state.anchor;
                self.goal_col = state.goal_col;
                self.add_col = state.add_col;
            } else {
                self.extra_cursors.push(ExtraCursor {
                    cursor: state.cursor,
                    anchor: state.anchor,
                    goal_col: state.goal_col,
                    add_col: state.add_col,
                    added: state.added,
                });
            }
        }
        self.extra_cursors.sort_by_key(|cursor| {
            let selection = state_selection(CursorState {
                cursor: cursor.cursor,
                anchor: cursor.anchor,
                goal_col: cursor.goal_col,
                add_col: cursor.add_col,
                added: cursor.added,
                main: false,
            });
            selection.unwrap_or((cursor.cursor, cursor.cursor))
        });
    }

    fn normalize_cursors(&mut self) {
        let mut states = self.cursor_states();
        for state in &mut states {
            state.cursor = self.clamp(state.cursor);
            state.anchor = state.anchor.map(|anchor| self.clamp(anchor));
        }
        states.sort_by_key(|state| {
            let range = state_selection(*state).unwrap_or((state.cursor, state.cursor));
            (range.0, range.1, !state.main)
        });
        let mut merged: Vec<CursorState> = Vec::with_capacity(states.len());
        for mut state in states {
            loop {
                let Some(last) = merged.last().copied() else {
                    merged.push(state);
                    break;
                };
                let a = state_selection(last);
                let b = state_selection(state);
                let overlaps = match (a, b) {
                    (Some((a0, a1)), Some((b0, b1))) => a0 < b1 && b0 < a1,
                    (Some((a0, a1)), None) => a0 < state.cursor && state.cursor < a1,
                    (None, Some((b0, b1))) => b0 < last.cursor && last.cursor < b1,
                    (None, None) => last.cursor == state.cursor,
                } || last.cursor == state.cursor;
                if !overlaps {
                    merged.push(state);
                    break;
                }
                merged.pop();
                let winner = if state.main { state } else { last };
                let first = a
                    .map(|range| range.0)
                    .unwrap_or(last.cursor)
                    .min(b.map(|range| range.0).unwrap_or(state.cursor));
                let end = a
                    .map(|range| range.1)
                    .unwrap_or(last.cursor)
                    .max(b.map(|range| range.1).unwrap_or(state.cursor));
                let forward = winner.anchor.is_none_or(|anchor| anchor <= winner.cursor);
                state = CursorState {
                    cursor: if forward { end } else { first },
                    anchor: (first != end).then_some(if forward { first } else { end }),
                    main: last.main || state.main,
                    ..winner
                };
            }
        }
        self.set_cursor_states(merged);
    }

    /// Number of cursors, including the main cursor.
    pub fn cursor_count(&self) -> usize {
        self.extra_cursors.len() + 1
    }

    /// True when editing happens at more than the main cursor.
    pub fn has_multiple_cursors(&self) -> bool {
        !self.extra_cursors.is_empty()
    }

    /// Goes back to the main cursor. Returns whether further cursors were removed.
    pub fn clear_extra_cursors(&mut self) -> bool {
        let had = !self.extra_cursors.is_empty();
        self.extra_cursors.clear();
        self.add_col = None;
        had
    }

    /// Adds a cursor at `pos`, or removes the further cursor already there. The main cursor is
    /// never removed. Returns false only at the cursor limit.
    pub fn toggle_extra_cursor(&mut self, pos: Pos) -> bool {
        let pos = self.clamp(pos);
        if let Some(index) = self
            .extra_cursors
            .iter()
            .position(|cursor| cursor.cursor == pos)
        {
            self.extra_cursors.remove(index);
            self.last_group = None;
            return true;
        }
        if self.cursor_count() >= MAX_CURSORS {
            return false;
        }
        self.cursor_serial += 1;
        self.extra_cursors.push(ExtraCursor {
            cursor: pos,
            anchor: None,
            goal_col: None,
            add_col: None,
            added: self.cursor_serial,
        });
        self.last_group = None;
        self.normalize_cursors();
        true
    }

    /// Removes the most recently added further cursor.
    pub fn remove_last_cursor(&mut self) -> bool {
        let Some((index, _)) = self
            .extra_cursors
            .iter()
            .enumerate()
            .max_by_key(|(_, cursor)| cursor.added)
        else {
            return false;
        };
        self.extra_cursors.remove(index);
        self.last_group = None;
        true
    }

    /// The selection as an ordered pair of positions, if there is one.
    pub fn selection(&self) -> Option<(Pos, Pos)> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            None
        } else if anchor < self.cursor {
            Some((anchor, self.cursor))
        } else {
            Some((self.cursor, anchor))
        }
    }

    /// True when some cursor selects text.
    pub fn has_selection(&self) -> bool {
        self.selection().is_some()
            || self
                .extra_cursors
                .iter()
                .any(|cursor| cursor.anchor.is_some_and(|anchor| anchor != cursor.cursor))
    }

    /// The selected text, if there is a selection.
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection()?;
        Some(
            self.rope
                .slice(self.char_index(start)..self.char_index(end))
                .to_string(),
        )
    }

    /// Lines touched by the selection (inclusive), or the cursor line. A selection that ends
    /// at column 0 does not include its last line.
    pub fn line_range(&self) -> (usize, usize) {
        match self.selection() {
            Some(((first, _), (last, last_col))) => {
                let last = if last_col == 0 && last > first {
                    last - 1
                } else {
                    last
                };
                (first, last)
            }
            None => (self.cursor.0, self.cursor.0),
        }
    }

    /// Display column (cells from the start of the line) of char column `col` on `line`.
    pub fn display_col(&self, line: usize, col: usize) -> usize {
        self.line_chars(line).take(col).map(char_width).sum()
    }

    /// Char column that covers display cell `x` on `line`. Cells past the end give the line
    /// length.
    pub fn col_at_display(&self, line: usize, x: usize) -> usize {
        let mut acc = 0;
        for (col, c) in self.line_chars(line).enumerate() {
            let w = char_width(c);
            if acc + w > x {
                return col;
            }
            acc += w;
        }
        self.line_len(line)
    }

    fn display_cols_many(&self, line: usize, queries: &mut [(usize, usize)], out: &mut [usize]) {
        queries.sort_unstable();
        let mut chars = self.line_chars(line);
        let mut col = 0;
        let mut display = 0;
        for &(wanted, index) in queries.iter() {
            while col < wanted {
                let Some(c) = chars.next() else {
                    break;
                };
                display += char_width(c);
                col += 1;
            }
            out[index] = display;
        }
    }

    fn cols_at_displays_many(
        &self,
        line: usize,
        queries: &mut [(usize, usize)],
        out: &mut [usize],
    ) {
        queries.sort_unstable();
        let mut chars = self.line_chars(line).peekable();
        let mut col = 0;
        let mut display = 0;
        for &(wanted, index) in queries.iter() {
            while let Some(c) = chars.peek().copied() {
                if display + char_width(c) > wanted {
                    break;
                }
                chars.next();
                display += char_width(c);
                col += 1;
            }
            out[index] = col;
        }
    }

    /// Adjusts the scroll so the cursor is inside a view of `height` lines and `width` cells.
    pub fn ensure_visible(&mut self, height: usize, width: usize) {
        let height = height.max(1);
        let width = width.max(1);
        let (line, col) = self.cursor;
        let x = self.display_col(line, col);
        if line < self.scroll.0 {
            self.scroll.0 = line;
        } else if line >= self.scroll.0 + height {
            self.scroll.0 = line + 1 - height;
        }
        if x < self.scroll.1 {
            self.scroll.1 = x;
        } else if x >= self.scroll.1 + width {
            self.scroll.1 = x + 1 - width;
        }
    }

    pub(crate) fn snapshot(&self) -> Edit {
        Edit {
            text: self.rope.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
            extra_cursors: self.extra_cursors.clone(),
            cursor_serial: self.cursor_serial,
            add_col: self.add_col,
            version: self.version,
        }
    }

    /// Records the state before an edit. An edit in the same group as the previous one joins
    /// its undo step.
    fn checkpoint(&mut self, group: Option<Group>) {
        let merge = group.is_some() && group == self.last_group;
        if !merge {
            let snap = self.snapshot();
            self.undo.push(snap);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        self.last_group = group;
        self.goal_col = None;
        self.add_col = None;
        self.match_word = None;
    }

    fn restore(&mut self, edit: Edit) {
        let was_dirty = self.dirty();
        let will_be_dirty = edit.version != self.saved_version;
        self.lsp.pending.clear();
        self.lsp.full = true;
        self.rope = edit.text;
        self.cursor = edit.cursor;
        self.anchor = edit.anchor;
        self.extra_cursors = edit.extra_cursors;
        self.cursor_serial = edit.cursor_serial;
        self.add_col = edit.add_col;
        self.version = edit.version;
        // Undo/redo restore the saved-state identity, not the revision seen by peers.
        self.next_version += 1;
        self.active_dirty_transition.set(0);
        if was_dirty && !will_be_dirty {
            self.notify_dirty(false);
        }
        self.scroll_content.changed();
        self.goal_col = None;
        self.last_group = None;
        self.match_word = None;
        self.normalize_cursors();
    }

    /// Undoes the last step. The boolean is false when there is nothing to undo.
    pub fn undo(&mut self) -> Result<bool, EditRefused> {
        let Some(edit) = self.undo.last() else {
            return Ok(false);
        };
        let _admission = if edit.version != self.version {
            Some(self.admit_mutation()?)
        } else {
            None
        };
        let edit = self.undo.pop().expect("the undo entry was inspected above");
        let now = self.snapshot();
        self.redo.push(now);
        self.restore(edit);
        Ok(true)
    }

    /// Redoes the last undone step. The boolean is false when there is nothing to redo.
    pub fn redo(&mut self) -> Result<bool, EditRefused> {
        let Some(edit) = self.redo.last() else {
            return Ok(false);
        };
        let _admission = if edit.version != self.version {
            Some(self.admit_mutation()?)
        } else {
            None
        };
        let edit = self.redo.pop().expect("the redo entry was inspected above");
        let now = self.snapshot();
        self.undo.push(now);
        self.restore(edit);
        Ok(true)
    }

    /// The position of a char index as a language-server position.
    fn lsp_pos(&self, index: usize) -> LspPos {
        let (line, col) = self.pos_at(index);
        LspPos::new(line as u32, col as u32)
    }

    /// Replaces the chars `range` with `text` and records the edit for the language servers.
    /// Every text change goes through here, so the servers hear about all of them.
    fn splice(&mut self, range: Range<usize>, text: &str) {
        if !self.read_only {
            let range_lsp = LspRange::new(self.lsp_pos(range.start), self.lsp_pos(range.end));
            self.lsp.pending.push((Some(range_lsp), text.to_string()));
        }
        if !range.is_empty() {
            self.rope.remove(range.clone());
        }
        if !text.is_empty() {
            self.rope.insert(range.start, text);
        }
    }

    fn cursor_range(&self, state: CursorState) -> Range<usize> {
        match state_selection(state) {
            Some((start, end)) => self.char_index(start)..self.char_index(end),
            None => {
                let at = self.char_index(state.cursor);
                at..at
            }
        }
    }

    /// Applies replacements computed against the unchanged text. Overlapping deletions are one
    /// edit, and every cursor is moved by the same transform.
    fn apply_cursor_edits(
        &mut self,
        mut edits: Vec<CursorEdit>,
        group: Option<Group>,
    ) -> Result<(), EditRefused> {
        edits.retain(|edit| {
            !edit.range.is_empty() || !edit.text.is_empty() || !edit.owners.is_empty()
        });
        if edits.is_empty() {
            self.last_group = None;
            self.normalize_cursors();
            return Ok(());
        }
        let _admission = self.admit_mutation()?;
        edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
        let mut joined: Vec<CursorEdit> = Vec::with_capacity(edits.len());
        for edit in edits {
            if let Some(previous) = joined.last_mut() {
                if edit.range.start < previous.range.end
                    && edit.text.is_empty()
                    && previous.text.is_empty()
                {
                    previous.range.end = previous.range.end.max(edit.range.end);
                    previous.owners.extend(edit.owners);
                    continue;
                }
            }
            joined.push(edit);
        }
        let edits = joined;
        let old_states: Vec<_> = self
            .cursor_states()
            .into_iter()
            .map(|state| {
                (
                    state,
                    self.char_index(state.cursor),
                    state.anchor.map(|anchor| self.char_index(anchor)),
                )
            })
            .collect();
        self.checkpoint(group);
        for edit in edits.iter().rev() {
            self.splice(edit.range.clone(), &edit.text);
        }

        let mut prefix = Vec::with_capacity(edits.len() + 1);
        prefix.push(0isize);
        let mut owners = std::collections::HashMap::new();
        for (index, edit) in edits.iter().enumerate() {
            for owner in &edit.owners {
                owners.insert(owner.id, (index, *owner));
            }
            let grown = edit.text.chars().count() as isize - edit.range.len() as isize;
            prefix.push(prefix[index] + grown);
        }
        let transform = |index: usize| {
            let before = edits.partition_point(|edit| edit.range.end <= index);
            if let Some(edit) = edits.get(before).filter(|edit| edit.range.start < index) {
                (edit.range.start as isize + prefix[before] + edit.text.chars().count() as isize)
                    .max(0) as usize
            } else {
                (index as isize + prefix[before]).max(0) as usize
            }
        };
        let result_at = |edit: usize, result: isize| {
            (edits[edit].range.start as isize + prefix[edit] + result).max(0) as usize
        };
        let mut next = Vec::with_capacity(old_states.len());
        for (mut state, old_cursor, old_anchor) in old_states {
            let id = if state.main { 0 } else { state.added };
            let owned = owners.get(&id).copied();
            let cursor = owned.map_or_else(
                || transform(old_cursor),
                |(edit, owner)| result_at(edit, owner.cursor),
            );
            state.cursor = self.pos_at(cursor.min(self.rope.len_chars()));
            state.anchor = match owned.map(|(_, owner)| owner.anchor) {
                Some(AnchorEdit::Clear) => None,
                Some(AnchorEdit::Result(result)) => {
                    let (edit, _) = owned.unwrap();
                    Some(self.pos_at(result_at(edit, result).min(self.rope.len_chars())))
                }
                Some(AnchorEdit::Transform) | None => old_anchor
                    .map(transform)
                    .map(|anchor| self.pos_at(anchor.min(self.rope.len_chars()))),
            };
            state.goal_col = None;
            state.add_col = None;
            next.push(state);
        }
        self.touch();
        self.set_cursor_states(next);
        self.normalize_cursors();
        Ok(())
    }

    fn insert_texts_grouped(&mut self, texts: &[String], group: Option<Group>) -> bool {
        self.normalize_cursors();
        let states = self.cursor_states();
        if states.len() != texts.len() {
            return false;
        }
        let edits = states
            .into_iter()
            .zip(texts)
            .map(|(state, text)| CursorEdit {
                owners: vec![EditOwner {
                    id: if state.main { 0 } else { state.added },
                    cursor: text.chars().count() as isize,
                    anchor: AnchorEdit::Clear,
                }],
                range: self.cursor_range(state),
                text: text.clone(),
            })
            .collect();
        self.apply_cursor_edits(edits, group).is_ok()
    }

    fn insert_grouped(&mut self, text: &str, group: Option<Group>) {
        self.normalize_cursors();
        let texts = vec![text.to_string(); self.cursor_count()];
        self.insert_texts_grouped(&texts, group);
    }

    /// Types one char. Replaces every selection, if any.
    pub fn insert_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.insert_grouped(c.encode_utf8(&mut buf), Some(Group::Typing));
    }

    /// Inserts text (for example a paste) at every cursor. Line endings are normalised to `\n`.
    pub fn insert_text(&mut self, text: &str) {
        let normal = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert_grouped(&normal, None);
    }

    /// Inserts one text at each cursor, in text order. False when normalization changed the count.
    pub fn insert_texts(&mut self, texts: &[String]) -> bool {
        self.normalize_cursors();
        let normal: Vec<String> = texts
            .iter()
            .map(|text| text.replace("\r\n", "\n").replace('\r', "\n"))
            .collect();
        let ordered = self.states_in_text_order();
        if ordered.len() != normal.len() {
            return false;
        }
        let by_id: std::collections::HashMap<u64, String> = ordered
            .into_iter()
            .zip(normal)
            .map(|(state, text)| (if state.main { 0 } else { state.added }, text))
            .collect();
        let texts: Vec<String> = self
            .cursor_states()
            .iter()
            .map(|state| by_id[&if state.main { 0 } else { state.added }].clone())
            .collect();
        self.insert_texts_grouped(&texts, None)
    }

    /// Inserts whole-line pieces at line starts. Pieces sharing a start keep cursor order.
    pub fn insert_texts_at_line_starts(&mut self, texts: &[String]) -> bool {
        self.normalize_cursors();
        let states = self.states_in_text_order();
        if states.len() != texts.len() {
            return false;
        }
        let mut edits: Vec<CursorEdit> = Vec::new();
        let mut result_chars = 0;
        for (state, text) in states.into_iter().zip(texts) {
            let at = self.rope.line_to_char(state.cursor.0);
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            let text_chars = text.chars().count();
            if let Some(edit) = edits.last_mut().filter(|edit| edit.range.start == at) {
                result_chars += text_chars;
                edit.text.push_str(&text);
                edit.owners.push(EditOwner {
                    id: if state.main { 0 } else { state.added },
                    cursor: result_chars as isize,
                    anchor: AnchorEdit::Clear,
                });
            } else {
                result_chars = text_chars;
                edits.push(CursorEdit {
                    owners: vec![EditOwner {
                        id: if state.main { 0 } else { state.added },
                        cursor: result_chars as isize,
                        anchor: AnchorEdit::Clear,
                    }],
                    range: at..at,
                    text,
                });
            }
        }
        self.apply_cursor_edits(edits, None).is_ok()
    }

    /// The Tab key: four spaces.
    pub fn tab(&mut self) {
        self.insert_grouped(&" ".repeat(TAB_WIDTH), Some(Group::Typing));
    }

    /// Enter: a line break followed by each cursor's current indentation.
    pub fn newline(&mut self) {
        self.normalize_cursors();
        let states = self.cursor_states();
        let mut indents: std::collections::HashMap<usize, Vec<char>> =
            std::collections::HashMap::new();
        for state in &states {
            let line = state_selection(*state)
                .map_or(state.cursor, |range| range.0)
                .0;
            indents.entry(line).or_insert_with(|| {
                self.line_chars(line)
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect()
            });
        }
        let texts: Vec<String> = states
            .iter()
            .map(|state| {
                let (line, col) = state_selection(*state).map_or(state.cursor, |range| range.0);
                let indent: String = indents[&line].iter().take(col).collect();
                format!("\n{indent}")
            })
            .collect();
        self.insert_texts_grouped(&texts, None);
    }

    /// Backspace: deletes every selection, or the char before each cursor.
    pub fn backspace(&mut self) {
        self.normalize_cursors();
        let mut selected = false;
        let edits: Vec<CursorEdit> = self
            .cursor_states()
            .into_iter()
            .filter_map(|state| {
                let mut range = self.cursor_range(state);
                selected |= !range.is_empty();
                if range.is_empty() {
                    if range.start == 0 {
                        return None;
                    }
                    range.start -= 1;
                }
                Some(CursorEdit {
                    owners: vec![EditOwner {
                        id: if state.main { 0 } else { state.added },
                        cursor: 0,
                        anchor: if state_selection(state).is_some() {
                            AnchorEdit::Clear
                        } else {
                            AnchorEdit::Transform
                        },
                    }],
                    range,
                    text: String::new(),
                })
            })
            .collect();
        let _ = self.apply_cursor_edits(edits, (!selected).then_some(Group::Deleting));
    }

    /// Delete: deletes every selection, or the char under each cursor.
    pub fn delete(&mut self) {
        self.normalize_cursors();
        let mut selected = false;
        let len = self.rope.len_chars();
        let edits: Vec<CursorEdit> = self
            .cursor_states()
            .into_iter()
            .filter_map(|state| {
                let mut range = self.cursor_range(state);
                selected |= !range.is_empty();
                if range.is_empty() {
                    if range.end >= len {
                        return None;
                    }
                    range.end += 1;
                }
                Some(CursorEdit {
                    owners: vec![EditOwner {
                        id: if state.main { 0 } else { state.added },
                        cursor: 0,
                        anchor: if state_selection(state).is_some() {
                            AnchorEdit::Clear
                        } else {
                            AnchorEdit::Transform
                        },
                    }],
                    range,
                    text: String::new(),
                })
            })
            .collect();
        let _ = self.apply_cursor_edits(edits, (!selected).then_some(Group::Deleting));
    }

    fn moved_state(&self, mut state: CursorState, target: Pos, extend: bool) -> CursorState {
        if extend {
            if state.anchor.is_none() {
                state.anchor = Some(state.cursor);
            }
        } else {
            state.anchor = None;
        }
        state.cursor = self.clamp(target);
        state.goal_col = None;
        state.add_col = None;
        state
    }

    fn move_cursors(&mut self, f: impl Fn(&Buffer, CursorState) -> CursorState) {
        let states = self
            .cursor_states()
            .into_iter()
            .map(|state| f(self, state))
            .collect();
        self.last_group = None;
        self.match_word = None;
        self.set_cursor_states(states);
        self.normalize_cursors();
    }

    /// Moves only the main cursor to `pos`. Direct jumps and clicks use this and leave multi-cursor
    /// mode; movement commands below move every cursor.
    pub fn move_to(&mut self, pos: Pos, extend: bool) {
        self.clear_extra_cursors();
        let state = self.moved_state(self.cursor_states()[0], pos, extend);
        self.set_cursor_states(vec![state]);
        self.last_group = None;
        self.match_word = None;
    }

    /// Moves every cursor to the same absolute position.
    pub fn move_all_to(&mut self, pos: Pos, extend: bool) {
        self.move_cursors(|buffer, state| buffer.moved_state(state, pos, extend));
    }

    /// Left arrow. Without `extend` each selection collapses to its start.
    pub fn move_left(&mut self, extend: bool) {
        self.move_cursors(|buffer, state| {
            let target = if !extend {
                state_selection(state).map(|range| range.0)
            } else {
                None
            }
            .unwrap_or_else(|| {
                let index = buffer.char_index(state.cursor);
                if index == 0 {
                    state.cursor
                } else {
                    buffer.pos_at(index - 1)
                }
            });
            buffer.moved_state(state, target, extend)
        });
    }

    /// Right arrow. Without `extend` each selection collapses to its end.
    pub fn move_right(&mut self, extend: bool) {
        self.move_cursors(|buffer, state| {
            let target = if !extend {
                state_selection(state).map(|range| range.1)
            } else {
                None
            }
            .unwrap_or_else(|| {
                let index = buffer.char_index(state.cursor);
                if index >= buffer.rope.len_chars() {
                    state.cursor
                } else {
                    buffer.pos_at(index + 1)
                }
            });
            buffer.moved_state(state, target, extend)
        });
    }

    /// Up (`delta` -1) or Down (`delta` 1) by any number of lines, keeping each goal column.
    pub fn move_vertical(&mut self, delta: isize, extend: bool) {
        self.move_cursors(|buffer, state| {
            let goal = state.goal_col.unwrap_or(state.cursor.1);
            let last = (buffer.line_count() - 1) as isize;
            let line = (state.cursor.0 as isize + delta).clamp(0, last) as usize;
            let col = goal.min(buffer.line_len(line));
            let mut state = buffer.moved_state(state, (line, col), extend);
            state.goal_col = Some(goal);
            state
        });
    }

    /// Home: first non-blank char of each line, or column 0 when already there.
    pub fn home(&mut self, extend: bool) {
        let states = self.cursor_states();
        let mut firsts = std::collections::HashMap::new();
        let states = states
            .into_iter()
            .map(|state| {
                let (line, col) = state.cursor;
                let first = *firsts.entry(line).or_insert_with(|| {
                    self.line_chars(line)
                        .take_while(|c| *c == ' ' || *c == '\t')
                        .count()
                });
                let target = if col == first { 0 } else { first };
                self.moved_state(state, (line, target), extend)
            })
            .collect();
        self.last_group = None;
        self.match_word = None;
        self.set_cursor_states(states);
        self.normalize_cursors();
    }

    /// End: the end of each line.
    pub fn end(&mut self, extend: bool) {
        self.move_cursors(|buffer, state| {
            let line = state.cursor.0;
            buffer.moved_state(state, (line, buffer.line_len(line)), extend)
        });
    }

    /// Ctrl+Left: start of the previous word at every cursor.
    pub fn word_left(&mut self, extend: bool) {
        self.move_cursors(|buffer, state| {
            let mut index = buffer.char_index(state.cursor);
            while index > 0 && word_class(buffer.rope.char(index - 1)) == 0 {
                index -= 1;
            }
            if index > 0 {
                let class = word_class(buffer.rope.char(index - 1));
                while index > 0 && word_class(buffer.rope.char(index - 1)) == class {
                    index -= 1;
                }
            }
            buffer.moved_state(state, buffer.pos_at(index), extend)
        });
    }

    /// Ctrl+Right: end of the next word at every cursor.
    pub fn word_right(&mut self, extend: bool) {
        self.move_cursors(|buffer, state| {
            let len = buffer.rope.len_chars();
            let mut index = buffer.char_index(state.cursor);
            while index < len && word_class(buffer.rope.char(index)) == 0 {
                index += 1;
            }
            if index < len {
                let class = word_class(buffer.rope.char(index));
                while index < len && word_class(buffer.rope.char(index)) == class {
                    index += 1;
                }
            }
            buffer.moved_state(state, buffer.pos_at(index), extend)
        });
    }

    fn states_in_text_order(&self) -> Vec<CursorState> {
        let mut states = self.cursor_states();
        states.sort_by_key(|state| {
            state_selection(*state)
                .map(|range| range.0)
                .unwrap_or(state.cursor)
        });
        states
    }

    /// Adds cursors one display row above or below every existing cursor. Duplicate positions at
    /// the ends collapse, so repeated commands grow the column by one line.
    pub fn add_cursors_vertical(&mut self, delta: isize) -> bool {
        self.normalize_cursors();
        let mut states = self.cursor_states();
        let mut goals = vec![0; states.len()];
        let mut sources: std::collections::BTreeMap<usize, Vec<(usize, usize)>> =
            std::collections::BTreeMap::new();
        let mut target_lines = vec![None; states.len()];
        for (index, state) in states.iter().enumerate() {
            let line = state.cursor.0 as isize + delta;
            if !(0..self.line_count() as isize).contains(&line) {
                continue;
            }
            target_lines[index] = Some(line as usize);
            if let Some(goal) = state.add_col {
                goals[index] = goal;
            } else {
                sources
                    .entry(state.cursor.0)
                    .or_default()
                    .push((state.cursor.1, index));
            }
        }
        for (line, queries) in &mut sources {
            self.display_cols_many(*line, queries, &mut goals);
        }
        let mut targets: std::collections::BTreeMap<usize, Vec<(usize, usize)>> =
            std::collections::BTreeMap::new();
        for (index, line) in target_lines.iter().enumerate() {
            if let Some(line) = line {
                targets
                    .entry(*line)
                    .or_default()
                    .push((goals[index], index));
            }
        }
        let mut cols = vec![0; states.len()];
        for (line, queries) in &mut targets {
            self.cols_at_displays_many(*line, queries, &mut cols);
        }
        let mut additions = Vec::new();
        for (index, state) in states.iter_mut().enumerate() {
            if let Some(line) = target_lines[index] {
                state.add_col = Some(goals[index]);
                additions.push((line, cols[index], goals[index]));
            }
        }
        self.set_cursor_states(states);
        additions.sort_unstable();
        additions.dedup_by_key(|addition| (addition.0, addition.1));
        let existing: std::collections::HashSet<Pos> = self
            .cursor_states()
            .into_iter()
            .filter(|state| state.anchor.is_none())
            .map(|state| state.cursor)
            .collect();
        let needed = additions
            .iter()
            .filter(|(line, col, _)| !existing.contains(&(*line, *col)))
            .count();
        if self.cursor_count() + needed > MAX_CURSORS {
            return false;
        }
        for (line, col, display) in additions {
            if existing.contains(&(line, col)) {
                continue;
            }
            self.cursor_serial += 1;
            self.extra_cursors.push(ExtraCursor {
                cursor: (line, col),
                anchor: None,
                goal_col: None,
                add_col: Some(display),
                added: self.cursor_serial,
            });
        }
        self.last_group = None;
        self.normalize_cursors();
        true
    }

    fn word_range_at_cursor(&self) -> Option<Range<usize>> {
        let len = self.rope.len_chars();
        if len == 0 {
            return None;
        }
        let mut at = self.char_index(self.cursor);
        if at == len || word_class(self.rope.char(at)) != 1 {
            if at == 0 || word_class(self.rope.char(at - 1)) != 1 {
                return None;
            }
            at -= 1;
        }
        let mut start = at;
        while start > 0 && word_class(self.rope.char(start - 1)) == 1 {
            start -= 1;
        }
        let mut end = at + 1;
        while end < len && word_class(self.rope.char(end)) == 1 {
            end += 1;
        }
        Some(start..end)
    }

    fn match_ranges(&self, needle: &str, whole_word: bool) -> Vec<Range<usize>> {
        if needle.is_empty() {
            return Vec::new();
        }
        let text = self.rope.to_string();
        text.match_indices(needle)
            .filter_map(|(byte, found)| {
                let start = self.rope.byte_to_char(byte);
                let end = start + found.chars().count();
                let boundary = !whole_word
                    || (start == 0 || word_class(self.rope.char(start - 1)) != 1)
                        && (end == self.rope.len_chars() || word_class(self.rope.char(end)) != 1);
                boundary.then_some(start..end)
            })
            .collect()
    }

    fn selected_char_ranges(&self) -> Vec<Range<usize>> {
        self.cursor_states()
            .into_iter()
            .filter_map(state_selection)
            .map(|(start, end)| self.char_index(start)..self.char_index(end))
            .collect()
    }

    fn match_needle(&mut self) -> Option<(String, bool)> {
        if let Some(text) = self.selected_text() {
            let whole_word = self.match_word.as_deref() == Some(text.as_str());
            if !whole_word {
                self.match_word = None;
            }
            return Some((text, whole_word));
        }
        let range = self.word_range_at_cursor()?;
        let text = self.rope.slice(range.clone()).to_string();
        self.match_word = Some(text.clone());
        self.anchor = Some(self.pos_at(range.start));
        self.cursor = self.pos_at(range.end);
        self.last_group = None;
        Some((text, true))
    }

    /// Selects the next exact match, wrapping once. A word taken from the cursor uses word
    /// boundaries. Returns false at the cursor limit or when there is no match to add.
    pub fn select_next_match(&mut self) -> bool {
        self.normalize_cursors();
        let Some((needle, whole_word)) = self.match_needle() else {
            self.normalize_cursors();
            return true;
        };
        let matches = self.match_ranges(&needle, whole_word);
        let selected = self.selected_char_ranges();
        let after = selected.iter().map(|range| range.end).max().unwrap_or(0);
        let next = matches
            .iter()
            .find(|range| range.start >= after && !selected.iter().any(|taken| taken == *range))
            .or_else(|| {
                matches
                    .iter()
                    .find(|range| !selected.iter().any(|taken| taken == *range))
            })
            .cloned();
        let Some(range) = next else {
            self.normalize_cursors();
            return true;
        };
        if self.cursor_count() >= MAX_CURSORS {
            self.normalize_cursors();
            return false;
        }
        self.cursor_serial += 1;
        self.extra_cursors.push(ExtraCursor {
            cursor: self.pos_at(range.end),
            anchor: Some(self.pos_at(range.start)),
            goal_col: None,
            add_col: None,
            added: self.cursor_serial,
        });
        self.normalize_cursors();
        true
    }

    /// Selects every exact match of the main selection or word at the cursor.
    pub fn select_all_matches(&mut self) -> bool {
        self.normalize_cursors();
        let Some((needle, whole_word)) = self.match_needle() else {
            self.normalize_cursors();
            return true;
        };
        let matches = self.match_ranges(&needle, whole_word);
        if matches.len() > MAX_CURSORS {
            self.normalize_cursors();
            return false;
        }
        let main = self
            .selection()
            .map(|(start, end)| self.char_index(start)..self.char_index(end));
        self.extra_cursors.clear();
        for range in matches {
            if main.as_ref() == Some(&range) {
                continue;
            }
            self.cursor_serial += 1;
            self.extra_cursors.push(ExtraCursor {
                cursor: self.pos_at(range.end),
                anchor: Some(self.pos_at(range.start)),
                goal_col: None,
                add_col: None,
                added: self.cursor_serial,
            });
        }
        self.normalize_cursors();
        true
    }

    /// Ctrl+A: selects the whole text and goes back to the main cursor.
    pub fn select_all(&mut self) {
        self.clear_extra_cursors();
        self.last_group = None;
        self.match_word = None;
        self.goal_col = None;
        self.add_col = None;
        self.anchor = Some((0, 0));
        self.cursor = self.end_of_text();
    }

    /// Drops the main selection, keeping the cursor.
    pub fn clear_selection(&mut self) {
        self.anchor = None;
        self.match_word = None;
    }

    /// Selects the chars `range` (char indices) and puts the cursor at its end.
    pub fn select_chars(&mut self, range: Range<usize>) {
        self.clear_extra_cursors();
        self.last_group = None;
        self.match_word = None;
        self.goal_col = None;
        self.add_col = None;
        self.anchor = Some(self.pos_at(range.start));
        self.cursor = self.pos_at(range.end);
    }

    /// Replaces the whole text as one ordinary editor change and one undo step.
    pub(crate) fn replace_text(&mut self, text: &str) -> Result<bool, EditRefused> {
        if self.rope == text {
            return Ok(false);
        }
        let (range, replacement) = minimal_char_splice(&self.rope.to_string(), text);
        self.replace_char_ranges(&[(range, replacement)])
    }

    /// Applies an unsaved peer's text without taking ownership of this editor's cursor state.
    /// Local history is discarded on a real change because its snapshots predate the peer edit
    /// and restoring one would silently remove that edit.
    pub fn apply_peer_text(&mut self, text: &str) -> Result<bool, EditRefused> {
        if self.read_only {
            return Err(EditRefused);
        }
        if self.rope == text {
            return Ok(false);
        }

        let old = self.rope.to_string();
        let (range, replacement) = minimal_char_splice(&old, text);
        let ranges = peer_ranges(&old, range.clone(), &replacement);
        let map = |index, right_edge| {
            ranges
                .iter()
                .rev()
                .fold(index, |i, (r, n)| map_peer_index(i, r, *n, right_edge))
        };
        let mut states: Vec<(CursorState, usize, Option<usize>)> = self
            .cursor_states()
            .into_iter()
            .map(|state| {
                let cursor = map(
                    self.char_index(state.cursor),
                    state.anchor.is_some_and(|a| a < state.cursor),
                );
                let anchor = state
                    .anchor
                    .map(|a| map(self.char_index(a), state.cursor < a));
                (state, cursor, anchor)
            })
            .collect();

        let _admission = self.admit_mutation()?;
        self.splice(range, &replacement);
        self.touch();
        for (state, cursor, anchor) in &mut states {
            state.cursor = self.pos_at(*cursor);
            state.anchor = (*anchor).map(|anchor| self.pos_at(anchor));
        }
        self.set_cursor_states(states.into_iter().map(|(state, _, _)| state).collect());
        self.normalize_cursors();
        self.undo.clear();
        self.redo.clear();
        self.last_group = None;
        self.match_word = None;
        Ok(true)
    }

    /// Replaces char ranges in one undo step. `edits` are sorted by start and do not overlap.
    /// The cursor goes to the end of the first replacement.
    pub fn replace_char_ranges(
        &mut self,
        edits: &[(Range<usize>, String)],
    ) -> Result<bool, EditRefused> {
        let Some((first, first_text)) = edits.first() else {
            return Ok(false);
        };
        let _admission = self.admit_mutation()?;
        self.checkpoint(None);
        self.clear_extra_cursors();
        for (range, text) in edits.iter().rev() {
            self.splice(range.clone(), text);
        }
        self.touch();
        let end = first.start + first_text.chars().count();
        self.anchor = None;
        self.cursor = self.pos_at(end);
        self.goal_col = None;
        Ok(true)
    }

    /// Applies edits from a language server as one undo step. The ranges refer to the text as it
    /// is now. Edits are spliced from the end of the text backwards, so each position is still
    /// valid when its edit runs; an edit that overlaps an earlier one is dropped. The cursor moves
    /// with the text: an edit that ends before it shifts it, one that contains it puts it after
    /// the new text.
    pub fn apply_edits(&mut self, edits: &[TextEditC]) -> Result<bool, EditRefused> {
        if edits.is_empty() || self.read_only {
            return Ok(false);
        }
        let mut ranges: Vec<(Range<usize>, &str)> = edits
            .iter()
            .map(|edit| {
                let start = self.clamp((
                    edit.range.start.line as usize,
                    edit.range.start.col as usize,
                ));
                let end = self.clamp((edit.range.end.line as usize, edit.range.end.col as usize));
                let (start, end) = (self.char_index(start), self.char_index(end));
                (start.min(end)..start.max(end), edit.text.as_str())
            })
            .collect();
        ranges.sort_by_key(|(range, _)| (range.start, range.end));
        let mut kept: Vec<(Range<usize>, &str)> = Vec::new();
        for item in ranges {
            if kept.last().is_some_and(|last| item.0.start < last.0.end) {
                continue;
            }
            kept.push(item);
        }

        let cursor = self.char_index(self.cursor) as isize;
        let mut delta: isize = 0;
        let mut inside = None;
        for (range, text) in &kept {
            let grown = text.chars().count() as isize - range.len() as isize;
            if range.end as isize <= cursor {
                delta += grown;
            } else if (range.start as isize) < cursor {
                inside = Some(range.start as isize + delta + text.chars().count() as isize);
                break;
            }
        }
        let new_cursor = inside.unwrap_or(cursor + delta).max(0) as usize;

        let _admission = self.admit_mutation()?;
        self.checkpoint(None);
        self.clear_extra_cursors();
        for (range, text) in kept.iter().rev() {
            self.splice(range.clone(), text);
        }
        self.touch();
        self.anchor = None;
        self.cursor = self.pos_at(new_cursor);
        self.goal_col = None;
        Ok(true)
    }

    fn state_line_range(state: CursorState) -> (usize, usize) {
        match state_selection(state) {
            Some(((first, _), (last, last_col))) => {
                let last = if last_col == 0 && last > first {
                    last - 1
                } else {
                    last
                };
                (first, last)
            }
            None => (state.cursor.0, state.cursor.0),
        }
    }

    fn command_line_ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges: Vec<_> = self
            .cursor_states()
            .into_iter()
            .map(Self::state_line_range)
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (first, last) in ranges {
            if let Some(previous) = merged.last_mut() {
                if first <= previous.1 + 1 {
                    previous.1 = previous.1.max(last);
                    continue;
                }
            }
            merged.push((first, last));
        }
        merged
    }

    /// Ctrl+D: copies each selected line range (or cursor line) below itself, once per line.
    pub fn duplicate_line(&mut self) {
        self.normalize_cursors();
        let ranges = self.command_line_ranges();
        let mut owners: Vec<Vec<CursorState>> = vec![Vec::new(); ranges.len()];
        for state in self.cursor_states() {
            let (state_first, state_last) = Self::state_line_range(state);
            let index = ranges.partition_point(|(_, last)| *last < state_first);
            if let Some((first, last)) = ranges.get(index) {
                if *first <= state_first && state_last <= *last {
                    owners[index].push(state);
                }
            }
        }
        let count = self.line_count();
        let edits = ranges
            .into_iter()
            .zip(owners)
            .map(|((first, last), states)| {
                let start = self.rope.line_to_char(first);
                let end = if last + 1 < count {
                    self.rope.line_to_char(last + 1)
                } else {
                    self.rope.len_chars()
                };
                let block = self.rope.slice(start..end).to_string();
                let prefix = usize::from(!block.ends_with('\n'));
                let text = if prefix == 0 {
                    block
                } else {
                    format!("\n{block}")
                };
                let owners = states
                    .into_iter()
                    .map(|state| EditOwner {
                        id: if state.main { 0 } else { state.added },
                        cursor: (prefix + self.char_index(state.cursor) - start) as isize,
                        anchor: state.anchor.map_or(AnchorEdit::Transform, |anchor| {
                            AnchorEdit::Result((prefix + self.char_index(anchor) - start) as isize)
                        }),
                    })
                    .collect();
                CursorEdit {
                    owners,
                    range: end..end,
                    text,
                }
            })
            .collect();
        let _ = self.apply_cursor_edits(edits, None);
    }

    /// Ctrl+Y: deletes selected lines (or cursor lines), once each, with their line breaks.
    pub fn delete_lines(&mut self) {
        self.normalize_cursors();
        let ranges = self.command_line_ranges();
        let mut owners: Vec<Vec<CursorState>> = vec![Vec::new(); ranges.len()];
        for state in self.cursor_states() {
            let (state_first, state_last) = Self::state_line_range(state);
            let index = ranges.partition_point(|(_, last)| *last < state_first);
            if let Some((first, last)) = ranges.get(index) {
                if *first <= state_first && state_last <= *last {
                    owners[index].push(state);
                }
            }
        }
        let count = self.line_count();
        let edits = ranges
            .into_iter()
            .zip(owners)
            .map(|((first, last), states)| {
                let mut start = self.rope.line_to_char(first);
                let end = if last + 1 < count {
                    self.rope.line_to_char(last + 1)
                } else {
                    self.rope.len_chars()
                };
                let (target, target_len) = if last + 1 < count {
                    (0, self.line_len(last + 1))
                } else if first > 0 {
                    let target = self.rope.line_to_char(first - 1);
                    start -= 1;
                    if start > 0 && self.rope.char(start - 1) == '\r' {
                        start -= 1;
                    }
                    (target as isize - start as isize, self.line_len(first - 1))
                } else {
                    (0, 0)
                };
                let owners = states
                    .into_iter()
                    .map(|state| EditOwner {
                        id: if state.main { 0 } else { state.added },
                        cursor: target + state.cursor.1.min(target_len) as isize,
                        anchor: AnchorEdit::Clear,
                    })
                    .collect();
                CursorEdit {
                    owners,
                    range: start..end,
                    text: String::new(),
                }
            })
            .collect();
        let _ = self.apply_cursor_edits(edits, None);
    }

    /// The pieces Ctrl+C copies, in text order. With selections there is one per cursor; without
    /// them, each whole line appears once.
    pub fn copy_parts(&self) -> Vec<String> {
        if self.has_selection() {
            return self
                .states_in_text_order()
                .into_iter()
                .map(|state| {
                    state_selection(state).map_or_else(String::new, |(start, end)| {
                        self.rope
                            .slice(self.char_index(start)..self.char_index(end))
                            .to_string()
                    })
                })
                .collect();
        }
        let mut lines: Vec<usize> = self
            .cursor_states()
            .iter()
            .map(|state| state.cursor.0)
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
            .into_iter()
            .map(|line| {
                let mut text = self.rope.line(line).to_string();
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                text
            })
            .collect()
    }

    /// The text Ctrl+C copies.
    pub fn copy_text(&self) -> String {
        let parts = self.copy_parts();
        if self.has_selection() {
            parts.join("\n")
        } else {
            parts.concat()
        }
    }

    /// Ctrl+X: removes what [`Buffer::copy_text`] returns and gives it back.
    pub fn cut_text(&mut self) -> String {
        let text = self.copy_text();
        if self.has_selection() {
            let edits = self
                .cursor_states()
                .into_iter()
                .filter_map(|state| {
                    let range = self.cursor_range(state);
                    (!range.is_empty()).then_some(CursorEdit {
                        owners: vec![EditOwner {
                            id: if state.main { 0 } else { state.added },
                            cursor: 0,
                            anchor: AnchorEdit::Clear,
                        }],
                        range,
                        text: String::new(),
                    })
                })
                .collect();
            let _ = self.apply_cursor_edits(edits, None);
        } else {
            self.delete_lines();
        }
        text
    }

    /// Moves every cursor to column 0 of its line.
    pub fn move_to_line_start(&mut self) {
        self.move_cursors(|buffer, state| buffer.moved_state(state, (state.cursor.0, 0), false));
    }

    /// Ctrl+/: adds `// ` to every non-blank line of the selection (or cursor line), or removes
    /// it when all of them already have it. The `//` goes at the smallest indentation.
    pub fn toggle_comment(&mut self) {
        let ranges = self.command_line_ranges();
        let selected: Vec<usize> = ranges
            .into_iter()
            .flat_map(|(first, last)| first..=last)
            .collect();
        let lines: Vec<(usize, String)> = selected
            .into_iter()
            .map(|line| (line, self.line_text(line)))
            .collect();
        let code: Vec<&String> = lines
            .iter()
            .map(|(_, text)| text)
            .filter(|text| !text.trim().is_empty())
            .collect();
        if code.is_empty() {
            return;
        }
        let uncomment = code
            .iter()
            .all(|line| line.trim_start_matches([' ', '\t']).starts_with("//"));
        let min_indent = code.iter().map(|line| indent_len(line)).min().unwrap_or(0);
        let edits = lines
            .into_iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(line, text)| {
                let (at, remove, insert) = if uncomment {
                    let indent = indent_len(&text);
                    let rest: String = text.chars().skip(indent).collect();
                    (indent, if rest.starts_with("// ") { 3 } else { 2 }, "")
                } else {
                    (min_indent, 0, "// ")
                };
                let start = self.rope.line_to_char(line) + at;
                CursorEdit {
                    owners: Vec::new(),
                    range: start..start + remove,
                    text: insert.to_string(),
                }
            })
            .collect();
        let _ = self.apply_cursor_edits(edits, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::LspPos;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A unique path under the system temp dir; removed when dropped.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str) -> TempFile {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir()
                .join(format!("robotou-editor-buffer-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("temp dir");
            TempFile(dir.join(name))
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    fn buf(text: &str) -> Buffer {
        Buffer::from_text(None, text)
    }

    #[test]
    fn typing_and_newline_keeps_indentation() {
        let mut b = buf("    let a = 1;");
        b.move_to((0, 14), false);
        b.newline();
        assert_eq!(b.line_text(1), "    ");
        assert_eq!(b.cursor, (1, 4));
        b.insert_char('x');
        assert_eq!(b.line_text(1), "    x");
        assert!(b.dirty());
    }

    #[test]
    fn backspace_and_delete_join_lines() {
        let mut b = buf("ab\ncd");
        b.move_to((1, 0), false);
        b.backspace();
        assert_eq!(b.rope.to_string(), "abcd");
        assert_eq!(b.cursor, (0, 2));
        b.delete();
        assert_eq!(b.rope.to_string(), "abd");
        b.move_to((0, 3), false);
        b.delete();
        assert_eq!(b.rope.to_string(), "abd", "delete at the end does nothing");
    }

    #[test]
    fn typing_replaces_selection() {
        let mut b = buf("hello world");
        b.move_to((0, 0), false);
        b.move_to((0, 5), true);
        assert_eq!(b.selected_text().as_deref(), Some("hello"));
        b.insert_char('X');
        assert_eq!(b.rope.to_string(), "X world");
        assert!(!b.has_selection());
    }

    #[test]
    fn undo_groups_typed_chars_and_redo_restores() {
        let mut b = buf("");
        for c in "abc".chars() {
            b.insert_char(c);
        }
        for c in "def".chars() {
            b.insert_char(c);
        }
        assert_eq!(b.undo.len(), 1, "consecutive typing is one step");
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "");
        assert!(b.redo().unwrap());
        assert_eq!(b.rope.to_string(), "abcdef");
        assert!(!b.redo().unwrap());
    }

    #[test]
    fn movement_breaks_typing_groups_and_new_edit_clears_redo() {
        let mut b = buf("");
        b.insert_char('a');
        b.insert_char('b');
        b.move_to((0, 0), false);
        b.insert_char('c');
        assert_eq!(b.rope.to_string(), "cab");
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "ab");
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "");
        assert!(b.redo().unwrap());
        assert_eq!(b.redo.len(), 1);
        b.insert_char('z');
        assert!(b.redo.is_empty(), "a new edit drops the redo steps");
    }

    #[test]
    fn duplicate_line_in_middle_and_at_end() {
        let mut b = buf("a\nb");
        b.move_to((0, 0), false);
        b.duplicate_line();
        assert_eq!(b.rope.to_string(), "a\na\nb");
        assert_eq!(b.cursor, (1, 0));

        let mut b = buf("a\nb");
        b.move_to((1, 1), false);
        b.duplicate_line();
        assert_eq!(b.rope.to_string(), "a\nb\nb");
        assert_eq!(b.cursor, (2, 1));
    }

    #[test]
    fn duplicate_moves_a_selection_ending_at_column_zero_to_the_copy() {
        let mut b = buf("abc\ndef");
        b.move_to((0, 0), false);
        b.move_to((1, 0), true);
        b.duplicate_line();
        assert_eq!(b.rope.to_string(), "abc\nabc\ndef");
        assert_eq!(b.cursor, (2, 0));
        assert_eq!(b.anchor, Some((1, 0)));

        b.insert_char('x');
        assert_eq!(b.rope.to_string(), "abc\nxdef");
    }

    #[test]
    fn delete_line_in_middle_and_last() {
        let mut b = buf("a\nb\nc");
        b.move_to((1, 0), false);
        b.delete_lines();
        assert_eq!(b.rope.to_string(), "a\nc");
        assert_eq!(b.cursor, (1, 0));

        let mut b = buf("a\nb");
        b.move_to((1, 0), false);
        b.delete_lines();
        assert_eq!(b.rope.to_string(), "a");
        assert_eq!(b.cursor, (0, 0));

        let mut b = buf("only");
        b.delete_lines();
        assert_eq!(b.rope.to_string(), "");
    }

    #[test]
    fn deleting_or_cutting_a_line_keeps_the_cursor_column() {
        let mut b = buf("abc\ndef");
        b.move_to((0, 2), false);
        b.delete_lines();
        assert_eq!(b.cursor, (0, 2));
        b.insert_char('x');
        assert_eq!(b.rope.to_string(), "dexf");

        let mut b = buf("abc\ndef");
        b.move_to((0, 2), false);
        assert_eq!(b.cut_text(), "abc\n");
        assert_eq!(b.cursor, (0, 2));
        b.insert_char('x');
        assert_eq!(b.rope.to_string(), "dexf");
    }

    #[test]
    fn cutting_an_empty_line_clears_an_empty_anchor() {
        let mut b = buf("");
        b.anchor = Some((0, 0));
        assert_eq!(b.cut_text(), "\n");
        assert_eq!(b.rope.to_string(), "");
        assert_eq!(b.cursor, (0, 0));
        assert_eq!(b.anchor, None);
        assert!(b.undo().unwrap());
        assert_eq!(b.anchor, Some((0, 0)));
    }

    #[test]
    fn toggle_comment_on_and_off_over_lines() {
        let mut b = buf("a\n  b\n\nc");
        b.move_to((0, 0), false);
        b.move_to((3, 1), true);
        b.toggle_comment();
        assert_eq!(b.rope.to_string(), "// a\n//   b\n\n// c");
        b.toggle_comment();
        assert_eq!(b.rope.to_string(), "a\n  b\n\nc");
    }

    #[test]
    fn toggle_comment_single_line_keeps_cursor_on_text() {
        let mut b = buf("    x = 1");
        b.move_to((0, 6), false);
        b.toggle_comment();
        assert_eq!(b.rope.to_string(), "    // x = 1");
        assert_eq!(b.cursor, (0, 9));
        b.toggle_comment();
        assert_eq!(b.rope.to_string(), "    x = 1");
        assert_eq!(b.cursor, (0, 6));
    }

    #[test]
    fn word_moves_skip_punctuation_and_spaces() {
        let mut b = buf("foo_bar baz.qux");
        b.move_to((0, 15), false);
        b.word_left(false);
        assert_eq!(b.cursor, (0, 12));
        b.word_left(false);
        assert_eq!(b.cursor, (0, 11));
        b.word_left(false);
        assert_eq!(b.cursor, (0, 8));
        b.move_to((0, 0), false);
        b.word_right(false);
        assert_eq!(b.cursor, (0, 7));
        b.word_right(false);
        assert_eq!(
            b.cursor,
            (0, 11),
            "skips the space, stops at the end of baz"
        );
        b.word_right(true);
        assert_eq!(
            b.selected_text().as_deref(),
            Some("."),
            "punctuation is its own word"
        );
    }

    #[test]
    fn vertical_moves_keep_goal_column() {
        let mut b = buf("long line\nab\nlonger line");
        b.move_to((0, 8), false);
        b.move_vertical(1, false);
        assert_eq!(b.cursor, (1, 2));
        b.move_vertical(1, false);
        assert_eq!(b.cursor, (2, 8));
    }

    #[test]
    fn home_is_smart_and_select_all_selects_everything() {
        let mut b = buf("   let x");
        b.move_to((0, 7), false);
        b.home(false);
        assert_eq!(b.cursor, (0, 3));
        b.home(false);
        assert_eq!(b.cursor, (0, 0));
        b.select_all();
        assert_eq!(b.selected_text().as_deref(), Some("   let x"));
    }

    #[test]
    fn clipboard_copies_and_cuts_whole_line_without_selection() {
        let mut b = buf("one\ntwo");
        b.move_to((1, 1), false);
        assert_eq!(b.copy_text(), "two\n");
        let cut = b.cut_text();
        assert_eq!(cut, "two\n");
        assert_eq!(b.rope.to_string(), "one");

        b.move_to((0, 0), false);
        b.move_to((0, 2), true);
        assert_eq!(b.copy_text(), "on");
        b.insert_text("a\r\nb");
        assert_eq!(b.rope.to_string(), "a\nbe");
    }

    #[test]
    fn a_multi_range_dirty_transition_reuses_its_cached_path_key() {
        let file = TempFile::new("multi.txt");
        let normalizations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dirty_notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut buffer = Buffer::from_text(Some(file.0.clone()), "abcd");
        buffer.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_normalized(
            {
                let normalizations = Arc::clone(&normalizations);
                move |path| {
                    normalizations.fetch_add(1, Ordering::SeqCst);
                    path.to_path_buf()
                }
            },
            {
                let dirty_notifications = Arc::clone(&dirty_notifications);
                move |_, dirty| {
                    if dirty {
                        dirty_notifications.fetch_add(1, Ordering::SeqCst);
                    }
                }
            },
        )));
        buffer
            .replace_char_ranges(&[(0..1, "x".into()), (2..3, "y".into())])
            .unwrap();
        assert_eq!(normalizations.load(Ordering::SeqCst), 1);
        assert_eq!(dirty_notifications.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_refused_dirty_transition_does_not_mutate_the_buffer() {
        let file = TempFile::new("busy.txt");
        let mut buffer = Buffer::from_text(Some(file.0.clone()), "kept");
        buffer.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        buffer.insert_char('x');
        assert_eq!(buffer.rope.to_string(), "kept");
        assert!(!buffer.dirty());
    }

    #[test]
    fn refused_multi_range_replacements_are_one_transaction() {
        let file = TempFile::new("busy-multi.txt");
        let calls = Arc::new(AtomicUsize::new(0));
        let mut buffer = Buffer::from_text(Some(file.0.clone()), "abcdef");
        buffer.move_to((0, 5), false);
        buffer.anchor = Some((0, 4));
        buffer.lsp.opened = true;
        buffer.lsp.pending.push((None, "older".into()));
        buffer.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            {
                let calls = Arc::clone(&calls);
                move |_, dirty| !dirty || calls.fetch_add(1, Ordering::SeqCst) > 0
            },
        )));

        let before = buffer.snapshot();
        let lsp = buffer.lsp.clone();
        let next_version = buffer.next_version;
        assert_eq!(
            buffer.replace_char_ranges(&[(4..6, "lengthening".into()), (0..1, "X".into())]),
            Err(EditRefused)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one admission decision");
        assert_eq!(buffer.rope, before.text);
        assert_eq!(buffer.version, before.version);
        assert_eq!(buffer.next_version, next_version);
        assert_eq!(buffer.cursor, before.cursor);
        assert_eq!(buffer.anchor, before.anchor);
        assert_eq!(buffer.extra_cursors, before.extra_cursors);
        assert!(buffer.undo.is_empty());
        assert!(buffer.redo.is_empty());
        assert_eq!(buffer.lsp.opened, lsp.opened);
        assert_eq!(buffer.lsp.seq, lsp.seq);
        assert_eq!(buffer.lsp.pending, lsp.pending);
        assert_eq!(buffer.lsp.full, lsp.full);
        assert!(!buffer.dirty());
    }

    #[test]
    fn refused_multi_edit_and_undo_redo_leave_all_history_untouched() {
        let file = TempFile::new("busy-history.txt");
        let mut buffer = Buffer::from_text(Some(file.0.clone()), "abc\ndef");
        buffer.insert_text("!");
        buffer.saved_version = buffer.version;
        let undo_before = buffer.undo.clone();
        let redo_before = buffer.redo.clone();
        let before = buffer.snapshot();
        buffer.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        assert_eq!(buffer.undo(), Err(EditRefused));
        assert_eq!(buffer.rope, before.text);
        assert_eq!(buffer.cursor, before.cursor);
        assert_eq!(buffer.anchor, before.anchor);
        assert_eq!(buffer.undo.len(), undo_before.len());
        assert_eq!(buffer.redo.len(), redo_before.len());

        buffer.set_dirty_path_hook(None);
        assert!(buffer.undo().unwrap());
        buffer.saved_version = buffer.version;
        let before_redo = buffer.snapshot();
        let undo_len = buffer.undo.len();
        let redo_len = buffer.redo.len();
        buffer.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        assert_eq!(buffer.redo(), Err(EditRefused));
        assert_eq!(buffer.rope, before_redo.text);
        assert_eq!(buffer.cursor, before_redo.cursor);
        assert_eq!(buffer.anchor, before_redo.anchor);
        assert_eq!(buffer.undo.len(), undo_len);
        assert_eq!(buffer.redo.len(), redo_len);

        let edit_before = buffer.snapshot();
        assert_eq!(
            buffer.apply_edits(&[edit((0, 0), (0, 1), "longer"), edit((1, 0), (1, 1), "D"),]),
            Err(EditRefused)
        );
        assert_eq!(buffer.rope, edit_before.text);
        assert_eq!(buffer.cursor, edit_before.cursor);
        assert_eq!(buffer.anchor, edit_before.anchor);
        assert_eq!(buffer.undo.len(), undo_len);
        assert_eq!(buffer.redo.len(), redo_len);
    }

    #[test]
    fn clean_to_dirty_transition_notifies_publication_gate_synchronously() {
        let file = TempFile::new("dirty.txt");
        let path = file.0.clone();
        let gate = Arc::new(robotou_core::LocalPublicationGate::default());
        let mut buffer = Buffer::from_text(Some(path.clone()), "");
        buffer.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new({
            let gate = Arc::clone(&gate);
            move |path, dirty| gate.set_dirty(path, dirty)
        })));
        buffer.insert_char('x');
        assert!(buffer.dirty());
        assert!(gate.admit(&path).is_none());
    }

    #[test]
    fn save_writes_file_and_reopen_reads_it_back() {
        let file = TempFile::new("notes.txt");
        let mut b = Buffer::from_text(Some(file.0.clone()), "");
        b.insert_text("first\nsecond");
        assert!(b.dirty());
        b.save(false).expect("save");
        assert!(!b.dirty());
        assert_eq!(fs::read_to_string(&file.0).unwrap(), "first\nsecond");

        let back = Buffer::open(&file.0).expect("reopen");
        assert_eq!(back.rope.to_string(), "first\nsecond");
        assert_eq!(back.name(), "notes.txt");
        assert!(!back.dirty());
    }

    #[test]
    fn a_save_keeps_line_endings_and_a_byte_order_mark() {
        for text in ["a\r\nb\r\n", "a\nb", "a\r\nb\nc\r", "\u{feff}a\r\n", ""] {
            let file = TempFile::new("endings.txt");
            fs::write(&file.0, text).unwrap();
            let mut b = Buffer::open(&file.0).expect("open");
            b.save(false).expect("save");
            assert_eq!(fs::read_to_string(&file.0).unwrap(), text);
        }
    }

    #[test]
    fn open_refuses_non_utf8_and_untitled_cannot_save() {
        let file = TempFile::new("binary.bin");
        fs::write(&file.0, [0xff, 0xfe, 0x00, 0x80]).unwrap();
        assert!(matches!(Buffer::open(&file.0), Err(OpenError::NotUtf8)));
        let mut untitled = Buffer::untitled();
        assert!(untitled.save(false).is_err());
        assert_eq!(untitled.name(), "untitled");
    }

    #[test]
    fn wide_chars_map_between_columns_and_cells() {
        let b = buf("日本a\tx");
        assert_eq!(b.display_col(0, 1), 2);
        assert_eq!(b.display_col(0, 2), 4);
        assert_eq!(b.display_col(0, 3), 5);
        assert_eq!(b.display_col(0, 4), 9, "a tab is four cells");
        assert_eq!(b.col_at_display(0, 0), 0);
        assert_eq!(b.col_at_display(0, 3), 1, "cell 3 is inside 本");
        assert_eq!(b.col_at_display(0, 4), 2);
        assert_eq!(b.col_at_display(0, 99), 5, "past the end gives the length");
    }

    #[test]
    fn language_servers_hear_the_open_then_each_edit_with_its_range() {
        let mut b = Buffer::from_text(Some(PathBuf::from("/x/a.rs")), "ab\ncd");
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Open {
                version: 0,
                text: "ab\ncd".into()
            })
        );
        assert_eq!(b.lsp_next(), None, "nothing changed since the open");
        b.move_to((1, 1), false);
        b.insert_char('X');
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Change {
                version: 1,
                changes: vec![(Some(range((1, 1), (1, 1))), "X".into())],
            })
        );
        b.backspace();
        b.backspace();
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Change {
                version: 2,
                changes: vec![
                    (Some(range((1, 1), (1, 2))), String::new()),
                    (Some(range((1, 0), (1, 1))), String::new()),
                ],
            }),
            "each deletion is reported where it happened"
        );
        assert_eq!(b.lsp_version(), 2);
    }

    #[test]
    fn undo_and_redo_send_the_whole_text_and_versions_keep_growing() {
        let mut b = Buffer::from_text(Some(PathBuf::from("/x/a.rs")), "");
        b.lsp_next();
        b.insert_text("one");
        b.lsp_next();
        b.undo().unwrap();
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Change {
                version: 2,
                changes: vec![(None, String::new())],
            })
        );
        b.redo().unwrap();
        match b.lsp_next() {
            Some(LspNext::Change { version, changes }) => {
                assert_eq!(version, 3, "undo does not reuse a version");
                assert_eq!(changes, vec![(None, "one".to_string())]);
            }
            other => panic!("expected a full change, got {other:?}"),
        }
    }

    #[test]
    fn untitled_and_read_only_buffers_are_not_synced() {
        let mut untitled = buf("text");
        untitled.insert_char('x');
        assert_eq!(untitled.lsp_next(), None);
        let mut scratch = buf("text");
        scratch.read_only = true;
        scratch.path = Some(PathBuf::from("/x/a.rs"));
        assert_eq!(scratch.lsp_next(), None);
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> LspRange {
        LspRange::new(LspPos::new(start.0, start.1), LspPos::new(end.0, end.1))
    }

    fn edit(start: (u32, u32), end: (u32, u32), text: &str) -> TextEditC {
        TextEditC {
            range: range(start, end),
            text: text.into(),
        }
    }

    #[test]
    fn apply_edits_splices_from_the_end_and_is_one_undo_step() {
        let mut b = buf("let a = 1;
let b = a;
end
");
        b.move_to((2, 0), false);
        let before = b.undo.len();
        b.apply_edits(&[
            edit((0, 4), (0, 5), "first"),
            edit((1, 8), (1, 9), "first"),
            edit((0, 0), (0, 0), "// header\n"),
            edit((2, 0), (2, 3), "stop\nnow"),
        ])
        .unwrap();
        assert_eq!(
            b.rope.to_string(),
            "// header\nlet first = 1;\nlet b = first;\nstop\nnow\n"
        );
        assert_eq!(b.undo.len(), before + 1, "all edits are one undo step");
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "let a = 1;\nlet b = a;\nend\n");
    }

    #[test]
    fn apply_edits_moves_the_cursor_with_the_text() {
        // Insert before the cursor on another line: the cursor line shifts down.
        let mut b = buf("x\nabc");
        b.move_to((1, 2), false);
        b.apply_edits(&[edit((0, 0), (0, 0), "import os\n")])
            .unwrap();
        assert_eq!(b.cursor, (2, 2));
        // The edit that ends at the cursor (a completion) leaves the cursor after its text.
        let mut b = buf("os.pa");
        b.move_to((0, 5), false);
        b.apply_edits(&[edit((0, 3), (0, 5), "path")]).unwrap();
        assert_eq!(b.rope.to_string(), "os.path");
        assert_eq!(b.cursor, (0, 7));
    }

    #[test]
    fn apply_edits_drops_overlaps_and_clamps_out_of_range_positions() {
        let mut b = buf("abcdef");
        b.apply_edits(&[edit((0, 1), (0, 4), "X"), edit((0, 2), (0, 3), "Y")])
            .unwrap();
        assert_eq!(
            b.rope.to_string(),
            "aXef",
            "the later overlapping edit is dropped"
        );
        b.apply_edits(&[edit((0, 0), (9, 99), "")]).unwrap();
        assert_eq!(b.rope.to_string(), "", "an end past the text clamps to it");
    }

    #[test]
    fn apply_edits_sends_each_splice_to_the_servers_in_order() {
        let mut b = Buffer::from_text(Some(PathBuf::from("/x/a.rs")), "ab\ncd");
        let _ = b.lsp_next();
        b.apply_edits(&[edit((0, 0), (0, 1), "A"), edit((1, 1), (1, 2), "D")])
            .unwrap();
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Change {
                version: 1,
                changes: vec![
                    (Some(range((1, 1), (1, 2))), "D".into()),
                    (Some(range((0, 0), (0, 1))), "A".into()),
                ],
            }),
            "the edits go out from the end, each with the range it had"
        );
    }

    #[test]
    fn apply_edits_is_refused_on_read_only_buffers() {
        let mut b = buf("abc");
        b.read_only = true;
        b.apply_edits(&[edit((0, 0), (0, 1), "")]).unwrap();
        assert_eq!(b.rope.to_string(), "abc");
        assert!(b.undo.is_empty());
    }

    #[test]
    fn undo_redo_invalidate_peer_epochs_even_when_returning_to_saved_text() {
        let mut b = buf("old");
        b.insert_char('x');
        let typed = b.edit_epoch();
        b.undo().unwrap();
        let undone = b.edit_epoch();
        assert!(undone > typed && !b.dirty());
        b.redo().unwrap();
        assert!(b.edit_epoch() > undone && b.dirty());
    }

    #[test]
    fn peer_text_maps_unicode_selections_and_every_cursor() {
        let mut b = buf("aé中z");
        b.cursor = (0, 4);
        b.anchor = Some((0, 3));
        b.extra_cursors.push(ExtraCursor {
            cursor: (0, 2),
            anchor: Some((0, 3)),
            goal_col: Some(8),
            add_col: Some(9),
            added: 1,
        });
        assert!(b.apply_peer_text("a🙂z").unwrap());
        assert_eq!(b.rope.to_string(), "a🙂z");
        assert_eq!((b.cursor, b.anchor), ((0, 3), Some((0, 2))));
        assert_eq!(b.extra_cursors.len(), 1);
        assert_eq!(b.extra_cursors[0].cursor, (0, 2));
        assert_eq!(b.extra_cursors[0].anchor, Some((0, 2)));
        assert_eq!(b.extra_cursors[0].goal_col, Some(8));
        assert_eq!(b.extra_cursors[0].add_col, Some(9));
    }

    #[test]
    fn peer_insertions_at_selection_edges_stay_outside_in_both_directions() {
        for (start, end) in [(0, 2), (2, 0)] {
            let mut b = buf("abc");
            b.move_to((0, start), false);
            b.move_to((0, end), true);
            b.apply_peer_text("ZabXc").unwrap();
            b.insert_char('Y');
            assert_eq!(b.rope.to_string(), "ZYXc");
        }
    }

    #[test]
    fn batched_peer_changes_keep_the_cursor_inside_unchanged_text() {
        let mut b = buf("abcdef");
        b.move_to((0, 3), false);
        b.apply_peer_text("XabcdefY").unwrap();
        assert_eq!(b.cursor, (0, 4));
    }

    #[test]
    fn peer_text_is_an_undo_boundary_but_a_noop_preserves_history() {
        let mut b = buf("abc");
        b.move_to((0, 3), false);
        b.insert_char('!');
        let undo = b.undo.len();
        assert!(!b.apply_peer_text("abc!").unwrap());
        assert_eq!(b.undo.len(), undo);
        assert!(b.apply_peer_text("Xabc!").unwrap());
        assert!(b.undo.is_empty());
        assert!(b.redo.is_empty());
        assert!(!b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "Xabc!");
    }

    #[test]
    fn peer_text_refuses_read_only_and_sends_the_minimal_lsp_change() {
        let mut read_only = buf("abc");
        read_only.read_only = true;
        assert_eq!(read_only.apply_peer_text("axc"), Err(EditRefused));

        let mut b = Buffer::from_text(Some(PathBuf::from("/x/a.rs")), "aé中z");
        let _ = b.lsp_next();
        b.apply_peer_text("a🙂z").unwrap();
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Change {
                version: 1,
                changes: vec![(Some(range((0, 1), (0, 3))), "🙂".into())],
            })
        );
    }

    fn add_cursor(buffer: &mut Buffer, pos: Pos) {
        assert!(buffer.toggle_extra_cursor(pos));
    }

    #[test]
    fn overlapping_multi_cursor_deletions_are_united() {
        let mut b = buf("abc");
        b.move_to((0, 1), false);
        b.move_to((0, 3), true);
        add_cursor(&mut b, (0, 1));
        b.delete();
        assert_eq!(b.rope.to_string(), "a");
        assert_eq!(b.cursor_count(), 1);

        let mut b = buf("abc");
        b.move_to((0, 3), false);
        b.move_to((0, 1), true);
        add_cursor(&mut b, (0, 3));
        b.backspace();
        assert_eq!(b.rope.to_string(), "a");
        assert_eq!(b.cursor_count(), 1);
    }

    #[test]
    fn deletion_keeps_an_empty_single_cursor_anchor() {
        let mut b = buf("abc");
        b.move_to((0, 2), false);
        b.anchor = Some(b.cursor);
        b.backspace();
        assert_eq!(b.cursor, (0, 1));
        assert_eq!(b.anchor, Some((0, 1)));

        b.delete();
        assert_eq!(b.cursor, (0, 1));
        assert_eq!(b.anchor, Some((0, 1)));
    }

    #[test]
    fn typing_newline_tab_and_deletes_edit_every_cursor_once() {
        let mut b = buf("  a\n  b\n  c");
        b.move_to((0, 3), false);
        add_cursor(&mut b, (1, 3));
        add_cursor(&mut b, (2, 3));
        b.insert_char('!');
        assert_eq!(b.rope.to_string(), "  a!\n  b!\n  c!");
        assert_eq!(b.undo.len(), 1);
        b.newline();
        assert_eq!(b.rope.to_string(), "  a!\n  \n  b!\n  \n  c!\n  ");
        b.tab();
        assert!(b.line_text(1).ends_with("      "));
        b.backspace();
        b.delete();
        assert_eq!(b.cursor_count(), 3);
        assert!(b.undo().unwrap());
        assert!(b.undo().unwrap());
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "  a!\n  b!\n  c!");
    }

    #[test]
    fn movements_extend_each_selection_and_merge_cursors_that_meet() {
        let mut b = buf("abcd\nefgh");
        b.move_to((0, 1), false);
        add_cursor(&mut b, (0, 3));
        add_cursor(&mut b, (1, 2));
        b.move_right(true);
        assert_eq!(b.cursor_count(), 3);
        assert!(b.extra_cursors.iter().all(|cursor| cursor.anchor.is_some()));
        b.move_left(false);
        b.home(false);
        b.end(true);
        b.word_left(false);
        b.word_right(true);
        b.move_vertical(-1, false);
        assert!(b.cursor_count() < 3, "cursors on the same place combine");
        for cursor in &b.extra_cursors {
            assert!(cursor.cursor.0 < b.line_count());
            assert!(cursor.cursor.1 <= b.line_len(cursor.cursor.0));
        }
    }

    #[test]
    fn selections_of_different_lengths_are_replaced_and_undo_restores_all_cursors() {
        let mut b = buf("one two three");
        b.move_to((0, 0), false);
        b.move_to((0, 3), true);
        add_cursor(&mut b, (0, 7));
        b.extra_cursors[0].anchor = Some((0, 4));
        let before = b.snapshot();
        b.insert_text("X");
        assert_eq!(b.rope.to_string(), "X X three");
        assert_eq!(b.cursor_count(), 2);
        assert!(b.undo().unwrap());
        assert_eq!(b.rope, before.text);
        assert_eq!(b.cursor, before.cursor);
        assert_eq!(b.anchor, before.anchor);
        assert_eq!(b.extra_cursors, before.extra_cursors);
        assert!(b.redo().unwrap());
        assert_eq!(b.rope.to_string(), "X X three");
    }

    #[test]
    fn multi_cursor_copy_and_cut_follow_text_order_and_unique_lines() {
        let mut b = buf("aa bb\ncc");
        b.move_to((0, 0), false);
        b.move_to((0, 2), true);
        add_cursor(&mut b, (0, 5));
        b.extra_cursors[0].anchor = Some((0, 3));
        assert_eq!(b.copy_text(), "aa\nbb");
        assert_eq!(b.cut_text(), "aa\nbb");
        assert_eq!(b.rope.to_string(), " \ncc");
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.to_string(), "aa bb\ncc");

        b.move_to((0, 0), false);
        add_cursor(&mut b, (0, 4));
        add_cursor(&mut b, (1, 1));
        assert_eq!(b.copy_text(), "aa bb\ncc\n", "line zero is copied once");
    }

    #[test]
    fn line_commands_act_once_per_line_with_several_cursors() {
        let mut b = buf("a\n  b\nc");
        b.move_to((1, 0), false);
        add_cursor(&mut b, (1, 2));
        add_cursor(&mut b, (2, 0));
        b.toggle_comment();
        assert_eq!(b.rope.to_string(), "a\n//   b\n// c");
        b.duplicate_line();
        assert_eq!(b.rope.to_string(), "a\n//   b\n// c\n//   b\n// c");
        b.delete_lines();
        assert_eq!(b.rope.to_string(), "a\n//   b\n// c");
    }

    #[test]
    fn matching_normalizes_colliding_cursors_before_typing() {
        let mut b = buf("abc");
        add_cursor(&mut b, (0, 1));
        assert!(b.select_next_match());
        b.insert_char('x');
        assert_eq!(b.rope.to_string(), "x");

        let mut b = buf("    ");
        b.move_to((0, 4), false);
        b.move_to((0, 3), true);
        assert!(b.select_all_matches());
        assert_eq!(b.cursor_count(), 1);
        b.insert_char('x');
        assert_eq!(b.rope.to_string(), "x");
    }

    #[test]
    fn matching_wraps_and_words_use_boundaries() {
        let mut b = buf("cat scatter cat\ncat");
        b.move_to((0, 1), false);
        assert!(b.select_next_match());
        assert_eq!(b.selected_text().as_deref(), Some("cat"));
        assert!(b.select_next_match());
        assert!(b.select_next_match());
        assert_eq!(b.cursor_count(), 3, "scatter is not a whole-word match");
        assert!(b.select_next_match());
        assert_eq!(b.cursor_count(), 3, "all matches are already taken");
        assert!(b.remove_last_cursor());
        assert_eq!(b.cursor_count(), 2);
        assert!(b.select_all_matches());
        assert_eq!(b.cursor_count(), 3);
    }

    #[test]
    fn duplicate_of_a_trailing_empty_line_keeps_every_cursor_valid() {
        let mut b = buf("a\n");
        add_cursor(&mut b, (1, 0));
        b.duplicate_line();
        assert_eq!(b.rope.to_string(), "a\na\n");
        for state in b.cursor_states() {
            assert_eq!(b.clamp(state.cursor), state.cursor);
        }
        b.newline();
        for state in b.cursor_states() {
            assert_eq!(b.clamp(state.cursor), state.cursor);
        }
    }

    #[test]
    fn adding_cursors_keeps_the_wanted_column_through_short_lines() {
        let mut b = buf("abcd\nx\nabcd");
        b.move_to((0, 4), false);
        assert!(b.add_cursors_vertical(1));
        assert!(b.add_cursors_vertical(1));
        let positions: Vec<Pos> = b
            .states_in_text_order()
            .iter()
            .map(|state| state.cursor)
            .collect();
        assert_eq!(positions, [(0, 4), (1, 1), (2, 4)]);
    }

    #[test]
    fn vertical_cursors_keep_display_columns_through_wide_chars_and_tabs() {
        let mut b = buf("日本x\na\tb\n");
        b.move_to((0, 2), false);
        assert!(b.add_cursors_vertical(1));
        assert!(b.add_cursors_vertical(1));
        let positions: Vec<Pos> = b
            .states_in_text_order()
            .iter()
            .map(|state| state.cursor)
            .collect();
        assert_eq!(positions, [(0, 2), (1, 1), (2, 0)]);
    }

    #[test]
    fn multi_cursor_lsp_changes_recreate_the_buffer_text() {
        let mut b = Buffer::from_text(Some(PathBuf::from("/x/a.rs")), "ab\ncd\nef");
        let original = b.rope.to_string();
        let _ = b.lsp_next();
        b.move_to((0, 1), false);
        add_cursor(&mut b, (1, 1));
        add_cursor(&mut b, (2, 1));
        b.insert_char('X');
        let final_text = b.rope.to_string();
        let Some(LspNext::Change { changes, .. }) = b.lsp_next() else {
            panic!("expected changes");
        };
        let mut sent = Buffer::from_text(None, &original);
        for (range, text) in changes {
            let range = range.expect("incremental range");
            sent.apply_edits(&[TextEditC { range, text }]).unwrap();
        }
        assert_eq!(sent.rope.to_string(), final_text);
    }

    fn reference_apply(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
        edits.retain(|(range, insert)| !range.is_empty() || !insert.is_empty());
        edits.sort_by_key(|(range, _)| (range.start, range.end));
        let mut joined: Vec<(Range<usize>, String)> = Vec::new();
        for (range, insert) in edits {
            if let Some((previous, previous_insert)) = joined.last_mut() {
                if range.start < previous.end && insert.is_empty() && previous_insert.is_empty() {
                    previous.end = previous.end.max(range.end);
                    continue;
                }
            }
            joined.push((range, insert));
        }
        let mut chars: Vec<char> = text.chars().collect();
        for (range, insert) in joined.into_iter().rev() {
            chars.splice(range, insert.chars());
        }
        chars.into_iter().collect()
    }

    fn reference_cursor_insert(buffer: &Buffer, texts: &[String]) -> String {
        let edits = buffer
            .cursor_states()
            .into_iter()
            .zip(texts)
            .map(|(state, text)| (buffer.cursor_range(state), text.clone()))
            .collect();
        reference_apply(&buffer.rope.to_string(), edits)
    }

    fn reference_delete(buffer: &Buffer, backspace: bool) -> String {
        let len = buffer.rope.len_chars();
        let edits = buffer
            .cursor_states()
            .into_iter()
            .filter_map(|state| {
                let mut range = buffer.cursor_range(state);
                if range.is_empty() {
                    if backspace {
                        if range.start == 0 {
                            return None;
                        }
                        range.start -= 1;
                    } else {
                        if range.end == len {
                            return None;
                        }
                        range.end += 1;
                    }
                }
                Some((range, String::new()))
            })
            .collect();
        reference_apply(&buffer.rope.to_string(), edits)
    }

    fn reference_duplicate(buffer: &Buffer) -> String {
        let count = buffer.line_count();
        let edits = buffer
            .command_line_ranges()
            .into_iter()
            .map(|(first, last)| {
                let start = buffer.rope.line_to_char(first);
                let end = if last + 1 < count {
                    buffer.rope.line_to_char(last + 1)
                } else {
                    buffer.rope.len_chars()
                };
                let block = buffer.rope.slice(start..end).to_string();
                let copy = if block.ends_with('\n') {
                    block
                } else {
                    format!("\n{block}")
                };
                (end..end, copy)
            })
            .collect();
        reference_apply(&buffer.rope.to_string(), edits)
    }

    fn reference_delete_lines(buffer: &Buffer) -> String {
        let count = buffer.line_count();
        let edits = buffer
            .command_line_ranges()
            .into_iter()
            .map(|(first, last)| {
                let mut start = buffer.rope.line_to_char(first);
                let end = if last + 1 < count {
                    buffer.rope.line_to_char(last + 1)
                } else {
                    buffer.rope.len_chars()
                };
                if last + 1 >= count && first > 0 {
                    start -= 1;
                    if start > 0 && buffer.rope.char(start - 1) == '\r' {
                        start -= 1;
                    }
                }
                (start..end, String::new())
            })
            .collect();
        reference_apply(&buffer.rope.to_string(), edits)
    }

    fn reference_comment(buffer: &Buffer) -> String {
        let selected: Vec<usize> = buffer
            .command_line_ranges()
            .into_iter()
            .flat_map(|(first, last)| first..=last)
            .collect();
        let lines: Vec<(usize, String)> = selected
            .into_iter()
            .map(|line| (line, buffer.line_text(line)))
            .collect();
        let code: Vec<&String> = lines
            .iter()
            .map(|(_, text)| text)
            .filter(|text| !text.trim().is_empty())
            .collect();
        if code.is_empty() {
            return buffer.rope.to_string();
        }
        let uncomment = code
            .iter()
            .all(|line| line.trim_start_matches([' ', '\t']).starts_with("//"));
        let min_indent = code.iter().map(|line| indent_len(line)).min().unwrap_or(0);
        let edits = lines
            .into_iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(line, text)| {
                let (at, remove, insert) = if uncomment {
                    let indent = indent_len(&text);
                    let rest: String = text.chars().skip(indent).collect();
                    (indent, if rest.starts_with("// ") { 3 } else { 2 }, "")
                } else {
                    (min_indent, 0, "// ")
                };
                let start = buffer.rope.line_to_char(line) + at;
                (start..start + remove, insert.to_string())
            })
            .collect();
        reference_apply(&buffer.rope.to_string(), edits)
    }

    fn string_index(text: &str, pos: LspPos) -> usize {
        let mut line = 0;
        let mut col = 0;
        for (index, c) in text.chars().enumerate() {
            if line == pos.line as usize && col == pos.col as usize {
                return index;
            }
            if c == '\n' {
                line += 1;
                col = 0;
            } else {
                col += 1;
            }
        }
        text.chars().count()
    }

    fn apply_lsp_message(server: &mut String, message: Option<LspNext>) {
        let Some(message) = message else {
            return;
        };
        match message {
            LspNext::Open { text, .. } => *server = text,
            LspNext::Change { changes, .. } => {
                for (range, insert) in changes {
                    if let Some(range) = range {
                        let start = string_index(server, range.start);
                        let end = string_index(server, range.end);
                        *server = reference_apply(server, vec![(start..end, insert)]);
                    } else {
                        *server = insert;
                    }
                }
            }
        }
    }

    fn assert_normalized(buffer: &Buffer) {
        let states = buffer.cursor_states();
        for state in &states {
            assert_eq!(buffer.clamp(state.cursor), state.cursor);
            if let Some(anchor) = state.anchor {
                assert_eq!(buffer.clamp(anchor), anchor);
            }
        }
        for (index, left) in states.iter().enumerate() {
            for right in &states[index + 1..] {
                let a = state_selection(*left);
                let b = state_selection(*right);
                let overlaps = match (a, b) {
                    (Some((a0, a1)), Some((b0, b1))) => a0 < b1 && b0 < a1,
                    (Some((a0, a1)), None) => a0 < right.cursor && right.cursor < a1,
                    (None, Some((b0, b1))) => b0 < left.cursor && left.cursor < b1,
                    (None, None) => left.cursor == right.cursor,
                } || left.cursor == right.cursor;
                assert!(!overlaps, "cursors were not merged");
            }
        }
        let mut extras = buffer.extra_cursors.clone();
        extras.sort_by_key(|cursor| {
            let state = CursorState {
                cursor: cursor.cursor,
                anchor: cursor.anchor,
                goal_col: cursor.goal_col,
                add_col: cursor.add_col,
                added: cursor.added,
                main: false,
            };
            state_selection(state).unwrap_or((state.cursor, state.cursor))
        });
        assert_eq!(extras, buffer.extra_cursors);
    }

    #[test]
    fn seeded_operations_match_a_reference_model_and_lsp() {
        let seeds = std::env::var("ROBOTOU_MULTI_CURSOR_SEEDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(256u64);
        for seed0 in 0..seeds {
            let mut seed = seed0.wrapping_add(1);
            let mut next = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                seed
            };
            let initial = format!("a{} b\n  c{}\nend", seed0 % 10, (seed0 / 10) % 10);
            let mut buffer = Buffer::from_text(Some(PathBuf::from("/x/random.rs")), &initial);
            let mut expected = initial.clone();
            let mut undo = Vec::new();
            let mut redo = Vec::new();
            let mut server = String::new();
            apply_lsp_message(&mut server, buffer.lsp_next());
            for _ in 0..3 {
                let at = next() as usize % (buffer.rope.len_chars() + 1);
                let pos = buffer.pos_at(at);
                buffer.toggle_extra_cursor(pos);
            }
            for step in 0..40 {
                if buffer.cursor_count() == 1 && step % 5 == 0 {
                    let at = next() as usize % (buffer.rope.len_chars() + 1);
                    buffer.toggle_extra_cursor(buffer.pos_at(at));
                }
                let before = expected.clone();
                let undo_len_before = buffer.undo.len();
                let operation = step % 20;
                match operation {
                    0 => {
                        buffer.last_group = None;
                        let texts = vec!["x".to_string(); buffer.cursor_count()];
                        expected = reference_cursor_insert(&buffer, &texts);
                        buffer.insert_char('x');
                    }
                    1 => {
                        buffer.last_group = None;
                        let texts: Vec<String> = buffer
                            .cursor_states()
                            .iter()
                            .map(|state| {
                                let (line, col) =
                                    state_selection(*state).map_or(state.cursor, |range| range.0);
                                let indent: String = buffer
                                    .line_chars(line)
                                    .take(col)
                                    .take_while(|c| *c == ' ' || *c == '\t')
                                    .collect();
                                format!("\n{indent}")
                            })
                            .collect();
                        expected = reference_cursor_insert(&buffer, &texts);
                        buffer.newline();
                    }
                    2 => {
                        buffer.last_group = None;
                        let texts = vec![" ".repeat(TAB_WIDTH); buffer.cursor_count()];
                        expected = reference_cursor_insert(&buffer, &texts);
                        buffer.tab();
                    }
                    3 => {
                        buffer.last_group = None;
                        expected = reference_delete(&buffer, true);
                        buffer.backspace();
                    }
                    4 => {
                        buffer.last_group = None;
                        expected = reference_delete(&buffer, false);
                        buffer.delete();
                    }
                    5 => buffer.move_left(next() & 1 == 0),
                    6 => buffer.move_right(next() & 1 == 0),
                    7 => {
                        buffer.move_vertical(if next() & 1 == 0 { -1 } else { 1 }, next() & 2 == 0)
                    }
                    8 => {
                        if next() & 1 == 0 {
                            buffer.home(next() & 2 == 0);
                        } else {
                            buffer.end(next() & 2 == 0);
                        }
                    }
                    9 => {
                        if next() & 1 == 0 {
                            buffer.word_left(next() & 2 == 0);
                        } else {
                            buffer.word_right(next() & 2 == 0);
                        }
                    }
                    10 => {
                        let _ = buffer.copy_text();
                    }
                    11 => {
                        buffer.last_group = None;
                        expected = if buffer.has_selection() {
                            let edits = buffer
                                .cursor_states()
                                .into_iter()
                                .filter_map(|state| {
                                    let range = buffer.cursor_range(state);
                                    (!range.is_empty()).then_some((range, String::new()))
                                })
                                .collect();
                            reference_apply(&buffer.rope.to_string(), edits)
                        } else {
                            reference_delete_lines(&buffer)
                        };
                        let _ = buffer.cut_text();
                    }
                    12 => {
                        buffer.last_group = None;
                        let paste = "P\n".to_string();
                        let texts = vec![paste.clone(); buffer.cursor_count()];
                        expected = reference_cursor_insert(&buffer, &texts);
                        buffer.insert_text(&paste);
                    }
                    13 => {
                        buffer.last_group = None;
                        let ordered = buffer.states_in_text_order();
                        let parts: Vec<String> =
                            (0..ordered.len()).map(|index| index.to_string()).collect();
                        let by_id: std::collections::HashMap<u64, String> = ordered
                            .into_iter()
                            .zip(parts.iter().cloned())
                            .map(|(state, text)| (if state.main { 0 } else { state.added }, text))
                            .collect();
                        let texts: Vec<String> = buffer
                            .cursor_states()
                            .iter()
                            .map(|state| by_id[&if state.main { 0 } else { state.added }].clone())
                            .collect();
                        expected = reference_cursor_insert(&buffer, &texts);
                        assert!(buffer.insert_texts(&parts));
                    }
                    14 => {
                        buffer.last_group = None;
                        expected = reference_duplicate(&buffer);
                        buffer.duplicate_line();
                    }
                    15 => {
                        buffer.last_group = None;
                        expected = reference_delete_lines(&buffer);
                        buffer.delete_lines();
                    }
                    16 => {
                        buffer.last_group = None;
                        expected = reference_comment(&buffer);
                        buffer.toggle_comment();
                    }
                    17 => {
                        buffer.last_group = None;
                        let len = buffer.rope.len_chars();
                        let start = next() as usize % (len + 1);
                        let end = (start + next() as usize % 3).min(len);
                        let insert = if next() & 1 == 0 { "OUT" } else { "" };
                        expected = reference_apply(
                            &buffer.rope.to_string(),
                            vec![(start..end, insert.to_string())],
                        );
                        if next() & 1 == 0 {
                            buffer
                                .replace_char_ranges(&[(start..end, insert.to_string())])
                                .unwrap();
                        } else {
                            let start_pos = buffer.pos_at(start);
                            let end_pos = buffer.pos_at(end);
                            buffer
                                .apply_edits(&[edit(
                                    (start_pos.0 as u32, start_pos.1 as u32),
                                    (end_pos.0 as u32, end_pos.1 as u32),
                                    insert,
                                )])
                                .unwrap();
                        }
                    }
                    18 => {
                        let changed = buffer.undo().unwrap();
                        let model = undo.pop();
                        assert_eq!(changed, model.is_some());
                        if let Some(text) = model {
                            redo.push(expected);
                            expected = text;
                        }
                    }
                    _ => {
                        let changed = buffer.redo().unwrap();
                        let model = redo.pop();
                        assert_eq!(changed, model.is_some());
                        if let Some(text) = model {
                            undo.push(expected);
                            expected = text;
                        }
                    }
                }
                if operation < 18 && buffer.undo.len() > undo_len_before {
                    undo.push(before);
                    redo.clear();
                }
                assert_eq!(
                    buffer.rope.to_string(),
                    expected,
                    "seed {seed0}, step {step}"
                );
                assert_normalized(&buffer);
                apply_lsp_message(&mut server, buffer.lsp_next());
                assert_eq!(server, expected, "LSP seed {seed0}, step {step}");
            }
        }
    }

    #[test]
    fn many_cursor_edits_match_edits_applied_from_the_end() {
        let text: String = (0..400)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let mut positions = Vec::new();
        let mut seed = 7u64;
        while positions.len() < 80 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let at = (seed as usize) % (text.len() + 1);
            if !positions.contains(&at) {
                positions.push(at);
            }
        }
        positions.sort_unstable();
        let mut b = buf(&text);
        b.move_to(b.pos_at(positions[0]), false);
        for &at in &positions[1..] {
            let pos = b.pos_at(at);
            add_cursor(&mut b, pos);
        }
        b.insert_char('!');
        let mut expected = text;
        for &at in positions.iter().rev() {
            expected.insert(at, '!');
        }
        assert_eq!(b.rope.to_string(), expected);
        let mut sorted: Vec<Pos> = b
            .states_in_text_order()
            .iter()
            .map(|state| state.cursor)
            .collect();
        let original = sorted.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, original);
        assert!(b.undo().unwrap());
        assert_eq!(
            b.rope.to_string(),
            (0..400)
                .map(|i| char::from(b'a' + (i % 26) as u8))
                .collect::<String>()
        );
    }

    #[test]
    fn home_scans_a_long_shared_line_once() {
        let text = format!("{}x", " ".repeat(10 * 1024 * 1024));
        let mut b = buf(&text);
        b.move_to((0, text.len()), false);
        for col in 1..10 {
            add_cursor(&mut b, (0, col));
        }
        let started = Instant::now();
        b.home(false);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(b.cursor_count(), 1, "all indentation cursors meet");
    }

    #[test]
    fn same_line_distributed_paste_scales_with_the_inserted_text() {
        let text = "x ".repeat(MAX_CURSORS);
        let mut b = buf(&text);
        assert!(b.select_all_matches());
        let pieces = vec!["p".repeat(1024); MAX_CURSORS];
        let inserted: usize = pieces.iter().map(String::len).sum();
        let started = Instant::now();
        assert!(b.insert_texts_at_line_starts(&pieces));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(b.rope.len_chars(), text.len() + inserted);
    }

    #[test]
    fn ten_thousand_cursors_edit_a_ten_megabyte_file() {
        let mut text = "x ".repeat(MAX_CURSORS);
        text.push_str(&" ".repeat(10 * 1024 * 1024 - text.len()));
        let mut b = buf(&text);
        assert!(b.select_all_matches());
        assert_eq!(b.cursor_count(), MAX_CURSORS);
        let started = Instant::now();
        b.insert_char('!');
        assert_eq!(b.cursor_count(), MAX_CURSORS);
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(b.undo().unwrap());
        assert_eq!(b.rope.len_chars(), text.len());
    }

    #[test]
    fn outside_edits_and_direct_moves_return_to_one_cursor() {
        let mut b = buf("abc\ndef");
        add_cursor(&mut b, (1, 1));
        b.move_to((0, 2), false);
        assert_eq!(b.cursor_count(), 1);
        add_cursor(&mut b, (1, 1));
        b.apply_edits(&[edit((0, 0), (0, 1), "A")]).unwrap();
        assert_eq!(b.cursor_count(), 1);
        add_cursor(&mut b, (1, 1));
        b.replace_char_ranges(&[(0..1, "z".into())]).unwrap();
        assert_eq!(b.cursor_count(), 1);
    }

    #[test]
    fn ensure_visible_scrolls_both_ways() {
        let mut b = buf(&(0..50).map(|i| format!("line {i}\n")).collect::<String>());
        b.move_to((30, 0), false);
        b.ensure_visible(10, 20);
        assert_eq!(b.scroll.0, 21);
        b.move_to((0, 0), false);
        b.ensure_visible(10, 20);
        assert_eq!(b.scroll, (0, 0));
    }
}
