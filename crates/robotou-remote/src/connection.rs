//! One logical connection to a host: connect (log in, find robotou's server with the probe and
//! connect to it, M8-6), cancel, disconnect, and the state that results. A host without the
//! server, or with one of another protocol, says so in its state: the workspace does not open
//! there until `remote server install` puts the right one there. Each attempt runs on its own
//! worker thread and is numbered; a result from an attempt that was cancelled or replaced is
//! dropped, so a late answer never changes a newer state. A host that is unreachable gets three
//! quick retries, then jittered retries about once a minute indefinitely; a host key or login
//! problem is never retried, since it needs the user.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::t;

use crate::login;
use crate::probe::{self, Capabilities};
use crate::server_files::HostLink;
use crate::ssh::{check_destination, OpenSsh, SshError, Transport};

/// Where a connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Not connected, and not trying.
    Disconnected,
    /// Logging in and probing.
    Connecting,
    /// Logged in; the probe's findings, with what the server told.
    Connected(Capabilities),
    /// Logged in, but the host has no robotou server: the workspace does not open until one is
    /// installed (`remote server install`).
    NoServer(Capabilities),
    /// The host's robotou server speaks protocol `protocol`, not this robotou's: `remote server
    /// install` upgrades it.
    OldServer { caps: Capabilities, protocol: u32 },
    /// The login needs the user: an unknown or changed host key, or credentials that
    /// non-interactive mode cannot use. Not retried automatically.
    AuthRequired(SshError),
    /// The host could not be reached; trying again later may work.
    Unreachable(SshError),
    /// Failed for a reason retrying will not fix.
    Failed(SshError),
}

impl ConnectionState {
    /// A short label for the status line.
    pub fn label(&self) -> String {
        match self {
            ConnectionState::Disconnected => "disconnected".into(),
            ConnectionState::Connecting => t!("connecting…"),
            ConnectionState::Connected(caps) => {
                t!("connected · {summary}", summary = caps.summary())
            }
            ConnectionState::NoServer(caps) => t!(
                "connected · {os} {arch} · no robotou server: remote server install",
                os = caps.os,
                arch = caps.arch
            ),
            ConnectionState::OldServer { protocol, .. } => t!(
                "connected · its robotou server is too old (protocol {protocol}): remote server install upgrades it",
                protocol
            ),
            ConnectionState::AuthRequired(err) => t!("action needed: {err}", err),
            ConnectionState::Unreachable(err) => t!("unreachable: {err}", err),
            ConnectionState::Failed(err) => t!("failed: {err}", err),
        }
    }
}

/// How long one login-and-probe attempt may take before it is stopped.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
/// The interval after the quick reconnects, before jitter is applied.
pub const SLOW_RECONNECT_INTERVAL: Duration = Duration::from_secs(60);

/// What an attempt reached.
enum Reached {
    Linked(Capabilities, Option<Arc<HostLink>>),
    NoServer(Capabilities),
    OldServer(Capabilities, u32),
}

type Outcome = (u64, Result<Reached, SshError>);

/// Connects to the robotou server the probe found on a host (`caps.server`): its link,
/// connected. `Ok(None)` for nothing to link (tests whose files come from elsewhere).
pub type Linker = Arc<
    dyn Fn(&str, &Capabilities, &AtomicBool) -> io::Result<Option<Arc<HostLink>>> + Send + Sync,
>;

/// The real [`Linker`]: `ssh <host> -- <server> server stdio` with `ssh`'s options, connected.
pub fn ssh_linker(ssh: crate::OpenSsh) -> Linker {
    Arc::new(move |destination, caps, cancel| {
        let server = caps
            .server
            .as_deref()
            .ok_or_else(|| io::Error::other("no robotou server on the host"))?;
        let link = Arc::new(HostLink::over_ssh(
            ssh.clone(),
            destination,
            server,
            caps.is_windows(),
        ));
        link.client_until_cancelled(cancel)?;
        Ok(Some(link))
    })
}

/// Probes `destination` and connects to its server once, apart from any [`Connection`]: the
/// link and what the probe found. For short work before a workspace is open (folder
/// completion). One login, except for a Windows host.
pub fn link_once(
    ssh: &crate::OpenSsh,
    destination: &str,
) -> io::Result<(Arc<HostLink>, Capabilities)> {
    let cancel = AtomicBool::new(false);
    let no_server = || io::Error::other("no robotou server on the host");
    match login::connect(ssh, destination, ATTEMPT_TIMEOUT, &cancel) {
        Ok(found) => {
            let (Some(link), Some(server)) = (found.server, found.caps.server.as_deref()) else {
                return Err(no_server());
            };
            let link = HostLink::over_ssh_from(link?, ssh.clone(), destination, server, false);
            Ok((Arc::new(link), found.caps))
        }
        Err(SshError::Failed(posix)) => {
            let caps = probe::run_windows(ssh, destination, posix, ATTEMPT_TIMEOUT, &cancel)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let link =
                ssh_linker(ssh.clone())(destination, &caps, &cancel)?.ok_or_else(no_server)?;
            Ok((link, caps))
        }
        Err(e) => Err(io::Error::other(e.to_string())),
    }
}

/// Delays between attempts at an unreachable host: `initial`, then multiplied by `factor` up to
/// `max`, each varied by ±`jitter` so that many clients do not retry in step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    pub factor: f64,
    /// Fraction of the delay to vary by, 0.0..=1.0.
    pub jitter: f64,
}

impl Default for Backoff {
    fn default() -> Backoff {
        Backoff {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            factor: 2.0,
            jitter: 0.2,
        }
    }
}

impl Backoff {
    /// The delay before retry number `failures` (1 for the first retry). `noise` in 0.0..1.0
    /// picks the point within the jitter range.
    pub fn delay(&self, failures: u32, noise: f64) -> Duration {
        let exponent = failures.saturating_sub(1).min(32) as i32;
        let base = (self.initial.as_secs_f64() * self.factor.max(1.0).powi(exponent))
            .min(self.max.as_secs_f64());
        jittered(base, self.jitter, noise, Some(self.max))
    }

    /// The delay between tries after the quick retries have all failed.
    pub fn slow_delay(&self, noise: f64) -> Duration {
        jittered(
            SLOW_RECONNECT_INTERVAL.as_secs_f64(),
            self.jitter,
            noise,
            None,
        )
    }
}

fn jittered(base: f64, jitter: f64, noise: f64, cap: Option<Duration>) -> Duration {
    let jitter = jitter.clamp(0.0, 1.0);
    let scale = 1.0 - jitter + 2.0 * jitter * noise.clamp(0.0, 1.0);
    let seconds = cap.map_or(base * scale, |cap| (base * scale).min(cap.as_secs_f64()));
    Duration::from_secs_f64(seconds)
}

