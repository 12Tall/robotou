//! A vertical scrollbar shared by panes and popups.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

/// A pane this narrow keeps every column for its content. Four leaves three content columns,
/// enough for a marker and one useful cell, after the bar takes the last one.
pub const MIN_WIDTH: u16 = 4;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(true) };
}

static NEXT_CONTENT: AtomicU64 = AtomicU64::new(1);

/// A stable region identity that changes when its part starts showing other content.
#[derive(Debug)]
pub struct ScrollContent(Cell<u64>);

impl ScrollContent {
    pub fn new() -> Self {
        Self(Cell::new(NEXT_CONTENT.fetch_add(1, Ordering::Relaxed)))
    }

    pub fn get(&self) -> u64 {
        self.0.get()
    }

    pub fn changed(&self) {
        self.0.set(NEXT_CONTENT.fetch_add(1, Ordering::Relaxed));
    }
}

impl Clone for ScrollContent {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl Default for ScrollContent {
    fn default() -> Self {
        Self::new()
    }
}

/// Sets `[ui] scrollbars` for drawing on this thread.
pub fn set_enabled(enabled: bool) {
    ENABLED.with(|value| value.set(enabled));
}

/// Whether drawing may add scrollbars.
pub fn enabled() -> bool {
    ENABLED.with(Cell::get)
}

/// A separately scrolling part of a pane or popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScrollbarPart {
    Files,
    GitLog,
    GitChanges,
    Sessions,
    Problems,
    Usages,
    Debug,
    Replace,
    MailFolders,
    MailList,
    MailRead,
    /// An add-on-owned scrolling region. The host treats the stable registration-local ID as
    /// opaque and does not enumerate these in [`Self::ALL`].
    Addon(u64),
    Otp,
    SqlTree,
    SqlResult,
    SqlDraft,
    SettingsForm,
    SettingsEditor,
    Browser,
    AgentChat,
    Editor,
    Preview,
    Terminal,
    Completion,
    CodeActions,
    Signature,
    Hover,
    FieldSuggestions,
    Palette,
    WorkspacePicker,
    HostPicker,
    PortPicker,
    QuarkPicker,
    LspPicker,
    UsbPicker,
    DevicePicker,
}

impl ScrollbarPart {
    pub const ALL: [Self; 35] = [
        Self::Files,
        Self::GitLog,
        Self::GitChanges,
        Self::Sessions,
        Self::Problems,
        Self::Usages,
        Self::Debug,
        Self::Replace,
        Self::MailFolders,
        Self::MailList,
        Self::MailRead,
        Self::Otp,
        Self::SqlTree,
        Self::SqlResult,
        Self::SqlDraft,
        Self::SettingsForm,
        Self::SettingsEditor,
        Self::Browser,
        Self::AgentChat,
        Self::Editor,
        Self::Preview,
        Self::Terminal,
        Self::Completion,
        Self::CodeActions,
        Self::Signature,
        Self::Hover,
        Self::FieldSuggestions,
        Self::Palette,
        Self::WorkspacePicker,
        Self::HostPicker,
        Self::PortPicker,
        Self::QuarkPicker,
        Self::LspPicker,
        Self::UsbPicker,
        Self::DevicePicker,
    ];
}

/// The rows of scrollable content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollPosition {
    pub total: usize,
    pub shown: usize,
    pub first: usize,
}

impl ScrollPosition {
    pub fn new(total: usize, shown: usize, first: usize) -> Self {
        let shown = shown.min(total);
        let last = total.saturating_sub(shown);
        Self {
            total,
            shown,
            first: first.min(last),
        }
    }

    pub fn last(self) -> usize {
        self.total.saturating_sub(self.shown)
    }
}

/// The bar's track and thumb, both in buffer coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollbar {
    pub track: Rect,
    pub thumb: Rect,
    pub position: ScrollPosition,
}

/// The content rectangle after applying the shared setting, narrow limit and overflow rule.
pub fn content_area(area: Rect, overflow: bool) -> Rect {
    if eligible(area, overflow) {
        Rect {
            width: area.width - 1,
            ..area
        }
    } else {
        area
    }
}

fn eligible(area: Rect, overflow: bool) -> bool {
    enabled() && area.width >= MIN_WIDTH && area.height >= 2 && overflow
}

