//! Per-account, opt-in supervised training and read-only rule evaluation.
//! Only the account worker may dispatch a separately authorized session rule.
mod automatic;
pub(crate) use automatic::Live;
pub use automatic::{Automation, Outcome, Receipt};
mod bayes;
mod preview;
mod report;
pub use preview::{Condition, Effect, Evaluation, MatchField, Rule, Verdict, MAX_CONDITIONS};
pub(crate) use report::Batch;
pub use report::{BatchState, Proposal, Report, Results, Trial};

use crate::offline::{Local, Owner};
use icu_normalizer::ComposingNormalizer;
use mail_parser::{AddressList, MessageParser};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const MAX_EXAMPLES: usize = 1024;
const MAX_CATEGORIES: usize = 24;
const MAX_RULES: usize = 24;
const MAX_TEXT: usize = 16 * 1024;

fn fold(s: &str) -> String {
    let n = ComposingNormalizer::new_nfc();
    n.normalize(&n.normalize(s).to_lowercase()).into_owned()
}
fn valid_text(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.trim() == s
        && s.chars().count() <= max
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200b}'|'\u{feff}')
        })
}

#[derive(Serialize, Deserialize)]
struct Facts {
    flags: Option<crate::sync::Flags>,
    bytes: u64,
    has_attachment: bool,
    from: Vec<String>,
    to: Vec<String>,
    cc: Vec<String>,
    subject: String,
    body: Option<String>,
    folder: String,
    list_id: String,
}
fn addresses(list: Option<AddressList<'_>>) -> Vec<String> {
    list.into_iter()
        .flat_map(|l| l.mailboxes())
        .filter_map(|a| a.address())
        .filter(|a| a.len() <= 320)
        .take(64)
        .map(fold)
        .collect()
}
impl Facts {
    fn new(folder: &str, raw: &[u8]) -> Option<Self> {
        if folder.is_empty() || raw.is_empty() {
            return None;
        }
        let m = MessageParser::default().parse(raw)?;
        let body = m.text_body().next().and_then(|part| {
            if part.decoded_len() > MAX_TEXT
                || part.is_attachment()
                || part.is_content_type("text", "calendar")
            {
                return None;
            }
            let (text, problems) = part.text_checked()?;
            if !problems.is_empty() || text.len() > MAX_TEXT {
                return None;
            }
            Some(if part.is_content_type("text", "html") {
                fold(&crate::message::html_text(&text))
            } else {
                fold(&text)
            })
        });
        let list = m
            .root_part()
            .headers()
            .get("List-Id")
            .map(|h| h.raw_value())
            .filter(|b| b.len() <= 512)
            .unwrap_or_default();
        let id = std::str::from_utf8(list).unwrap_or_default().trim();
        let list_id = id
            .rsplit_once('<')
            .and_then(|(_, v)| v.strip_suffix('>'))
            .unwrap_or(id);
        let has_attachment = m.attachments().len() > 0;
        Some(Self {
            flags: None,
            bytes: raw.len() as u64,
            has_attachment,
            from: addresses(m.from()),
            to: addresses(m.to()),
            cc: addresses(m.cc()),
            subject: m.subject().unwrap_or_default().chars().take(2048).collect(),
            body,
            folder: crate::imap::utf7_decode(folder),
            list_id: fold(list_id),
        })
    }
    fn features(&self) -> bayes::Features {
        let mut f = bayes::Features::default();
        if let [address] = self.from.as_slice() {
            f.sender(address)
        }
        f.words(&fold(&self.subject), 2);
        if let Some(body) = &self.body {
            f.words(body, 1)
        }
        f
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Sample {
    key: String,
    label: String,
    terms: String,
}
#[derive(Serialize, Deserialize, Clone)]
struct Profile {
    owner: Owner,
    revision: u64,
    samples: Vec<Sample>,
    rules: Vec<Rule>,
    #[serde(default)]
    journal: automatic::Journal,
}
#[derive(Serialize)]
pub struct Category {
    pub name: String,
    pub count: usize,
}
#[derive(Serialize)]
pub struct Suggestion {
    pub name: String,
    pub terms: Vec<String>,
}
#[derive(Serialize)]
pub struct Panel {
    pub revision: u64,
    pub key: String,
    pub categories: Vec<Category>,
    pub label: Option<String>,
    pub suggestion: Option<Suggestion>,
    pub rules: Vec<Evaluation>,
    pub trial: Option<Evaluation>,
    pub trial_index: Option<usize>,
    pub batch: BatchState,
    pub automation: Automation,
}
impl Panel {
    /// Explicit, single-message filing. Never pick a move rule matched only by a sender or subject.
    pub fn filing_folder(&self) -> Option<&str> {
        let category = self.category()?;
        let target = self
            .rules
            .iter()
            .find(|e| {
                e.verdict == Verdict::Match
                    && e.rule.effect == Effect::Move
                    && e.rule
                        .conditions()
                        .any(|(f, v)| f == MatchField::Category && fold(v) == fold(category))
            })
            .map_or(category, |e| e.rule.destination.as_str());
        (!target.eq_ignore_ascii_case("INBOX")
            && !target
                .split('/')
                .any(|part| matches!(part, "" | "." | "..")))
        .then_some(target)
    }
    pub fn category(&self) -> Option<&str> {
        self.label
            .as_deref()
            .or_else(|| self.suggestion.as_ref().map(|s| s.name.as_str()))
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub revision: u64,
    pub key: String,
    pub edit: Edit,
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    Label { name: String },
    Forget,
    DeleteCategory { name: String },
    ClearTraining,
    Select { selected: bool },
    ClearBatch,
    Automatic { index: usize, enabled: bool },
    StopAll,
    Preview { rule: Rule },
    TestReplacement { index: usize, rule: Rule },
    Replace { index: usize, rule: Rule },
    Pause { index: usize, paused: bool },
    Save { rule: Rule },
    Remove { index: usize },
    Earlier { index: usize },
}

impl Profile {
    fn categories(&self) -> Vec<Category> {
        let mut counts = BTreeMap::new();
        for sample in &self.samples {
            *counts.entry(sample.label.clone()).or_default() += 1
        }
        counts
            .into_iter()
            .map(|(name, count)| Category { name, count })
            .collect()
    }
    fn apply(&mut self, key: &str, features: &bayes::Features, c: Change) -> Option<Option<Rule>> {
        if c.key != key || c.revision != self.revision {
            return None;
        }
        match c.edit {
            Edit::Label { name } => {
                let name = name.trim();
                if !valid_text(name, 40) {
                    return None;
                }
                let label = self
                    .samples
                    .iter()
                    .find(|s| fold(&s.label) == fold(name))
                    .map_or_else(|| name.to_owned(), |s| s.label.clone());
                let item = Sample {
                    key: key.to_string(),
                    label,
                    terms: features.packed()?,
                };
                if let Some(existing) = self.samples.iter_mut().find(|s| s.key == key) {
                    *existing = item;
                } else if self.samples.len() < MAX_EXAMPLES {
                    self.samples.push(item)
                } else {
                    return None;
                }
                if self.categories().len() > MAX_CATEGORIES {
                    return None;
                }
            }
            Edit::Forget => {
                let at = self.samples.iter().position(|s| s.key == key)?;
                self.samples.remove(at);
            }
            Edit::DeleteCategory { name } => {
                let before = self.samples.len();
                self.samples.retain(|sample| sample.label != name);
                if self.samples.len() == before {
                    return None;
                }
            }
            Edit::ClearTraining => self.samples.clear(),
            Edit::Select { .. } | Edit::ClearBatch | Edit::Automatic { .. } | Edit::StopAll => {
                return Some(None)
            }
            Edit::Preview { rule } => return rule.valid().then_some(Some(rule)),
            Edit::TestReplacement { index, rule } => {
                self.rules.get(index)?;
                return rule.valid().then_some(Some(rule));
            }
            Edit::Replace { index, rule } => {
                if !rule.valid() {
                    return None;
                }
                *self.rules.get_mut(index)? = rule;
            }
            Edit::Pause { index, paused } => self.rules.get_mut(index)?.paused = paused,
            Edit::Save { rule } => {
                if self.rules.len() >= MAX_RULES || !rule.valid() {
                    return None;
                }
                self.rules.push(rule)
            }
            Edit::Remove { index } => {
                self.rules.get(index)?;
                self.rules.remove(index);
            }
            Edit::Earlier { index } => {
                self.rules.get(index)?;
                self.rules.swap(index, index.checked_sub(1)?);
            }
        }
        self.revision = self.revision.checked_add(1)?;
        Some(None)
    }
}
impl Local {
    fn category_key(&self, raw: &[u8]) -> Option<String> {
        Some(format!(
            "{:x}",
            Sha256::new()
                .chain_update(serde_json::to_vec(&self.owner).ok()?)
                .chain_update([0])
                .chain_update(raw)
                .finalize()
        ))
    }
    fn profile<T>(
        &self,
        write: bool,
        apply: impl FnOnce(&mut Profile) -> Option<T>,
    ) -> Option<(Profile, T)> {
        self.records(
            "categories",
            "RTO-CATEGORIES-1\n",
            "robotou/mail/categories/v1",
            write,
            |profiles: &mut Vec<Profile>| {
                if !profiles.iter().any(|p| p.owner == self.owner) {
                    profiles.push(Profile {
                        owner: self.owner.clone(),
                        revision: 0,
                        journal: Default::default(),
                        samples: vec![],
                        rules: vec![],
                    })
                }
                let at = profiles.iter().position(|p| p.owner == self.owner)?;
                let trial = apply(&mut profiles[at])?;
                // Score outside the shared vault lock.
                let copy = if write {
                    profiles[at].clone()
                } else {
                    profiles.swap_remove(at)
                };
                Some((copy, trial))
            },
        )
    }
    /// The caller supplies bytes already read by this account. Content, not a
    /// reusable UID or a sender-controlled Message-ID, identifies the sample.
    pub fn categories_for(
        &self,
        id: &crate::offline::Identity,
        raw: &[u8],
        change: Option<Change>,
    ) -> Option<Panel> {
        self.category_panel(&id.folder, raw, self.observed_flags(id), change)
    }

    pub fn categories(&self, folder: &str, raw: &[u8], change: Option<Change>) -> Option<Panel> {
        self.category_panel(folder, raw, None, change)
    }
    fn category_panel(
        &self,
        folder: &str,
        raw: &[u8],
        flags: Option<crate::sync::Flags>,
        change: Option<Change>,
    ) -> Option<Panel> {
        if !self.client.unlocked() {
            return None;
        }
        if folder.is_empty() || raw.is_empty() {
            return None;
        }
        // Bind edits to the account and exact message, even for shared folders
        // with the same UID and a matching profile revision.
        let key = self.category_key(raw)?;
        // A fresh account needs neither MIME re-parsing nor tokenization to
        // offer its first manual label. Never create a profile just by reading.
        let mut path = self.client.vault_path().as_os_str().to_owned();
        path.push(".categories");
        if change.is_none() && !std::path::Path::new(&path).try_exists().ok()? {
            return self.client.unlocked().then_some(Panel {
                batch: self.batch_state(&key, folder, None)?,
                key,
                revision: 0,
                categories: vec![],
                label: None,
                suggestion: None,
                rules: vec![],
                trial: None,
                trial_index: None,
                automation: Default::default(),
            });
        }
        let mut f = Facts::new(folder, raw)?;
        f.flags = flags;
        let trial_index = match change.as_ref().map(|c| &c.edit) {
            Some(Edit::TestReplacement { index, .. }) => Some(*index),
            _ => None,
        };
        let features = f.features();
        let write = change.as_ref().is_some_and(|c| {
            !matches!(c.edit, Edit::Preview { .. } | Edit::TestReplacement { .. })
        });
        let selection = match change.as_ref().map(|c| &c.edit) {
            Some(Edit::Select { selected }) => Some(report::Selection::Set(*selected)),
            Some(Edit::ClearBatch) => Some(report::Selection::Clear),
            _ => None,
        };
        let automatic = match change.as_ref().map(|c| &c.edit) {
            Some(Edit::Automatic { index, enabled }) => Some((Some(*index), *enabled)),
            Some(Edit::StopAll) => Some((None, false)),
            _ => None,
        };
        let (profile, trial) = self.profile(
            write && selection.is_none() && automatic.is_none(),
            |profile| match change {
                Some(c) => profile.apply(&key, &features, c),
                None => Some(None),
            },
        )?;
        let automation = self.automation(&profile, automatic)?;
        let batch = self.batch_state(&key, folder, selection.map(|op| (op, &f)))?;
        let categories = profile.categories();
        let label = profile
            .samples
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.label.clone());
        let suggestion = if label.is_none() {
            bayes::Model::fit(&profile.samples, &categories)?.predict(&features)
        } else {
            None
        };
        let category = label
            .as_deref()
            .or_else(|| suggestion.as_ref().map(|s| s.name.as_str()));
        let rules = preview::evaluate(&profile.rules, &f, category);
        let trial = if let Some(rule) = trial {
            // Keep the saved list intact and test the proposed rule in place.
            let mut prefix = profile.rules;
            if let Some(index) = trial_index {
                prefix.truncate(index);
            }
            prefix.push(rule);
            preview::evaluate(&prefix, &f, category).pop()
        } else {
            None
        };
        self.client.unlocked().then_some(Panel {
            key,
            batch,
            automation,
            revision: profile.revision,
            categories,
            label,
            suggestion,
            rules,
            trial,
            trial_index,
        })
    }
}

#[cfg(test)]
mod tests;