/// A small xorshift generator: jitter needs spread, not cryptographic randomness.
fn next_noise(state: &mut u64) -> f64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    (x >> 11) as f64 / (1u64 << 53) as f64
}

/// A connection to one `ssh` destination.
pub struct Connection {
    destination: String,
    transport: Arc<dyn Transport>,
    state: ConnectionState,
    /// Number of the current attempt; results of other attempts are dropped.
    attempt: u64,
    /// Stops the current attempt's `ssh`.
    cancel: Option<Arc<AtomicBool>>,
    /// The current attempt was started by automatic reconnect, so turning that off cancels it.
    attempt_automatic: bool,
    /// The current or last attempt may open a question for the user.
    may_ask_user: bool,
    results_tx: Sender<Outcome>,
    results: Receiver<Outcome>,
    backoff: Backoff,
    /// Whether an unreachable host is tried again by itself.
    auto_reconnect: bool,
    /// Unreachable attempts since the last success.
    failures: u32,
    /// When the next automatic attempt is due.
    retry_at: Option<Instant>,
    /// When the current connection was made.
    connected_at: Option<Instant>,
    /// Connections in a row that ended soon after they were made.
    short_lived: u32,
    /// The last transient error, retained while an automatic attempt is running.
    last_unreachable: Option<SshError>,
    noise: u64,
    /// Connects to the host's server after the probe; without one the probe alone connects
    /// (as before M8-6, for tests of the connection itself).
    linker: Option<Linker>,
    /// With it, the probe and the server's link are one login (see [`crate::login`]).
    one_login: Option<OpenSsh>,
    /// The stable link to the host's server, retained while that destination and server stay the
    /// same so every consumer receives replacement transports.
    link: Option<Arc<HostLink>>,
    /// The server path belonging to `link`.
    link_server: Option<String>,
    /// The number of installed connections, incremented when one replaces an ended one.
    generation: u64,
    /// The running attempt follows a connection that was found ended.
    replacing_ended: bool,
}

impl Connection {
    /// A disconnected connection to `destination` (an SSH config alias or `user@host`).
    pub fn new(destination: &str, transport: Arc<dyn Transport>) -> Connection {
        let (results_tx, results) = channel();
        Connection {
            destination: destination.to_string(),
            transport,
            state: ConnectionState::Disconnected,
            attempt: 0,
            cancel: None,
            attempt_automatic: false,
            may_ask_user: false,
            results_tx,
            results,
            backoff: Backoff::default(),
            auto_reconnect: true,
            failures: 0,
            retry_at: None,
            connected_at: None,
            short_lived: 0,
            last_unreachable: None,
            noise: seed(),
            linker: None,
            one_login: None,
            link: None,
            link_server: None,
            generation: 0,
            replacing_ended: false,
        }
    }

    /// The same connection, through `ssh` itself: it probes the host and connects to its server
    /// in one login, which a host that asks for one-time codes needs. A Windows host is
    /// probed and linked by logins of their own, and the connection's transport is not used.
    pub fn with_ssh(mut self, ssh: OpenSsh) -> Connection {
        self.linker = Some(ssh_linker(ssh.clone()));
        self.one_login = Some(ssh);
        self
    }

    /// The same connection, connecting to the host's robotou server through `linker` once the
    /// probe has found it; a host without one is [`ConnectionState::NoServer`].
    pub fn with_linker(mut self, linker: Linker) -> Connection {
        self.linker = Some(linker);
        self
    }

    /// The link to the host's robotou server, while connected to one.
    pub fn link(&self) -> Option<Arc<HostLink>> {
        match self.state {
            ConnectionState::Connected(_) => self.link.clone(),
            _ => None,
        }
    }

    /// Uses `shared` as this connection's link. When its old connection has ended, it takes over
    /// the newly connected transport; a live old connection stays in use. Returns whether the
    /// transport moved.
    pub fn use_shared_link(&mut self, shared: Arc<HostLink>) -> bool {
        let Some(fresh) = self.link.take() else {
            return false;
        };
        if Arc::ptr_eq(&fresh, &shared) {
            self.link = Some(fresh);
            return false;
        }
        let moved = shared.take_connection_from(&fresh);
        shared.managed_by_connection();
        self.link = Some(shared);
        moved
    }

    fn install_link(&mut self, fresh: Option<Arc<HostLink>>, server: Option<&str>) {
        let same_server = self.link_server.as_deref() == server;
        self.link = match (self.link.take(), fresh) {
            (Some(shared), Some(fresh)) if same_server => {
                shared.take_connection_from(&fresh);
                Some(shared)
            }
            (_, fresh) => fresh,
        };
        self.link_server = self.link.as_ref().and_then(|_| server.map(str::to_string));
        if let Some(link) = &self.link {
            link.managed_by_connection();
        }
    }

    /// The same connection with other retry delays.
    pub fn with_backoff(mut self, backoff: Backoff) -> Connection {
        self.backoff = backoff;
        self
    }

    /// Turns trying again by itself on or off. Off also drops a pending retry and stops an
    /// automatic attempt already running.
    pub fn set_auto_reconnect(&mut self, on: bool) {
        self.auto_reconnect = on;
        if !on {
            self.retry_at = None;
            self.may_ask_user = false;
            if self.attempt_automatic {
                if let Some(cancel) = self.cancel.take() {
                    cancel.store(true, Ordering::SeqCst);
                }
                self.attempt = self.attempt.wrapping_add(1);
                self.attempt_automatic = false;
                if let Some(err) = self.last_unreachable.clone() {
                    self.state = ConnectionState::Unreachable(err);
                }
            }
        }
    }

    /// Whether the quick retries are over and the once-a-minute retry is pending.
    pub fn retrying_slowly(&self) -> bool {
        matches!(self.state, ConnectionState::Unreachable(_))
            && self.failures > robotou_core::RECONNECT_TRIES
            && self.retry_at.is_some()
    }

    /// Whether the attempt that reached the current state may ask the user for what it needs.
    pub fn may_ask_user(&self) -> bool {
        self.may_ask_user
    }

    /// How long until the next automatic attempt, measured from `now`; `None` when none is due.
    pub fn retry_in(&self, now: Instant) -> Option<Duration> {
        self.retry_at.map(|at| at.saturating_duration_since(now))
    }

    /// The destination this connection logs in to.
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The current state.
    pub fn state(&self) -> &ConnectionState {
        &self.state
    }

    /// Invalidate only this probe. Do not replace an established SSH link.
    pub fn mark_server_updated(&mut self) {
        if let ConnectionState::Connected(caps) = &mut self.state {
            caps.installed = None;
            caps.server_updated = true;
        }
    }

