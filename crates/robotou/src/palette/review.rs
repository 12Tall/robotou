//! Review every marked path without borrowing the directory cursor or changing its filter.
use super::{KeyCode as K, KeyEvent, KeyModifiers as M, PaletteState, PAGE};
use ratatui::crossterm::event::KeyEventKind;

#[derive(Debug, Clone, Default)]
pub(super) struct Review {
    selected: usize,
    error: Option<String>,
    removed: Vec<(usize, String)>,
}

impl PaletteState {
    pub(crate) fn can_review(&self) -> bool {
        self.opens_files() && self.marked_len() > 0
    }

    pub(crate) fn review_index(&self) -> Option<usize> {
        self.marking.review.as_ref().map(|r| r.selected)
    }

    pub(crate) fn select_review(&mut self, index: usize) {
        if let Some(review) = &mut self.marking.review {
            review.error = None;
            review.selected = index.min(self.marking.files.len().saturating_sub(1));
        }
    }

    pub(crate) fn review_error(&mut self, index: usize, message: String) {
        self.select_review(index);
        if let Some(review) = &mut self.marking.review {
            review.error = Some(message);
        }
    }

    pub(crate) fn review_message(&self) -> Option<&str> {
        self.marking.review.as_ref()?.error.as_deref()
    }

    pub(crate) fn can_undo_removal(&self) -> bool {
        self.marking
            .review
            .as_ref()
            .is_some_and(|r| !r.removed.is_empty())
    }

    /// True only for an explicit open of a nonempty batch. Delete affects marks only.
    pub(super) fn review_key(&mut self, key: KeyEvent) -> bool {
        let press = key.kind == KeyEventKind::Press;
        let plain = key.modifiers.is_empty();
        if plain && matches!(key.code, K::F(6) | K::Esc) && press {
            if self.marking.review.take().is_none() && self.can_review() {
                let selected = self
                    .active_mark()
                    .and_then(|path| self.marking.files.iter().position(|p| *p == path))
                    .unwrap_or_default();
                self.marking.review = Some(Review {
                    selected,
                    ..Default::default()
                });
            }
            self.content.changed();
            return false;
        }
        let Some(review) = self.marking.review.as_mut() else {
            return false;
        };
        if press {
            review.error = None;
        }
        let files = &mut self.marking.files;
        let last = files.len().saturating_sub(1);
        match (key.code, key.modifiers) {
            (K::Up, M::NONE) => review.selected = review.selected.saturating_sub(1),
            (K::Down, M::NONE) => review.selected = (review.selected + 1).min(last),
            (K::PageUp, M::NONE) => review.selected = review.selected.saturating_sub(PAGE),
            (K::PageDown, M::NONE) => review.selected = (review.selected + PAGE).min(last),
            (K::Home, M::NONE) => review.selected = 0,
            (K::End, M::NONE) => review.selected = last,
            (K::Enter, M::NONE) if press && !files.is_empty() => return true,
            (K::Delete | K::Insert, M::NONE) | (K::Char(' '), M::CONTROL)
                if press && !files.is_empty() =>
            {
                let at = review.selected;
                let path = files.remove(at);
                if self.marking.anchor.as_ref() == Some(&path) {
                    self.marking.anchor = None;
                }
                review.removed.push((at, path));
                review.selected = at.min(files.len().saturating_sub(1));
                self.content.changed();
            }
            (K::Char('z'), M::CONTROL) if press => {
                if let Some((at, path)) = review.removed.pop() {
                    files.insert(at, path);
                    review.selected = at;
                    self.content.changed();
                }
            }
            _ => {}
        }
        false
    }
}
