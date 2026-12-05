//! The one passphrase of robotou's vaults (2FA codes and mail accounts): unlocking either
//! unlocks both, locking either locks both. Each vault keeps a file of its own, sealed with the
//! same key, so one unlock derives the key once.
//!
//! With a [`PassphraseStore`] (the system's credential store), a typed passphrase is remembered
//! and a locked vault opens by itself ([`Keyring::recall`]), until the user locks on purpose
//! ([`Keyring::hold`]) or forgets it ([`Keyring::forget`]).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::ente::SealKey;

/// The key, while unlocked, with the passphrase it came from: a vault sealed with a salt of its
/// own (made before vaults shared one) is opened with the passphrase, then sealed again with
/// the key.
#[derive(Clone)]
pub struct Unlocked {
    pub key: SealKey,
    pub passphrase: Zeroizing<String>,
}

/// Where the passphrase is remembered between runs: the system's credential store.
pub trait PassphraseStore: Send + Sync {
    /// The remembered passphrase; `None` when there is none.
    fn load(&self) -> Result<Option<Zeroizing<String>>, String>;
    fn save(&self, passphrase: &str) -> Result<(), String>;
    /// Removes it; not an error when there was none.
    fn forget(&self) -> Result<(), String>;
}

/// Where opening with the remembered passphrase stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Recall {
    /// Not tried since the last lock.
    #[default]
    Ready,
    /// Being tried.
    Running,
    /// Tried; nothing remembered, or no store to ask.
    Done,
    /// The user locked: not tried again in this run.
    Held,
}

pub struct Keyring {
    inner: Mutex<(Option<Unlocked>, u64)>,
    /// The last key press in a tab that uses the key: the vaults lock after a while without.
    used: Mutex<Instant>,
    store: Mutex<Option<Arc<dyn PassphraseStore>>>,
    recall: Mutex<Recall>,
}

impl Default for Keyring {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            used: Mutex::new(Instant::now()),
            store: Mutex::default(),
            recall: Mutex::default(),
        }
    }
}