    /// The installed connection generation; zero before the first one.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Starts logging in and probing now, with the tries counted afresh. Does nothing while an
    /// attempt is running; any earlier result, and a pending retry, is replaced.
    pub fn connect(&mut self) {
        if self.state == ConnectionState::Connecting {
            return;
        }
        self.failures = 0;
        self.short_lived = 0;
        self.last_unreachable = None;
        self.attempt_now(false, true);
    }

    /// Explicit user action only. Normal connect/check never replaces a healthy link.
    #[cfg(target_os = "linux")]
    pub fn redial(&mut self) {
        if self.state == ConnectionState::Connecting {
            return;
        }
        if let Some(link) = &self.link {
            link.end_for_redial();
        }
        self.replacing_ended = self.generation > 0;
        self.connect();
    }

    /// Checks a connection that a service found ended. This is an automatic quick try, not a user
    /// command. A host that takes the login and drops the connection soon after, again and again,
    /// gets the pauses of an unreachable one.
    pub fn reconnect(&mut self) {
        self.reconnect_at(Instant::now());
    }

    fn reconnect_at(&mut self, now: Instant) {
        if self.state == ConnectionState::Connecting {
            return;
        }
        let lived = self.connected_at.take();
        let lived = lived.map(|at| now.saturating_duration_since(at));
        self.short_lived = match lived {
            Some(lived) if lived < SLOW_RECONNECT_INTERVAL => self.short_lived.saturating_add(1),
            _ => 0,
        };
        self.failures = self.short_lived.saturating_sub(1);
        self.replacing_ended |= self.link.as_ref().is_some_and(|link| link.generation() > 0);
        let err = SshError::Unreachable(t!("the connection ended"));
        self.last_unreachable = Some(err.clone());
        if self.auto_reconnect && self.failures == 0 {
            self.attempt_now(true, true);
            return;
        }
        self.state = ConnectionState::Unreachable(err);
        if self.auto_reconnect {
            self.retry_at = Some(now + self.next_delay());
        }
    }

    /// The pause before the next try, by the failures so far.
    fn next_delay(&mut self) -> Duration {
        let noise = next_noise(&mut self.noise);
        if self.failures <= robotou_core::RECONNECT_TRIES {
            self.backoff.delay(self.failures, noise)
        } else {
            self.backoff.slow_delay(noise)
        }
    }

    /// One attempt, counted with the tries before it.
    fn attempt_now(&mut self, automatic: bool, may_ask_user: bool) {
        self.retry_at = None;
        self.attempt_automatic = automatic;
        self.may_ask_user = may_ask_user;
        if let Err(err) = check_destination(&self.destination) {
            self.attempt_automatic = false;
            self.state = ConnectionState::Failed(err);
            return;
        }
        self.replacing_ended |=
            self.generation > 0 && matches!(self.state, ConnectionState::Unreachable(_));
        self.attempt += 1;
        let attempt = self.attempt;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.state = ConnectionState::Connecting;
        let transport = Arc::clone(&self.transport);
        let destination = self.destination.clone();
        let results = self.results_tx.clone();
        let linker = self.linker.clone();
        let one_login = self.one_login.clone();
        thread::spawn(move || {
            let run = || match (&one_login, &linker) {
                (Some(ssh), Some(linker)) => reach_in_one_login(ssh, &destination, linker, &cancel),
                _ => probe::run(transport.as_ref(), &destination, ATTEMPT_TIMEOUT, &cancel)
                    .and_then(|caps| reach(&destination, caps, linker.as_ref(), &cancel)),
            };
            let result = if may_ask_user {
                crate::askpass::may_ask(run)
            } else {
                run()
            };
            let _ = results.send((attempt, result));
        });
    }

    /// Stops any attempt and any pending retry. A result still on its way is dropped.
    pub fn disconnect(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        self.attempt += 1;
        self.retry_at = None;
        self.failures = 0;
        self.last_unreachable = None;
        self.attempt_automatic = false;
        self.may_ask_user = false;
        self.state = ConnectionState::Disconnected;
        self.link = None;
        self.link_server = None;
        self.replacing_ended = false;
    }

    /// Applies results that have arrived, and starts a retry that is due. Returns true when the
    /// state changed.
    pub fn poll(&mut self) -> bool {
        self.poll_at(Instant::now())
    }

    /// [`Connection::poll`] with the current time given, so tests need not wait.
    pub fn poll_at(&mut self, now: Instant) -> bool {
        let mut changed = false;
        while let Ok((attempt, result)) = self.results.try_recv() {
            if attempt != self.attempt {
                continue;
            }
            self.cancel = None;
            self.attempt_automatic = false;
            self.state = match result {
                Ok(Reached::Linked(caps, link)) => {
                    self.install_link(link, caps.server.as_deref());
                    self.connected_at = Some(now);
                    self.last_unreachable = None;
                    if self.generation == 0 || self.replacing_ended {
                        self.generation = self.generation.saturating_add(1);
                    }
                    self.replacing_ended = false;
                    ConnectionState::Connected(caps)
                }
                Ok(Reached::NoServer(caps)) => {
                    self.link = None;
                    self.link_server = None;
                    self.last_unreachable = None;
                    ConnectionState::NoServer(caps)
                }
                Ok(Reached::OldServer(caps, protocol)) => {
                    self.link = None;
                    self.link_server = None;
                    self.last_unreachable = None;
                    ConnectionState::OldServer { caps, protocol }
                }
                Err(
                    err @ (SshError::HostKeyUnknown(_)
                    | SshError::HostKeyChanged(_)
                    | SshError::AuthRequired(_)),
                ) => {
                    self.last_unreachable = None;
                    ConnectionState::AuthRequired(err)
                }
                Err(err) if err.is_transient() => {
                    self.last_unreachable = Some(err.clone());
                    ConnectionState::Unreachable(err)
                }
                Err(err) => {
                    self.last_unreachable = None;
                    ConnectionState::Failed(err)
                }
            };
            match &self.state {
                ConnectionState::Connected(_)
                | ConnectionState::NoServer(_)
                | ConnectionState::OldServer { .. } => self.failures = 0,
                ConnectionState::Unreachable(_) if self.auto_reconnect => {
                    self.failures = self.failures.saturating_add(1);
                    self.retry_at = Some(now + self.next_delay());
                }
                _ => {}
            }
            changed = true;
        }
        let link_ended = matches!(self.state, ConnectionState::Connected(_))
            && self
                .link
                .as_ref()
                .is_some_and(|link| link.needs_reconnect());
        if link_ended {
            self.reconnect_at(now);
            changed = true;
        }
        if self.retry_at.is_some_and(|at| now >= at) {
            self.retry_at = None;
            let may_ask_user = self.failures <= robotou_core::RECONNECT_TRIES;
            self.attempt_now(true, may_ask_user);
            changed = true;
        }
        changed
    }
}

