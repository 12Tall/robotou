//! Session-only authority. The encrypted profile stores receipts, never a grant.
//! Only the account worker calls this, with a fresh INBOX page (not search/history).
use super::*;
use crate::{imap::Imap, MailError, Reply, Request, Summary};
use std::collections::BTreeSet;

const MAX_BATCH: usize = 10;
const MAX_BYTES: u32 = 1024 * 1024;

#[derive(Default)]
pub(crate) struct Live {
    version: u64,
    revision: u64,
    enabled: BTreeSet<usize>,
    floor: Option<(u32, u32)>,
}

#[derive(Serialize, Default)]
pub struct Automation {
    pub enabled: Vec<usize>,
    pub waiting: bool,
    pub history: Vec<Receipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Applied,
    Failed,
    Unknown,
    Skipped,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub epoch: u32,
    pub uid: u32,
    pub index: usize,
    pub revision: u64,
    pub effect: Effect,
    pub destination: String,
    pub outcome: Outcome,
    pub time: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Journal {
    high: Option<(u32, u32)>,
    #[serde(default)]
    moved: Vec<String>,
    history: Vec<Receipt>,
}

impl Live {
    fn reset(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.floor = None;
    }
    fn stop(&mut self) {
        self.enabled.clear();
        self.reset();
    }
}

impl Local {
    /// Emergency stop does not depend on an editor revision or cached MIME.
    pub fn stop_automation(&self) {
        self.feed.automatic.lock().unwrap().stop();
    }

    pub(super) fn automation(
        &self,
        p: &Profile,
        change: Option<(Option<usize>, bool)>,
    ) -> Option<Automation> {
        let mut live = self.feed.automatic.lock().ok()?;
        if live.revision != p.revision {
            live.stop();
            live.revision = p.revision;
        }
        if let Some((index, enable)) = change {
            if let Some(i) = index {
                let r = p.rules.get(i)?;
                if enable {
                    if r.paused || !r.valid() || !self.client.unlocked() {
                        return None;
                    }
                    live.enabled.insert(i);
                } else {
                    live.enabled.remove(&i);
                }
            } else {
                live.enabled.clear();
            }
            live.reset();
        }
        Some(Automation {
            enabled: live.enabled.iter().copied().collect(),
            waiting: !live.enabled.is_empty() && live.floor.is_none(),
            history: p.journal.history.clone(),
        })
    }

    /// Capture before the fetch so a stale response cannot establish a baseline.
    pub(crate) fn automation_token(&self) -> Option<u64> {
        let live = self.feed.automatic.lock().ok()?;
        (!live.enabled.is_empty() && self.client.unlocked()).then_some(live.version)
    }
    fn stop_version(&self, version: u64) {
        if let Ok(mut live) = self.feed.automatic.lock() {
            if live.version == version {
                live.stop();
            }
        }
    }

    pub(crate) fn automate(
        &self,
        imap: &mut Imap,
        version: u64,
        epoch: u32,
        rows: &[Summary],
        total: u32,
        valid: impl Fn() -> bool,
    ) -> Result<bool, MailError> {
        if !valid() || self.automation_token() != Some(version) {
            return Ok(false);
        }
        let result = self.process_arrivals(imap, version, epoch, rows, total, &valid);
        if !matches!(result, Ok(Some(_))) {
            self.stop_version(version);
        }
        result.map(|changed| changed.unwrap_or(false))
    }

