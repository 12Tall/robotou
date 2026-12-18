//! Week cells select a time, not necessarily the first item listed on that date.
use super::{view::Hit, Board, Planner, Schedule};
use chrono::{NaiveDate, NaiveDateTime, Timelike};

#[derive(Clone, Copy)]
pub(super) struct Slot {
    pub hour: u32,
    pub occupied: bool,
}

// `last` is the final included second. Share the exact same bounds between
// the painted hour mask and the records targeted by a click.
pub(super) fn hours(start: NaiveDateTime, last: NaiveDateTime, day: NaiveDate) -> u32 {
    let from = if day == start.date() { start.hour() } else { 0 };
    let to = if day == last.date() { last.hour() } else { 23 };
    ((1 << (to + 1)) - 1) & (u32::MAX << from)
}

#[derive(Clone, Copy)]
pub(super) struct Band {
    pub first: usize,
    pub hour: u32,
    pub step: u32,
}

impl Band {
    pub fn mask(self) -> u32 {
        ((1 << self.step) - 1) << self.hour
    }
}

impl<B: Board> Planner<B> {
    // A free cell still needs a row to anchor its date and scroll position,
    // but that row is not a target for editing, deletion or completion.
    pub(super) fn active_index(&self) -> Option<usize> {
        self.slot
            .is_none_or(|s| s.occupied)
            .then_some(self.selected)
    }

    pub(super) fn select_band(&mut self, band: Band) {
        let Some(day) = self.rows.get(band.first).and_then(|r| r.date) else {
            return;
        };
        let event = self
            .rows
            .iter()
            .enumerate()
            .skip(band.first)
            .take_while(|(_, r)| r.date == Some(day))
            .filter_map(|(i, r)| {
                let Schedule::Event {
                    start,
                    last,
                    all_day,
                    ..
                } = r.schedule?
                else {
                    return None;
                };
                (hours(start, last, day) & band.mask() != 0).then_some((all_day, i))
            })
            .min(); // Prefer timed events, then display order.
        self.select(event.map_or(band.first, |(_, i)| i));
        self.slot = Some(Slot {
            hour: band.hour,
            occupied: event.is_some(),
        });
    }

    pub(super) fn step_band(&mut self, forward: bool) -> bool {
        let Some(date) = self.rows.get(self.selected).and_then(|r| r.date) else {
            return false;
        };
        // Use the rendered bands, including the current two/four-hour layout.
        let mut bands = self.hits.iter().filter_map(|(_, hit)| match hit {
            Hit::Band(band) if self.rows[band.first].date == Some(date) => Some(*band),
            _ => None,
        });
        let Some(first) = bands.next() else {
            return false;
        };
        let hour = match self.slot {
            None if forward => 0,
            None => 24 - first.step,
            Some(slot) if forward => (slot.hour + first.step).min(23),
            Some(slot) => slot.hour.saturating_sub(first.step),
        };
        self.select_band(Band {
            hour: hour / first.step * first.step,
            ..first
        });
        true
    }
}