/// The probe and the link to the host's server in one login. A host that did not run the POSIX
/// probe is asked as Windows, and linked with a login of its own.
fn reach_in_one_login(
    ssh: &OpenSsh,
    destination: &str,
    linker: &Linker,
    cancel: &AtomicBool,
) -> Result<Reached, SshError> {
    match login::connect(ssh, destination, ATTEMPT_TIMEOUT, cancel) {
        Ok(found) => {
            let caps = found.caps;
            let Some(first) = found.server else {
                return Ok(Reached::NoServer(caps));
            };
            let link = first.map(|first| {
                let server = caps.server.as_deref().unwrap_or_default();
                Some(Arc::new(HostLink::over_ssh_from(
                    first,
                    ssh.clone(),
                    destination,
                    server,
                    false,
                )))
            });
            reached(caps, link)
        }
        Err(SshError::Failed(posix)) => {
            let caps = probe::run_windows(ssh, destination, posix, ATTEMPT_TIMEOUT, cancel)?;
            reach(destination, caps, Some(linker), cancel)
        }
        Err(e) => Err(e),
    }
}

/// After the probe: connects to the host's server through `linker`, and adds what the server
/// tells of the host (its tools) to `caps`.
fn reach(
    destination: &str,
    caps: Capabilities,
    linker: Option<&Linker>,
    cancel: &AtomicBool,
) -> Result<Reached, SshError> {
    let Some(linker) = linker else {
        return Ok(Reached::Linked(caps, None));
    };
    if caps.server.is_none() {
        return Ok(Reached::NoServer(caps));
    }
    let link = linker(destination, &caps, cancel);
    reached(caps, link)
}

/// What the attempt reached, given the result of connecting to the server the probe found.
fn reached(
    mut caps: Capabilities,
    link: io::Result<Option<Arc<HostLink>>>,
) -> Result<Reached, SshError> {
    match link {
        Ok(link) => {
            if let Some(info) = link
                .as_ref()
                .and_then(|link| link.client().ok())
                .and_then(|(client, _)| client.welcome().info.clone())
            {
                caps.git = info.tools.get("git").cloned().or(caps.git);
                if !info.shell.is_empty() {
                    caps.shell = info.shell;
                }
            }
            Ok(Reached::Linked(caps, link))
        }
        Err(e) => {
            if let Some(error) = e
                .get_ref()
                .and_then(|error| error.downcast_ref::<SshError>())
            {
                return Err(error.clone());
            }
            match robotou_server::client::other_version(&e) {
                Some(protocol) => Ok(Reached::OldServer(caps, protocol)),
                // A robotou from before M8 has no `server stdio`: it speaks protocol 1.
                None if robotou_server::client::no_greeting(&e) => Ok(Reached::OldServer(caps, 1)),
                None => Err(SshError::Failed(t!(
                    "cannot reach the robotou server on the host: {e}",
                    e
                ))),
            }
        }
    }
}

