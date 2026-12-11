//! The find and replace bar and the go-to-line prompt. They sit above the text of the active
//! buffer and take the keyboard while open. Matches are recomputed when the query or the text
//! changes; navigation works from the selection (a selected match is the current one) or the
//! cursor.

use std::ops::Range;

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span as TextSpan};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::t;
use robotou_core::{is_text_field_key, Ctx, Handled};

use crate::buffer::Buffer;
use crate::search::{to_char_ranges, Matcher};
use crate::EditorPane;

/// Which field of the find bar the keys go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Field {
    #[default]
    Find,
    Replace,
}

/// Search state of the editor pane. The query survives closing the bar, so F3 works after.
#[derive(Debug, Default)]
pub struct FindState {
    /// The bar is visible and takes the keys.
    pub open: bool,
    /// The replace row is shown (Ctrl+R).
    pub replace_mode: bool,
    /// Which field receives typing.
    pub field: Field,
    /// The search text.
    pub query: String,
    /// The replacement text.
    pub replacement: String,
    /// Regex mode (Alt+R); otherwise the query is literal.
    pub regex: bool,
    /// Char index where the search started when the bar opened. Typing searches from here.
    origin: usize,
    /// Matches of the active buffer for the current query, as char ranges.
    pub matches: Vec<Range<usize>>,
    /// Why the query does not compile, when it is an invalid regex.
    pub error: Option<String>,
    /// What `matches` was computed for: buffer index, text version, query and regex mode.
    key: Option<(usize, u64, String, bool)>,
}

/// The go-to-line prompt: the text typed so far, when the prompt is open.
pub type GotoPrompt = Option<String>;

/// Parses `line` or `line:col` (both counted from 1). The column defaults to 1.
pub fn parse_goto(text: &str) -> Option<(usize, usize)> {
    let text = text.trim();
    let (line, col) = match text.split_once(':') {
        Some((line, col)) => (line, Some(col)),
        None => (text, None),
    };
    let line: usize = line.trim().parse().ok()?;
    let col: usize = match col {
        Some(col) => col.trim().parse().ok()?,
        None => 1,
    };
    Some((line, col))
}

/// Index of the match that is current: the selected one when a match is selected, else the
/// first one at or after `caret`, wrapping to the first.
pub fn current_index(
    matches: &[Range<usize>],
    selection: Option<&Range<usize>>,
    caret: usize,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    if let Some(i) = selection.and_then(|sel| matches.iter().position(|m| m == sel)) {
        return Some(i);
    }
    Some(matches.iter().position(|m| m.start >= caret).unwrap_or(0))
}

/// Char ranges of the selection and the caret char index for `buf`.
fn selection_and_caret(buf: &Buffer) -> (Option<Range<usize>>, usize, usize) {
    let cursor = buf.char_index(buf.cursor);
    match buf.selection() {
        Some((a, b)) => (
            Some(buf.char_index(a)..buf.char_index(b)),
            buf.char_index(a),
            buf.char_index(b),
        ),
        None => (None, cursor, cursor),
    }
}

impl FindState {
    /// The bar rows the find state needs, not counting the go-to prompt.
    fn rows(&self) -> u16 {
        match (self.open, self.replace_mode) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        }
    }
}

impl EditorPane {
    /// Rows the bar takes at the top of the editor: find, replace, and the go-to prompt.
    pub(crate) fn bar_rows(&self) -> u16 {
        self.find.rows() + u16::from(self.goto.is_some()) + u16::from(self.rename.is_some())
    }

    /// Recomputes the matches when the query, regex mode, buffer or buffer version changed.
    pub(crate) fn refresh_matches(&mut self) {
        let Some(buf) = self.buffers.get(self.active) else {
            self.find.matches.clear();
            self.find.error = None;
            self.find.key = None;
            return;
        };
        let key = (
            self.active,
            buf.version(),
            self.find.query.clone(),
            self.find.regex,
        );
        if self.find.key.as_ref() == Some(&key) {
            return;
        }
        let (matches, error) = match Matcher::new(&self.find.query, self.find.regex) {
            Ok(Some(matcher)) => {
                let text = buf.rope.to_string();
                let bytes = matcher.find(&text);
                (to_char_ranges(bytes, |b| buf.rope.byte_to_char(b)), None)
            }
            Ok(None) => (Vec::new(), None),
            Err(message) => (Vec::new(), Some(message)),
        };
        self.find.matches = matches;
        self.find.error = error;
        self.find.key = Some(key);
    }

