//! Drawing of the editor text: a dim line-number gutter, syntax colours, find matches, the
//! selection and the cursor as a reversed cell, and the welcome text shown with no file open.
//! Styles are layered in that order: syntax first, then match, then selection, then cursor.

use std::collections::HashMap;
use std::ops::Range;

use ratatui::buffer::Buffer as Screen;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph, Widget};
use robotou_core::cells;
use robotou_core::i18n::pad;
use robotou_core::theme::style_for_capture;
use robotou_core::{Diagnostic, Severity};
use robotou_git::{LineMark, MarkKind};

use crate::buffer::{char_width, Buffer, Pos, TAB_WIDTH};
use crate::complete::SignatureShown;
use crate::highlight::Span;
use crate::lsp::severity_rank;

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

/// Colour of a diagnostic: red for errors, yellow for warnings, blue for the rest.
fn severity_color(severity: Severity) -> Color {
    match severity {
        Severity::Error => Color::Red,
        Severity::Warning => Color::Yellow,
        Severity::Information | Severity::Hint => Color::Blue,
    }
}

/// Background of the lines an agent just changed.
const FLASH_BG: Color = Color::Rgb(70, 60, 20);
/// Background of the line where the debugged program is paused.
const STOPPED_BG: Color = Color::Rgb(30, 60, 40);

/// Decorations drawn beside and over the text: git marks, diagnostics of the file and the lines
/// highlighted after an agent change.
pub struct Decor<'a> {
    /// Git gutter marks.
    pub git: &'a [LineMark],
    /// Diagnostics of the file.
    pub diagnostics: &'a [Diagnostic],
    /// Zero-based lines to highlight (see [`crate::buffer::Buffer::flash_lines`]).
    pub flash: &'a [usize],
    /// Zero-based breakpoint lines, with whether the debugger found code there.
    pub breakpoints: &'a [(usize, bool)],
    /// The zero-based line where the debugged program is paused.
    pub stopped: Option<usize>,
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

/// The welcome page's clickable rows: (row, label, command).
pub const WELCOME_ACTIONS: [(u16, &str, &str); 3] = [
    (3, "Open local folder…", "workspace.open_local_prompt"),
    (4, "Connect to host…", "remote.open"),
    (5, "Manage sessions…", "workspace.pick"),
];

/// The keys after the actions on the welcome page: `(key, what it does)`.
const WELCOME_KEYS: [(&str, &str); 8] = [
    ("Alt+N", "search files, actions"),
    ("Alt+A", "all actions"),
    ("Right click", "pane menu"),
    ("Alt+PgUp/PgDn", "tabs"),
    ("Alt+4", "terminal"),
    ("top right", "show files, git, term, agent"),
    ("Alt+Q", "quit"),
    ("Alt+K", "All keys"),
];

/// The command of the welcome page's row `row`, when it is one to click.
pub fn welcome_action(row: u16) -> Option<&'static str> {
    WELCOME_ACTIONS
        .iter()
        .find(|(at, _, _)| *at == row)
        .map(|(_, _, command)| *command)
}

