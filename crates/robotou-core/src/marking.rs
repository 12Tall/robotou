//! Marking several keys in a list while keeping one ordinary selection.

use std::collections::HashSet;
use std::hash::Hash;

/// Marks held by a list, with the key where a keyboard range began.
#[derive(Debug, Clone)]
pub struct Marking<K> {
    marked: HashSet<K>,
    anchor: Option<K>,
    generation: u64,
}

impl<K> Default for Marking<K> {
    fn default() -> Self {
        Self {
            marked: HashSet::new(),
            anchor: None,
            generation: 0,
        }
    }
}

impl<K: Eq + Hash + Clone> Marking<K> {
    /// How many keys are marked, including keys hidden by a folded list.
    pub fn len(&self) -> usize {
        self.marked.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marked.is_empty()
    }

    pub fn contains(&self, key: &K) -> bool {
        self.marked.contains(key)
    }

    /// Changes whenever the set changes, for prompts that must not act on newer marks.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.marked.iter()
    }

    /// Marks an unmarked key, or unmarks a marked one, and starts later keyboard ranges there.
    pub fn toggle(&mut self, key: K) {
        if !self.marked.remove(&key) {
            self.marked.insert(key.clone());
        }
        self.anchor = Some(key);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Adds every key from `from` through `to` in the list's current order.
    pub fn range(&mut self, ordered: &[K], from: &K, to: &K) {
        let Some(a) = ordered.iter().position(|key| key == from) else {
            return;
        };
        let Some(b) = ordered.iter().position(|key| key == to) else {
            return;
        };
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let before = self.marked.len();
        self.marked.extend(ordered[start..=end].iter().cloned());
        if self.marked.len() != before {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Adds a range from the keyboard anchor, setting it to `from` when none exists.
    pub fn anchored_range(&mut self, ordered: &[K], from: &K, to: &K) {
        let anchor = self.anchor.get_or_insert_with(|| from.clone()).clone();
        self.range(ordered, &anchor, to);
    }

    /// Replaces the marks with these keys and starts later ranges at `anchor`.
    pub fn set<I>(&mut self, keys: I, anchor: Option<K>)
    where
        I: IntoIterator<Item = K>,
    {
        let next: HashSet<K> = keys.into_iter().collect();
        if next != self.marked {
            self.marked = next;
            self.generation = self.generation.wrapping_add(1);
        }
        self.anchor = anchor;
    }

    pub fn clear(&mut self) {
        if !self.marked.is_empty() {
            self.marked.clear();
            self.generation = self.generation.wrapping_add(1);
        }
        self.anchor = None;
    }

    /// Drops keys the list no longer has.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        let before = self.marked.len();
        self.marked.retain(|key| keep(key));
        if self.marked.len() != before {
            self.generation = self.generation.wrapping_add(1);
        }
        if self.anchor.as_ref().is_some_and(|key| !keep(key)) {
            self.anchor = None;
        }
    }

    /// Removes a finished key without changing the range anchor.
    pub fn remove(&mut self, key: &K) {
        if self.marked.remove(key) {
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Marking;

    #[test]
    fn ranges_work_in_both_directions_and_keep_earlier_marks() {
        let rows = vec!["a", "b", "c", "d"];
        let mut marks = Marking::default();
        marks.toggle("b");
        marks.anchored_range(&rows, &"b", &"d");
        assert!(rows.iter().all(|key| *key == "a" || marks.contains(key)));
        marks.clear();
        marks.anchored_range(&rows, &"d", &"b");
        assert!(marks.contains(&"b") && marks.contains(&"c") && marks.contains(&"d"));
        assert!(!marks.contains(&"a"));
    }

    #[test]
    fn retaining_keys_changes_the_prompt_generation() {
        let mut marks = Marking::default();
        marks.set([1, 2, 3], Some(1));
        let generation = marks.generation();
        marks.retain(|key| *key != 2);
        assert_eq!(marks.len(), 2);
        assert_ne!(marks.generation(), generation);
    }
}
