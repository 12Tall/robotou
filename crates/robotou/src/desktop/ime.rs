//! Lay out native IME preedit text without changing the underlying terminal grid.
use ratatui::layout::Position;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Preedit {
    text: String,
    range: Option<(usize, usize)>,
}

pub(super) struct Layout<'a> {
    pub text: &'a str,
    pub start: u16,
    pub selection: Range<u16>,
    pub anchor: Position,
    pub show_caret: bool,
}

pub(super) fn cells(grapheme: &str) -> usize {
    grapheme.width().clamp(1, 2)
}

impl Preedit {
    pub fn new(text: String, range: Option<(usize, usize)>) -> Self {
        Self { text, range }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn layout(&self, pos: Position, cols: u16) -> Layout<'_> {
        let cols = usize::from(cols.max(1));
        let mut anchor = pos;
        anchor.x = pos.x.min((cols - 1) as u16);
        if self.is_empty() {
            return Layout {
                text: "",
                start: anchor.x,
                selection: anchor.x..anchor.x,
                anchor,
                show_caret: true,
            };
        }
        // Winit reports UTF-8 byte offsets. Never slice at an offset supplied by
        // the platform. Snap positions inside a cluster to its leading edge.
        let (begin, end) = self.range.unwrap_or((0, 0));
        let (mut head, mut tail, mut width) = (0, 0, 0);
        for (i, g) in self.text.grapheme_indices(true) {
            width += cells(g);
            if i + g.len() <= begin {
                head = width;
            }
            if i + g.len() <= end {
                tail = width;
            }
        }

        // Shift the overlay left near the right edge. Scroll longer input by
        // whole graphemes to keep the active end of the selection visible.
        let mut skipped = 0;
        let mut text = self.text.as_str();
        for g in self.text.graphemes(true) {
            if head - skipped < cols {
                break;
            }
            skipped += cells(g);
            text = &text[g.len()..];
        }
        let span = (width - skipped).max(head - skipped + 1);
        let start = usize::from(anchor.x).min(cols.saturating_sub(span));
        let column = |n: usize| (start + n.saturating_sub(skipped)).min(cols) as u16;
        anchor.x = column(head);
        Layout {
            text,
            start: start as u16,
            selection: column(head.min(tail))..column(head.max(tail)),
            anchor,
            show_caret: self.range.is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bytes_to_cells_and_keeps_selection_direction() {
        let mut input = Preedit::new("中文pin".into(), Some((3, 8)));
        let pos = Position::new(10, 2);
        let a = input.layout(pos, 80);
        assert_eq!(a.anchor, Position::new(12, 2));
        assert_eq!(a.selection, 12..16);
        input.range = Some((8, 3));
        let b = input.layout(pos, 80);
        assert_eq!(b.anchor, Position::new(16, 2));
        assert_eq!(b.selection, 12..16);
    }

    #[test]
    fn right_edge_leaves_room_for_caret_and_cancel_restores_anchor() {
        let mut input = Preedit::new("拼音".into(), Some((6, 6)));
        let pos = Position::new(39, 4);
        let layout = input.layout(pos, 40);
        assert_eq!(layout.start, 35);
        assert_eq!(layout.text, "拼音");
        assert_eq!(layout.anchor, pos);
        input.clear();
        let layout = input.layout(pos, 40);
        assert_eq!(layout.start, 39);
        assert!(layout.text.is_empty() && layout.show_caret);
    }

    #[test]
    fn narrow_layout_scrolls_at_grapheme_boundaries() {
        let text = "中a\u{304}👩‍💻";
        let input = Preedit::new(text.into(), Some((text.len(), text.len())));
        let layout = input.layout(Position::new(3, 1), 4);
        assert_eq!(layout.text, "a\u{304}👩‍💻");
        assert_eq!(layout.anchor, Position::new(3, 1));
        assert_eq!(layout.start, 0);
    }

    #[test]
    fn malformed_offsets_cannot_split_a_character_or_escape_the_grid() {
        let text = "中a\u{304}文";
        for cols in 1..12 {
            for i in (0..=text.len()).chain([usize::MAX]) {
                let input = Preedit::new(text.into(), Some((i, usize::MAX)));
                let layout = input.layout(Position::new(15, 0), cols);
                assert!(layout.start <= layout.anchor.x && layout.anchor.x < cols);
                assert!(layout.selection.end <= cols);
                assert!(!layout.text.starts_with('\u{304}'));
            }
        }
    }

    #[test]
    fn platform_can_hide_the_preedit_caret() {
        let input = Preedit::new("候选".into(), None);
        let layout = input.layout(Position::new(7, 0), 8);
        assert!(!layout.show_caret);
        assert_eq!(layout.anchor.x, 4);
        assert!(layout.selection.is_empty());
    }
}
