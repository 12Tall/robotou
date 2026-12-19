//! Counts and arrival baselines shared by subscribers to one account worker.
//! No network or disk access while holding the snapshot lock.
mod flags;
use crate::{offline::Local, Reply, Request, Summary};
pub(crate) use flags::Flags;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

#[derive(Clone, Copy, Serialize, Default, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Manual,
    Idle,
    Polling,
    Reconnecting,
}

#[derive(Clone, Default, Debug, Serialize, PartialEq, Eq)]
pub struct Count {
    pub epoch: u32,
    pub total: u32,
    pub unread: Option<u32>,
    pub checked: i64,
    #[serde(skip)]
    high: Option<u32>,
}

#[derive(Clone, Default, Serialize)]
pub struct Snapshot {
    pub revision: u64,
    pub mode: Mode,
    pub folders: BTreeMap<String, Count>,
    /// Monotonic within this unlock. A new subscriber starts silently.
    pub arrivals: u64,
    pub pushes: u64,
}

fn name(folder: &str) -> &str {
    if folder.eq_ignore_ascii_case("INBOX") {
        "INBOX"
    } else {
        folder
    }
}

impl Snapshot {
    pub fn folder(&self, folder: &str) -> Option<&Count> {
        self.folders.get(name(folder))
    }

    fn record(
        &mut self,
        folder: &str,
        epoch: u32,
        total: u32,
        unread: Option<u32>,
        rows: Option<&[Summary]>,
    ) {
        let folder = name(folder);
        // Keep the mailbox currently in use and always retain Inbox.
        if self.folders.len() >= 128 && !self.folders.contains_key(folder) {
            if let Some(old) = self
                .folders
                .iter()
                .filter(|(k, _)| *k != "INBOX")
                .min_by_key(|(_, v)| v.checked)
                .map(|(k, _)| k.clone())
            {
                self.folders.remove(&old);
            }
        }
        let count = self.folders.entry(folder.into()).or_default();
        let mut high = count.high.filter(|_| count.epoch == epoch);
        if let Some(rows) = rows.filter(|_| epoch != 0 && folder == "INBOX") {
            if rows.is_empty() && total > 0 {
                high = None;
            } else {
                if let Some(previous) = high {
                    let fresh = rows
                        .iter()
                        .filter(|m| !m.seen && m.uid > previous)
                        .map(|m| m.uid)
                        .collect::<HashSet<_>>();
                    self.arrivals = self.arrivals.saturating_add(fresh.len() as u64);
                }
                high = Some(
                    rows.iter()
                        .map(|m| m.uid)
                        .max()
                        .unwrap_or(0)
                        .max(high.unwrap_or(0)),
                );
            }
        }
        *count = Count {
            epoch,
            total,
            unread: unread.filter(|n| *n <= total),
            checked: chrono::Utc::now().timestamp(),
            high,
        };
    }
    fn invalidate(&mut self, folder: &str) {
        if let Some(c) = self.folders.get_mut(name(folder)) {
            c.unread = None;
        }
    }
}

#[derive(Default)]
pub(crate) struct Feed {
    pub(crate) automatic: Mutex<crate::rules::Live>,
    pub(crate) batch: Mutex<crate::rules::Batch>,
    flags: Mutex<flags::Pages>,
    snapshot: Mutex<Snapshot>,
    writes: Mutex<Vec<crate::offline::Answer>>,
}

impl Local {
    pub(crate) fn observed_flags(&self, id: &crate::offline::Identity) -> Option<Flags> {
        self.feed.flags.lock().ok()?.get(id)
    }
    pub fn take_sync_writes(&self) -> Vec<crate::offline::Answer> {
        std::mem::take(&mut *self.feed.writes.lock().unwrap())
    }

    pub fn sync_snapshot(&self, after: Option<u64>) -> Option<Snapshot> {
        if !self.client.unlocked() {
            return None;
        }
        let snapshot = self.feed.snapshot.lock().unwrap();
        (Some(snapshot.revision) != after).then(|| snapshot.clone())
    }
    pub(crate) fn mode(&self, mode: Mode) {
        let mut s = self.feed.snapshot.lock().unwrap();
        if s.mode != mode {
            s.mode = mode;
            s.revision += 1;
        }
    }
    pub(crate) fn disconnected(&self) {
        let mut s = self.feed.snapshot.lock().unwrap();
        for c in s.folders.values_mut() {
            c.unread = None;
        }
        s.revision += 1;
    }
    pub(crate) fn status(&self, folder: &str, status: Option<(u32, u32, u32)>) {
        let mut s = self.feed.snapshot.lock().unwrap();
        if let Some((epoch, total, n)) = status {
            if s.folder(folder)
                .is_some_and(|c| c.epoch != 0 && c.epoch != epoch)
            {
                // A STATUS from another epoch cannot certify the old page.
                s.invalidate(folder);
            } else {
                s.record(folder, epoch, total, Some(n), None);
            }
        } else {
            s.invalidate(folder);
        }
        s.revision += 1;
    }

    pub(crate) fn publish(&self, reply: &Reply, count: Option<u32>, peek: bool) {
        self.feed.flags.lock().unwrap().observe(reply, peek);
        // Queue pages, reads and mutations in wire order. A delayed UI tick
        // must never reinsert a message already removed by another client.
        let write = if peek {
            self.client.observe_peek(&self.owner, reply)
        } else {
            self.client.observe_counted(&self.owner, reply, count)
        };
        if let Some(rx) = write {
            let mut pending = self.feed.writes.lock().unwrap();
            if pending.len() >= 32 {
                pending.remove(0);
            }
            pending.push(rx);
        }
        if peek && matches!(reply, Reply::Read { .. }) {
            return;
        }
        let mut s = self.feed.snapshot.lock().unwrap();
        match reply {
            Reply::List {
                folder,
                uid_validity,
                total,
                messages,
            }
            | Reply::Inbox {
                folder,
                uid_validity,
                total,
                messages,
                ..
            } => {
                s.record(folder, *uid_validity, *total, count, Some(messages));
                if matches!(reply, Reply::Inbox { push: true, .. }) {
                    s.pushes += 1;
                }
            }
            Reply::Folders(folders) => s
                .folders
                .retain(|k, _| folders.iter().any(|f| name(&f.name) == k)),
            Reply::Read { folder, .. }
            | Reply::FolderEmptied { folder, .. }
            | Reply::DraftSaved { folder, .. } => s.invalidate(folder),
            Reply::Done(Request::SetFlag { folder, flag, .. }) if flag == "\\Seen" => {
                s.invalidate(folder)
            }
            Reply::Done(Request::Move { folder, to, .. }) => {
                s.invalidate(folder);
                s.invalidate(to);
            }
            Reply::Done(Request::Delete { folder, trash, .. }) => {
                s.invalidate(folder);
                if let Some(to) = trash {
                    s.invalidate(to);
                }
            }
            Reply::Done(
                Request::DeleteFolder { name: old } | Request::RenameFolder { from: old, .. },
            ) => {
                s.folders.remove(name(old));
            }
            Reply::Failed { error, .. }
                if error.is_connection()
                    || error.is_unknown_outcome()
                    || matches!(error, crate::MailError::MailboxChanged) =>
            {
                for c in s.folders.values_mut() {
                    c.unread = None;
                }
            }
            _ => return,
        }
        s.revision += 1;
    }
}