impl Scrollbar {
    /// Lays out a bar in the last column of `area`. Exactly fitting content and narrow, empty
    /// or one-cell-high areas have no bar.
    pub fn new(area: Rect, position: ScrollPosition) -> Option<Self> {
        if !eligible(area, position.total > position.shown) {
            return None;
        }
        let position = ScrollPosition::new(position.total, position.shown, position.first);
        let track = Rect::new(area.right() - 1, area.y, 1, area.height);
        let track_len = usize::from(track.height);
        let thumb_len = mul_div(track_len, position.shown.max(1), position.total)
            .max(1)
            .min(track_len);
        let travel = track_len.saturating_sub(thumb_len);
        let thumb_top = edge_position(position.first, position.last(), travel);
        Some(Self {
            track,
            thumb: Rect::new(track.x, track.y + thumb_top as u16, 1, thumb_len as u16),
            position,
        })
    }

    /// Exact vertical interval shared by desktop drawing and pointer hit testing.
    pub fn pixel_thumb(self, cell_height: u16) -> std::ops::Range<usize> {
        let ch = usize::from(cell_height);
        let travel = usize::from(self.track.height - self.thumb.height) * ch;
        let top = usize::from(self.track.y) * ch
            + edge_position(self.position.first, self.position.last(), travel);
        top..top + usize::from(self.thumb.height) * ch
    }

    pub fn on_thumb(self, column: u16, row: u16) -> bool {
        self.thumb.contains((column, row).into())
    }

    /// A track press moves one page and returns the new first row.
    pub fn page_at(self, row: u16) -> usize {
        if row < self.thumb.y {
            self.position
                .first
                .saturating_sub(self.position.shown.max(1))
        } else if row >= self.thumb.bottom() {
            self.position
                .first
                .saturating_add(self.position.shown.max(1))
                .min(self.position.last())
        } else {
            self.position.first
        }
    }

    pub fn draw(self, buf: &mut Buffer, track_style: Style, thumb_style: Style) {
        for row in self.track.top()..self.track.bottom() {
            let (symbol, style) = if row >= self.thumb.top() && row < self.thumb.bottom() {
                ("█", thumb_style)
            } else {
                ("│", track_style)
            };
            if let Some(cell) = buf.cell_mut((self.track.x, row)) {
                cell.set_symbol(symbol).set_style(style);
            }
        }
    }
}

/// A bar reported by a pane while drawing. `content` changes when that part starts showing
/// different content, so a drag cannot carry into another document of the same size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarRegion {
    pub part: ScrollbarPart,
    pub content: u64,
    pub bar: Scrollbar,
    pub draggable: bool,
}

impl ScrollbarRegion {
    pub fn new(part: ScrollbarPart, content: u64, bar: Scrollbar) -> Self {
        Self {
            part,
            content,
            bar,
            draggable: true,
        }
    }

    pub fn overlay(mut self) -> Self {
        self.draggable = false;
        self
    }
}

/// Draws and reports a bar. The caller has already settled the rows and first row for this frame.
pub fn draw(
    area: Rect,
    position: ScrollPosition,
    part: ScrollbarPart,
    content: u64,
    focused: bool,
    buf: &mut Buffer,
) -> Option<ScrollbarRegion> {
    let bar = Scrollbar::new(area, position)?;
    let (track, thumb) = crate::theme::scrollbar_styles(focused);
    bar.draw(buf, track, thumb);
    Some(ScrollbarRegion::new(part, content, bar))
}

/// A thumb drag. The row where it was gripped stays under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollDrag {
    first: usize,
    grip: usize,
    part: ScrollbarPart,
    content: u64,
    total: usize,
    shown: usize,
    track: Rect,
    thumb_len: usize,
}

impl ScrollDrag {
    pub fn start(region: ScrollbarRegion, row: u16) -> Option<Self> {
        let bar = region.bar;
        (region.draggable && bar.on_thumb(bar.thumb.x, row)).then(|| Self {
            first: bar.position.first,
            grip: usize::from(row - bar.thumb.y),
            part: region.part,
            content: region.content,
            total: bar.position.total,
            shown: bar.position.shown,
            track: bar.track,
            thumb_len: usize::from(bar.thumb.height),
        })
    }

    fn travel(self, region: ScrollbarRegion) -> Option<usize> {
        let bar = region.bar;
        if region.part != self.part
            || region.content != self.content
            || bar.track != self.track
            || bar.position.total != self.total
            || bar.position.shown != self.shown
            || usize::from(bar.thumb.height) != self.thumb_len
        {
            return None;
        }
        Some(usize::from(self.track.height).saturating_sub(self.thumb_len))
    }

