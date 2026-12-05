//! Text selected with the mouse on the visible screen, to copy.

/// A selection from `anchor` (where the press was) to `head` (where the pointer is), as
/// `(row, column)` cells of the visible screen. Both ends are included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
}

impl Selection {
    /// An empty selection at one cell.
    pub fn at(cell: (u16, u16)) -> Self {
        Self {
            anchor: cell,
            head: cell,
        }
    }

    /// The two ends in reading order.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Whether the selection is only the cell it started on: a click, not a drag.
    pub fn is_click(&self) -> bool {
        self.anchor == self.head
    }

    /// Whether the cell is selected. Lines run on to the end of the row, as in other terminals.
    pub fn contains(&self, row: u16, col: u16) -> bool {
        let (start, end) = self.ordered();
        (row, col) >= start && (row, col) <= end
    }

    /// The selected text of `screen`.
    pub fn text(&self, screen: &vt100::Screen) -> String {
        let (start, end) = self.ordered();
        screen.contents_between(start.0, start.1, end.0, end.1.saturating_add(1))
    }
}

/// The word around `(row, col)`: the run of non-blank cells it is in, or `None` on a blank.
pub fn word_at(screen: &vt100::Screen, row: u16, col: u16) -> Option<Selection> {
    let blank = |c: u16| {
        screen
            .cell(row, c)
            .is_none_or(|cell| cell.contents().trim().is_empty() && !cell.is_wide_continuation())
    };
    if blank(col) {
        return None;
    }
    let cols = screen.size().1.get();
    let mut start = col;
    while start > 0 && !blank(start - 1) {
        start -= 1;
    }
    let mut end = col;
    while end + 1 < cols && !blank(end + 1) {
        end += 1;
    }
    Some(Selection {
        anchor: (row, start),
        head: (row, end),
    })
}

/// The row `row` from its first column to its last non-blank one (a triple click); `None` for a
/// blank row.
pub fn line_at(screen: &vt100::Screen, row: u16) -> Option<Selection> {
    let cols = screen.size().1.get();
    let filled = |c: u16| {
        screen
            .cell(row, c)
            .is_some_and(|cell| !cell.contents().trim().is_empty())
    };
    let end = (0..cols).rev().find(|c| filled(*c))?;
    Some(Selection {
        anchor: (row, 0),
        head: (row, end),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(text: &str) -> vt100::Parser {
        let size = |n| std::num::NonZeroU16::new(n).unwrap();
        let mut parser = vt100::Parser::new(size(4), size(40), 0);
        parser.process(text.as_bytes());
        parser
    }

    #[test]
    fn a_selection_runs_in_reading_order_whichever_way_it_was_dragged() {
        let parser = screen("hello world\r\nsecond line");
        let forward = Selection {
            anchor: (0, 6),
            head: (1, 5),
        };
        let backward = Selection {
            anchor: (1, 5),
            head: (0, 6),
        };
        assert_eq!(forward.text(parser.screen()), "world\nsecond");
        assert_eq!(backward.text(parser.screen()), "world\nsecond");
        assert!(forward.contains(0, 39), "the first row runs to its end");
        assert!(forward.contains(1, 0));
        assert!(!forward.contains(1, 6));
        assert!(!forward.contains(0, 5));
    }

    #[test]
    fn a_double_click_takes_the_word_under_the_pointer() {
        let parser = screen("cargo test --workspace");
        let word = word_at(parser.screen(), 0, 13).unwrap();
        assert_eq!(word.text(parser.screen()), "--workspace");
        assert_eq!(word_at(parser.screen(), 0, 5), None, "a blank is no word");
        let first = word_at(parser.screen(), 0, 0).unwrap();
        assert_eq!(first.text(parser.screen()), "cargo");
    }
}
