//! Short-lived jobs, no resident credentials. Never hold the keyring mutex
//! over file I/O, encryption, parsing or a text scan.
use super::*;
use sha2::{Digest, Sha256};
use std::fs::File;

fn file(vault: &Path) -> PathBuf {
    let mut path = vault.as_os_str().to_owned();
    path.push(".offline");
    path.into()
}

impl Store {
    pub(super) fn load(vault: &Path, path: &Path, key: &SealKey) -> Option<Self> {
        let input = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(Self {
                    vault: vault.into(),
                    purpose: PURPOSE.into(),
                    enabled: vec![],
                    folders: vec![],
                })
            }
            Err(_) => return None,
        };
        Self::decode(vault, &read_sealed(input)?, key)
    }

    fn decode(vault: &Path, sealed: &str, key: &SealKey) -> Option<Self> {
        let plain = ente::open_with_key(sealed.strip_prefix("RTO-MAIL-1\n")?, key).ok()?;
        if plain.len() > MAX_PLAIN {
            return None;
        }
        let store: Self = serde_json::from_str(&plain).ok()?;
        (store.vault == vault && store.purpose == PURPOSE).then_some(store)
    }
    pub(super) fn encode(&mut self, key: &SealKey, valid: impl Fn() -> bool) -> Option<String> {
        for row in self.folders.iter_mut().flat_map(|f| &mut f.rows) {
            if row.grams_v1.is_empty() {
                if !valid() {
                    return None;
                }
                row.index();
            }
        }
        let mut indexed = true;
        loop {
            let plain = Zeroizing::new(serde_json::to_vec(&self).ok()?);
            if plain.len() <= MAX_PLAIN {
                return Some(format!("RTO-MAIL-1\n{}", key.seal(&plain)));
            }
            // Never evict a body or header just to store the accelerator.
            if indexed {
                for row in self.folders.iter_mut().flat_map(|f| &mut f.rows) {
                    row.grams_v1.clear();
                }
                indexed = false;
                continue;
            }
            // Trim a batch rather than serializing the entire catalog once per eviction.
            let mut excess = plain.len() - MAX_PLAIN;
            let mut dropped = false;
            for row in self
                .folders
                .iter_mut()
                .rev()
                .flat_map(|f| f.rows.iter_mut().rev())
            {
                if let Some(body) = row.body.take() {
                    row.set_body(None);
                    dropped = true;
                    excess = excess.saturating_sub(body.text.len() + body.participants.len() + 24);
                    if excess == 0 {
                        break;
                    }
                }
            }
            if dropped {
                continue;
            }
            // Bound both storage and work. Evict the least recently refreshed
            // folder, or the older half of a single oversized page.
            if self.folders.len() > 1 {
                self.folders.pop();
                continue;
            }
            let rows = &mut self.folders.first_mut()?.rows;
            if rows.is_empty() {
                return None;
            }
            rows.truncate(rows.len() / 2);
        }
    }
}

fn read_sealed(input: File) -> Option<String> {
    let mut sealed = String::new();
    input.take(MAX_FILE + 1).read_to_string(&mut sealed).ok()?;
    if sealed.len() as u64 > MAX_FILE {
        return None;
    }
    Some(sealed)
}

// Only the last authenticated snapshot is kept warm. Compare the complete
// ciphertext on each use so replacement, truncation and external writes
// invalidate even if file timestamps or lengths happen to coincide.
struct Warm {
    ring: Weak<Keyring>,
    generation: u64,
    sealed: String,
    digest: [u8; 32],
    store: Store,
}

impl Warm {
    fn valid(&self) -> bool {
        self.ring
            .upgrade()
            .is_some_and(|r| r.is_generation_unlocked(self.generation))
    }
}

/// Dropping a page receiver cancels queued or running scans. A write must
/// still finish when its initiating pane goes away.
pub struct Answer {
    receiver: mpsc::Receiver<Option<Results>>,
    _interest: Arc<()>,
}

