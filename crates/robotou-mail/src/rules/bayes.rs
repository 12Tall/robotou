//! Multinomial naive Bayes with add-one smoothing. The encrypted training
//! set, not a second mutable set of counters, is the source of truth.
use super::{Category, Sample, Suggestion};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

const MAX_TERMS: usize = 128;
#[derive(Default)]
pub(super) struct Features(BTreeMap<u64, (String, u8)>);

fn cjk(c: char) -> bool {
    matches!(c as u32,0x3400..=0x9fff|0xf900..=0xfaff|0x20000..=0x323af|0x3040..=0x30ff|0xac00..=0xd7a3)
}
impl Features {
    fn add(&mut self, key: &str, word: &str, n: u8) {
        if word.is_empty() || word.len() > 128 || word.chars().any(char::is_control) {
            return;
        }
        let hash = Sha256::new()
            .chain_update(key)
            .chain_update([0])
            .chain_update(word)
            .finalize();
        let id = u64::from_le_bytes(hash[..8].try_into().unwrap());
        if self.0.len() >= MAX_TERMS && !self.0.contains_key(&id) {
            return;
        }
        let item = self.0.entry(id).or_insert_with(|| (word.to_string(), 0));
        item.1 = (item.1 + n).min(3);
    }
    pub fn sender(&mut self, email: &str) {
        if let Some((_, domain)) = email.split_once('@') {
            self.add("from", email, 2);
            self.add("domain", domain, 1);
        }
    }
    pub fn words(&mut self, text: &str, weight: u8) {
        let mut run = String::new();
        let mut previous = None;
        for c in text.chars().chain([' ']) {
            if self.0.len() >= MAX_TERMS {
                break;
            }
            if !cjk(c) && c.is_alphabetic() {
                if run.len() < 64 {
                    run.push(c)
                }
                previous = None;
                continue;
            }
            if run.chars().count() > 1 && run.len() <= 60 {
                self.add("word", &run, weight)
            }
            run.clear();
            if cjk(c) {
                if let Some(last) = previous {
                    self.add("pair", &format!("{last}{c}"), weight)
                }
                self.add("char", &c.to_string(), 1);
                previous = Some(c);
            } else {
                previous = None
            }
        }
    }
    pub fn packed(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let mut bytes = Vec::with_capacity(self.0.len() * 9);
        for (id, (_, n)) in &self.0 {
            bytes.extend(id.to_le_bytes());
            bytes.push(*n)
        }
        Some(STANDARD.encode(bytes))
    }

    fn unpack(sample: &Sample) -> Option<Self> {
        let bytes = STANDARD.decode(&sample.terms).ok()?;
        let (chunks, rest) = bytes.as_chunks::<9>();
        if chunks.is_empty() || chunks.len() > MAX_TERMS || !rest.is_empty() {
            return None;
        }
        let mut features = Self::default();
        for chunk in chunks {
            let id = u64::from_le_bytes(chunk[..8].try_into().ok()?);
            let n = chunk[8];
            if !(1..=3).contains(&n) || features.0.insert(id, (String::new(), n)).is_some() {
                return None;
            }
        }
        Some(features)
    }
}

#[derive(Default)]
struct Counts {
    documents: usize,
    total: usize,
    terms: HashMap<u64, usize>,
}
impl Counts {
    fn count(&self, id: &u64) -> usize {
        self.terms.get(id).copied().unwrap_or(0)
    }
}

/// One immutable snapshot for a run. A held-out example is discounted from
/// the class prior, likelihood, and vocabulary without altering stored labels.
pub(super) struct Model<'a> {
    samples: &'a [Sample],
    categories: &'a [Category],
    counts: Vec<Counts>,
    frequencies: HashMap<u64, usize>,
}
impl<'a> Model<'a> {
    pub fn fit(samples: &'a [Sample], categories: &'a [Category]) -> Option<Self> {
        let mut counts = (0..categories.len())
            .map(|_| Counts::default())
            .collect::<Vec<_>>();
        let mut frequencies = HashMap::new();
        for sample in samples {
            let i = categories.iter().position(|c| c.name == sample.label)?;
            let class = &mut counts[i];
            class.documents += 1;
            for (id, (_, n)) in Features::unpack(sample)?.0 {
                *frequencies.entry(id).or_default() += 1;
                *class.terms.entry(id).or_default() += n as usize;
                class.total += n as usize;
            }
        }
        Some(Self {
            samples,
            categories,
            counts,
            frequencies,
        })
    }

    pub fn predict(&self, query: &Features) -> Option<Suggestion> {
        self.score(query, None)
    }
    pub fn hold_out(&self, index: usize) -> Option<Option<Suggestion>> {
        let sample = self.samples.get(index)?;
        let class = self
            .categories
            .iter()
            .position(|c| c.name == sample.label)?;
        Some(self.score(&Features::unpack(sample)?, Some(class)))
    }
    fn score(&self, query: &Features, exclude: Option<usize>) -> Option<Suggestion> {
        if self.categories.len() < 2 || query.0.is_empty() {
            return None;
        }
        let mut vocabulary = self.frequencies.len();
        let mut length = 0;
        if exclude.is_some() {
            for (id, (_, n)) in &query.0 {
                length += *n as usize;
                if self.frequencies.get(id) == Some(&1) {
                    vocabulary -= 1
                }
            }
        }
        let known: Vec<_> = query
            .0
            .iter()
            .filter(|(id, _)| {
                self.frequencies.get(*id).copied().unwrap_or(0) > usize::from(exclude.is_some())
            })
            .collect();
        if known.is_empty() {
            return None;
        }
        let hits = |i: usize, id: &u64, n: u8| {
            self.counts[i].count(id) - if exclude == Some(i) { n as usize } else { 0 }
        };
        let denominators: Vec<_> = self
            .counts
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let total = c.total - if exclude == Some(i) { length } else { 0 };
                ((total + vocabulary) as f64).ln()
            })
            .collect();
        let likelihood =
            |i: usize, id: &u64, n: u8| ((hits(i, id, n) + 1) as f64).ln() - denominators[i];
        let mut scores: Vec<_> = self
            .counts
            .iter()
            .enumerate()
            .map(|(i, class)| {
                let mut score =
                    ((class.documents + 1 - usize::from(exclude == Some(i))) as f64).ln();
                for (id, (_, n)) in &known {
                    score += *n as f64 * likelihood(i, id, *n)
                }
                (i, score)
            })
            .collect();
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (best, score) = scores[0];
        let relative = 1.0 / scores.iter().map(|(_, x)| (*x - score).exp()).sum::<f64>();
        if relative < 0.60 {
            return None;
        }
        let runner = scores[1].0;
        let mut evidence = Vec::new();
        for (id, (word, n)) in known {
            if hits(best, id, *n) <= hits(runner, id, *n) {
                continue;
            }
            let lift = likelihood(best, id, *n) - likelihood(runner, id, *n);
            if lift > 0.0 {
                evidence.push((lift * (*n as f64), word.clone()))
            }
        }
        evidence.sort_by(|a, b| b.0.total_cmp(&a.0));
        if evidence.is_empty() {
            return None;
        }
        Some(Suggestion {
            name: self.categories[best].name.clone(),
            terms: evidence.into_iter().take(3).map(|(_, word)| word).collect(),
        })
    }
}
