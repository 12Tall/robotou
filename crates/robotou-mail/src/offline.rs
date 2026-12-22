//! Opt-in, disposable, read-only Mail snapshots. No SMTP/IMAP credentials,
//! remote operations or draft recovery in the disposable catalog.
//! The worker serializes both Mail panes; queries never become IMAP searches.
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock, Weak};

use robotou_otp::{ente, Keyring, SealKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::message::Message;
use crate::{Account, MailError, Reply, Request, SearchFilter, Summary};

const MAX_FOLDERS: usize = 12;
const MAX_ROWS: usize = 200;
const MAX_BODY: usize = 256 * 1024;
const MAX_PLAIN: usize = 4 * 1024 * 1024;
const MAX_FILE: u64 = 6 * 1024 * 1024;
const PURPOSE: &str = "robotou/mail/offline/v1";

/// Excludes passwords, OAuth tokens, SMTP settings and mutable display names.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    address: String,
    login: String,
    server: crate::net::Server,
}
impl From<&Account> for Owner {
    fn from(a: &Account) -> Self {
        Self {
            address: a.address.clone(),
            login: a.login.clone(),
            server: a.imap.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Store {
    purpose: String,
    vault: PathBuf,
    enabled: Vec<Owner>,
    folders: Vec<Folder>,
}

#[derive(Serialize, Deserialize)]
struct Folder {
    owner: Owner,
    name: String,
    epoch: u32,
    total: u32,
    synced: i64,
    #[serde(default)]
    high_uid: u32,
    #[serde(default)]
    unread: Option<u32>,
    rows: Vec<Row>,
}

#[derive(Serialize, Deserialize)]
struct Row {
    // Optional accelerator, sealed in the same transaction as its source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    grams_v1: Vec<u64>,
    #[serde(skip)]
    folded: OnceLock<index::Fields>,
    summary: Summary,
    body: Option<Body>,
    #[serde(default)]
    blob: Option<blobs::Blob>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Body {
    pub participants: String,
    pub text: String,
}
impl Body {
    fn new(msg: &Message) -> Option<Self> {
        if msg.text.len() > MAX_BODY {
            return None;
        }
        let mut participants = String::new();
        for addr in msg
            .from
            .iter()
            .chain(&msg.to)
            .chain(&msg.cc)
            .chain(&msg.bcc)
        {
            if participants.len() + addr.name.len() + addr.address.len() + 4 > 16 * 1024 {
                return None;
            }
            if !participants.is_empty() {
                participants.push_str(", ")
            }
            participants.push_str(&addr.shown());
        }
        Some(Self {
            participants,
            text: msg.text.clone(),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub folder: String,
    pub epoch: u32,
    pub uid: u32,
}

#[derive(Serialize)]
pub struct Hit {
    #[serde(skip)]
    pub owner: Owner,
    pub account: String,
    pub epoch: u32,
    pub complete: bool,
    pub attachments: Vec<String>,
    pub folder: String,
    pub summary: Summary,
    pub body: Option<Body>,
    pub synced: i64,
}
impl Hit {
    pub fn synced_utc(&self) -> String {
        chrono::DateTime::from_timestamp(self.synced, 0)
            .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_default()
    }
}
#[derive(Default)]
pub struct Results {
    pub enabled: bool,
    pub headers: usize,
    pub bodies: usize,
    /// Sum for cached folders only, not an account-wide total.
    pub known: u64,
    pub hits: Vec<Hit>,
    pub matches: usize,
    pub page: usize,
    pub previous: Option<Cursor>,
    pub next: Option<Cursor>,
    pub stale: bool,
    pub folders: Vec<String>,
    pub bytes: u64,
    pub raw: Option<Vec<u8>>,
}

pub enum Action {
    Keep(Identity, Vec<u8>),
    Raw(Identity),
    Search(SearchFilter),
    Page(Query),
    Enable,
    Disable,
}

enum Update {
    Page(String, u32, u32, Vec<Summary>, Option<u32>, Option<u32>),
    Read(String, u32, u32, Body, bool),
    Epoch(String, u32),
    Forget(String),
    Remove(String, u32, Vec<u32>),
    Flag(String, u32, Vec<u32>, String, bool),
    Folders(Vec<String>),
    AccountRemoved(String),
}

impl Update {
    fn observe(r: &Reply) -> Option<Self> {
        Some(match r {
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
            }
            | Reply::Older {
                folder,
                epoch: uid_validity,
                total,
                messages,
                ..
            } => {
                let anchor = if let Reply::Older { before, .. } = r {
                    Some(*before)
                } else {
                    None
                };
                if *uid_validity == 0 {
                    return Some(Self::Forget(folder.clone()));
                }
                let mut rows = Vec::new();
                let mut budget = 512 * 1024_usize;
                for m in messages.iter().take(MAX_ROWS) {
                    let size = m.subject.len()
                        + m.from.len()
                        + m.references.iter().map(String::len).sum::<usize>()
                        + [&m.message_id, &m.in_reply_to, &m.preview.text]
                            .into_iter()
                            .flatten()
                            .map(String::len)
                            .sum::<usize>();
                    if size > budget || m.uid == 0 {
                        continue;
                    }
                    budget -= size;
                    rows.push(m.clone());
                }
                Self::Page(folder.clone(), *uid_validity, *total, rows, anchor, None)
            }
            Reply::Folders(folders) => {
                Self::Folders(folders.iter().map(|f| f.name.clone()).collect())
            }
            Reply::Search {
                folder,
                uid_validity,
                ..
            } => Self::Epoch(folder.clone(), *uid_validity),
            Reply::Read {
                folder,
                uid_validity: Some(v),
                uid,
                message,
                ..
            } => match Body::new(message) {
                Some(body) => Self::Read(folder.clone(), *v, *uid, body, true),
                None => Self::Epoch(folder.clone(), *v),
            },
            Reply::FolderEmptied { folder, .. } => Self::Forget(folder.clone()),
            Reply::Done(Request::SetFlag {
                folder,
                uid_validity,
                uids,
                flag,
                on,
                ..
            }) => Self::Flag(
                folder.clone(),
                *uid_validity,
                uids.clone(),
                flag.clone(),
                *on,
            ),
            Reply::Done(
                Request::Move {
                    folder,
                    uid_validity,
                    uids,
                    ..
                }
                | Request::Delete {
                    folder,
                    uid_validity,
                    uids,
                    ..
                },
            ) => Self::Remove(folder.clone(), *uid_validity, uids.clone()),
            Reply::Done(r)
            | Reply::Failed {
                request: r,
                error: MailError::UnknownOutcome { .. } | MailError::MailboxChanged,
            } => match r {
                Request::Move { folder, .. }
                | Request::Delete { folder, .. }
                | Request::SetFlag { folder, .. } => Self::Forget(folder.clone()),
                Request::RenameFolder { from, .. } => Self::Forget(from.clone()),
                Request::DeleteFolder { name } | Request::CreateFolder { name } => {
                    Self::Forget(name.clone())
                }
                Request::EmptyFolder { folder }
                | Request::Read { folder, .. }
                | Request::Peek { folder, .. } => Self::Forget(folder.clone()),
                _ => return None,
            },
            _ => return None,
        })
    }
}

impl Store {
    fn apply(&mut self, owner: &Owner, update: Update) -> bool {
        if let Update::AccountRemoved(address) = update {
            let before = self.enabled.len();
            self.enabled
                .retain(|a| !a.address.eq_ignore_ascii_case(&address));
            self.folders
                .retain(|f| !f.owner.address.eq_ignore_ascii_case(&address));
            return before != self.enabled.len();
        }
        if !self.enabled.contains(owner) {
            return false;
        }
        if let Update::Folders(names) = update {
            let before = self.folders.len();
            self.folders
                .retain(|f| &f.owner != owner || names.contains(&f.name));
            return before != self.folders.len();
        }
        let name = match &update {
            Update::Read(n, ..)
            | Update::Page(n, ..)
            | Update::Forget(n)
            | Update::Remove(n, ..)
            | Update::Flag(n, ..)
            | Update::Epoch(n, _) => n,
            _ => unreachable!(),
        };
        let at = self
            .folders
            .iter()
            .position(|f| &f.owner == owner && &f.name == name);
        if let Update::Page(name, epoch, total, mut rows, anchor, unread) = update {
            // A later page must extend a known cursor in the same mailbox.
            // Never replace a newer mailbox generation with a late page.
            if let Some(before) = anchor {
                let Some(f) = at.map(|i| &self.folders[i]).filter(|f| f.epoch == epoch) else {
                    return false;
                };
                let Some(pos) = f.rows.iter().position(|r| r.summary.uid == before) else {
                    return false;
                };
                if pos + 1 >= MAX_ROWS
                    || rows.iter().any(|r| r.uid >= before)
                    || rows.windows(2).any(|pair| pair[0].uid <= pair[1].uid)
                {
                    return false;
                }
                rows.splice(0..0, f.rows[..=pos].iter().map(|r| r.summary.clone()));
            }
            let previous = at
                .map(|i| self.folders.remove(i))
                .filter(|f| f.epoch == epoch);
            // As for the live list, preserve older rows only across verified overlap.
            if let (Some(f), Some(last)) = (&previous, rows.last()) {
                if let Some(pos) = f.rows.iter().position(|r| r.summary.uid == last.uid) {
                    rows.extend(f.rows[pos + 1..].iter().map(|r| r.summary.clone()));
                }
            }
            rows.truncate(MAX_ROWS.min(total as usize));
            // History never moves the arrival watermark or makes a stale
            // unread count appear freshly checked.
            let prior = previous.as_ref();
            let prev_high = prior.map_or(0, |f| f.high_uid);
            let (high_uid, synced, unread) = if anchor.is_some() {
                let f = prior.expect("validated history anchor");
                (prev_high, f.synced, f.unread.filter(|_| f.total == total))
            } else {
                (
                    prev_high.max(rows.iter().map(|r| r.uid).max().unwrap_or(0)),
                    chrono::Utc::now().timestamp(),
                    unread,
                )
            };
            let mut old: std::collections::HashMap<_, _> = previous
                .into_iter()
                .flat_map(|f| f.rows)
                .map(|r| (r.summary.uid, (r.summary.size, r.body, r.blob)))
                .collect();
            let mut seen = HashSet::new();
            let rows = rows
                .into_iter()
                .filter(|s| seen.insert(s.uid))
                .map(|summary| {
                    let (body, blob) = old
                        .remove(&summary.uid)
                        .filter(|(size, ..)| *size == summary.size)
                        .map(|(_, b, blob)| (b, blob))
                        .unwrap_or_default();
                    Row {
                        grams_v1: vec![],
                        folded: OnceLock::new(),
                        summary,
                        body,
                        blob,
                    }
                })
                .collect();
            self.folders.insert(
                0,
                Folder {
                    owner: owner.clone(),
                    name,
                    epoch,
                    total,
                    synced,
                    high_uid,
                    unread,
                    rows,
                },
            );
            self.folders.truncate(MAX_FOLDERS);
            return true;
        }
        let Some(i) = at else { return false };
        let f = &mut self.folders[i];
        match update {
            Update::Epoch(_, v) if f.epoch == v => return false,
            Update::Read(_, v, uid, body, mark_seen) if f.epoch == v => {
                let Some(row) = f.rows.iter_mut().find(|r| r.summary.uid == uid) else {
                    return false;
                };
                if mark_seen {
                    f.unread = None;
                }
                row.summary.seen |= mark_seen;
                row.set_body(Some(body));
            }
            Update::Remove(_, v, uids) if f.epoch == v => {
                f.unread = None;
                f.rows.retain(|r| !uids.contains(&r.summary.uid));
                f.total = f.total.saturating_sub(uids.len() as u32);
            }
            Update::Flag(_, v, uids, flag, on) if f.epoch == v => {
                if flag == "\\Seen" {
                    f.unread = None;
                }
                for r in f.rows.iter_mut().filter(|r| uids.contains(&r.summary.uid)) {
                    match flag.as_str() {
                        "\\Seen" => r.summary.seen = on,
                        "\\Flagged" => r.summary.flagged = on,
                        _ => return false,
                    }
                }
            }
            _ => {
                self.folders.remove(i);
            }
        }
        true
    }
}

mod index;
pub use index::{Cursor, Query, Scope, PAGE_SIZE};
mod blobs;
pub use blobs::{CACHE_BYTES, MAX_RAW};
mod disk;
mod recovery;
pub use disk::{Answer, Client};
pub use recovery::{Edit, Listing, Local, Revision};
#[cfg(test)]
mod tests;

impl Client {
    pub(crate) fn vault_path(&self) -> &std::path::Path {
        &self.vault
    }
    pub(crate) fn with_session_key<T>(
        &self,
        apply: impl FnOnce(&SealKey) -> Option<T>,
    ) -> Option<T> {
        let (unlocked, generation) = self.ring.upgrade()?.get();
        if generation != self.generation {
            return None;
        }
        let result = apply(&unlocked?.key)?;
        self.unlocked().then_some(result)
    }
    pub(crate) fn accounts(&self) -> Option<Vec<Account>> {
        let (unlocked, generation) = self.ring.upgrade()?.get();
        if generation != self.generation {
            return None;
        }
        crate::Vault::accounts_with_key(&self.vault, &unlocked?.key)
    }
    pub(crate) fn stamps(&self) -> [Option<std::time::SystemTime>; 2] {
        let mut outbox = self.vault.as_os_str().to_owned();
        outbox.push(".outbox");
        [&self.vault, &PathBuf::from(outbox)].map(|path| path.metadata().ok()?.modified().ok())
    }
}
impl Local {
    /// An empty profile can still recover mail from deleted accounts.
    pub fn orphaned(ring: &Arc<Keyring>, generation: u64, path: &Path) -> Arc<Self> {
        Arc::new(Self {
            client: Client::new(ring, generation, path),
            feed: Default::default(),
            owner: Owner {
                address: String::new(),
                login: String::new(),
                server: crate::net::Server::new("", 0, Default::default()),
            },
        })
    }
}
