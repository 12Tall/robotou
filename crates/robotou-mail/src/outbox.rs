//! One-shot SMTP intents. Dispatch requires a live timer or a reviewed schedule.
//! Encrypted records survive a crash, but never constitute retry authority.
use crate::{
    offline::{Edit, Local, Owner},
    scheduler::{Alarm, Due},
    Account, Draft, Reply,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

// Also invalidate on filesystems with coarse timestamp precision.
static WRITES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Scheduled,
    UndoWait,
    Ready,
    Dispatching,
    Succeeded,
    DefinitivelyRejected,
    Unknown,
    Canceled,
    NeedsReview,
}
use Phase::*;
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum CopyStatus {
    Failed,
    Unknown,
}
#[derive(Clone, Serialize)]
pub struct Status {
    pub id: String,
    pub phase: Phase,
    pub seconds: u64,
    pub copy: Option<CopyStatus>,
}
#[derive(Serialize, Deserialize)]
struct Frozen {
    #[serde(default)]
    display_name: String,
    smtp: crate::net::Server,
    from: String,
    recipients: Vec<String>,
    sent: Option<String>,
    raw: String,
    edit: Edit,
}
#[derive(Serialize, Deserialize)]
struct Row {
    #[serde(default)]
    invitation: bool,
    owner: Owner,
    id: String,
    revision: u64,
    subject: String,
    phase: Phase,
    copy: Option<CopyStatus>,
    frozen: Option<Frozen>,
    #[serde(default)]
    due: Option<Due>,
    #[serde(default)]
    confirmed_at: Option<i64>,
    #[serde(default)]
    orphan: bool,
}
#[derive(Serialize)]
pub struct Entry {
    pub invitation: bool,
    #[serde(flatten)]
    pub status: Status,
    pub subject: String,
    pub revision: u64,
    pub due: Option<Due>,
    pub confirmed_at: Option<i64>,
    pub orphan: bool,
    pub from: String,
}

pub(crate) struct Envelope {
    pub raw: Zeroizing<Vec<u8>>,
    pub recipients: Vec<String>,
    pub sent: Option<String>,
    pub to: String,
    pub cc: String,
}
struct Live {
    invitation: bool,
    id: String,
    local: Arc<Local>,
    deadline: Instant,
    phase: Mutex<Phase>,
    scheduled: Option<(u64, Option<crate::scheduler::Automatic>)>,
}
static LIVE: Mutex<Vec<Weak<Live>>> = Mutex::new(vec![]);
// Never retain a key, message, address or transport error to reconcile a
// late acknowledgement. A crash here leaves the encrypted marker unknown.
type Outcome = (Phase, Option<CopyStatus>);
static LATE: Mutex<Vec<(String, Outcome)>> = Mutex::new(vec![]);

