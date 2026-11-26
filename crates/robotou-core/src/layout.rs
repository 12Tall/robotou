//! The split tree that holds the panes of one workspace tab.

use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};

use crate::pane::PaneId;

/// Direction of a split: `Right` puts the new pane to the right, `Down` below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitDir {
    /// Side by side: `a` left, `b` right.
    Right,
    /// Stacked: `a` on top, `b` below.
    Down,
}

/// A direction for focus movement and resizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    /// Towards the left edge.
    Left,
    /// Towards the right edge.
    Right,
    /// Towards the top edge.
    Up,
    /// Towards the bottom edge.
    Down,
}

/// Smallest and largest share a split may give to its first child.
pub const MIN_RATIO: f32 = 0.1;
/// See [`MIN_RATIO`].
pub const MAX_RATIO: f32 = 0.9;

/// A binary tree of panes. Always contains at least one leaf.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Layout {
    /// A single pane.
    Leaf {
        /// The pane shown here.
        pane: PaneId,
    },
    /// Two children separated by a boundary.
    Split {
        /// Split direction.
        dir: SplitDir,
        /// Share of the area given to `a`, within `MIN_RATIO..=MAX_RATIO`.
        ratio: f32,
        /// First child (left or top).
        a: Box<Layout>,
        /// Second child (right or bottom).
        b: Box<Layout>,
    },
}

impl Layout {
    /// A tree holding one pane.
    pub fn leaf(pane: PaneId) -> Self {
        Layout::Leaf { pane }
    }

    /// Splits the leaf `target`, putting `new` beside it. Returns false if `target` is not
    /// in the tree or `new` already is.
    pub fn split(&mut self, target: PaneId, dir: SplitDir, new: PaneId) -> bool {
        if self.contains(new) || !self.contains(target) {
            return false;
        }
        self.split_inner(target, dir, new)
    }

    fn split_inner(&mut self, target: PaneId, dir: SplitDir, new: PaneId) -> bool {
        match self {
            Layout::Leaf { pane } if *pane == target => {
                *self = Layout::Split {
                    dir,
                    ratio: 0.5,
                    a: Box::new(Layout::leaf(target)),
                    b: Box::new(Layout::leaf(new)),
                };
                true
            }
            Layout::Leaf { .. } => false,
            Layout::Split { a, b, .. } => {
                a.split_inner(target, dir, new) || b.split_inner(target, dir, new)
            }
        }
    }

    /// Removes the pane `id`; its sibling takes the place of the parent split. Returns false
    /// if `id` is missing or is the only pane (the tree never becomes empty).
    pub fn remove(&mut self, id: PaneId) -> bool {
        if let Layout::Leaf { .. } = self {
            return false;
        }
        self.remove_inner(id)
    }

    fn remove_inner(&mut self, id: PaneId) -> bool {
        let Layout::Split { a, b, .. } = self else {
            return false;
        };
        if matches!(**a, Layout::Leaf { pane } if pane == id) {
            *self = std::mem::replace(&mut **b, Layout::leaf(id));
            return true;
        }
        if matches!(**b, Layout::Leaf { pane } if pane == id) {
            *self = std::mem::replace(&mut **a, Layout::leaf(id));
            return true;
        }
        a.remove_inner(id) || b.remove_inner(id)
    }

    /// True when `id` is a leaf of this tree.
    pub fn contains(&self, id: PaneId) -> bool {
        match self {
            Layout::Leaf { pane } => *pane == id,
            Layout::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

    /// All pane ids, left to right / top to bottom.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect_ids(&mut out);
        out
    }

    fn collect_ids(&self, out: &mut Vec<PaneId>) {
        match self {
            Layout::Leaf { pane } => out.push(*pane),
            Layout::Split { a, b, .. } => {
                a.collect_ids(out);
                b.collect_ids(out);
            }
        }
    }

    /// Computes the rectangle of every pane inside `area`. The rectangles tile `area` exactly.
    pub fn rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.collect_rects(area, &mut out);
        out
    }

