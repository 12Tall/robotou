//! Models and reports are read-only snapshots. Only explicitly selected
//! messages contribute to the batch, which never enters a disk archive.
use super::*;
use zeroize::Zeroizing;

const LIMIT: usize = 20;

#[derive(Default)]
pub(crate) struct Batch(Vec<([u8; 32], String)>);
pub(super) enum Selection {
    Set(bool),
    Clear,
}

#[derive(Serialize)]
pub struct BatchState {
    pub selected: bool,
    pub count: usize,
    pub limit: usize,
}

#[derive(Serialize, Default, Debug, PartialEq, Eq)]
pub struct Results {
    pub correct: usize,
    pub wrong: usize,
    pub abstained: usize,
    pub skipped: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub index: Option<usize>,
    pub rule: Rule,
}

#[derive(Serialize)]
pub struct Trial {
    pub previous: Option<Vec<Verdict>>,
    pub subject: String,
    pub folder: String,
    pub category: Option<String>,
    pub manual: bool,
    pub verdicts: Vec<Verdict>,
}

#[derive(Serialize)]
pub struct Report {
    pub proposed_index: Option<usize>,
    pub rules: Vec<Rule>,
    pub previous_matches: Option<Vec<usize>>,
    pub total: Results,
    pub categories: BTreeMap<String, Results>,
    pub matches: Vec<usize>,
    pub trials: Vec<Trial>,
}

impl Local {
    pub(super) fn batch_state(
        &self,
        key: &str,
        folder: &str,
        change: Option<(Selection, &Facts)>,
    ) -> Option<BatchState> {
        // Copies share a training label but folder conditions can differ.
        let identity: [u8; 32] = Sha256::new()
            .chain_update(key)
            .chain_update(folder)
            .finalize()
            .into();
        let mut batch = self.feed.batch.lock().ok()?;
        let items = &mut batch.0;
        let mut selected = items.iter().any(|(id, _)| *id == identity);
        if let Some((op, facts)) = change {
            match op {
                Selection::Set(true) if !selected => {
                    if items.len() >= LIMIT {
                        return None;
                    }
                    let plain = Zeroizing::new(serde_json::to_vec(&(key, facts)).ok()?);
                    let sealed = self.client.with_session_key(|k| Some(k.seal(&plain)))?;
                    items.push((identity, sealed));
                    selected = true;
                }
                Selection::Set(false) => {
                    items.retain(|(id, _)| *id != identity);
                    selected = false;
                }
                Selection::Clear => {
                    items.clear();
                    selected = false;
                }
                Selection::Set(true) => (),
            }
        }
        Some(BatchState {
            selected,
            count: items.len(),
            limit: LIMIT,
        })
    }

    pub fn category_report(&self, revision: u64) -> Option<Report> {
        self.preview_report(revision, None)
    }

    /// Compare the same frozen inputs before and after a proposed change.
    /// A missing index appends one rule. Neither path writes the profile.
    pub fn preview_report(&self, revision: u64, proposal: Option<Proposal>) -> Option<Report> {
        let (profile, ()) = self.profile(false, |p| (p.revision == revision).then_some(()))?;
        let mut rules = profile.rules.clone();
        let proposed_index = if let Some(p) = proposal {
            if !p.rule.valid() {
                return None;
            }
            if let Some(i) = p.index {
                *rules.get_mut(i)? = p.rule;
                Some(i)
            } else {
                if rules.len() >= MAX_RULES {
                    return None;
                }
                rules.push(p.rule);
                Some(rules.len() - 1)
            }
        } else {
            None
        };
        let items = self.feed.batch.lock().ok()?.0.clone();
        let categories = profile.categories();
        let model = bayes::Model::fit(&profile.samples, &categories)?;
        let mut report = Report {
            total: Results::default(),
            categories: BTreeMap::new(),
            matches: vec![0; rules.len()],
            rules,
            proposed_index,
            previous_matches: proposed_index.map(|_| vec![0; profile.rules.len()]),
            trials: Vec::with_capacity(items.len()),
        };
        for (index, sample) in profile.samples.iter().enumerate() {
            if !self.client.unlocked() {
                return None;
            }
            let class = categories.iter().find(|c| c.name == sample.label)?;
            let counts = report.categories.entry(sample.label.clone()).or_default();
            // A singleton would have no example of its own class left.
            if categories.len() < 2 || class.count < 2 {
                counts.skipped += 1;
            } else {
                match model.hold_out(index)? {
                    Some(s) if s.name == sample.label => counts.correct += 1,
                    Some(_) => counts.wrong += 1,
                    None => counts.abstained += 1,
                }
            }
        }
        for counts in report.categories.values() {
            report.total.correct += counts.correct;
            report.total.wrong += counts.wrong;
            report.total.abstained += counts.abstained;
            report.total.skipped += counts.skipped;
        }
        for (_, sealed) in items {
            let (key, facts): (String, Facts) = self.client.with_session_key(|k| {
                let plain = robotou_otp::ente::open_with_key(&sealed, k).ok()?;
                serde_json::from_str(&plain).ok()
            })?;
            // Unlike validation, rule previews always respect a user's label.
            let label = profile.samples.iter().find(|s| s.key == key);
            let category = label
                .map(|s| s.label.clone())
                .or_else(|| model.predict(&facts.features()).map(|s| s.name));
            let evaluate = |rules: &[Rule], counts: &mut [usize]| {
                preview::evaluate(rules, &facts, category.as_deref())
                    .into_iter()
                    .zip(counts)
                    .map(|(result, n)| {
                        if result.verdict == Verdict::Match {
                            *n += 1;
                        }
                        result.verdict
                    })
                    .collect()
            };
            let previous = report
                .previous_matches
                .as_mut()
                .map(|counts| evaluate(&profile.rules, counts));
            let verdicts = evaluate(&report.rules, &mut report.matches);
            report.trials.push(Trial {
                previous,
                subject: caption(&facts.subject),
                folder: caption(&facts.folder),
                category,
                manual: label.is_some(),
                verdicts,
            });
        }
        self.client.unlocked().then_some(report)
    }
}

fn caption(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(100)
        .collect()
}