#[derive(Clone)]
pub struct Receipt(Arc<Live>);
impl Receipt {
    pub fn id(&self) -> &str {
        &self.0.id
    }
    pub fn status(&self) -> Status {
        self.at(Instant::now())
    }
    fn at(&self, now: Instant) -> Status {
        let mut phase = *self.0.phase.lock().unwrap();
        let wait = self.0.deadline.saturating_duration_since(now);
        if phase == UndoWait && wait.is_zero() {
            phase = Ready;
        }
        Status {
            id: self.id().into(),
            phase,
            seconds: wait.as_millis().div_ceil(1000) as u64,
            copy: None,
        }
    }
    pub(crate) fn scheduled(&self) -> bool {
        self.0.scheduled.is_some()
    }
    // Credentials may require a blocking OAuth refresh. A schedule must
    // still be current immediately before the first SMTP operation.
    pub(crate) fn may_send(&self, account: &Account) -> bool {
        if self.0.invitation {
            return self.0.local.invitation_current(self.id(), account);
        }
        let Some((_, automatic)) = self.0.scheduled else {
            return true;
        };
        let client = &self.0.local.client;
        client.accounts().is_some_and(|accounts| {
            accounts.iter().any(|a| {
                Owner::from(a) == Owner::from(account)
                    && a.smtp == account.smtp
                    && a.display_name == account.display_name
            })
        }) && self.0.deadline.elapsed() < Duration::from_secs(5)
            && automatic.is_none_or(|alarm| alarm.timely())
            && client.unlocked()
    }
    pub(crate) fn stopped(&self) -> Reply {
        let mut phase = self.0.phase.lock().unwrap();
        let detail = if *phase == Canceled {
            "send canceled"
        } else {
            *phase = NeedsReview;
            "check outbox before sending"
        };
        Reply::Failed {
            request: crate::Request::Send {
                draft: Draft::default(),
                sent: None,
            },
            error: crate::MailError::Smtp(detail.into()),
        }
    }
    pub(crate) fn wait(&self) -> bool {
        loop {
            if !self.0.local.client.unlocked() {
                return false;
            }
            match self.status().phase {
                UndoWait => std::thread::sleep(Duration::from_millis(40)),
                Ready => return true,
                _ => return false,
            }
        }
    }
    pub(crate) fn admit(&self, account: &Account, now: Instant) -> Option<Envelope> {
        if self.at(now).phase != Ready {
            return None;
        }
        let local = &self.0.local;
        let envelope = local.rows(true, |rows| {
            let r = local.row(rows, self.id())?;
            if let Some((rev, auto)) = self.0.scheduled {
                if r.revision != rev || !r.changeable() || r.orphan {
                    return None;
                }
                if now.saturating_duration_since(self.0.deadline) > Duration::from_secs(5)
                    || auto.is_some_and(|alarm| {
                        r.phase != Scheduled
                            || r.due.as_ref().map(|d| d.utc) != Some(alarm.utc)
                            || !alarm.timely()
                    })
                    || !r.matches(account)
                    || !local.client.accounts()?.iter().any(|a| r.matches(a))
                {
                    return None;
                }
            } else if r.phase != UndoWait {
                return None;
            }
            let f = r.frozen.as_ref()?;
            if f.smtp != account.smtp
                || f.from != account.address
                || r.owner != Owner::from(account)
            {
                return None;
            }
            r.phase = Dispatching;
            r.revision += 1;
            Some(Envelope {
                raw: Zeroizing::new(STANDARD.decode(&f.raw).ok()?),
                recipients: f.recipients.clone(),
                sent: f.sent.clone(),
                to: f.edit.to.clone(),
                cc: f.edit.cc.clone(),
            })
        })?;
        *self.0.phase.lock().unwrap() = Dispatching;
        if !local.client.unlocked() {
            if self.scheduled() {
                self.finish(&self.stopped());
            }
            return None;
        }
        Some(envelope)
    }
    pub(crate) fn finish(&self, reply: &Reply) {
        let result = match reply {
            Reply::Sent { not_kept } => (
                Succeeded,
                not_kept.as_ref().map(|e| {
                    if e.is_unknown_outcome() {
                        CopyStatus::Unknown
                    } else {
                        CopyStatus::Failed
                    }
                }),
            ),
            Reply::Failed { error, .. } if !error.is_unknown_outcome() => (
                if self.scheduled() {
                    NeedsReview
                } else {
                    DefinitivelyRejected
                },
                None,
            ),
            _ => (Unknown, None),
        };
        if self.0.local.record(self.id(), result).is_none() {
            LATE.lock().unwrap().push((self.id().into(), result));
        }
        *self.0.phase.lock().unwrap() = result.0;
    }
}