impl std::ops::Deref for Answer {
    type Target = mpsc::Receiver<Option<Results>>;

    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

enum Work {
    User(Action),
    Observe(Update),
}

struct Job {
    ring: Weak<Keyring>,
    generation: u64,
    vault: PathBuf,
    owner: Owner,
    work: Work,
    answer: mpsc::Sender<Option<Results>>,
    interest: Weak<()>,
}

impl Job {
    fn run(self, warm: &mut Option<Warm>) -> Option<Results> {
        let ring = self.ring.upgrade()?;
        let page = matches!(self.work, Work::User(Action::Page(_)));
        let valid = || {
            (!page || self.interest.strong_count() != 0)
                && ring.is_generation_unlocked(self.generation)
        };
        if !valid() {
            return None;
        }
        let path = file(&self.vault);
        let enabling = matches!(
            self.work,
            Work::User(Action::Enable | Action::Keep(..) | Action::Raw(_))
        );
        if !enabling && !path.try_exists().ok()? {
            return Some(Results::default());
        }
        if let Work::User(Action::Page(ref query)) = self.work {
            let sealed = read_sealed(File::open(&path).ok()?)?;
            if !valid() {
                return None;
            }
            if !warm.as_ref().is_some_and(|w| {
                w.ring.ptr_eq(&self.ring)
                    && w.generation == self.generation
                    && w.store.vault == self.vault
                    && w.sealed == sealed
            }) {
                *warm = None;
                let (unlocked, generation) = ring.get();
                if generation != self.generation {
                    return None;
                }
                let store = Store::decode(&self.vault, &sealed, &unlocked?.key)?;
                if !valid() {
                    return None;
                }
                *warm = Some(Warm {
                    ring: self.ring,
                    generation,
                    digest: Sha256::digest(sealed.as_bytes()).into(),
                    sealed,
                    store,
                });
            }
            let w = warm.as_ref()?;
            let mut results =
                w.store
                    .search(&self.owner, query, &w.digest, self.generation, true, valid)?;
            results.bytes = w.store.blob_bytes() + w.sealed.len() as u64;
            return valid().then_some(results);
        }
        let lock = if !matches!(self.work, Work::User(Action::Search(_))) {
            let lock = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("offline.lock"))
                .ok()?;
            lock.try_lock().ok()?;
            Some(lock)
        } else {
            None
        };
        let (unlocked, generation) = ring.get();
        if generation != self.generation {
            return None;
        }
        let key = unlocked?.key;
        let mut store = Store::load(&self.vault, &path, &key)?;
        let owner = &self.owner;
        let mut kept = None;
        let (dirty, query) = match self.work {
            Work::User(Action::Raw(message)) => {
                let raw = store.raw(&path, &key, owner, &message)?;
                return valid().then_some(Results {
                    raw: Some(raw),
                    enabled: true,
                    ..Default::default()
                });
            }
            Work::User(Action::Keep(message, raw)) => {
                kept = Some(message.clone());
                store.keep(&path, &key, owner, message, raw)?;
                (true, Some(SearchFilter::default()))
            }
            Work::User(Action::Enable) => {
                if !store.enabled.contains(owner) {
                    store.enabled.push(owner.clone());
                }
                (true, Some(SearchFilter::default()))
            }
            Work::User(Action::Disable) => {
                store.enabled.retain(|a| a != owner);
                store.folders.retain(|f| &f.owner != owner);
                (true, Some(SearchFilter::default()))
            }
            Work::User(Action::Page(_)) => unreachable!(),
            Work::User(Action::Search(filter)) => (false, Some(filter)),
            Work::Observe(update) => (store.apply(owner, update), None),
        };
        if dirty {
            let sealed = store.encode(&key, valid)?;
            if let Some(message) = kept {
                if !store.folders.iter().any(|f| {
                    &f.owner == owner
                        && f.name == message.folder
                        && f.epoch == message.epoch
                        && f.rows
                            .iter()
                            .any(|r| r.summary.uid == message.uid && r.blob.is_some())
                }) {
                    return None;
                }
            }
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
            tmp.write_all(sealed.as_bytes()).ok()?;
            tmp.as_file().sync_all().ok()?;
            if !valid() {
                return None;
            }
            tmp.persist(&path).ok()?;
            *warm = None;
            store.sweep(&path)?;
        }
        drop(lock);
        let bytes = store.blob_bytes() + path.metadata().ok()?.len();
        let mut results = match query {
            Some(filter) => store.search(
                owner,
                &Query {
                    filter,
                    ..Default::default()
                },
                &[0; 32],
                self.generation,
                false,
                valid,
            )?,
            None => Results::default(),
        };
        results.bytes = bytes;
        valid().then_some(results)
    }
}