    /// Opens the find bar (or the replace row too). The selected text, when it is one line,
    /// becomes the query, as in most editors.
    pub(crate) fn open_find(&mut self, replace: bool, prefill: Option<String>) {
        if self.buffers.is_empty() {
            return;
        }
        let selected = self
            .active_buffer()
            .and_then(Buffer::selected_text)
            .filter(|t| !t.contains('\n'));
        let (_, caret, _) = self
            .active_buffer()
            .map(selection_and_caret)
            .unwrap_or((None, 0, 0));
        self.with_buf(|buffer| {
            buffer.clear_extra_cursors();
        });
        self.find.open = true;
        self.find.replace_mode |= replace;
        self.find.field = Field::Find;
        self.find.origin = caret;
        if let Some(text) = prefill.or(selected) {
            self.find.query = text;
        }
        self.find_from_origin();
    }

    /// Selects the first match at or after the origin of the search (wrapping), if any.
    fn find_from_origin(&mut self) {
        self.refresh_matches();
        let origin = self.find.origin;
        let target = self
            .find
            .matches
            .iter()
            .position(|m| m.start >= origin)
            .unwrap_or(0);
        self.select_match(target);
    }

    fn select_match(&mut self, index: usize) {
        let Some(range) = self.find.matches.get(index).cloned() else {
            return;
        };
        if let Some(buf) = self.buffers.get_mut(self.active) {
            buf.select_chars(range);
        }
    }

    /// Next (`forward`) or previous match from the caret, wrapping, and select it.
    pub(crate) fn find_step(&mut self, forward: bool) {
        self.refresh_matches();
        let Some(buf) = self.buffers.get(self.active) else {
            return;
        };
        let (selection, caret_start, caret_end) = selection_and_caret(buf);
        let len = self.find.matches.len();
        if len == 0 {
            return;
        }
        let target = if forward {
            let from = selection.as_ref().map_or(caret_end, |s| s.end);
            self.find
                .matches
                .iter()
                .position(|m| m.start >= from)
                .unwrap_or(0)
        } else {
            let from = selection.as_ref().map_or(caret_start, |s| s.start);
            self.find
                .matches
                .iter()
                .rposition(|m| m.start < from)
                .unwrap_or(len - 1)
        };
        self.select_match(target);
    }

    /// Index of the current match for the caret or selection.
    fn current_match(&self) -> Option<usize> {
        let buf = self.buffers.get(self.active)?;
        let (selection, caret, _) = selection_and_caret(buf);
        current_index(&self.find.matches, selection.as_ref(), caret)
    }