impl Local {
    /// An opaque change hint, never used as authorization.
    pub fn outbox_version(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        self.client.stamps().hash(&mut h);
        WRITES.load(Ordering::Acquire).hash(&mut h);
        h.finish()
    }
    fn rows<T>(&self, write: bool, apply: impl FnOnce(&mut Vec<Row>) -> Option<T>) -> Option<T> {
        let result = self.records(
            "outbox",
            "RTO-OUTBOX-1\n",
            "robotou/mail/outbox/v1",
            write,
            apply,
        )?;
        if write {
            WRITES.fetch_add(1, Ordering::Release);
        }
        Some(result)
    }
    fn row<'a>(&self, rows: &'a mut [Row], id: &str) -> Option<&'a mut Row> {
        rows.iter_mut()
            .find(|r| r.owner == self.owner && r.id == id)
    }
    fn live(&self, id: &str) -> Option<Receipt> {
        LIVE.lock()
            .ok()?
            .iter()
            .filter_map(Weak::upgrade)
            .find(|x| {
                x.id == id
                    && x.local.owner == self.owner
                    && x.local.client.same_session(&self.client)
                    && x.local.client.unlocked()
            })
            .map(Receipt)
    }
    pub(crate) fn prepare(
        self: &Arc<Self>,
        account: &Account,
        draft: &Draft,
        sent: Option<String>,
        delay: Option<u8>,
    ) -> Option<Receipt> {
        let seconds = match delay {
            Some(n @ 0..=30) => n,
            None => self.undo_seconds()?,
            _ => return None,
        };
        let id = self.freeze(account, draft, sent, None, false)?;
        self.ticket(id, seconds, None, false)
    }
    pub(crate) fn prepare_invitation(
        self: &Arc<Self>,
        account: &Account,
        response: crate::calendar::Response,
        sent: Option<String>,
    ) -> Option<Receipt> {
        if response.sender() != account.address {
            return None;
        }
        let seconds = self.undo_seconds()?;
        let id = self.freeze(account, &response.draft, sent, None, true)?;
        if response.reserve(self, &id).is_none() {
            self.undo(&id)?;
            self.forget_send(&id)?;
            return None;
        }
        self.ticket(id, seconds, None, true)
    }
    // The receiving account may differ from the selected sending identity.
    pub(crate) fn invite_status(&self, id: &str) -> Option<Status> {
        self.rows(false, |rows| {
            let r = rows.iter().find(|r| r.invitation && r.id == id)?;
            if let Some(live) = LIVE
                .lock()
                .ok()?
                .iter()
                .filter_map(Weak::upgrade)
                .find(|l| {
                    l.id == id
                        && l.local.client.same_session(&self.client)
                        && l.local.owner == r.owner
                })
            {
                if matches!(r.phase, UndoWait | Dispatching) {
                    return Some(Receipt(live).status());
                }
            }
            Some(Status {
                id: id.into(),
                phase: match r.phase {
                    UndoWait => NeedsReview,
                    Dispatching => Unknown,
                    other => other,
                },
                seconds: 0,
                copy: r.copy,
            })
        })
    }
    fn freeze(
        &self,
        account: &Account,
        draft: &Draft,
        sent: Option<String>,
        due: Option<Due>,
        invitation: bool,
    ) -> Option<String> {
        if self.owner != Owner::from(account) {
            return None;
        }
        if draft.subject.contains(['\r', '\n'])
            || [
                &draft.to,
                &draft.cc,
                &draft.bcc,
                &account.address,
                &account.display_name,
            ]
            .iter()
            .any(|s| s.contains(['\r', '\n']))
            || draft
                .references
                .iter()
                .chain(draft.in_reply_to.iter())
                .any(|s| s.contains(['\r', '\n']))
        {
            return None;
        }
        let edit = Edit::capture(draft)?;
        if !edit.valid() {
            return None;
        }
        let draft = edit.into_draft()?;
        let recipients = draft.recipients().ok()?;
        let raw = Zeroizing::new(draft.build(&account.display_name, &account.address).ok()?);
        if raw.len() > 22 * 1024 * 1024 {
            return None;
        }
        let id = robotou_core::capability::random_text(18);
        let frozen = Frozen {
            display_name: account.display_name.clone(),
            smtp: account.smtp.clone(),
            from: account.address.clone(),
            recipients,
            sent,
            raw: STANDARD.encode(&*raw),
            edit: Edit::capture(&draft)?,
        };
        self.rows(true, |rows| {
            let now = chrono::Utc::now().timestamp();
            if due.as_ref().is_some_and(|d| !d.valid(now)) {
                return None;
            }
            while rows.len() >= 128 {
                let at = rows.iter().rposition(|r| r.phase == Succeeded)?;
                rows.remove(at);
            }
            rows.insert(
                0,
                Row {
                    invitation,
                    owner: self.owner.clone(),
                    id: id.clone(),
                    revision: 1,
                    phase: if due.is_some() { Scheduled } else { UndoWait },
                    confirmed_at: due.as_ref().map(|_| now),
                    due,
                    orphan: false,
                    copy: None,
                    subject: draft.subject,
                    frozen: Some(frozen),
                },
            );
            Some(())
        })?;
        Some(id)
    }
    fn ticket(
        self: &Arc<Self>,
        id: String,
        seconds: u8,
        scheduled: Option<(u64, Option<crate::scheduler::Automatic>)>,
        invitation: bool,
    ) -> Option<Receipt> {
        let live = Arc::new(Live {
            invitation,
            id,
            local: self.clone(),
            deadline: Instant::now() + Duration::from_secs(seconds.into()),
            scheduled,
            phase: Mutex::new(UndoWait),
        });
        let mut registry = LIVE.lock().ok()?;
        registry.retain(|r| r.strong_count() > 0);
        registry.push(Arc::downgrade(&live));
        Some(Receipt(live))
    }
    fn record(&self, id: &str, result: Outcome) -> Option<()> {
        let invitation = self.rows(true, |rows| {
            let r = self.row(rows, id)?;
            if r.phase != Dispatching {
                return None;
            }
            (r.phase, r.copy) = result;
            r.revision += 1;
            if matches!(r.phase, Succeeded | Unknown) {
                r.frozen = None;
            } else if let Some(f) = r.frozen.as_mut().filter(|_| r.phase != NeedsReview) {
                f.raw.clear();
            }
            Some(r.invitation)
        })?;
        if invitation {
            self.invitation_result(id, result.0, result.1);
        }
        Some(())
    }
    pub fn undo(&self, id: &str) -> Option<()> {
        let invitation = self.rows(true, |rows| {
            let r = self.row(rows, id)?;
            if r.phase != UndoWait {
                return None;
            }
            r.phase = Canceled;
            if let Some(f) = &mut r.frozen {
                f.raw.clear();
            }
            r.revision += 1;
            Some(r.invitation)
        })?;
        if invitation {
            self.invitation_result(id, Canceled, None);
        }
        if let Some(live) = self.live(id) {
            *live.0.phase.lock().unwrap() = Canceled;
        }
        Some(())
    }
    pub fn outbox(&self) -> Option<Vec<Entry>> {
        let late = LATE.lock().ok()?.clone();
        for (id, result) in late {
            if self.record(&id, result).is_some() {
                LATE.lock().ok()?.retain(|(key, _)| key != &id);
            }
        }
        self.rows(false, |rows| {
            Some(
                rows.drain(..)
                    .filter(|r| r.owner == self.owner || r.orphan)
                    .map(|r| {
                        let live = self.live(&r.id);
                        let mut status = Status {
                            id: r.id,
                            phase: r.phase,
                            seconds: 0,
                            copy: r.copy,
                        };
                        match (r.phase, live) {
                            (UndoWait, Some(l)) => status = l.status(),
                            (UndoWait, None) => status.phase = NeedsReview,
                            (Dispatching, None) => status.phase = Unknown,
                            _ => (),
                        }
                        Entry {
                            invitation: r.invitation,
                            status,
                            subject: r.subject,
                            revision: r.revision,
                            due: r.due,
                            orphan: r.orphan,
                            from: r
                                .frozen
                                .as_ref()
                                .map(|f| f.from.clone())
                                .unwrap_or_default(),
                            confirmed_at: r.confirmed_at,
                        }
                    })
                    .collect(),
            )
        })
    }
    pub fn send_status(&self, id: &str) -> Option<Status> {
        if !self.client.unlocked() {
            return None;
        }
        if let Some(l) = self.live(id) {
            let s = l.status();
            if matches!(s.phase, UndoWait | Ready | Dispatching) {
                return Some(s);
            }
        }
        self.outbox()?
            .into_iter()
            .find(|e| e.status.id == id)
            .map(|e| e.status)
    }
    pub fn outbox_edit(&self, id: &str) -> Option<Edit> {
        self.rows(false, |rows| {
            let r = self.row(rows, id)?;
            if r.invitation || r.orphan || !matches!(r.phase, Canceled | DefinitivelyRejected) {
                return None;
            }
            Some(r.frozen.take()?.edit)
        })
    }
    pub fn forget_send(&self, id: &str) -> Option<()> {
        self.rows(true, |rows| {
            let i = rows.iter().position(|r| {
                (r.owner == self.owner || r.orphan)
                    && r.id == id
                    && matches!(r.phase, Canceled | DefinitivelyRejected | Succeeded)
            })?;
            rows.remove(i);
            Some(())
        })
    }
}

