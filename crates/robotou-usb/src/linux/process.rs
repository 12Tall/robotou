use crate::{UsbError, UsbErrorKind};
use std::io::Read as _;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_REAPER_CHILDREN: usize = 8;
const FALLBACK_SETTLE: Duration = Duration::from_secs(2);
const REAPER_RETRY: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Pending,
    Reaped(i32),
}

trait ProcessIdentitySource: Send + Sync {
    fn read_stat(&self, pid: i32) -> std::io::Result<Vec<u8>>;
}

struct RealProcessIdentitySource;

impl ProcessIdentitySource for RealProcessIdentitySource {
    fn read_stat(&self, pid: i32) -> std::io::Result<Vec<u8>> {
        let file = std::fs::File::open(format!("/proc/{pid}/stat"))?;
        read_bounded_process_stat(file)
    }
}

fn read_bounded_process_stat(reader: impl std::io::Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(PROCESS_STAT_LIMIT + 1);
    reader
        .take((PROCESS_STAT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
struct FixedProcessIdentitySource {
    result: Mutex<Option<std::io::Result<Vec<u8>>>>,
}

#[cfg(test)]
impl ProcessIdentitySource for FixedProcessIdentitySource {
    fn read_stat(&self, pid: i32) -> std::io::Result<Vec<u8>> {
        match self.result.lock().unwrap_or_else(|p| p.into_inner()).take() {
            Some(result) => result,
            None => Ok(format!(
                "{pid} (fixture child) S {} 424242 0\n",
                vec!["0"; 18].join(" ")
            )
            .into_bytes()),
        }
    }
}

#[cfg(test)]
struct AcknowledgedIdentityFailureSource {
    ready: std::path::PathBuf,
    state: Arc<FixtureState>,
}

#[cfg(test)]
impl ProcessIdentitySource for AcknowledgedIdentityFailureSource {
    fn read_stat(&self, _pid: i32) -> std::io::Result<Vec<u8>> {
        if !self
            .state
            .wait_for(Duration::from_secs(60), || self.ready.exists())
        {
            self.state
                .fail("identity fixture child did not acknowledge readiness");
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "identity fixture readiness timed out",
            ));
        }
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }
}

trait ProcessEffects: Send + Sync {
    fn cancel(&self) {}
    fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd>;
    fn pidfd_send_signal(&self, pidfd: RawFd, signal: i32) -> std::io::Result<()>;
    fn kill(&self, pid: i32, signal: i32) -> std::io::Result<()>;
    fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome>;
}

struct RealProcessEffects;

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SignalEffectsOracle(Arc<Mutex<Vec<(i32, i32)>>>);

#[cfg(test)]
impl SignalEffectsOracle {
    pub(crate) fn count(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
struct RecordingSignalEffects {
    oracle: SignalEffectsOracle,
}

#[cfg(test)]
impl ProcessEffects for RecordingSignalEffects {
    fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd> {
        RealProcessEffects.pidfd_open(pid)
    }

    fn pidfd_send_signal(&self, pidfd: RawFd, signal: i32) -> std::io::Result<()> {
        self.oracle
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((pidfd, signal));
        RealProcessEffects.pidfd_send_signal(pidfd, signal)
    }

    fn kill(&self, pid: i32, signal: i32) -> std::io::Result<()> {
        self.oracle
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((pid, signal));
        RealProcessEffects.kill(pid, signal)
    }

    fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome> {
        RealProcessEffects.waitid(idtype, id)
    }
}

impl ProcessEffects for RealProcessEffects {
    fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd> {
        loop {
            let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if raw != -1 {
                return Ok(unsafe { OwnedFd::from_raw_fd(raw as RawFd) });
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn pidfd_send_signal(&self, pidfd: RawFd, signal: i32) -> std::io::Result<()> {
        loop {
            let result = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd,
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if result == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn kill(&self, pid: i32, signal: i32) -> std::io::Result<()> {
        loop {
            if unsafe { libc::kill(pid, signal) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome> {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        loop {
            let result = unsafe {
                libc::waitid(idtype, id, info.as_mut_ptr(), libc::WEXITED | libc::WNOHANG)
            };
            if result == 0 {
                let info = unsafe { info.assume_init() };
                return if unsafe { info.si_pid() } == 0 {
                    Ok(WaitOutcome::Pending)
                } else {
                    Ok(WaitOutcome::Reaped(unsafe { info.si_status() }))
                };
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum LifecycleEvent {
    Signal(i32),
    Reap(i32),
    Handoff(i32),
    WaitFailure(i32),
}

#[cfg(test)]
pub(crate) type LifecycleOracle = Arc<Mutex<Vec<LifecycleEvent>>>;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct CancellationToken(Arc<FixtureState>);

#[cfg(test)]
impl CancellationToken {
    pub(crate) fn wait_for(&self, ready: impl FnMut() -> bool) -> bool {
        self.0.wait_for(Duration::from_secs(60), ready)
    }

    pub(crate) fn fail(&self, message: impl Into<String>) {
        self.0.fail(message);
    }
}

#[cfg(test)]
struct RegisteredProcess {
    pid: i32,
    pidfd: OwnedFd,
    child: Option<Child>,
}

#[cfg(test)]
#[derive(Default)]
struct FixtureRegistry {
    processes: std::collections::HashMap<usize, RegisteredProcess>,
    shutting_down: bool,
}

#[cfg(test)]
struct FixtureFifoRelease {
    path: std::path::PathBuf,
    peer_terminated: Arc<AtomicBool>,
    associated: bool,
}

#[cfg(test)]
type PendingFixtureRegistration = (
    std::path::PathBuf,
    std::path::PathBuf,
    Option<Arc<AtomicBool>>,
);

#[cfg(test)]
struct FixtureState {
    registry: Mutex<FixtureRegistry>,
    next_registration: AtomicUsize,
    fifo_releases: Mutex<Vec<FixtureFifoRelease>>,
    pending_registrations: Mutex<Vec<PendingFixtureRegistration>>,
    preparation_gate: Mutex<Option<(Arc<AtomicBool>, Arc<AtomicBool>)>>,
    worker_releases: Mutex<Vec<Arc<AtomicBool>>>,
    workers: Mutex<Vec<FixtureWorker>>,
    cancelled: Arc<AtomicBool>,
    effects: Arc<dyn ProcessEffects>,
    fired: AtomicBool,
    failure: Mutex<Option<String>>,
    notifier_generation: Mutex<u64>,
    notifier: std::sync::Condvar,
    watchdog_running: AtomicBool,
    watchdog_joined: AtomicBool,
    worker_count: AtomicUsize,
    force_worker_expiry: AtomicBool,
    worker_expiry_observed: AtomicBool,
}

#[cfg(test)]
impl FixtureState {
    fn notify(&self) {
        let mut generation = self
            .notifier_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *generation = generation.wrapping_add(1);
        self.notifier.notify_all();
    }

    fn fail(&self, message: impl Into<String>) {
        let mut failure = self
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if failure.is_none() {
            *failure = Some(message.into());
        }
        self.fired.store(true, Ordering::Release);
        self.cancelled.store(true, Ordering::Release);
        self.notify();
    }

    fn failure_message(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn wait_for(&self, bound: Duration, condition: impl FnMut() -> bool) -> bool {
        self.wait_for_inner(bound, true, condition)
    }

    fn wait_for_cleanup(&self, bound: Duration, condition: impl FnMut() -> bool) -> bool {
        self.wait_for_inner(bound, false, condition)
    }

    fn wait_for_inner(
        &self,
        bound: Duration,
        stop_on_failure: bool,
        mut condition: impl FnMut() -> bool,
    ) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            if condition() {
                return true;
            }
            if stop_on_failure
                && (self.fired.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire))
            {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let generation = self
                .notifier_generation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let observed = *generation;
            let park = remaining.min(Duration::from_millis(10));
            let (generation, _) = self
                .notifier
                .wait_timeout_while(generation, park, |value| *value == observed)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(generation);
        }
    }
}

#[cfg(test)]
struct FixtureWorker {
    name: String,
    handle: Option<thread::JoinHandle<()>>,
    completed: Arc<AtomicBool>,
}

#[cfg(test)]
fn open_blocked_fixture_pidfd(pid: i32, acknowledgement_ready: bool) -> std::io::Result<OwnedFd> {
    if !acknowledgement_ready {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "fixture process has not blocked on its acknowledgement",
        ));
    }
    RealProcessEffects.pidfd_open(pid)
}

#[cfg(test)]
fn register_fixture_pidfd(
    state: &FixtureState,
    pid: i32,
    pidfd: OwnedFd,
    child: Option<Child>,
) -> std::io::Result<usize> {
    let id = state.next_registration.fetch_add(1, Ordering::AcqRel);
    let mut registry = state
        .registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if registry.shutting_down || state.fired.load(Ordering::Acquire) {
        let _ = state
            .effects
            .pidfd_send_signal(pidfd.as_raw_fd(), libc::SIGKILL);
        drop(registry);
        let mut fd = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = poll_retry(std::slice::from_mut(&mut fd), 60_000);
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "process registration refused during fixture shutdown",
        ));
    }
    registry
        .processes
        .insert(id, RegisteredProcess { pid, pidfd, child });
    drop(registry);
    state.notify();
    Ok(id)
}

#[cfg(test)]
fn signal_registered(state: &FixtureState) {
    let registry = state
        .registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for process in registry.processes.values() {
        let _ = state
            .effects
            .pidfd_send_signal(process.pidfd.as_raw_fd(), libc::SIGKILL);
    }
}

#[cfg(test)]
fn release_fixture_fifo(
    path: &std::path::Path,
    peer_terminated: Option<&AtomicBool>,
    state: &FixtureState,
) -> Result<(), String> {
    release_fixture_fifo_after_attempt(path, peer_terminated, state, || {}, || false)
}

#[cfg(test)]
fn release_fixture_fifo_after_attempt(
    path: &std::path::Path,
    peer_terminated: Option<&AtomicBool>,
    state: &FixtureState,
    mut after_attempt: impl FnMut(),
    mut peer_proven_terminated: impl FnMut() -> bool,
) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut result = None;
    let completed = state.wait_for_cleanup(Duration::from_secs(60), || {
        let attempt = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
        after_attempt();
        match attempt {
            Ok(mut fifo) => {
                result = Some(fifo.write_all(b"x\n").map_err(|error| {
                    format!("cannot release fixture FIFO {}: {error}", path.display())
                }));
                true
            }
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                peer_terminated.is_some_and(|terminated| terminated.load(Ordering::Acquire))
                    || peer_proven_terminated()
            }
            Err(error) => {
                result = Some(Err(format!(
                    "cannot open fixture FIFO {}: {error}",
                    path.display()
                )));
                true
            }
        }
    });
    if !completed {
        return Err(format!(
            "fixture FIFO did not become writable by bound: {}",
            path.display()
        ));
    }
    result.unwrap_or(Ok(()))
}

#[cfg(test)]
fn registered_ready(process: &RegisteredProcess) -> bool {
    let mut fd = libc::pollfd {
        fd: process.pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    poll_retry(std::slice::from_mut(&mut fd), 0).is_ok_and(|count| count == 1)
}

#[cfg(test)]
fn wait_registered(state: &FixtureState, bound: Duration) -> Result<(), String> {
    let complete = state.wait_for_cleanup(bound, || {
        let mut registry = state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ready = registry
            .processes
            .iter()
            .filter_map(|(id, process)| registered_ready(process).then_some(*id))
            .collect::<Vec<_>>();
        for id in ready {
            if let Some(mut process) = registry.processes.remove(&id) {
                if let Some(mut child) = process.child.take() {
                    match child.try_wait() {
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => {
                            process.child = Some(child);
                            registry.processes.insert(id, process);
                        }
                    }
                }
            }
        }
        registry.processes.is_empty()
    });
    if complete {
        Ok(())
    } else {
        let live = state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .processes
            .values()
            .map(|process| process.pid.to_string())
            .collect::<Vec<_>>();
        Err(format!(
            "fixture processes did not terminate by bound: {live:?}"
        ))
    }
}

#[cfg(test)]
fn settle_fixture_workers(state: &FixtureState, bound: Duration) -> Vec<String> {
    let mut failures = Vec::new();
    let mut workers = state
        .workers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for worker in workers.iter_mut() {
        let forced = state.force_worker_expiry.swap(false, Ordering::AcqRel);
        if forced {
            state.worker_expiry_observed.store(true, Ordering::Release);
            state.notify();
        }
        let first =
            !forced && state.wait_for_cleanup(bound, || worker.completed.load(Ordering::Acquire));
        if !first {
            state.fired.store(true, Ordering::Release);
            for release in state
                .worker_releases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
            {
                release.store(true, Ordering::Release);
            }
            state.notify();
            if !state.wait_for_cleanup(bound, || worker.completed.load(Ordering::Acquire)) {
                failures.push(format!(
                    "fixture worker {:?} remained stuck after escalation",
                    worker.name
                ));
                continue;
            }
            failures.push(format!(
                "fixture worker {:?} ignored cancellation for {bound:?}",
                worker.name
            ));
        }
        if let Some(handle) = worker.handle.take() {
            if handle.join().is_err() {
                failures.push(format!("fixture worker {:?} panicked", worker.name));
            }
        }
    }
    failures
}

#[cfg(test)]
struct FixtureOwner {
    state: Arc<FixtureState>,
    watchdog: Mutex<Option<thread::JoinHandle<()>>>,
    stop: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    tempdirs: Mutex<Vec<tempfile::TempDir>>,
    join_bound: Duration,
    watchdog_deadline: Duration,
}

#[cfg(test)]
impl FixtureOwner {
    fn activate(&self) {
        let mut watchdog = self
            .watchdog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if watchdog.is_some() {
            return;
        }
        let (stop, receiver) = std::sync::mpsc::channel();
        *self
            .stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stop);
        let state = self.state.clone();
        let deadline = self.watchdog_deadline;
        *watchdog = Some(
            thread::Builder::new()
                .name("robotou-usb-test-watchdog".into())
                .spawn(move || {
                    state.watchdog_running.store(true, Ordering::Release);
                    state.notify();
                    match receiver.recv_timeout(deadline) {
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            state.fail("process fixture watchdog fired");
                            signal_registered(&state);
                        }
                    }
                    state.watchdog_running.store(false, Ordering::Release);
                    state.notify();
                })
                .expect("fixture watchdog"),
        );
    }

    fn register_pidfd(
        &self,
        pid: i32,
        pidfd: OwnedFd,
        child: Option<Child>,
    ) -> std::io::Result<usize> {
        let id = register_fixture_pidfd(&self.state, pid, pidfd, child)?;
        self.activate();
        Ok(id)
    }

    fn register(&self, pid: i32, child: Option<Child>) -> std::io::Result<usize> {
        let pidfd = RealProcessEffects.pidfd_open(pid)?;
        self.register_pidfd(pid, pidfd, child)
    }

    fn retire(&self, id: usize) {
        self.state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .processes
            .remove(&id);
        self.state.notify();
    }

    fn retain_child(&self, id: usize, child: Child) {
        if let Some(process) = self
            .state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .processes
            .get_mut(&id)
        {
            process.child = Some(child);
        }
        self.state.notify();
    }
}

#[cfg(test)]
impl Drop for FixtureOwner {
    fn drop(&mut self) {
        let mut failures = Vec::new();
        {
            let mut registry = self
                .state
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.shutting_down = true;
            self.state.cancelled.store(true, Ordering::Release);
        }
        self.state.notify();
        for release in self
            .state
            .worker_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            release.store(true, Ordering::Release);
        }
        signal_registered(&self.state);
        for release in self
            .state
            .fifo_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            if let Err(error) =
                release_fixture_fifo(&release.path, Some(&release.peer_terminated), &self.state)
            {
                failures.push(error);
            }
        }
        if let Err(error) = wait_registered(&self.state, self.join_bound) {
            failures.push(error);
        }
        failures.extend(settle_fixture_workers(&self.state, self.join_bound));
        if let Some(stop) = self
            .stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = stop.send(());
        }
        if let Some(watchdog) = self
            .watchdog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            if watchdog.join().is_err() {
                failures.push("fixture watchdog panicked".into());
            }
            self.state.watchdog_joined.store(true, Ordering::Release);
        }
        if self.state.watchdog_running.load(Ordering::Acquire) {
            failures.push("fixture watchdog did not terminate".into());
        }
        if self.state.worker_count.load(Ordering::Acquire) != 0 {
            failures.push("fixture workers did not all terminate".into());
        }
        self.tempdirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        if let Some(failure) = self.state.failure_message() {
            failures.push(failure);
        }
        if !failures.is_empty() && !thread::panicking() {
            panic!("{}", failures.join("; "));
        }
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct ProcessFixture {
    owner: Arc<FixtureOwner>,
}

#[cfg(test)]
pub(crate) struct FixtureChild {
    child: Option<Child>,
    owner: Arc<FixtureOwner>,
    registration: Option<usize>,
}

#[cfg(test)]
impl std::ops::Deref for FixtureChild {
    type Target = Child;
    fn deref(&self) -> &Self::Target {
        self.child.as_ref().expect("fixture child is live")
    }
}

#[cfg(test)]
impl std::ops::DerefMut for FixtureChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.child.as_mut().expect("fixture child is live")
    }
}

#[cfg(test)]
impl FixtureChild {
    fn into_child(mut self) -> (Child, ProcessRegistration) {
        let child = self.child.take().expect("fixture child is live");
        let registration = ProcessRegistration {
            owner: self.owner.clone(),
            id: self.registration.take().expect("fixture registration"),
        };
        (child, registration)
    }

    fn settle_unregistered(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let state = self.owner.state.clone();
            let reaped = state.wait_for_cleanup(Duration::from_secs(60), || {
                matches!(child.try_wait(), Ok(Some(_)))
            });
            if !reaped {
                state.fail("unregistered fixture child could not be reaped");
                self.child = Some(child);
            }
        }
    }
}

#[cfg(test)]
impl Drop for FixtureChild {
    fn drop(&mut self) {
        match (self.child.take(), self.registration.take()) {
            (Some(child), Some(id)) => self.owner.retain_child(id, child),
            (Some(child), None) => {
                self.child = Some(child);
                self.settle_unregistered();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
impl ProcessFixture {
    pub(crate) fn new() -> Self {
        Self::with_deadline(Duration::from_secs(60))
    }

    pub(crate) fn with_deadline(deadline: Duration) -> Self {
        Self::with_effects(deadline, Arc::new(RealProcessEffects))
    }

    fn with_effects(deadline: Duration, effects: Arc<dyn ProcessEffects>) -> Self {
        let state = Arc::new(FixtureState {
            registry: Mutex::new(FixtureRegistry::default()),
            next_registration: AtomicUsize::new(1),
            fifo_releases: Mutex::new(Vec::new()),
            pending_registrations: Mutex::new(Vec::new()),
            preparation_gate: Mutex::new(None),
            worker_releases: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
            cancelled: Arc::new(AtomicBool::new(false)),
            effects,
            fired: AtomicBool::new(false),
            failure: Mutex::new(None),
            notifier_generation: Mutex::new(0),
            notifier: std::sync::Condvar::new(),
            watchdog_running: AtomicBool::new(false),
            watchdog_joined: AtomicBool::new(false),
            worker_count: AtomicUsize::new(0),
            force_worker_expiry: AtomicBool::new(false),
            worker_expiry_observed: AtomicBool::new(false),
        });
        Self {
            owner: Arc::new(FixtureOwner {
                state,
                watchdog: Mutex::new(None),
                stop: Mutex::new(None),
                tempdirs: Mutex::new(Vec::new()),
                join_bound: Duration::from_secs(60),
                watchdog_deadline: deadline,
            }),
        }
    }

    pub(crate) fn tempdir(&self) -> std::path::PathBuf {
        let tempdir = tempfile::tempdir().expect("fixture tempdir");
        let path = tempdir.path().to_path_buf();
        self.owner
            .tempdirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(tempdir);
        path
    }

    pub(crate) fn context(&self) -> TestProcessContext {
        self.context_with_clock(Arc::new(crate::RealClock::default()))
    }

    pub(crate) fn context_with_clock(&self, clock: Arc<dyn crate::Clock>) -> TestProcessContext {
        TestProcessContext::with_fixture(
            self.owner.clone(),
            Arc::new(RealProcessEffects),
            MAX_REAPER_CHILDREN,
            clock,
        )
    }

    pub(crate) fn intercepted_signal_context(&self) -> TestProcessContext {
        TestProcessContext::with_fixture(
            self.owner.clone(),
            Arc::new(InterceptSignalsEffects),
            MAX_REAPER_CHILDREN,
            Arc::new(crate::RealClock::default()),
        )
    }

    pub(crate) fn recorded_signal_context(&self) -> (TestProcessContext, SignalEffectsOracle) {
        let oracle = SignalEffectsOracle::default();
        let context = TestProcessContext::with_fixture(
            self.owner.clone(),
            Arc::new(RecordingSignalEffects {
                oracle: oracle.clone(),
            }),
            MAX_REAPER_CHILDREN,
            Arc::new(crate::RealClock::default()),
        );
        (context, oracle)
    }

    pub(crate) fn failing_pidfd_open_reap_context(
        &self,
        ready: std::path::PathBuf,
        clock: Arc<dyn crate::Clock>,
    ) -> TestProcessContext {
        TestProcessContext::with_fixture(
            self.owner.clone(),
            Arc::new(FailingOpenRealWaitEffects {
                ready,
                state: self.owner.state.clone(),
            }),
            1,
            clock,
        )
    }

    pub(crate) fn failing_pidfd_open_context_with_clock(
        &self,
        clock: Arc<dyn crate::Clock>,
    ) -> TestProcessContext {
        TestProcessContext::with_fixture(self.owner.clone(), Arc::new(FailingOpenEffects), 1, clock)
    }

    fn context_with_effects(
        &self,
        effects: Arc<dyn ProcessEffects>,
        maximum: usize,
    ) -> TestProcessContext {
        TestProcessContext::with_fixture(
            self.owner.clone(),
            effects,
            maximum,
            Arc::new(crate::RealClock::default()),
        )
    }

    pub(crate) fn fake_process_protocol(&self, path: std::path::PathBuf) -> std::path::PathBuf {
        use std::os::unix::ffi::OsStrExt as _;
        let ack = path.with_extension("ack.fifo");
        let ack_c = std::ffi::CString::new(ack.as_os_str().as_bytes()).expect("ack path");
        assert_eq!(unsafe { libc::mkfifo(ack_c.as_ptr(), 0o600) }, 0);
        ack
    }

    pub(crate) fn fake_process_rust(&self, path: std::path::PathBuf) -> String {
        let ack = self.fake_process_protocol(path.clone());
        let peer_terminated = self
            .owner
            .state
            .fifo_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter_mut()
            .rev()
            .find(|release| !release.associated)
            .map(|release| {
                release.associated = true;
                release.peer_terminated.clone()
            });
        self.owner
            .state
            .pending_registrations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((path.clone(), ack.clone(), peer_terminated));
        format!(
            r#"{{ let pid_path = std::path::Path::new({path:?}); let tmp = pid_path.with_extension(format!("tmp.{{}}", std::process::id())); std::fs::write(&tmp, std::process::id().to_string()).unwrap(); std::fs::rename(&tmp, pid_path).unwrap(); let mut ack = std::fs::File::open({ack:?}).unwrap(); let mut byte = [0_u8; 1]; std::io::Read::read_exact(&mut ack, &mut byte).unwrap(); }}"#
        )
    }

    pub(crate) fn watch_pid_file(&self, path: std::path::PathBuf) {
        let ack = self.fake_process_protocol(path.clone());
        self.watch_pid_file_with_ack(path, ack, None);
    }

    fn start_pending_registrations(&self) {
        let pending = std::mem::take(
            &mut *self
                .owner
                .state
                .pending_registrations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for (path, ack, peer_terminated) in pending {
            self.watch_pid_file_with_ack(path, ack, peer_terminated);
        }
    }

    fn watch_pid_file_with_ack(
        &self,
        path: std::path::PathBuf,
        ack: std::path::PathBuf,
        peer_terminated: Option<Arc<AtomicBool>>,
    ) {
        let state = self.owner.state.clone();
        self.spawn_worker("fixture-pid-registration", move |cancel| {
            if !cancel.wait_for(|| path.exists()) {
                cancel.fail(format!(
                    "fixture PID file was not published: {}",
                    path.display()
                ));
                return;
            }
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    cancel.fail(format!(
                        "cannot read fixture PID file {}: {error}",
                        path.display()
                    ));
                    return;
                }
            };
            let pid = match text.trim().parse::<i32>() {
                Ok(pid) if pid > 0 => pid,
                _ => {
                    cancel.fail(format!(
                        "invalid fixture PID file {}: {text:?}",
                        path.display()
                    ));
                    return;
                }
            };
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut acknowledgement = None;
            if !cancel.wait_for(|| {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&ack)
                {
                    Ok(fifo) => {
                        acknowledgement = Some(fifo);
                        true
                    }
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => false,
                    Err(error) => {
                        cancel.fail(format!(
                            "cannot reach blocked fixture process {pid}: {error}"
                        ));
                        true
                    }
                }
            }) {
                return;
            }
            let pidfd = match open_blocked_fixture_pidfd(pid, acknowledgement.is_some()) {
                Ok(pidfd) => pidfd,
                Err(error) => {
                    cancel.fail(format!("cannot open fixture pidfd for {pid}: {error}"));
                    return;
                }
            };
            let id = match register_fixture_pidfd(&state, pid, pidfd, None) {
                Ok(id) => id,
                Err(error) => {
                    cancel.fail(format!("cannot register fixture process {pid}: {error}"));
                    return;
                }
            };
            use std::io::Write as _;
            if acknowledgement
                .as_mut()
                .is_none_or(|fifo| fifo.write_all(b"x").is_err())
            {
                cancel.fail(format!("cannot acknowledge fixture process {pid}"));
                return;
            }
            let _ = cancel.wait_for(|| {
                let registry = state
                    .registry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                registry.processes.get(&id).is_none_or(registered_ready)
            });
            let mut registry = state
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if registry.processes.get(&id).is_some_and(registered_ready) {
                registry.processes.remove(&id);
                if let Some(peer_terminated) = &peer_terminated {
                    peer_terminated.store(true, Ordering::Release);
                }
            }
        });
    }

    pub(crate) fn release_fifo_on_drop(&self, path: std::path::PathBuf) {
        let peer_terminated = Arc::new(AtomicBool::new(false));
        let associated = self
            .owner
            .state
            .pending_registrations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter_mut()
            .rev()
            .find(|(_, _, peer)| peer.is_none())
            .is_some_and(|(_, _, peer)| {
                *peer = Some(peer_terminated.clone());
                true
            });
        self.owner
            .state
            .fifo_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(FixtureFifoRelease {
                path,
                peer_terminated,
                associated,
            });
    }

    pub(crate) fn release_fifo(&self, path: &std::path::Path) {
        self.release_fifo_or_terminated(path, || false);
    }

    pub(crate) fn release_fifo_or_terminated(
        &self,
        path: &std::path::Path,
        peer_terminated: impl FnMut() -> bool,
    ) {
        let registered_peer = self
            .owner
            .state
            .fifo_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|release| release.path == path)
            .map(|release| release.peer_terminated.clone());
        release_fixture_fifo_after_attempt(
            path,
            registered_peer.as_deref(),
            &self.owner.state,
            || {},
            peer_terminated,
        )
        .expect("release fixture FIFO");
        self.owner
            .state
            .fifo_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|release| release.path != path);
    }

    fn inject_watchdog_expiry(&self) {
        self.owner.state.fail("process fixture watchdog fired");
        signal_registered(&self.owner.state);
    }

    pub(crate) fn release_flag_on_drop(&self, release: Arc<AtomicBool>) {
        self.owner
            .state
            .worker_releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(release);
    }

    pub(crate) fn spawn_command(
        &self,
        command: &mut std::process::Command,
    ) -> std::io::Result<FixtureChild> {
        let child = command.spawn()?;
        let mut owned = FixtureChild {
            child: Some(child),
            owner: self.owner.clone(),
            registration: None,
        };
        let pid = owned.child.as_ref().expect("owned child").id() as i32;
        match self.owner.register(pid, None) {
            Ok(id) => {
                owned.registration = Some(id);
                Ok(owned)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn wait_child(
        &self,
        child: &mut FixtureChild,
    ) -> std::io::Result<std::process::ExitStatus> {
        let ready = self.owner.state.wait_for(Duration::from_secs(60), || {
            child
                .child
                .as_mut()
                .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
        });
        if !ready {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "fixture child wait timed out",
            ));
        }
        let status = child.child.as_mut().expect("fixture child is live").wait();
        if status.is_ok() {
            if let Some(id) = child.registration.take() {
                self.owner.retire(id);
            }
            child.child.take();
        }
        status
    }

    pub(crate) fn command_status(
        &self,
        command: &mut std::process::Command,
    ) -> std::io::Result<std::process::ExitStatus> {
        let gate = self
            .owner
            .state
            .preparation_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some((entered, release)) = gate {
            entered.store(true, Ordering::Release);
            self.owner.state.notify();
            if !self
                .owner
                .state
                .wait_for_cleanup(Duration::from_secs(60), || release.load(Ordering::Acquire))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "preparation barrier timed out",
                ));
            }
        }
        let mut child = command.spawn()?;
        let ready = self.owner.state.wait_for(Duration::from_secs(60), || {
            matches!(child.try_wait(), Ok(Some(_)))
        });
        if !ready {
            let _ = child.kill();
            let reaped = self
                .owner
                .state
                .wait_for_cleanup(Duration::from_secs(60), || {
                    matches!(child.try_wait(), Ok(Some(_)))
                });
            if !reaped {
                self.owner
                    .state
                    .fail("preparation command could not be reaped");
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "preparation command timed out",
            ));
        }
        let status = child.wait();
        if status.as_ref().is_ok_and(std::process::ExitStatus::success) {
            self.start_pending_registrations();
        }
        status
    }

    pub(crate) fn spawn_worker(
        &self,
        name: &str,
        function: impl FnOnce(CancellationToken) + Send + 'static,
    ) {
        let token = CancellationToken(self.owner.state.clone());
        let completed = Arc::new(AtomicBool::new(false));
        let worker_completed = completed.clone();
        let state = self.owner.state.clone();
        state.worker_count.fetch_add(1, Ordering::AcqRel);
        let handle = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                function(token);
                worker_completed.store(true, Ordering::Release);
                state.worker_count.fetch_sub(1, Ordering::AcqRel);
                state.notify();
            })
            .expect("fixture worker");
        self.owner
            .state
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(FixtureWorker {
                name: name.into(),
                handle: Some(handle),
                completed,
            });
    }

    pub(crate) fn wait_for(&self, message: &str, ready: impl FnMut() -> bool) {
        if !self.owner.state.wait_for(Duration::from_secs(60), ready) {
            let detail = self
                .owner
                .state
                .failure_message()
                .unwrap_or_else(|| message.into());
            panic!("{detail}");
        }
    }

    pub(crate) fn wait_until(&self, message: &str, ready: impl FnMut() -> bool) {
        self.wait_for(message, ready);
    }
}

