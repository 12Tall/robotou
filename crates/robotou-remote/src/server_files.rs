//! A remote workspace's files through the robotou server on its host (M8-3): one
//! `ssh -T host -- robotou server stdio` connection, kept and shared by every request, instead
//! of SFTP. Listings use the host's own copy of the workspace rules (global git excludes
//! included), saves are checked and renamed on the host, and searches run there.
//!
//! A host without a server that answers `server stdio` does not open as a workspace (M8-6).

use std::io;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use robotou_core::t;
use robotou_core::workspace_fs::{DirEntry, FileSystemBackend, RelPath};
use robotou_server::files::TextFiles;
use robotou_server::proto::{
    FileVersion, ScopedFileKind, ScopedIssueCode, ScopedListItem as WireScopedListItem,
    ScopedMetadata as WireScopedMetadata, WriteBase,
};
use robotou_server::Client;

use crate::askpass::RunEnd;
use crate::backend::{Base, Fetched, RemoteFiles, StoreError, Version};
use crate::scoped_files::{
    wire_path, ScopedCapabilities, ScopedEntryKind, ScopedError, ScopedIssueKind, ScopedListItem,
    ScopedListing, ScopedMetadata, ScopedMkdir,
};
use crate::ssh::{unanswered_authentication, OpenSsh, SshError};

/// One connection to a host's server: the client and the `ssh` behind it.
pub struct Link {
    pub client: Client,
    child: Option<Child>,
    route_lease: Option<tempfile::NamedTempFile>,
}

impl Link {
    pub(crate) fn with_lease(mut self, lease: Option<tempfile::NamedTempFile>) -> Self {
        self.route_lease = lease;
        self
    }

    /// A connection to the server at the other end of `child`'s pipes, which the link now owns
    /// and ends with.
    pub fn over_child(client: Client, child: Child) -> Link {
        Link {
            client,
            child: Some(child),
            route_lease: None,
        }
    }

