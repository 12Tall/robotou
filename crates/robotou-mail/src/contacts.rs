//! Account-scoped recipient history. Only the account service owns a live
//! index. No key, body, message ID or folder name is stored with contacts.
use crate::{message::Mailbox, offline::Owner, Account};
use robotou_otp::{ente, Keyring, SealKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use zeroize::Zeroizing;

const PURPOSE: &str = "robotou/mail/contacts/v1";
const PREFIX: &str = "RTO-CONTACTS-1\n";
const MAX_FILE: u64 = 32 * 1024 * 1024;
const LIMIT: usize = 10_000;
static WRITES: Mutex<()> = Mutex::new(());

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Contact {
    pub address: String,
    pub name: String,
    pub manual: bool,
    pub pinned: bool,
    pub blocked: bool,
    pub last_seen: i64,
    pub last_used: i64,
    pub use_count: u32,
}

impl Contact {
    fn protected(&self) -> bool {
        self.manual || self.pinned || self.blocked
    }

    fn rank(&self) -> impl Ord + '_ {
        use std::cmp::Reverse;
        (
            self.blocked,
            !self.pinned,
            !self.manual,
            Reverse(self.last_used),
            Reverse(self.use_count),
            Reverse(self.last_seen),
            &self.address,
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Store {
    purpose: String,
    vault: PathBuf,
    owners: Vec<(Owner, Data)>,
}

#[derive(Default, Serialize, Deserialize)]
struct Data {
    paused: bool,
    entries: BTreeMap<String, Contact>,
    forgotten: HashSet<String>,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub learning: bool,
    pub contacts: Vec<Contact>,
    #[serde(skip)]
    search: Vec<String>,
}

impl Snapshot {
    fn new(data: Data) -> Self {
        let mut contacts: Vec<_> = data.entries.into_values().collect();
        contacts.sort_unstable_by(|a, b| a.rank().cmp(&b.rank()));
        let search = contacts
            .iter()
            .map(|c| format!("{} {}", c.name, c.address).to_lowercase())
            .collect();
        Self {
            learning: !data.paused,
            contacts,
            search,
        }
    }

    pub fn matches<'a>(&'a self, typed: &str) -> impl Iterator<Item = &'a Contact> {
        let query = typed.to_lowercase();
        self.contacts
            .iter()
            .zip(&self.search)
            .filter_map(move |(c, text)| {
                (!c.blocked && text.contains(&query) && c.address.to_lowercase() != query)
                    .then_some(c)
            })
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Save { address: String, name: String },
    Pin { address: String, pinned: bool },
    Block { address: String, blocked: bool },
    Forget { address: String },
    Learning { enabled: bool },
    Clear,
}

fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
}

fn normalize(address: &str) -> Option<String> {
    let (local, host) = address.split_once('@')?;
    if address.len() > 320
        || local.is_empty()
        || host.contains('@')
        || !host.contains('.')
        || host.split('.').any(str::is_empty)
        || address
            .chars()
            .any(|c| unsafe_char(c) || c.is_whitespace() || ",;\"<>\\".contains(c))
    {
        return None;
    }
    Some(format!("{local}@{}", host.to_ascii_lowercase()))
}

impl Data {
    fn change(&mut self, change: Change) -> Option<()> {
        match change {
            Change::Learning { enabled } => self.paused = !enabled,
            Change::Clear => self.entries.retain(|key, c| {
                if c.protected() {
                    return true;
                }
                self.forgotten.insert(key.clone());
                false
            }),
            Change::Forget { address } => {
                let key = normalize(&address)?;
                self.entries.remove(&key)?;
                self.forgotten.insert(key);
            }
            Change::Block { address, blocked } => {
                self.entries.get_mut(&normalize(&address)?)?.blocked = blocked
            }
            Change::Pin { address, pinned } => {
                self.entries.get_mut(&normalize(&address)?)?.pinned = pinned
            }
            Change::Save { address, name } => {
                let key = normalize(address.trim())?;
                if name.len() > 512 || name.chars().any(unsafe_char) {
                    return None;
                }
                self.forgotten.remove(&key);
                let c = self.entries.entry(key.clone()).or_default();
                c.address = key;
                c.manual = true;
                c.name = name.trim().into();
            }
        }
        self.trim_learned();
        (self.entries.values().filter(|c| c.protected()).count() <= LIMIT).then_some(())
    }

    fn learn(&mut self, items: Vec<(Mailbox, i64)>, sent: bool) -> bool {
        if self.paused {
            return false;
        }
        let mut changed = false;
        let mut used = HashSet::new();
        for (item, time) in items {
            let key = item.address;
            if self.forgotten.contains(&key) || (sent && !used.insert(key.clone())) {
                continue;
            }
            let c = self.entries.entry(key.clone()).or_default();
            if c.blocked {
                continue;
            }
            if c.address.is_empty() {
                c.address = key;
                changed = true;
            }
            if !c.manual
                && (c.name.is_empty() || sent)
                && !item.name.is_empty()
                && item.name.len() <= 512
                && !item.name.chars().any(unsafe_char)
            {
                c.name = item.name;
                changed = true;
            }
            if sent {
                c.last_used = time;
                c.use_count = c.use_count.saturating_add(1);
                changed = true;
            } else if time > c.last_seen {
                c.last_seen = time;
                changed = true;
            }
        }
        if changed {
            self.trim_learned();
        }
        changed
    }

    fn trim_learned(&mut self) {
        if self.entries.len() > LIMIT {
            let mut learned: Vec<_> = self.entries.values().filter(|c| !c.protected()).collect();
            if learned.len() > LIMIT {
                learned.sort_unstable_by(|a, b| a.rank().cmp(&b.rank()));
                let remove: Vec<_> = learned[LIMIT..].iter().map(|c| c.address.clone()).collect();
                for key in remove {
                    self.entries.remove(&key);
                }
            }
        }
    }
}

pub struct Book {
    vault: PathBuf,
    ring: Weak<Keyring>,
    generation: u64,
    owner: Owner,
    own: Option<String>,
    index: Mutex<Option<Arc<Snapshot>>>,
    folders: Mutex<Option<HashSet<String>>>,
}

impl Book {
    pub(crate) fn new(
        vault: &Path,
        ring: &Arc<Keyring>,
        generation: u64,
        account: &Account,
    ) -> Arc<Self> {
        Arc::new(Self {
            vault: vault.into(),
            ring: Arc::downgrade(ring),
            generation,
            owner: Owner::from(account),
            own: normalize(&account.address),
            index: Mutex::default(),
            folders: Mutex::default(),
        })
    }

    pub(crate) fn set_folders(&self, folders: HashSet<String>) {
        *self.folders.lock().unwrap() = Some(folders);
    }

    pub(crate) fn allowed(&self, folder: &str) -> bool {
        self.folders.lock().unwrap().as_ref().map_or_else(
            || folder.eq_ignore_ascii_case("INBOX"),
            |names| names.contains(folder),
        )
    }

    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        if !self.ring.upgrade()?.is_generation_unlocked(self.generation) {
            self.index.lock().ok()?.take();
            return None;
        }
        let cached = self.index.lock().ok()?.clone();
        cached.or_else(|| self.access(None))
    }

    pub fn change(&self, change: Change) -> Option<Arc<Snapshot>> {
        self.access(Some(Update::Edit(change)))
    }

    pub(crate) fn learn(&self, items: impl Iterator<Item = (Mailbox, i64)>, sent: bool) {
        let items: Vec<_> = items
            .filter_map(|(mut m, time)| {
                m.address = normalize(&m.address)?;
                (Some(&m.address) != self.own.as_ref()).then_some((m, time))
            })
            .take(LIMIT)
            .collect();
        if !items.is_empty() {
            // Local history must never turn an accepted SMTP send into a retry.
            self.access(Some(Update::Learn(items, sent)));
        }
    }

    fn access(&self, update: Option<Update>) -> Option<Arc<Snapshot>> {
        let _guard = WRITES.lock().ok()?;
        let ring = self.ring.upgrade()?;
        let (unlocked, current) = ring.get();
        if current != self.generation {
            return None;
        }
        let key = unlocked?.key;
        let mut path = self.vault.as_os_str().to_owned();
        path.push(".contacts");
        let path = PathBuf::from(path);
        let _lock = if update.is_some() {
            let f = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("contacts.lock"))
                .ok()?;
            f.try_lock().ok()?;
            Some(f)
        } else {
            None
        };
        let mut store = Store::load(&self.vault, &path, &key)?;
        let mut data = store
            .owners
            .iter()
            .position(|(o, _)| *o == self.owner)
            .map(|i| store.owners.swap_remove(i).1)
            .unwrap_or_default();
        let dirty = match update {
            None => false,
            Some(Update::Edit(change)) => {
                data.change(change)?;
                true
            }
            Some(Update::Learn(items, sent)) => data.learn(items, sent),
        };
        let valid = || ring.is_generation_unlocked(self.generation);
        if dirty {
            store.owners.push((self.owner.clone(), data));
            let plain = Zeroizing::new(serde_json::to_vec(&store).ok()?);
            let sealed = format!("{PREFIX}{}", key.seal(&plain));
            if sealed.len() as u64 > MAX_FILE {
                return None;
            }
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
            tmp.write_all(sealed.as_bytes()).ok()?;
            tmp.as_file().sync_all().ok()?;
            if !valid() {
                return None;
            }
            tmp.persist(path).ok()?;
            data = store.owners.pop()?.1;
        }
        let snapshot = Arc::new(Snapshot::new(data));
        if !valid() {
            return None;
        }
        let mut cached = self.index.lock().ok()?;
        if let Some(previous) = cached
            .as_ref()
            .filter(|p| p.learning == snapshot.learning && p.contacts == snapshot.contacts)
        {
            return Some(previous.clone());
        }
        *cached = Some(snapshot.clone());
        Some(snapshot)
    }
}

enum Update {
    Edit(Change),
    Learn(Vec<(Mailbox, i64)>, bool),
}

impl Store {
    fn load(vault: &Path, path: &Path, key: &SealKey) -> Option<Self> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(Self {
                    vault: vault.into(),
                    purpose: PURPOSE.into(),
                    owners: vec![],
                })
            }
            Err(_) => return None,
        };
        let mut sealed = String::new();
        file.take(MAX_FILE + 1).read_to_string(&mut sealed).ok()?;
        if sealed.len() as u64 > MAX_FILE {
            return None;
        }
        let plain = ente::open_with_key(sealed.strip_prefix(PREFIX)?, key).ok()?;
        let store: Self = serde_json::from_str(&plain).ok()?;
        (store.vault == vault && store.purpose == PURPOSE).then_some(store)
    }
}

#[cfg(test)]
mod tests;
