//! Sticky headers for flat preorder trees. Logical offsets, scrollbars and row
//! identities stay unchanged. Only the first few screen slots are substituted.
use ratatui::style::{Color, Modifier, Style};

const LIMIT: usize = 3;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StickyRows {
    rows: [usize; LIMIT],
    count: usize,
}

impl StickyRows {
    /// Roots have depth zero. Keep a body row even in very short panes.
    pub fn at(top: usize, height: usize, len: usize, depth: impl Fn(usize) -> usize) -> Self {
        let mut pins = Self::default();
        let cap = LIMIT.min(height.min(len.saturating_sub(top)).saturating_sub(1));
        while pins.count < cap && depth(top + pins.count) > pins.count {
            pins.count += 1;
        }
        if pins.count == 0 {
            return pins;
        }

        // As a shorter branch enters the stack, push the outgoing branch
        // up one slot at a time until the new branch takes its place.
        let body = top + pins.count;
        let outgoing = depth(body) < pins.count;
        let mut row = if outgoing { body - 1 } else { body };
        let mut level = depth(row);
        // Drop the deepest outgoing headers first. Otherwise a shared root
        // disappears for a frame and pops back when its next child arrives.
        let start = level.saturating_sub(if outgoing { cap } else { pins.count });
        for slot in (0..pins.count).rev() {
            let parent = start + slot;
            while level > parent {
                // Preorder depth increases by at most one per step.
                let Some(previous) = row.checked_sub(level - parent) else {
                    return Self::default();
                };
                row = previous;
                level = depth(row);
            }
            if level != parent {
                return Self::default();
            }
            pins.rows[slot] = row;
        }
        // Parents already in their natural slots still behave like ordinary rows.
        while pins.count > 0 && pins.rows[pins.count - 1] == top + pins.count - 1 {
            pins.count -= 1;
        }
        pins
    }

    /// Keyboard navigation and clicks reveal the selection below the headers.
    pub fn follow(
        top: &mut usize,
        height: usize,
        len: usize,
        selected: usize,
        depth: impl Fn(usize) -> usize,
    ) -> Self {
        let height = height.max(1);
        let selected = selected.min(len.saturating_sub(1));
        *top = (*top)
            .min(selected)
            .min(len.saturating_sub(height))
            .max((selected + 1).saturating_sub(height));
        loop {
            let pins = Self::at(*top, height, len, &depth);
            if selected >= *top + pins.count || *top == 0 {
                return pins;
            }
            *top -= 1;
        }
    }

    /// Wheel and scrollbar input move the viewport first, then its cursor.
    pub fn scroll(
        first: usize,
        height: usize,
        len: usize,
        selected: &mut usize,
        depth: impl Fn(usize) -> usize,
    ) -> usize {
        let height = height.max(1);
        let top = first.min(len.saturating_sub(height));
        let pins = Self::at(top, height, len, depth);
        *selected = (*selected).clamp(top + pins.count, (top + height).min(len).saturating_sub(1));
        top
    }

    pub(crate) fn len(self) -> usize {
        self.count
    }

    pub fn pinned(self, slot: usize) -> bool {
        slot < self.count
    }

    pub fn source(self, top: usize, slot: usize) -> usize {
        if self.pinned(slot) {
            self.rows[slot]
        } else {
            top + slot
        }
    }

    pub fn hint(self, slot: usize) -> Option<Vec<String>> {
        self.pinned(slot)
            .then(|| vec![crate::i18n::tr("Click to reveal this parent").into()])
    }

    pub fn style(self, slot: usize, style: Style) -> Style {
        if self.pinned(slot) {
            style.bg(Color::Indexed(236)).add_modifier(Modifier::BOLD)
        } else {
            style
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(top: usize, height: usize, depths: &[usize]) -> Vec<usize> {
        let pins = StickyRows::at(top, height, depths.len(), |i| depths[i]);
        (0..height.min(depths.len().saturating_sub(top)))
            .map(|slot| pins.source(top, slot))
            .collect()
    }

    #[test]
    fn sticky_headers_leave_one_at_a_time_at_sibling_boundaries() {
        let depths = [0, 1, 2, 3, 1, 2, 3, 0];
        assert_eq!(screen(2, 5, &depths), [0, 1, 4, 5, 6]);
        assert_eq!(screen(3, 5, &depths), [0, 4, 5, 6, 7]);
        assert_eq!(screen(7, 5, &depths), [7]);
        let roots = [0, 1, 1, 0, 1, 1, 1];
        assert_eq!(screen(2, 3, &roots), [0, 3, 4]);
        assert_eq!(screen(3, 3, &roots), [3, 4, 5]);
        assert_eq!(screen(4, 3, &roots), [3, 5, 6]);
    }

    #[test]
    fn sticky_short_windows_keep_the_nearest_parents_and_a_body_row() {
        let depths = [0, 1, 2, 3, 4, 4, 4, 4, 4, 4];
        assert!(screen(0, 5, &[]).is_empty());
        assert!(screen(1, 0, &depths).is_empty());
        assert_eq!(screen(4, 1, &depths), [4]);
        assert_eq!(screen(4, 2, &depths), [3, 5]);
        assert_eq!(screen(4, 3, &depths), [2, 3, 6]);
        assert_eq!(screen(4, 5, &depths), [1, 2, 3, 7, 8]);
    }

    #[test]
    fn sticky_mixed_tree_indices_are_unique_and_all_rows_are_reachable() {
        let depths = [
            0, 1, 2, 3, 4, 4, 3, 2, 1, 2, 3, 0, 1, 2, 1, 0, 1, 2, 3, 4, 5, 2, 0,
        ];
        let len = depths.len();
        for height in 1..=len + 2 {
            let end = len.saturating_sub(height);
            for first in 0..=end {
                let visible = screen(first, height, &depths);
                assert!(visible.windows(2).all(|w| w[0] < w[1]));
                assert_eq!(visible.last(), Some(&((first + height).min(len) - 1)));
                let pins = StickyRows::at(first, height, len, |i| depths[i]);
                assert!(pins.count <= 3 && pins.count < height);
                for slot in 0..pins.count {
                    let header = pins.rows[slot];
                    assert!(header < first + slot);
                    assert!(depths[header + 1..=first + slot]
                        .iter()
                        .all(|&d| d > depths[header]));
                }
                for mut selected in 0..len {
                    let mut top = first;
                    let shown = StickyRows::follow(&mut top, height, len, selected, |i| depths[i]);
                    assert!((top + shown.count..top + height).contains(&selected));
                    let top = StickyRows::scroll(first, height, len, &mut selected, |i| depths[i]);
                    assert_eq!(top, first);
                    assert!(visible.contains(&selected));
                }
            }
        }
    }
}
