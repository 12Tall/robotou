use super::parse;
use crate::{
    offline::{Local, Owner},
    outbox::{CopyStatus, Phase},
    Account,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Accept,
    Tentative,
    Decline,
}
impl Choice {
    pub fn partstat(self) -> &'static str {
        match self {
            Self::Accept => "ACCEPTED",
            Self::Tentative => "TENTATIVE",
            Self::Decline => "DECLINED",
        }
    }
}
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Event,
    Series,
    Instance,
}
#[derive(Serialize)]
pub struct Person {
    pub name: String,
    pub email: String,
    pub partstat: String,
}
#[derive(Serialize)]
pub struct Event {
    pub title: String,
    pub organizer: String,
    pub attendees: Vec<Person>,
    pub location: String,
    pub uid: String,
    pub sequence: u32,
    pub stamp: String,
    pub start: String,
    pub end: String,
    pub all_day: bool,
    pub method: String,
    pub canceled: bool,
    pub recurrence: String,
    pub recurrence_id: String,
    pub scope: Scope,
    #[serde(skip)]
    pub(super) valid: bool,
    #[serde(skip)]
    pub(super) replyable: bool,
    #[serde(skip)]
    pub(super) calendar: Vec<String>,
}
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Available,
    ReadOnly,
    Stale,
    Canceled,
    Pending,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct History {
    pub id: String,
    pub sender: String,
    pub attendee: String,
    pub choice: Choice,
    pub phase: Phase,
    pub copy: Option<CopyStatus>,
}
#[derive(Serialize)]
pub struct Invitation {
    pub event: Option<Event>,
    pub digest: String,
    pub state: State,
    pub previous: Option<History>,
    #[serde(skip)]
    pub(super) source: Arc<Local>,
}
#[derive(Deserialize, Serialize)]
pub struct Selection {
    pub sender: String,
    pub attendee: String,
    pub alias: bool,
    pub scope: Scope,
    pub choice: Choice,
    pub digest: String,
    pub previous: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    superseded: bool,
    source: Owner,
    organizer: String,
    uid: String,
    instance: String,
    sequence: u32,
    stamp: String,
    digest: String,
    canceled: bool,
    sender: Option<Owner>,
    history: Option<History>,
}
impl Record {
    fn series(&self, source: &Local, e: &Event) -> bool {
        self.source == source.owner
            && self.organizer.eq_ignore_ascii_case(&e.organizer)
            && self.uid == e.uid
    }
    fn matches(&self, source: &Local, e: &Event) -> bool {
        !self.superseded && self.series(source, e) && self.instance == e.recurrence_id
    }
    fn newer(&self, e: &Event) -> bool {
        self.sequence > e.sequence
            || self.sequence == e.sequence && (self.canceled && !e.canceled || self.stamp > e.stamp)
    }
    fn blocked(&self, rows: &[Self]) -> bool {
        self.superseded
            || !self.instance.is_empty()
                && rows.iter().any(|r| {
                    !r.superseded
                        && r.instance.is_empty()
                        && r.source == self.source
                        && r.organizer.eq_ignore_ascii_case(&self.organizer)
                        && r.uid == self.uid
                        && (r.sequence > self.sequence || r.sequence == self.sequence && r.canceled)
                })
    }
}
impl Local {
    fn invites<T>(&self, write: bool, f: impl FnOnce(&mut Vec<Record>) -> Option<T>) -> Option<T> {
        self.records(
            "invitations",
            "RTO-INVITES-1\n",
            "robotou/mail/invitations/v1",
            write,
            f,
        )
    }
    pub fn invitation(self: &Arc<Self>, raw: &[u8]) -> Option<Invitation> {
        let (digest, event) = parse::read(raw)?;
        let mut card = Invitation {
            event,
            digest,
            state: State::ReadOnly,
            previous: None,
            source: self.clone(),
        };
        let Some(e) = card.event.as_ref().filter(|e| e.valid) else {
            return Some(card);
        };
        let seen = self.invites(true, |rows| {
            let at = rows.iter().position(|r| r.matches(self, e));
            if let Some(i) = at {
                let r = &rows[i];
                if r.newer(e)
                    || r.sequence == e.sequence
                        && r.stamp == e.stamp
                        && r.digest != card.digest
                        && !e.canceled
                {
                    return Some((State::Stale, None));
                }
                if r.digest == card.digest && r.blocked(rows) {
                    return Some((State::Stale, None));
                }
                if r.digest == card.digest {
                    return Some((State::Available, r.history.clone()));
                }
            }
            let record = Record {
                superseded: false,
                source: self.owner.clone(),
                organizer: e.organizer.clone(),
                uid: e.uid.clone(),
                instance: e.recurrence_id.clone(),
                sequence: e.sequence,
                stamp: e.stamp.clone(),
                canceled: e.canceled,
                digest: card.digest.clone(),
                sender: None,
                history: None,
            };
            if record.blocked(rows) {
                return Some((State::Stale, None));
            }
            if let Some(i) = at {
                if rows[i].history.is_none() {
                    rows[i] = record;
                    return Some((State::Available, None));
                }
                // Keep the previous operation linked to its own revision.
                rows[i].superseded = true;
            }
            if rows.len() >= 1024 {
                let oldest = rows.iter().position(|r| r.superseded)?;
                rows.remove(oldest);
            }
            rows.push(record);
            Some((State::Available, None))
        });
        if let Some((mut state, mut previous)) = seen {
            if e.canceled {
                state = State::Canceled
            } else if !e.replyable && state == State::Available {
                state = State::ReadOnly
            }
            if let Some(h) = &mut previous {
                if let Some(s) = self.invite_status(&h.id) {
                    h.phase = s.phase;
                    h.copy = s.copy
                }
                if matches!(
                    h.phase,
                    Phase::UndoWait
                        | Phase::Ready
                        | Phase::Dispatching
                        | Phase::NeedsReview
                        | Phase::Unknown
                ) {
                    state = State::Pending
                }
            }
            card.state = state;
            card.previous = previous;
        }
        Some(card)
    }
    pub(crate) fn invitation_current(&self, id: &str, account: &Account) -> bool {
        self.invites(false, |rows| {
            let r = rows
                .iter()
                .find(|r| r.history.as_ref().is_some_and(|h| h.id == id))?;
            let accounts = self.client.accounts()?;
            Some(
                !r.canceled
                    && !r.blocked(rows)
                    && r.sender.as_ref() == Some(&self.owner)
                    && accounts.iter().any(|a| Owner::from(a) == r.source)
                    && accounts
                        .iter()
                        .any(|a| Owner::from(a) == self.owner && account.smtp == a.smtp),
            )
        })
        .unwrap_or(false)
    }
    pub(crate) fn invitation_result(&self, id: &str, phase: Phase, copy: Option<CopyStatus>) {
        let _ = self.invites(true, |rows| {
            let h = rows
                .iter_mut()
                .filter_map(|r| r.history.as_mut())
                .find(|h| h.id == id)?;
            h.phase = phase;
            h.copy = copy;
            Some(())
        });
    }
}
impl Invitation {
    pub(super) fn reserve(&self, sender: &Local, s: &Selection, id: &str) -> Option<()> {
        let e = self.event.as_ref()?;
        if !self.source.client.same_session(&sender.client) || sender.address() != s.sender {
            return None;
        }
        self.source.invites(true, |rows| {
            let index = rows.iter().position(|r| r.matches(&self.source, e))?;
            if rows[index].blocked(rows) {
                return None;
            }
            let r = &mut rows[index];
            if r.canceled
                || r.digest != s.digest
                || r.history.as_ref().map(|h| &h.id) != s.previous.as_ref()
            {
                return None;
            }
            r.sender = Some(sender.owner.clone());
            r.history = Some(History {
                id: id.into(),
                sender: s.sender.clone(),
                attendee: s.attendee.clone(),
                choice: s.choice,
                phase: Phase::UndoWait,
                copy: None,
            });
            Some(())
        })
    }
}
