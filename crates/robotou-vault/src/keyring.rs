//! The one passphrase of robotou's vaults (2FA codes and mail accounts): unlocking either
//! unlocks both, and explicit locking of either locks both. Each vault keeps a file of its own,
//! sealed with the same key, so one unlock derives the key once. A running Mail task may lease the
//! shared key across Mail's idle deadline; OTP still hides its pane at its own deadline.
//!
//! With a [`PassphraseStore`] (the system's credential store), a typed passphrase is remembered
//! and a vault can open by itself at startup ([`Keyring::recall`]). Explicit and idle locks both
//! require fresh user interaction instead of render-time recall.

use std::collections::HashMap;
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
    /// Idle expiry locked the vault: rendering must not silently reopen it.
    Idle,
    /// The user locked: not tried again in this run.
    Held,
}

/// Monotonic time used by the shared activity/idle-lock coordinator.
///
/// The public hook keeps lifecycle tests deterministic without sleeping for the idle interval.
pub trait KeyringClock: Send + Sync {
    fn now(&self) -> Duration;
}

struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl KeyringClock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

struct LeaseState {
    count: usize,
    started_at: Duration,
}

struct State {
    unlocked: Option<Unlocked>,
    generation: u64,
    used_at: Duration,
    recall: Recall,
    activity_leases: HashMap<u64, LeaseState>,
    /// OTP crossed its own idle boundary and must be authenticated in the OTP pane, even if
    /// Mail keeps or later unlocks the shared key.
    otp_reauth_required: bool,
}

const MAX_ACTIVITY_LEASE: Duration = Duration::from_secs(60 * 60);

/// A generation-bound hold that defers the shared idle lock while background Mail work is active.
/// Explicit locks ignore leases. Dropping the final lease does not manufacture activity; an OTP
/// pane may hide its own secrets once its normal idle deadline is reached.
pub struct ActivityLease {
    keyring: Arc<Keyring>,
    generation: u64,
}

impl Drop for ActivityLease {
    fn drop(&mut self) {
        let mut inner = self.keyring.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lease) = inner.activity_leases.get_mut(&self.generation) {
            lease.count = lease.count.saturating_sub(1);
            if lease.count == 0 {
                inner.activity_leases.remove(&self.generation);
            }
        }
    }
}

pub struct Keyring {
    /// The key, generation, activity timestamp, and recall state share one mutex. In particular,
    /// accepting activity and deciding an idle lock are one atomic ordering point.
    inner: Mutex<State>,
    store: Mutex<Option<Arc<dyn PassphraseStore>>>,
    clock: Arc<dyn KeyringClock>,
}

impl Default for Keyring {
    fn default() -> Self {
        Self::with_clock(Arc::new(SystemClock::default()))
    }
}

impl Keyring {
    fn with_clock(clock: Arc<dyn KeyringClock>) -> Self {
        let used_at = clock.now();
        Self {
            inner: Mutex::new(State {
                unlocked: None,
                generation: 0,
                used_at,
                recall: Recall::Ready,
                activity_leases: HashMap::new(),
                otp_reauth_required: false,
            }),
            store: Mutex::default(),
            clock,
        }
    }