/// A seed for the jitter that differs between connections and runs (never zero, which xorshift
/// would keep forever).
fn seed() -> u64 {
    use std::hash::BuildHasher;
    std::collections::hash_map::RandomState::new().hash_one(0u8) | 1
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::RunOutput;
    use std::sync::Mutex;
    use std::time::Instant;

    const REPORT: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\ngit=/usr/bin/git\nrobotou-probe-end\n";

    /// Answers each run with the next scripted result; a run with `hold` waits until it is
    /// released or cancelled.
    struct Fake {
        answers: Mutex<Vec<Result<RunOutput, SshError>>>,
        hold: Mutex<Option<Receiver<()>>>,
        runs: Mutex<Vec<(String, String)>>,
        may_ask: Mutex<Vec<bool>>,
    }

    impl Fake {
        fn new(answers: Vec<Result<RunOutput, SshError>>) -> Arc<Fake> {
            Arc::new(Fake {
                answers: Mutex::new(answers),
                hold: Mutex::new(None),
                runs: Mutex::new(Vec::new()),
                may_ask: Mutex::new(Vec::new()),
            })
        }
    }

    impl Transport for Fake {
        fn run(
            &self,
            destination: &str,
            remote_command: &str,
            _timeout: Duration,
            cancel: &AtomicBool,
        ) -> Result<RunOutput, SshError> {
            self.runs
                .lock()
                .unwrap()
                .push((destination.into(), remote_command.into()));
            self.may_ask
                .lock()
                .unwrap()
                .push(crate::askpass::may_ask_now());
            let hold = self.hold.lock().unwrap().take();
            if let Some(release) = hold {
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(SshError::Cancelled);
                    }
                    if release.try_recv().is_ok() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }
            self.answers.lock().unwrap().remove(0)
        }
    }

    fn ok(stdout: &str) -> Result<RunOutput, SshError> {
        Ok(RunOutput {
            status: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: String::new(),
        })
    }

    fn settle_at(conn: &mut Connection, now: Instant) {
        let start = Instant::now();
        while conn.state() == &ConnectionState::Connecting {
            assert!(start.elapsed() < Duration::from_secs(10), "no result");
            conn.poll_at(now);
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn settle(conn: &mut Connection) {
        settle_at(conn, Instant::now());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explicit_redial_replaces_the_generation_once_even_on_repeated_input() {
        let fake = Fake::new(vec![ok(REPORT), ok(REPORT)]);
        let mut conn = Connection::new("dev", fake.clone());
        conn.connect();
        settle(&mut conn);
        let generation = conn.generation();
        conn.redial();
        conn.redial();
        settle(&mut conn);
        assert_eq!(fake.runs.lock().unwrap().len(), 2);
        assert_eq!(conn.generation(), generation + 1);
    }

    #[test]
    fn connect_probes_the_host_and_reports_its_capabilities() {
        let fake = Fake::new(vec![ok(REPORT)]);
        let mut conn = Connection::new("deb@dev", fake.clone());
        assert_eq!(conn.state(), &ConnectionState::Disconnected);
        conn.connect();
        assert_eq!(conn.state(), &ConnectionState::Connecting);
        settle(&mut conn);
        let ConnectionState::Connected(caps) = conn.state() else {
            panic!("{:?}", conn.state());
        };
        assert_eq!(caps.os, "Linux");
        assert_eq!(conn.state().label(), "connected · Linux x86_64 · git");
        let runs = fake.runs.lock().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, "deb@dev");
        assert!(runs[0].1.starts_with("sh -c '"), "the probe runs under sh");
    }

    #[test]
    fn a_connection_owned_link_waits_for_the_connection_to_log_in_again() {
        const WITH_SERVER: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\nserver=/home/deb/.robotou/bin/robotou\nrobotou-probe-end\n";
        let make_client = || {
            let (reader, mut server) = std::io::pipe().unwrap();
            let welcome = robotou_server::proto::Welcome {
                commit: None,
                version: robotou_server::proto::VERSION,
                server: String::new(),
                error: None,
                info: None,
                can: Vec::new(),
            };
            robotou_server::proto::write_frame(
                &mut server,
                &robotou_server::proto::Frame::json(robotou_server::proto::Kind::Welcome, &welcome),
            )
            .unwrap();
            (
                robotou_server::Client::over(reader, io::sink()).unwrap(),
                server,
            )
        };
        let (first_client, first_server) = make_client();
        let first_closed = first_client.clone();
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&opens);
        let first_client = Mutex::new(Some(first_client));
        let shared = Arc::new(HostLink::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            first_client
                .lock()
                .unwrap()
                .take()
                .map(crate::server_files::Link::client)
                .ok_or_else(|| io::Error::other("a request tried another login"))
        }));
        let (fresh_client, _fresh_server) = make_client();
        let fresh_client = Mutex::new(Some(fresh_client));
        let fresh = Arc::new(HostLink::new(move || {
            fresh_client
                .lock()
                .unwrap()
                .take()
                .map(crate::server_files::Link::client)
                .ok_or_else(|| io::Error::other("opened twice"))
        }));
        let links = Mutex::new(std::collections::VecDeque::from([
            Arc::clone(&shared),
            Arc::clone(&fresh),
        ]));
        let linker: Linker = Arc::new(move |_, _, _| {
            Ok(Some(
                links
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("one link per login"),
            ))
        });
        let fake = Fake::new(vec![ok(WITH_SERVER), ok(WITH_SERVER)]);
        let mut conn = Connection::new("dev", fake.clone()).with_linker(linker);
        conn.connect();
        settle(&mut conn);
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        drop(first_server);
        let start = Instant::now();
        while !first_closed.is_closed() {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(shared.client().is_err());
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        conn.poll();
        assert_eq!(conn.state(), &ConnectionState::Connecting);
        settle(&mut conn);
        assert!(matches!(conn.state(), ConnectionState::Connected(_)));
        assert!(Arc::ptr_eq(&shared, &conn.link().unwrap()));
        assert!(shared.connected().is_some());
        assert_eq!(conn.generation(), 2);
        assert_eq!(fake.runs.lock().unwrap().len(), 2);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_linked_connection_needs_the_hosts_server_of_this_protocol() {
        const WITH_SERVER: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\nserver=/home/deb/.robotou/bin/robotou\nrobotou-probe-end\n";
        // No server: the linker is not asked.
        let linker: Linker = Arc::new(|_, _, _| panic!("no server to link to"));
        let mut conn = Connection::new("deb@dev", Fake::new(vec![ok(REPORT)])).with_linker(linker);
        conn.connect();
        settle(&mut conn);
        assert!(
            matches!(conn.state(), ConnectionState::NoServer(_)),
            "{:?}",
            conn.state()
        );
        assert!(conn.state().label().contains("no robotou server"));
        assert!(conn.link().is_none());

        // Another protocol: told apart from any other failure.
        let linker: Linker = Arc::new(|destination, caps, _| {
            assert_eq!(destination, "deb@dev");
            assert_eq!(
                caps.server.as_deref(),
                Some("/home/deb/.robotou/bin/robotou")
            );
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                robotou_server::client::OtherVersion {
                    server: 1,
                    message: "old".into(),
                },
            ))
        });
        let mut conn =
            Connection::new("deb@dev", Fake::new(vec![ok(WITH_SERVER)])).with_linker(linker);
        conn.connect();
        settle(&mut conn);
        assert!(
            matches!(conn.state(), ConnectionState::OldServer { protocol: 1, .. }),
            "{:?}",
            conn.state()
        );
        assert!(conn.state().label().contains("too old (protocol 1)"));

        // A robotou too old for `server stdio` hangs up without a greeting.
        let linker: Linker = Arc::new(|_, _, _| {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the server did not answer",
            ))
        });
        let mut conn =
            Connection::new("deb@dev", Fake::new(vec![ok(WITH_SERVER)])).with_linker(linker);
        conn.connect();
        settle(&mut conn);
        assert!(
            matches!(conn.state(), ConnectionState::OldServer { protocol: 1, .. }),
            "{:?}",
            conn.state()
        );

        // A server that does not answer: the attempt failed.
        let linker: Linker = Arc::new(|_, _, _| Err(io::Error::other("broken pipe")));
        let mut conn =
            Connection::new("deb@dev", Fake::new(vec![ok(WITH_SERVER)])).with_linker(linker);
        conn.connect();
        settle(&mut conn);
        assert!(
            matches!(conn.state(), ConnectionState::Failed(SshError::Failed(why)) if why.contains("broken pipe")),
            "{:?}",
            conn.state()
        );
    }

    #[test]
    fn failures_map_to_states_that_say_what_to_do() {
        let cases = [
            (Err(SshError::HostKeyChanged("changed".into())), "auth"),
            (Err(SshError::HostKeyUnknown("unknown".into())), "auth"),
            (Err(SshError::AuthRequired("denied".into())), "auth"),
            (
                Err(SshError::Unreachable("timed out".into())),
                "unreachable",
            ),
            (Err(SshError::TimedOut), "unreachable"),
            (Err(SshError::NotFound), "failed"),
            (ok("no markers here"), "failed"),
        ];
        for (answer, want) in cases {
            // A host that does not run the POSIX probe is asked the Windows one too.
            let mut conn = Connection::new("dev", Fake::new(vec![answer, ok("no markers either")]));
            conn.connect();
            settle(&mut conn);
            let got = match conn.state() {
                ConnectionState::AuthRequired(_) => "auth",
                ConnectionState::Unreachable(_) => "unreachable",
                ConnectionState::Failed(_) => "failed",
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(got, want);
        }
    }

    #[test]
    fn a_bad_destination_fails_without_running_ssh() {
        let fake = Fake::new(Vec::new());
        let mut conn = Connection::new("-oProxyCommand=evil", fake.clone());
        conn.connect();
        assert!(matches!(
            conn.state(),
            ConnectionState::Failed(SshError::BadDestination(_))
        ));
        assert!(fake.runs.lock().unwrap().is_empty());
    }

    #[test]
    fn disconnect_cancels_the_attempt_and_drops_its_late_result() {
        let (release, hold) = channel();
        let fake = Fake::new(vec![ok(REPORT), ok(REPORT)]);
        *fake.hold.lock().unwrap() = Some(hold);
        let mut conn = Connection::new("dev", fake.clone());
        conn.connect();
        // A second connect while the first runs starts nothing new.
        conn.connect();
        conn.disconnect();
        assert_eq!(conn.state(), &ConnectionState::Disconnected);
        let _ = release.send(());
        // The cancelled attempt reports `Cancelled`; it belongs to an old attempt and is dropped.
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(200) {
            assert!(!conn.poll(), "a stale result changed the state");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(conn.state(), &ConnectionState::Disconnected);
        assert_eq!(
            fake.runs.lock().unwrap().len(),
            1,
            "one worker per connection"
        );

        // Connecting again works and uses a fresh attempt.
        conn.connect();
        settle(&mut conn);
        assert!(matches!(conn.state(), ConnectionState::Connected(_)));
    }

    #[cfg(unix)]
    #[test]
    fn disconnect_cancels_the_server_linker() {
        use std::os::unix::fs::PermissionsExt;

        const WINDOWS_WITH_SERVER: &str = "robotou-probe-begin\nos=Windows\narch=x86_64\nhome=C:/Users/deb\nshell=cmd.exe\nserver=C:/robotou.exe\nrobotou-probe-end\n";
        let run = tempfile::tempdir().unwrap();
        let program = run.path().join("fake-ssh");
        std::fs::write(
            &program,
            r#"#!/bin/sh
root=$(dirname "$0")
parent=$$
(
    : > "$root/monitor"
    while kill -0 "$parent" 2>/dev/null; do sleep 0.01; done
    : > "$root/stopped"
) </dev/null >/dev/null 2>&1 &
while [ ! -f "$root/monitor" ]; do sleep 0.01; done
: > "$root/ready"
while [ ! -f "$root/release" ]; do sleep 0.01; done
exit 255
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ssh = OpenSsh::new(crate::SshOptions {
            program,
            ..Default::default()
        });
        let mut conn = Connection::new("dev", Fake::new(vec![ok(WINDOWS_WITH_SERVER)]))
            .with_linker(ssh_linker(ssh));
        conn.connect();
        let ready = run.path().join("ready");
        let stopped = run.path().join("stopped");
        let start = Instant::now();
        while !ready.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "SSH did not start"
            );
            thread::sleep(Duration::from_millis(5));
        }

        conn.disconnect();
        let start = Instant::now();
        while !stopped.exists() && start.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(5));
        }
        let cancelled = stopped.exists();
        std::fs::write(run.path().join("release"), "").unwrap();
        let start = Instant::now();
        while !stopped.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "SSH did not stop"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(cancelled, "disconnect left the server SSH running");
    }

    #[test]
    fn backoff_doubles_up_to_the_cap_within_the_jitter() {
        let exact = Backoff {
            jitter: 0.0,
            ..Backoff::default()
        };
        let secs: Vec<u64> = (1..=7).map(|n| exact.delay(n, 0.5).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
        let jittered = Backoff::default();
        for n in 1..=8 {
            let base = exact.delay(n, 0.5).as_secs_f64();
            let low = jittered.delay(n, 0.0).as_secs_f64();
            let high = jittered.delay(n, 1.0).as_secs_f64();
            assert!((low - base * 0.8).abs() < 1e-9, "retry {n}");
            assert!(
                high <= 30.0 && high >= base.min(30.0) - 1e-9,
                "retry {n}: {high}"
            );
        }
        assert_eq!(exact.slow_delay(0.5), SLOW_RECONNECT_INTERVAL);
        assert_eq!(jittered.slow_delay(0.0), Duration::from_secs_f64(48.0));
        assert_eq!(jittered.slow_delay(1.0), Duration::from_secs_f64(72.0));
        let mut state = seed();
        for _ in 0..1000 {
            let x = next_noise(&mut state);
            assert!((0.0..1.0).contains(&x));
        }
    }

    fn unreachable() -> Result<RunOutput, SshError> {
        Err(SshError::Unreachable("Connection timed out".into()))
    }

    fn finish_quick_retries(conn: &mut Connection, now: &mut Instant) {
        for _ in 0..robotou_core::RECONNECT_TRIES {
            *now += Duration::from_secs(60);
            assert!(conn.poll_at(*now));
            settle_at(conn, *now);
        }
    }

    fn wait_for_runs(fake: &Fake, count: usize) {
        let start = Instant::now();
        while fake.runs.lock().unwrap().len() < count {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "attempt did not start"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_skipped_key_does_not_stop_the_slow_tries_at_a_windows_host() {
        use std::os::unix::fs::PermissionsExt;

        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("no Python 3: fake SSH is not tried");
            return;
        }
        let run = tempfile::tempdir().unwrap();
        let program = run.path().join("ssh");
        let count = run.path().join("count");
        let script = format!(
            r#"#!/usr/bin/env python3
import os, pathlib, socket, sys
if '-V' in sys.argv:
    print('OpenSSH_9.9p1', file=sys.stderr)
    sys.exit(0)
path = pathlib.Path({count:?})
n = int(path.read_text()) + 1 if path.exists() else 1
path.write_text(str(n))
if n <= 4:
    print('Connection timed out', file=sys.stderr)
    sys.exit(255)
if sys.argv[-1].startswith('sh -c'):
    port, token = os.environ['ROBOTOU_ASKPASS'].split(' ')
    with socket.create_connection(('127.0.0.1', int(port))) as stream:
        stream.settimeout(2)
        question = r"Enter passphrase for key 'C:\Users\dev\.ssh\id_ed25519':"
        stream.sendall((token + '\n' + question + '\n').encode())
        assert stream.recv(1024) == b''
    # Another configured, unencrypted key authenticates. Windows runs the command.
    print("'sh' is not recognized as an internal or external command", file=sys.stderr)
    sys.exit(1)
print('robotou-probe-begin\r\nos=Windows\r\narch=AMD64\r\nhome=C:\\Users\\dev\r\nserver=C:\\Users\\dev\\.robotou\\bin\\robotou.exe\r\nrobotou-probe-end\r\n', end='')
"#,
            count = count.to_string_lossy()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ssh = OpenSsh::new(crate::SshOptions {
            program,
            askpass: Some(Arc::new(crate::Askpass::new("unused-helper".into()))),
            ..Default::default()
        });
        let mut conn = Connection::new("dev", Arc::new(ssh.clone()))
            .with_ssh(ssh)
            .with_linker(Arc::new(|_, caps, _| {
                assert!(caps.is_windows());
                assert_eq!(
                    caps.server.as_deref(),
                    Some(r"C:\Users\dev\.robotou\bin\robotou.exe")
                );
                Ok(None)
            }));
        let mut now = Instant::now();
        conn.connect();
        settle_at(&mut conn, now);
        finish_quick_retries(&mut conn, &mut now);
        now += Duration::from_secs(600);
        conn.poll_at(now);
        settle_at(&mut conn, now);
        assert!(
            matches!(conn.state(), ConnectionState::Connected(caps) if caps.is_windows()),
            "a successfully authenticated Windows command became {:?}; logins: {}",
            conn.state(),
            std::fs::read_to_string(&count).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_login_that_needs_an_answer_stops_whatever_ssh_reports() {
        use std::os::unix::fs::PermissionsExt;

        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("no Python 3: fake SSH is not tried");
            return;
        }
        for case in ["code", "password", "passphrase", "host-key", "refused"] {
            let run = tempfile::tempdir().unwrap();
            let program = run.path().join("ssh");
            let count = run.path().join("count");
            let script = format!(
                r#"#!/usr/bin/env python3
import os, pathlib, socket, sys
if '-V' in sys.argv:
    print('OpenSSH_9.9p1', file=sys.stderr)
    sys.exit(0)
case = {case:?}
path = pathlib.Path({count:?})
n = int(path.read_text()) + 1 if path.exists() else 1
path.write_text(str(n))
if n <= 4:
    print('Connection timed out', file=sys.stderr)
    sys.exit(255)
if case == 'code':
    questions = [('(dev@host) Password:', b'+remembered'),
                 ('(dev@host) Verification code:', b'')]
elif case == 'password':
    questions = [('(dev@host) Password:', b'')]
elif case == 'passphrase':
    questions = [("Enter passphrase for key '/home/dev/.ssh/id_ed25519':", b'')]
elif case == 'host-key':
    questions = [("The authenticity of host 'dev (192.0.2.1)' can't be established. ED25519 key fingerprint is SHA256:abc. Are you sure you want to continue connecting (yes/no/[fingerprint])?", b'')]
else:
    questions = [('(dev@host) Password:', b'+remembered')]
port, token = os.environ['ROBOTOU_ASKPASS'].split(' ')
for question, expected in questions:
    with socket.create_connection(('127.0.0.1', int(port))) as stream:
        stream.settimeout(2)
        stream.sendall((token + '\n' + question + '\n').encode())
        answer = b''
        while True:
            chunk = stream.recv(1024)
            if not chunk:
                break
            answer += chunk
        assert answer == expected, (case, question, answer)
if case == 'refused':
    print('Permission denied (publickey,password).', file=sys.stderr)
else:
    print('Connection closed by 192.0.2.1 port 22', file=sys.stderr)
sys.exit(255)
"#,
                count = count.to_string_lossy()
            );
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let askpass = Arc::new(crate::Askpass::new("unused-helper".into()));
            if matches!(case, "code" | "refused") {
                askpass.set(
                    "dev",
                    "dev@host",
                    zeroize::Zeroizing::new("remembered".into()),
                );
            }
            let ssh = OpenSsh::new(crate::SshOptions {
                program,
                askpass: Some(Arc::clone(&askpass)),
                ..Default::default()
            });
            let mut conn = Connection::new("dev", Arc::new(ssh.clone())).with_ssh(ssh);
            let mut now = Instant::now();
            conn.connect();
            settle_at(&mut conn, now);
            finish_quick_retries(&mut conn, &mut now);
            now += Duration::from_secs(600);
            conn.poll_at(now);
            settle_at(&mut conn, now);

            assert!(
                matches!(conn.state(), ConnectionState::AuthRequired(_)),
                "{case} became {:?}",
                conn.state()
            );
            assert!(!conn.may_ask_user());
            assert_eq!(conn.retry_in(now), None);
            conn.poll_at(now + Duration::from_secs(3600));
            assert_eq!(std::fs::read_to_string(&count).unwrap(), "5", "{case}");
            if case == "refused" {
                assert!(askpass.take_wanted("dev").unwrap().wrong);
            }
        }
    }

    #[test]
    fn an_unreachable_host_is_tried_again_after_the_backoff() {
        let fake = Fake::new(vec![
            unreachable(),
            unreachable(),
            ok(REPORT),
            unreachable(),
        ]);
        let mut conn = Connection::new("dev", fake.clone()).with_backoff(Backoff {
            jitter: 0.0,
            ..Backoff::default()
        });
        conn.connect();
        settle(&mut conn);
        assert!(matches!(conn.state(), ConnectionState::Unreachable(_)));
        let now = Instant::now();
        let first = conn.retry_in(now).expect("a retry is due");
        assert!(first <= Duration::from_secs(1));
        // Not yet due: nothing happens.
        assert!(!conn.poll_at(now));
        assert_eq!(fake.runs.lock().unwrap().len(), 1);

        // Due: a new attempt runs, fails again, and waits twice as long.
        conn.poll_at(now + Duration::from_secs(60));
        assert_eq!(conn.state(), &ConnectionState::Connecting);
        settle(&mut conn);
        let second = conn.retry_in(Instant::now()).unwrap();
        assert!(second > Duration::from_millis(1500) && second <= Duration::from_secs(2));

        // The third attempt succeeds and clears the count: the next failure waits 1 s again.
        conn.poll_at(Instant::now() + Duration::from_secs(60));
        settle(&mut conn);
        assert!(matches!(conn.state(), ConnectionState::Connected(_)));
        assert_eq!(conn.retry_in(Instant::now()), None);
        conn.state = ConnectionState::Disconnected;
        conn.connect();
        settle(&mut conn);
        assert!(conn.retry_in(Instant::now()).unwrap() <= Duration::from_secs(1));
        assert_eq!(fake.runs.lock().unwrap().len(), 4);
    }

    #[test]
    fn after_three_quick_retries_slow_tries_go_on_without_asking_and_succeed() {
        let fake = Fake::new(vec![
            unreachable(),
            unreachable(),
            unreachable(),
            unreachable(),
            unreachable(),
            ok(REPORT),
        ]);
        let mut conn = Connection::new("dev", fake.clone()).with_backoff(Backoff {
            jitter: 0.0,
            ..Backoff::default()
        });
        let mut now = Instant::now();
        conn.connect();
        settle_at(&mut conn, now);
        finish_quick_retries(&mut conn, &mut now);

        assert_eq!(fake.runs.lock().unwrap().len(), 4);
        assert!(conn.retrying_slowly());
        assert_eq!(conn.retry_in(now), Some(SLOW_RECONNECT_INTERVAL));
        assert_eq!(*fake.may_ask.lock().unwrap(), [true, true, true, true]);

        now += SLOW_RECONNECT_INTERVAL;
        conn.poll_at(now);
        settle_at(&mut conn, now);
        assert!(conn.retrying_slowly());
        assert_eq!(conn.retry_in(now), Some(SLOW_RECONNECT_INTERVAL));

        now += SLOW_RECONNECT_INTERVAL;
        conn.poll_at(now);
        settle_at(&mut conn, now);
        assert!(matches!(conn.state(), ConnectionState::Connected(_)));
        assert_eq!(conn.retry_in(now), None);
        assert_eq!(fake.runs.lock().unwrap().len(), 6);
        assert_eq!(
            *fake.may_ask.lock().unwrap(),
            [true, true, true, true, false, false]
        );
    }

    #[test]
    fn a_host_that_drops_every_new_connection_gets_growing_pauses() {
        let fake = Fake::new(vec![ok(REPORT); 8]);
        let mut conn = Connection::new("dev", fake.clone()).with_backoff(Backoff {
            jitter: 0.0,
            ..Backoff::default()
        });
        let mut now = Instant::now();
        conn.connect();
        settle_at(&mut conn, now);
        // Lost after a long time, then at once each time.
        now += Duration::from_secs(3600);
        conn.reconnect_at(now);
        settle_at(&mut conn, now);
        conn.reconnect_at(now);
        settle_at(&mut conn, now);
        assert!(matches!(conn.state(), ConnectionState::Connected(_)));
        for seconds in [1, 2, 4, 60, 60] {
            conn.reconnect_at(now);
            assert_eq!(conn.retry_in(now), Some(Duration::from_secs(seconds)));
            now += Duration::from_secs(seconds);
            conn.poll_at(now);
            settle_at(&mut conn, now);
            assert!(matches!(conn.state(), ConnectionState::Connected(_)));
        }
        assert_eq!(fake.runs.lock().unwrap().len(), 8);
    }

    #[test]
    fn a_slow_try_stops_on_a_refused_login_or_host_key_problem_without_asking() {
        for answer in [
            Err(SshError::AuthRequired("denied".into())),
            Err(SshError::HostKeyUnknown("unknown".into())),
            Err(SshError::HostKeyChanged("changed".into())),
        ] {
            let mut answers = vec![unreachable(); 4];
            answers.push(answer);
            let fake = Fake::new(answers);
            let mut conn = Connection::new("dev", fake.clone()).with_backoff(Backoff {
                jitter: 0.0,
                ..Backoff::default()
            });
            let mut now = Instant::now();
            conn.connect();
            settle_at(&mut conn, now);
            finish_quick_retries(&mut conn, &mut now);
            now += SLOW_RECONNECT_INTERVAL;
            conn.poll_at(now);
            settle_at(&mut conn, now);

            assert!(matches!(conn.state(), ConnectionState::AuthRequired(_)));
            assert!(!conn.may_ask_user());
            assert_eq!(conn.retry_in(now), None);
            conn.poll_at(now + Duration::from_secs(3600));
            assert_eq!(fake.runs.lock().unwrap().len(), 5);
            assert_eq!(fake.may_ask.lock().unwrap().last(), Some(&false));
        }
    }

    #[test]
    fn a_clock_jump_starts_one_slow_try_not_a_burst() {
        let fake = Fake::new(vec![unreachable(); 8]);
        let mut conn = Connection::new("dev", fake.clone()).with_backoff(Backoff {
            jitter: 0.0,
            ..Backoff::default()
        });
        let mut now = Instant::now();
        conn.connect();
        settle_at(&mut conn, now);
        finish_quick_retries(&mut conn, &mut now);
        let (release, hold) = channel();
        *fake.hold.lock().unwrap() = Some(hold);

        let woke = now + Duration::from_secs(24 * 60 * 60);
        conn.poll_at(woke);
        wait_for_runs(&fake, 5);
        assert_eq!(conn.state(), &ConnectionState::Connecting);
        conn.poll_at(woke + Duration::from_secs(24 * 60 * 60));
        assert_eq!(fake.runs.lock().unwrap().len(), 5);

        release.send(()).unwrap();
        settle_at(&mut conn, woke);
        assert_eq!(conn.retry_in(woke), Some(SLOW_RECONNECT_INTERVAL));
        conn.poll_at(woke);
        assert_eq!(fake.runs.lock().unwrap().len(), 5);
    }

    #[test]
    fn host_key_and_login_problems_are_never_retried() {
        for answer in [
            Err(SshError::HostKeyChanged("changed".into())),
            Err(SshError::HostKeyUnknown("unknown".into())),
            Err(SshError::AuthRequired("denied".into())),
            Err(SshError::NotFound),
        ] {
            let fake = Fake::new(vec![answer]);
            let mut conn = Connection::new("dev", fake.clone());
            conn.connect();
            settle(&mut conn);
            assert_eq!(conn.retry_in(Instant::now()), None, "{:?}", conn.state());
            conn.poll_at(Instant::now() + Duration::from_secs(3600));
            assert_eq!(fake.runs.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn disconnect_or_turning_retries_off_stops_pending_and_running_tries() {
        let fake = Fake::new(vec![unreachable(), unreachable()]);
        let mut conn = Connection::new("dev", fake.clone());
        conn.connect();
        settle(&mut conn);
        assert!(conn.retry_in(Instant::now()).is_some());
        conn.disconnect();
        assert_eq!(conn.retry_in(Instant::now()), None);
        conn.poll_at(Instant::now() + Duration::from_secs(3600));
        assert_eq!(conn.state(), &ConnectionState::Disconnected);

        conn.connect();
        settle(&mut conn);
        conn.set_auto_reconnect(false);
        assert_eq!(conn.retry_in(Instant::now()), None);
        conn.poll_at(Instant::now() + Duration::from_secs(3600));
        assert_eq!(fake.runs.lock().unwrap().len(), 2);
        assert!(matches!(conn.state(), ConnectionState::Unreachable(_)));

        let fake = Fake::new(vec![unreachable(); 8]);
        let mut conn = Connection::new("dev", fake.clone()).with_backoff(Backoff {
            jitter: 0.0,
            ..Backoff::default()
        });
        let mut now = Instant::now();
        conn.connect();
        settle_at(&mut conn, now);
        finish_quick_retries(&mut conn, &mut now);
        let (_release, hold) = channel();
        *fake.hold.lock().unwrap() = Some(hold);
        now += SLOW_RECONNECT_INTERVAL;
        conn.poll_at(now);
        wait_for_runs(&fake, 5);
        conn.set_auto_reconnect(false);
        assert!(matches!(conn.state(), ConnectionState::Unreachable(_)));
        assert_eq!(conn.retry_in(now), None);
        conn.poll_at(now + Duration::from_secs(3600));
        assert_eq!(fake.runs.lock().unwrap().len(), 5);
    }
}