/// Key list shown when no file is open, after the clickable start actions; in the current
/// language.
pub fn welcome(area: Rect, screen: &mut Screen, workspace_key: &str) {
    use robotou_core::i18n::tr;
    use unicode_width::UnicodeWidthStr;
    let action = Style::default().fg(Color::Cyan);
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    // The mascot stands right of the actions, or below the keys of a narrow tall pane.
    let mascot = robotou_core::branding::CARROT_ART.len();
    let beside = width >= 29 && height >= mascot;
    let below = !beside && width >= 9 && height >= mascot + 16;
    let room = if beside { 32.min(width - 9) - 1 } else { width };
    let mut start = vec![
        Line::raw(cells::cut(tr("Welcome to robotou."), room)),
        Line::raw(""),
        Line::styled(
            cells::cut(tr("Start"), room),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ];
    start.extend(WELCOME_ACTIONS.iter().map(|(_, label, command)| {
        let label = tr(label);
        let mut text = format!("  {label}");
        if text.width() > room {
            text = cells::cut(label, room);
        }
        if *command == "workspace.pick" && !workspace_key.is_empty() {
            // Its key keeps the usual column, moves closer, or is left out as a whole.
            let used = text.width();
            let column = used.max(26);
            if column + workspace_key.width() <= room {
                text.push_str(&" ".repeat(column - used));
                text.push_str(workspace_key);
            } else if used + 2 + workspace_key.width() <= room {
                text.push_str("  ");
                text.push_str(workspace_key);
            }
        }
        Line::styled(text, action)
    }));
    start.push(Line::raw(""));

    let mut free = height.saturating_sub(start.len() + if below { mascot } else { 0 });
    let mut keys: Vec<(usize, Vec<String>)> = WELCOME_KEYS
        .iter()
        .enumerate()
        .filter_map(|(i, (key, what))| Some((i, welcome_key(tr(key), tr(what), width)?)))
        .collect();
    // When rows are short, the keys that need the fewest come first; the order shown stays.
    keys.sort_by_key(|(_, rows)| rows.len());
    keys.retain(|(_, rows)| {
        let fits = rows.len() <= free;
        if fits {
            free -= rows.len();
        }
        fits
    });
    keys.sort_by_key(|(i, _)| *i);
    start.extend(keys.into_iter().flat_map(|(_, rows)| rows).map(Line::raw));
    Paragraph::new(start).render(area, screen);
}

/// The rows of one key of the welcome page in `width` cells: on one row when it fits, else with
/// the description wrapped beside or below the key. `None` when it cannot be shown whole.
fn welcome_key(key: &str, what: &str, width: usize) -> Option<Vec<String>> {
    let column = if width >= 27 { 15 } else { 7 };
    let used = cells::width(key);
    if used < column {
        let gap = " ".repeat(column - used);
        let line = format!("{key}{gap}{what}");
        if cells::width(&line) <= width {
            return Some(vec![line]);
        }
        if let Some(rows) = wrap_words(what, width.saturating_sub(column)) {
            let indent = " ".repeat(column);
            return Some(
                rows.iter()
                    .enumerate()
                    .map(|(n, row)| match n {
                        0 => format!("{key}{gap}{row}"),
                        _ => format!("{indent}{row}"),
                    })
                    .collect(),
            );
        }
    } else {
        for gap in ["  ", " "] {
            let line = format!("{key}{gap}{what}");
            if cells::width(&line) <= width {
                return Some(vec![line]);
            }
        }
    }
    if used > width {
        return None;
    }
    let rows = wrap_words(what, width.saturating_sub(2))?;
    let mut out = vec![key.to_string()];
    out.extend(rows.iter().map(|row| format!("  {row}")));
    Some(out)
}

/// `text` in rows of at most `width` cells, broken at spaces and between wide characters but
/// never before closing punctuation. `None` when a word alone is wider than that.
fn wrap_words(text: &str, width: usize) -> Option<Vec<String>> {
    use unicode_width::UnicodeWidthChar;
    // Each word, with whether a space comes before it.
    let mut words: Vec<(bool, String)> = Vec::new();
    // Prefer breaking a list after its punctuation over splitting a short item.
    let keep_items = text.contains('、')
        && text
            .split_inclusive('、')
            .all(|item| cells::width(item) <= width);
    let (mut space, mut joins) = (false, false);
    for c in text.chars() {
        if c == ' ' {
            (space, joins) = (true, false);
            continue;
        }
        let cells = c.width().unwrap_or(0);
        let attached = cells == 0 || "，。、；：）,.;:)".contains(c) || (joins && cells == 1);
        match words.last_mut() {
            Some((_, word)) if keep_items && !space && !word.ends_with('、') => word.push(c),
            Some((_, word)) if attached && !space => word.push(c),
            _ => words.push((space, c.to_string())),
        }
        (space, joins) = (false, cells < 2);
    }
    let mut rows: Vec<String> = Vec::new();
    for (space, word) in words {
        let wide = cells::width(&word);
        if wide > width {
            return None;
        }
        match rows.last_mut() {
            Some(row) if cells::width(row) + usize::from(space) + wide <= width => {
                if space {
                    row.push(' ');
                }
                row.push_str(&word);
            }
            _ => rows.push(word),
        }
    }
    Some(rows)
}

/// A diagnostic range in text positions, with its severity.
type Problem = (Pos, Pos, Severity);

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
    selections: Vec<(Pos, Pos)>,
    main_cursor: Pos,
    cursors: Vec<Pos>,
    focused: bool,
    spans: &'a [Span],
    marks: Marks<'a>,
    problems: &'a [Problem],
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
    /// The most serious diagnostic covering `at`. A zero-width diagnostic covers its start.
    fn problem_at(&self, at: Pos) -> Option<Severity> {
        self.problems
            .iter()
            .filter(|(start, end, _)| *start <= at && (at < *end || at == *start))
            .map(|(_, _, severity)| *severity)
            .max_by_key(|severity| severity_rank(*severity))
    }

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
        if let Some(severity) = self.problem_at(at) {
            style = style
                .add_modifier(Modifier::UNDERLINED)
                .underline_color(severity_color(severity));
        }
        match self.mark_at(char_index) {
            Some(i) if self.marks.current == Some(i) => {
                style = style.bg(Color::LightMagenta).fg(Color::Black);
            }
            Some(_) => {
                style = style.bg(Color::Yellow).fg(Color::Black);
            }
            None if self
                .selections
                .iter()
                .any(|(start, end)| *start <= at && at < *end) =>
            {
                style = style.bg(Color::Blue).fg(Color::White);
            }
            None => {}
        }
        if self.focused && at == self.main_cursor {
            style = robotou_core::caret::on(style);
        } else if self.focused && self.cursors.contains(&at) {
            style = style.add_modifier(Modifier::REVERSED);
        }
        screen.set_stringn(x, y, sym, w, style);
    }
}

