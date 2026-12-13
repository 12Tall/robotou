//! The text cursor of what is being typed into. An input marks the cell its cursor is on; the app
//! takes the mark of the focused pane and puts the terminal's own cursor there, which blinks as the
//! user is used to and is where an input method opens its window.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

/// Nothing else is drawn with it.
const MARK: Modifier = Modifier::RAPID_BLINK;

/// The cursor after typed text, where no character is under it.
const BAR: &str = "▏";

/// Marks a cell that holds [`BAR`] only because it stands for the cursor, so that a real `▏` that
/// the cursor happens to be on keeps its glyph when the mark is taken. Nothing else is drawn with
/// it.
const BAR_MARK: Modifier = Modifier::SLOW_BLINK;

/// `style` for the cell the cursor is on: reversed, until the app puts the real cursor there.
pub fn on(style: Style) -> Style {
    style.add_modifier(MARK | Modifier::REVERSED)
}

/// Only the mark, for a cell whose look is already right (a terminal's, reversed or not).
pub fn mark() -> Modifier {
    MARK
}

/// The cursor at the end of typed text.
pub fn bar(style: Style) -> Span<'static> {
    Span::styled(BAR, on(style).add_modifier(BAR_MARK))
}

/// Whether the cursor is in `span`.
pub fn is_in(span: &Span) -> bool {
    span.style.add_modifier.contains(MARK)
}

/// The first marked cell in `area`, without changing the buffer.
pub fn position(buf: &Buffer, area: Rect) -> Option<Position> {
    area.intersection(buf.area)
        .positions()
        .find(|at| buf[*at].modifier.contains(MARK))
}

/// The first marked cell in `area`. The marks are gone afterwards, and the cells drawn as without a
/// cursor.
pub fn take(buf: &mut Buffer, area: Rect) -> Option<Position> {
    let mut first = None;
    for at in area.intersection(buf.area).positions() {
        let cell = &mut buf[at];
        if !cell.modifier.contains(MARK) {
            continue;
        }
        cell.modifier.remove(MARK);
        cell.modifier.toggle(Modifier::REVERSED);
        if cell.modifier.contains(BAR_MARK) {
            cell.modifier.remove(BAR_MARK);
            if cell.symbol() == BAR {
                cell.set_symbol(" ");
            }
        }
        first = first.or(Some(at));
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Line;

    #[test]
    fn the_mark_is_taken_and_the_cell_is_plain_again() {
        let area = Rect::new(0, 0, 10, 2);
        let mut buf = Buffer::empty(area);
        let line = Line::from(vec![Span::raw("ab"), bar(Style::default())]);
        buf.set_line(0, 1, &line, 10);
        assert_eq!(take(&mut buf, Rect::new(0, 0, 10, 1)), None, "another pane");
        assert_eq!(take(&mut buf, area), Some(Position::new(2, 1)));
        assert_eq!(buf[(2, 1)].symbol(), " ");
        assert_eq!(buf[(2, 1)].modifier, Modifier::empty());
        assert_eq!(take(&mut buf, area), None);
    }

    #[test]
    fn a_real_bar_glyph_under_the_cursor_is_kept() {
        let area = Rect::new(0, 0, 4, 1);
        let mut buf = Buffer::empty(area);
        buf.set_line(
            0,
            0,
            &Line::from(Span::styled(BAR, on(Style::default()))),
            4,
        );
        buf[(1, 0)]
            .set_symbol(BAR)
            .set_style(Style::default().add_modifier(mark()));
        assert_eq!(take(&mut buf, area), Some(Position::new(0, 0)));
        assert_eq!(buf[(0, 0)].symbol(), BAR, "text drawn with `on`");
        assert_eq!(
            buf[(1, 0)].symbol(),
            BAR,
            "a terminal cell drawn with `mark`"
        );
    }
}