    fn process_arrivals(
        &self,
        imap: &mut Imap,
        version: u64,
        epoch: u32,
        rows: &[Summary],
        total: u32,
        valid: &impl Fn() -> bool,
    ) -> Result<Option<bool>, MailError> {
        if epoch == 0 || (rows.is_empty() && total != 0) || rows.iter().any(|m| m.uid == 0) {
            return Ok(None);
        }
        let high = rows.iter().map(|m| m.uid).max().unwrap_or_default();
        let (revision, enabled, floor) = {
            let mut live = self.feed.automatic.lock().unwrap();
            if live.version != version {
                return Ok(None);
            }
            let Some((old, floor)) = live.floor else {
                drop(live);
                let baseline = imap.rule_floor(epoch)?;
                let mut live = self.feed.automatic.lock().unwrap();
                if live.version != version || !valid() {
                    return Ok(None);
                }
                live.floor = Some((epoch, high.max(baseline)));
                return Ok(Some(false));
            };
            if old != epoch {
                return Ok(None);
            }
            live.floor = Some((epoch, high.max(floor)));
            (live.revision, live.enabled.clone(), floor)
        };
        if high <= floor {
            return Ok(Some(false));
        }
        let Some((profile, ())) = self.profile(false, |p| (p.revision == revision).then_some(()))
        else {
            return Ok(None);
        };
        let categories = profile.categories();
        let Some(model) = bayes::Model::fit(&profile.samples, &categories) else {
            return Ok(None);
        };
        let mut fresh: Vec<_> = rows.iter().filter(|r| r.uid > floor).collect();
        fresh.sort_by_key(|r| r.uid);
        fresh.dedup_by_key(|r| r.uid);
        let current = || valid() && self.automation_token() == Some(version);
        let mut changed = false;
        for row in fresh.into_iter().rev().take(MAX_BATCH).rev() {
            if !current() {
                break;
            }
            if row.size == 0 || row.size > MAX_BYTES {
                continue;
            }
            let uid = row.uid;
            let Some((raw, flags)) = imap.rule_message(epoch, uid, row.size)? else {
                continue;
            };
            if !current() {
                break;
            }
            let Some(mut facts) = Facts::new("INBOX", &raw) else {
                continue;
            };
            facts.flags = Some(flags);
            let Some(key) = self.category_key(&raw) else {
                break;
            };
            // Do not move a byte-identical copy back out of Inbox on a new UID.
            if profile.journal.moved.contains(&key) {
                continue;
            }
            let category = profile
                .samples
                .iter()
                .find(|s| s.key == key)
                .map(|s| s.label.clone())
                .or_else(|| model.predict(&facts.features()).map(|s| s.name));
            let mut first = true;
            for &index in &enabled {
                let rule = &profile.rules[index];
                if rule.evaluate(&facts, category.as_deref()) != Verdict::Match {
                    continue;
                }
                if !current() {
                    break;
                }
                let target = if rule.effect == Effect::Move {
                    imap.rule_destination(&rule.destination)?
                } else {
                    None
                };
                imap.require_uid_validity("INBOX", epoch)?;
                if !current() {
                    break;
                }
                // Reserve this UID durably before the first wire operation. A
                // crash or a lost completion leaves Unknown and cannot replay.
                let claimed = self.profile(true, |p| {
                    if p.revision != revision {
                        return None;
                    }
                    let j = &mut p.journal;
                    if first && j.high.is_some_and(|(v, n)| v == epoch && n >= uid) {
                        return None;
                    }
                    if !first && j.high != Some((epoch, uid)) {
                        return None;
                    }
                    if j.moved.contains(&key) {
                        return None;
                    }
                    if rule.effect == Effect::Move && target.is_some() {
                        j.moved.insert(0, key.clone());
                        j.moved.truncate(256);
                    }
                    j.high = Some((epoch, uid));
                    j.history.insert(
                        0,
                        Receipt {
                            epoch,
                            uid,
                            index,
                            revision,
                            effect: rule.effect,
                            destination: rule.destination.clone(),
                            time: chrono::Utc::now().timestamp(),
                            outcome: Outcome::Unknown,
                        },
                    );
                    j.history.truncate(32);
                    Some(())
                });
                if claimed.is_none() || !current() {
                    self.stop_version(version);
                    return Ok(Some(changed));
                }
                first = false;
                let request = match rule.effect {
                    Effect::Move => target.map(|to| Request::Move {
                        ensure_category: false,
                        batch: None,
                        folder: "INBOX".into(),
                        uid_validity: epoch,
                        uids: vec![uid],
                        to,
                        junk: None,
                    }),
                    effect => Some(Request::SetFlag {
                        batch: None,
                        folder: "INBOX".into(),
                        uid_validity: epoch,
                        uids: vec![uid],
                        flag: if effect == Effect::Star {
                            "\\Flagged"
                        } else {
                            "\\Seen"
                        }
                        .into(),
                        on: effect != Effect::Unread,
                    }),
                };
                let result = match &request {
                    Some(Request::SetFlag { flag, on, .. }) => {
                        imap.set_flag("INBOX", uid, flag, *on)
                    }
                    Some(Request::Move { to, .. }) => imap.rule_move(uid, to),
                    _ => Ok(()),
                };
                let outcome = match &result {
                    Err(e) if e.is_connection() || e.is_unknown_outcome() => Outcome::Unknown,
                    Err(_) => Outcome::Failed,
                    Ok(()) if request.is_none() => Outcome::Skipped,
                    Ok(()) => Outcome::Applied,
                };
                let recorded = self
                    .profile(true, |p| {
                        let event = p.journal.history.iter_mut().find(|e| {
                            e.epoch == epoch
                                && e.uid == uid
                                && e.revision == revision
                                && e.index == index
                                && e.outcome == Outcome::Unknown
                        })?;
                        event.outcome = outcome;
                        Some(())
                    })
                    .is_some();
                if let Some(request) = request {
                    if outcome == Outcome::Applied {
                        changed = true;
                        if self.client.unlocked() {
                            self.publish(&Reply::Done(request), None, false);
                        }
                    }
                }
                if !recorded || outcome != Outcome::Applied {
                    self.stop_version(version);
                    result?;
                    return Ok(Some(changed));
                }
                if rule.stop || rule.effect == Effect::Move {
                    break;
                }
            }
        }
        Ok(Some(changed))
    }
}
