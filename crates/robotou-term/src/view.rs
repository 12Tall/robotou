//! Drawing: the vt100 screen cell by cell, and the one-line sub-tab strip.

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::keys::map_color;
use crate::selection::Selection;

fn is_cluster_extension(c: char) -> bool {
    c == '\u{200d}'
        || matches!(c, '\u{fe00}'..='\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}')
        || char_width(c) == 0
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c, '\u{1f1e6}'..='\u{1f1ff}')
}

pub(crate) fn clusters(text: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
    starts.push(text.len());
    let mut out = Vec::new();
    let mut at = 0;
    while at + 1 < starts.len() {
        let start = starts[at];
        let first = text[start..].chars().next().expect("character boundary");
        at += 1;
        if is_regional_indicator(first) && at + 1 < starts.len() {
            let next = text[starts[at]..]
                .chars()
                .next()
                .expect("character boundary");
            at += usize::from(is_regional_indicator(next));
        }
        let mut join_next = false;
        while at + 1 < starts.len() {
            let c = text[starts[at]..]
                .chars()
                .next()
                .expect("character boundary");
            if join_next {
                join_next = false;
                at += 1;
                continue;
            }
            if c == '\u{200d}' {
                join_next = true;
                at += 1;
                continue;
            }
            if is_cluster_extension(c) {
                at += 1;
                continue;
            }
            break;
        }
        out.push(&text[start..starts[at]]);
    }
    out
}

/// The complete leading clusters that fit without wrapping or splitting a wide symbol.
pub(crate) fn ghost_slice(text: &str, available: u16) -> String {
    let mut remaining = usize::from(available);
    let mut out = String::new();
    for cluster in clusters(text) {
        let width = robotou_core::cells::width(cluster);
        if width == 0 || width > remaining {
            break;
        }
        out.push_str(cluster);
        remaining -= width;
    }
    out
}

/// Draws an already validated, one-row history suffix at the cursor.
pub(crate) fn draw_ghost(area: Rect, buf: &mut Buffer, cursor: (u16, u16), shown: &str) {
    if cursor.0 >= area.height || cursor.1 >= area.width {
        return;
    }
    let shown = ghost_slice(shown, area.width - cursor.1);
    let style = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::DIM);
    let mut col = cursor.1;
    for cluster in clusters(&shown) {
        let width = robotou_core::cells::width(cluster) as u16;
        let Some(lead) = buf.cell_mut((area.x + col, area.y + cursor.0)) else {
            break;
        };
        // The cursor cell keeps the caret, and is not dimmed: the app puts the real cursor there.
        let cursor_style = (col == cursor.1).then(|| {
            style
                .remove_modifier(Modifier::DIM)
                .add_modifier(robotou_core::caret::mark() | Modifier::REVERSED)
        });
        lead.reset();
        lead.set_symbol(cluster)
            .set_style(cursor_style.unwrap_or(style))
            .set_diff_option(CellDiffOption::None);
        for tail in 1..width {
            if let Some(cell) = buf.cell_mut((area.x + col + tail, area.y + cursor.0)) {
                cell.reset();
                cell.set_diff_option(CellDiffOption::Skip);
            }
        }
        col += width;
    }
}