impl Row {
    fn matches(&self, a: &Account) -> bool {
        self.owner == Owner::from(a)
            && self.frozen.as_ref().is_some_and(|f| {
                f.smtp == a.smtp && f.from == a.address && f.display_name == a.display_name
            })
    }
    fn changeable(&self) -> bool {
        self.due.is_some() && matches!(self.phase, Scheduled | NeedsReview)
    }
}
impl Local {
    pub(crate) fn schedule(
        &self,
        account: &Account,
        draft: &Draft,
        sent: Option<String>,
        due: Due,
    ) -> Option<String> {
        self.freeze(account, draft, sent, Some(due), false)
    }
    pub fn review_account(&self, accounts: &[Arc<Local>]) -> Option<String> {
        self.rows(false, |rows| {
            let r = rows
                .iter()
                .find(|r| r.due.is_some() && r.phase == NeedsReview)?;
            Some(
                accounts
                    .iter()
                    .find(|l| l.owner == r.owner || r.orphan)?
                    .address()
                    .to_string(),
            )
        })
    }
    pub(crate) fn alarms(&self) -> Option<Vec<Alarm>> {
        self.rows(false, |rows| {
            let mut alarms = vec![];
            let mut accounts = None;
            for r in rows.iter().filter(|r| r.changeable() && !r.orphan) {
                if accounts.is_none() {
                    accounts = Some(self.client.accounts()?);
                }
                alarms.push(Alarm {
                    owner: r.owner.clone(),
                    id: r.id.clone(),
                    revision: r.revision,
                    utc: r.due.as_ref()?.utc,
                    orphan: !accounts.as_ref()?.iter().any(|a| r.matches(a)),
                    review: r.phase == NeedsReview,
                });
            }
            Some(alarms)
        })
    }
    pub(crate) fn pending(&self, id: &str, rev: u64) -> bool {
        LIVE.lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|l| {
                l.id == id
                    && l.scheduled.is_some_and(|(r, _)| r == rev)
                    && self.client.same_session(&l.local.client)
            })
    }
    pub(crate) fn mark_review(&self, a: &Alarm) -> Option<()> {
        self.rows(true, |rows| {
            let r = rows
                .iter_mut()
                .find(|r| r.id == a.id && r.revision == a.revision && r.changeable())?;
            r.phase = NeedsReview;
            r.orphan = a.orphan;
            r.revision += 1;
            Some(())
        })
    }
    pub(crate) fn scheduled_ticket(
        self: &Arc<Self>,
        id: &str,
        rev: u64,
        auto: Option<crate::scheduler::Automatic>,
    ) -> Option<Receipt> {
        if self.pending(id, rev) {
            return None;
        }
        if auto.is_none() {
            self.rows(false, |rows| {
                let r = self.row(rows, id)?;
                (r.changeable() && !r.orphan && r.revision == rev).then_some(())
            })?;
        }
        self.ticket(id.into(), 0, Some((rev, auto)), false)
    }
    pub fn change_schedule(&self, id: &str, rev: u64, due: Option<Due>) -> Option<()> {
        self.rows(true, |rows| {
            let r = rows.iter_mut().find(|r| {
                r.id == id
                    && r.revision == rev
                    && r.changeable()
                    && (r.owner == self.owner || r.orphan)
            })?;
            if let Some(d) = due {
                let now = chrono::Utc::now().timestamp();
                if !d.valid(now)
                    || r.orphan
                    || !self.client.accounts()?.iter().any(|a| r.matches(a))
                {
                    return None;
                }
                r.confirmed_at = Some(now);
                r.due = Some(d);
                r.phase = Scheduled;
            } else {
                r.phase = Canceled;
                r.frozen.as_mut()?.raw.clear();
            }
            r.revision += 1;
            Some(())
        })
    }
    pub fn export_orphan(&self, id: &str, rev: u64) -> Option<Zeroizing<Vec<u8>>> {
        self.rows(false, |rows| {
            let r = rows
                .iter()
                .find(|r| r.orphan && r.changeable() && r.id == id && r.revision == rev)?;
            Some(Zeroizing::new(
                STANDARD.decode(&r.frozen.as_ref()?.raw).ok()?,
            ))
        })
    }
}

#[cfg(test)]
mod tests;
