//! Drawing of the editor text: a dim line-number gutter, syntax colours, find matches, the
//! selection and the cursor as a reversed cell, and the welcome text shown with no file open.
//! Styles are layered in that order: syntax first, then match, then selection, then cursor.

use std::collections::HashMap;
use std::ops::Range;

use ratatui::buffer::Buffer as Screen;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::theme::style_for_capture;
use robotou_git::{LineMark, MarkKind};

use crate::buffer::{char_width, Buffer, Pos, TAB_WIDTH};
use crate::highlight::Span;

/// Columns used by the gutter for a file of `lines` lines: one column for git marks, then the
/// line numbers and a gap.
pub fn gutter_width(lines: usize) -> u16 {
    (lines.max(1).to_string().len() + 2) as u16
}

/// The glyph and colour of a git gutter mark.
fn mark_glyph(kind: MarkKind) -> (&'static str, Style) {
    match kind {
        MarkKind::Added => ("▎", Style::default().fg(Color::Green)),
        MarkKind::Modified => ("▎", Style::default().fg(Color::Blue)),
        MarkKind::Deleted => ("▁", Style::default().fg(Color::Red)),
    }
}

/// The mark to draw for each line: added and modified win over deleted.
fn marks_by_line(marks: &[LineMark]) -> HashMap<usize, MarkKind> {
    let mut by_line = HashMap::new();
    for mark in marks {
        by_line
            .entry(mark.line)
            .and_modify(|kind: &mut MarkKind| {
                if *kind == MarkKind::Deleted {
                    *kind = mark.kind;
                }
            })
            .or_insert(mark.kind);
    }
    by_line
}

/// Key list shown when no file is open.
pub fn welcome(area: Rect, screen: &mut Screen) {
    let lines = [
        "Welcome to robotou.",
        "",
        "Esc            menu",
        "Esc /          commands",
        "Ctrl+Shift+A   palette",
        "Alt+PgUp/PgDn  tabs",
        "Ctrl+Q         quit",
    ]
    .iter()
    .map(|s| Line::raw(*s))
    .collect::<Vec<_>>();
    Paragraph::new(lines).render(area, screen);
}

/// Find matches to mark. Ranges are char indices, sorted and non-overlapping.
pub struct Marks<'a> {
    pub matches: &'a [Range<usize>],
    /// Index into `matches` of the match that is current.
    pub current: Option<usize>,
}

/// Where the text of one file goes on screen and what is highlighted.
struct Body<'a> {
    x: u16,
    width: usize,
    left: usize,
    selection: Option<(Pos, Pos)>,
    cursor: Pos,
    focused: bool,
    spans: &'a [Span],
    marks: Marks<'a>,
}

/// The style of the syntax span covering byte `byte`, if any. Spans are sorted by start.
fn syntax_style(spans: &[Span], byte: usize) -> Style {
    let next = spans.partition_point(|(range, _)| range.start <= byte);
    match next.checked_sub(1).map(|i| &spans[i]) {
        Some((range, capture)) if byte < range.end => style_for_capture(capture),
        _ => Style::default(),
    }
}

impl Body<'_> {
    /// Index of the find match covering char `index`, if any.
    fn mark_at(&self, index: usize) -> Option<usize> {
        let matches = self.marks.matches;
        let next = matches.partition_point(|m| m.start <= index);
        match next.checked_sub(1) {
            Some(i) if index < matches[i].end => Some(i),
            _ => None,
        }
    }

    /// Draws `sym` starting at display cell `start` of row `y`, if it lies inside the view.
    /// `at` is the position, `char_index` the char in the rope and `byte` its byte offset.
    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        screen: &mut Screen,
        y: u16,
        start: usize,
        w: usize,
        sym: &str,
        at: Pos,
        char_index: usize,
        byte: usize,
    ) {
        if start < self.left || start + w > self.left + self.width {
            return;
        }
        let x = self.x + (start - self.left) as u16;
        let mut style = syntax_style(self.spans, byte);
        match self.mark_at(char_index) {
            Some(i) if self.marks.current == Some(i) => {
                style = style.bg(Color::LightMagenta).fg(Color::Black);
            }
            Some(_) => {
                style = style.bg(Color::Yellow).fg(Color::Black);
            }
            None if self.selection.is_some_and(|(a, b)| a <= at && at < b) => {
                style = style.bg(Color::Blue).fg(Color::White);
            }
            None => {}
        }
        if self.focused && at == self.cursor {
            style = style.add_modifier(Modifier::REVERSED);
        }
        screen.set_stringn(x, y, sym, w, style);
    }
}

/// Draws the visible lines of `text` into `area`. The caller has already scrolled `text` and
/// refreshed its highlights. `git` holds the gutter marks of the file.
pub fn draw(
    area: Rect,
    screen: &mut Screen,
    text: &Buffer,
    spans: &[Span],
    marks: Marks<'_>,
    git: &[LineMark],
    focused: bool,
) {
    let gutter = gutter_width(text.line_count());
    let number_width = gutter as usize - 2;
    let git = marks_by_line(git);
    let body = Body {
        x: area.x + gutter,
        width: area.width.saturating_sub(gutter) as usize,
        left: text.scroll.1,
        selection: text.selection(),
        cursor: text.cursor,
        focused,
        spans,
        marks,
    };
    let dim = Style::default().fg(Color::DarkGray);
    for row in 0..area.height as usize {
        let line = text.scroll.0 + row;
        if line >= text.line_count() {
            break;
        }
        let y = area.y + row as u16;
        if let Some(kind) = git.get(&line) {
            let (glyph, style) = mark_glyph(*kind);
            screen.set_stringn(area.x, y, glyph, 1, style);
        }
        let number = format!("{:>number_width$} ", line + 1);
        screen.set_stringn(area.x + 1, y, &number, gutter as usize - 1, dim);

        let first_char = text.rope.line_to_char(line);
        let mut byte = text.rope.line_to_byte(line);
        let mut x = 0usize;
        for (col, c) in text.line_chars(line).enumerate() {
            let w = char_width(c);
            let sym = if c == '\t' {
                " ".repeat(TAB_WIDTH)
            } else {
                c.to_string()
            };
            body.put(screen, y, x, w, &sym, (line, col), first_char + col, byte);
            byte += c.len_utf8();
            x += w;
        }
        if text.cursor.0 == line && text.cursor.1 == text.line_len(line) {
            body.put(
                screen,
                y,
                x,
                1,
                " ",
                (line, text.cursor.1),
                first_char + text.cursor.1,
                byte,
            );
        }
    }
}