    /// A connection that is only the client (tests, or a server on this machine).
    pub fn client(client: Client) -> Link {
        Link {
            client,
            child: None,
            route_lease: None,
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The exit code of a child that closed its output, so is about to end; `None` if it does not.
fn exit_code(child: &mut Child) -> Option<i32> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(500) {
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// A server login gets twice the connection attempt's 30 seconds: slow shell startup still has
/// room, but a server that never greets cannot hold every caller forever.
const SSH_OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// A worker remains bounded but leaves time for a person to answer askpass; without a question the
/// opener itself still finishes in a minute.
const CLIENT_WAIT: Duration = Duration::from_secs(5 * 60);

/// Makes connections to the server `server` on `destination`: one `ssh … server stdio` each.
fn ssh_opener(
    ssh: OpenSsh,
    destination: &str,
    server: &str,
    windows: bool,
) -> impl Fn(Arc<AtomicBool>) -> io::Result<Link> + Send + Sync + 'static {
    let destination = destination.to_string();
    let line = if windows {
        crate::windows::cmd_call(server, &["server", "stdio"])
    } else {
        crate::quote::sh_command(&[server, "server", "stdio"])
    };
    move |cancel| {
        let started = Instant::now();
        crate::ssh::check_destination(&destination).map_err(|e| io::Error::other(e.to_string()))?;
        let (mut command, ticket, lease) = ssh
            .command(&destination, ssh.args(&destination, &line), &cancel, true)
            .map_err(io::Error::other)?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                ssh.done(ticket, RunEnd::Failed);
                return Err(error);
            }
        };
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (ready, result) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = ready.send(Client::over(stdout, stdin));
        });
        let mut left = SSH_OPEN_TIMEOUT;
        let mut last = started;
        loop {
            match result.recv_timeout(Duration::from_millis(20)) {
                Ok(Ok(client)) => {
                    ssh.done(ticket, RunEnd::Succeeded);
                    return Ok(Link::over_child(client, child).with_lease(lease));
                }
                Ok(Err(e)) => {
                    // A password the host no longer takes must not be sent with every request
                    // that tries to connect again. 255 is ssh's own failure.
                    let refused = exit_code(&mut child) == Some(255);
                    let end = if refused {
                        RunEnd::Refused
                    } else {
                        RunEnd::Failed
                    };
                    let declined = ssh.done(ticket, end);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(if refused && declined {
                        io::Error::other(unanswered_authentication())
                    } else {
                        e
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let refused = exit_code(&mut child) == Some(255);
                    let end = if refused {
                        RunEnd::Refused
                    } else {
                        RunEnd::Failed
                    };
                    let declined = ssh.done(ticket, end);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(if refused && declined {
                        io::Error::other(unanswered_authentication())
                    } else {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "the server did not answer")
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            let asking = match (&ssh.options.askpass, &ticket) {
                (Some(askpass), Some(ticket)) => askpass.waits(ticket),
                _ => false,
            };
            if !asking {
                left = left.saturating_sub(now - last);
            }
            last = now;
            let stopped = if cancel.load(Ordering::SeqCst) {
                Some((io::ErrorKind::Interrupted, crate::ssh::SshError::Cancelled))
            } else if left.is_zero() {
                Some((io::ErrorKind::TimedOut, crate::ssh::SshError::TimedOut))
            } else {
                None
            };
            if let Some((kind, why)) = stopped {
                let _ = child.kill();
                let _ = child.wait();
                let declined = ssh.done(ticket, RunEnd::Failed);
                return Err(if declined && kind != io::ErrorKind::Interrupted {
                    io::Error::other(unanswered_authentication())
                } else {
                    io::Error::new(kind, why.to_string())
                });
            }
        }
    }
}

type Opener = Arc<dyn Fn(Arc<AtomicBool>) -> io::Result<Link> + Send + Sync>;

#[derive(Clone)]
struct LinkError {
    kind: io::ErrorKind,
    message: String,
    protocol: Option<u32>,
    ssh: Option<SshError>,
}

impl LinkError {
    fn of(error: &io::Error) -> LinkError {
        LinkError {
            kind: error.kind(),
            message: error.to_string(),
            protocol: robotou_server::client::other_version(error),
            ssh: error
                .get_ref()
                .and_then(|error| error.downcast_ref::<SshError>())
                .cloned(),
        }
    }

    fn timed_out() -> LinkError {
        LinkError {
            kind: io::ErrorKind::TimedOut,
            message: crate::ssh::SshError::TimedOut.to_string(),
            protocol: None,
            ssh: None,
        }
    }

    fn cancelled() -> LinkError {
        LinkError {
            kind: io::ErrorKind::Interrupted,
            message: crate::ssh::SshError::Cancelled.to_string(),
            protocol: None,
            ssh: None,
        }
    }

    fn connection_ended() -> LinkError {
        LinkError {
            kind: io::ErrorKind::ConnectionAborted,
            message: io::Error::from(io::ErrorKind::ConnectionAborted).to_string(),
            protocol: None,
            ssh: None,
        }
    }

    fn error(&self) -> io::Error {
        if let Some(error) = &self.ssh {
            return io::Error::new(self.kind, error.clone());
        }
        match self.protocol {
            Some(server) => io::Error::new(
                self.kind,
                robotou_server::client::OtherVersion {
                    server,
                    message: self.message.clone(),
                },
            ),
            None => io::Error::new(self.kind, self.message.clone()),
        }
    }
}

enum ConnectionStatus {
    Connected(Link),
    Connecting(u64),
    Down,
}

struct Opening {
    attempt: u64,
    cancel: Arc<AtomicBool>,
}

struct LinkState {
    status: ConnectionStatus,
    last_error: Option<LinkError>,
    opening: Option<Opening>,
    next_attempt: u64,
    generation: u64,
    /// A [`crate::Connection`] supplies replacements; requests must not make logins of their own.
    managed: bool,
}

struct SharedLink {
    open: Opener,
    state: Mutex<LinkState>,
    changed: Condvar,
}

/// The connection to a host's server, made when first needed and made again when it ended.
pub struct HostLink {
    instance_id: u64,
    pub(crate) usb_probe_busy: Arc<AtomicBool>,
    shared: Arc<SharedLink>,
}

impl HostLink {
    /// A link whose connections `open` makes.
    pub fn new(open: impl Fn() -> io::Result<Link> + Send + Sync + 'static) -> HostLink {
        HostLink::new_cancelable(move |_| open())
    }

    fn new_cancelable(
        open: impl Fn(Arc<AtomicBool>) -> io::Result<Link> + Send + Sync + 'static,
    ) -> HostLink {
        HostLink::from_parts(Arc::new(open), ConnectionStatus::Down, 0)
    }

    fn from_parts(open: Opener, status: ConnectionStatus, generation: u64) -> HostLink {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        HostLink {
            instance_id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            usb_probe_busy: Arc::default(),
            shared: Arc::new(SharedLink {
                open,
                state: Mutex::new(LinkState {
                    status,
                    last_error: None,
                    opening: None,
                    next_attempt: 0,
                    generation,
                    managed: false,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    /// A link to the server on this machine, started from `exe` (robotou) when none runs that
    /// will do; see [`robotou_server::local`]. What it starts runs in this process's environment.
    pub fn local(exe: &std::path::Path) -> HostLink {
        let exe = exe.to_path_buf();
        HostLink::new(move || {
            let environment = robotou_server::proto::Environment::here();
            robotou_server::local::connect(&exe, environment)
                .map(|local| Link::client(local.client))
        })
    }

    /// A link to the server `server` (its path on the host) on `destination`, through `ssh`.
    pub fn over_ssh(ssh: OpenSsh, destination: &str, server: &str, windows: bool) -> HostLink {
        HostLink::new_cancelable(ssh_opener(ssh, destination, server, windows))
    }

    /// As [`HostLink::over_ssh`], with `first` as the connection already made (by the login
    /// that also probed the host); a later connection is made by `ssh` as usual.
    pub fn over_ssh_from(
        first: Link,
        ssh: OpenSsh,
        destination: &str,
        server: &str,
        windows: bool,
    ) -> HostLink {
        HostLink::from_parts(
            Arc::new(ssh_opener(ssh, destination, server, windows)),
            ConnectionStatus::Connected(first),
            1,
        )
    }

    fn state(&self) -> MutexGuard<'_, LinkState> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Leaves replacement logins to the [`crate::Connection`] that owns this link.
    pub(crate) fn managed_by_connection(&self) {
        self.state().managed = true;
    }

    /// Only used after the user has chosen to interrupt a live session.
    /// Keep the shared handle so panes receive the successor transport.
    #[cfg(target_os = "linux")]
    pub(crate) fn end_for_redial(&self) {
        let mut state = self.state();
        if let Some(opening) = state.opening.take() {
            opening.cancel.store(true, Ordering::SeqCst);
        }
        let old = std::mem::replace(&mut state.status, ConnectionStatus::Down);
        self.shared.changed.notify_all();
        drop(state);
        if let ConnectionStatus::Connected(link) = old {
            retire(link);
        }
    }

    /// Whether a connection installed here has ended and needs its owning connection to replace it.
    pub(crate) fn needs_reconnect(&self) -> bool {
        let mut state = self.state();
        let old = take_closed(&mut state);
        let down =
            state.managed && state.generation > 0 && matches!(state.status, ConnectionStatus::Down);
        drop(state);
        if let Some(old) = old {
            retire(old);
        }
        down
    }

    fn start_opening(&self, state: &mut LinkState) -> u64 {
        if let Some(opening) = &state.opening {
            return opening.attempt;
        }
        state.next_attempt = state.next_attempt.wrapping_add(1);
        let attempt = state.next_attempt;
        let cancel = Arc::new(AtomicBool::new(false));
        state.opening = Some(Opening {
            attempt,
            cancel: Arc::clone(&cancel),
        });
        state.status = ConnectionStatus::Connecting(attempt);
        let shared = Arc::clone(&self.shared);
        let may_ask = crate::askpass::may_ask_now();
        std::thread::spawn(move || {
            if may_ask {
                crate::askpass::may_ask(|| finish_opening(shared, attempt, cancel));
            } else {
                finish_opening(shared, attempt, cancel);
            }
        });
        attempt
    }

    /// Process-local identity for pending approvals. A replacement link can
    /// reuse both the previous allocation address and its generation number.
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// The number of connections installed here. It changes only after an ended connection has a
    /// successor (the first connection changes it from zero to one).
    pub fn generation(&self) -> u64 {
        self.state().generation
    }

    /// Moves `fresh`'s connection here when this one is down or connecting. A live connection
    /// stays, since requests and programs may still be using it. Returns whether it moved.
    pub(crate) fn take_connection_from(&self, fresh: &HostLink) -> bool {
        if Arc::ptr_eq(&self.shared, &fresh.shared) {
            return false;
        }
        let next = {
            let mut state = fresh.state();
            let live = matches!(
                &state.status,
                ConnectionStatus::Connected(link) if !link.client.is_closed()
            );
            if !live {
                return false;
            }
            if let Some(opening) = &state.opening {
                opening.cancel.store(true, Ordering::SeqCst);
            }
            let ConnectionStatus::Connected(link) =
                std::mem::replace(&mut state.status, ConnectionStatus::Down)
            else {
                unreachable!("checked above")
            };
            fresh.shared.changed.notify_all();
            link
        };

        let mut state = self.state();
        if matches!(
            &state.status,
            ConnectionStatus::Connected(link) if !link.client.is_closed()
        ) {
            drop(state);
            retire(next);
            return false;
        }
        if let Some(opening) = &state.opening {
            opening.cancel.store(true, Ordering::SeqCst);
        }
        let old = match std::mem::replace(&mut state.status, ConnectionStatus::Connected(next)) {
            ConnectionStatus::Connected(link) => Some(link),
            ConnectionStatus::Connecting(_) | ConnectionStatus::Down => None,
        };
        state.last_error = None;
        state.generation = state.generation.saturating_add(1);
        self.shared.changed.notify_all();
        drop(state);
        if let Some(old) = old {
            retire(old);
        }
        true
    }

    /// The client of the connection, made on one opener thread when there is none or it ended;
    /// and whether this call waited for that connection. Waiting workers give up after a limit.
    pub fn client(&self) -> io::Result<(Client, bool)> {
        self.client_wait(CLIENT_WAIT)
    }

    pub(crate) fn client_until_cancelled(&self, cancel: &AtomicBool) -> io::Result<(Client, bool)> {
        self.client_wait_with_cancel(CLIENT_WAIT, Some(cancel))
    }

    fn client_wait(&self, wait: Duration) -> io::Result<(Client, bool)> {
        self.client_wait_with_cancel(wait, None)
    }

    fn client_wait_with_cancel(
        &self,
        wait: Duration,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<(Client, bool)> {
        let deadline = Instant::now() + wait;
        let mut joined = None;
        loop {
            let mut state = self.state();
            if cancel.is_some_and(|cancel| cancel.load(Ordering::SeqCst)) {
                if let Some(opening) = &state.opening {
                    opening.cancel.store(true, Ordering::SeqCst);
                }
                let old = match std::mem::replace(&mut state.status, ConnectionStatus::Down) {
                    ConnectionStatus::Connected(link) => Some(link),
                    ConnectionStatus::Connecting(_) | ConnectionStatus::Down => None,
                };
                let error = LinkError::cancelled();
                state.last_error = Some(error.clone());
                self.shared.changed.notify_all();
                drop(state);
                if let Some(old) = old {
                    retire(old);
                }
                return Err(error.error());
            }
            if let Some(old) = take_closed(&mut state) {
                if !state.managed && state.opening.is_none() {
                    joined = Some(self.start_opening(&mut state));
                }
                drop(state);
                retire(old);
                continue;
            }
            match &state.status {
                ConnectionStatus::Connected(link) => {
                    let client = link.client.clone();
                    drop(state);
                    return Ok((client, joined.is_some()));
                }
                ConnectionStatus::Connecting(attempt) => joined = Some(*attempt),
                ConnectionStatus::Down => {
                    if state.managed || (joined.is_some() && state.opening.is_none()) {
                        let error = state.last_error.as_ref().map_or_else(
                            || io::Error::from(io::ErrorKind::NotConnected),
                            LinkError::error,
                        );
                        drop(state);
                        return Err(error);
                    }
                    joined = Some(self.start_opening(&mut state));
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(opening) = &state.opening {
                    opening.cancel.store(true, Ordering::SeqCst);
                }
                if matches!(state.status, ConnectionStatus::Connecting(_)) {
                    state.status = ConnectionStatus::Down;
                }
                let error = LinkError::timed_out();
                state.last_error = Some(error.clone());
                self.shared.changed.notify_all();
                drop(state);
                return Err(error.error());
            }
            let sleep = if cancel.is_some() {
                left.min(Duration::from_millis(20))
            } else {
                left
            };
            let waited = self.shared.changed.wait_timeout(state, sleep);
            let (state, _) = waited.unwrap_or_else(|e| e.into_inner());
            drop(state);
        }
    }

    /// The client of the connection while there is one; never makes one, so no login starts.
    pub fn connected(&self) -> Option<Client> {
        self.pin_connected().map(|(client, _)| client)
    }

    /// Snapshot both pieces under one lock, without opening or retrying a link.
    pub fn pin_connected(&self) -> Option<(Client, u64)> {
        let state = self.state();
        match &state.status {
            ConnectionStatus::Connected(link) if !link.client.is_closed() => {
                Some((link.client.clone(), state.generation))
            }
            _ => None,
        }
    }

    pub(crate) fn pin_current(&self, client: &Client, generation: u64) -> bool {
        let state = self.state();
        state.generation == generation
            && matches!(&state.status,
            ConnectionStatus::Connected(link)
                if !link.client.is_closed() && link.client.connection_id() == client.connection_id())
    }

    /// The connected client now. When it is down, starts the one opener and answers
    /// `WouldBlock` instead of waiting; for the UI thread.
    pub fn try_client(&self) -> io::Result<(Client, bool)> {
        let mut state = self.state();
        let old = take_closed(&mut state);
        if let ConnectionStatus::Connected(link) = &state.status {
            let client = link.client.clone();
            drop(state);
            if let Some(old) = old {
                retire(old);
            }
            return Ok((client, false));
        }
        let managed = state.managed;
        if !managed {
            self.start_opening(&mut state);
        }
        let error = if managed {
            state.last_error.as_ref().map_or_else(
                || io::Error::from(io::ErrorKind::NotConnected),
                LinkError::error,
            )
        } else {
            io::Error::new(io::ErrorKind::WouldBlock, t!("connecting…"))
        };
        drop(state);
        if let Some(old) = old {
            retire(old);
        }
        Err(error)
    }

    /// Runs repeatable `op` on the connection. When an older connection turns out to have ended,
    /// `op` is tried once more on a new one; a new connection that fails is not tried again. If a
    /// new connection cannot be made, the first request still has an unknown outcome. The
    /// connection is not held while `op` runs, so requests of several threads share it.
    pub fn with<T>(&self, op: impl Fn(&Client) -> io::Result<T>) -> io::Result<T> {
        let (client, fresh) = self.client()?;
        match op(&client) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionAborted && !fresh => {
                let Ok((client, _)) = self.client() else {
                    return Err(error);
                };
                op(&client)
            }
            other => other,
        }
    }

    /// [`HostLink::with`] without waiting for a connection; for the UI thread.
    pub fn try_with<T>(&self, op: impl Fn(&Client) -> io::Result<T>) -> io::Result<T> {
        let (client, fresh) = self.try_client()?;
        match op(&client) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted && !fresh => {
                let (client, _) = self.try_client()?;
                op(&client)
            }
            other => other,
        }
    }

    /// Runs `op` once. A connection already known to have ended is replaced before it runs; an
    /// end reported by `op` is not retried because the request may have reached the server.
    pub fn with_once<T>(&self, op: impl Fn(&Client) -> io::Result<T>) -> io::Result<T> {
        let (client, _) = self.client()?;
        op(&client)
    }

    /// [`HostLink::with_once`] without waiting for a connection; for the UI thread.
    pub fn try_with_once<T>(&self, op: impl Fn(&Client) -> io::Result<T>) -> io::Result<T> {
        let (client, _) = self.try_client()?;
        op(&client)
    }
}

impl Drop for HostLink {
    fn drop(&mut self) {
        let mut state = self.state();
        if let Some(opening) = &state.opening {
            opening.cancel.store(true, Ordering::SeqCst);
        }
        let old = match std::mem::replace(&mut state.status, ConnectionStatus::Down) {
            ConnectionStatus::Connected(link) => Some(link),
            ConnectionStatus::Connecting(_) | ConnectionStatus::Down => None,
        };
        self.shared.changed.notify_all();
        drop(state);
        if let Some(old) = old {
            retire(old);
        }
    }
}

fn take_closed(state: &mut LinkState) -> Option<Link> {
    let closed = matches!(
        &state.status,
        ConnectionStatus::Connected(link) if link.client.is_closed()
    );
    if !closed {
        return None;
    }
    let ConnectionStatus::Connected(link) =
        std::mem::replace(&mut state.status, ConnectionStatus::Down)
    else {
        unreachable!("checked above")
    };
    state.last_error = Some(LinkError::connection_ended());
    Some(link)
}

fn finish_opening(shared: Arc<SharedLink>, attempt: u64, cancel: Arc<AtomicBool>) {
    let mut opened = Some((shared.open)(Arc::clone(&cancel)));
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.opening.as_ref().map(|opening| opening.attempt) == Some(attempt) {
        state.opening = None;
    }
    if matches!(state.status, ConnectionStatus::Connecting(current) if current == attempt) {
        if cancel.load(Ordering::SeqCst) {
            state.status = ConnectionStatus::Down;
            state.last_error.get_or_insert_with(|| LinkError {
                kind: io::ErrorKind::Interrupted,
                message: crate::ssh::SshError::Cancelled.to_string(),
                protocol: None,
                ssh: None,
            });
        } else {
            match opened.take().expect("one opener result") {
                Ok(link) => {
                    state.status = ConnectionStatus::Connected(link);
                    state.last_error = None;
                    state.generation = state.generation.saturating_add(1);
                }
                Err(error) => {
                    state.status = ConnectionStatus::Down;
                    state.last_error = Some(LinkError::of(&error));
                }
            }
        }
    }
    shared.changed.notify_all();
    drop(state);
    if let Some(Ok(link)) = opened {
        retire(link);
    }
}

/// Ends an obsolete ssh outside the state lock and outside a UI caller.
fn retire(link: Link) {
    if link.child.is_some() {
        std::thread::spawn(move || drop(link));
    }
}

/// How long the UI waits for a file of this machine to be read or written.
const FILE_WAIT: Duration = Duration::from_secs(10);
/// The same while an earlier one still has no answer.
const FILE_WAIT_AGAIN: Duration = Duration::from_secs(1);

/// The files of this machine by their full paths, through its server, for the editor: each is
/// waited for, but not longer than [`FILE_WAIT`].
pub struct HereFiles {
    link: Arc<HostLink>,
    /// Requests without an answer yet.
    running: Arc<AtomicUsize>,
    wait: Duration,
}

impl HereFiles {
    pub fn new(link: Arc<HostLink>) -> HereFiles {
        HereFiles {
            link,
            running: Arc::default(),
            wait: FILE_WAIT,
        }
    }

    /// `op` on the server; `NotConnected` when there is none, `TimedOut` when it takes too long
    /// (it may still be done then).
    fn run<T: Send + 'static>(
        &self,
        op: impl Fn(&Client) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let wait = match self.running.fetch_add(1, Ordering::SeqCst) {
            0 => self.wait,
            _ => self.wait.min(FILE_WAIT_AGAIN),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let (link, running) = (Arc::clone(&self.link), Arc::clone(&self.running));
        std::thread::spawn(move || {
            let done = match link.client() {
                Ok((client, fresh)) => match op(&client) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionAborted && !fresh => {
                        link.client().and_then(|(client, _)| op(&client))
                    }
                    other => other,
                },
                Err(e) => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    t!("no robotou server on this machine: {e}", e),
                )),
            };
            running.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(done);
        });
        rx.recv_timeout(wait).unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                t!(
                    "no answer from the robotou server in {seconds} s",
                    seconds = wait.as_secs()
                ),
            ))
        })
    }
}

/// `path` in full, since the server is in another folder, as the text it is sent as.
fn full_path(path: &Path) -> io::Result<String> {
    let path = std::path::absolute(path)?;
    path.to_str().map(String::from).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            t!("its name is not valid Unicode"),
        )
    })
}

