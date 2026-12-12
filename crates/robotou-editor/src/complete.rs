//! The language popups of the editor: completion, signature help, the rename prompt, and the
//! code-action list, plus the formatting and workspace edits that come back from the servers.
//! Each popup is a small state on [`EditorPane`]; keys reach it through the pane's priority step
//! and it closes itself when the text under it moves away.

use robotou_core::cells;
use robotou_core::i18n::pad;
use std::ops::Range;
use std::path::{Path, PathBuf};

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::t;
use robotou_core::{
    is_text_field_key, CodeActionC, CompletionItem, Ctx, FileEdits, Handled, LspCall, LspCallKind,
    LspPos, LspRange, SignatureInfo, SignatureParam, TextEditC,
};

use ratatui::buffer::Buffer as Screen;
use ratatui::layout::Rect;

use crate::lsp::cursor_lsp_pos;
use crate::{view, EditorPane};

/// Rows a popup list shows at most.
pub const MAX_ROWS: usize = 10;

/// Identifier characters: the ones a completion word is made of.
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Char column where the identifier that ends at `col` starts (`col` itself when none).
pub fn word_start(chars: &[char], col: usize) -> usize {
    let col = col.min(chars.len());
    (0..col)
        .rev()
        .take_while(|&i| is_word_char(chars[i]))
        .last()
        .unwrap_or(col)
}

/// Indices of the items matching `prefix`, best score first and server order among equal
/// scores. An empty prefix keeps every item in server order.
pub fn rank(items: &[CompletionItem], prefix: &str) -> Vec<usize> {
    if prefix.is_empty() {
        return (0..items.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(prefix, CaseMatching::Smart, Normalization::Smart);
    let mut scratch = Vec::new();
    let mut scored: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let haystack = Utf32Str::new(&item.label, &mut scratch);
            pattern
                .score(haystack, &mut matcher)
                .map(|score| (score, index))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, index)| index).collect()
}

/// The characters that ask a language server for completions or parameter help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triggers {
    pub completion: Vec<char>,
    pub signature: Vec<char>,
    pub signature_retrigger: Vec<char>,
}

impl Default for Triggers {
    /// Until a server says otherwise: member access and paths for completions, a call's `(` for
    /// parameter help and `,` to update it.
    fn default() -> Triggers {
        Triggers {
            completion: vec!['.', ':', '>'],
            signature: vec!['('],
            signature_retrigger: vec![','],
        }
    }
}

/// The range of an accepted completion: the server's range, with its end moved to the cursor
/// when the user typed more on that line since the request.
fn accept_range(range: LspRange, cursor: LspPos) -> LspRange {
    let mut range = range;
    if range.start.line == cursor.line
        && range.end.line == cursor.line
        && cursor.col > range.end.col
    {
        range.end = cursor;
    }
    range
}

/// Moves `selected` by `delta` within `0..len` and keeps it inside the `top` window of
/// [`MAX_ROWS`] rows.
fn move_in_window(selected: &mut usize, top: &mut usize, len: usize, delta: isize) {
    if len == 0 {
        return;
    }
    let target = (*selected as isize + delta).clamp(0, len as isize - 1) as usize;
    *selected = target;
    let rows = MAX_ROWS.min(len);
    if target < *top {
        *top = target;
    } else if target >= *top + rows {
        *top = target + 1 - rows;
    }
}

/// The completion popup: candidates of the word under the cursor, filtered by what was typed.
#[derive(Debug, Clone)]
pub struct Completion {
    /// Line of the word being completed.
    pub line: usize,
    /// Char column where the word starts.
    pub start: usize,
    /// Every candidate, in server order.
    pub items: Vec<CompletionItem>,
    /// Indices into `items` that match the prefix, best first.
    pub shown: Vec<usize>,
    /// Index into `shown` of the selected row.
    pub selected: usize,
    /// Index into `shown` of the first visible row.
    pub top: usize,
}

impl Completion {
    fn refilter(&mut self, prefix: &str) {
        self.shown = rank(&self.items, prefix);
        self.selected = 0;
        self.top = 0;
    }

    fn move_by(&mut self, delta: isize) {
        move_in_window(&mut self.selected, &mut self.top, self.shown.len(), delta);
    }

    fn selected_item(&self) -> Option<&CompletionItem> {
        self.shown.get(self.selected).map(|&i| &self.items[i])
    }

    /// Visible filtered rows as text: label, kind, detail.
    pub fn rows(&self) -> Vec<String> {
        let end = (self.top + MAX_ROWS).min(self.shown.len());
        let items: Vec<&CompletionItem> = self.shown[self.top..end]
            .iter()
            .map(|&i| &self.items[i])
            .collect();
        let label_width = items
            .iter()
            .map(|item| cells::width(&item.label))
            .max()
            .unwrap_or(0)
            .min(40);
        items
            .iter()
            .map(|item| {
                let fits = cells::char_at(&item.label, label_width);
                let label: String = item.label.chars().take(fits).collect();
                format!(
                    "{}  {kind:<11}{detail}",
                    pad(&label, label_width),
                    kind = item.kind,
                    detail = item.detail
                )
            })
            .collect()
    }
}

/// The signature popup: the signature of the call the cursor is in, once the server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    /// Line of the call; the popup closes when the cursor leaves it.
    pub line: usize,
    /// Open parentheses not yet closed.
    pub depth: usize,
    /// The answer to show, when there is one.
    pub shown: Option<SignatureShown>,
}

/// A signature label and the char range of its active parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureShown {
    /// The whole signature.
    pub label: String,
    /// Char range of the active parameter within `label`.
    pub active: Option<Range<usize>>,
}

/// The code-action list.
#[derive(Debug, Clone)]
pub struct Actions {
    /// The actions, in server order.
    pub items: Vec<CodeActionC>,
    /// Selected action.
    pub selected: usize,
    /// First visible action.
    pub top: usize,
}

