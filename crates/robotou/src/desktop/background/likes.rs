//! Local likes keyed by the image digest. Previous 0–5 heart values are
//! already valid starting counts in the same file.
use super::{atomic_write, AtomicWrite, Deserialize, Duration, Serialize, Settings};
use std::{
    collections::BTreeMap,
    fs,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Likes {
    hearts: BTreeMap<String, u32>,
    saved: std::collections::BTreeSet<String>,
    // File uploads opt in by digest. Old personal pictures and URL imports
    // remain private even when they already have likes.
    uploads: std::collections::BTreeSet<String>,
    // Preserve dismissal order for undo, independent of changes in gallery order.
    hidden: Vec<String>,
    #[serde(skip)]
    credit: Vec<f64>,
    #[serde(skip)]
    until_prompt: Duration,
    #[serde(skip)]
    remaining: Duration,
    #[serde(skip)]
    dirty: bool,
}

impl Likes {
    pub(super) fn queue_upload(&mut self, id: &str) {
        self.dirty |= self.uploads.insert(id.to_owned());
    }
    pub(super) fn uploaded_file(&self, id: &str) -> bool {
        self.uploads.contains(id)
    }
    pub(super) fn saved(&self, id: &str) -> bool {
        self.saved.contains(id)
    }
    pub(super) fn mark_saved(&mut self, id: &str) {
        self.saved.insert(id.to_owned());
        self.dirty = true;
    }

    pub(super) fn load() -> Self {
        let mut value = Settings::path()
            .and_then(|p| fs::read_to_string(p.with_file_name("workspace-hearts.toml")).ok())
            .and_then(|s| toml::from_str::<Self>(&s).ok())
            .unwrap_or_default();
        value
            .hearts
            .retain(|k, _| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()));
        value
            .hidden
            .retain(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        value.later();
        value
    }

    pub(super) fn save(&mut self) -> bool {
        if !self.dirty {
            return true;
        }
        let ok = Settings::path()
            .zip(toml::to_string(self).ok())
            .is_some_and(|(path, data)| {
                atomic_write(
                    &path.with_file_name("workspace-hearts.toml"),
                    data.as_bytes(),
                    AtomicWrite::Replace,
                )
                .is_ok()
            });
        self.dirty = !ok;
        ok
    }

    pub(super) fn hidden(&self, id: &str) -> bool {
        self.hidden.iter().any(|item| item == id)
    }

    pub(super) fn hide(&mut self, id: &str) {
        if !self.hidden(id) {
            self.hidden.push(id.to_owned());
            self.dirty = true;
            self.reset_order();
            self.later();
        }
    }

    pub(super) fn last_hidden(&self) -> impl Iterator<Item = &str> {
        self.hidden.iter().rev().map(String::as_str)
    }

    pub(super) fn restore(&mut self, id: &str) {
        self.hidden.retain(|item| item != id);
        self.dirty = true;
        self.reset_order();
        self.later();
    }

    pub(super) fn count(&self, id: &str) -> u32 {
        self.hearts.get(id).copied().unwrap_or_default()
    }

    pub(super) fn add(&mut self, id: &str) {
        let count = self.hearts.entry(id.to_owned()).or_default();
        *count = count.saturating_add(1);
        self.dirty = true;
        self.later();
    }

    pub(super) fn later(&mut self) {
        self.remaining = Duration::ZERO;
        let jitter = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
            % 601;
        self.until_prompt = Duration::from_secs(300 + u64::from(jitter));
    }

    pub(super) fn asking(&self) -> bool {
        !self.remaining.is_zero()
    }

    // A brief highlight in the title bar. Never intercept workspace input.
    pub(super) fn tick(&mut self, dt: Duration, visible: bool) -> bool {
        let before = self.asking();
        if before {
            self.remaining = self.remaining.saturating_sub(dt);
            if !visible || !self.asking() {
                self.later();
            }
        } else if visible {
            self.until_prompt = self.until_prompt.saturating_sub(dt);
            if self.until_prompt.is_zero() {
                self.remaining = Duration::from_secs(12);
            }
        }
        before != self.asking()
    }

    // A bounded but increasing weight keeps even a heavily liked picture
    // below the combined weight of all the other slides. Keep accumulated
    // credits when liking, so frequent clicks cannot starve the other slides.
    fn weight(count: u32, len: usize) -> f64 {
        let n = f64::from(count);
        1.0 + 2.5_f64.min(len.saturating_sub(2) as f64) * n / (4.0 + n)
    }

    pub(super) fn next(&mut self, current: usize, counts: &[u32]) -> usize {
        if self.credit.len() != counts.len() {
            self.credit = vec![0.; counts.len()];
        }
        let mut total = 0.;
        for (balance, &likes) in self.credit.iter_mut().zip(counts) {
            let weight = Self::weight(likes, counts.len());
            *balance += weight;
            total += weight;
        }
        let mut chosen = (current + 1) % counts.len();
        for step in 2..counts.len() {
            let i = (current + step) % counts.len();
            if self.credit[i] > self.credit[chosen] {
                chosen = i;
            }
        }
        self.credit[chosen] -= total;
        chosen
    }
    pub(super) fn reset_order(&mut self) {
        self.credit.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn past_hearts_become_counts_and_keep_growing() {
        let id = "a".repeat(64);
        let mut likes: Likes = toml::from_str(&format!("[hearts]\n{id} = 5")).unwrap();
        for _ in 0..300 {
            likes.add(&id);
        }
        let saved = toml::to_string(&likes).unwrap();
        let restored: Likes = toml::from_str(&saved).unwrap();
        assert_eq!(restored.count(&id), 305);
        assert_eq!(restored.count("other"), 0);
    }

    #[test]
    fn more_likes_more_appearances_without_repeats_or_starvation() {
        let counts = [0, 1, 5, 12, u32::MAX];
        let mut likes = Likes::default();
        let mut plays = [0; 5];
        let mut current = 0;
        for _ in 0..12000 {
            let next = likes.next(current, &counts);
            assert_ne!(next, current);
            plays[next] += 1;
            current = next;
        }
        assert!(
            plays[0] > 0 && plays.windows(2).all(|p| p[0] < p[1]),
            "{plays:?}"
        );
    }
}