impl TextFiles for HereFiles {
    fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let path = full_path(path)?;
        self.run(move |c| c.fs_read(&path, limit).map(|(data, _)| data))
    }

    fn write(
        &self,
        path: &Path,
        base: WriteBase,
        data: Vec<u8>,
    ) -> io::Result<Result<FileVersion, String>> {
        let path = full_path(path)?;
        self.run(move |c| c.fs_write_in_place(&path, base, &data))
    }

    fn make_folders(&self, path: &Path) -> io::Result<()> {
        let path = full_path(path)?;
        self.run(move |c| {
            robotou_server::files::make_folders(Path::new(&path), &|path| {
                c.fs_mkdir(&path.to_string_lossy())
            })
        })
    }
}

/// The files of one root folder on a host, through its server.
pub struct ServerFiles {
    link: Arc<HostLink>,
    /// The root as the host names it (`/home/me/p`, or `C:/p` on Windows).
    root: String,
    platform: EndpointPlatform,
}

impl ServerFiles {
    /// The files of `root` (as SFTP names it: `/C:/p` on Windows) through `link`.
    pub fn new(link: HostLink, root: &str) -> ServerFiles {
        ServerFiles::on(Arc::new(link), root)
    }

    /// The files of `root` through `link`, shared with whatever else uses the host's server.
    pub fn on(link: Arc<HostLink>, root: &str) -> ServerFiles {
        let platform = if is_drive_path(root) || is_native_drive_path(root) {
            EndpointPlatform::Windows
        } else {
            EndpointPlatform::Unix
        };
        ServerFiles {
            link,
            root: host_root(root),
            platform,
        }
    }

    /// The files of `root` on this machine, through its server on `link`.
    pub fn here(link: Arc<HostLink>, root: &std::path::Path) -> ServerFiles {
        ServerFiles::on(link, plain_drive_path(&root.to_string_lossy()))
    }

    /// The files of `root` on `destination` through the server at `server` there, connected
    /// now, so a host whose robotou cannot serve them is known at once.
    pub fn connect(
        ssh: OpenSsh,
        destination: &str,
        server: &str,
        root: &str,
    ) -> io::Result<ServerFiles> {
        let windows = is_drive_path(root);
        let files = ServerFiles::new(HostLink::over_ssh(ssh, destination, server, windows), root);
        files.link.client()?;
        Ok(files)
    }

