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
    /// Monotonic identity of every lock request, including requests while already locked.
    lock_requests: u64,
    /// Terminal process-local disposition after a lifecycle identity can no longer advance.
    exhausted: Option<CounterExhausted>,
    used_at: Duration,
    recall: Recall,
    activity_leases: HashMap<u64, LeaseState>,
    /// OTP crossed its own idle boundary and must be authenticated in the OTP pane, even if
    /// Mail keeps or later unlocks the shared key.
    otp_reauth_required: bool,
    /// The one generation whose completed refresh may still be committed after locking.
    retired: Option<u64>,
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

/// Unforgeable proof that a closure is running under the keyring commit fence.
///
/// Values are supplied only to [`Keyring::with_commit`] and
/// [`Keyring::with_retired_commit`] closures.
pub struct CommitProof {
    _private: (),
}

/// A monotonic keyring identity cannot be allocated without reusing an older value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the keyring {counter} counter is exhausted")]
pub struct CounterExhausted {
    counter: &'static str,
}

impl CounterExhausted {
    fn generation() -> Self {
        Self {
            counter: "generation",
        }
    }

    fn lock_requests() -> Self {
        Self {
            counter: "lock request",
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
                lock_requests: 0,
                exhausted: None,
                used_at,
                recall: Recall::Ready,
                activity_leases: HashMap::new(),
                otp_reauth_required: false,
                retired: None,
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
            if inner.unlocked.is_some() || inner.exhausted.is_some() {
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
                    if inner.exhausted.is_none()
                        && inner.generation == generation
                        && inner.unlocked.is_none()
                        && inner.recall == Recall::Running
                    {
                        match Self::next_generation(&inner) {
                            Ok(generation) => {
                                inner.unlocked = Some(unlocked);
                                inner.generation = generation;
                                inner.used_at = keyring.clock.now();
                                inner.retired = None;
                            }
                            Err(error) => {
                                Self::exhaust(&mut inner, error);
                                tracing::error!("cannot recall the vault: {error}");
                            }
                        }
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
        self.try_hold().unwrap_or_else(|error| {
            tracing::error!("cannot advance the keyring while holding: {error}");
            self.generation()
        })
    }

    /// Checked form of [`Self::hold`]. Exhaustion locks and permanently ends authority.
    pub fn try_hold(&self) -> Result<u64, CounterExhausted> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = inner.exhausted {
            return Err(error);
        }
        if let Err(error) = Self::ensure_lock_capacity(&inner) {
            inner.recall = Recall::Held;
            Self::exhaust(&mut inner, error);
            return Err(error);
        }
        inner.lock_requests += 1;
        inner.recall = Recall::Held;
        Ok(Self::lock_inner(&mut inner))
    }

    /// Atomically holds and locks only when `generation` is still the current unlocked session.
    /// An old Web window therefore cannot lock a newer generation between a separate authority
    /// check and [`Keyring::hold`].
    pub fn hold_generation(&self, generation: u64) -> Option<u64> {
        self.try_hold_generation(generation)
            .unwrap_or_else(|error| {
                tracing::error!("cannot advance the keyring while holding a generation: {error}");
                (self.generation() == generation).then_some(generation)
            })
    }

    /// Checked form of [`Self::hold_generation`].
    pub fn try_hold_generation(&self, generation: u64) -> Result<Option<u64>, CounterExhausted> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = inner.exhausted {
            return Err(error);
        }
        if inner.generation != generation || inner.unlocked.is_none() {
            return Ok(None);
        }
        if let Err(error) = Self::ensure_lock_capacity(&inner) {
            inner.recall = Recall::Held;
            Self::exhaust(&mut inner, error);
            return Err(error);
        }
        inner.lock_requests += 1;
        inner.recall = Recall::Held;
        Ok(Some(Self::lock_inner(&mut inner)))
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
        self.try_unlock(unlocked).unwrap_or_else(|error| {
            tracing::error!("cannot advance the keyring while unlocking: {error}");
            self.generation()
        })
    }

    /// Checked form of [`Self::unlock`]. Exhaustion stays locked and permanently ends authority.
    pub fn try_unlock(&self, unlocked: Unlocked) -> Result<u64, CounterExhausted> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = inner.exhausted {
            return Err(error);
        }
        let generation = match Self::next_generation(&inner) {
            Ok(generation) => generation,
            Err(error) => {
                Self::exhaust(&mut inner, error);
                return Err(error);
            }
        };
        inner.unlocked = Some(unlocked);
        inner.generation = generation;
        inner.used_at = self.clock.now();
        inner.retired = None;
        Ok(generation)
    }