/// Draws the visible lines of `text` into `area`. The caller has already scrolled `text` and
/// refreshed its highlights. Diagnostics are underlined; a line with a diagnostic and no git
/// mark shows a dot in the gutter. Debugging marks come first in the mark column: `▶` on the
/// paused line (which is also tinted), a red `●` on a breakpoint (`○` while the debugger has
/// not found code there).
pub fn draw(
    area: Rect,
    screen: &mut Screen,
    text: &Buffer,
    spans: &[Span],
    marks: Marks<'_>,
    decor: Decor<'_>,
    focused: bool,
) {
    let gutter = gutter_width(text.line_count());
    let number_width = gutter as usize - 2;
    let git = marks_by_line(decor.git);
    let problems: Vec<Problem> = decor
        .diagnostics
        .iter()
        .map(|d| {
            let to_pos = |p: robotou_core::LspPos| (p.line as usize, p.col as usize);
            (to_pos(d.range.start), to_pos(d.range.end), d.severity)
        })
        .collect();
    let mut problem_lines: HashMap<usize, Severity> = HashMap::new();
    for (start, _, severity) in &problems {
        problem_lines
            .entry(start.0)
            .and_modify(|kept| {
                if severity_rank(*severity) > severity_rank(*kept) {
                    *kept = *severity;
                }
            })
            .or_insert(*severity);
    }
    let mut selections = Vec::new();
    if let Some(selection) = text.selection() {
        selections.push(selection);
    }
    selections.extend(text.extra_cursors.iter().filter_map(|cursor| {
        let anchor = cursor.anchor?;
        (anchor != cursor.cursor).then_some(if anchor < cursor.cursor {
            (anchor, cursor.cursor)
        } else {
            (cursor.cursor, anchor)
        })
    }));
    let mut cursors = Vec::with_capacity(text.cursor_count());
    cursors.push(text.cursor);
    cursors.extend(text.extra_cursors.iter().map(|cursor| cursor.cursor));
    let body = Body {
        x: area.x + gutter,
        width: area.width.saturating_sub(gutter) as usize,
        left: text.scroll.1,
        selections,
        main_cursor: text.cursor,
        cursors,
        focused,
        spans,
        marks,
        problems: &problems,
    };
    let dim = Style::default().fg(Color::DarkGray);
    for row in 0..area.height as usize {
        let line = text.scroll.0 + row;
        if line >= text.line_count() {
            break;
        }
        let y = area.y + row as u16;
        let breakpoint = decor.breakpoints.iter().find(|(l, _)| *l == line);
        if decor.stopped == Some(line) {
            let style = Style::default().fg(Color::Yellow);
            screen.set_stringn(area.x, y, "▶", 1, style);
        } else if let Some((_, verified)) = breakpoint {
            let glyph = if *verified { "●" } else { "○" };
            screen.set_stringn(area.x, y, glyph, 1, Style::default().fg(Color::Red));
        } else if let Some(kind) = git.get(&line) {
            let (glyph, style) = mark_glyph(*kind);
            screen.set_stringn(area.x, y, glyph, 1, style);
        } else if let Some(severity) = problem_lines.get(&line) {
            let style = Style::default().fg(severity_color(*severity));
            screen.set_stringn(area.x, y, "●", 1, style);
        }
        let number = format!("{:>number_width$} ", line + 1);
        screen.set_stringn(area.x + 1, y, &number, gutter as usize - 1, dim);

        let tint = if decor.flash.contains(&line) {
            Some(FLASH_BG)
        } else if decor.stopped == Some(line) {
            Some(STOPPED_BG)
        } else {
            None
        };
        if let Some(bg) = tint {
            for x in area.x..area.x + area.width {
                if let Some(cell) = screen.cell_mut((x, y)) {
                    cell.set_bg(bg);
                }
            }
        }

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
        let end = (line, text.line_len(line));
        let selected = body
            .selections
            .iter()
            .any(|(start, finish)| *start <= end && end < *finish);
        if selected || body.cursors.contains(&end) {
            body.put(screen, y, x, 1, " ", end, first_char + end.1, byte);
        }
    }
}