    fn collect_rects(&self, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Layout::Leaf { pane } => out.push((*pane, area)),
            Layout::Split { dir, ratio, a, b } => {
                let (ra, rb) = split_rect(area, *dir, *ratio);
                a.collect_rects(ra, out);
                b.collect_rects(rb, out);
            }
        }
    }

    /// The pane that is adjacent to `id` in direction `dir` inside `area`, if any.
    /// Among several candidates the nearest one wins, then the one most aligned with `id`.
    pub fn neighbor(&self, id: PaneId, dir: Direction, area: Rect) -> Option<PaneId> {
        neighbor_in(&self.rects(area), id, dir)
    }

    /// Moves the boundary of the nearest matching split that lies in direction `dir` from
    /// pane `id` by `step` (as a share of the split). Ratios are clamped to
    /// `MIN_RATIO..=MAX_RATIO`. Returns false when no split can move in that direction.
    pub fn resize(&mut self, id: PaneId, dir: Direction, step: f32) -> bool {
        let (axis, positive) = match dir {
            Direction::Right => (SplitDir::Right, true),
            Direction::Left => (SplitDir::Right, false),
            Direction::Down => (SplitDir::Down, true),
            Direction::Up => (SplitDir::Down, false),
        };
        let delta = if positive { step } else { -step };
        self.resize_inner(id, axis, positive, delta)
    }

    fn resize_inner(&mut self, id: PaneId, axis: SplitDir, positive: bool, delta: f32) -> bool {
        let Layout::Split { dir, ratio, a, b } = self else {
            return false;
        };
        let in_a = a.contains(id);
        if !in_a && !b.contains(id) {
            return false;
        }
        // Only the boundary that lies in the requested direction can move.
        if in_a == positive && *dir == axis {
            *ratio = (*ratio + delta).clamp(MIN_RATIO, MAX_RATIO);
            return true;
        }
        let child = if in_a { a } else { b };
        child.resize_inner(id, axis, positive, delta)
    }
}

/// One split of a layout as drawn in an area: the child path from the root (`false` = `a`,
/// `true` = `b`), the split direction, the 2-cell boundary and the split's whole area.
pub type DividerSpot = (Vec<bool>, SplitDir, Rect, Rect);

/// Width of a divider in cells: the last cell of child `a` and the first of child `b`. Both
/// children draw their own border there, so the divider covers exactly the two borders.
const DIVIDER_CELLS: u16 = 2;

impl Layout {
    /// Every split of the tree drawn in `area`, root first. The boundary rectangle is
    /// [`DIVIDER_CELLS`] cells wide (or tall) and straddles the children's borders.
    pub fn dividers(&self, area: Rect) -> Vec<DividerSpot> {
        let mut out = Vec::new();
        self.collect_dividers(area, &mut Vec::new(), &mut out);
        out
    }

    fn collect_dividers(&self, area: Rect, path: &mut Vec<bool>, out: &mut Vec<DividerSpot>) {
        let Layout::Split { dir, ratio, a, b } = self else {
            return;
        };
        let (ra, rb) = split_rect(area, *dir, *ratio);
        let boundary = match dir {
            SplitDir::Right => Rect {
                x: (area.x + ra.width).saturating_sub(1),
                width: DIVIDER_CELLS.min(area.width),
                ..area
            },
            SplitDir::Down => Rect {
                y: (area.y + ra.height).saturating_sub(1),
                height: DIVIDER_CELLS.min(area.height),
                ..area
            },
        };
        out.push((path.clone(), *dir, boundary, area));
        path.push(false);
        a.collect_dividers(ra, path, out);
        path.pop();
        path.push(true);
        b.collect_dividers(rb, path, out);
        path.pop();
    }

    /// Sets the ratio of the split found by following `path` from the root (`false` = `a`,
    /// `true` = `b`). The ratio is clamped to `MIN_RATIO..=MAX_RATIO`. Returns false when the
    /// path does not lead to a split.
    pub fn set_ratio_at(&mut self, path: &[bool], ratio: f32) -> bool {
        match self {
            Layout::Leaf { .. } => false,
            Layout::Split {
                ratio: current,
                a,
                b,
                ..
            } => match path.split_first() {
                None => {
                    *current = ratio.clamp(MIN_RATIO, MAX_RATIO);
                    true
                }
                Some((false, rest)) => a.set_ratio_at(rest, ratio),
                Some((true, rest)) => b.set_ratio_at(rest, ratio),
            },
        }
    }
}

/// The pane next to `id` in direction `dir`, chosen among `rects`. `rects` may come from any
/// source (the centre tree plus visible docks, for example). Among several candidates the
/// nearest one wins, then the one most aligned with `id`.
pub fn neighbor_in(rects: &[(PaneId, Rect)], id: PaneId, dir: Direction) -> Option<PaneId> {
    let (_, cur) = *rects.iter().find(|(p, _)| *p == id)?;
    rects
        .iter()
        .filter(|(p, _)| *p != id)
        .filter_map(|(p, r)| {
            let (gap, aligned) = match dir {
                Direction::Right if r.x >= right(cur) => {
                    (r.x - right(cur), overlap(r.y, r.height, cur.y, cur.height))
                }
                Direction::Left if right(*r) <= cur.x => {
                    (cur.x - right(*r), overlap(r.y, r.height, cur.y, cur.height))
                }
                Direction::Down if r.y >= bottom(cur) => {
                    (r.y - bottom(cur), overlap(r.x, r.width, cur.x, cur.width))
                }
                Direction::Up if bottom(*r) <= cur.y => {
                    (cur.y - bottom(*r), overlap(r.x, r.width, cur.x, cur.width))
                }
                _ => return None,
            };
            aligned.then_some((gap, *p))
        })
        .min_by_key(|(gap, _)| *gap)
        .map(|(_, p)| p)
}