    /// After a vault opened with a typed passphrase: when another vault already unlocked a key,
    /// that key, which the vault is to be sealed with from now on; otherwise `None`, and the
    /// vault's key becomes the shared one. Returns that and the generation now current.
    /// The typed passphrase is remembered (see [`Keyring::set_store`]).
    pub fn join(&self, key: &SealKey, passphrase: Zeroizing<String>) -> (Option<SealKey>, u64) {
        self.try_join(key, passphrase).unwrap_or_else(|error| {
            tracing::error!("cannot advance the keyring while joining: {error}");
            (None, self.generation())
        })
    }

    /// Checked form of [`Self::join`]. Exhaustion does not install or remember the passphrase.
    pub fn try_join(
        &self,
        key: &SealKey,
        passphrase: Zeroizing<String>,
    ) -> Result<(Option<SealKey>, u64), CounterExhausted> {
        let result = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(error) = inner.exhausted {
                return Err(error);
            }
            if let Some(shared) = &inner.unlocked {
                (Some(shared.key.clone()), inner.generation)
            } else {
                let generation = match Self::next_generation(&inner) {
                    Ok(generation) => generation,
                    Err(error) => {
                        Self::exhaust(&mut inner, error);
                        return Err(error);
                    }
                };
                inner.unlocked = Some(Unlocked {
                    key: key.clone(),
                    passphrase: passphrase.clone(),
                });
                inner.generation = generation;
                inner.used_at = self.clock.now();
                inner.retired = None;
                (None, generation)
            }
        };
        self.remember(&passphrase);
        Ok(result)
    }

    /// Joins only while the captured keyring generation is unchanged and `admitted` still holds.
    /// The generation check, cancellation check and key installation are one operation under the
    /// existing keyring fence. A rejected passphrase is dropped and zeroized without publication.
    pub fn join_if_unchanged(
        &self,
        generation: u64,
        lock_requests: u64,
        admitted: impl FnOnce() -> bool,
        key: &SealKey,
        passphrase: Zeroizing<String>,
    ) -> Option<(Option<SealKey>, u64)> {
        self.try_join_if_unchanged(generation, lock_requests, admitted, key, passphrase)
            .unwrap_or_else(|error| {
                tracing::error!("cannot advance the keyring while conditionally joining: {error}");
                None
            })
    }

    /// Checked form of [`Self::join_if_unchanged`].
    pub fn try_join_if_unchanged(
        &self,
        generation: u64,
        lock_requests: u64,
        admitted: impl FnOnce() -> bool,
        key: &SealKey,
        passphrase: Zeroizing<String>,
    ) -> Result<Option<(Option<SealKey>, u64)>, CounterExhausted> {
        self.try_join_if_unchanged_and_then(
            generation,
            lock_requests,
            admitted,
            key,
            passphrase,
            |_| {},
        )
    }

    /// As [`Self::join_if_unchanged`], recording the installed generation before the keyring fence
    /// is released. This lets an initializer publish its own generation without a monitor race.
    pub fn join_if_unchanged_and_then(
        &self,
        generation: u64,
        lock_requests: u64,
        admitted: impl FnOnce() -> bool,
        key: &SealKey,
        passphrase: Zeroizing<String>,
        installed: impl FnOnce(u64),
    ) -> Option<(Option<SealKey>, u64)> {
        self.try_join_if_unchanged_and_then(
            generation,
            lock_requests,
            admitted,
            key,
            passphrase,
            installed,
        )
        .unwrap_or_else(|error| {
            tracing::error!("cannot advance the keyring while conditionally joining: {error}");
            None
        })
    }

    /// Checked form of [`Self::join_if_unchanged_and_then`].
    pub fn try_join_if_unchanged_and_then(
        &self,
        generation: u64,
        lock_requests: u64,
        admitted: impl FnOnce() -> bool,
        key: &SealKey,
        passphrase: Zeroizing<String>,
        installed: impl FnOnce(u64),
    ) -> Result<Option<(Option<SealKey>, u64)>, CounterExhausted> {
        let result = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(error) = inner.exhausted {
                return Err(error);
            }
            if inner.generation != generation || inner.lock_requests != lock_requests || !admitted()
            {
                return Ok(None);
            }
            let result = if let Some(shared) = &inner.unlocked {
                (Some(shared.key.clone()), inner.generation)
            } else {
                let generation = match Self::next_generation(&inner) {
                    Ok(generation) => generation,
                    Err(error) => {
                        Self::exhaust(&mut inner, error);
                        return Err(error);
                    }
                };
                inner.unlocked = Some(Unlocked {
                    key: key.clone(),
                    passphrase: passphrase.clone(),
                });
                inner.generation = generation;
                inner.used_at = self.clock.now();
                inner.retired = None;
                (None, generation)
            };
            installed(result.1);
            result
        };
        self.remember(&passphrase);
        Ok(Some(result))
    }

    fn next_generation(inner: &State) -> Result<u64, CounterExhausted> {
        let generation = inner
            .generation
            .checked_add(1)
            .ok_or_else(CounterExhausted::generation)?;
        if generation == u64::MAX {
            return Err(CounterExhausted::generation());
        }
        Ok(generation)
    }

    fn ensure_lock_capacity(inner: &State) -> Result<(), CounterExhausted> {
        inner
            .lock_requests
            .checked_add(1)
            .ok_or_else(CounterExhausted::lock_requests)?;
        if inner.unlocked.is_some() {
            Self::next_generation(inner)?;
        }
        Ok(())
    }

    fn exhaust(inner: &mut State, error: CounterExhausted) {
        if inner.exhausted.is_some() {
            return;
        }
        if inner.unlocked.take().is_some() {
            inner.retired = Some(inner.generation);
        }
        inner.exhausted = Some(error);
    }

    fn lock_inner(inner: &mut State) -> u64 {
        if inner.unlocked.take().is_some() {
            inner.retired = Some(inner.generation);
            if let Ok(generation) = Self::next_generation(inner) {
                inner.generation = generation;
            } else {
                inner.exhausted = Some(CounterExhausted::generation());
            }
        }
        if inner.recall == Recall::Done {
            inner.recall = Recall::Ready;
        }
        inner.generation
    }

    /// Forgets the key; returns the new generation (unchanged when it was locked). Ordinary
    /// lifecycle locks may permit recall; explicit and idle locks suppress it.
    pub fn lock(&self) -> u64 {
        self.try_lock().unwrap_or_else(|error| {
            tracing::error!("cannot advance the keyring while locking: {error}");
            self.generation()
        })
    }

    /// Checked form of [`Self::lock`]. Exhaustion locks and permanently ends authority.
    pub fn try_lock(&self) -> Result<u64, CounterExhausted> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = inner.exhausted {
            return Err(error);
        }
        if let Err(error) = Self::ensure_lock_capacity(&inner) {
            Self::exhaust(&mut inner, error);
            return Err(error);
        }
        inner.lock_requests += 1;
        Ok(Self::lock_inner(&mut inner))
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
            if let Err(error) = Self::ensure_lock_capacity(&inner) {
                Self::exhaust(&mut inner, error);
                tracing::error!("cannot advance the keyring while idle-locking: {error}");
                return Some(inner.generation);
            }
            inner.lock_requests += 1;
            Some(Self::lock_inner(&mut inner))
        } else {
            None
        }
    }

    /// Holds the current unlocked generation against idle auto-lock until the returned lease is
    /// dropped. Manual [`Self::hold`] and [`Self::lock`] remain immediate.
    pub fn activity_lease(self: &Arc<Self>, generation: u64) -> Option<ActivityLease> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.exhausted.is_some() || inner.generation != generation || inner.unlocked.is_none() {
            return None;
        }
        if let Some(lease) = inner.activity_leases.get_mut(&generation) {
            lease.count = lease.count.checked_add(1)?;
        } else {
            inner.activity_leases.insert(
                generation,
                LeaseState {
                    count: 1,
                    started_at: self.clock.now(),
                },
            );
        }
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

    /// Identity of every lock request, including requests made while already locked.
    pub fn lock_request_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lock_requests
    }

    /// Coherent lifecycle observation used by asynchronous initializers and their monitor.
    pub fn lifecycle_snapshot(&self) -> (u64, u64) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.generation, inner.lock_requests)
    }

    /// Samples entry-owned state while holding the same fence as the keyring lifecycle values.
    pub fn lifecycle_snapshot_with<T>(&self, sample: impl FnOnce() -> T) -> (u64, u64, T) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.generation, inner.lock_requests, sample())
    }

    pub fn lifecycle_snapshot_with_and_then<T>(
        &self,
        sample: impl FnOnce() -> T,
        between: impl FnOnce(),
    ) -> (u64, u64, T) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let generation = inner.generation;
        between();
        (generation, inner.lock_requests, sample())
    }

    /// Whether `generation` is still the currently unlocked session.
    pub fn is_generation_unlocked(&self, generation: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.exhausted.is_none() && inner.generation == generation && inner.unlocked.is_some()
    }

    /// Notes that an unlocked vault is in use now.
    pub fn touch(&self) {
        let now = self.clock.now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.exhausted.is_none() && inner.unlocked.is_some() {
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
        if inner.exhausted.is_some() || inner.generation != generation || inner.unlocked.is_none() {
            return None;
        }
        if activity {
            inner.used_at = now;
        }
        Some(action())
    }

    /// Commits one already-prepared small file only while `generation` is current and unlocked.
    /// `commit` may perform one bounded atomic write (temporary file, fsync, rename). It may take
    /// no lock, call back into this keyring, serialize, encrypt, derive a key, use the network, join
    /// a thread, or wait. A concurrent lock is ordered entirely before or after the commit.
    pub fn with_commit<T>(
        &self,
        generation: u64,
        commit: impl FnOnce(&CommitProof) -> T,
    ) -> Option<T> {
        self.with_generation(generation, false, || commit(&CommitProof { _private: () }))
    }

    /// Commits one already-prepared completed-refresh file for a generation retired by lock.
    /// The body has the same bounded, lock-free contract as [`Self::with_commit`]. The one permit
    /// survives errors for retry, is consumed by success, and is cleared by the next unlock.
    pub fn with_retired_commit<T, E>(
        &self,
        retired_generation: u64,
        commit: impl FnOnce(&CommitProof) -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.unlocked.is_some() || inner.retired != Some(retired_generation) {
            return None;
        }
        let result = commit(&CommitProof { _private: () });
        if result.is_ok() {
            inner.retired = None;
        }
        Some(result)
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
    fn running_recall_cannot_publish_after_lock_counter_exhaustion() {
        let (_dir, vault, keyring, store) = setup();
        store.save("right phrase").unwrap();
        // Block the store read until the lock attempt has exhausted authority.
        let gate = store.0.lock().unwrap();
        keyring.inner.lock().unwrap().lock_requests = u64::MAX;
        assert!(keyring.recall(vec![vault]));
        assert_eq!(keyring.recall_state(), Recall::Running);
        assert_eq!(keyring.try_lock(), Err(CounterExhausted::lock_requests()));
        drop(gate);
        wait("recall finished", || keyring.recall_state() == Recall::Done);
        assert!(keyring.get().0.is_none());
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
    fn commit_fences_admission_rejection_and_a_concurrent_lock() {
        use std::sync::mpsc::channel;
        use std::sync::Barrier;

        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("commit fence", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("commit fence".into()),
        });
        assert_eq!(keyring.with_commit(generation, |_| 7), Some(7));

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (events_tx, events_rx) = channel();
        let commit_keyring = Arc::clone(&keyring);
        let commit_entered = Arc::clone(&entered);
        let commit_release = Arc::clone(&release);
        let commit_events = events_tx.clone();
        let commit = std::thread::spawn(move || {
            commit_keyring.with_commit(generation, |_| {
                commit_entered.wait();
                commit_release.wait();
                commit_events.send("commit exit").unwrap();
            })
        });
        entered.wait();

        let attempted = Arc::new(Barrier::new(2));
        let lock_keyring = Arc::clone(&keyring);
        let lock_attempted = Arc::clone(&attempted);
        let lock_events = events_tx;
        let lock = std::thread::spawn(move || {
            lock_attempted.wait();
            let locked = lock_keyring.lock();
            lock_events.send("lock return").unwrap();
            locked
        });
        attempted.wait();
        release.wait();

        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "commit exit"
        );
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "lock return"
        );
        assert_eq!(commit.join().unwrap(), Some(()));
        assert_eq!(lock.join().unwrap(), generation + 1);
        assert_eq!(keyring.with_commit(generation, |_| 9), None);
    }

    #[test]
    fn conditional_join_checks_generation_and_cancellation_under_the_keyring_fence() {
        let keyring = Keyring::new();
        let generation = keyring.generation();
        let lock_requests = keyring.lock_request_count();
        let key = SealKey::new("conditional join", Cost::MIN).unwrap();
        assert!(keyring
            .join_if_unchanged(
                generation,
                lock_requests,
                || false,
                &key,
                Zeroizing::new("conditional join".into()),
            )
            .is_none());
        assert!(keyring.get().0.is_none());

        keyring.lock();
        assert_eq!(keyring.generation(), generation);
        assert!(keyring
            .join_if_unchanged(
                generation,
                lock_requests,
                || true,
                &key,
                Zeroizing::new("conditional join".into()),
            )
            .is_none());

        keyring.unlock(Unlocked {
            key: SealKey::new("intervening unlock", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("intervening unlock".into()),
        });
        keyring.lock();
        assert!(keyring
            .join_if_unchanged(
                generation,
                lock_requests,
                || true,
                &key,
                Zeroizing::new("conditional join".into()),
            )
            .is_none());
        assert!(keyring.get().0.is_none());

        let current = keyring.generation();
        let current_lock_requests = keyring.lock_request_count();
        assert!(keyring
            .join_if_unchanged(
                current,
                current_lock_requests,
                || true,
                &key,
                Zeroizing::new("conditional join".into()),
            )
            .is_some());
        assert!(keyring.get().0.is_some());
    }

    #[test]
    fn retired_commit_is_retained_on_error_consumed_on_success_and_cleared_by_unlock() {
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("retired commit", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("retired commit".into()),
        });
        keyring.lock();
        assert_eq!(
            keyring.with_retired_commit(generation, |_| Err::<(), _>("disk full")),
            Some(Err("disk full"))
        );
        assert_eq!(
            keyring.with_retired_commit(generation, |_| Ok::<_, &str>(11)),
            Some(Ok(11))
        );
        assert_eq!(
            keyring.with_retired_commit(generation, |_| Ok::<_, &str>(12)),
            None
        );

        let next = keyring.unlock(Unlocked {
            key: SealKey::new("next unlock", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("next unlock".into()),
        });
        keyring.lock();
        keyring.unlock(Unlocked {
            key: SealKey::new("clears permit", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("clears permit".into()),
        });
        assert_eq!(
            keyring.with_retired_commit(next, |_| Ok::<_, &str>(())),
            None
        );
    }

    #[test]
    fn retired_commit_orders_a_concurrent_unlock_after_it() {
        use std::sync::mpsc::channel;
        use std::sync::Barrier;

        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("retired ordering", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("retired ordering".into()),
        });
        keyring.lock();
        let contender = Unlocked {
            key: SealKey::new("after retired", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("after retired".into()),
        };
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (events_tx, events_rx) = channel();
        let commit_keyring = Arc::clone(&keyring);
        let commit_entered = Arc::clone(&entered);
        let commit_release = Arc::clone(&release);
        let commit_events = events_tx.clone();
        let commit = std::thread::spawn(move || {
            commit_keyring.with_retired_commit(generation, |_| {
                commit_entered.wait();
                commit_release.wait();
                commit_events.send("commit exit").unwrap();
                Ok::<_, ()>(())
            })
        });
        entered.wait();

        let attempted = Arc::new(Barrier::new(2));
        let unlock_keyring = Arc::clone(&keyring);
        let unlock_attempted = Arc::clone(&attempted);
        let unlock_events = events_tx;
        let unlock = std::thread::spawn(move || {
            unlock_attempted.wait();
            let generation = unlock_keyring.unlock(contender);
            unlock_events.send("unlock return").unwrap();
            generation
        });
        attempted.wait();
        release.wait();

        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "commit exit"
        );
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "unlock return"
        );
        assert_eq!(commit.join().unwrap(), Some(Ok(())));
        assert!(unlock.join().is_ok());
    }

    fn seed_counters(keyring: &Keyring, generation: u64, lock_requests: u64) {
        let mut inner = keyring.inner.lock().unwrap();
        inner.generation = generation;
        inner.lock_requests = lock_requests;
    }

    #[test]
    fn lock_request_exhaustion_ends_authority_and_refuses_later_unlock() {
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("counter exhaustion", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("counter exhaustion".into()),
        });
        seed_counters(&keyring, generation, u64::MAX);
        let snapshot = keyring.lifecycle_snapshot();

        assert_eq!(keyring.try_lock(), Err(CounterExhausted::lock_requests()));
        assert!(keyring.get().0.is_none());
        assert!(!keyring.is_generation_unlocked(generation));
        assert_eq!(keyring.with_generation(generation, false, || 1), None);
        assert_eq!(keyring.with_commit(generation, |_| 2), None);
        assert_eq!(
            keyring.with_retired_commit(generation, |_| Ok::<_, ()>(3)),
            Some(Ok(3))
        );
        assert!(matches!(
            keyring.try_join_if_unchanged(
                snapshot.0,
                snapshot.1,
                || true,
                &SealKey::new("pending join", Cost::MIN).unwrap(),
                Zeroizing::new("pending join".into()),
            ),
            Err(error) if error == CounterExhausted::lock_requests()
        ));
        assert_eq!(
            keyring.try_unlock(Unlocked {
                key: SealKey::new("later unlock", Cost::MIN).unwrap(),
                passphrase: Zeroizing::new("later unlock".into()),
            }),
            Err(CounterExhausted::lock_requests())
        );
    }

    #[test]
    fn already_locked_pending_authentication_is_refused_after_exhaustion() {
        let keyring = Keyring::new();
        let generation = keyring.generation();
        seed_counters(&keyring, generation, u64::MAX);
        let snapshot = keyring.lifecycle_snapshot();

        assert_eq!(keyring.try_hold(), Err(CounterExhausted::lock_requests()));
        assert!(matches!(
            keyring.try_join_if_unchanged(
                snapshot.0,
                snapshot.1,
                || true,
                &SealKey::new("pending authentication", Cost::MIN).unwrap(),
                Zeroizing::new("pending authentication".into()),
            ),
            Err(error) if error == CounterExhausted::lock_requests()
        ));
    }

    #[test]
    fn generation_boundary_unlock_and_idle_expiry_fail_closed() {
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        seed_counters(&keyring, u64::MAX - 1, 0);
        assert_eq!(
            keyring.try_unlock(Unlocked {
                key: SealKey::new("last generation", Cost::MIN).unwrap(),
                passphrase: Zeroizing::new("last generation".into()),
            }),
            Err(CounterExhausted::generation())
        );
        assert!(keyring.get().0.is_none());

        let idle = Keyring::new_with_clock(clock.clone());
        let generation = idle.unlock(Unlocked {
            key: SealKey::new("idle boundary", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("idle boundary".into()),
        });
        seed_counters(&idle, generation, u64::MAX);
        clock.advance(Duration::from_secs(1));
        assert_eq!(idle.lock_if_idle(Duration::ZERO), Some(generation));
        assert!(!idle.is_generation_unlocked(generation));
        assert_eq!(
            idle.try_unlock(Unlocked {
                key: SealKey::new("idle later", Cost::MIN).unwrap(),
                passphrase: Zeroizing::new("idle later".into()),
            }),
            Err(CounterExhausted::lock_requests())
        );
    }

    #[test]
    fn legacy_hold_wrapper_locks_without_panicking_at_exhaustion() {
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("legacy hold", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("legacy hold".into()),
        });
        seed_counters(&keyring, generation, u64::MAX);

        assert_eq!(keyring.hold_generation(generation), Some(generation));
        assert!(!keyring.is_generation_unlocked(generation));
        assert_eq!(keyring.recall_state(), Recall::Held);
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