/// Hover popup: at most 60 by 15 cells, next to `anchor` (the cursor cell), below it when that
/// fits and above it otherwise. `scroll` is the first visible wrapped line; PgUp and PgDn move it.
#[allow(clippy::too_many_arguments)]
pub fn hover_popup(
    area: Rect,
    screen: &mut Screen,
    anchor: (u16, u16),
    text: &str,
    scroll: &mut usize,
    focused: bool,
    content_id: u64,
    scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
) {
    const WIDTH: u16 = 60;
    const ROWS: u16 = 15;
    let width = WIDTH.min(area.width);
    if width < 6 || area.height < 4 {
        return;
    }
    let mut lines = wrap_text(text, usize::from(width - 2));
    let height = (lines.len() as u16 + 2).clamp(3, ROWS).min(area.height);
    let visible = usize::from(height - 2);
    let ax = anchor.0.clamp(area.x, area.right() - 1);
    let ay = anchor.1.clamp(area.y, area.bottom() - 1);
    let below = ay + 1;
    let y = if below + height <= area.bottom() {
        below
    } else if ay >= area.y + height {
        ay - height
    } else {
        area.bottom() - height
    };
    let x = ax.min(area.right() - width);
    let rect = Rect::new(x, y, width, height);
    Clear.render(rect, screen);
    let block = robotou_core::theme::window_block().title(" documentation ");
    let inner = block.inner(rect);
    block.render(rect, screen);
    let content = robotou_core::scrollbar::content_area(inner, lines.len() > visible);
    if content.width != inner.width {
        lines = wrap_text(text, usize::from(content.width));
    }
    *scroll = (*scroll).min(lines.len().saturating_sub(visible));
    let position = robotou_core::ScrollPosition::new(lines.len(), visible, *scroll);
    let rows: Vec<Line> = lines
        .iter()
        .skip(*scroll)
        .take(visible)
        .map(|line| Line::raw(line.clone()))
        .collect();
    Paragraph::new(rows).render(content, screen);
    if let Some(region) = robotou_core::scrollbar::draw(
        inner,
        position,
        robotou_core::ScrollbarPart::Hover,
        content_id,
        focused,
        screen,
    ) {
        scrollbars.push(region);
    }
}