    /// The host path of a workspace path.
    fn path(&self, rel: &RelPath) -> String {
        if rel.is_root() {
            self.root.clone()
        } else {
            format!("{}/{}", self.root.trim_end_matches('/'), rel.as_str())
        }
    }
}

/// `\\?\C:\p`, as Windows gives a folder's full name, as `C:\p`: in the former `/` is no separator,
/// and `cmd` does not start there but in the Windows folder.
pub fn plain_drive_path(path: &str) -> &str {
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => path,
    }
}

/// `/C:/p` (SFTP's name for a Windows path): a drive letter after the slash.
pub fn is_drive_path(root: &str) -> bool {
    let b = root.as_bytes();
    b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':'
}

fn is_native_drive_path(root: &str) -> bool {
    let b = root.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

/// The root as the host's server takes it: `/C:/p` becomes `C:/p`.
pub fn host_root(root: &str) -> String {
    if is_drive_path(root) {
        root[1..].to_string()
    } else {
        root.to_string()
    }
}

fn entries(list: Vec<robotou_server::proto::FileEntry>) -> Vec<DirEntry> {
    list.into_iter()
        .map(|e| DirEntry {
            name: e.name,
            is_dir: e.is_dir,
        })
        .collect()
}

fn scoped_metadata(metadata: WireScopedMetadata) -> ScopedMetadata {
    ScopedMetadata {
        kind: match metadata.kind {
            ScopedFileKind::File => ScopedEntryKind::File,
            ScopedFileKind::Directory => ScopedEntryKind::Directory,
            ScopedFileKind::Link => ScopedEntryKind::Link,
            ScopedFileKind::Other => ScopedEntryKind::Other,
        },
        size: metadata.size,
        mtime: metadata.mtime,
        actual_name: metadata.actual_name,
    }
}

fn scoped_listing(list: robotou_server::proto::ScopedListReply) -> ScopedListing {
    let items = list
        .items
        .into_iter()
        .map(|item| match item {
            WireScopedListItem::Entry { name, metadata } => ScopedListItem::Entry {
                name,
                metadata: scoped_metadata(metadata),
            },
            WireScopedListItem::Error {
                name,
                code,
                message,
            } => ScopedListItem::Issue {
                name,
                kind: match code {
                    ScopedIssueCode::InvalidName => ScopedIssueKind::InvalidName,
                    ScopedIssueCode::PermissionDenied => ScopedIssueKind::PermissionDenied,
                    ScopedIssueCode::Io => ScopedIssueKind::Io,
                    ScopedIssueCode::Excluded => ScopedIssueKind::Excluded,
                    ScopedIssueCode::LimitExceeded => ScopedIssueKind::LimitExceeded,
                },
                message,
            },
        })
        .collect();
    ScopedListing {
        items,
        complete: list.complete,
    }
}

fn wire_base(base: Base) -> WriteBase {
    match base {
        Base::New => WriteBase::New,
        Base::Any => WriteBase::Any,
        Base::Version(version) => WriteBase::Version(FileVersion {
            size: version.size,
            mtime: version.mtime,
            hash: version.hash,
        }),
    }
}

fn version(version: FileVersion) -> Version {
    Version {
        size: version.size,
        mtime: version.mtime,
        hash: version.hash,
    }
}

impl FileSystemBackend for ServerFiles {
    fn list_dir(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        self.link
            .with(|c| c.fs_list(&self.root, dir.as_str(), false))
            .map(entries)
    }

    fn list_dir_all(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        self.link
            .with(|c| c.fs_list(&self.root, dir.as_str(), true))
            .map(entries)
    }

    fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>> {
        self.link.with(|c| c.fs_walk(&self.root, cap))
    }

    fn read_file(&self, path: &RelPath, limit: u64) -> io::Result<Vec<u8>> {
        self.fetch(path, limit).map(|fetched| fetched.data)
    }

    fn watch(&self) -> io::Result<Option<robotou_core::watch::Watch<RelPath>>> {
        match self.link.with(|c| c.fs_watch(&self.root)) {
            Ok(watch) => Ok(Some(watch.map(|path| RelPath::parse(&path).ok()))),
            // A server from before M8-3b: the tree is refreshed by hand.
            Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write_file(&self, path: &RelPath, data: &[u8], overwrite: bool) -> io::Result<()> {
        let base = if overwrite { Base::Any } else { Base::New };
        match self.store(path, data, base) {
            Ok(_) => Ok(()),
            Err(StoreError::Conflict(_)) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                t!("{path} already exists on the host", path = path.as_str()),
            )),
            Err(StoreError::Failed(err)) => Err(err),
        }
    }

    fn create_dir(&self, path: &RelPath) -> io::Result<()> {
        let target = self.path(path);
        self.link.with_once(|c| c.fs_mkdir(&target))
    }

    fn rename(&self, from: &RelPath, to: &RelPath) -> io::Result<()> {
        let (source, target) = (self.path(from), self.path(to));
        self.link.with_once(|c| c.fs_rename(&source, &target))
    }

    fn remove(&self, path: &RelPath) -> io::Result<()> {
        // Asked again after a lost answer, it may be gone already.
        let asked = std::cell::Cell::new(0);
        let removed = self.link.with(|c| {
            asked.set(asked.get() + 1);
            c.fs_remove(&self.root, path.as_str())
        });
        match removed {
            Err(e) if e.kind() == io::ErrorKind::NotFound && asked.get() > 1 => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => Err(io::Error::new(
                e.kind(),
                t!("the robotou server is too old to delete files; on a host, remote server install upgrades it"),
            )),
            other => other,
        }
    }
}

/// For a server that cannot say where links lead: refuses `path` when it or a folder above it is
/// one, as `is_link` tells.
fn no_links(path: &RelPath, is_link: impl Fn(&RelPath) -> io::Result<bool>) -> io::Result<()> {
    let text = path.as_str();
    let ends = text.match_indices('/').map(|(at, _)| at);
    for end in ends.chain([text.len()]).filter(|end| *end > 0) {
        let part = RelPath::parse(&text[..end]).map_err(io::Error::other)?;
        if is_link(&part)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{text}: {part} is a symbolic link on the host, and the robotou server there \
                     is too old to say where it leads: remote server install upgrades it"
                ),
            ));
        }
    }
    Ok(())
}

impl RemoteFiles for ServerFiles {
    fn list_dir_now(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        self.link
            .try_with(|c| c.fs_list(&self.root, dir.as_str(), false))
            .map(entries)
    }

    fn fetch(&self, path: &RelPath, limit: u64) -> io::Result<Fetched> {
        let target = self.path(path);
        let (data, mtime) = self.link.with(|c| c.fs_read(&target, limit))?;
        Ok(Fetched {
            version: Version::of(&data, mtime),
            data,
        })
    }

    fn store(&self, path: &RelPath, data: &[u8], base: Base) -> Result<Version, StoreError> {
        let target = self.path(path);
        let base = match base {
            Base::New => WriteBase::New,
            Base::Any => WriteBase::Any,
            Base::Version(v) => WriteBase::Version(FileVersion {
                size: v.size,
                mtime: v.mtime,
                hash: v.hash,
            }),
        };
        // A lost answer leaves the write's outcome unknown, so do not hide it with a retry.
        match self.link.with_once(|c| c.fs_write(&target, base, data)) {
            Ok(Ok(v)) => Ok(Version {
                size: v.size,
                mtime: v.mtime,
                hash: v.hash,
            }),
            Ok(Err(why)) => Err(StoreError::Conflict(why)),
            Err(e) => Err(StoreError::Failed(e)),
        }
    }

    fn check_inside(&self, path: &RelPath, writing: bool) -> io::Result<()> {
        match self
            .link
            .with(|c| c.fs_inside(&self.root, path.as_str(), writing))
        {
            // An older server.
            Err(e) if e.kind() == io::ErrorKind::Unsupported => no_links(path, |rel| {
                let at = self.path(rel);
                let stat = self.link.with(|c| c.fs_stat(&at))?;
                Ok(stat.is_some_and(|s| s.is_symlink))
            }),
            other => other,
        }
    }