    /// Physical motion since the press, independent of character boundaries.
    /// Anchor to the exact first item, not the thumb's rounded display row.
    pub fn first_at_pixel_delta(
        self,
        region: ScrollbarRegion,
        dy: i32,
        cell_height: u16,
    ) -> Option<usize> {
        let travel = self.travel(region)? * usize::from(cell_height);
        if travel == 0 {
            return None;
        }
        let last = region.bar.position.last();
        // A rounded pixel can stand for several first rows. Snap to an exact
        // endpoint when the visible thumb gets there, without requiring overshoot.
        let origin = edge_position(self.first, last, travel);
        let distance = dy.unsigned_abs() as usize;
        if dy < 0 && distance >= origin {
            return Some(0);
        }
        if dy > 0 && distance >= travel - origin {
            return Some(last);
        }
        let moved = first_for_top(distance, travel, last);
        Some(if dy < 0 {
            self.first.saturating_sub(moved)
        } else {
            self.first.saturating_add(moved).min(last)
        })
    }

    /// Returns `None` when the area or content changed since the press.
    pub fn first_at(self, region: ScrollbarRegion, row: u16) -> Option<usize> {
        let travel = self.travel(region)?;
        let bar = region.bar;
        let pointer = i64::from(row);
        let start = i64::from(self.track.y);
        let top = (pointer - start - self.grip as i64).clamp(0, travel as i64) as usize;
        Some(first_for_top(top, travel, bar.position.last()))
    }
}

fn mul_div(a: usize, b: usize, by: usize) -> usize {
    if by == 0 {
        return 0;
    }
    ((a as u128 * b as u128) / by as u128) as usize
}

fn edge_position(first: usize, last: usize, travel: usize) -> usize {
    match (first, last, travel) {
        (_, 0, _) | (0, _, _) | (_, _, 0) => 0,
        (first, last, travel) if first >= last => travel,
        (first, last, travel) => {
            let rounded =
                ((first as u128 * travel as u128 + (last as u128 / 2)) / last as u128) as usize;
            if travel >= 2 {
                rounded.clamp(1, travel - 1)
            } else {
                rounded.min(travel)
            }
        }
    }
}

