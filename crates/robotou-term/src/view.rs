//! Drawing: the vt100 screen cell by cell, and the one-line sub-tab strip.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::keys::map_color;
use crate::selection::Selection;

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
        for col in 0..area.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            // The right half of a wide character is drawn by the left half.
            if cell.is_wide_continuation() {
                continue;
            }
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
            if cursor == Some((row, col)) {
                modifiers ^= Modifier::REVERSED;
                modifiers |= robotou_core::caret::mark();
            }
            if selection.is_some_and(|s| s.contains(row, col)) {
                modifiers ^= Modifier::REVERSED;
            }
            let style = Style::default()
                .fg(map_color(cell.fgcolor()))
                .bg(map_color(cell.bgcolor()))
                .add_modifier(modifiers);
            let text = if cell.has_contents() {
                cell.contents()
            } else {
                " "
            };
            if let Some(target) = buf.cell_mut((area.x + col, area.y + row)) {
                target.set_symbol(text).set_style(style);
            }
        }
    }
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
                Style::default().fg(Color::Gray)
            };
            [Span::styled(label.clone(), style), Span::raw(" ")]
        })
        .collect();
    Paragraph::new(Line::from(spans)).render(area, buf);
}

/// A dim one-line message, used when there is no session to show.
pub fn draw_message(area: Rect, buf: &mut Buffer, text: &str) {
    let style = Style::default().fg(Color::DarkGray);
    Paragraph::new(Line::styled(text.to_string(), style)).render(area, buf);
}