fn right(r: Rect) -> u16 {
    r.x.saturating_add(r.width)
}

fn bottom(r: Rect) -> u16 {
    r.y.saturating_add(r.height)
}

/// True when two 1-D spans share at least one cell.
fn overlap(a_start: u16, a_len: u16, b_start: u16, b_len: u16) -> bool {
    let a_end = a_start.saturating_add(a_len);
    let b_end = b_start.saturating_add(b_len);
    a_start < b_end && b_start < a_end
}

/// Cuts `area` into the two children of a split with `ratio` as the share of the first.
pub fn split_rect(area: Rect, dir: SplitDir, ratio: f32) -> (Rect, Rect) {
    let ratio = ratio.clamp(MIN_RATIO, MAX_RATIO);
    match dir {
        SplitDir::Right => {
            let wa = ((area.width as f32) * ratio).round() as u16;
            let a = Rect { width: wa, ..area };
            let b = Rect {
                x: area.x + wa,
                width: area.width - wa,
                ..area
            };
            (a, b)
        }
        SplitDir::Down => {
            let ha = ((area.height as f32) * ratio).round() as u16;
            let a = Rect { height: ha, ..area };
            let b = Rect {
                y: area.y + ha,
                height: area.height - ha,
                ..area
            };
            (a, b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u64) -> PaneId {
        PaneId(n)
    }

    fn area() -> Rect {
        Rect::new(0, 0, 100, 30)
    }

    /// Builds: 1 | (2 over 3) after splitting 1 right, then 2 down.
    fn three() -> Layout {
        let mut l = Layout::leaf(p(1));
        assert!(l.split(p(1), SplitDir::Right, p(2)));
        assert!(l.split(p(2), SplitDir::Down, p(3)));
        l
    }

    #[test]
    fn split_twice_rects_cover_area_without_overlap() {
        let l = three();
        let rects = l.rects(area());
        assert_eq!(rects.len(), 3);
        let total: u32 = rects
            .iter()
            .map(|(_, r)| r.width as u32 * r.height as u32)
            .sum();
        assert_eq!(total, 100 * 30);
        for (i, (_, a)) in rects.iter().enumerate() {
            for (_, b) in rects.iter().skip(i + 1) {
                assert!(
                    !overlap(a.x, a.width, b.x, b.width) || !overlap(a.y, a.height, b.y, b.height)
                );
            }
            assert!(a.x + a.width <= 100 && a.y + a.height <= 30);
        }
    }

    #[test]
    fn split_rejects_unknown_target_and_duplicate_new() {
        let mut l = Layout::leaf(p(1));
        assert!(!l.split(p(9), SplitDir::Right, p(2)));
        assert!(!l.split(p(1), SplitDir::Right, p(1)));
        assert_eq!(l.pane_ids(), vec![p(1)]);
    }

    #[test]
    fn neighbor_right_left_up_down() {
        let l = three();
        assert_eq!(l.neighbor(p(1), Direction::Right, area()), Some(p(2)));
        assert_eq!(l.neighbor(p(2), Direction::Left, area()), Some(p(1)));
        assert_eq!(l.neighbor(p(2), Direction::Down, area()), Some(p(3)));
        assert_eq!(l.neighbor(p(3), Direction::Up, area()), Some(p(2)));
        assert_eq!(l.neighbor(p(3), Direction::Right, area()), None);
        assert_eq!(l.neighbor(p(1), Direction::Up, area()), None);
    }

    #[test]
    fn neighbor_in_works_on_arbitrary_rects() {
        // A centre pane with a dock on its left, as the app lays them out.
        let rects = [
            (p(10), Rect::new(0, 0, 30, 30)),
            (p(1), Rect::new(30, 0, 40, 20)),
            (p(2), Rect::new(30, 20, 40, 10)),
            (p(3), Rect::new(70, 0, 30, 30)),
        ];
        assert_eq!(neighbor_in(&rects, p(10), Direction::Right), Some(p(1)));
        assert_eq!(neighbor_in(&rects, p(2), Direction::Left), Some(p(10)));
        assert_eq!(neighbor_in(&rects, p(1), Direction::Right), Some(p(3)));
        assert_eq!(neighbor_in(&rects, p(3), Direction::Left), Some(p(1)));
        assert_eq!(neighbor_in(&rects, p(1), Direction::Down), Some(p(2)));
        assert_eq!(neighbor_in(&rects, p(99), Direction::Down), None);
    }

    #[test]
    fn resize_moves_boundary_and_clamps() {
        let mut l = Layout::leaf(p(1));
        l.split(p(1), SplitDir::Right, p(2));
        assert!(l.resize(p(1), Direction::Right, 0.2));
        assert!(matches!(l, Layout::Split { ratio, .. } if (ratio - 0.7).abs() < 1e-6));
        // Growing beyond the limit clamps at 0.9.
        assert!(l.resize(p(1), Direction::Right, 0.5));
        assert!(matches!(l, Layout::Split { ratio, .. } if (ratio - MAX_RATIO).abs() < 1e-6));
        // Shrinking below the limit clamps at 0.1 (pane 2 owns the boundary on its left).
        assert!(l.resize(p(2), Direction::Left, 5.0));
        assert!(matches!(l, Layout::Split { ratio, .. } if (ratio - MIN_RATIO).abs() < 1e-6));
    }

    #[test]
    fn resize_from_second_child_moves_its_left_boundary() {
        let mut l = Layout::leaf(p(1));
        l.split(p(1), SplitDir::Right, p(2));
        // Pane 2 sits right of the boundary, so Left moves it and shrinks ratio.
        assert!(l.resize(p(2), Direction::Left, 0.1));
        assert!(matches!(l, Layout::Split { ratio, .. } if (ratio - 0.4).abs() < 1e-6));
        // There is no boundary to the right of pane 2.
        assert!(!l.resize(p(2), Direction::Right, 0.1));
    }

    #[test]
    fn resize_ignores_other_axis() {
        let mut l = Layout::leaf(p(1));
        l.split(p(1), SplitDir::Down, p(2));
        assert!(!l.resize(p(1), Direction::Right, 0.1));
        assert!(l.resize(p(1), Direction::Down, 0.1));
    }

    #[test]
    fn remove_collapses_parent() {
        let mut l = three();
        assert!(l.remove(p(2)));
        assert_eq!(l.pane_ids(), vec![p(1), p(3)]);
        // Parent split collapsed into the sibling of 2 (pane 3), so the root is a split of 1 and 3.
        assert!(matches!(
            l,
            Layout::Split {
                dir: SplitDir::Right,
                ..
            }
        ));
        assert!(l.remove(p(3)));
        assert_eq!(l, Layout::leaf(p(1)));
    }

    #[test]
    fn remove_refuses_last_pane_and_unknown_id() {
        let mut l = Layout::leaf(p(1));
        assert!(!l.remove(p(1)));
        assert!(!three().remove(p(42)));
    }

    #[test]
    fn dividers_of_nested_splits_and_their_boundaries() {
        let l = three();
        let spots = l.dividers(area());
        assert_eq!(spots.len(), 2);
        // Root: 1 | (2 over 3). The boundary is the last column of pane 1 and the first of the right side.
        let (path, dir, boundary, whole) = &spots[0];
        assert!(path.is_empty());
        assert_eq!(*dir, SplitDir::Right);
        assert_eq!(*whole, area());
        assert_eq!(*boundary, Rect::new(49, 0, 2, 30));
        // The nested split sits in the right half and is reached by path [true].
        let (path, dir, boundary, whole) = &spots[1];
        assert_eq!(path, &vec![true]);
        assert_eq!(*dir, SplitDir::Down);
        assert_eq!(*whole, Rect::new(50, 0, 50, 30));
        assert_eq!(*boundary, Rect::new(50, 14, 50, 2));
    }

    #[test]
    fn set_ratio_at_follows_the_path_and_clamps() {
        let mut l = three();
        assert!(l.set_ratio_at(&[], 0.3));
        assert!(matches!(l, Layout::Split { ratio, .. } if (ratio - 0.3).abs() < 1e-6));
        assert!(l.set_ratio_at(&[true], 0.95));
        let spots = l.dividers(area());
        assert_eq!(
            spots[1].2.y, 26,
            "first child is 27 rows: boundary on its last row"
        );
        assert!(l.set_ratio_at(&[], 0.0));
        assert!(matches!(l, Layout::Split { ratio, .. } if (ratio - MIN_RATIO).abs() < 1e-6));
        // A path that ends on a leaf, or leaves the tree, is refused.
        assert!(!l.set_ratio_at(&[false, true], 0.5));
        assert!(!l.set_ratio_at(&[true, true, true], 0.5));
    }

    #[test]
    fn layout_serde_round_trip() {
        let l = three();
        let json = serde_json::to_string(&l).unwrap();
        let back: Layout = serde_json::from_str(&json).unwrap();
        assert_eq!(back, l);
    }
}
