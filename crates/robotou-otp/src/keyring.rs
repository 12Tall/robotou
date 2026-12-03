//! The one passphrase of robotou's vaults (2FA codes and mail accounts): unlocking either
//! unlocks both, locking either locks both. Each vault keeps a file of its own, sealed with the
//! same key, so one unlock derives the key once.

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

pub struct Keyring {
    inner: Mutex<(Option<Unlocked>, u64)>,
    /// The last key press in a tab that uses the key: the vaults lock after a while without.
    used: Mutex<Instant>,
}

impl Default for Keyring {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            used: Mutex::new(Instant::now()),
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
    pub fn join(&self, key: &SealKey, passphrase: Zeroizing<String>) -> (Option<SealKey>, u64) {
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

    /// Forgets the key; returns the new generation (unchanged when it was locked).
    pub fn lock(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.0.take().is_some() {
            inner.1 += 1;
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