/// A list popup (completion, code actions) next to `anchor`, a cell: below its row when the list
/// fits there, else above. `rows` are the visible rows; `selected` is the highlighted one.
#[allow(clippy::too_many_arguments)]
pub fn list_popup(
    area: Rect,
    screen: &mut Screen,
    anchor: (u16, u16),
    title: &str,
    rows: &[String],
    total: usize,
    top: usize,
    selected: Option<usize>,
    part: robotou_core::ScrollbarPart,
    focused: bool,
    content_id: u64,
    scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
) {
    if rows.is_empty() || area.width < 8 || area.height < 3 {
        return;
    }
    let widest = rows.iter().map(|row| cells::width(row)).max().unwrap_or(0);
    let wanted = widest.max(cells::width(title)) + 4;
    let width = (wanted as u16).min(area.width);
    let height = ((total.min(crate::complete::MAX_ROWS)) as u16 + 2).min(area.height);
    let ax = anchor.0.clamp(area.x, area.right() - 1);
    let ay = anchor.1.clamp(area.y, area.bottom() - 1);
    let y = if ay + 1 + height <= area.bottom() {
        ay + 1
    } else if ay >= area.y + height {
        ay - height
    } else {
        area.bottom() - height
    };
    let x = ax.min(area.right() - width);
    let rect = Rect::new(x, y, width, height);
    Clear.render(rect, screen);
    let block = robotou_core::theme::window_block().title(format!(" {title} "));
    let inner = block.inner(rect);
    block.render(rect, screen);
    let visible = inner.height as usize;
    let position = robotou_core::ScrollPosition::new(total, visible, top);
    let content = robotou_core::scrollbar::content_area(inner, total > visible);
    let fitted = content.width as usize;
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .take(visible)
        .map(|(offset, row)| {
            let index = top + offset;
            let text: String = row.chars().take(cells::char_at(row, fitted)).collect();
            let text = pad(&text, fitted);
            if selected == Some(index) {
                Line::from(ratatui::text::Span::styled(
                    text,
                    Style::default().add_modifier(Modifier::REVERSED),
                ))
            } else {
                Line::raw(text)
            }
        })
        .collect();
    Paragraph::new(lines).render(content, screen);
    if let Some(region) =
        robotou_core::scrollbar::draw(inner, position, part, content_id, focused, screen)
    {
        scrollbars.push(region);
    }
}