#[cfg(test)]
struct ProcessRegistration {
    owner: Arc<FixtureOwner>,
    id: usize,
}

#[cfg(test)]
impl ProcessRegistration {
    fn signal(&self, signal: i32) {
        if let Some(process) = self
            .owner
            .state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .processes
            .get(&self.id)
        {
            let _ = RealProcessEffects.pidfd_send_signal(process.pidfd.as_raw_fd(), signal);
        }
    }
}

#[cfg(test)]
impl Drop for ProcessRegistration {
    fn drop(&mut self) {
        self.owner.retire(self.id);
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestProcessContext {
    reaper: Arc<Reaper>,
    pub(crate) oracle: LifecycleOracle,
    fixture: Arc<FixtureOwner>,
    pub(crate) clock: Arc<dyn crate::Clock>,
    identity_source: Arc<dyn ProcessIdentitySource>,
}

#[cfg(test)]
impl std::fmt::Debug for TestProcessContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("TestProcessContext").finish()
    }
}

#[cfg(test)]
impl TestProcessContext {
    pub(crate) fn new() -> Self {
        Self::new_with_clock(Arc::new(crate::RealClock::default()))
    }

    pub(crate) fn new_with_clock(clock: Arc<dyn crate::Clock>) -> Self {
        ProcessFixture::new().context_with_clock(clock)
    }