impl Actions {
    /// Titles of the visible actions.
    pub fn rows(&self) -> Vec<String> {
        let end = (self.top + MAX_ROWS).min(self.items.len());
        self.items[self.top..end]
            .iter()
            .map(|action| action.title.clone())
            .collect()
    }
}

/// The char range of parameter `index` in a signature label. Parameters are searched in order,
/// so a name that appears twice finds its own occurrence.
fn param_range(label: &str, params: &[SignatureParam], index: usize) -> Option<Range<usize>> {
    let chars: Vec<char> = label.chars().collect();
    let mut from = 0;
    for (i, param) in params.iter().enumerate() {
        let needle: Vec<char> = param.label.chars().collect();
        if needle.is_empty() || needle.len() > chars.len() {
            if i == index {
                return None;
            }
            continue;
        }
        let at =
            (from..=chars.len() - needle.len()).find(|&p| chars[p..p + needle.len()] == needle[..]);
        match at {
            Some(at) if i == index => return Some(at..at + needle.len()),
            Some(at) => from = at + needle.len(),
            None if i == index => return None,
            None => {}
        }
    }
    None
}

/// Position of a char pos as the server sees it.
fn lsp_of(pos: (usize, usize)) -> LspPos {
    LspPos::new(pos.0 as u32, pos.1 as u32)
}

impl EditorPane {
    /// Draws the completion, signature and code-action popups around the cursor.
    pub(crate) fn draw_popups(
        &self,
        area: Rect,
        screen: &mut Screen,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let Some(buf) = self.active_buffer() else {
            return;
        };
        let gutter = view::gutter_width(buf.line_count());
        let (line, col) = buf.cursor;
        let x = area.x + gutter + buf.display_col(line, col).saturating_sub(buf.scroll.1) as u16;
        let y = area.y + line.saturating_sub(buf.scroll.0) as u16;
        let anchor = (x, y);
        if let Some(shown) = self.signature.as_ref().and_then(|sig| sig.shown.as_ref()) {
            view::signature_popup(area, screen, anchor, shown);
        }
        if let Some(popup) = &self.completion {
            let rows = popup.rows();
            view::list_popup(
                area,
                screen,
                anchor,
                "completion",
                &rows,
                popup.shown.len(),
                popup.top,
                Some(popup.selected),
                robotou_core::ScrollbarPart::Completion,
                focused,
                self.completion_content.get(),
                scrollbars,
            );
        }
        if let Some(list) = &self.actions {
            view::list_popup(
                area,
                screen,
                anchor,
                &t!("code actions"),
                &list.rows(),
                list.items.len(),
                list.top,
                Some(list.selected),
                robotou_core::ScrollbarPart::CodeActions,
                focused,
                self.actions_content.get(),
                scrollbars,
            );
        }
    }

    /// Closes every language popup. Used when the file in view changes.
    pub(crate) fn close_popups(&mut self) {
        self.completion = None;
        self.signature = None;
        self.actions = None;
        self.rename = None;
    }

    /// Ctrl+Space and `/complete` (`explicit`), or a typed trigger (`trigger` is the character).
    pub(crate) fn request_completion(
        &mut self,
        ctx: &mut Ctx,
        trigger: Option<char>,
        explicit: bool,
    ) {
        if self
            .active_buffer()
            .is_some_and(crate::buffer::Buffer::has_multiple_cursors)
        {
            return;
        }
        if self.complete_locally(explicit, ctx) {
            return;
        }
        self.completion_explicit = explicit;
        if !self.lsp_at_cursor(ctx, |pos| LspCallKind::Completion { pos, trigger }) {
            self.completion_explicit = false;
            if explicit {
                ctx.notify(t!("no completions"));
            }
        }
    }

    /// A draft with a [`crate::Completer`]: the candidates now, without a server. False when
    /// the buffer is a file (its server answers) or there is no completer.
    fn complete_locally(&mut self, explicit: bool, ctx: &mut Ctx) -> bool {
        let Some(completer) = &self.completer else {
            return false;
        };
        let Some(buf) = self.buffers.get(self.active).filter(|b| b.path.is_none()) else {
            return false;
        };
        let (line, col) = buf.cursor;
        let offset = buf
            .rope
            .char_to_byte(buf.char_index(buf.cursor).min(buf.rope.len_chars()));
        let chars: Vec<char> = buf.line_chars(line).collect();
        let start = word_start(&chars, col);
        let range = LspRange {
            start: lsp_of((line, start)),
            end: lsp_of((line, col)),
        };
        let mut items = completer(&buf.rope.to_string(), offset);
        for item in &mut items {
            item.insert.range = range;
        }
        self.open_completion(items, explicit, ctx);
        true
    }

    /// The trigger characters for the active file: its language server's, once it has said,
    /// else the defaults.
    fn active_triggers(&self) -> Triggers {
        self.active_path()
            .and_then(robotou_core::lsp::language_for_path)
            .and_then(|language| self.triggers.get(language))
            .cloned()
            .unwrap_or_default()
    }

    /// Asks for parameter help at the cursor.
    pub(crate) fn request_signature(&mut self, ctx: &mut Ctx) {
        if self
            .active_buffer()
            .is_some_and(crate::buffer::Buffer::has_multiple_cursors)
        {
            return;
        }
        self.lsp_at_cursor(ctx, |pos| LspCallKind::SignatureHelp { pos });
    }

    /// `editor signature` and the palette: parameter help for the call around the cursor.
    pub(crate) fn signature_help_command(&mut self, ctx: &mut Ctx) {
        let Some(buf) = self
            .active_buffer()
            .filter(|buffer| !buffer.has_multiple_cursors())
        else {
            return;
        };
        let line = buf.cursor.0;
        self.signature = Some(Signature {
            line,
            depth: 1,
            shown: None,
        });
        self.request_signature(ctx);
    }