/// Signature popup: three rows above `anchor` (the cursor cell), so that its bottom border sits on
/// the row above the cursor line; below the cursor when there is no room above. The active
/// parameter is bold.
pub fn signature_popup(
    area: Rect,
    screen: &mut Screen,
    anchor: (u16, u16),
    shown: &SignatureShown,
) {
    if area.width < 8 || area.height < 3 {
        return;
    }
    let width = ((cells::width(&shown.label) + 2) as u16).min(area.width);
    let height = 3;
    let ax = anchor.0.clamp(area.x, area.right() - 1);
    let ay = anchor.1.clamp(area.y, area.bottom() - 1);
    let y = if ay >= area.y + height {
        ay - height
    } else {
        (ay + 1).min(area.bottom() - height)
    };
    let x = ax.min(area.right() - width);
    let rect = Rect::new(x, y, width, height);
    Clear.render(rect, screen);
    let block = robotou_core::theme::window_block();
    let inner = block.inner(rect);
    block.render(rect, screen);
    let chars: Vec<char> = shown.label.chars().take(inner.width as usize).collect();
    let (start, end) = match &shown.active {
        Some(range) => (range.start.min(chars.len()), range.end.min(chars.len())),
        None => (chars.len(), chars.len()),
    };
    let plain = |text: &[char]| text.iter().collect::<String>();
    let line = Line::from(vec![
        ratatui::text::Span::raw(plain(&chars[..start])),
        ratatui::text::Span::styled(
            plain(&chars[start..end]),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        ratatui::text::Span::raw(plain(&chars[end..])),
    ]);
    Paragraph::new(line).render(inner, screen);
}

/// Splits text into lines of at most `width` cells, keeping the existing line breaks.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.lines() {
        let chars: Vec<char> = line.chars().collect();
        for row in cells::rows(line, width) {
            out.push(chars[row].iter().collect());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_shortcuts_wrap_without_losing_words_or_wide_characters() {
        assert_eq!(
            wrap_words("显示文件、git、终端、智能体", 14).unwrap(),
            ["显示文件、", "git、终端、", "智能体"]
        );
        for (key, caption) in [
            ("Alt+N", "搜索文件和操作"),
            ("top right", "show files, git, term, agent"),
            ("Alt+PgUp/PgDn", "标签页"),
        ] {
            for width in 14..=47 {
                let rows = welcome_key(key, caption, width).unwrap();
                assert!(rows.iter().all(|line| cells::width(line) <= width));
                assert_eq!(
                    rows.concat().replace(' ', ""),
                    format!("{key}{caption}").replace(' ', "")
                );
            }
        }
    }

    /// A popup with Chinese text is as wide as the text is drawn, its right border in one column.
    #[test]
    fn all_cursors_are_drawn_on_wide_tabs_and_empty_lines() {
        let mut text = Buffer::from_text(None, "日\tx\n\n");
        assert!(text.toggle_extra_cursor((0, 1)));
        assert!(text.toggle_extra_cursor((1, 0)));
        let area = Rect::new(0, 0, 20, 4);
        let mut screen = Screen::empty(area);
        draw(
            area,
            &mut screen,
            &text,
            &[],
            Marks {
                matches: &[],
                current: None,
            },
            Decor {
                git: &[],
                diagnostics: &[],
                flash: &[],
                breakpoints: &[],
                stopped: None,
            },
            true,
        );
        let gutter = gutter_width(text.line_count());
        let main = &screen[(gutter, 0)];
        assert!(main.modifier.contains(robotou_core::caret::mark()));
        let tab = &screen[(gutter + 2, 0)];
        assert!(tab.modifier.contains(Modifier::REVERSED));
        assert!(!tab.modifier.contains(robotou_core::caret::mark()));
        assert!(screen[(gutter, 1)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_selection_paints_an_empty_intermediate_line() {
        let mut text = Buffer::from_text(None, "a\n\nb");
        text.move_to((0, 0), false);
        text.move_to((2, 1), true);
        let area = Rect::new(0, 0, 12, 3);
        let mut screen = Screen::empty(area);
        draw(
            area,
            &mut screen,
            &text,
            &[],
            Marks {
                matches: &[],
                current: None,
            },
            Decor {
                git: &[],
                diagnostics: &[],
                flash: &[],
                breakpoints: &[],
                stopped: None,
            },
            true,
        );
        let gutter = gutter_width(text.line_count());
        assert_eq!(screen[(gutter, 1)].bg, Color::Blue);
    }

    #[test]
    fn popups_fit_wide_characters() {
        let area = Rect::new(0, 0, 40, 10);
        let mut screen = Screen::empty(area);
        let rows = ["重命名变量".to_string(), "plain".to_string()];
        list_popup(
            area,
            &mut screen,
            (0, 0),
            "操作",
            &rows,
            rows.len(),
            0,
            Some(0),
            robotou_core::ScrollbarPart::Completion,
            true,
            1,
            &mut Vec::new(),
        );
        // The widest row (10 cells) and 4.
        for y in 2..4 {
            assert_eq!(screen[(13, y)].symbol(), "│", "row {y}");
        }
        assert_eq!(wrap_text("中文字 ab", 4), ["中文", "字 a", "b"]);
    }
}