    /// A keyring of its own (tests use one per pane).
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A keyring with controllable monotonic time for deterministic lifecycle tests.
    pub fn new_with_clock(clock: Arc<dyn KeyringClock>) -> Arc<Self> {
        Arc::new(Self::with_clock(clock))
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
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).recall
    }

    /// While locked, opens with the remembered passphrase, on a thread of its own: the key is
    /// derived once, from the first of `vaults` that exists, and every vault follows. Returns
    /// whether that is under way (now or already). A remembered passphrase that no longer
    /// opens the vault is forgotten.
    pub fn recall(self: &Arc<Self>, vaults: Vec<PathBuf>) -> bool {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.unlocked.is_some() {
                return false;
            }
            match inner.recall {
                Recall::Running => return true,
                Recall::Done | Recall::Idle | Recall::Held => return false,
                Recall::Ready => {}
            }
            let Some(store) = self.store() else {
                inner.recall = Recall::Done;
                return false;
            };
            inner.recall = Recall::Running;
            let generation = inner.generation;
            let keyring = Arc::clone(self);
            std::thread::spawn(move || {
                let recalled = recalled(store.as_ref(), &vaults);
                let mut inner = keyring.inner.lock().unwrap_or_else(|e| e.into_inner());
                // Unless a passphrase was typed, or the user locked, meanwhile.
                if let Some(unlocked) = recalled {
                    if inner.generation == generation
                        && inner.unlocked.is_none()
                        && inner.recall == Recall::Running
                    {
                        inner.unlocked = Some(unlocked);
                        inner.generation += 1;
                        inner.used_at = keyring.clock.now();
                    }
                }
                if inner.recall == Recall::Running {
                    inner.recall = Recall::Done;
                }
            });
        }
        true
    }

    /// Locks on the user's word: the remembered passphrase is not used again in this run.
    pub fn hold(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.recall = Recall::Held;
        Self::lock_inner(&mut inner)
    }

    /// Atomically holds and locks only when `generation` is still the current unlocked session.
    /// An old Web window therefore cannot lock a newer generation between a separate authority
    /// check and [`Keyring::hold`].
    pub fn hold_generation(&self, generation: u64) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation != generation || inner.unlocked.is_none() {
            return None;
        }
        inner.recall = Recall::Held;
        Some(Self::lock_inner(&mut inner))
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
        inner.unlocked = Some(unlocked);
        inner.generation += 1;
        inner.used_at = self.clock.now();
        inner.generation
    }

    /// After a vault opened with a typed passphrase: when another vault already unlocked a key,
    /// that key, which the vault is to be sealed with from now on; otherwise `None`, and the
    /// vault's key becomes the shared one. Returns that and the generation now current.
    /// The typed passphrase is remembered (see [`Keyring::set_store`]).
    pub fn join(&self, key: &SealKey, passphrase: Zeroizing<String>) -> (Option<SealKey>, u64) {
        self.remember(&passphrase);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(shared) = &inner.unlocked {
            return (Some(shared.key.clone()), inner.generation);
        }
        inner.unlocked = Some(Unlocked {
            key: key.clone(),
            passphrase,
        });
        inner.generation += 1;
        inner.used_at = self.clock.now();
        (None, inner.generation)
    }

    fn lock_inner(inner: &mut State) -> u64 {
        if inner.unlocked.take().is_some() {
            inner.generation += 1;
        }
        if inner.recall == Recall::Done {
            inner.recall = Recall::Ready;
        }
        inner.generation
    }

    /// Forgets the key; returns the new generation (unchanged when it was locked). Ordinary
    /// lifecycle locks may permit recall; explicit and idle locks suppress it.
    pub fn lock(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::lock_inner(&mut inner)
    }

    /// Atomically locks when the current unlocked generation has reached `max_idle`.
    /// Genuine activity accepted first wins the race; an activity report after this loses.
    pub fn lock_if_idle(&self, max_idle: Duration) -> Option<u64> {
        let now = self.clock.now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let leased = inner
            .activity_leases
            .get(&inner.generation)
            .is_some_and(|lease| {
                lease.count > 0 && now.saturating_sub(lease.started_at) < MAX_ACTIVITY_LEASE
            });
        if inner.unlocked.is_some() && !leased && now.saturating_sub(inner.used_at) >= max_idle {
            inner.recall = Recall::Idle;
            Some(Self::lock_inner(&mut inner))
        } else {
            None
        }
    }

    /// Holds the current unlocked generation against idle auto-lock until the returned lease is
    /// dropped. Manual [`Self::hold`] and [`Self::lock`] remain immediate.
    pub fn activity_lease(self: &Arc<Self>, generation: u64) -> Option<ActivityLease> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation != generation || inner.unlocked.is_none() {
            return None;
        }
        inner
            .activity_leases
            .entry(generation)
            .and_modify(|lease| lease.count += 1)
            .or_insert(LeaseState {
                count: 1,
                started_at: self.clock.now(),
            });
        Some(ActivityLease {
            keyring: Arc::clone(self),
            generation,
        })
    }

    /// Whether the ordinary idle deadline has elapsed, even if a background activity lease is
    /// currently deferring the shared-key lock. OTP uses this to lock its own pane locally.
    pub fn idle_expired(&self, max_idle: Duration) -> bool {
        self.idle() >= max_idle
    }

    /// Records that OTP crossed its independent idle boundary. Ordinary shared activity and a
    /// Mail-side unlock deliberately do not clear this requirement.
    pub fn require_otp_reauthentication(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .otp_reauth_required = true;
    }

    /// Clears the OTP-only boundary after a passphrase typed in the OTP pane opened its vault.
    pub fn otp_authenticated(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .otp_reauth_required = false;
    }

    /// Whether OTP may follow the shared key without asking for its own authentication.
    pub fn otp_reauthentication_required(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .otp_reauth_required
    }

    pub fn has_activity_lease(&self) -> bool {
        self.activity_lease_remaining().is_some()
    }

    /// Time until the current generation's continuous background-activity lease reaches its cap.
    pub fn activity_lease_remaining(&self) -> Option<Duration> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let lease = inner.activity_leases.get(&inner.generation)?;
        if lease.count == 0 {
            return None;
        }
        MAX_ACTIVITY_LEASE
            .checked_sub(self.clock.now().saturating_sub(lease.started_at))
            .filter(|remaining| !remaining.is_zero())
    }

    /// The key and the generation it belongs to; it changes on every unlock and lock, so a
    /// vault that saw an older one follows.
    pub fn get(&self) -> (Option<Unlocked>, u64) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.unlocked.clone(), inner.generation)
    }

    pub fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Whether `generation` is still the currently unlocked session.
    pub fn is_generation_unlocked(&self, generation: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.generation == generation && inner.unlocked.is_some()
    }

    /// Notes that an unlocked vault is in use now.
    pub fn touch(&self) {
        let now = self.clock.now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.unlocked.is_some() {
            inner.used_at = now;
        }
    }

    /// Notes activity only if it belongs to the still-current unlocked generation.
    pub fn touch_generation(&self, generation: u64) -> bool {
        self.with_generation(generation, true, || ()).is_some()
    }

    /// Runs one short synchronous interaction only while `generation` remains current. A lock
    /// linearizes either before the closure (which then does not run) or after it. Callers must not
    /// call back into this keyring or perform blocking work from `action`.
    pub fn with_generation<T>(
        &self,
        generation: u64,
        activity: bool,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        let now = self.clock.now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation != generation || inner.unlocked.is_none() {
            return None;
        }
        if activity {
            inner.used_at = now;
        }
        Some(action())
    }

    /// How long since an unlocked vault was last in use.
    pub fn idle(&self) -> Duration {
        let now = self.clock.now();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        now.saturating_sub(inner.used_at)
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
    use crate::Cost;
    use std::sync::atomic::{AtomicU64, Ordering};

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

    #[derive(Default)]
    struct ManualClock(AtomicU64);

    impl ManualClock {
        fn advance(&self, duration: Duration) {
            self.0
                .fetch_add(duration.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl KeyringClock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::SeqCst))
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
        let seal = SealKey::new("right phrase", Cost::MIN).unwrap();
        std::fs::write(&vault, seal.seal(b"neutral vault fixture")).unwrap();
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
        let text = std::fs::read_to_string(&vault).unwrap();
        let (_, typed) = crate::ente::open(&text, "right phrase").unwrap();
        keyring.join(&typed, Zeroizing::new("right phrase".into()));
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

    #[test]
    fn activity_and_idle_lock_share_one_atomic_generation_guard() {
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("test passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("test passphrase".into()),
        });

        clock.advance(Duration::from_secs(9 * 60));
        assert!(keyring.touch_generation(generation));
        clock.advance(Duration::from_secs(2 * 60));
        assert_eq!(keyring.lock_if_idle(Duration::from_secs(10 * 60)), None);

        clock.advance(Duration::from_secs(8 * 60));
        assert!(keyring.lock_if_idle(Duration::from_secs(10 * 60)).is_some());
        assert!(!keyring.touch_generation(generation));
        assert!(!keyring.is_generation_unlocked(generation));
    }

    #[test]
    fn activity_lease_defers_idle_lock_but_not_manual_lock() {
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("test passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("test passphrase".into()),
        });
        let lease = keyring.activity_lease(generation).unwrap();

        clock.advance(Duration::from_secs(20 * 60));
        assert_eq!(keyring.lock_if_idle(Duration::from_secs(10 * 60)), None);
        assert!(keyring.idle_expired(Duration::from_secs(10 * 60)));

        drop(lease);
        assert_eq!(keyring.idle(), Duration::from_secs(20 * 60));
        assert!(keyring.lock_if_idle(Duration::from_secs(10 * 60)).is_some());

        let current = keyring.unlock(Unlocked {
            key: SealKey::new("again", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("again".into()),
        });
        let _lease = keyring.activity_lease(current).unwrap();
        assert!(keyring.hold_generation(current).is_some());
        assert!(!keyring.is_generation_unlocked(current));
    }

    #[test]
    fn stalled_activity_lease_stops_deferring_after_one_hour() {
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("test passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("test passphrase".into()),
        });
        let _lease = keyring.activity_lease(generation).unwrap();
        assert_eq!(
            keyring.activity_lease_remaining(),
            Some(Duration::from_secs(60 * 60))
        );
        clock.advance(Duration::from_secs(60 * 60 - 1));
        assert_eq!(
            keyring.activity_lease_remaining(),
            Some(Duration::from_secs(1))
        );
        clock.advance(Duration::from_secs(1));
        assert_eq!(keyring.activity_lease_remaining(), None);
        assert!(keyring.lock_if_idle(Duration::from_secs(10 * 60)).is_some());
    }

    #[test]
    fn conditional_hold_cannot_lock_a_newer_generation() {
        let keyring = Keyring::new();
        let old = keyring.unlock(Unlocked {
            key: SealKey::new("old passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("old passphrase".into()),
        });
        keyring.lock();
        let current = keyring.unlock(Unlocked {
            key: SealKey::new("new passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("new passphrase".into()),
        });

        assert_eq!(keyring.hold_generation(old), None);
        assert!(keyring.is_generation_unlocked(current));
        assert_ne!(keyring.recall_state(), Recall::Held);

        assert!(keyring.hold_generation(current).is_some());
        assert!(!keyring.is_generation_unlocked(current));
        assert_eq!(keyring.recall_state(), Recall::Held);
    }
}