    /// Completion answer for the active file. Dropped when the text moved on since the request.
    pub(crate) fn lsp_completion(
        &mut self,
        path: &Path,
        version: u64,
        items: &[CompletionItem],
        ctx: &mut Ctx,
    ) {
        let explicit = std::mem::take(&mut self.completion_explicit);
        if self.active_path() != Some(path) {
            return;
        }
        if self
            .buffers
            .get(self.active)
            .is_none_or(|buf| buf.has_multiple_cursors() || version < buf.lsp_version())
        {
            return;
        }
        self.open_completion(items.to_vec(), explicit, ctx);
    }

    /// Opens the popup on `items`, ranked against the word before the cursor; says so when
    /// nothing matches and the user asked.
    fn open_completion(&mut self, items: Vec<CompletionItem>, explicit: bool, ctx: &mut Ctx) {
        let Some(buf) = self
            .buffers
            .get(self.active)
            .filter(|buf| !buf.has_multiple_cursors())
        else {
            return;
        };
        let (line, col) = buf.cursor;
        let chars: Vec<char> = buf.line_chars(line).collect();
        let start = word_start(&chars, col);
        let prefix: String = chars[start..col.min(chars.len())].iter().collect();
        let mut popup = Completion {
            line,
            start,
            items,
            shown: Vec::new(),
            selected: 0,
            top: 0,
        };
        popup.refilter(&prefix);
        if popup.shown.is_empty() {
            self.completion = None;
            if explicit {
                ctx.notify(t!("no completions"));
            }
            return;
        }
        self.completion_content.changed();
        self.completion = Some(popup);
    }

    /// Parameter help answer for the active file.
    pub(crate) fn lsp_signature(
        &mut self,
        path: &Path,
        version: u64,
        signatures: &[SignatureInfo],
        active_signature: Option<usize>,
        active_param: Option<usize>,
    ) {
        if self.active_path() != Some(path) || self.signature.is_none() {
            return;
        }
        if self
            .buffers
            .get(self.active)
            .is_none_or(|b| b.has_multiple_cursors() || version < b.lsp_version())
        {
            return;
        }
        if signatures.is_empty() {
            self.signature = None;
            return;
        }
        let index = active_signature.unwrap_or(0).min(signatures.len() - 1);
        let info = &signatures[index];
        let active = active_param.and_then(|p| param_range(&info.label, &info.params, p));
        if let Some(sig) = self.signature.as_mut() {
            sig.shown = Some(SignatureShown {
                label: info.label.clone(),
                active,
            });
        }
    }

    /// Formatting answer: applied as one undo step, with the cursor kept on its line.
    pub(crate) fn lsp_format(
        &mut self,
        path: &Path,
        version: u64,
        edits: &[TextEditC],
        ctx: &mut Ctx,
    ) {
        let Some(buf) = self.buffers.iter_mut().find(|b| {
            b.path
                .as_deref()
                .is_some_and(|p| robotou_core::same_file(p, path))
        }) else {
            return;
        };
        if version < buf.lsp_version() {
            return;
        }
        if edits.is_empty() {
            ctx.notify(t!("nothing to format"));
            return;
        }
        let (line, col) = buf.cursor;
        match buf.apply_edits(edits) {
            Ok(true) => {
                buf.move_to((line, col), false);
                ctx.notify(t!("formatted"));
            }
            Ok(false) => ctx.notify(t!("nothing to format")),
            Err(_) => ctx.notify(t!("file publication is finishing; try editing again")),
        }
    }

    /// Edits to files from a rename, a code action or the server: each file's buffer in this
    /// pane takes its own edits. Files not open here are ignored.
    pub(crate) fn prepare_files(
        &mut self,
        edits: &FileEdits,
        open_missing: &[PathBuf],
    ) -> Result<crate::PreparedWorkspaceEdit, String> {
        let mut admissions = Vec::new();
        let mut unopened = Vec::new();
        for (path, _) in edits.iter().filter(|(_, list)| !list.is_empty()) {
            if let Some(index) = self.buffers.iter().position(|buffer| {
                buffer
                    .path
                    .as_deref()
                    .is_some_and(|open| robotou_core::same_file(open, path.as_path()))
            }) {
                admissions.push(
                    self.buffers[index]
                        .request_dirty_transition()
                        .map_err(|_| t!("file publication is finishing; try editing again"))?,
                );
            } else if open_missing
                .iter()
                .any(|missing| robotou_core::same_file(missing, path))
            {
                let mut buffer = crate::buffer::Buffer::open(path).map_err(|error| {
                    t!(
                        "could not prepare workspace edit for {path}: {error}",
                        path = path.display(),
                        error = error
                    )
                })?;
                buffer.set_dirty_path_hook(self.dirty_path_hook.clone());
                admissions.push(
                    buffer
                        .request_dirty_transition()
                        .map_err(|_| t!("file publication is finishing; try editing again"))?,
                );
                unopened.push(buffer);
            }
        }
        Ok(crate::PreparedWorkspaceEdit {
            admissions,
            unopened,
        })
    }

    pub(crate) fn apply_prepared_files(
        &mut self,
        edits: &FileEdits,
        mut prepared: crate::PreparedWorkspaceEdit,
    ) -> Result<bool, crate::buffer::EditRefused> {
        for buffer in prepared.unopened.drain(..) {
            self.insert_after_active(buffer);
        }
        let mut changed = false;
        for (path, list) in edits.iter().filter(|(_, list)| !list.is_empty()) {
            if let Some(index) = self.buffers.iter().position(|buffer| {
                buffer
                    .path
                    .as_deref()
                    .is_some_and(|open| robotou_core::same_file(open, path.as_path()))
            }) {
                changed |= self.buffers[index].apply_edits(list)?;
            }
        }
        drop(prepared.admissions);
        Ok(changed)
    }

