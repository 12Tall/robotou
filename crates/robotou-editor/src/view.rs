//! Drawing of the editor: a dim line-number gutter, the text with tabs as spaces, the selection
//! and the cursor as a reversed cell, and the welcome text shown with no file open.

use ratatui::buffer::Buffer as Screen;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};

use crate::buffer::{char_width, Buffer, Pos, TAB_WIDTH};

/// Columns used by the line-number gutter for a file of `lines` lines, including the gap.
pub fn gutter_width(lines: usize) -> u16 {
    (lines.max(1).to_string().len() + 1) as u16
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

/// Where the text of one file goes on screen and what is highlighted.
struct Body {
    x: u16,
    width: usize,
    left: usize,
    selection: Option<(Pos, Pos)>,
    cursor: Pos,
    focused: bool,
}

impl Body {
    /// Draws `sym` starting at display cell `start` of row `y`, if it lies inside the view.
    fn put(&self, screen: &mut Screen, y: u16, start: usize, w: usize, sym: &str, at: Pos) {
        if start < self.left || start + w > self.left + self.width {
            return;
        }
        let x = self.x + (start - self.left) as u16;
        let mut style = Style::default();
        if self.selection.is_some_and(|(a, b)| a <= at && at < b) {
            style = style.bg(Color::Blue).fg(Color::White);
        }
        if self.focused && at == self.cursor {
            style = style.add_modifier(Modifier::REVERSED);
        }
        screen.set_stringn(x, y, sym, w, style);
    }
}

/// Draws the visible lines of `text` into `area`. The caller has already scrolled `text`.
pub fn draw(area: Rect, screen: &mut Screen, text: &Buffer, focused: bool) {
    let gutter = gutter_width(text.line_count());
    let number_width = gutter as usize - 1;
    let body = Body {
        x: area.x + gutter,
        width: area.width.saturating_sub(gutter) as usize,
        left: text.scroll.1,
        selection: text.selection(),
        cursor: text.cursor,
        focused,
    };
    let dim = Style::default().fg(Color::DarkGray);
    for row in 0..area.height as usize {
        let line = text.scroll.0 + row;
        if line >= text.line_count() {
            break;
        }
        let y = area.y + row as u16;
        let number = format!("{:>number_width$} ", line + 1);
        screen.set_stringn(area.x, y, &number, gutter as usize, dim);

        let mut x = 0usize;
        for (col, c) in text.line_chars(line).enumerate() {
            let w = char_width(c);
            let sym = if c == '\t' {
                " ".repeat(TAB_WIDTH)
            } else {
                c.to_string()
            };
            body.put(screen, y, x, w, &sym, (line, col));
            x += w;
        }
        if text.cursor.0 == line && text.cursor.1 == text.line_len(line) {
            body.put(screen, y, x, 1, " ", (line, text.cursor.1));
        }
    }
}