    /// Replaces the current match and moves on to the next one. One undo step.
    fn replace_current(&mut self) -> Result<bool, crate::buffer::EditRefused> {
        if self.active_read_only() {
            return Ok(false);
        }
        self.refresh_matches();
        let Some(index) = self.current_match() else {
            return Ok(false);
        };
        let Some(range) = self.find.matches.get(index).cloned() else {
            return Ok(false);
        };
        let Ok(Some(matcher)) = Matcher::new(&self.find.query, self.find.regex) else {
            return Ok(false);
        };
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return Ok(false);
        };
        let text = buf.rope.to_string();
        let replacements = matcher.replacements(&text, &self.find.replacement);
        if replacements.len() != self.find.matches.len() {
            return Ok(false);
        }
        let new = replacements[index].1.clone();
        let changed = buf.replace_char_ranges(&[(range, new)])?;
        if changed {
            self.find_step(true);
        }
        Ok(changed)
    }

    /// Replaces every match in one undo step. Returns how many were replaced.
    fn replace_all(&mut self) -> Result<usize, crate::buffer::EditRefused> {
        if self.active_read_only() {
            return Ok(0);
        }
        self.refresh_matches();
        let Ok(Some(matcher)) = Matcher::new(&self.find.query, self.find.regex) else {
            return Ok(0);
        };
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return Ok(0);
        };
        let text = buf.rope.to_string();
        let edits: Vec<(Range<usize>, String)> = matcher
            .replacements(&text, &self.find.replacement)
            .into_iter()
            .map(|(bytes, new)| {
                (
                    buf.rope.byte_to_char(bytes.start)..buf.rope.byte_to_char(bytes.end),
                    new,
                )
            })
            .collect();
        buf.replace_char_ranges(&edits)?;
        Ok(edits.len())
    }

    /// Changes the query or the replacement after a typed char or backspace.
    pub(crate) fn edit_field(&mut self, edit: impl FnOnce(&mut String)) {
        let field = self.find.field;
        match field {
            Field::Find => {
                edit(&mut self.find.query);
                self.find_from_origin();
            }
            Field::Replace => edit(&mut self.find.replacement),
        }
    }

    /// Keys while the find bar is open. Returns `None` for keys the bar does not use (cursor
    /// movement, Ctrl chords), which then go to the text as usual.
    pub(crate) fn find_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let shift = mods.contains(KeyModifiers::SHIFT);
        let handled = match key.code {
            KeyCode::Esc => {
                self.find.open = false;
                Handled::Yes
            }
            KeyCode::Char('r' | 'R') if alt => {
                self.find.regex = !self.find.regex;
                self.find_from_origin();
                Handled::Yes
            }
            KeyCode::Enter if ctrl && alt => {
                if self.find.replace_mode {
                    match self.replace_all() {
                        Ok(count) => ctx.notify(t!("replaced {count} occurrence(s)", count)),
                        Err(_) => {
                            ctx.notify(t!("file publication is finishing; try editing again"))
                        }
                    }
                }
                Handled::Yes
            }
            KeyCode::Enter
                if self.find.replace_mode && self.find.field == Field::Replace && !shift =>
            {
                if self.replace_current().is_err() {
                    ctx.notify(t!("file publication is finishing; try editing again"));
                }
                Handled::Yes
            }
            KeyCode::Enter => {
                self.find_step(!shift);
                Handled::Yes
            }
            KeyCode::F(3) => {
                self.find_step(!shift);
                Handled::Yes
            }
            KeyCode::Tab | KeyCode::BackTab => {
                if self.find.replace_mode {
                    self.find.field = match self.find.field {
                        Field::Find => Field::Replace,
                        Field::Replace => Field::Find,
                    };
                }
                Handled::Yes
            }
            KeyCode::Backspace => {
                self.edit_field(|s| {
                    s.pop();
                });
                Handled::Yes
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.edit_field(|s| s.push(c));
                Handled::Yes
            }
            _ if is_text_field_key(&key) => Handled::Yes,
            _ => return None,
        };
        Some(handled)
    }

    /// Keys while the go-to-line prompt is open. Returns `None` for unrelated chords.
    pub(crate) fn goto_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        let text = self.goto.as_mut()?;
        match key.code {
            KeyCode::Esc => self.goto = None,
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if c.is_ascii_digit() || c == ':' => text.push(c),
            KeyCode::Enter => {
                let line = text.clone();
                if line.trim().is_empty() {
                    return Some(Handled::Yes);
                }
                match parse_goto(&line) {
                    Some(_) => {
                        self.goto_position(&line);
                        self.goto = None;
                    }
                    None => ctx.notify(t!("not a line number: {line}", line)),
                }
            }
            _ if is_text_field_key(&key) => {}
            _ => return None,
        }
        Some(Handled::Yes)
    }

    /// Moves the cursor to `line[:col]` (counted from 1), clamped to the text. Clears any
    /// selection.
    pub(crate) fn goto_position(&mut self, text: &str) {
        let Some((line, col)) = parse_goto(text) else {
            return;
        };
        if let Some(buf) = self.buffers.get_mut(self.active) {
            let line = line.clamp(1, buf.line_count()) - 1;
            buf.move_to((line, col.saturating_sub(1)), false);
        }
    }

    /// The find-next and find-previous commands. With no query yet, opens the bar instead.
    pub(crate) fn find_command(&mut self, forward: bool) {
        if self.find.query.is_empty() {
            self.open_find(false, None);
        } else {
            self.find_step(forward);
        }
    }

    /// Draws the bar rows (find, replace, go-to prompt) into `area`.
    pub(crate) fn draw_bar(&self, area: Rect, screen: &mut Screen) {
        let caret = robotou_core::caret::on(Style::default());
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut lines: Vec<Line> = Vec::new();
        if self.find.open {
            let focused = |field: Field| self.find.field == field;
            let mut find_line = vec![
                TextSpan::styled(format!(" {} ", t!("Find:")), bold),
                TextSpan::raw(self.find.query.clone()),
            ];
            if focused(Field::Find) || !self.find.replace_mode {
                find_line.push(TextSpan::styled(" ", caret));
            }
            find_line.push(TextSpan::raw("   "));
            if let Some(error) = &self.find.error {
                find_line.push(TextSpan::styled(
                    error.clone(),
                    Style::default().fg(Color::Red),
                ));
            } else if !self.find.query.is_empty() {
                let total = self.find.matches.len();
                let shown = current_index(
                    &self.find.matches,
                    self.selection_range().as_ref(),
                    self.caret_char(),
                )
                .map_or(0, |i| i + 1);
                find_line.push(TextSpan::styled(format!("{shown}/{total}"), bold));
            }
            find_line.push(TextSpan::styled(
                format!(
                    "   {}",
                    if self.find.regex {
                        t!("regex on (Alt+R)   Enter next · Shift+Enter prev · Esc close")
                    } else {
                        t!("regex off (Alt+R)   Enter next · Shift+Enter prev · Esc close")
                    }
                ),
                dim,
            ));
            lines.push(Line::from(find_line));
            if self.find.replace_mode {
                let mut replace_line = vec![
                    TextSpan::styled(format!(" {} ", t!("Replace:")), bold),
                    TextSpan::raw(self.find.replacement.clone()),
                ];
                if focused(Field::Replace) {
                    replace_line.push(TextSpan::styled(" ", caret));
                }
                replace_line.push(TextSpan::styled(
                    format!(
                        "   {}",
                        t!("Tab switch · Enter replace · Ctrl+Alt+Enter replace all")
                    ),
                    dim,
                ));
                lines.push(Line::from(replace_line));
            }
        }
        if let Some(text) = &self.goto {
            lines.push(Line::from(vec![
                TextSpan::styled(format!(" {} ", t!("Go to line:")), bold),
                TextSpan::raw(text.clone()),
                TextSpan::styled(" ", caret),
                TextSpan::styled(
                    format!("   {}", t!("line or line:col · Enter go · Esc cancel")),
                    dim,
                ),
            ]));
        }
        if let Some(text) = &self.rename {
            lines.push(Line::from(vec![
                TextSpan::styled(format!(" {} ", t!("Rename to:")), bold),
                TextSpan::raw(text.clone()),
                TextSpan::styled(" ", caret),
                TextSpan::styled(format!("   {}", t!("Enter rename · Esc cancel")), dim),
            ]));
        }
        Paragraph::new(lines).render(area, screen);
    }

    /// Selected char range of the active buffer, if any.
    pub(crate) fn selection_range(&self) -> Option<Range<usize>> {
        self.active_buffer().and_then(|b| selection_and_caret(b).0)
    }

    /// Caret char index of the active buffer.
    pub(crate) fn caret_char(&self) -> usize {
        self.active_buffer().map_or(0, |b| selection_and_caret(b).1)
    }
}