    fn with_fixture(
        fixture: Arc<FixtureOwner>,
        effects: Arc<dyn ProcessEffects>,
        maximum: usize,
        clock: Arc<dyn crate::Clock>,
    ) -> Self {
        Self {
            reaper: create_reaper(effects, maximum, Some(fixture.state.clone()))
                .expect("test reaper"),
            oracle: Arc::new(Mutex::new(Vec::new())),
            fixture,
            clock,
            identity_source: Arc::new(FixedProcessIdentitySource {
                result: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn with_identity_result(mut self, result: std::io::Result<Vec<u8>>) -> Self {
        self.identity_source = Arc::new(FixedProcessIdentitySource {
            result: Mutex::new(Some(result)),
        });
        self
    }

    pub(crate) fn with_identity_failure_after(mut self, ready: std::path::PathBuf) -> Self {
        self.identity_source = Arc::new(AcknowledgedIdentityFailureSource {
            ready,
            state: self.fixture.state.clone(),
        });
        self
    }

    pub(crate) fn reserved(&self) -> usize {
        self.reaper.reserved.load(Ordering::Acquire)
    }

    pub(crate) fn settle_real_children(&self) {
        let available = self.fixture.state.wait_for(Duration::from_secs(60), || {
            !self
                .reaper
                .entries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
                || self.reserved() == 0
        });
        assert!(available, "test reaper did not return owned children");
        let entries = self
            .reaper
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect::<Vec<_>>();
        let mut uncertain = Vec::new();
        for entry in entries {
            if let Some(registration) = &entry._registration {
                registration.signal(libc::SIGKILL);
            }
            let mut wait_error = None;
            let reaped =
                self.fixture.state.wait_for(Duration::from_secs(60), || {
                    match reap_entry(&RealProcessEffects, &entry) {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(error) => {
                            wait_error = Some(error);
                            true
                        }
                    }
                });
            if !reaped || wait_error.is_some() {
                uncertain.push(entry);
            }
        }
        if !uncertain.is_empty() {
            self.reaper
                .entries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(uncertain);
            panic!("test child cleanup ended without proven reap");
        }
    }
}

#[cfg(test)]
struct InterceptSignalsEffects;

#[cfg(test)]
impl ProcessEffects for InterceptSignalsEffects {
    fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd> {
        RealProcessEffects.pidfd_open(pid)
    }

    fn pidfd_send_signal(&self, _pidfd: RawFd, _signal: i32) -> std::io::Result<()> {
        Ok(())
    }

    fn kill(&self, _pid: i32, _signal: i32) -> std::io::Result<()> {
        Ok(())
    }

    fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome> {
        RealProcessEffects.waitid(idtype, id)
    }
}

#[cfg(test)]
struct FailingOpenRealWaitEffects {
    ready: std::path::PathBuf,
    state: Arc<FixtureState>,
}

#[cfg(test)]
impl ProcessEffects for FailingOpenRealWaitEffects {
    fn pidfd_open(&self, _pid: i32) -> std::io::Result<OwnedFd> {
        let _ = self
            .state
            .wait_for(Duration::from_secs(60), || self.ready.exists());
        Err(std::io::Error::from_raw_os_error(libc::EMFILE))
    }

    fn pidfd_send_signal(&self, _pidfd: RawFd, _signal: i32) -> std::io::Result<()> {
        Ok(())
    }

    fn kill(&self, pid: i32, signal: i32) -> std::io::Result<()> {
        RealProcessEffects.kill(pid, signal)
    }

    fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome> {
        RealProcessEffects.waitid(idtype, id)
    }
}

#[cfg(test)]
struct FailingOpenEffects;

#[cfg(test)]
impl ProcessEffects for FailingOpenEffects {
    fn pidfd_open(&self, _pid: i32) -> std::io::Result<OwnedFd> {
        Err(std::io::Error::from_raw_os_error(libc::EMFILE))
    }

    fn pidfd_send_signal(&self, _pidfd: RawFd, _signal: i32) -> std::io::Result<()> {
        Ok(())
    }

    fn kill(&self, _pid: i32, _signal: i32) -> std::io::Result<()> {
        Ok(())
    }

    fn waitid(&self, _idtype: libc::idtype_t, _id: libc::id_t) -> std::io::Result<WaitOutcome> {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }
}

pub(crate) struct ReaperPermit {
    reserved: Arc<AtomicUsize>,
    owned: bool,
}

impl ReaperPermit {
    fn acquire(reserved: Arc<AtomicUsize>, maximum: usize) -> Result<Self, UsbError> {
        reserve(&reserved, maximum)?;
        Ok(Self {
            reserved,
            owned: true,
        })
    }

    fn transfer(mut self) -> Self {
        self.owned = false;
        Self {
            reserved: self.reserved.clone(),
            owned: true,
        }
    }
}

fn reserve(counter: &AtomicUsize, maximum: usize) -> Result<(), UsbError> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= maximum {
            return Err(UsbError::new(
                UsbErrorKind::TooManyUnsettled,
                "too many unsettled USB helper processes (limit 8)",
            ));
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(()),
            Err(next) => current = next,
        }
    }
}

impl Drop for ReaperPermit {
    fn drop(&mut self) {
        if self.owned {
            self.reserved.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailure {
    Unsupported,
    Other(i32),
}

fn classify_probe(pidfd_errno: Option<i32>, waitid_errno: Option<i32>) -> Result<(), ProbeFailure> {
    if let Some(errno) = pidfd_errno {
        return if matches!(errno, libc::EINVAL | libc::ENOSYS) {
            Err(ProbeFailure::Unsupported)
        } else {
            Err(ProbeFailure::Other(errno))
        };
    }
    match waitid_errno {
        Some(libc::ECHILD) => Ok(()),
        Some(libc::EINVAL | libc::ENOSYS) => Err(ProbeFailure::Unsupported),
        Some(errno) => Err(ProbeFailure::Other(errno)),
        None => Err(ProbeFailure::Other(0)),
    }
}

fn probe_pidfd_waitid() -> Result<(), UsbError> {
    static PROBE: OnceLock<Result<(), ProbeFailure>> = OnceLock::new();
    match *PROBE.get_or_init(|| {
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) };
        if raw == -1 {
            return classify_probe(Some(last_errno()), None);
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw as RawFd) };
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let result = unsafe {
            libc::waitid(
                libc::P_PIDFD,
                fd.as_raw_fd() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG,
            )
        };
        if result == -1 {
            classify_probe(None, Some(last_errno()))
        } else {
            classify_probe(None, None)
        }
    }) {
        Ok(()) => Ok(()),
        Err(ProbeFailure::Unsupported) => Err(UsbError::new(
            UsbErrorKind::Unsupported,
            "pidfd supervision requires Linux 5.4 or newer",
        )),
        Err(ProbeFailure::Other(errno)) => Err(UsbError::new(
            UsbErrorKind::Command,
            format!(
                "cannot probe pidfd supervision: {}",
                std::io::Error::from_raw_os_error(errno)
            ),
        )),
    }
}

pub(crate) struct SpawnAdmission {
    permit: Option<ReaperPermit>,
    reaper: Arc<Reaper>,
    clock: Arc<dyn crate::Clock>,
    identity_source: Arc<dyn ProcessIdentitySource>,
    #[cfg(test)]
    oracle: Option<LifecycleOracle>,
    #[cfg(test)]
    fixture: Option<Arc<FixtureOwner>>,
}

impl SpawnAdmission {
    pub(crate) fn acquire_with_clock(clock: Arc<dyn crate::Clock>) -> Result<Self, UsbError> {
        Self::acquire_for(
            global_reaper()?,
            clock,
            Arc::new(RealProcessIdentitySource),
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_context(context: &TestProcessContext) -> Result<Self, UsbError> {
        Self::acquire_for(
            context.reaper.clone(),
            context.clock.clone(),
            context.identity_source.clone(),
            Some(context.oracle.clone()),
            Some(context.fixture.clone()),
        )
    }

    fn acquire_for(
        reaper: Arc<Reaper>,
        clock: Arc<dyn crate::Clock>,
        identity_source: Arc<dyn ProcessIdentitySource>,
        #[cfg(test)] oracle: Option<LifecycleOracle>,
        #[cfg(test)] fixture: Option<Arc<FixtureOwner>>,
    ) -> Result<Self, UsbError> {
        #[cfg(test)]
        if FAIL_NEXT_ADMISSION.with(|fail| fail.replace(false)) {
            return Err(UsbError::new(
                UsbErrorKind::TooManyUnsettled,
                "injected reaper capacity refusal",
            ));
        }
        probe_pidfd_waitid()?;
        let permit = ReaperPermit::acquire(reaper.reserved.clone(), reaper.maximum)?;
        Ok(Self {
            permit: Some(permit),
            reaper,
            clock,
            identity_source,
            #[cfg(test)]
            oracle,
            #[cfg(test)]
            fixture,
        })
    }
}

#[cfg(test)]
struct UnregisteredChild {
    child: Option<Child>,
    state: Arc<FixtureState>,
}

#[cfg(test)]
impl UnregisteredChild {
    fn new(child: Child, state: Arc<FixtureState>) -> Self {
        Self {
            child: Some(child),
            state,
        }
    }

    fn child(&self) -> &Child {
        self.child.as_ref().expect("unregistered child is owned")
    }

    fn take(&mut self) -> Child {
        self.child.take().expect("unregistered child is owned")
    }
}

#[cfg(test)]
impl Drop for UnregisteredChild {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.kill();
        let reaped = self.state.wait_for_cleanup(Duration::from_secs(60), || {
            matches!(child.try_wait(), Ok(Some(_)))
        });
        if !reaped {
            self.state
                .fail("spawned child was not reaped after registration failure");
        }
    }
}

const PROCESS_STAT_LIMIT: usize = 4096;

fn invalid_process_identity(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

fn parse_process_start_time_ticks(bytes: &[u8], expected_pid: i32) -> std::io::Result<u64> {
    if bytes.len() > PROCESS_STAT_LIMIT {
        return Err(invalid_process_identity(
            "child process identity is oversized",
        ));
    }
    let open = bytes
        .iter()
        .position(|byte| *byte == b'(')
        .ok_or_else(|| invalid_process_identity("child process identity is malformed"))?;
    let pid = bytes[..open]
        .strip_suffix(b" ")
        .ok_or_else(|| invalid_process_identity("child process identity is malformed"))?;
    if pid.is_empty()
        || !pid.iter().all(u8::is_ascii_digit)
        || std::str::from_utf8(pid)
            .ok()
            .and_then(|value| value.parse::<i32>().ok())
            != Some(expected_pid)
    {
        return Err(invalid_process_identity(
            "child process identity names the wrong process",
        ));
    }
    let close = bytes
        .iter()
        .rposition(|byte| *byte == b')')
        .filter(|close| *close > open)
        .ok_or_else(|| invalid_process_identity("child process identity is malformed"))?;
    let suffix = &bytes[close + 1..];
    if suffix.len() < 3 || suffix[0] != b' ' || suffix[2] != b' ' {
        return Err(invalid_process_identity(
            "child process identity has invalid framing",
        ));
    }
    let mut tokens = suffix[1..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|token| !token.is_empty());
    let state = tokens
        .next()
        .ok_or_else(|| invalid_process_identity("child process identity is incomplete"))?;
    if state.len() != 1
        || !matches!(
            state[0],
            b'R' | b'S' | b'D' | b'T' | b't' | b'X' | b'Z' | b'P' | b'I'
        )
    {
        return Err(invalid_process_identity(
            "child process identity has an invalid state",
        ));
    }
    let token = tokens
        .nth(18)
        .ok_or_else(|| invalid_process_identity("child process identity is incomplete"))?;
    if token.is_empty() || !token.iter().all(u8::is_ascii_digit) {
        return Err(invalid_process_identity(
            "child process identity has an invalid start time",
        ));
    }
    let value = std::str::from_utf8(token)
        .ok()
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|value| *value != 0)
        .ok_or_else(|| {
            invalid_process_identity("child process identity has an invalid start time")
        })?;
    Ok(value)
}

pub(crate) struct ManagedChild {
    child: Option<Child>,
    identity: Option<crate::WorkerIdentity>,
    pgid: i32,
    pidfd: Option<OwnedFd>,
    permit: Option<ReaperPermit>,
    reaped: bool,
    handed_off: bool,
    reaper: Arc<Reaper>,
    effects: Arc<dyn ProcessEffects>,
    #[cfg(test)]
    oracle: Option<LifecycleOracle>,
    #[cfg(test)]
    registration: Option<ProcessRegistration>,
}

impl ManagedChild {
    pub(crate) fn new(
        child: Child,
        pgid: i32,
        mut admission: SpawnAdmission,
    ) -> Result<Self, UsbError> {
        #[cfg(test)]
        let mut cleanup_owner = admission
            .fixture
            .as_ref()
            .map(|fixture| UnregisteredChild::new(child, fixture.state.clone()));
        #[cfg(test)]
        let pid = cleanup_owner
            .as_ref()
            .map_or_else(|| unreachable!(), |owner| owner.child().id() as i32);
        #[cfg(not(test))]
        let pid = child.id() as i32;
        let permit = admission
            .permit
            .take()
            .expect("spawn admission owns permit");
        let effects = admission.reaper.effects.clone();
        #[cfg(test)]
        let registration = admission
            .fixture
            .as_ref()
            .map(|fixture| {
                fixture.register(pid, None).map(|id| ProcessRegistration {
                    owner: fixture.clone(),
                    id,
                })
            })
            .transpose()
            .map_err(|error| command_error("cannot register test child", error))?;
        let start_time_ticks = admission
            .identity_source
            .read_stat(pid)
            .and_then(|bytes| parse_process_start_time_ticks(&bytes, pid));
        #[cfg(test)]
        let child = cleanup_owner
            .as_mut()
            .expect("test child cleanup owner")
            .take();
        let identity = start_time_ticks
            .ok()
            .map(|start_time_ticks| crate::WorkerIdentity {
                pid: pid as u32,
                start_time_ticks,
            });
        let pidfd = match effects.pidfd_open(pid) {
            Ok(pidfd) => pidfd,
            Err(error) => {
                return fallback_after_pidfd_failure(
                    child,
                    pgid,
                    permit,
                    error,
                    admission.reaper,
                    admission.clock,
                    #[cfg(test)]
                    admission.oracle,
                    #[cfg(test)]
                    registration,
                );
            }
        };
        Ok(Self {
            child: Some(child),
            identity,
            pgid,
            pidfd: Some(pidfd),
            permit: Some(permit),
            reaped: false,
            handed_off: false,
            reaper: admission.reaper,
            effects,
            #[cfg(test)]
            oracle: admission.oracle,
            #[cfg(test)]
            registration: Some(registration).flatten(),
        })
    }

    pub(crate) fn identity(&self) -> Option<crate::WorkerIdentity> {
        self.identity
    }

    pub(crate) fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("live child exists")
    }

    pub(crate) fn pidfd(&self) -> RawFd {
        self.pidfd
            .as_ref()
            .expect("live child has pidfd")
            .as_raw_fd()
    }

    fn record(&self, event: LifecycleEvent) {
        #[cfg(test)]
        if let Some(oracle) = &self.oracle {
            oracle.lock().unwrap_or_else(|p| p.into_inner()).push(event);
        }
        #[cfg(not(test))]
        let _ = event;
    }

    pub(crate) fn signal_leader(&self, signal: i32) -> Result<(), UsbError> {
        if self.reaped || self.handed_off {
            return Ok(());
        }
        self.record(LifecycleEvent::Signal(self.pgid));
        match self.effects.pidfd_send_signal(self.pidfd(), signal) {
            Ok(()) => Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            Err(error) => Err(command_error("cannot signal child through pidfd", error)),
        }
    }

    pub(crate) fn signal_group(&self, signal: i32) -> Result<(), UsbError> {
        if self.reaped || self.handed_off {
            return Ok(());
        }
        self.record(LifecycleEvent::Signal(self.pgid));
        signal_group(&*self.effects, self.pgid, signal)
    }

    pub(crate) fn reap_nonblocking(&mut self) -> Result<Option<i32>, UsbError> {
        if self.reaped {
            return Ok(None);
        }
        match wait_pidfd_nonblocking(&*self.effects, self.pidfd()) {
            Ok(Some(status)) => {
                self.record(LifecycleEvent::Reap(self.pgid));
                self.reaped = true;
                self.child.take();
                self.pidfd.take();
                self.permit.take();
                #[cfg(test)]
                self.registration.take();
                Ok(Some(status))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                self.record(LifecycleEvent::WaitFailure(self.pgid));
                Err(error)
            }
        }
    }

    pub(crate) fn handoff(&mut self) -> Result<(), UsbError> {
        if self.reaped || self.handed_off {
            return Ok(());
        }
        self.record(LifecycleEvent::Handoff(self.pgid));
        let entry = ReaperEntry {
            child: self.child.take().expect("unreaped child exists"),
            wait: WaitTarget::PidFd(self.pidfd.take().expect("unreaped child has pidfd")),
            permit: self
                .permit
                .take()
                .expect("unreaped child has permit")
                .transfer(),
            #[cfg(test)]
            pgid: self.pgid,
            failed: false,
            #[cfg(test)]
            oracle: self.oracle.clone(),
            #[cfg(test)]
            _registration: self.registration.take(),
        };
        self.reaper.push(entry);
        self.handed_off = true;
        Ok(())
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.reaped && !self.handed_off {
            let _ = self.signal_group(libc::SIGKILL);
            if self.reap_nonblocking().ok().flatten().is_none() {
                let _ = self.handoff();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fallback_after_pidfd_failure(
    child: Child,
    pgid: i32,
    permit: ReaperPermit,
    source: std::io::Error,
    reaper: Arc<Reaper>,
    clock: Arc<dyn crate::Clock>,
    #[cfg(test)] oracle: Option<LifecycleOracle>,
    #[cfg(test)] registration: Option<ProcessRegistration>,
) -> Result<ManagedChild, UsbError> {
    #[cfg(test)]
    if let Some(trace) = &oracle {
        trace
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(LifecycleEvent::Signal(pgid));
    }
    let _ = signal_group(&*reaper.effects, pgid, libc::SIGKILL);
    let deadline = clock.now().saturating_add(FALLBACK_SETTLE);
    loop {
        match wait_pid_nonblocking(&*reaper.effects, child.id() as i32) {
            Ok(Some(_)) => {
                #[cfg(test)]
                if let Some(trace) = &oracle {
                    trace
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(LifecycleEvent::Reap(pgid));
                }
                drop(permit);
                #[cfg(test)]
                drop(registration);
                return Err(UsbError::new(
                    UsbErrorKind::Unsettled,
                    format!("cannot open child pidfd; leader reaped but output closure is unproven: {source}"),
                ));
            }
            Ok(None) if clock.now() < deadline => {
                let mut fds = clock
                    .poll_fd()
                    .map(|fd| {
                        vec![libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        }]
                    })
                    .unwrap_or_default();
                let timeout = deadline
                    .saturating_sub(clock.now())
                    .as_millis()
                    .clamp(1, 10) as i32;
                let _ = poll_retry(&mut fds, timeout);
                if clock.poll_fd().is_some() {
                    clock.consume_poll_wake();
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let entry = ReaperEntry {
        child,
        wait: WaitTarget::Pid(pgid),
        permit: permit.transfer(),
        #[cfg(test)]
        pgid,
        failed: false,
        #[cfg(test)]
        oracle,
        #[cfg(test)]
        _registration: registration,
    };
    reaper.push(entry);
    Err(UsbError::new(
        UsbErrorKind::Unsettled,
        format!("cannot open child pidfd and cleanup is still running: {source}"),
    ))
}

enum WaitTarget {
    PidFd(OwnedFd),
    Pid(i32),
}

struct ReaperEntry {
    child: Child,
    wait: WaitTarget,
    permit: ReaperPermit,
    #[cfg(test)]
    pgid: i32,
    failed: bool,
    #[cfg(test)]
    oracle: Option<LifecycleOracle>,
    #[cfg(test)]
    _registration: Option<ProcessRegistration>,
}

struct Reaper {
    entries: Arc<Mutex<Vec<ReaperEntry>>>,
    wake_write: Mutex<OwnedFd>,
    reserved: Arc<AtomicUsize>,
    maximum: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    permanent_failures: Arc<AtomicUsize>,
    effects: Arc<dyn ProcessEffects>,
    shutdown: Arc<AtomicBool>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    #[cfg(test)]
    fixture: Option<Arc<FixtureState>>,
}

impl Reaper {
    fn push(&self, entry: ReaperEntry) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(entry);
        wake_fd(
            self.wake_write
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_raw_fd(),
        );
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.effects.cancel();
        wake_fd(
            self.wake_write
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_raw_fd(),
        );
        if let Some(worker) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            #[cfg(test)]
            if let Some(fixture) = &self.fixture {
                if fixture.wait_for_cleanup(Duration::from_secs(60), || worker.is_finished()) {
                    if worker.join().is_err() {
                        fixture.fail("test reaper worker panicked");
                    }
                } else {
                    fixture.fail("test reaper worker did not terminate by cleanup bound");
                }
            } else {
                let _ = worker.join();
            }
            #[cfg(not(test))]
            let _ = worker.join();
        }
        #[cfg(test)]
        {
            let entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..)
                .collect::<Vec<_>>();
            for entry in entries {
                if let Some(registration) = &entry._registration {
                    registration.signal(libc::SIGKILL);
                }
                let mut wait_error = None;
                let reaped = self.fixture.as_ref().is_some_and(|fixture| {
                    fixture.wait_for_cleanup(Duration::from_secs(60), || {
                        match reap_entry(&RealProcessEffects, &entry) {
                            Ok(Some(_)) => true,
                            Ok(None) => false,
                            Err(error) => {
                                wait_error = Some(error);
                                true
                            }
                        }
                    })
                });
                if reaped && wait_error.is_none() {
                    drop(entry);
                } else {
                    if let Some(fixture) = &self.fixture {
                        fixture.fail("test reaper cleanup ended without proven reap");
                    }
                    std::mem::forget(entry);
                }
            }
        }
    }
}

fn global_reaper() -> Result<Arc<Reaper>, UsbError> {
    static REAPER: OnceLock<Result<Arc<Reaper>, String>> = OnceLock::new();
    match REAPER.get_or_init(|| {
        create_reaper(
            Arc::new(RealProcessEffects),
            MAX_REAPER_CHILDREN,
            #[cfg(test)]
            None,
        )
        .map_err(|error| error.to_string())
    }) {
        Ok(reaper) => Ok(reaper.clone()),
        Err(message) => Err(UsbError::new(
            UsbErrorKind::Command,
            format!("cannot create process reaper: {message}"),
        )),
    }
}

fn create_reaper(
    effects: Arc<dyn ProcessEffects>,
    maximum: usize,
    #[cfg(test)] fixture: Option<Arc<FixtureState>>,
) -> std::io::Result<Arc<Reaper>> {
    let mut pipe = [0; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let read = unsafe { OwnedFd::from_raw_fd(pipe[0]) };
    let write = unsafe { OwnedFd::from_raw_fd(pipe[1]) };
    let entries = Arc::new(Mutex::new(Vec::new()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let permanent_failures = Arc::new(AtomicUsize::new(0));
    let worker = thread::Builder::new()
        .name("robotou-usb-reaper".into())
        .spawn({
            let entries = entries.clone();
            let shutdown = shutdown.clone();
            let effects = effects.clone();
            let permanent_failures = permanent_failures.clone();
            move || reaper_loop(read, entries, effects, shutdown, permanent_failures)
        })?;
    Ok(Arc::new(Reaper {
        entries,
        wake_write: Mutex::new(write),
        reserved: Arc::new(AtomicUsize::new(0)),
        maximum,
        permanent_failures,
        effects,
        shutdown,
        worker: Mutex::new(Some(worker)),
        #[cfg(test)]
        fixture,
    }))
}

fn reaper_loop(
    wake: OwnedFd,
    entries: Arc<Mutex<Vec<ReaperEntry>>>,
    effects: Arc<dyn ProcessEffects>,
    shutdown: Arc<AtomicBool>,
    permanent_failures: Arc<AtomicUsize>,
) {
    while !shutdown.load(Ordering::Acquire) {
        let pidfds = {
            let entries = entries.lock().unwrap_or_else(|p| p.into_inner());
            entries
                .iter()
                .filter_map(|entry| match &entry.wait {
                    WaitTarget::PidFd(fd) if !entry.failed => Some(fd.as_raw_fd()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut fds = Vec::with_capacity(pidfds.len() + 1);
        fds.push(libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        fds.extend(pidfds.into_iter().map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        let _ = poll_retry(&mut fds, REAPER_RETRY.as_millis() as i32);
        if fds[0].revents & libc::POLLIN != 0 {
            drain_fd(wake.as_raw_fd());
        }
        let batch = {
            let mut guard = entries.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        };
        let mut retained = Vec::with_capacity(batch.len());
        for mut entry in batch {
            if entry.failed {
                retained.push(entry);
                continue;
            }
            match reap_entry(&*effects, &entry) {
                Ok(Some(_)) => {
                    #[cfg(test)]
                    if let Some(trace) = &entry.oracle {
                        trace
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(LifecycleEvent::Reap(entry.pgid));
                    }
                    let _ = &mut entry.child;
                    drop(entry.permit);
                }
                Ok(None) => retained.push(entry),
                Err(error) if matches!(error.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) => {
                    retained.push(entry);
                }
                Err(_) => {
                    entry.failed = true;
                    permanent_failures.fetch_add(1, Ordering::AcqRel);
                    #[cfg(test)]
                    if let Some(trace) = &entry.oracle {
                        trace
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(LifecycleEvent::WaitFailure(entry.pgid));
                    }
                    retained.push(entry);
                }
            }
        }
        entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(retained);
    }
}

fn reap_entry(
    effects: &dyn ProcessEffects,
    entry: &ReaperEntry,
) -> Result<Option<i32>, std::io::Error> {
    let outcome = match &entry.wait {
        WaitTarget::PidFd(fd) => effects.waitid(libc::P_PIDFD, fd.as_raw_fd() as libc::id_t),
        WaitTarget::Pid(pid) => effects.waitid(libc::P_PID, *pid as libc::id_t),
    }?;
    Ok(match outcome {
        WaitOutcome::Pending => None,
        WaitOutcome::Reaped(status) => Some(status),
    })
}

fn wait_pidfd_nonblocking(
    effects: &dyn ProcessEffects,
    pidfd: RawFd,
) -> Result<Option<i32>, UsbError> {
    wait_nonblocking(effects, libc::P_PIDFD, pidfd as libc::id_t)
}

fn wait_pid_nonblocking(effects: &dyn ProcessEffects, pid: i32) -> Result<Option<i32>, UsbError> {
    wait_nonblocking(effects, libc::P_PID, pid as libc::id_t)
}

fn wait_nonblocking(
    effects: &dyn ProcessEffects,
    idtype: libc::idtype_t,
    id: libc::id_t,
) -> Result<Option<i32>, UsbError> {
    match effects.waitid(idtype, id) {
        Ok(WaitOutcome::Pending) => Ok(None),
        Ok(WaitOutcome::Reaped(status)) => Ok(Some(status)),
        Err(error) => Err(command_error("cannot reap child", error)),
    }
}

fn signal_group(effects: &dyn ProcessEffects, pgid: i32, signal: i32) -> Result<(), UsbError> {
    #[cfg(test)]
    if FAIL_NEXT_GROUP_SIGNAL.with(|fail| fail.replace(false)) {
        return Err(UsbError::new(
            UsbErrorKind::Command,
            "injected process-group signal failure",
        ));
    }
    match effects.kill(-pgid, signal) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        Err(error) => Err(command_error("cannot signal child process group", error)),
    }
}

pub(crate) fn poll_retry(fds: &mut [libc::pollfd], timeout_ms: i32) -> Result<i32, UsbError> {
    poll_retry_with(timeout_ms, Instant::now, |timeout| {
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if result >= 0 {
            Ok(result)
        } else {
            Err(std::io::Error::last_os_error())
        }
    })
}

fn poll_retry_with(
    timeout_ms: i32,
    mut now: impl FnMut() -> Instant,
    mut poll: impl FnMut(i32) -> std::io::Result<i32>,
) -> Result<i32, UsbError> {
    let deadline = (timeout_ms >= 0).then(|| now() + Duration::from_millis(timeout_ms as u64));
    loop {
        let timeout = deadline.map_or(-1, |deadline| {
            deadline
                .saturating_duration_since(now())
                .as_millis()
                .min(i32::MAX as u128) as i32
        });
        match poll(timeout) {
            Ok(result) => return Ok(result),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(command_error("process poll failed", error)),
        }
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_ADMISSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_NEXT_FCNTL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_FCNTL_AFTER: std::cell::RefCell<Option<(std::path::PathBuf, Arc<FixtureOwner>)>> = const { std::cell::RefCell::new(None) };
    static FAIL_NEXT_GROUP_SIGNAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_admission() {
    FAIL_NEXT_ADMISSION.with(|fail| fail.set(true));
}

#[cfg(test)]
pub(crate) fn fail_next_fcntl() {
    FAIL_NEXT_FCNTL.with(|fail| fail.set(true));
}

#[cfg(test)]
pub(crate) fn fail_next_fcntl_after(path: std::path::PathBuf, fixture: &ProcessFixture) {
    FAIL_FCNTL_AFTER.with(|slot| *slot.borrow_mut() = Some((path, fixture.owner.clone())));
    fail_next_fcntl();
}

#[cfg(test)]
pub(crate) fn fail_next_group_signal() {
    FAIL_NEXT_GROUP_SIGNAL.with(|fail| fail.set(true));
}

pub(crate) fn set_nonblocking(fd: RawFd) -> Result<(), UsbError> {
    #[cfg(test)]
    if FAIL_NEXT_FCNTL.with(|fail| fail.replace(false)) {
        if let Some((path, fixture)) = FAIL_FCNTL_AFTER.with(|slot| slot.borrow_mut().take()) {
            assert!(
                fixture
                    .state
                    .wait_for(Duration::from_secs(60), || path.exists()),
                "fcntl fixture did not reach escape point"
            );
        }
        return Err(UsbError::new(
            UsbErrorKind::Command,
            "injected fcntl failure after spawn",
        ));
    }
    let flags = retry_fcntl(fd, libc::F_GETFL, 0, "cannot read descriptor flags")?;
    retry_fcntl(
        fd,
        libc::F_SETFL,
        flags | libc::O_NONBLOCK,
        "cannot configure nonblocking descriptor",
    )?;
    Ok(())
}

fn retry_fcntl(fd: RawFd, operation: i32, argument: i32, context: &str) -> Result<i32, UsbError> {
    loop {
        let result = unsafe { libc::fcntl(fd, operation, argument) };
        if result >= 0 {
            return Ok(result);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(command_error(context, error));
        }
    }
}

fn wake_fd(fd: RawFd) {
    let byte = [1_u8];
    loop {
        if unsafe { libc::write(fd, byte.as_ptr().cast(), 1) } >= 0 {
            return;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return;
    }
}

fn drain_fd(fd: RawFd) {
    let mut bytes = [0_u8; 64];
    loop {
        let result = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if result > 0 {
            continue;
        }
        if result == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        }
        return;
    }
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn command_error(context: &str, error: std::io::Error) -> UsbError {
    UsbError::new(UsbErrorKind::Command, format!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    enum WaitStep {
        Error(i32),
        PersistentPending,
        Real,
        BlockThenReal(Arc<AtomicBool>, CancellationToken),
    }

    struct ScriptedEffects {
        real: RealProcessEffects,
        waits: Mutex<VecDeque<WaitStep>>,
        per_entry: Mutex<std::collections::HashMap<libc::id_t, VecDeque<WaitStep>>>,
        labels: Mutex<std::collections::HashMap<libc::id_t, i32>>,
        visits: Mutex<Vec<i32>>,
        blocking_releases: Vec<Arc<AtomicBool>>,
        signal_calls: AtomicUsize,
        wait_calls: AtomicUsize,
    }

    impl ScriptedEffects {
        fn new(waits: impl IntoIterator<Item = WaitStep>) -> Arc<Self> {
            let waits = waits.into_iter().collect::<VecDeque<_>>();
            let blocking_releases = waits
                .iter()
                .filter_map(|step| match step {
                    WaitStep::BlockThenReal(release, _) => Some(release.clone()),
                    _ => None,
                })
                .collect();
            Arc::new(Self {
                real: RealProcessEffects,
                waits: Mutex::new(waits),
                per_entry: Mutex::new(std::collections::HashMap::new()),
                labels: Mutex::new(std::collections::HashMap::new()),
                visits: Mutex::new(Vec::new()),
                blocking_releases,
                signal_calls: AtomicUsize::new(0),
                wait_calls: AtomicUsize::new(0),
            })
        }

        fn script_entry(
            &self,
            id: libc::id_t,
            label: i32,
            waits: impl IntoIterator<Item = WaitStep>,
        ) {
            self.labels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(id, label);
            self.per_entry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(id, waits.into_iter().collect());
        }
    }

    impl ProcessEffects for ScriptedEffects {
        fn cancel(&self) {
            for release in &self.blocking_releases {
                release.store(true, Ordering::Release);
            }
        }

        fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd> {
            self.real.pidfd_open(pid)
        }

        fn pidfd_send_signal(&self, _pidfd: RawFd, _signal: i32) -> std::io::Result<()> {
            self.signal_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn kill(&self, _pid: i32, _signal: i32) -> std::io::Result<()> {
            self.signal_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome> {
            self.wait_calls.fetch_add(1, Ordering::AcqRel);
            if let Some(label) = self
                .labels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&id)
                .copied()
            {
                self.visits
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(label);
            }
            let step = {
                let mut scripts = self
                    .per_entry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let step = scripts.get_mut(&id).and_then(VecDeque::pop_front);
                if matches!(step, Some(WaitStep::PersistentPending)) {
                    scripts
                        .get_mut(&id)
                        .expect("entry script exists")
                        .push_front(WaitStep::PersistentPending);
                }
                step
            }
            .or_else(|| {
                self.waits
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pop_front()
            });
            match step {
                Some(WaitStep::Error(errno)) => Err(std::io::Error::from_raw_os_error(errno)),
                Some(WaitStep::PersistentPending) => Ok(WaitOutcome::Pending),
                Some(WaitStep::BlockThenReal(release, cancel)) => {
                    let _ = cancel.wait_for(|| release.load(Ordering::Acquire));
                    self.real.waitid(idtype, id)
                }
                Some(WaitStep::Real) | None => self.real.waitid(idtype, id),
            }
        }
    }

    struct FailOpenPendingEffects {
        real: RealProcessEffects,
        wait_calls: AtomicUsize,
        release: Option<Arc<AtomicBool>>,
    }

    impl ProcessEffects for FailOpenPendingEffects {
        fn pidfd_open(&self, _pid: i32) -> std::io::Result<OwnedFd> {
            Err(std::io::Error::from_raw_os_error(libc::EMFILE))
        }

        fn pidfd_send_signal(&self, _pidfd: RawFd, _signal: i32) -> std::io::Result<()> {
            Ok(())
        }

        fn kill(&self, pid: i32, signal: i32) -> std::io::Result<()> {
            RealProcessEffects.kill(pid, signal)
        }

        fn waitid(&self, idtype: libc::idtype_t, id: libc::id_t) -> std::io::Result<WaitOutcome> {
            let call = self.wait_calls.fetch_add(1, Ordering::AcqRel);
            if call == 0
                || self
                    .release
                    .as_ref()
                    .is_some_and(|release| !release.load(Ordering::Acquire))
            {
                Ok(WaitOutcome::Pending)
            } else {
                self.real.waitid(idtype, id)
            }
        }
    }

    fn child_with_script(fixture: &ProcessFixture, script: &str) -> (Child, ProcessRegistration) {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        fixture.spawn_command(&mut command).unwrap().into_child()
    }

    fn exited_child(fixture: &ProcessFixture) -> (Child, ProcessRegistration) {
        child_with_script(fixture, "exit 0")
    }

    #[test]
    fn owned_process_stat_reader_consumes_at_most_limit_plus_one() {
        struct CountingReader {
            remaining: usize,
            consumed: Arc<AtomicUsize>,
        }

        impl std::io::Read for CountingReader {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                let count = self.remaining.min(bytes.len());
                bytes[..count].fill(b'x');
                self.remaining -= count;
                self.consumed.fetch_add(count, Ordering::AcqRel);
                Ok(count)
            }
        }

        let consumed = Arc::new(AtomicUsize::new(0));
        let bytes = read_bounded_process_stat(CountingReader {
            remaining: PROCESS_STAT_LIMIT * 2,
            consumed: consumed.clone(),
        })
        .unwrap();
        assert_eq!(bytes.len(), PROCESS_STAT_LIMIT + 1);
        assert_eq!(consumed.load(Ordering::Acquire), PROCESS_STAT_LIMIT + 1);
    }

    #[test]
    fn process_stat_parser_is_bounded_exact_and_shared() {
        let bytes =
            b"321 (name with ) parens) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 20\n";
        assert_eq!(parse_process_start_time_ticks(bytes, 321).unwrap(), 987654);
        for (malformed, expected_pid) in [
            (b"missing close".as_slice(), 1),
            (
                b"1 (x S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9".as_slice(),
                1,
            ),
            (
                b"2 (x) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9".as_slice(),
                1,
            ),
            (
                b"1 (x) SS 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9".as_slice(),
                1,
            ),
            (b"1 (x) S 1 2".as_slice(), 1),
            (
                b"1 (x) Q 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9".as_slice(),
                1,
            ),
            (
                b"1 (x)S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9".as_slice(),
                1,
            ),
            (
                b"1 (x) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 nope".as_slice(),
                1,
            ),
            (
                b"1 (x) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 0".as_slice(),
                1,
            ),
            (
                b"1 (x) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 +9".as_slice(),
                1,
            ),
        ] {
            assert!(parse_process_start_time_ticks(malformed, expected_pid).is_err());
        }
        let mut oversized = b"1 (x) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9".to_vec();
        oversized.resize(PROCESS_STAT_LIMIT + 1, b' ');
        assert!(parse_process_start_time_ticks(&oversized, 1).is_err());
    }

    #[test]
    fn unavailable_proc_identity_does_not_change_pidfd_supervision() {
        let fixture = ProcessFixture::new();
        let context = fixture
            .context()
            .with_identity_result(Err(std::io::Error::from_raw_os_error(libc::EIO)));
        let (child, _registration) = exited_child(&fixture);
        let pgid = child.id() as i32;
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let mut managed = ManagedChild::new(child, pgid, admission).unwrap();
        assert_eq!(
            managed.identity(),
            None,
            "proc-read failure must be observed as unknown"
        );
        fixture.wait_until(
            "identity-unknown child was not reaped through pidfd",
            || managed.reap_nonblocking().unwrap().is_some(),
        );
        assert_eq!(
            context.reserved(),
            0,
            "pidfd path must release its normal permit"
        );
    }

    #[test]
    fn descendant_pidfd_open_requires_the_acknowledgement_block() {
        assert_eq!(
            open_blocked_fixture_pidfd(unsafe { libc::getpid() }, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        open_blocked_fixture_pidfd(unsafe { libc::getpid() }, true).unwrap();
    }

    #[test]
    fn separate_test_reapers_have_independent_capacity() {
        let fixture = ProcessFixture::new();
        let first = fixture.context_with_effects(Arc::new(RealProcessEffects), 8);
        let second = fixture.context_with_effects(Arc::new(RealProcessEffects), 8);
        let mut admissions = Vec::new();
        for _ in 0..8 {
            admissions.push(SpawnAdmission::with_context(&first).unwrap());
        }
        assert_eq!(first.reserved(), 8);
        let independent = SpawnAdmission::with_context(&second).unwrap();
        assert_eq!(second.reserved(), 1);
        drop(independent);
        drop(admissions);
    }

    #[test]
    fn reaper_capacity_refuses_a_ninth_child() {
        let counter = AtomicUsize::new(0);
        for _ in 0..8 {
            reserve(&counter, MAX_REAPER_CHILDREN).unwrap();
        }
        assert_eq!(
            reserve(&counter, MAX_REAPER_CHILDREN).unwrap_err().kind,
            UsbErrorKind::TooManyUnsettled
        );
        assert_eq!(counter.load(Ordering::Acquire), 8);
    }

    #[test]
    fn linux_5_4_probe_classifies_injected_errnos() {
        assert_eq!(classify_probe(None, Some(libc::ECHILD)), Ok(()));
        assert_eq!(
            classify_probe(Some(libc::ENOSYS), None),
            Err(ProbeFailure::Unsupported)
        );
        assert_eq!(
            classify_probe(Some(libc::EINVAL), None),
            Err(ProbeFailure::Unsupported)
        );
        assert_eq!(
            classify_probe(None, Some(libc::ENOSYS)),
            Err(ProbeFailure::Unsupported)
        );
        assert_eq!(
            classify_probe(None, Some(libc::EINVAL)),
            Err(ProbeFailure::Unsupported)
        );
        assert_eq!(
            classify_probe(Some(libc::EMFILE), None),
            Err(ProbeFailure::Other(libc::EMFILE))
        );
    }

    #[test]
    fn registration_failure_owner_kills_and_reaps_before_drop() {
        let fixture = ProcessFixture::new();
        fixture.owner.state.fired.store(true, Ordering::Release);
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "while :; do :; done"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().unwrap();
        let pid = child.id() as i32;
        drop(UnregisteredChild::new(child, fixture.owner.state.clone()));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(last_errno(), libc::ESRCH);
        fixture.owner.state.fired.store(false, Ordering::Release);
    }

    #[test]
    fn fixture_owns_early_exit_and_tempdir_until_proven_cleanup() {
        let path;
        {
            let fixture = ProcessFixture::new();
            path = fixture.tempdir();
            assert!(path.exists(), "fixture dropped its TempDir before cleanup");
            let (child, _spawn_registration) = child_with_script(&fixture, "exit 0");
            let pgid = child.id() as i32;
            let admission = SpawnAdmission::with_context(&fixture.context()).unwrap();
            let mut managed = ManagedChild::new(child, pgid, admission).unwrap();
            fixture.wait_until("early child was not reaped", || {
                managed.reap_nonblocking().unwrap().is_some()
            });
        }
        assert!(!path.exists());
    }

    #[test]
    fn fixture_unwind_kills_reaps_joins_and_removes_owned_files() {
        let path = Arc::new(Mutex::new(None));
        let observed = path.clone();
        let result = std::panic::catch_unwind(move || {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            *observed.lock().unwrap() = Some(root.clone());
            let _child = fixture
                .spawn_command(
                    Command::new("/bin/sh")
                        .args(["-c", "while :; do :; done"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null()),
                )
                .unwrap();
            panic!("intentional fixture unwind");
        });
        assert!(result.is_err());
        assert!(!path.lock().unwrap().as_ref().unwrap().exists());
    }

    #[test]
    fn fifo_release_waits_for_a_reader_that_opens_after_release_starts() {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let fixture = ProcessFixture::new();
        let fifo = fixture.tempdir().join("delayed-reader");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let (attempted, attempt) = std::sync::mpsc::sync_channel(0);
        let state = fixture.owner.state.clone();
        let release_path = fifo.clone();
        let release = thread::spawn(move || {
            let mut first = Some(attempted);
            release_fixture_fifo_after_attempt(
                &release_path,
                None,
                &state,
                || {
                    if let Some(sender) = first.take() {
                        sender.send(()).unwrap();
                    }
                },
                || false,
            )
        });
        attempt.recv().unwrap();
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        assert!(release.join().unwrap().is_ok());
        let mut byte = [0_u8; 1];
        fixture.wait_until("FIFO release was not delivered", || {
            reader.read(&mut byte).is_ok_and(|read| read == 1)
        });
        assert_eq!(byte, [b'x']);
    }

    #[test]
    fn registration_worker_starts_only_after_the_executable_exists() {
        let fixture = ProcessFixture::new();
        let root = fixture.tempdir();
        let executable = root.join("prepared-fake");
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        *fixture.owner.state.preparation_gate.lock().unwrap() =
            Some((entered.clone(), release.clone()));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let _registration = fixture.fake_process_rust(root.join("never-published.pid"));
        let preparing_fixture = fixture.clone();
        let preparation = thread::spawn(move || {
            preparing_fixture.command_status(
                std::process::Command::new(rustc).arg("--definitely-not-a-rustc-option"),
            )
        });
        fixture.wait_until("preparation did not reach its barrier", || {
            entered.load(Ordering::Acquire)
        });
        assert!(!executable.exists());
        assert_eq!(fixture.owner.state.worker_count.load(Ordering::Acquire), 0);
        std::fs::write(&executable, b"fake").unwrap();
        release.store(true, Ordering::Release);
        fixture.owner.state.notify();
        assert!(!preparation.join().unwrap().unwrap().success());
        assert!(executable.exists());
        assert_eq!(fixture.owner.state.worker_count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn watchdog_is_not_active_during_executable_preparation() {
        let fixture = ProcessFixture::new();
        let root = fixture.tempdir();
        let executable = root.join("prepared-fake");
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        *fixture.owner.state.preparation_gate.lock().unwrap() =
            Some((entered.clone(), release.clone()));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let preparing_fixture = fixture.clone();
        let preparation = thread::spawn(move || {
            preparing_fixture.command_status(std::process::Command::new(rustc).arg("--version"))
        });
        fixture.wait_until("preparation did not reach its barrier", || {
            entered.load(Ordering::Acquire)
        });
        assert!(!fixture.owner.state.watchdog_running.load(Ordering::Acquire));
        std::fs::write(&executable, b"fake").unwrap();
        release.store(true, Ordering::Release);
        fixture.owner.state.notify();
        assert!(preparation.join().unwrap().unwrap().success());
        assert!(executable.exists());
        assert!(!fixture.owner.state.watchdog_running.load(Ordering::Acquire));
    }

    #[test]
    fn missing_pid_publication_is_a_visible_bounded_fixture_failure() {
        let observed = Arc::new(Mutex::new(None));
        let retained = observed.clone();
        let result = std::panic::catch_unwind(move || {
            let fixture = ProcessFixture::new();
            *retained.lock().unwrap() = Some(fixture.owner.state.clone());
            let root = fixture.tempdir();
            fixture.watch_pid_file(root.join("never-created.pid"));
        });
        assert!(result.is_err());
        let state = observed.lock().unwrap().clone().unwrap();
        assert_eq!(state.worker_count.load(Ordering::Acquire), 0);
        assert!(!state.watchdog_running.load(Ordering::Acquire));
    }

    #[test]
    fn fixture_worker_ignoring_cancellation_fails_by_join_bound() {
        let completed = Arc::new(AtomicBool::new(false));
        let worker_completed = completed.clone();
        let observed = Arc::new(Mutex::new(None));
        let retained = observed.clone();
        let result = std::panic::catch_unwind(move || {
            let fixture = ProcessFixture::with_deadline(Duration::from_secs(60));
            let state = fixture.owner.state.clone();
            *retained.lock().unwrap() = Some(state.clone());
            fixture.owner.activate();
            fixture.spawn_worker("ignores-cancellation", move |_cancel| {
                let _ = state.wait_for_cleanup(Duration::from_secs(60), || {
                    state.worker_expiry_observed.load(Ordering::Acquire)
                });
                worker_completed.store(true, Ordering::Release);
            });
            fixture
                .owner
                .state
                .force_worker_expiry
                .store(true, Ordering::Release);
        });
        assert!(result.is_err());
        assert!(completed.load(Ordering::Acquire));
        let state = observed.lock().unwrap().clone().unwrap();
        assert_eq!(state.worker_count.load(Ordering::Acquire), 0);
        assert!(!state.watchdog_running.load(Ordering::Acquire));
        assert!(state.watchdog_joined.load(Ordering::Acquire));
    }

    #[test]
    fn pidfd_open_readiness_wait_observes_watchdog_failure() {
        let completed = Arc::new(AtomicBool::new(false));
        let worker_completed = completed.clone();
        let entered = Arc::new(AtomicBool::new(false));
        let worker_entered = entered.clone();
        let observed = Arc::new(Mutex::new(None));
        let retained = observed.clone();
        let result = std::panic::catch_unwind(move || {
            let fixture = ProcessFixture::with_deadline(Duration::from_secs(60));
            let state = fixture.owner.state.clone();
            *retained.lock().unwrap() = Some(state.clone());
            let effects = Arc::new(FailingOpenRealWaitEffects {
                ready: fixture.tempdir().join("never-ready"),
                state,
            });
            fixture.owner.activate();
            fixture.spawn_worker("pidfd-open-readiness", move |_cancel| {
                worker_entered.store(true, Ordering::Release);
                let _ = effects.pidfd_open(unsafe { libc::getpid() });
                worker_completed.store(true, Ordering::Release);
            });
            assert!(fixture.owner.state.wait_for(Duration::from_secs(60), || {
                entered.load(Ordering::Acquire)
            }));
            fixture.inject_watchdog_expiry();
            assert!(fixture.owner.state.wait_for(Duration::from_secs(60), || {
                fixture.owner.state.fired.load(Ordering::Acquire)
            }));
        });
        assert!(result.is_err());
        assert!(completed.load(Ordering::Acquire));
        let state = observed.lock().unwrap().clone().unwrap();
        assert_eq!(state.worker_count.load(Ordering::Acquire), 0);
        assert!(!state.watchdog_running.load(Ordering::Acquire));
        assert!(state.watchdog_joined.load(Ordering::Acquire));
    }

    #[test]
    fn fixture_watchdog_kills_registered_processes_and_terminates() {
        let observed = Arc::new(Mutex::new(None));
        let retained = observed.clone();
        let result = std::panic::catch_unwind(move || {
            let fixture = ProcessFixture::with_deadline(Duration::from_secs(60));
            *retained.lock().unwrap() = Some(fixture.owner.state.clone());
            let context = fixture.context();
            let (child, _spawn_registration) = child_with_script(&fixture, "while :; do :; done");
            let pgid = child.id() as i32;
            let admission = SpawnAdmission::with_context(&context).unwrap();
            let _managed = ManagedChild::new(child, pgid, admission).unwrap();
            assert!(fixture.owner.state.wait_for(Duration::from_secs(60), || {
                fixture.owner.state.watchdog_running.load(Ordering::Acquire)
            }));
            fixture.inject_watchdog_expiry();
            assert!(fixture.owner.state.wait_for(Duration::from_secs(60), || {
                fixture.owner.state.fired.load(Ordering::Acquire)
            }));
        });
        assert!(result.is_err());
        let state = observed.lock().unwrap().clone().unwrap();
        assert!(!state.watchdog_running.load(Ordering::Acquire));
        assert!(state.watchdog_joined.load(Ordering::Acquire));
        assert_eq!(state.worker_count.load(Ordering::Acquire), 0);
        assert!(state
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .processes
            .is_empty());
    }

    #[test]
    fn pidfd_fallback_notices_pending_then_reap_without_clock_sleep() {
        let fixture = ProcessFixture::new();
        let clock = crate::VirtualClock::default();
        let effects = Arc::new(FailOpenPendingEffects {
            real: RealProcessEffects,
            wait_calls: AtomicUsize::new(0),
            release: None,
        });
        let context = TestProcessContext::with_fixture(
            fixture.owner.clone(),
            effects.clone(),
            1,
            Arc::new(clock),
        );
        let (child, _spawn_registration) = exited_child(&fixture);
        let pgid = child.id() as i32;
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let error = match ManagedChild::new(child, pgid, admission) {
            Ok(_) => panic!("pidfd failure unexpectedly produced a managed child"),
            Err(error) => error,
        };
        assert_eq!(error.kind, UsbErrorKind::Unsettled);
        assert!(effects.wait_calls.load(Ordering::Acquire) >= 2);
        assert_eq!(context.reserved(), 0);
    }

    #[test]
    fn pidfd_fallback_pending_then_virtual_expiry_hands_off_for_reap() {
        let fixture = ProcessFixture::new();
        let clock = crate::VirtualClock::default();
        let release = Arc::new(AtomicBool::new(false));
        let effects = Arc::new(FailOpenPendingEffects {
            real: RealProcessEffects,
            wait_calls: AtomicUsize::new(0),
            release: Some(release.clone()),
        });
        let context = TestProcessContext::with_fixture(
            fixture.owner.clone(),
            effects.clone(),
            1,
            Arc::new(clock.clone()),
        );
        let calls = effects.clone();
        let worker_clock = clock.clone();
        fixture.spawn_worker("fallback-expiry-clock", move |cancel| {
            if cancel.wait_for(|| calls.wait_calls.load(Ordering::Acquire) > 0) {
                worker_clock.advance(FALLBACK_SETTLE);
            }
        });
        let (child, _spawn_registration) = exited_child(&fixture);
        let pgid = child.id() as i32;
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let error = match ManagedChild::new(child, pgid, admission) {
            Ok(_) => panic!("pidfd failure unexpectedly produced a managed child"),
            Err(error) => error,
        };
        assert_eq!(error.kind, UsbErrorKind::Unsettled);
        assert_eq!(context.reserved(), 1);
        release.store(true, Ordering::Release);
        fixture.wait_for("fallback handoff was not reaped", || {
            context.reserved() == 0
        });
    }

    #[test]
    fn released_child_issues_no_signal_syscalls() {
        let effects = ScriptedEffects::new([]);
        let fixture = ProcessFixture::with_effects(Duration::from_secs(30), effects.clone());
        let context = fixture.context_with_effects(effects.clone(), 1);
        let (child, _spawn_registration) = exited_child(&fixture);
        let pgid = child.id() as i32;
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let mut managed = ManagedChild::new(child, pgid, admission).unwrap();
        fixture.wait_until("released child did not exit", || {
            managed.reap_nonblocking().unwrap().is_some()
        });
        managed.signal_leader(libc::SIGKILL).unwrap();
        managed.signal_group(libc::SIGKILL).unwrap();
        assert_eq!(effects.signal_calls.load(Ordering::Acquire), 0);
    }

    #[test]
    fn retryable_wait_failure_retains_real_capacity_until_later_reap() {
        let fixture = ProcessFixture::new();
        let release = Arc::new(AtomicBool::new(false));
        fixture.release_flag_on_drop(release.clone());
        let effects = ScriptedEffects::new([
            WaitStep::Error(libc::EAGAIN),
            WaitStep::BlockThenReal(
                release.clone(),
                CancellationToken(fixture.owner.state.clone()),
            ),
        ]);
        let context = fixture.context_with_effects(effects.clone(), 1);
        let (child, _spawn_registration) = exited_child(&fixture);
        let pgid = child.id() as i32;
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let mut managed = ManagedChild::new(child, pgid, admission).unwrap();
        managed.handoff().unwrap();
        drop(managed);
        fixture.wait_until("retryable wait was not retried", || {
            effects.wait_calls.load(Ordering::Acquire) >= 2
        });
        assert_eq!(context.reserved(), 1);
        release.store(true, Ordering::Release);
        fixture.wait_until("reaped child retained capacity", || context.reserved() == 0);
    }

    #[test]
    fn stable_reaper_batch_recovers_reapable_permits_around_failed_entries() {
        let fixture = ProcessFixture::new();
        let effects = ScriptedEffects::new([]);
        let context = fixture.context_with_effects(effects.clone(), 4);
        let scripts = [
            vec![WaitStep::Error(libc::EIO)],
            vec![WaitStep::Real],
            vec![WaitStep::PersistentPending],
            vec![WaitStep::Real],
        ];
        let mut batch = Vec::new();
        for (index, script) in scripts.into_iter().enumerate() {
            let label = index as i32 + 1;
            let (child, registration) = exited_child(&fixture);
            let pidfd = effects.pidfd_open(child.id() as i32).unwrap();
            effects.script_entry(pidfd.as_raw_fd() as libc::id_t, label, script);
            batch.push(ReaperEntry {
                child,
                wait: WaitTarget::PidFd(pidfd),
                permit: ReaperPermit::acquire(context.reaper.reserved.clone(), 4).unwrap(),
                pgid: label,
                failed: false,
                oracle: Some(context.oracle.clone()),
                _registration: Some(registration),
            });
        }
        context
            .reaper
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(batch);
        wake_fd(
            context
                .reaper
                .wake_write
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_raw_fd(),
        );
        fixture.wait_until("fair batch skipped reapable entries", || {
            context.reserved() == 2
        });
        let visits = effects
            .visits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert_eq!(&visits[..4], &[1, 2, 3, 4]);
        assert_eq!(context.reaper.permanent_failures.load(Ordering::Acquire), 1);

        context.reaper.shutdown.store(true, Ordering::Release);
        wake_fd(
            context
                .reaper
                .wake_write
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_raw_fd(),
        );
        if let Some(worker) = context
            .reaper
            .worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            assert!(fixture
                .owner
                .state
                .wait_for_cleanup(Duration::from_secs(60), || worker.is_finished()));
            worker.join().unwrap();
        }
        let retained = context
            .reaper
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect::<Vec<_>>();
        for entry in retained {
            let mut wait_error = None;
            let reaped = fixture
                .owner
                .state
                .wait_for_cleanup(Duration::from_secs(60), || {
                    match reap_entry(&RealProcessEffects, &entry) {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(error) => {
                            wait_error = Some(error);
                            true
                        }
                    }
                });
            assert!(reaped && wait_error.is_none(), "cleanup reap was uncertain");
            drop(entry);
        }
        assert_eq!(context.reserved(), 0);
    }

    #[test]
    fn interrupted_poll_retries_only_absolute_remaining_deadline() {
        let base = Instant::now();
        let mut times = [
            base,
            base,
            base + Duration::from_millis(30),
            base + Duration::from_millis(100),
        ]
        .into_iter();
        let mut observed = Vec::new();
        let mut calls = 0;
        let result = poll_retry_with(
            100,
            || times.next().expect("synthetic clock call"),
            |timeout| {
                observed.push(timeout);
                calls += 1;
                if calls < 3 {
                    Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                } else {
                    Ok(0)
                }
            },
        )
        .unwrap();
        assert_eq!(result, 0);
        assert_eq!(observed, vec![100, 70, 0]);
    }
}
