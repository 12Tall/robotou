//! Text of one open file: a rope with cursor, selection, scroll position, dirty flag and undo
//! history. Nothing here knows about the screen, so it is unit tested directly.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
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
/// How long the lines changed by the agent stay highlighted.
pub const FLASH_FOR: Duration = Duration::from_secs(2);

static FILES: RwLock<Option<Arc<dyn TextFiles>>> = RwLock::new(None);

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

/// The state before an edit, kept on the undo or redo stack.
#[derive(Debug, Clone)]
pub struct Edit {
    text: Rope,
    cursor: Pos,
    anchor: Option<Pos>,
    version: u64,
}

/// One open file and its editing state.
#[derive(Debug, Clone)]
pub struct Buffer {
    /// File on disk; `None` for an untitled buffer.
    pub path: Option<PathBuf>,
    /// The text.
    pub rope: Rope,
    /// Cursor position.
    pub cursor: Pos,
    /// Other end of the selection, if any.
    pub anchor: Option<Pos>,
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
    /// Group of the last edit, so that consecutive edits can merge.
    last_group: Option<Group>,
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

/// Moves a position on `line` at column `at` by `delta` columns, for edits on that line.
fn shift(pos: &mut Pos, line: usize, at: usize, delta: isize) {
    if pos.0 == line && pos.1 >= at {
        pos.1 = (pos.1 as isize + delta).max(at as isize) as usize;
    }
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

impl Buffer {
    /// An empty buffer with no file name.
    pub fn untitled() -> Buffer {
        Buffer::from_text(None, "")
    }

    /// A buffer holding `text`, not dirty, cursor at the start.
    pub fn from_text(path: Option<PathBuf>, text: &str) -> Buffer {
        Buffer {
            language: path.as_deref().and_then(Language::from_path),
            path,
            title: None,
            read_only: false,
            remote_copy: false,
            rope: Rope::from_str(text),
            cursor: (0, 0),
            anchor: None,
            scroll: (0, 0),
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
            last_group: None,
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
        let refused = |why| Err(SaveError::Io(io::Error::other(why)));
        if self.read_only {
            return refused(t!("read-only buffer cannot be saved"));
        }
        let Some(path) = &self.path else {
            return refused(t!("untitled buffer has no file name"));
        };
        let base = match self.on_disk {
            // The copy of a host's file is only robotou's: the text is kept in it whatever
            // happens, and then checked against the host's file.
            _ if over || self.remote_copy => WriteBase::Any,
            Some(version) => WriteBase::Version(version),
            None => WriteBase::New,
        };
        let data = self.rope.to_string().into_bytes();
        let version = version_of(&data);
        match files().write(path, base, data) {
            Ok(Ok(_)) => {
                self.saved_version = self.version;
                self.on_disk = Some(version);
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
    pub(crate) fn take_from_disk(&mut self, text: &str, version: FileVersion) {
        if self.rope != text {
            let cursor = self.cursor;
            self.replace_char_ranges(&[(0..self.rope.len_chars(), text.to_string())]);
            self.cursor = self.clamp(cursor);
        }
        self.saved_version = self.version;
        self.on_disk = Some(version);
    }

    /// True when the text differs from what was loaded or last saved. Undoing back to the saved
    /// text makes the buffer clean again.
    pub fn dirty(&self) -> bool {
        self.version != self.saved_version
    }

    /// Identifier of the current text; changes with every edit.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Monotonic edit epoch; unlike [`Buffer::version`], undo never moves this backwards.
    pub fn edit_epoch(&self) -> u64 {
        self.next_version
    }

    /// Marks the text as changed: gives it a new version.
    fn touch(&mut self) {
        self.next_version += 1;
        self.version = self.next_version;
    }

    /// The next message for the language servers, or `None` when there is nothing new to say.
    /// The first call gives the full text as the opening; later calls give the edits made since
    /// the previous call. Untitled and read-only buffers have nothing to say.
    /// The file moved to `path`: its language follows the new name, and the next
    /// [`Buffer::lsp_next`] opens it anew (the version keeps counting up).
    pub fn set_path(&mut self, path: PathBuf) {
        self.language = Language::from_path(&path);
        self.path = Some(path);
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

    /// True when some text is selected.
    pub fn has_selection(&self) -> bool {
        self.selection().is_some()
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

    fn snapshot(&self) -> Edit {
        Edit {
            text: self.rope.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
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
    }

    fn restore(&mut self, edit: Edit) {
        self.lsp.pending.clear();
        self.lsp.full = true;
        self.rope = edit.text;
        self.cursor = edit.cursor;
        self.anchor = edit.anchor;
        self.version = edit.version;
        self.goal_col = None;
        self.last_group = None;
    }

    /// Undoes the last step. Returns false when there is nothing to undo.
    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        let now = self.snapshot();
        self.redo.push(now);
        self.restore(edit);
        true
    }

    /// Redoes the last undone step. Returns false when there is nothing to redo.
    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        let now = self.snapshot();
        self.undo.push(now);
        self.restore(edit);
        true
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

    /// Removes the selected text and puts the cursor where it started. Does not record undo.
    fn remove_selection_raw(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            self.anchor = None;
            return false;
        };
        let from = self.char_index(start);
        let to = self.char_index(end);
        self.splice(from..to, "");
        self.cursor = start;
        self.anchor = None;
        self.touch();
        true
    }

    /// Inserts text at the cursor and moves the cursor after it. Does not record undo.
    fn insert_raw(&mut self, text: &str) {
        let index = self.char_index(self.cursor);
        self.splice(index..index, text);
        self.cursor = self.pos_at(index + text.chars().count());
        self.touch();
    }

    fn insert_grouped(&mut self, text: &str, group: Option<Group>) {
        self.checkpoint(group);
        self.remove_selection_raw();
        self.insert_raw(text);
    }

    /// Types one char. Replaces the selection, if any.
    pub fn insert_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.insert_grouped(c.encode_utf8(&mut buf), Some(Group::Typing));
    }

    /// Inserts text (for example a paste). Line endings are normalised to `\n`.
    pub fn insert_text(&mut self, text: &str) {
        let normal = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert_grouped(&normal, None);
    }

    /// The Tab key: four spaces.
    pub fn tab(&mut self) {
        self.insert_grouped(&" ".repeat(TAB_WIDTH), Some(Group::Typing));
    }

    /// Enter: a line break followed by the indentation of the current line, up to the cursor.
    pub fn newline(&mut self) {
        self.checkpoint(None);
        self.remove_selection_raw();
        let (line, col) = self.cursor;
        let indent: String = self
            .line_chars(line)
            .take(col)
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        self.insert_raw(&format!("\n{indent}"));
    }

    /// Backspace: deletes the selection, or the char before the cursor.
    pub fn backspace(&mut self) {
        if self.has_selection() {
            self.checkpoint(None);
            self.remove_selection_raw();
            return;
        }
        let index = self.char_index(self.cursor);
        if index == 0 {
            return;
        }
        self.checkpoint(Some(Group::Deleting));
        self.splice(index - 1..index, "");
        self.cursor = self.pos_at(index - 1);
        self.touch();
    }

    /// Delete: deletes the selection, or the char under the cursor.
    pub fn delete(&mut self) {
        if self.has_selection() {
            self.checkpoint(None);
            self.remove_selection_raw();
            return;
        }
        let index = self.char_index(self.cursor);
        if index >= self.rope.len_chars() {
            return;
        }
        self.checkpoint(Some(Group::Deleting));
        self.splice(index..index + 1, "");
        self.touch();
    }

    /// Sets the cursor. With `extend` the selection grows from the anchor, otherwise it is
    /// dropped.
    fn go(&mut self, target: Pos, extend: bool) {
        self.last_group = None;
        self.goal_col = None;
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = self.clamp(target);
    }

    /// Moves the cursor to `pos`, extending the selection when `extend` is set.
    pub fn move_to(&mut self, pos: Pos, extend: bool) {
        self.go(pos, extend);
    }

    /// Left arrow. Without `extend` a selection collapses to its start.
    pub fn move_left(&mut self, extend: bool) {
        if !extend {
            if let Some((start, _)) = self.selection() {
                self.go(start, false);
                return;
            }
        }
        let index = self.char_index(self.cursor);
        let target = if index == 0 {
            self.cursor
        } else {
            self.pos_at(index - 1)
        };
        self.go(target, extend);
    }

    /// Right arrow. Without `extend` a selection collapses to its end.
    pub fn move_right(&mut self, extend: bool) {
        if !extend {
            if let Some((_, end)) = self.selection() {
                self.go(end, false);
                return;
            }
        }
        let index = self.char_index(self.cursor);
        let target = if index >= self.rope.len_chars() {
            self.cursor
        } else {
            self.pos_at(index + 1)
        };
        self.go(target, extend);
    }

    /// Up (`delta` -1) or Down (`delta` 1) by any number of lines, keeping the goal column.
    pub fn move_vertical(&mut self, delta: isize, extend: bool) {
        let goal = self.goal_col.unwrap_or(self.cursor.1);
        let last = (self.line_count() - 1) as isize;
        let line = (self.cursor.0 as isize + delta).clamp(0, last) as usize;
        let col = goal.min(self.line_len(line));
        self.go((line, col), extend);
        self.goal_col = Some(goal);
    }

    /// Home: first non-blank char of the line, or column 0 when already there.
    pub fn home(&mut self, extend: bool) {
        let (line, col) = self.cursor;
        let first = indent_len(&self.line_text(line));
        let target = if col == first { 0 } else { first };
        self.go((line, target), extend);
    }

    /// End: the end of the line.
    pub fn end(&mut self, extend: bool) {
        let line = self.cursor.0;
        let len = self.line_len(line);
        self.go((line, len), extend);
    }

    /// Ctrl+Left: start of the previous word.
    pub fn word_left(&mut self, extend: bool) {
        let mut index = self.char_index(self.cursor);
        while index > 0 && word_class(self.rope.char(index - 1)) == 0 {
            index -= 1;
        }
        if index > 0 {
            let class = word_class(self.rope.char(index - 1));
            while index > 0 && word_class(self.rope.char(index - 1)) == class {
                index -= 1;
            }
        }
        self.go(self.pos_at(index), extend);
    }

    /// Ctrl+Right: end of the next word.
    pub fn word_right(&mut self, extend: bool) {
        let len = self.rope.len_chars();
        let mut index = self.char_index(self.cursor);
        while index < len && word_class(self.rope.char(index)) == 0 {
            index += 1;
        }
        if index < len {
            let class = word_class(self.rope.char(index));
            while index < len && word_class(self.rope.char(index)) == class {
                index += 1;
            }
        }
        self.go(self.pos_at(index), extend);
    }

    /// Ctrl+A: selects the whole text.
    pub fn select_all(&mut self) {
        self.last_group = None;
        self.goal_col = None;
        self.anchor = Some((0, 0));
        self.cursor = self.end_of_text();
    }

    /// Drops the selection, keeping the cursor.
    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    /// Selects the chars `range` (char indices) and puts the cursor at its end.
    pub fn select_chars(&mut self, range: Range<usize>) {
        self.last_group = None;
        self.goal_col = None;
        self.anchor = Some(self.pos_at(range.start));
        self.cursor = self.pos_at(range.end);
    }

    /// Replaces char ranges in one undo step. `edits` are sorted by start and do not overlap.
    /// The cursor goes to the end of the first replacement.
    pub fn replace_char_ranges(&mut self, edits: &[(Range<usize>, String)]) {
        let Some((first, first_text)) = edits.first() else {
            return;
        };
        self.checkpoint(None);
        for (range, text) in edits.iter().rev() {
            self.splice(range.clone(), text);
        }
        self.touch();
        let end = first.start + first_text.chars().count();
        self.anchor = None;
        self.cursor = self.pos_at(end);
        self.goal_col = None;
    }

    /// Applies edits from a language server as one undo step. The ranges refer to the text as it
    /// is now. Edits are spliced from the end of the text backwards, so each position is still
    /// valid when its edit runs; an edit that overlaps an earlier one is dropped. The cursor moves
    /// with the text: an edit that ends before it shifts it, one that contains it puts it after
    /// the new text.
    pub fn apply_edits(&mut self, edits: &[TextEditC]) {
        if edits.is_empty() || self.read_only {
            return;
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

        self.checkpoint(None);
        for (range, text) in kept.iter().rev() {
            self.splice(range.clone(), text);
        }
        self.touch();
        self.anchor = None;
        self.cursor = self.pos_at(new_cursor);
        self.goal_col = None;
    }

    /// Ctrl+D: copies the selected lines (or the cursor line) below themselves. The cursor
    /// moves with the text it was on.
    pub fn duplicate_line(&mut self) {
        self.checkpoint(None);
        let (first, last) = self.line_range();
        let count = self.line_count();
        let start = self.rope.line_to_char(first);
        let end = if last + 1 < count {
            self.rope.line_to_char(last + 1)
        } else {
            self.rope.len_chars()
        };
        let block = self.rope.slice(start..end).to_string();
        let copy = if block.ends_with('\n') {
            block
        } else {
            format!("\n{block}")
        };
        self.splice(end..end, &copy);
        let n = last - first + 1;
        self.cursor = (self.cursor.0 + n, self.cursor.1);
        if let Some(anchor) = self.anchor {
            self.anchor = Some((anchor.0 + n, anchor.1));
        }
        self.touch();
    }

    /// Ctrl+Y: deletes the selected lines (or the cursor line), with their line break.
    pub fn delete_lines(&mut self) {
        self.checkpoint(None);
        let (first, last) = self.line_range();
        let count = self.line_count();
        let mut start = self.rope.line_to_char(first);
        let end = if last + 1 < count {
            self.rope.line_to_char(last + 1)
        } else {
            self.rope.len_chars()
        };
        if last + 1 >= count && first > 0 {
            // No line break follows the last line, so the break before it goes instead.
            start -= 1;
            if start > 0 && self.rope.char(start - 1) == '\r' {
                start -= 1;
            }
        }
        self.splice(start..end, "");
        self.anchor = None;
        self.touch();
        let line = first.min(self.line_count() - 1);
        self.cursor = (line, self.cursor.1.min(self.line_len(line)));
    }

    /// The text Ctrl+C copies: the selection, or the cursor line with its line break.
    pub fn copy_text(&self) -> String {
        if let Some(text) = self.selected_text() {
            return text;
        }
        let mut text: String = self.rope.line(self.cursor.0).to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text
    }

    /// Ctrl+X: removes what [`Buffer::copy_text`] returns and gives it back.
    pub fn cut_text(&mut self) -> String {
        let text = self.copy_text();
        if self.has_selection() {
            self.checkpoint(None);
            self.remove_selection_raw();
        } else {
            self.delete_lines();
        }
        text
    }

    /// Moves the cursor to column 0 of its line.
    pub fn move_to_line_start(&mut self) {
        self.go((self.cursor.0, 0), false);
    }

    /// Ctrl+/: adds `// ` to every non-blank line of the selection (or cursor line), or removes
    /// it when all of them already have it. The `//` goes at the smallest indentation.
    pub fn toggle_comment(&mut self) {
        let (first, last) = self.line_range();
        let lines: Vec<String> = (first..=last).map(|l| self.line_text(l)).collect();
        let code: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        if code.is_empty() {
            return;
        }
        let uncomment = code
            .iter()
            .all(|l| l.trim_start_matches([' ', '\t']).starts_with("//"));
        let min_indent = code.iter().map(|l| indent_len(l)).min().unwrap_or(0);
        self.checkpoint(None);
        for (offset, text) in lines.iter().enumerate() {
            if text.trim().is_empty() {
                continue;
            }
            let line = first + offset;
            if uncomment {
                let indent = indent_len(text);
                let rest: String = text.chars().skip(indent).collect();
                let remove = if rest.starts_with("// ") { 3 } else { 2 };
                self.edit_chars(line, indent, remove, None);
            } else {
                self.edit_chars(line, min_indent, 0, Some("// "));
            }
        }
    }

    /// Removes `remove` chars at column `at` of `line`, or inserts `insert` there, and keeps
    /// the cursor and anchor on their text. Does not record undo.
    fn edit_chars(&mut self, line: usize, at: usize, remove: usize, insert: Option<&str>) {
        let start = self.rope.line_to_char(line) + at;
        let delta = match insert {
            Some(text) => {
                self.splice(start..start, text);
                text.chars().count() as isize
            }
            None => {
                self.splice(start..start + remove, "");
                -(remove as isize)
            }
        };
        shift(&mut self.cursor, line, at, delta);
        if let Some(anchor) = self.anchor.as_mut() {
            shift(anchor, line, at, delta);
        }
        self.touch();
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
        assert!(b.undo());
        assert_eq!(b.rope.to_string(), "");
        assert!(b.redo());
        assert_eq!(b.rope.to_string(), "abcdef");
        assert!(!b.redo());
    }

    #[test]
    fn movement_breaks_typing_groups_and_new_edit_clears_redo() {
        let mut b = buf("");
        b.insert_char('a');
        b.insert_char('b');
        b.move_to((0, 0), false);
        b.insert_char('c');
        assert_eq!(b.rope.to_string(), "cab");
        assert!(b.undo());
        assert_eq!(b.rope.to_string(), "ab");
        assert!(b.undo());
        assert_eq!(b.rope.to_string(), "");
        assert!(b.redo());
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
        b.undo();
        assert_eq!(
            b.lsp_next(),
            Some(LspNext::Change {
                version: 2,
                changes: vec![(None, String::new())],
            })
        );
        b.redo();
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
        ]);
        assert_eq!(
            b.rope.to_string(),
            "// header\nlet first = 1;\nlet b = first;\nstop\nnow\n"
        );
        assert_eq!(b.undo.len(), before + 1, "all edits are one undo step");
        assert!(b.undo());
        assert_eq!(b.rope.to_string(), "let a = 1;\nlet b = a;\nend\n");
    }

    #[test]
    fn apply_edits_moves_the_cursor_with_the_text() {
        // Insert before the cursor on another line: the cursor line shifts down.
        let mut b = buf("x\nabc");
        b.move_to((1, 2), false);
        b.apply_edits(&[edit((0, 0), (0, 0), "import os\n")]);
        assert_eq!(b.cursor, (2, 2));
        // The edit that ends at the cursor (a completion) leaves the cursor after its text.
        let mut b = buf("os.pa");
        b.move_to((0, 5), false);
        b.apply_edits(&[edit((0, 3), (0, 5), "path")]);
        assert_eq!(b.rope.to_string(), "os.path");
        assert_eq!(b.cursor, (0, 7));
    }

    #[test]
    fn apply_edits_drops_overlaps_and_clamps_out_of_range_positions() {
        let mut b = buf("abcdef");
        b.apply_edits(&[edit((0, 1), (0, 4), "X"), edit((0, 2), (0, 3), "Y")]);
        assert_eq!(
            b.rope.to_string(),
            "aXef",
            "the later overlapping edit is dropped"
        );
        b.apply_edits(&[edit((0, 0), (9, 99), "")]);
        assert_eq!(b.rope.to_string(), "", "an end past the text clamps to it");
    }

    #[test]
    fn apply_edits_sends_each_splice_to_the_servers_in_order() {
        let mut b = Buffer::from_text(Some(PathBuf::from("/x/a.rs")), "ab\ncd");
        let _ = b.lsp_next();
        b.apply_edits(&[edit((0, 0), (0, 1), "A"), edit((1, 1), (1, 2), "D")]);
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
        b.apply_edits(&[edit((0, 0), (0, 1), "")]);
        assert_eq!(b.rope.to_string(), "abc");
        assert!(b.undo.is_empty());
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