impl Keyring {
    /// A keyring of its own (tests use one per pane).
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The process's keyring, shared by every pane.
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<Keyring>> = OnceLock::new();
        SHARED.get_or_init(Keyring::new).clone()
    }

    /// Remembers typed passphrases in `store`, and opens with the one remembered there.
    pub fn set_store(&self, store: Arc<dyn PassphraseStore>) {
        *self.store.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
    }

    fn store(&self) -> Option<Arc<dyn PassphraseStore>> {
        self.store.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Where opening with the remembered passphrase stands.
    pub fn recall_state(&self) -> Recall {
        *self.recall.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// While locked, opens with the remembered passphrase, on a thread of its own: the key is
    /// derived once, from the first of `vaults` that exists, and every vault follows. Returns
    /// whether that is under way (now or already). A remembered passphrase that no longer
    /// opens the vault is forgotten.
    pub fn recall(self: &Arc<Self>, vaults: Vec<PathBuf>) -> bool {
        if self.get().0.is_some() {
            return false;
        }
        {
            let mut recall = self.recall.lock().unwrap_or_else(|e| e.into_inner());
            match *recall {
                Recall::Running => return true,
                Recall::Done | Recall::Held => return false,
                Recall::Ready => {}
            }
            let Some(store) = self.store() else {
                *recall = Recall::Done;
                return false;
            };
            *recall = Recall::Running;
            let keyring = Arc::clone(self);
            std::thread::spawn(move || {
                let generation = keyring.generation();
                if let Some(unlocked) = recalled(store.as_ref(), &vaults) {
                    let mut inner = keyring.inner.lock().unwrap_or_else(|e| e.into_inner());
                    // Unless a passphrase was typed, or the user locked, meanwhile.
                    if inner.1 == generation && inner.0.is_none() {
                        inner.0 = Some(unlocked);
                        inner.1 += 1;
                    }
                }
                let mut recall = keyring.recall.lock().unwrap_or_else(|e| e.into_inner());
                if *recall == Recall::Running {
                    *recall = Recall::Done;
                }
            });
        }
        true
    }

    /// Locks on the user's word: the remembered passphrase is not used again in this run.
    pub fn hold(&self) -> u64 {
        *self.recall.lock().unwrap_or_else(|e| e.into_inner()) = Recall::Held;
        self.lock()
    }

    /// Forgets the remembered passphrase (the vaults stay as they are).
    pub fn forget(&self) -> Result<(), String> {
        match self.store() {
            Some(store) => store.forget(),
            None => Ok(()),
        }
    }

    /// Remembers a typed passphrase, on a thread (the store may be slow to answer).
    fn remember(&self, passphrase: &Zeroizing<String>) {
        if let Some(store) = self.store() {
            let passphrase = passphrase.clone();
            std::thread::spawn(move || {
                if let Err(e) = store.save(&passphrase) {
                    tracing::warn!("cannot remember the vault passphrase: {e}");
                }
            });
        }
    }

    /// Keeps the key; returns the new generation.
    pub fn unlock(&self, unlocked: Unlocked) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.0 = Some(unlocked);
        inner.1 += 1;
        inner.1
    }

    /// After a vault opened with a typed passphrase: when another vault already unlocked a key,
    /// that key, which the vault is to be sealed with from now on; otherwise `None`, and the
    /// vault's key becomes the shared one. Returns that and the generation now current.
    /// The typed passphrase is remembered (see [`Keyring::set_store`]).
    pub fn join(&self, key: &SealKey, passphrase: Zeroizing<String>) -> (Option<SealKey>, u64) {
        self.remember(&passphrase);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(shared) = &inner.0 {
            return (Some(shared.key.clone()), inner.1);
        }
        inner.0 = Some(Unlocked {
            key: key.clone(),
            passphrase,
        });
        inner.1 += 1;
        (None, inner.1)
    }

    /// Forgets the key; returns the new generation (unchanged when it was locked). The
    /// remembered passphrase may open it again ([`Keyring::recall`]) unless the user locked.
    pub fn lock(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.0.take().is_some() {
            inner.1 += 1;
        }
        let mut recall = self.recall.lock().unwrap_or_else(|e| e.into_inner());
        if *recall == Recall::Done {
            *recall = Recall::Ready;
        }
        inner.1
    }

    /// The key and the generation it belongs to; it changes on every unlock and lock, so a
    /// vault that saw an older one follows.
    pub fn get(&self) -> (Option<Unlocked>, u64) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.0.clone(), inner.1)
    }

    pub fn generation(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    /// Notes that a vault is in use now.
    pub fn touch(&self) {
        *self.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// How long since a vault was last in use.
    pub fn idle(&self) -> Duration {
        self.used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

/// The key of the remembered passphrase, from the first of `vaults` that exists. `None` when
/// nothing is remembered, no vault exists, or it does not open one (then it is forgotten).
fn recalled(store: &dyn PassphraseStore, vaults: &[PathBuf]) -> Option<Unlocked> {
    let passphrase = match store.load() {
        Ok(Some(p)) => p,
        Ok(None) => return None,
        Err(e) => {
            tracing::info!("no remembered vault passphrase: {e}");
            return None;
        }
    };
    let text = vaults
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    match crate::ente::open(&text, &passphrase) {
        Ok((_, key)) => Some(Unlocked { key, passphrase }),
        Err(crate::ente::Error::WrongPassword) => {
            tracing::warn!("the remembered vault passphrase no longer opens it; forgetting it");
            let _ = store.forget();
            None
        }
        Err(e) => {
            tracing::warn!("cannot open the vault with the remembered passphrase: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cost, Vault};

    /// A store in memory.
    #[derive(Default)]
    struct Memory(Mutex<Option<String>>);

    impl PassphraseStore for Memory {
        fn load(&self) -> Result<Option<Zeroizing<String>>, String> {
            Ok(self.0.lock().unwrap().clone().map(Zeroizing::new))
        }
        fn save(&self, passphrase: &str) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(passphrase.into());
            Ok(())
        }
        fn forget(&self) -> Result<(), String> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    fn wait(what: &str, ok: impl Fn() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn setup() -> (tempfile::TempDir, PathBuf, Arc<Keyring>, Arc<Memory>) {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("codes.json");
        Vault::create(&vault, "right phrase", Cost::MIN).unwrap();
        let keyring = Keyring::new();
        let store = Arc::new(Memory::default());
        keyring.set_store(store.clone());
        (dir, vault, keyring, store)
    }

    #[test]
    fn a_remembered_passphrase_opens_the_vaults_by_itself() {
        let (dir, vault, keyring, store) = setup();
        // Nothing remembered: tried once, then not again until a lock.
        assert!(keyring.recall(vec![vault.clone()]));
        wait("tried", || keyring.recall_state() == Recall::Done);
        assert!(keyring.get().0.is_none());
        assert!(!keyring.recall(vec![vault.clone()]));

        // A typed passphrase is remembered.
        let typed = Vault::open(&vault, "right phrase").unwrap().0;
        keyring.join(typed.key(), Zeroizing::new("right phrase".into()));
        wait("remembered", || store.0.lock().unwrap().is_some());

        // Locked after a while: opened again without asking.
        keyring.lock();
        assert_eq!(keyring.recall_state(), Recall::Ready);
        let missing = dir.path().join("mail.json");
        assert!(keyring.recall(vec![missing, vault.clone()]));
        wait("opened", || keyring.get().0.is_some());
        assert_eq!(&*keyring.get().0.unwrap().passphrase, "right phrase");

        // Locked by the user: not opened again in this run.
        keyring.hold();
        assert!(!keyring.recall(vec![vault.clone()]));
        assert!(keyring.get().0.is_none());

        keyring.forget().unwrap();
        assert!(store.0.lock().unwrap().is_none());
    }

    #[test]
    fn a_passphrase_that_no_longer_opens_the_vault_is_forgotten() {
        let (_dir, vault, keyring, store) = setup();
        store.save("old phrase").unwrap();
        assert!(keyring.recall(vec![vault]));
        wait("tried", || keyring.recall_state() == Recall::Done);
        assert!(keyring.get().0.is_none());
        assert!(store.0.lock().unwrap().is_none(), "forgotten");
    }

    #[test]
    fn without_a_store_nothing_is_tried() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = Keyring::new();
        assert!(!keyring.recall(vec![dir.path().join("x")]));
        assert_eq!(keyring.recall_state(), Recall::Done);
    }
}