    pub(crate) fn apply_files(
        &mut self,
        edits: &FileEdits,
    ) -> Result<bool, crate::buffer::EditRefused> {
        let prepared = self
            .prepare_files(edits, &[])
            .map_err(|_| crate::buffer::EditRefused)?;
        self.apply_prepared_files(edits, prepared)
    }

    /// Code-action answer: the list pops up, or the status says there is none.
    pub(crate) fn lsp_actions(&mut self, items: &[CodeActionC], ctx: &mut Ctx) {
        if items.is_empty() {
            ctx.notify(t!("no actions"));
            return;
        }
        self.close_popups();
        self.actions_content.changed();
        self.actions = Some(Actions {
            items: items.to_vec(),
            selected: 0,
            top: 0,
        });
    }

    /// Keeps the popups in step after a key that went to the editor: closes what the key moved
    /// away from, and asks the servers when the key was a trigger. `before` is the buffer version
    /// before the key.
    pub(crate) fn after_key(&mut self, key: &KeyEvent, before: u64, ctx: &mut Ctx) {
        let Some(buf) = self.buffers.get(self.active) else {
            return;
        };
        if buf.has_multiple_cursors() {
            self.completion = None;
            self.signature = None;
            return;
        }
        let changed = buf.version() != before;
        let (line, col) = buf.cursor;
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let typed = match key.code {
            KeyCode::Char(c) if plain => Some(c),
            _ => None,
        };
        let chars: Vec<char> = buf.line_chars(line).collect();
        let word_before = col >= 2 && is_word_char(chars[col - 2]);

        if let Some(popup) = self.completion.as_mut() {
            let keeps =
                changed && (typed.is_some_and(is_word_char) || key.code == KeyCode::Backspace);
            let prefix = (line == popup.line && col >= popup.start).then(|| {
                chars[popup.start.min(chars.len())..col.min(chars.len())]
                    .iter()
                    .collect::<String>()
            });
            match prefix {
                Some(prefix) if keeps => popup.refilter(&prefix),
                _ => self.completion = None,
            }
        }
        if self
            .completion
            .as_ref()
            .is_some_and(|popup| popup.shown.is_empty())
        {
            self.completion = None;
        }
        if self.signature.as_ref().is_some_and(|sig| sig.line != line) {
            self.signature = None;
        }
        if !changed {
            return;
        }
        let Some(c) = typed else {
            return;
        };
        let triggers = self.active_triggers();
        if is_word_char(c) {
            if word_before {
                self.request_completion(ctx, None, false);
            }
        } else if triggers.completion.contains(&c) {
            self.request_completion(ctx, Some(c), false);
        }
        // Parameter help: `(` and `)` keep count of the calls opened on this line, so the popup
        // closes with the call it was opened for.
        match c {
            '(' => match self.signature.as_mut() {
                Some(sig) if sig.line == line => sig.depth += 1,
                _ => {
                    self.signature = Some(Signature {
                        line,
                        depth: 1,
                        shown: None,
                    })
                }
            },
            ')' => {
                if let Some(sig) = self.signature.as_mut() {
                    sig.depth = sig.depth.saturating_sub(1);
                    if sig.depth == 0 {
                        self.signature = None;
                    }
                }
                return;
            }
            _ => {}
        }
        let open = self.signature.is_some();
        if c == '(' || (open && triggers.signature_retrigger.contains(&c)) {
            self.request_signature(ctx);
        } else if triggers.signature.contains(&c) {
            if !open {
                self.signature = Some(Signature {
                    line,
                    depth: 1,
                    shown: None,
                });
            }
            self.request_signature(ctx);
        }
    }