/// Commands and keys of the editor's find, replace and go-to features, for [`EditorPane::run_command`].
pub(crate) fn run_find_command(
    pane: &mut EditorPane,
    id: &str,
    args: &[String],
    ctx: &mut Ctx,
) -> bool {
    match id {
        "editor.find" => {
            if args.is_empty() {
                pane.open_find(false, None);
            } else {
                pane.open_find(false, Some(args.join(" ")));
            }
        }
        "editor.replace" => pane.open_find(true, None),
        "editor.find_next" => pane.find_command(true),
        "editor.find_prev" => pane.find_command(false),
        "editor.goto_line" => match args.first() {
            Some(text) => {
                if parse_goto(text).is_some() {
                    pane.goto_position(text);
                } else {
                    ctx.notify(t!("not a line number: {line}", line = text));
                }
            }
            None => {
                if !pane.buffers.is_empty() {
                    pane.goto = Some(String::new());
                }
            }
        },
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_parses_line_and_column() {
        assert_eq!(parse_goto("12"), Some((12, 1)));
        assert_eq!(parse_goto("12:5"), Some((12, 5)));
        assert_eq!(parse_goto(" 3 : 2 "), Some((3, 2)));
        assert_eq!(parse_goto("x"), None);
        assert_eq!(parse_goto("1:x"), None);
        assert_eq!(parse_goto(""), None);
    }

    #[test]
    fn current_match_prefers_selection_then_next_after_caret() {
        let matches = vec![0..2, 5..7, 9..10];
        assert_eq!(current_index(&matches, Some(&(5..7)), 0), Some(1));
        assert_eq!(current_index(&matches, None, 3), Some(1));
        assert_eq!(current_index(&matches, None, 10), Some(0), "wraps");
        assert_eq!(current_index(&[], None, 0), None);
    }
}