/// A shared bounded worker orders events from the account panel and reader.
/// Only job-local key handles, never a password or a live network worker.
pub struct Client {
    pub(super) ring: Weak<Keyring>,
    pub(super) generation: u64,
    pub(super) vault: PathBuf,
}
impl Client {
    pub(crate) fn same_session(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.ring.ptr_eq(&other.ring)
            && self.vault == other.vault
    }
    pub(crate) fn unlocked(&self) -> bool {
        self.ring
            .upgrade()
            .is_some_and(|ring| ring.is_generation_unlocked(self.generation))
    }
    pub(crate) fn observe_counted(
        &self,
        owner: &Owner,
        reply: &Reply,
        unread: Option<u32>,
    ) -> Option<Answer> {
        let mut update = Update::observe(reply)?;
        if let Update::Page(_, _, _, _, _, count) = &mut update {
            *count = unread;
        }
        Some(self.submit(owner.clone(), Work::Observe(update)))
    }
    pub fn new(ring: &Arc<Keyring>, generation: u64, vault: &Path) -> Self {
        Self {
            ring: Arc::downgrade(ring),
            generation,
            vault: vault.into(),
        }
    }
    fn submit(&self, owner: Owner, work: Work) -> Answer {
        static QUEUE: OnceLock<Option<mpsc::SyncSender<Job>>> = OnceLock::new();
        let queue = QUEUE.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Job>(16);
            std::thread::Builder::new()
                .name("mail offline".into())
                .spawn(move || {
                    let mut warm: Option<Warm> = None;
                    loop {
                        if warm.as_ref().is_some_and(|w| !w.valid()) {
                            warm = None;
                        }
                        let job = if warm.is_some() {
                            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                                Ok(job) => job,
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(_) => break,
                            }
                        } else if let Ok(job) = rx.recv() {
                            job
                        } else {
                            break;
                        };
                        let answer = job.answer.clone();
                        let _ = answer.send(job.run(&mut warm));
                    }
                })
                .ok()?;
            Some(tx)
        });
        let (answer, receiver) = mpsc::channel();
        let interest = Arc::new(());
        if let Some(tx) = queue {
            let _ = tx.try_send(Job {
                owner,
                vault: self.vault.clone(),
                generation: self.generation,
                ring: self.ring.clone(),
                work,
                answer,
                interest: Arc::downgrade(&interest),
            });
        }
        Answer {
            receiver,
            _interest: interest,
        }
    }
    pub fn request(&self, owner: &Owner, action: Action) -> Answer {
        self.submit(owner.clone(), Work::User(action))
    }
    pub fn observe(&self, owner: &Owner, reply: &Reply) -> Option<Answer> {
        Some(self.submit(owner.clone(), Work::Observe(Update::observe(reply)?)))
    }
    /// Read-only Web and Agent peeks never acknowledge the server's Seen flag.
    pub fn observe_peek(&self, owner: &Owner, reply: &Reply) -> Option<Answer> {
        let mut update = Update::observe(reply)?;
        if let Update::Read(_, _, _, _, seen) = &mut update {
            *seen = false;
        }
        Some(self.submit(owner.clone(), Work::Observe(update)))
    }

    pub fn forget(&self, owner: &Owner) -> Answer {
        self.submit(
            owner.clone(),
            Work::Observe(Update::AccountRemoved(owner.address.clone())),
        )
    }
}