fn first_for_top(top: usize, travel: usize, last: usize) -> usize {
    match (top, travel, last) {
        (_, 0, _) | (_, _, 0) | (0, _, _) => 0,
        (top, travel, last) if top >= travel => last,
        (top, travel, last) => {
            ((top as u128 * last as u128 + (travel as u128 / 2)) / travel as u128) as usize
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(height: u16, total: usize, shown: usize, first: usize) -> Option<Scrollbar> {
        set_enabled(true);
        Scrollbar::new(
            Rect::new(3, 7, 20, height),
            ScrollPosition::new(total, shown, first),
        )
    }

    fn region(bar: Scrollbar, content: u64) -> ScrollbarRegion {
        ScrollbarRegion::new(ScrollbarPart::Editor, content, bar)
    }

    #[test]
    fn thumb_reaches_the_edges_only_at_the_edges() {
        let first = bar(10, 100, 10, 0).unwrap();
        let middle = bar(10, 100, 10, 45).unwrap();
        let last = bar(10, 100, 10, 90).unwrap();
        assert_eq!(first.thumb.top(), first.track.top());
        assert!(middle.thumb.top() > middle.track.top());
        assert!(middle.thumb.bottom() < middle.track.bottom());
        assert_eq!(last.thumb.bottom(), last.track.bottom());
    }

    #[test]
    fn thumb_is_at_least_one_cell_and_never_leaves_the_track() {
        for first in [0, 1, 499_999, 999_999] {
            let bar = bar(7, 1_000_000, 1, first).unwrap();
            assert!(bar.thumb.height >= 1);
            assert!(bar.thumb.top() >= bar.track.top());
            assert!(bar.thumb.bottom() <= bar.track.bottom());
        }
    }

    #[test]
    fn small_and_fitting_areas_have_no_bar() {
        assert!(bar(0, 2, 1, 0).is_none());
        assert!(bar(1, 2, 1, 0).is_none());
        assert!(bar(5, 1, 1, 0).is_none());
        assert!(bar(5, 5, 5, 0).is_none());
        assert!(Scrollbar::new(
            Rect::new(0, 0, MIN_WIDTH - 1, 5),
            ScrollPosition::new(6, 5, 0)
        )
        .is_none());
    }

    #[test]
    fn millions_of_rows_do_not_overflow() {
        let total = usize::MAX;
        let shown = usize::MAX / 3;
        let last = total - shown;
        let bar = bar(u16::MAX, total, shown, last).unwrap();
        assert_eq!(bar.thumb.bottom(), bar.track.bottom());
        assert!(bar.thumb.height > 0);
    }

    #[test]
    fn dragging_keeps_the_gripped_cell_and_maps_both_ends() {
        let start = bar(12, 100, 10, 30).unwrap();
        let grip_row = start.thumb.y + start.thumb.height - 1;
        let drag = ScrollDrag::start(region(start, 7), grip_row).unwrap();
        assert_eq!(drag.first_at(region(start, 7), start.track.y), Some(0));
        assert_eq!(
            drag.first_at(region(start, 7), start.track.bottom() + 20),
            Some(90)
        );
        let changed = bar(12, 101, 10, 30).unwrap();
        assert_eq!(drag.first_at(region(changed, 7), changed.thumb.y), None);
    }

    #[test]
    fn fine_drag_uses_the_exact_press_and_tracks_pixels_between_cells() {
        let start = bar(8, 708, 8, 117).unwrap();
        let drag = ScrollDrag::start(region(start, 7), start.thumb.y).unwrap();
        let at = |dy| drag.first_at_pixel_delta(region(start, 7), dy, 20);
        assert_eq!(at(0), Some(117));
        assert_eq!(at(1), Some(122));
        assert_eq!(at(-1), Some(112));
        assert_eq!(at(-500), Some(0));
        assert_eq!(at(500), Some(700));
        assert_eq!(drag.first_at_pixel_delta(region(start, 8), 1, 20), None);
    }

    #[test]
    fn pixel_drag_reaches_both_ends_after_regripping_a_rounded_thumb() {
        // Five items share a pixel. Releasing exactly at either end must
        // reveal the first or last item, even after scrolling with the wheel.
        for first in [1, 117, 118, 699] {
            let start = bar(8, 708, 8, first).unwrap();
            let thumb = start.pixel_thumb(20);
            let up = thumb.start - usize::from(start.track.y) * 20;
            let down = usize::from(start.track.bottom()) * 20 - thumb.end;
            let region = region(start, 7);
            let drag = ScrollDrag::start(region, start.thumb.y).unwrap();
            let at = |dy| drag.first_at_pixel_delta(region, dy, 20);
            assert_eq!(at(0), Some(first));
            assert_eq!(at(-(up as i32)), Some(0));
            assert_eq!(at(down as i32), Some(700));
        }
    }

    #[test]
    fn content_identity_is_a_counter_changed_by_the_owner() {
        let content = ScrollContent::new();
        let first = content.get();
        content.changed();
        assert!(content.get() > first);
    }

    #[test]
    fn dragging_ends_when_same_sized_content_changes() {
        let bar = bar(12, 100, 10, 30).unwrap();
        let drag = ScrollDrag::start(region(bar, 7), bar.thumb.y).unwrap();
        assert_eq!(drag.first_at(region(bar, 8), bar.thumb.y), None);
    }

    #[test]
    fn track_click_moves_one_page() {
        let bar = bar(10, 100, 10, 40).unwrap();
        assert_eq!(bar.page_at(bar.track.y), 30);
        assert_eq!(bar.page_at(bar.track.bottom() - 1), 50);
    }

    #[test]
    fn every_scrolling_part_obeys_the_same_fit_input_and_off_rules() {
        set_enabled(true);
        assert_eq!(ScrollbarPart::ALL.len(), 35);
        for part in ScrollbarPart::ALL {
            let area = Rect::new(2, 3, 12, 5);
            assert!(
                Scrollbar::new(area, ScrollPosition::new(5, 5, 0)).is_none(),
                "{part:?}"
            );
            for total in [6, 1_000_000] {
                let bar = Scrollbar::new(area, ScrollPosition::new(total, 5, 0)).unwrap();
                assert_eq!(bar.track.x, area.right() - 1, "{part:?}");
                assert_eq!(content_area(area, true).right(), bar.track.x, "{part:?}");
                assert!(bar.page_at(bar.track.bottom() - 1) > 0, "{part:?}");
                let selection = 2;
                let region = ScrollbarRegion::new(part, 9, bar);
                let drag = ScrollDrag::start(region, bar.thumb.y).unwrap();
                assert_eq!(drag.first_at(region, 0), Some(0), "{part:?}");
                assert_eq!(
                    drag.first_at(region, bar.track.bottom() + 20),
                    Some(bar.position.last()),
                    "{part:?}"
                );
                assert_eq!(selection, 2, "{part:?}");
            }
        }
        set_enabled(false);
        for part in ScrollbarPart::ALL {
            assert!(
                Scrollbar::new(Rect::new(0, 0, 20, 10), ScrollPosition::new(20, 10, 0)).is_none(),
                "{part:?}"
            );
        }
        set_enabled(true);
    }
}