    /// Keys of the popups that take them: the rename prompt takes every key, the code-action list
    /// and the completion popup take their navigation keys, and Esc closes the signature popup.
    /// Returns `None` for keys that go on to the text.
    pub(crate) fn language_popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        if self.rename.is_some() {
            return self.rename_key(key, ctx);
        }
        if self.actions.is_some() {
            return self.actions_key(key, ctx);
        }
        if self.completion.is_some() {
            if let Some(handled) = self.completion_key(key, ctx) {
                return Some(handled);
            }
        }
        if key.code == KeyCode::Esc && self.signature.is_some() {
            self.signature = None;
            return Some(Handled::Yes);
        }
        None
    }

    fn completion_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        let popup = self.completion.as_mut()?;
        match key.code {
            KeyCode::Up => popup.move_by(-1),
            KeyCode::Down => popup.move_by(1),
            KeyCode::PageUp => popup.move_by(-(MAX_ROWS as isize)),
            KeyCode::PageDown => popup.move_by(MAX_ROWS as isize),
            KeyCode::Esc => self.completion = None,
            KeyCode::Enter | KeyCode::Tab if !popup.shown.is_empty() => {
                if self.accept_completion().is_err() {
                    ctx.notify(t!("file publication is finishing; try editing again"));
                }
            }
            _ => return None,
        }
        Some(Handled::Yes)
    }

    /// Inserts the selected candidate: its `insert` edit and `extra_edits`, as one undo step.
    fn accept_completion(&mut self) -> Result<bool, crate::buffer::EditRefused> {
        let Some(popup) = self.completion.take() else {
            return Ok(false);
        };
        let Some(item) = popup.selected_item().cloned() else {
            return Ok(false);
        };
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return Ok(false);
        };
        let cursor = lsp_of(buf.cursor);
        // Only a snippet is parsed: plain text (a `$var` included) goes in as sent.
        let snippet = item
            .snippet
            .then(|| crate::snippet::parse(&item.insert.text));
        let text = match &snippet {
            Some(snippet) => snippet.text.clone(),
            None => item.insert.text.clone(),
        };
        let mut edits = vec![TextEditC {
            range: accept_range(item.insert.range, cursor),
            text,
        }];
        edits.extend(item.extra_edits.iter().cloned());
        let changed = buf.apply_edits(&edits)?;
        if changed {
            if let Some(snippet) = snippet {
                self.start_snippet(&snippet);
            }
        }
        Ok(changed)
    }

    fn actions_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        let list = self.actions.as_mut()?;
        match key.code {
            KeyCode::Up => move_in_window(&mut list.selected, &mut list.top, list.items.len(), -1),
            KeyCode::Down => move_in_window(&mut list.selected, &mut list.top, list.items.len(), 1),
            KeyCode::PageUp => move_in_window(
                &mut list.selected,
                &mut list.top,
                list.items.len(),
                -(MAX_ROWS as isize),
            ),
            KeyCode::PageDown => move_in_window(
                &mut list.selected,
                &mut list.top,
                list.items.len(),
                MAX_ROWS as isize,
            ),
            KeyCode::Esc => self.actions = None,
            KeyCode::Enter => {
                if let Some(list) = self.actions.take() {
                    let index = list.selected;
                    if let Some(action) = list.items.into_iter().nth(index) {
                        self.run_action(action, ctx);
                    }
                }
            }
            _ => return None,
        }
        Some(Handled::Yes)
    }

    /// Applies a chosen code action: its edit goes through the app, its command to the server.
    fn run_action(&mut self, action: CodeActionC, ctx: &mut Ctx) {
        if let Some(edits) = action.edit {
            ctx.workspace_edit(edits);
        }
        if let Some((command, arguments)) = action.command {
            let Some(buf) = self.active_buffer() else {
                return;
            };
            let Some(path) = buf.path.clone() else {
                return;
            };
            let version = buf.lsp_version();
            ctx.lsp(LspCall {
                path,
                version,
                kind: LspCallKind::ExecuteCommand { command, arguments },
            });
        }
    }

    /// `lsp.rename` (Shift+F6): the prompt, prefilled with the identifier under the cursor.
    pub(crate) fn open_rename(&mut self) {
        let Some(buf) = self.buffers.get(self.active) else {
            return;
        };
        let (line, col) = buf.cursor;
        let chars: Vec<char> = buf.line_chars(line).collect();
        let col = col.min(chars.len());
        let start = word_start(&chars, col);
        let end = (col..chars.len())
            .take_while(|&i| is_word_char(chars[i]))
            .last()
            .map_or(col, |i| i + 1);
        let name: String = chars[start..end].iter().collect();
        self.close_popups();
        self.rename = Some(name);
    }

    fn rename_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        let text = self.rename.as_mut()?;
        match key.code {
            KeyCode::Esc => self.rename = None,
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                text.push(c);
            }
            KeyCode::Enter => {
                let name = text.trim().to_string();
                self.rename = None;
                if !name.is_empty() {
                    self.request_rename(name, ctx);
                }
            }
            _ if is_text_field_key(&key) => {}
            _ => return None,
        }
        Some(Handled::Yes)
    }

    fn request_rename(&mut self, name: String, ctx: &mut Ctx) {
        if !self.lsp_at_cursor(ctx, move |pos| LspCallKind::Rename {
            pos,
            new_name: name,
        }) {
            ctx.notify(t!("rename needs a file on disk"));
        }
    }

    /// `lsp.format` (Ctrl+Alt+L): the selection when there is one, else the whole file.
    pub(crate) fn request_format(&mut self, ctx: &mut Ctx) {
        let range = self.active_buffer().and_then(|buf| {
            buf.selection()
                .map(|(start, end)| LspRange::new(lsp_of(start), lsp_of(end)))
        });
        if !self.lsp_at_cursor(ctx, move |_| LspCallKind::Format { range }) {
            ctx.notify(t!("format needs a file on disk"));
        }
    }

    /// `lsp.code_action` (Alt+Enter): actions for the selection, or for the cursor.
    pub(crate) fn request_actions(&mut self, ctx: &mut Ctx) {
        let Some(buf) = self.active_buffer() else {
            return;
        };
        let range = match buf.selection() {
            Some((start, end)) => LspRange::new(lsp_of(start), lsp_of(end)),
            None => {
                let pos = cursor_lsp_pos(buf);
                LspRange::new(pos, pos)
            }
        };
        if !self.lsp_at_cursor(ctx, move |_| LspCallKind::CodeActions { range }) {
            ctx.notify(t!("no code actions here"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::{LspReply, Pane, PaneEvent};

    fn item(label: &str) -> CompletionItem {
        CompletionItem {
            label: label.into(),
            kind: "function".into(),
            detail: String::new(),
            insert: TextEditC {
                range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 0)),
                text: label.into(),
            },
            extra_edits: Vec::new(),
            snippet: false,
        }
    }

    #[test]
    fn a_draft_completes_with_its_completer_while_typing_and_on_request() {
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = seen.clone();
        let mut pane = EditorPane::draft("SQL draft", "");
        pane.set_completer(Box::new(move |text: &str, offset: usize| {
            log.borrow_mut().push((text.to_string(), offset));
            vec![item("users"), item("issues"), item("\"user log\"")]
        }));
        let mut ctx = Ctx::new();
        let key = |pane: &mut EditorPane, code: KeyCode, ctx: &mut Ctx| {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            if pane.popup_key(key, ctx) == Handled::No {
                pane.handle_key(key, ctx);
            }
        };
        for c in "é us".chars() {
            key(&mut pane, KeyCode::Char(c), &mut ctx);
        }
        // Asked on the second letter of a word, with the byte offset of the cursor.
        assert_eq!(seen.borrow().last().unwrap(), &("é us".to_string(), 5));
        let popup = pane.completion.as_ref().expect("popup open");
        assert_eq!(popup.start, 2);
        assert_eq!(
            popup.items[popup.shown[0]].label, "users",
            "best match first"
        );
        key(&mut pane, KeyCode::Char('e'), &mut ctx);
        key(&mut pane, KeyCode::Enter, &mut ctx);
        assert_eq!(pane.active_buffer().unwrap().rope.to_string(), "é users");
        assert!(ctx
            .take_requests()
            .iter()
            .all(|r| !format!("{r:?}").contains("Lsp")));

        // Ctrl+Space with nothing typed offers everything; Esc closes.
        key(&mut pane, KeyCode::Char(' '), &mut ctx);
        pane.run_command("editor.complete", &[], &mut ctx);
        assert_eq!(pane.completion.as_ref().unwrap().shown.len(), 3);
        key(&mut pane, KeyCode::Esc, &mut ctx);
        assert!(pane.completion.is_none());
    }

    #[test]
    fn large_popup_lists_format_only_the_visible_rows() {
        let items: Vec<CompletionItem> = (0..10_000)
            .map(|n| item(&format!("completion {n}")))
            .collect();
        let completion = Completion {
            line: 0,
            start: 0,
            shown: (0..items.len()).collect(),
            items,
            selected: 5_000,
            top: 5_000,
        };
        let rows = completion.rows();
        assert_eq!(rows.len(), MAX_ROWS);
        assert!(rows[0].contains("completion 5000"));

        let actions = Actions {
            items: (0..10_000)
                .map(|n| CodeActionC {
                    title: format!("action {n}"),
                    edit: None,
                    command: None,
                })
                .collect(),
            selected: 5_000,
            top: 5_000,
        };
        assert_eq!(actions.rows().len(), MAX_ROWS);
        assert_eq!(actions.rows()[0], "action 5000");
    }

    #[test]
    fn word_start_finds_the_identifier_before_the_cursor() {
        let chars: Vec<char> = "os.path_x".chars().collect();
        assert_eq!(word_start(&chars, 9), 3);
        assert_eq!(word_start(&chars, 3), 3, "after a dot the word is empty");
        assert_eq!(word_start(&chars, 2), 0);
    }

    #[test]
    fn rank_filters_fuzzily_and_keeps_server_order_on_ties() {
        let items: Vec<CompletionItem> = ["print", "pprint", "append", "pop"]
            .iter()
            .map(|l| item(l))
            .collect();
        assert_eq!(rank(&items, ""), vec![0, 1, 2, 3]);
        let found = rank(&items, "pr");
        assert_eq!(found.first(), Some(&0), "print ranks first");
        assert!(!found.contains(&2), "append does not match pr");
        assert!(rank(&items, "zz").is_empty());
    }

    #[test]
    fn accepted_range_reaches_the_cursor_when_the_user_typed_more() {
        let range = LspRange::new(LspPos::new(0, 3), LspPos::new(0, 5));
        assert_eq!(
            accept_range(range, LspPos::new(0, 7)).end,
            LspPos::new(0, 7)
        );
        assert_eq!(
            accept_range(range, LspPos::new(0, 5)).end,
            LspPos::new(0, 5)
        );
        assert_eq!(
            accept_range(range, LspPos::new(1, 0)).end,
            LspPos::new(0, 5)
        );
    }

    #[test]
    fn param_range_finds_each_parameter_in_order() {
        let params = vec![
            SignatureParam { label: "x".into() },
            SignatureParam { label: "x".into() },
        ];
        assert_eq!(param_range("f(x, x)", &params, 0), Some(2..3));
        assert_eq!(param_range("f(x, x)", &params, 1), Some(5..6));
        assert_eq!(param_range("f(a)", &params, 0), None);
    }

    #[test]
    fn move_in_window_keeps_the_selection_visible() {
        let (mut selected, mut top) = (0, 0);
        for _ in 0..12 {
            move_in_window(&mut selected, &mut top, 12, 1);
        }
        assert_eq!((selected, top), (11, 2));
        move_in_window(&mut selected, &mut top, 12, -11);
        assert_eq!((selected, top), (0, 0));
    }

    thread_local! {
        static TEST_ROOT: tempfile::TempDir = tempfile::Builder::new()
            .prefix("robotou-complete-")
            .tempdir()
            .unwrap();
    }

    fn scratch(name: &str, text: &str) -> std::path::PathBuf {
        let dir = TEST_ROOT.with(|root| root.path().join(name));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(name);
        std::fs::write(&path, text).expect("fixture");
        path
    }

    fn pane_with(path: &std::path::Path) -> EditorPane {
        let mut pane = EditorPane::new();
        pane.open(path).expect("open");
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

    /// The LSP calls a key press asked for: completion triggers and parameter-help requests.
    fn calls(mut ctx: Ctx) -> Vec<String> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|r| match r {
                robotou_core::Request::Lsp(call) => Some(match call.kind {
                    LspCallKind::Completion { trigger, .. } => format!("complete {trigger:?}"),
                    LspCallKind::SignatureHelp { .. } => "signature".to_string(),
                    other => format!("{other:?}"),
                }),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typed_characters_trigger_what_the_language_server_declared() {
        let path = scratch("triggers.rs", "x\n");
        let mut pane = pane_with(&path);
        let type_char = |pane: &mut EditorPane, c: char| {
            calls(press(pane, KeyCode::Char(c), KeyModifiers::NONE))
        };
        // Before the server has said: the defaults.
        assert_eq!(type_char(&mut pane, '.'), ["complete Some('.')"]);
        assert!(type_char(&mut pane, '$').is_empty());

        let triggers = LspReply::Triggers {
            language: "rust".into(),
            completion: vec!['$'],
            signature: vec!['(', '<'],
            signature_retrigger: vec![','],
        };
        pane.handle_event(
            &PaneEvent::Lsp(std::sync::Arc::new(triggers)),
            &mut Ctx::new(),
        );
        assert_eq!(type_char(&mut pane, '$'), ["complete Some('$')"]);
        assert!(
            type_char(&mut pane, '.').is_empty(),
            "not a trigger of this server"
        );
        // `,` asks again only while parameter help is open; `<` opens it.
        assert!(type_char(&mut pane, ',').is_empty());
        assert_eq!(type_char(&mut pane, '<'), ["signature"]);
        assert_eq!(type_char(&mut pane, ','), ["signature"]);

        // Another language keeps the defaults.
        let other = scratch("triggers.py", "x\n");
        let mut pane = pane_with(&other);
        pane.handle_event(
            &PaneEvent::Lsp(std::sync::Arc::new(LspReply::Triggers {
                language: "rust".into(),
                completion: vec!['$'],
                signature: Vec::new(),
                signature_retrigger: Vec::new(),
            })),
            &mut Ctx::new(),
        );
        assert_eq!(type_char(&mut pane, '.'), ["complete Some('.')"]);
    }

    fn make_value() -> CompletionItem {
        CompletionItem {
            label: "make_value".into(),
            kind: "function".into(),
            detail: String::new(),
            insert: TextEditC {
                range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 2)),
                text: "make_value".into(),
            },
            extra_edits: Vec::new(),
            snippet: false,
        }
    }

    /// A pane on `ma` with the completion list open on `item`.
    fn list_with(name: &str, item: CompletionItem) -> EditorPane {
        let path = scratch(name, "ma\n");
        let mut pane = pane_with(&path);
        pane.tick_ctx(&mut Ctx::new());
        press(&mut pane, KeyCode::End, KeyModifiers::NONE);
        let reply = PaneEvent::Lsp(std::sync::Arc::new(LspReply::Completion {
            path,
            version: 0,
            items: vec![item],
        }));
        pane.handle_event(&reply, &mut Ctx::new());
        assert!(pane.wants_esc(), "the list is open");
        pane
    }

    #[test]
    fn publication_refuses_format_completion_and_workspace_edits_transactionally() {
        let path = scratch("busy_edits.rs", "ma\nkeep\n");
        let mut pane = pane_with(&path);
        pane.buffers[pane.active].move_to((0, 2), false);
        pane.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        let before = pane.active_buffer().unwrap().snapshot();
        let edits = vec![
            TextEditC {
                range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 2)),
                text: "make_value".into(),
            },
            TextEditC {
                range: LspRange::new(LspPos::new(1, 0), LspPos::new(1, 0)),
                text: "use value;\n".into(),
            },
        ];

        let mut ctx = Ctx::new();
        pane.lsp_format(&path, 0, &edits, &mut ctx);
        assert_eq!(pane.active_buffer().unwrap().rope, before.text);
        assert_eq!(pane.active_buffer().unwrap().cursor, before.cursor);
        assert!(pane.active_buffer().unwrap().undo.is_empty());

        pane.completion = Some(Completion {
            line: 0,
            start: 0,
            items: vec![CompletionItem {
                label: "make_value".into(),
                kind: "function".into(),
                detail: String::new(),
                insert: edits[0].clone(),
                extra_edits: vec![edits[1].clone()],
                snippet: false,
            }],
            shown: vec![0],
            selected: 0,
            top: 0,
        });
        assert_eq!(pane.accept_completion(), Err(crate::buffer::EditRefused));
        assert_eq!(pane.active_buffer().unwrap().rope, before.text);
        assert_eq!(pane.active_buffer().unwrap().cursor, before.cursor);
        assert!(pane.active_buffer().unwrap().undo.is_empty());

        let files = vec![(path.clone(), edits)];
        assert_eq!(pane.apply_files(&files), Err(crate::buffer::EditRefused));
        assert_eq!(pane.active_buffer().unwrap().rope, before.text);
        assert_eq!(pane.active_buffer().unwrap().cursor, before.cursor);
        assert!(pane.active_buffer().unwrap().undo.is_empty());
    }

    fn snippet_item(text: &str) -> CompletionItem {
        CompletionItem {
            snippet: true,
            insert: TextEditC {
                range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 2)),
                text: text.into(),
            },
            ..make_value()
        }
    }

    fn line_and_selection(pane: &EditorPane) -> (String, Option<String>) {
        let buf = pane.active_buffer().unwrap();
        (buf.line_text(0), buf.selected_text())
    }

    #[test]
    fn a_snippet_fills_in_field_by_field_with_tab() {
        let mut pane = list_with(
            "snip.rs",
            snippet_item("make_pair(${1:left}, ${2:right})$0"),
        );
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            line_and_selection(&pane),
            ("make_pair(left, right)".into(), Some("left".into()))
        );
        press(&mut pane, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            line_and_selection(&pane),
            ("make_pair(a, right)".into(), Some("right".into())),
            "the next field moved with the edit"
        );
        // Shift+Tab goes back, Tab forward again.
        press(&mut pane, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(line_and_selection(&pane).1, Some("a".into()));
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        for c in "bb".chars() {
            press(&mut pane, KeyCode::Char(c), KeyModifiers::NONE);
        }
        // The last Tab goes to `$0` and ends the snippet; Tab is then Tab again.
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        let buf = pane.active_buffer().unwrap();
        assert_eq!(buf.line_text(0), "make_pair(a, bb)");
        assert_eq!(buf.cursor, (0, 16));
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            pane.active_buffer().unwrap().line_text(0),
            "make_pair(a, bb)    "
        );
    }

    #[test]
    fn leaving_the_field_or_esc_ends_the_snippet() {
        let mut pane = list_with("leave.rs", snippet_item("f(${1:x}, ${2:y})"));
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Home, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            pane.active_buffer().unwrap().line_text(0),
            "    f(x, y)",
            "Tab indents once the cursor left the field"
        );

        let mut pane = list_with("esc.rs", snippet_item("f(${1:x}, ${2:y})"));
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(line_and_selection(&pane), ("f(x, y)".into(), None));
        press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(pane.active_buffer().unwrap().line_text(0), "f(x    , y)");
    }

    #[test]
    fn plain_text_with_dollars_goes_in_as_sent() {
        let item = CompletionItem {
            insert: TextEditC {
                range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 2)),
                text: "$HOME ${x}".into(),
            },
            ..make_value()
        };
        let mut pane = list_with("plain.rs", item);
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(line_and_selection(&pane), ("$HOME ${x}".into(), None));
    }

    #[test]
    fn a_completion_answer_for_an_older_text_is_ignored() {
        let path = scratch("stale.rs", "ma\n");
        let mut pane = pane_with(&path);
        let mut ctx = Ctx::new();
        // The servers hear the open, then the typing: their version moves on.
        pane.tick_ctx(&mut ctx);
        press(&mut pane, KeyCode::End, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Char('k'), KeyModifiers::NONE);
        pane.tick_ctx(&mut ctx);
        let current = pane.active_buffer().map(|b| b.lsp_version()).unwrap_or(0);
        assert!(current > 0);
        let stale = PaneEvent::Lsp(std::sync::Arc::new(LspReply::Completion {
            path: path.clone(),
            version: current - 1,
            items: vec![make_value()],
        }));
        pane.handle_event(&stale, &mut Ctx::new());
        assert!(!pane.wants_esc(), "the stale answer opens nothing");
        let fresh = PaneEvent::Lsp(std::sync::Arc::new(LspReply::Completion {
            path: path.clone(),
            version: current,
            items: vec![make_value()],
        }));
        pane.handle_event(&fresh, &mut Ctx::new());
        assert!(
            pane.wants_esc(),
            "the answer for the current text opens the list"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn several_cursors_never_create_signature_state_that_consumes_escape() {
        let mut pane = EditorPane::draft("draft.rs", "x");
        pane.buffers[pane.active].move_to((0, 1), false);
        assert!(pane.buffers[pane.active].toggle_extra_cursor((0, 0)));
        press(&mut pane, KeyCode::Char('('), KeyModifiers::NONE);
        assert!(pane.signature.is_none());
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(pane.active_buffer().unwrap().cursor_count(), 1);
    }

    #[test]
    fn a_late_completion_answer_is_dropped_after_adding_a_cursor() {
        let path = scratch("late.rs", "ma\n");
        let mut pane = pane_with(&path);
        pane.tick_ctx(&mut Ctx::new());
        press(&mut pane, KeyCode::End, KeyModifiers::NONE);
        assert!(pane.buffers[pane.active].toggle_extra_cursor((0, 0)));
        let version = pane.active_buffer().unwrap().lsp_version();
        pane.lsp_completion(&path, version, &[make_value()], &mut Ctx::new());
        assert!(pane.completion.is_none());
        press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pane.active_buffer().unwrap().rope.to_string(), "\nma\n\n");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn cursor_moves_close_the_list() {
        let path = scratch("moves.rs", "ma\n");
        let mut pane = pane_with(&path);
        let mut ctx = Ctx::new();
        pane.tick_ctx(&mut ctx);
        let reply = PaneEvent::Lsp(std::sync::Arc::new(LspReply::Completion {
            path: path.clone(),
            version: 0,
            items: vec![make_value()],
        }));
        pane.handle_event(&reply, &mut Ctx::new());
        assert!(pane.wants_esc());
        press(&mut pane, KeyCode::Left, KeyModifiers::NONE);
        assert!(!pane.wants_esc(), "moving the cursor closes the list");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rename_prompt_takes_keys_and_is_prefilled_with_the_word() {
        let path = scratch("rename.rs", "let value = 1;\n");
        let mut pane = pane_with(&path);
        for _ in 0..5 {
            press(&mut pane, KeyCode::Right, KeyModifiers::NONE);
        }
        let mut ctx = Ctx::new();
        pane.run_command("lsp.rename", &[], &mut ctx);
        assert_eq!(pane.rename.as_deref(), Some("value"));
        assert!(pane.wants_esc());
        press(&mut pane, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(pane.rename.as_deref(), Some("valuex"));
        press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
        assert!(pane.rename.is_none(), "Esc cancels");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn format_answer_for_an_older_text_is_dropped_and_the_cursor_stays_on_its_line() {
        let path = scratch("format.rs", "a  =  1\nb\n");
        let mut pane = pane_with(&path);
        let mut ctx = Ctx::new();
        pane.tick_ctx(&mut ctx);
        press(&mut pane, KeyCode::End, KeyModifiers::NONE);
        press(&mut pane, KeyCode::Char('!'), KeyModifiers::NONE);
        pane.tick_ctx(&mut ctx);
        let edit = TextEditC {
            range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 8)),
            text: "a = 1".into(),
        };
        let current = pane.active_buffer().map(|b| b.lsp_version()).unwrap_or(0);
        pane.handle_event(
            &PaneEvent::Lsp(std::sync::Arc::new(LspReply::FormatEdits {
                path: path.clone(),
                version: current - 1,
                edits: vec![edit.clone()],
            })),
            &mut Ctx::new(),
        );
        assert_eq!(
            pane.active_buffer().unwrap().rope.to_string(),
            "a  =  1!\nb\n",
            "the stale answer changes nothing"
        );
        let line = pane.active_buffer().unwrap().cursor.0;
        pane.handle_event(
            &PaneEvent::Lsp(std::sync::Arc::new(LspReply::FormatEdits {
                path: path.clone(),
                version: current,
                edits: vec![edit],
            })),
            &mut Ctx::new(),
        );
        let buf = pane.active_buffer().unwrap();
        assert!(buf.rope.to_string().starts_with("a = 1"));
        assert_eq!(buf.cursor.0, line, "the cursor keeps its line");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
