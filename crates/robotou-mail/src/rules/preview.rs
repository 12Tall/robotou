//! Declarative previews only. There is deliberately no dispatch path here.
use super::{fold, valid_text, Facts};
use serde::{Deserialize, Serialize};

pub const MAX_CONDITIONS: usize = 8;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum MatchField {
    Category,
    From,
    To,
    Cc,
    Subject,
    Body,
    ListId,
    Folder,
    HasAttachment,
    NoAttachment,
    LargerThan,
    SmallerThan,
    Read,
    Unread,
    Starred,
    Unstarred,
    Answered,
}
impl MatchField {
    pub fn needs_value(self) -> bool {
        !matches!(
            self,
            Self::HasAttachment
                | Self::NoAttachment
                | Self::Read
                | Self::Unread
                | Self::Starred
                | Self::Unstarred
                | Self::Answered
        )
    }
}
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Star,
    Read,
    Unread,
    Move,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub field: MatchField,
    pub value: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    // Preserve the original single-condition representation in sealed profiles.
    pub field: MatchField,
    pub value: String,
    #[serde(default)]
    pub additional: Vec<Condition>,
    #[serde(default)]
    pub any: bool,
    #[serde(default)]
    pub paused: bool,
    pub effect: Effect,
    #[serde(default)]
    pub destination: String,
    #[serde(default)]
    pub stop: bool,
}
#[derive(Serialize, PartialEq, Eq, Debug, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Match,
    Miss,
    Unknown,
    Stopped,
    Paused,
}
#[derive(Serialize)]
pub struct Evaluation {
    pub rule: Rule,
    pub verdict: Verdict,
}

impl Rule {
    pub fn conditions(&self) -> impl Iterator<Item = (MatchField, &str)> {
        std::iter::once((self.field, self.value.as_str()))
            .chain(self.additional.iter().map(|c| (c.field, c.value.as_str())))
    }
    pub(super) fn valid(&self) -> bool {
        self.additional.len() < MAX_CONDITIONS
            && self.conditions().all(|(field, value)| match field {
                MatchField::LargerThan | MatchField::SmallerThan => byte_count(value).is_some(),
                MatchField::Category => valid_text(value, 40),
                _ if field.needs_value() => valid_text(value, 128),
                _ => value.is_empty(),
            })
            && if self.effect == Effect::Move {
                valid_text(&self.destination, 256)
            } else {
                self.destination.is_empty()
            }
    }
    pub(super) fn evaluate(&self, f: &Facts, category: Option<&str>) -> Verdict {
        if self.paused {
            return Verdict::Paused;
        }
        // A definite false decides ALL, a definite true decides ANY. Otherwise
        // unavailable evidence must survive aggregation as unknown.
        let mut unknown = false;
        for (field, value) in self.conditions() {
            match field.test(value, f, category) {
                Some(true) if self.any => return Verdict::Match,
                Some(false) if !self.any => return Verdict::Miss,
                None => unknown = true,
                _ => (),
            }
        }
        if unknown {
            Verdict::Unknown
        } else if self.any {
            Verdict::Miss
        } else {
            Verdict::Match
        }
    }
}

fn byte_count(value: &str) -> Option<u64> {
    if value.len() > 20 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}
impl MatchField {
    fn test(self, value: &str, f: &Facts, category: Option<&str>) -> Option<bool> {
        let query = fold(value);
        Some(match self {
            Self::Category => fold(category?) == query,
            Self::From | Self::To | Self::Cc => {
                let addresses = match self {
                    Self::From => &f.from,
                    Self::To => &f.to,
                    _ => &f.cc,
                };
                addresses.iter().any(|a| a.contains(&query))
            }
            Self::Subject => fold(&f.subject).contains(&query),
            Self::Body => f.body.as_ref()?.contains(&query),
            Self::ListId => f.list_id.contains(&query),
            Self::Folder => fold(&f.folder) == query,
            Self::HasAttachment => f.has_attachment,
            Self::NoAttachment => !f.has_attachment,
            Self::LargerThan => f.bytes > byte_count(value)?,
            Self::SmallerThan => f.bytes < byte_count(value)?,
            Self::Read => f.flags?.seen,
            Self::Unread => !f.flags?.seen,
            Self::Starred => f.flags?.starred,
            Self::Unstarred => !f.flags?.starred,
            Self::Answered => f.flags?.answered,
        })
    }
}

pub(super) fn evaluate(rules: &[Rule], f: &Facts, category: Option<&str>) -> Vec<Evaluation> {
    let mut stopped = false;
    rules
        .iter()
        .map(|rule| {
            let verdict = if stopped {
                Verdict::Stopped
            } else {
                rule.evaluate(f, category)
            };
            stopped |= verdict == Verdict::Match && rule.stop;
            Evaluation {
                rule: rule.clone(),
                verdict,
            }
        })
        .collect()
}