    fn scoped_capabilities(&self) -> Result<ScopedCapabilities, ScopedError> {
        let fallback = self.platform;
        let platform = self
            .link
            .with(|client| {
                if !client.supports_scoped_files() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the host does not advertise scoped files",
                    ));
                }
                Ok(
                    match client.welcome().info.as_ref().map(|info| info.os.as_str()) {
                        Some(os) if os.eq_ignore_ascii_case("windows") => EndpointPlatform::Windows,
                        Some(_) => EndpointPlatform::Unix,
                        None => fallback,
                    },
                )
            })
            .map_err(|error| ScopedError::from_io(error, false))?;
        Ok(ScopedCapabilities {
            platform,
            available: true,
        })
    }

    fn scoped_list(&self, dir: &ScopedPath, cap: usize) -> Result<ScopedListing, ScopedError> {
        let dir = wire_path(dir);
        self.link
            .with(|client| client.scoped_list(&self.root, &dir, cap))
            .map(scoped_listing)
            .map_err(|error| ScopedError::from_io(error, false))
    }

    fn scoped_stat(&self, path: &ScopedPath) -> Result<Option<ScopedMetadata>, ScopedError> {
        let path = wire_path(path);
        self.link
            .with(|client| client.scoped_stat(&self.root, &path))
            .map(|metadata| metadata.map(scoped_metadata))
            .map_err(|error| ScopedError::from_io(error, false))
    }

    fn scoped_block(
        &self,
        path: &ScopedPath,
        offset: u64,
    ) -> Result<Option<(Vec<u8>, robotou_server::proto::BlockStamp)>, ScopedError> {
        let path = wire_path(path);
        self.link
            .with(|client| {
                if !client.can(robotou_server::proto::CAN_SCOPED_BLOCK) {
                    return Ok(None);
                }
                client.scoped_block(&self.root, &path, offset).map(Some)
            })
            .map_err(|e| ScopedError::from_io(e, false))
    }

    fn scoped_image(
        &self,
        path: &ScopedPath,
        view: robotou_server::pixels::View,
        previous: Option<&robotou_server::pixels::Previous>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<(robotou_server::pixels::Frame, Version)>, ScopedError> {
        let path = wire_path(path);
        self.link
            .with(|client| {
                if !client.can(robotou_server::pixels::CAP) {
                    return Ok(None);
                }
                client
                    .scoped_image_after(&self.root, &path, view, previous, cancel)
                    .map(|(frame, v)| Some((frame, version(v))))
            })
            .map_err(|err| ScopedError::from_io(err, false))
    }

    fn scoped_fetch(&self, path: &ScopedPath, limit: u64) -> Result<Fetched, ScopedError> {
        let path = wire_path(path);
        self.link
            .with(|client| client.scoped_read(&self.root, &path, limit))
            .map(|(data, wire_version)| Fetched {
                data,
                version: version(wire_version),
            })
            .map_err(|error| ScopedError::from_io(error, false))
    }

    fn scoped_create_dir(&self, path: &ScopedPath) -> Result<ScopedMkdir, ScopedError> {
        let path = wire_path(path);
        self.link
            .with_once(|client| client.scoped_mkdir(&self.root, &path))
            .map(|reply| ScopedMkdir {
                created: reply.created,
            })
            .map_err(|error| ScopedError::from_io(error, false))
    }

    fn scoped_store(
        &self,
        path: &ScopedPath,
        data: &[u8],
        base: Base,
    ) -> Result<Version, ScopedError> {
        let path = wire_path(path);
        // A lost acknowledgement may mean the checked commit happened. Never reconnect and replay.
        match self
            .link
            .with_once(|client| client.scoped_write(&self.root, &path, wire_base(base), data))
        {
            Ok(Ok(wire_version)) => Ok(version(wire_version)),
            Ok(Err(message)) => Err(ScopedError::Conflict(message)),
            Err(error) => Err(ScopedError::from_io(error, true)),
        }
    }

    fn search(&self, dir: &RelPath, pattern: &str, max: usize) -> Option<io::Result<String>> {
        Some(
            self.link
                .with(|c| c.fs_search(&self.root, dir.as_str(), pattern, max)),
        )
    }

    fn host_link(&self) -> Option<Arc<HostLink>> {
        Some(Arc::clone(&self.link))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    struct OneWrite(bool);

    fn scripted_client(
        can: &[&str],
        script: impl FnOnce(std::io::PipeReader, std::io::PipeWriter) + Send + 'static,
    ) -> Client {
        let (client_read, mut server_write) = std::io::pipe().unwrap();
        let (mut server_read, client_write) = std::io::pipe().unwrap();
        let can = can.iter().map(|item| (*item).to_owned()).collect();
        std::thread::spawn(move || {
            let hello = robotou_server::proto::read_frame(&mut server_read)
                .unwrap()
                .unwrap();
            assert_eq!(hello.kind, robotou_server::proto::Kind::Hello);
            let welcome = robotou_server::proto::Welcome {
                commit: None,
                version: robotou_server::proto::VERSION,
                server: String::new(),
                error: None,
                info: None,
                can,
            };
            robotou_server::proto::write_frame(
                &mut server_write,
                &robotou_server::proto::Frame::json(robotou_server::proto::Kind::Welcome, &welcome),
            )
            .unwrap();
            script(server_read, server_write);
        });
        Client::over(client_read, client_write).unwrap()
    }

    fn next_request(input: &mut impl std::io::Read) -> robotou_server::proto::Request {
        loop {
            let frame = robotou_server::proto::read_frame(input)
                .unwrap()
                .expect("client request");
            if frame.kind == robotou_server::proto::Kind::Request {
                return frame.parse().unwrap();
            }
        }
    }

    fn reply(output: &mut impl std::io::Write, reply: &robotou_server::proto::Reply) {
        robotou_server::proto::write_frame(
            output,
            &robotou_server::proto::Frame::json(robotou_server::proto::Kind::Reply, reply),
        )
        .unwrap();
    }

    impl std::io::Write for OneWrite {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "gone"))
            } else {
                Ok(bytes.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn scoped_path(names: &[&str], platform: EndpointPlatform) -> ScopedPath {
        ScopedPath::from_names(names, platform, ScopedPath::DEFAULT_MAX_BYTES).unwrap()
    }

    #[test]
    fn scoped_adapter_maps_windows_root_relative_path_and_metadata() {
        let (seen, request) = std::sync::mpsc::channel();
        let client = scripted_client(
            &[robotou_server::proto::CAN_SCOPED_FILES],
            move |mut input, mut output| {
                let asked = next_request(&mut input);
                seen.send(asked.clone()).unwrap();
                reply(
                    &mut output,
                    &robotou_server::proto::Reply::ok(
                        asked.id,
                        robotou_server::proto::ScopedMetadata {
                            kind: robotou_server::proto::ScopedFileKind::File,
                            size: 12,
                            mtime: Some(34),
                            actual_name: None,
                        },
                    ),
                );
            },
        );
        let files = ServerFiles::new(
            HostLink::new(move || Ok(Link::client(client.clone()))),
            "/C:/Work/Tree",
        );
        let path = scoped_path(&["Docs", "a.md"], EndpointPlatform::Windows);
        let capabilities = files.scoped_capabilities().unwrap();

        let metadata = files.scoped_stat(&path).unwrap().unwrap();

        assert_eq!(capabilities.platform, EndpointPlatform::Windows);
        assert_eq!(
            metadata,
            ScopedMetadata {
                kind: ScopedEntryKind::File,
                size: 12,
                mtime: Some(34),
                actual_name: None,
            }
        );
        let asked = request.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            asked.op,
            robotou_server::proto::Op::ScopedStat {
                root: "C:/Work/Tree".into(),
                path: "Docs/a.md".into(),
            }
        );
    }

    #[test]
    fn scoped_fetch_maps_the_version_of_the_returned_bytes() {
        let client = scripted_client(
            &[robotou_server::proto::CAN_SCOPED_FILES],
            move |mut input, mut output| {
                let asked = next_request(&mut input);
                let version = FileVersion {
                    size: 3,
                    mtime: Some(9),
                    hash: robotou_server::proto::fnv1a(b"new"),
                };
                reply(
                    &mut output,
                    &robotou_server::proto::Reply::ok(
                        asked.id,
                        robotou_server::proto::ScopedReadOpened {
                            channel: 7,
                            version,
                        },
                    ),
                );
                robotou_server::proto::write_frame(
                    &mut output,
                    &robotou_server::proto::Frame::data(7, b"new"),
                )
                .unwrap();
                robotou_server::proto::write_frame(
                    &mut output,
                    &robotou_server::proto::Frame::close(
                        7,
                        &robotou_server::proto::Closed {
                            code: Some(0),
                            ..Default::default()
                        },
                    ),
                )
                .unwrap();
                // Keep the wire alive until the client consumed the data and returned credit;
                // otherwise dropping this synthetic server can race its queued Close frame.
                loop {
                    let frame = robotou_server::proto::read_frame(&mut input)
                        .unwrap()
                        .unwrap();
                    if frame.kind == robotou_server::proto::Kind::Credit {
                        break;
                    }
                }
            },
        );
        let files = ServerFiles::new(
            HostLink::new(move || Ok(Link::client(client.clone()))),
            "/project",
        );

        let fetched = files
            .scoped_fetch(&scoped_path(&["note.txt"], EndpointPlatform::Unix), 10)
            .unwrap();

        assert_eq!(fetched.data, b"new");
        assert_eq!(fetched.version, Version::of(b"new", Some(9)));
    }

    #[test]
    fn missing_scoped_capability_has_upgrade_guidance() {
        let client = scripted_client(&[], move |mut input, _| {
            let goodbye = next_request(&mut input);
            assert_eq!(goodbye.op, robotou_server::proto::Op::Bye);
        });
        let files = ServerFiles::new(
            HostLink::new(move || Ok(Link::client(client.clone()))),
            "/project",
        );

        let error = files
            .scoped_stat(&scoped_path(&["a"], EndpointPlatform::Unix))
            .unwrap_err();

        assert!(matches!(error, ScopedError::HostTooOld(_)));
        assert!(error
            .to_string()
            .contains("remote server install upgrades it"));
    }

    #[test]
    fn scoped_write_conflict_is_typed_and_not_a_connection_failure() {
        let client = scripted_client(
            &[robotou_server::proto::CAN_SCOPED_FILES],
            move |mut input, mut output| {
                let asked = next_request(&mut input);
                reply(
                    &mut output,
                    &robotou_server::proto::Reply::ok(
                        asked.id,
                        serde_json::json!({ "channel": 11 }),
                    ),
                );
                loop {
                    let frame = robotou_server::proto::read_frame(&mut input)
                        .unwrap()
                        .unwrap();
                    if frame.kind == robotou_server::proto::Kind::Close {
                        break;
                    }
                }
                robotou_server::proto::write_frame(
                    &mut output,
                    &robotou_server::proto::Frame::close(
                        11,
                        &robotou_server::proto::Closed {
                            result: Some(serde_json::json!({ "conflict": "destination changed" })),
                            ..Default::default()
                        },
                    ),
                )
                .unwrap();
            },
        );
        let files = ServerFiles::new(
            HostLink::new(move || Ok(Link::client(client.clone()))),
            "/project",
        );

        let error = files
            .scoped_store(
                &scoped_path(&["a"], EndpointPlatform::Unix),
                b"new",
                Base::New,
            )
            .unwrap_err();

        assert!(
            matches!(error, ScopedError::Conflict(ref message) if message == "destination changed")
        );
    }

    #[test]
    fn scoped_write_connection_loss_is_unknown_and_is_not_retried() {
        let client = scripted_client(
            &[robotou_server::proto::CAN_SCOPED_FILES],
            move |mut input, mut output| {
                let asked = next_request(&mut input);
                reply(
                    &mut output,
                    &robotou_server::proto::Reply::ok(
                        asked.id,
                        serde_json::json!({ "channel": 13 }),
                    ),
                );
                loop {
                    let frame = robotou_server::proto::read_frame(&mut input)
                        .unwrap()
                        .unwrap();
                    if frame.kind == robotou_server::proto::Kind::Close {
                        return;
                    }
                }
            },
        );
        let opens = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&opens);
        let files = ServerFiles::new(
            HostLink::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(Link::client(client.clone()))
            }),
            "/project",
        );

        let error = files
            .scoped_store(
                &scoped_path(&["a"], EndpointPlatform::Unix),
                b"new",
                Base::Any,
            )
            .unwrap_err();

        assert!(matches!(error, ScopedError::UnknownCommit(_)));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn scoped_read_connection_loss_is_typed_separately() {
        let client = scripted_client(
            &[robotou_server::proto::CAN_SCOPED_FILES],
            move |mut input, _| {
                let _ = next_request(&mut input);
            },
        );
        let files = ServerFiles::new(
            HostLink::new(move || Ok(Link::client(client.clone()))),
            "/project",
        );

        let error = files
            .scoped_stat(&scoped_path(&["a"], EndpointPlatform::Unix))
            .unwrap_err();

        assert!(matches!(error, ScopedError::ConnectionLost(_)));
    }

    #[test]
    fn an_operation_run_once_is_not_repeated_after_a_connection_breaks() {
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
        let client = Client::over(reader, OneWrite(false)).unwrap();
        let opened = client.clone();
        let link = HostLink::new(move || Ok(Link::client(opened.clone())));
        link.client().unwrap();
        let calls = std::cell::Cell::new(0);

        let result = link.with_once(|client| {
            calls.set(calls.get() + 1);
            client.info().map(drop)
        });

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(calls.get(), 1);
        drop(server);
    }

    #[test]
    fn a_failed_reconnect_keeps_the_lost_request_error() {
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
        let client = Client::over(reader, OneWrite(false)).unwrap();
        let first = Mutex::new(Some(client));
        let link = HostLink::new(move || {
            first
                .lock()
                .unwrap()
                .take()
                .map(Link::client)
                .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "cannot restart"))
        });
        link.client().unwrap();

        let result = link.with(|client| client.info().map(drop));

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        drop(server);
    }

    #[test]
    fn a_connection_managed_link_does_not_make_replacement_logins_for_requests() {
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
        let first = Client::over(reader, io::sink()).unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&opens);
        let first = Mutex::new(Some(first));
        let shared = HostLink::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            first
                .lock()
                .unwrap()
                .take()
                .map(Link::client)
                .ok_or_else(|| io::Error::other("another login"))
        });
        shared.client().unwrap();
        shared.managed_by_connection();
        drop(server);
        let start = Instant::now();
        while !shared.needs_reconnect() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(
            shared.client().err().expect("the link stays down").kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_store_is_not_retried_after_its_connection_breaks() {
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
        let client = Client::over(reader, OneWrite(false)).unwrap();
        let opened = client.clone();
        let opens = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&opens);
        let link = HostLink::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Link::client(opened.clone()))
        });
        let files = ServerFiles::new(link, "/project");
        files.link.client().unwrap();

        let result = files.store(&RelPath::parse("a.txt").unwrap(), b"new", Base::Any);

        assert!(matches!(result, Err(StoreError::Failed(_))));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        drop(server);
    }

    #[test]
    fn a_file_is_not_waited_for_without_end() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let link = HostLink::new(move || {
            let _ = held.lock().unwrap().recv();
            Err(io::Error::other("gone"))
        });
        let mut files = HereFiles::new(Arc::new(link));
        files.wait = Duration::from_millis(100);
        let read = |files: &HereFiles| files.read(Path::new("a"), 10).unwrap_err().kind();
        assert_eq!(read(&files), io::ErrorKind::TimedOut);
        // Once it answers that there is no server, that is said.
        drop(release);
        while files.running.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        files.wait = Duration::from_secs(10);
        assert_eq!(read(&files), io::ErrorKind::NotConnected);
    }

    #[test]
    fn a_full_windows_name_is_made_plain() {
        assert_eq!(plain_drive_path(r"\\?\C:\a b"), r"C:\a b");
        assert_eq!(plain_drive_path(r"\\?\UNC\host\s"), r"\\?\UNC\host\s");
        assert_eq!(plain_drive_path("/home/me"), "/home/me");
    }
    use robotou_server::Place;
    use std::time::Duration;

    /// A server on a place of its own; stopped when dropped.
    pub(crate) struct Server {
        place: Place,
    }

    impl Server {
        pub(crate) fn start(place: &Place) -> Server {
            let (ready, started) = std::sync::mpsc::channel();
            let at = place.clone();
            std::thread::spawn(move || {
                robotou_server::daemon::serve(&at, Duration::from_secs(600), move || {
                    let _ = ready.send(());
                })
            });
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            Server {
                place: place.clone(),
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            if let Ok(client) = Client::connect(&self.place) {
                let _ = client.stop();
            }
            let since = std::time::Instant::now();
            while robotou_server::daemon::holds(&self.place)
                && since.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn a_foreground_server_opener_inherits_permission_to_ask() {
        let (seen, permissions) = std::sync::mpsc::channel();
        let link = HostLink::new(move || {
            seen.send(crate::askpass::may_ask_now()).unwrap();
            Err(io::Error::other("not connected"))
        });

        crate::askpass::may_ask(|| assert!(link.client().is_err()));
        assert!(link.client().is_err());
        assert!(permissions.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(
            !permissions.recv_timeout(Duration::from_secs(1)).unwrap(),
            "a background reopen must not ask"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_skipped_key_does_not_turn_a_server_exit_into_unanswered_authentication() {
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
        std::fs::write(
            &program,
            r#"#!/usr/bin/env python3
import os, socket, sys
if '-V' in sys.argv:
    print('OpenSSH_9.9p1', file=sys.stderr)
    sys.exit(0)
port, token = os.environ['ROBOTOU_ASKPASS'].split(' ')
with socket.create_connection(('127.0.0.1', int(port))) as stream:
    stream.settimeout(2)
    question = r"Enter passphrase for key 'C:\Users\dev\.ssh\id_ed25519':"
    stream.sendall((token + '\n' + question + '\n').encode())
    assert stream.recv(1024) == b''
# Another key authenticated; only the host's server command failed.
sys.exit(1)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ssh = OpenSsh::new(crate::SshOptions {
            program,
            askpass: Some(Arc::new(crate::Askpass::new("unused-helper".into()))),
            ..Default::default()
        });
        let open = ssh_opener(ssh, "dev", r"C:\robotou.exe", true);
        let error = match open(Arc::new(AtomicBool::new(false))) {
            Ok(_) => panic!("the fake server unexpectedly answered"),
            Err(error) => error,
        };
        assert!(
            !error
                .to_string()
                .contains("ssh needs an answer from the user"),
            "the successful login was changed into {error}"
        );
    }

    #[test]
    fn a_waiting_worker_is_bounded_and_cancels_the_opener() {
        let (entered, started) = std::sync::mpsc::channel();
        let (cancelled, stopped) = std::sync::mpsc::channel();
        let link = HostLink::new_cancelable(move |cancel| {
            entered.send(()).unwrap();
            while !cancel.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            cancelled.send(()).unwrap();
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        });
        let since = Instant::now();
        let error = link
            .client_wait(Duration::from_millis(50))
            .err()
            .expect("the wait is bounded");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(since.elapsed() < Duration::from_secs(1));
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        stopped.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn waiters_wake_and_a_late_success_cannot_overwrite_the_handoff() {
        let late_run = tempfile::tempdir().unwrap();
        let late_place = Place::at(late_run.path().join("run"));
        let late_server = Server::start(&late_place);
        let late_client = Client::connect(&late_place).unwrap();
        let (entered, started) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        let held = Mutex::new(held);
        let shared = Arc::new(HostLink::new(move || {
            entered.send(()).unwrap();
            held.lock().unwrap().recv().unwrap();
            Ok(Link::client(late_client.clone()))
        }));
        let opening = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.client().unwrap().0)
        };
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        let (finished, done) = std::sync::mpsc::channel();
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let shared = Arc::clone(&shared);
                let finished = finished.clone();
                std::thread::spawn(move || {
                    finished
                        .send(shared.client().unwrap().0.list().is_ok())
                        .unwrap()
                })
            })
            .collect();
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let _server = Server::start(&place);
        let fresh = HostLink::new(move || Client::connect(&place).map(Link::client));
        fresh.client().unwrap();
        assert!(shared.take_connection_from(&fresh));
        for _ in 0..8 {
            assert!(done.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        release.send(()).unwrap();
        let used = opening.join().unwrap();
        for waiter in waiters {
            waiter.join().unwrap();
        }
        drop(late_server);
        assert!(
            !used.is_closed(),
            "the original caller must use the handoff, not its obsolete success"
        );
        assert!(shared.client().unwrap().0.list().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_pending_fetch_finishes_when_the_new_link_arrives() {
        use std::os::unix::fs::PermissionsExt;
        let login = tempfile::tempdir().unwrap();
        let program = login.path().join("fake-ssh");
        let ready = login.path().join("ready");
        let release = login.path().join("release");
        std::fs::write(
            &program,
            format!(
            "#!/bin/sh\nprintf ready > '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\nexit 255\n",
            ready.display(), release.display()
        ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let shared = Arc::new(HostLink::over_ssh(
            OpenSsh::new(crate::SshOptions {
                program,
                ..Default::default()
            }),
            "unused-host",
            "/ignored-server",
            false,
        ));
        let run = tempfile::tempdir().unwrap();
        std::fs::write(run.path().join("note.txt"), b"kept text\n").unwrap();
        let files = Arc::new(ServerFiles::on(
            Arc::clone(&shared),
            run.path().to_str().unwrap(),
        ));
        let path = RelPath::parse("note.txt").unwrap();
        let (completed, result) = std::sync::mpsc::channel();
        let worker = {
            let files = Arc::clone(&files);
            let path = path.clone();
            std::thread::spawn(move || {
                completed
                    .send(files.fetch(&path, 100).map(|f| f.data))
                    .unwrap()
            })
        };
        let since = Instant::now();
        while !ready.exists() {
            assert!(since.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        let place = Place::at(run.path().join("run"));
        let _server = Server::start(&place);
        let fresh = HostLink::new(move || Client::connect(&place).map(Link::client));
        fresh.client().unwrap();
        assert!(shared.take_connection_from(&fresh));
        // New calls already use the replacement, so it is not the file or server that is stuck.
        assert_eq!(files.fetch(&path, 100).unwrap().data, b"kept text\n");
        let before_release = result.recv_timeout(Duration::from_secs(1));
        std::fs::write(release, "").unwrap();
        worker.join().unwrap();
        if before_release.is_err() {
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap(),
                b"kept text\n"
            );
        }
        assert!(
            before_release.is_ok(),
            "the pending fetch is stuck in the obsolete SSH opener after handoff"
        );
    }

    #[test]
    fn replacing_a_link_does_not_wait_for_an_opening_connection() {
        let (entered, started) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        let held = Mutex::new(held);
        let shared = Arc::new(HostLink::new(move || {
            entered.send(()).unwrap();
            held.lock().unwrap().recv().unwrap();
            Err(io::Error::other("the old login failed"))
        }));
        let opening = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.client().is_ok())
        };
        started.recv_timeout(Duration::from_secs(10)).unwrap();

        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let _server = Server::start(&place);
        let fresh = HostLink::new(move || Client::connect(&place).map(Link::client));
        fresh.client().unwrap();
        let (finished, done) = std::sync::mpsc::channel();
        let transfer = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let moved = shared.take_connection_from(&fresh);
                finished.send(moved).unwrap();
            })
        };
        let moved = done.recv_timeout(Duration::from_secs(1));
        let works = moved
            .as_ref()
            .is_ok_and(|moved| *moved && shared.client().unwrap().0.list().is_ok());
        release.send(()).unwrap();
        assert!(
            opening.join().unwrap(),
            "the waiting caller did not use the new link"
        );
        transfer.join().unwrap();
        assert!(moved.is_ok(), "handoff waited for the old login");
        assert!(works, "the new link was not ready after the handoff");
    }

    #[test]
    fn a_shared_link_keeps_a_live_connection_and_takes_over_one_after_it_closes() {
        let old_run = tempfile::tempdir().unwrap();
        let old_place = Place::at(old_run.path().join("run"));
        let old_server = Server::start(&old_place);
        let old_opens = Arc::new(AtomicUsize::new(0));
        let shared = HostLink::new({
            let place = old_place.clone();
            let opens = Arc::clone(&old_opens);
            move || {
                if opens.fetch_add(1, Ordering::SeqCst) > 0 {
                    return Err(io::Error::other("the old login was used again"));
                }
                Client::connect(&place).map(Link::client)
            }
        });
        let (old_client, _) = shared.client().unwrap();
        assert_eq!(shared.generation(), 1);

        let fresh_run = tempfile::tempdir().unwrap();
        let fresh_place = Place::at(fresh_run.path().join("run"));
        let fresh_server = Server::start(&fresh_place);
        let fresh = HostLink::new({
            let place = fresh_place.clone();
            move || Client::connect(&place).map(Link::client)
        });
        let (fresh_client, _) = fresh.client().unwrap();

        shared.take_connection_from(&fresh);
        drop(fresh_server);
        let wait_closed = |client: &Client| {
            let start = Instant::now();
            while !client.is_closed() {
                assert!(start.elapsed() < Duration::from_secs(10), "still connected");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_closed(&fresh_client);
        assert!(!shared.client().unwrap().1, "the live link was replaced");
        assert_eq!(shared.generation(), 1);
        assert_eq!(old_opens.load(Ordering::SeqCst), 1);

        drop(old_server);
        wait_closed(&old_client);
        let _replacement = Server::start(&fresh_place);
        let next = HostLink::new({
            let place = fresh_place.clone();
            move || Client::connect(&place).map(Link::client)
        });
        next.client().unwrap();
        shared.take_connection_from(&next);
        assert!(!shared.client().unwrap().1, "the old login was used");
        assert_eq!(shared.generation(), 2);
        assert_eq!(old_opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_watch_through_the_server_names_paths_in_the_workspace_and_ends_with_it() {
        use robotou_core::watch::Changed;
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let server = Server::start(&place);
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let link = {
            let place = place.clone();
            HostLink::new(move || Client::connect(&place).map(Link::client))
        };
        let files = ServerFiles::new(link, &root.to_string_lossy());
        let watch = files.watch().unwrap().expect("the server watches");
        std::fs::write(root.join("src").join("new.rs"), "").unwrap();
        let wanted = RelPath::parse("src/new.rs").unwrap();
        let start = std::time::Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(10), "no batch");
            match watch.next(Duration::from_millis(100)) {
                Ok(Some(Changed::Paths(paths))) if paths.contains(&wanted) => break,
                Ok(Some(Changed::All)) => break,
                Ok(_) => {}
                Err(_) => panic!("the watch ended"),
            }
        }
        // The server goes: the watch ends, so the tree knows to start another.
        drop(server);
        let start = std::time::Instant::now();
        while watch.next(Duration::from_millis(100)).is_ok() {
            assert!(start.elapsed() < Duration::from_secs(10), "still watching");
        }
    }

    #[test]
    fn an_older_servers_links_are_refused() {
        let asked = std::cell::RefCell::new(Vec::new());
        let check = |path: &str, link: &str| {
            asked.borrow_mut().clear();
            no_links(&RelPath::parse(path).unwrap(), |rel| {
                asked.borrow_mut().push(rel.as_str().to_string());
                Ok(rel.as_str() == link)
            })
        };
        assert!(check("a/b/c.txt", "").is_ok());
        assert_eq!(*asked.borrow(), ["a", "a/b", "a/b/c.txt"]);
        assert!(check("", "").is_ok());
        for link in ["a", "a/b", "a/b/c.txt"] {
            let e = check("a/b/c.txt", link).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_that_leave_the_workspace_are_refused_by_the_server() {
        use std::os::unix::fs::symlink;
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let _server = Server::start(&place);
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        symlink(outside.path(), root.join("out")).unwrap();
        symlink("src", root.join("in")).unwrap();
        symlink(".git", root.join("g")).unwrap();
        let link = HostLink::new(move || Client::connect(&place).map(Link::client));
        let files = ServerFiles::new(link, &root.to_string_lossy());
        let check = |path: &str, writing| {
            files
                .check_inside(&RelPath::parse(path).unwrap(), writing)
                .map_err(|e| e.kind())
        };
        let denied = Err(io::ErrorKind::PermissionDenied);
        assert_eq!(check("", false), Ok(()));
        assert_eq!(check("src/new.rs", true), Ok(()));
        assert_eq!(check("in/new.rs", true), Ok(()), "a link in the workspace");
        assert_eq!(check("out/secret", false), denied);
        assert_eq!(check("out/new", true), denied);
        assert_eq!(check("g/config", false), Ok(()));
        assert_eq!(check("g/config", true), denied);
    }

    #[test]
    fn a_workspace_through_the_server_lists_fetches_saves_and_searches() {
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let server = Server::start(&place);
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("a.txt"), "hello\n").unwrap();
        let link = {
            let place = place.clone();
            HostLink::new(move || Client::connect(&place).map(Link::client))
        };
        let files = ServerFiles::new(link, &project.path().to_string_lossy());
        let a = RelPath::parse("a.txt").unwrap();

        let names: Vec<_> = files
            .list_dir(&RelPath::root())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["a.txt"]);
        let fetched = files.fetch(&a, 1000).unwrap();
        assert_eq!(fetched.data, b"hello\n");
        assert_eq!(
            fetched.version,
            Version::of(b"hello\n", fetched.version.mtime)
        );

        // The host changes it: a save over the fetched version is a conflict.
        std::fs::write(project.path().join("a.txt"), "theirs\n").unwrap();
        assert!(matches!(
            files.store(&a, b"mine\n", Base::Version(fetched.version)),
            Err(StoreError::Conflict(_))
        ));
        let now = files.fetch(&a, 1000).unwrap();
        let saved = files
            .store(&a, b"mine\n", Base::Version(now.version))
            .unwrap();
        assert_eq!(saved, Version::of(b"mine\n", saved.mtime));
        let found = files
            .search(&RelPath::root(), "^mine$", 5)
            .unwrap()
            .unwrap();
        assert!(found.starts_with("a.txt:1:"), "{found}");

        // The server goes and comes back: the next request makes a new connection.
        drop(server);
        let _server = Server::start(&place);
        assert_eq!(files.fetch(&a, 1000).unwrap().data, b"mine\n");
        let b = RelPath::parse("b.txt").unwrap();
        files.write_file(&b, b"new", false).unwrap();
        assert_eq!(
            files.write_file(&b, b"again", false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn git_runs_through_the_server_with_the_workspace_paths() {
        use robotou_git::GitHost as _;
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let _server = Server::start(&place);
        let project = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(project.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(project.path().join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "first"]);
        std::fs::write(project.path().join("a.txt"), "two\n").unwrap();

        // The root as SFTP names it, `/C:/…` on Windows.
        let path = project.path().canonicalize().unwrap();
        let path = path.to_string_lossy().replace('\\', "/");
        let path = path.trim_start_matches("//?/");
        let root = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let cache = tempfile::tempdir().unwrap();
        let link = Arc::new(HostLink::new(move || {
            Client::connect(&place).map(Link::client)
        }));
        let host = crate::git::HostGit::through_server(link, cache.path(), &root);
        assert!(host.available());
        assert_eq!(host.toplevel(cache.path()).as_deref(), Some(cache.path()));
        let out = host.run(cache.path(), &["status", "--porcelain"]).unwrap();
        assert_eq!(out.code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "M a.txt");
        let out = host.run(cache.path(), &["no-such-command"]).unwrap();
        assert_ne!(out.code, Some(0));
        assert!(!out.stderr.is_empty());
    }

    #[test]
    fn a_stdio_program_runs_on_the_host_as_a_language_server_would() {
        use std::io::{Read as _, Write as _};
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let _server = Server::start(&place);
        let link = HostLink::new(move || Client::connect(&place).map(Link::client));
        link.client().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().replace('\\', "/");
        let root = if root.starts_with('/') {
            root
        } else {
            format!("/{root}")
        };
        let windows = cfg!(windows);
        let echo: Vec<String> = if windows {
            ["findstr", "^"].map(String::from).to_vec()
        } else {
            ["cat"].map(String::from).to_vec()
        };
        let mut started =
            crate::server_process::start_on_host(&link, &echo, &root, windows).unwrap();
        started
            .stdin
            .write_all(b"Content-Length: 2\r\n\r\n{}\n")
            .unwrap();
        drop(started.stdin);
        let mut out = Vec::new();
        started.stdout.read_to_end(&mut out).unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("Content-Length: 2"),
            "{out:?}"
        );
        let since = std::time::Instant::now();
        while !started.process.ended().unwrap() {
            assert!(since.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }

        // One that does not end is stopped by kill.
        let slow: Vec<String> = if windows {
            ["ping", "-n", "30", "127.0.0.1"].map(String::from).to_vec()
        } else {
            ["sleep", "30"].map(String::from).to_vec()
        };
        let mut started =
            crate::server_process::start_on_host(&link, &slow, &root, windows).unwrap();
        started.process.kill();
        let mut out = Vec::new();
        let since = std::time::Instant::now();
        started.stdout.read_to_end(&mut out).unwrap();
        assert!(since.elapsed() < Duration::from_secs(10));
        assert!(started.process.ended().unwrap());

        // A program that is not there says so.
        let missing = ["robotou-no-such-server".to_string()];
        let e = crate::server_process::start_on_host(&link, &missing, &root, true)
            .err()
            .unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_port_is_forwarded_through_the_server() {
        use std::io::{Read as _, Write as _};
        let run = tempfile::tempdir().unwrap();
        let place = Place::at(run.path().join("run"));
        let server = Server::start(&place);
        let dial = place.clone();
        let link = Arc::new(HostLink::new(move || {
            Client::connect(&dial).map(Link::client)
        }));
        // A service on the "host" answering each connection with what it was sent, reversed.
        let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = service.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in service.incoming() {
                let mut stream = stream.unwrap();
                std::thread::spawn(move || {
                    let mut all = Vec::new();
                    stream.read_to_end(&mut all).unwrap();
                    all.reverse();
                    stream.write_all(&all).unwrap();
                });
            }
        });
        // Keep the chosen port held until the forward owns it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap().port();
        let rule =
            crate::forward::ForwardRule::parse(&format!("{local}:127.0.0.1:{remote}")).unwrap();
        let mut forward =
            crate::forward::Forward::on(listener, Arc::clone(&link), rule.clone()).unwrap();
        assert_eq!(*forward.state(), crate::forward::ForwardState::Up);
        let ask = |which: &str, text: &[u8], forward: &crate::forward::Forward| {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", local)).unwrap();
            stream.write_all(text).unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut back = Vec::new();
            stream.read_to_end(&mut back).unwrap_or_else(|e| {
                panic!(
                    "{which} did not end in 10 s: {e}; read {back:?}; last forward error: {:?}",
                    forward.last_error()
                )
            });
            back
        };
        assert_eq!(ask("the first ask", b"robotou", &forward), b"uotobor");
        // The port is taken while forwarded.
        assert!(crate::forward::Forward::through_server(Arc::clone(&link), rule).is_err());

        // The server goes and comes back: the next connection makes a new link.
        drop(server);
        let _server = Server::start(&place);
        assert_eq!(
            ask("the ask after the server restart", b"again", &forward),
            b"niaga"
        );
        assert_eq!(forward.last_error(), None);

        // Stopped: the port is free again.
        forward.stop();
        let since = std::time::Instant::now();
        while std::net::TcpListener::bind(("127.0.0.1", local)).is_err() {
            assert!(since.elapsed() < Duration::from_secs(5), "port freed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn windows_roots_lose_their_sftp_slash() {
        assert_eq!(host_root("/C:/Users/me/p"), "C:/Users/me/p");
        assert_eq!(host_root("/home/me/p"), "/home/me/p");
        assert!(is_drive_path("/d:/x") && !is_drive_path("/dx/y"));
    }
}