/// Draws the visible part of `screen` into `area`. When `focused` and the program has not hidden
/// the cursor, the cursor cell is drawn reversed. The cursor is not shown while scrolled back.
/// Selected cells are drawn reversed too.
pub fn draw_screen(
    area: Rect,
    buf: &mut Buffer,
    screen: &vt100::Screen,
    focused: bool,
    selection: Option<&Selection>,
) {
    let cursor = (focused && !screen.hide_cursor() && screen.scrollback() == 0)
        .then(|| screen.cursor_position());
    for row in 0..area.height {
        let mut col = 0;
        while col < area.width {
            let Some(cell) = screen.cell(row, col) else {
                col += 1;
                continue;
            };
            // An orphaned continuation is safer as a blank than as a skipped cell: there is no
            // wide lead in this buffer row to cover it.
            if cell.is_wide_continuation() {
                if let Some(target) = buf.cell_mut((area.x + col, area.y + row)) {
                    target.reset();
                }
                col += 1;
                continue;
            }

            let wide = cell.is_wide() && col + 1 < area.width;
            let selected = selection
                .is_some_and(|s| s.contains(row, col) || (wide && s.contains(row, col + 1)));
            let at_cursor =
                cursor.is_some_and(|at| at == (row, col) || (wide && at == (row, col + 1)));
            let mut modifiers = Modifier::empty();
            if cell.bold() {
                modifiers |= Modifier::BOLD;
            }
            if cell.italic() {
                modifiers |= Modifier::ITALIC;
            }
            if cell.underline() {
                modifiers |= Modifier::UNDERLINED;
            }
            if cell.inverse() {
                modifiers |= Modifier::REVERSED;
            }
            if at_cursor {
                modifiers ^= Modifier::REVERSED;
                modifiers |= robotou_core::caret::mark();
            }
            if selected {
                modifiers ^= Modifier::REVERSED;
            }
            let style = Style::default()
                .fg(map_color(cell.fgcolor()))
                .bg(map_color(cell.bgcolor()))
                .add_modifier(modifiers);
            let contents = if cell.has_contents() {
                cell.contents()
            } else {
                " "
            };
            let position = (area.x + col, area.y + row);

            if cell.is_wide() {
                let text = wide.then(|| two_column_symbol(contents)).flatten();
                if let Some(target) = buf.cell_mut(position) {
                    target.reset();
                    target
                        .set_symbol(text.as_deref().unwrap_or(" "))
                        .set_style(style)
                        .set_diff_option(CellDiffOption::None);
                }
                if col + 1 < area.width {
                    if let Some(target) = buf.cell_mut((area.x + col + 1, area.y + row)) {
                        target.reset();
                        if text.is_some() {
                            target.set_diff_option(CellDiffOption::Skip);
                        }
                    }
                    col += 2;
                } else {
                    col += 1;
                }
                continue;
            }

            let text = one_column_symbol(contents);
            if let Some(target) = buf.cell_mut(position) {
                target.reset();
                target
                    .set_symbol(&text)
                    .set_style(style)
                    .set_diff_option(CellDiffOption::None);
            }
            col += 1;
        }
    }
}

/// A safe symbol for one vt100 cell. Ratatui measures the whole symbol as a grapheme, while vt100
/// decides cell width from individual characters, so remove zero-width decorations when those two
/// views disagree.
pub(crate) fn one_column_symbol(text: &str) -> String {
    if !text.chars().any(char::is_control) && robotou_core::cells::width(text) == 1 {
        return text.to_string();
    }
    let stripped: String = text
        .chars()
        .filter(|c| !c.is_control() && char_width(*c) > 0)
        .collect();
    if robotou_core::cells::width(&stripped) == 1 {
        return stripped;
    }
    text.chars()
        .find(|c| !c.is_control() && char_width(*c) == 1)
        .map(String::from)
        .unwrap_or_else(|| " ".to_string())
}

/// A safe symbol for a wide vt100 lead cell.
fn two_column_symbol(text: &str) -> Option<String> {
    if !text.chars().any(char::is_control) && robotou_core::cells::width(text) == 2 {
        return Some(text.to_string());
    }
    text.chars()
        .find(|c| !c.is_control() && char_width(*c) == 2)
        .map(String::from)
}

fn char_width(c: char) -> usize {
    let mut encoded = [0; 4];
    robotou_core::cells::width(c.encode_utf8(&mut encoded))
}

/// Draws the sub-tab strip. Each entry is its label and whether it is the active one.
pub fn draw_strip(area: Rect, buf: &mut Buffer, tabs: &[(String, bool)]) {
    let spans: Vec<Span> = tabs
        .iter()
        .flat_map(|(label, active)| {
            let style = if *active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray).bg(Color::Rgb(32, 43, 58))
            };
            [
                Span::styled(label.clone(), style),
                Span::styled(" ", Style::default().bg(Color::Rgb(12, 19, 28))),
            ]
        })
        .collect();
    Paragraph::new(Line::from(spans)).render(area, buf);
}

/// A dim one-line message, used when there is no session to show.
pub fn draw_message(area: Rect, buf: &mut Buffer, text: &str) {
    let style = Style::default().fg(Color::DarkGray);
    Paragraph::new(Line::styled(text.to_string(), style)).render(area, buf);
}
