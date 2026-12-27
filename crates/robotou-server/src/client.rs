//! Talking to a server: the handshake, requests, and channels, all on one connection. One thread
//! reads frames and another hands each reply to the request that waits for it and each channel's
//! data to the channel, which hands the bytes back as credit once it has given them out.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use interprocess::local_socket::{prelude::*, Stream};
use serde_json::Value;

use crate::place::Place;
use crate::proto::{
    read_frame, write_frame, Closed, Environment, FileEntry, FileStat, FileVersion, Frame, Hello,
    HostInfo, HostMetrics, Kind, Op, Opened, Reply, Request, ScopedListReply, ScopedMetadata,
    ScopedMkdirReply, ScopedReadOpened, SessionInfo, ShellIntegrationRequest, Signal, Welcome,
    WriteBase, BETWEEN_PATHS, CAN_ENVIRONMENT, CAN_METRICS, CAN_PROBE_ADMISSION, CAN_SCOPED_FILES,
    CAN_SHELL_INTEGRATION, CAN_WRITE_IN_PLACE, CHUNK, MAX_BODY, MAX_REPLY, VERSION,
};
use crate::window::{Taken, Window};
use robotou_core::workspace_fs::RelPath;

mod deadline;
pub use deadline::RequestTicket;
use deadline::{DeadlineLane, DeadlineRuntime, TicketState, MAX_DEADLINE_REPLY};

/// How long a server just started has to begin accepting.
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a server started has to take its place before another is started.
const START_AGAIN: Duration = Duration::from_secs(1);
/// How long complete frames may drain after a write fails.
const FAILED_WRITE_DRAIN: Duration = Duration::from_millis(500);
/// How often an interruptible channel send checks whether it should stop waiting for credit.
const SEND_POLL: Duration = Duration::from_millis(10);

fn other(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The server speaks another protocol version. Carried inside the `io::Error` that
/// [`Client::connect`] returns; see [`other_version`].
#[derive(Debug)]
pub struct OtherVersion {
    /// The server's version.
    pub server: u32,
    pub message: String,
}

impl std::fmt::Display for OtherVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OtherVersion {}

/// The protocol version of a server that refused this client for speaking another one.
pub fn other_version(e: &io::Error) -> Option<u32> {
    e.get_ref()?
        .downcast_ref::<OtherVersion>()
        .map(|o| o.server)
}

/// Whether `e` says the other end ended without greeting: over `server stdio`, a robotou too
/// old to have it.
pub fn no_greeting(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::UnexpectedEof
}

/// Whether `e` says that no server is listening.
pub fn no_server(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// A local socket read and written from different threads.
struct Half(Arc<Stream>);

impl Read for Half {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for Half {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

#[cfg(unix)]
fn shutdown_local_stream(stream: &Stream) {
    let Stream::UdSocket(socket) = stream;
    use std::os::fd::{AsFd as _, AsRawFd as _};
    // SAFETY: the descriptor remains open in `stream` for this call.
    unsafe {
        libc::shutdown(socket.as_fd().as_raw_fd(), libc::SHUT_RDWR);
    }
}

/// What arrives on a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelEvent {
    Data(Vec<u8>),
    Closed(Closed),
}

/// The client's end of a channel, as the reading thread sees it.
struct ChannelEnd {
    tx: Sender<ChannelEvent>,
    window: Arc<Window>,
}

enum ReadEvent {
    Frame(Frame),
    ReaderEnded,
    WriteFailed(Instant),
    DeadlineChanged,
}

/// Ordinary requests retain channel-opening ordering; deadline requests are strictly unary.
enum ReplyWaiter {
    Legacy(Sender<Reply>),
    Deadline(Weak<TicketState>),
}

enum DeadlineLaneSlot {
    Uninit,
    Running(Arc<DeadlineLane>),
    Ended,
}

#[derive(Default)]
struct PartialReplyAccounting {
    #[cfg(test)]
    bytes: AtomicUsize,
    #[cfg(test)]
    peak: AtomicUsize,
}

impl PartialReplyAccounting {
    fn set(&self, bytes: usize) {
        #[cfg(test)]
        self.bytes.store(bytes, Ordering::Relaxed);
        #[cfg(not(test))]
        let _ = bytes;
    }

    fn add(&self, bytes: usize) {
        #[cfg(test)]
        {
            let retained = self.bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
            self.peak.fetch_max(retained, Ordering::Relaxed);
        }
        #[cfg(not(test))]
        let _ = bytes;
    }

    fn remove(&self, bytes: usize) {
        #[cfg(test)]
        {
            self.bytes.fetch_sub(bytes, Ordering::Relaxed);
        }
        #[cfg(not(test))]
        let _ = bytes;
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }
}

/// The connection, shared by the client's handles and its reading thread.
struct Shared {
    writer: Mutex<Box<dyn Write + Send>>,
    /// Interrupts both halves of a local connection. Stream-backed clients have none.
    shutdown: Option<Box<dyn Fn() + Send + Sync>>,
    reads: SyncSender<ReadEvent>,
    next_id: AtomicU64,
    replies: Mutex<HashMap<u64, ReplyWaiter>>,
    channels: Mutex<HashMap<u32, ChannelEnd>>,
    /// Channels a reply has opened, until the request that asked takes them.
    opened: Mutex<HashMap<u32, Receiver<ChannelEvent>>>,
    welcome: Welcome,
    /// Set once the connection has ended.
    ended: std::sync::atomic::AtomicBool,
    write_failed: std::sync::atomic::AtomicBool,
    write_failed_at: Mutex<Option<Instant>>,
    deadline_lane: Mutex<DeadlineLaneSlot>,
    deadline_runtime: DeadlineRuntime,
    partial_replies: PartialReplyAccounting,
}

impl Shared {
    fn send(&self, frame: &Frame) -> io::Result<()> {
        let mut writer = lock(&self.writer);
        if self.ended.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the connection ended",
            ));
        }
        let sent = write_frame(&mut *writer, frame);
        // Leave replies and channels for the reader to finish handing on.
        if sent.is_err() {
            self.note_write_failed(Instant::now(), frame.body.len());
        }
        sent
    }

    fn send_request(&self, op: Op, waiter: Option<Sender<Reply>>) -> io::Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Some(waiter) = waiter {
            let mut replies = lock(&self.replies);
            // Looked at under the lock: [`Shared::end`] sets it before it clears the waiters, so
            // one added here is either refused or cleared, never left waiting.
            if self.ended.load(Ordering::Relaxed) {
                return Err(other("the connection ended"));
            }
            replies.insert(id, ReplyWaiter::Legacy(waiter));
        }
        let sent = self.send(&Frame::json(Kind::Request, &Request { id, op }));
        if sent.is_err() {
            lock(&self.replies).remove(&id);
        }
        sent
    }

    #[cfg(test)]
    fn lock_channels_observed(&self) -> MutexGuard<'_, HashMap<u32, ChannelEnd>> {
        match self.channels.try_lock() {
            Ok(channels) => channels,
            Err(std::sync::TryLockError::WouldBlock) => {
                self.deadline_runtime.channels_lock_contended();
                lock(&self.channels)
            }
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        }
    }

    /// Stops delivering one channel locally. The server need not answer its close.
    fn forget_channel(&self, id: u32) {
        #[cfg(not(test))]
        if let Some(end) = lock(&self.channels).remove(&id) {
            self.deadline_runtime.legacy_before_window_close();
            end.window.close();
        }
        #[cfg(test)]
        {
            let mut channels = self.lock_channels_observed();
            if let Some(end) = channels.remove(&id) {
                self.deadline_runtime.legacy_before_window_close();
                end.window.close();
            }
        }
        lock(&self.opened).remove(&id);
    }

    fn wake_reader(&self) {
        let _ = self.reads.try_send(ReadEvent::DeadlineChanged);
    }

    fn note_write_failed(&self, at: Instant, body_len: usize) {
        if body_len > MAX_BODY {
            return;
        }
        let mut failed_at = lock(&self.write_failed_at);
        if self.write_failed.load(Ordering::Acquire) {
            return;
        }
        *failed_at = Some(at);
        self.write_failed.store(true, Ordering::Release);
        drop(failed_at);
        self.ended.store(true, Ordering::Release);
        let _ = self.reads.try_send(ReadEvent::WriteFailed(at));
    }

    fn write_failure(&self) -> Option<Instant> {
        if !self.write_failed.load(Ordering::Acquire) {
            return None;
        }
        *lock(&self.write_failed_at)
    }

    fn deadline_lane(&self) -> Option<Arc<DeadlineLane>> {
        match &*lock(&self.deadline_lane) {
            DeadlineLaneSlot::Running(lane) => Some(Arc::clone(lane)),
            DeadlineLaneSlot::Uninit | DeadlineLaneSlot::Ended => None,
        }
    }

    /// The reader reached the connection's end: every waiter hears it.
    fn end(&self) {
        self.ended.store(true, Ordering::Release);
        let lane = {
            let mut slot = lock(&self.deadline_lane);
            match std::mem::replace(&mut *slot, DeadlineLaneSlot::Ended) {
                DeadlineLaneSlot::Running(lane) => Some(lane),
                DeadlineLaneSlot::Uninit | DeadlineLaneSlot::Ended => None,
            }
        };
        if let Some(lane) = lane {
            lane.stop();
        }
        for (_, waiter) in lock(&self.replies).drain() {
            if let ReplyWaiter::Deadline(waiter) = waiter {
                if let Some(ticket) = waiter.upgrade() {
                    ticket.connection_ended();
                }
            }
        }
        #[cfg(not(test))]
        for (_, end) in lock(&self.channels).drain() {
            end.window.close();
        }
        #[cfg(test)]
        {
            let mut channels = self.lock_channels_observed();
            for (_, end) in channels.drain() {
                end.window.close();
            }
        }
        lock(&self.opened).clear();
        self.wake_reader();
    }

    fn shutdown(&self) {
        if let Some(shutdown) = &self.shutdown {
            shutdown();
        }
        self.end();
    }
}

/// Says goodbye when the last handle of a client goes, so the server lets go of the connection
/// (the reading thread holds the connection too, and would keep it open).
struct Goodbye(Arc<Shared>);

impl Drop for Goodbye {
    fn drop(&mut self) {
        let _ = self.0.send_request(Op::Bye, None);
    }
}

/// A connection to a server. Cloning it gives another handle on the same connection.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
    /// What programs and jobs started with this handle run in, instead of the server's.
    environment: Option<Arc<Environment>>,
    _goodbye: Arc<Goodbye>,
    direct: Option<Arc<LocalTerminals>>,
}

// Sharing the link preserves connection-scoped operations like Detach.
// The cache is weak so an idle workspace cannot pin an empty host.
struct LocalTerminals {
    place: Place,
    current: Mutex<Weak<Goodbye>>,
}

/// Sends `Hello` with `token` and reads the `Welcome`.
pub(crate) fn handshake(
    reader: &mut impl Read,
    writer: &mut impl Write,
    token: String,
) -> io::Result<Welcome> {
    write_frame(
        writer,
        &Frame::json(
            Kind::Hello,
            &Hello {
                version: VERSION,
                token,
                parts: true,
            },
        ),
    )
    .map_err(|e| match e.kind() {
        // Gone before the greeting: the same as no greeting.
        io::ErrorKind::BrokenPipe => {
            io::Error::new(io::ErrorKind::UnexpectedEof, "the server did not answer")
        }
        _ => e,
    })?;
    let welcome: Welcome = match read_frame(reader)? {
        Some(frame) if frame.kind == Kind::Welcome => frame.parse()?,
        Some(_) => return Err(other("the server did not answer")),
        // Kind `UnexpectedEof`: what a robotou from before `server stdio` gives, which prints
        // its usage and exits (see [`no_greeting`]).
        None => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the server did not answer",
            ))
        }
    };
    if let Some(error) = &welcome.error {
        let message = format!("the server refused: {error}");
        if welcome.version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                OtherVersion {
                    server: welcome.version,
                    message,
                },
            ));
        }
        return Err(other(message));
    }
    Ok(welcome)
}

impl Client {
    /// Connects to the server at `place`. An error of kind `NotFound` or `ConnectionRefused`
    /// means no server runs there; [`other_version`] tells a server of another version.
    pub fn connect(place: &Place) -> io::Result<Client> {
        let stream = Arc::new(place.connect()?);
        let token = place.read_token().unwrap_or_default();
        // Named pipes have no timeouts: there the handshake waits as long as it takes.
        let _ = stream.set_recv_timeout(Some(Duration::from_secs(10)));
        let (mut reader, mut writer) = (Half(Arc::clone(&stream)), Half(Arc::clone(&stream)));
        let welcome = handshake(&mut reader, &mut writer, token)?;
        let _ = stream.set_recv_timeout(None);
        #[cfg(unix)]
        let shutdown = {
            let shutdown_stream = Arc::clone(&stream);
            Some(Box::new(move || shutdown_local_stream(&shutdown_stream))
                as Box<dyn Fn() + Send + Sync>)
        };
        #[cfg(not(unix))]
        let shutdown = None;
        let mut client = Client::start(Box::new(reader), Box::new(writer), welcome, shutdown);
        if client.can(crate::proto::CAN_TERMINAL_MANAGER) {
            client.direct = Some(Arc::new(LocalTerminals {
                place: crate::daemon::keepers::endpoint(place),
                current: Mutex::new(Weak::new()),
            }));
        }
        Ok(client)
    }

    // Existing SSH clients keep using the manager's multiplexed v2 connection.
    // A local terminal can keep reading and writing even if that manager exits.
    fn terminal_link(&self, name: &str, create: bool) -> io::Result<Client> {
        let Some(local) = &self.direct else {
            return Ok(self.clone());
        };
        if !self.typed::<bool>(Op::TerminalEndpoint {
            name: name.into(),
            create,
        })? {
            return Ok(self.clone()); // the pre-keeper daemon still owns this terminal
        }
        let mut current = lock(&local.current);
        if let Some(goodbye) = current
            .upgrade()
            .filter(|g| !g.0.ended.load(Ordering::Relaxed))
        {
            return Ok(Client {
                shared: goodbye.0.clone(),
                environment: None,
                _goodbye: goodbye,
                direct: None,
            });
        }
        let host = Client::connect(&local.place)?;
        if !host.can(crate::proto::CAN_TERMINAL_KEEPER) {
            return Err(io::Error::other("unexpected terminal endpoint"));
        }
        *current = Arc::downgrade(&host._goodbye);
        Ok(host)
    }

    /// Talks to a server over `reader` and `writer`, e.g. the pipes of
    /// `ssh host -- robotou server stdio`, which adds the token.
    pub fn over(
        mut reader: impl Read + Send + 'static,
        mut writer: impl Write + Send + 'static,
    ) -> io::Result<Client> {
        let welcome = handshake(&mut reader, &mut writer, String::new())?;
        Ok(Client::start(
            Box::new(reader),
            Box::new(writer),
            welcome,
            None,
        ))
    }

    fn start(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        welcome: Welcome,
        shutdown: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Client {
        Self::start_with_deadline_runtime(
            reader,
            writer,
            welcome,
            shutdown,
            DeadlineRuntime::default(),
        )
    }

    fn start_with_deadline_runtime(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        welcome: Welcome,
        shutdown: Option<Box<dyn Fn() + Send + Sync>>,
        deadline_runtime: DeadlineRuntime,
    ) -> Client {
        let (read_tx, read_rx) = sync_channel(1);
        let shared = Arc::new(Shared {
            writer: Mutex::new(writer),
            shutdown,
            reads: read_tx.clone(),
            next_id: AtomicU64::new(1),
            replies: Mutex::new(HashMap::new()),
            channels: Mutex::new(HashMap::new()),
            opened: Mutex::new(HashMap::new()),
            welcome,
            ended: std::sync::atomic::AtomicBool::new(false),
            write_failed: std::sync::atomic::AtomicBool::new(false),
            write_failed_at: Mutex::new(None),
            deadline_lane: Mutex::new(DeadlineLaneSlot::Uninit),
            deadline_runtime,
            partial_replies: PartialReplyAccounting::default(),
        });
        {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || read_all(&shared, read_rx));
        }
        std::thread::spawn(move || read_frames(read_tx, reader));
        Client {
            direct: None,
            _goodbye: Arc::new(Goodbye(Arc::clone(&shared))),
            environment: None,
            shared,
        }
    }

    /// Connects to the server at `place`, starting it from `exe` (`exe server run`) when none
    /// answers. A server of an older version with no sessions is stopped and replaced; with
    /// sessions it is left alone, and the error says how to end them.
    pub fn connect_or_start(place: &Place, exe: &Path) -> io::Result<Client> {
        match Client::connect(place) {
            Ok(client) => return Ok(client),
            Err(e) => match other_version(&e) {
                Some(old) if old < VERSION => crate::legacy::replace(place)?,
                _ if no_server(&e) => {}
                _ => return Err(e),
            },
        }
        start_and_connect(place, || start(place, exe))
    }

    /// Whether the connection has ended: every request on it fails.
    pub fn is_closed(&self) -> bool {
        self.shared.ended.load(Ordering::Relaxed)
    }

    /// Interrupts this connection's outstanding requests and channel receives.
    pub fn shutdown(&self) {
        self.shared.shutdown();
    }

    /// Identifies this shared connection within the process.
    #[doc(hidden)]
    pub fn connection_id(&self) -> usize {
        Arc::as_ptr(&self.shared) as usize
    }

    /// This client, starting programs and jobs in `environment` instead of the server's, which is
    /// that of whoever started the server. `Unsupported` from a server that cannot: it would run
    /// them in its own without a word.
    pub fn with_environment(mut self, environment: Environment) -> io::Result<Client> {
        if !self.can(CAN_ENVIRONMENT) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the robotou server is too old to run programs in this environment",
            ));
        }
        self.environment = Some(Arc::new(environment));
        Ok(self)
    }

    fn environment(&self) -> Option<Environment> {
        self.environment.as_deref().cloned()
    }

    /// Whether the server can do `what` (a `CAN_…` of [`crate::proto`]).
    pub fn can(&self, what: &str) -> bool {
        self.shared.welcome.can.iter().any(|c| c == what)
    }

    /// The server's welcome: its version and machine.
    pub fn welcome(&self) -> &Welcome {
        &self.shared.welcome
    }

    /// Sends `op` and waits for its answer.
    ///
    /// An error the server gives has the kind its code names (`exists`: `AlreadyExists`,
    /// `missing`: `NotFound`, …); a connection that ended is `ConnectionAborted`.
    pub fn request(&self, op: Op) -> io::Result<Value> {
        let (tx, rx) = channel();
        self.shared
            .send_request(op, Some(tx))
            .map_err(|e| io::Error::new(io::ErrorKind::ConnectionAborted, e))?;
        let reply = rx
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::ConnectionAborted, "the server went"))?;
        match (reply.ok, reply.error) {
            (_, Some(error)) => Err(io::Error::new(kind_of(&error.code), error.message)),
            (ok, None) => Ok(ok.unwrap_or(Value::Null)),
        }
    }

    /// Starts a bounded unary request whose result is discarded at `deadline`.
    ///
    /// Only [`Op::Info`] and [`Op::Metrics`] are admitted. This never opens a channel and does
    /// not add a timeout to existing request APIs.
    pub fn request_deadline(&self, op: Op, deadline: Instant) -> io::Result<RequestTicket> {
        if !matches!(op, Op::Info | Op::Metrics) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the operation is not allowed on the unary deadline lane",
            ));
        }
        if self.shared.deadline_runtime.now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the request deadline elapsed",
            ));
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = Frame::json(Kind::Request, &Request { id, op });
        let lane = {
            let mut slot = lock(&self.shared.deadline_lane);
            match &*slot {
                DeadlineLaneSlot::Ended => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the connection ended",
                    ));
                }
                DeadlineLaneSlot::Running(lane) => Arc::clone(lane),
                DeadlineLaneSlot::Uninit => {
                    let lane = DeadlineLane::new(&self.shared);
                    DeadlineLane::start_workers(&lane);
                    *slot = DeadlineLaneSlot::Running(Arc::clone(&lane));
                    lane
                }
            }
        };
        lane.admit(&self.shared, id, deadline, frame)
    }

    /// Sends `op` without waiting for the answer.
    pub fn notify(&self, op: Op) -> io::Result<()> {
        self.shared.send_request(op, None)
    }

    /// Sends `op`, which opens a channel, and returns the channel with the whole reply (which
    /// may say more than the channel, e.g. a file's size).
    pub fn open(&self, op: Op) -> io::Result<(Channel, Value)> {
        let value = self.request(op)?;
        let opened: Opened = serde_json::from_value(value.clone()).map_err(io::Error::other)?;
        Ok((self.take_channel(opened.channel)?, value))
    }

    /// The channel `id` that a reply opened.
    fn take_channel(&self, id: u32) -> io::Result<Channel> {
        let rx = lock(&self.shared.opened)
            .remove(&id)
            .ok_or_else(|| other("the server went"))?;
        let window = lock(&self.shared.channels)
            .get(&id)
            .map(|end| Arc::clone(&end.window))
            .unwrap_or_else(|| {
                // Already ended: sending on it does nothing.
                let window = Arc::new(Window::default());
                window.close();
                window
            });
        Ok(Channel {
            client: self.clone(),
            id,
            rx: Arc::new(Mutex::new(rx)),
            window,
        })
    }

    /// A TCP connection from the server's machine to `host:port`, carried on a channel: send
    /// on it, receive what comes back; closing it ends what this side sends.
    pub fn tcp(&self, host: &str, port: u16) -> io::Result<Channel> {
        self.open(Op::Connect {
            host: host.to_string(),
            port,
        })
        .map(|(channel, _)| channel)
    }

    /// Starts `argv` in `cwd` as a kept job of `workspace` called `name`: its id.
    pub fn job_start(
        &self,
        argv: &[String],
        cwd: &str,
        env: &std::collections::BTreeMap<String, String>,
        name: &str,
        workspace: &str,
    ) -> io::Result<String> {
        let value = self.request(Op::JobStart {
            argv: argv.to_vec(),
            cwd: cwd.into(),
            env: env.clone(),
            environment: self.environment(),
            name: name.into(),
            workspace: workspace.into(),
        })?;
        value
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| other("no job id"))
    }

    /// The kept jobs (of `workspace`, or all), newest first.
    pub fn jobs(&self, workspace: Option<&str>) -> io::Result<Vec<crate::jobs::JobInfo>> {
        let value = self.request(Op::JobList {
            workspace: workspace.map(str::to_string),
        })?;
        serde_json::from_value(value).map_err(io::Error::other)
    }

    /// Job `id`'s output from position `from` on a channel (live too when `follow`), which
    /// closes with the job's end (`result`: its [`crate::jobs::JobInfo`]); and the position the
    /// output sent starts at (later than `from` when that part was trimmed away).
    pub fn job_attach(&self, id: &str, from: u64, follow: bool) -> io::Result<(Channel, u64)> {
        let (channel, reply) = self.open(Op::JobAttach {
            job: id.into(),
            from,
            follow,
        })?;
        let start = reply.get("from").and_then(Value::as_u64).unwrap_or(from);
        Ok((channel, start))
    }

    /// Stops job `id` as `signal` says.
    pub fn job_signal(&self, id: &str, signal: Signal) -> io::Result<()> {
        self.request(Op::JobSignal {
            job: id.into(),
            signal,
        })
        .map(drop)
    }

    /// Gives job `id` the name `name`.
    pub fn job_rename(&self, id: &str, name: &str) -> io::Result<()> {
        self.request(Op::JobRename {
            job: id.into(),
            name: name.into(),
        })
        .map(drop)
    }

    /// Forgets the ended job `id`.
    pub fn job_forget(&self, id: &str) -> io::Result<()> {
        self.request(Op::JobForget { job: id.into() }).map(drop)
    }

    /// Starts `argv` in `cwd` on the server's machine and keeps it when this connection ends.
    pub fn keep_spawn(
        &self,
        argv: &[String],
        cwd: &str,
        env: &std::collections::BTreeMap<String, String>,
    ) -> io::Result<KeptProcess> {
        self.open_kept(Op::KeepSpawn {
            argv: argv.to_vec(),
            cwd: cwd.into(),
            env: env.clone(),
            environment: self.environment(),
        })
    }

    /// Takes over kept process `process`, continuing its output at the positions already read.
    pub fn keep_attach(&self, process: &str, stdout: u64, stderr: u64) -> io::Result<KeptProcess> {
        self.open_kept(Op::KeepAttach {
            process: process.into(),
            stdout,
            stderr,
        })
    }

    fn open_kept(&self, op: Op) -> io::Result<KeptProcess> {
        let (channel, reply) = self.open(op)?;
        let stderr = reply
            .get("stderr")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .ok_or_else(|| other("no stderr channel"))?;
        let process = reply
            .get("process")
            .and_then(Value::as_str)
            .ok_or_else(|| other("no kept process id"))?
            .to_string();
        Ok(KeptProcess {
            process,
            stderr: self.take_channel(stderr)?,
            channel,
            input: reply.get("input").and_then(Value::as_u64).unwrap_or(0),
            stdout: reply.get("stdout").and_then(Value::as_u64).unwrap_or(0),
            errors: reply.get("errors").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    /// Stops a kept process. `forget` is for an explicit stop whose output will not be resumed.
    pub fn keep_signal(&self, process: &str, signal: Signal, forget: bool) -> io::Result<()> {
        self.request(Op::KeepSignal {
            process: process.into(),
            signal,
            forget,
        })
        .map(drop)
    }

    /// Forgets a kept process after its end was read.
    pub fn keep_forget(&self, process: &str) -> io::Result<()> {
        self.request(Op::KeepForget {
            process: process.into(),
        })
        .map(drop)
    }

    /// Starts `argv` in `cwd` on the server's machine, with `env` added.
    pub fn spawn(
        &self,
        argv: &[String],
        cwd: &str,
        env: &std::collections::BTreeMap<String, String>,
    ) -> io::Result<Process> {
        let (channel, reply) = self.open(Op::Spawn {
            argv: argv.to_vec(),
            cwd: cwd.into(),
            env: env.clone(),
            environment: self.environment(),
        })?;
        let stderr = reply
            .get("stderr")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .ok_or_else(|| other("no stderr channel"))?;
        Ok(Process {
            stderr: self.take_channel(stderr)?,
            channel,
        })
    }

    /// Runs `argv` in `cwd` to its end, with `input` as its input: its exit code and output.
    /// Stopped (and `TimedOut`) after `timeout`.
    pub fn run(
        &self,
        argv: &[String],
        cwd: &str,
        env: &std::collections::BTreeMap<String, String>,
        input: &[u8],
        timeout: Duration,
    ) -> io::Result<Ran> {
        self.spawn(argv, cwd, env)?.finish(input, timeout)
    }

    /// Only the idle watcher can honour a scheduled restart. Never fall back to Stop.
    pub fn lifecycle(&self, restart_when_idle: bool) -> io::Result<crate::proto::Lifecycle> {
        if !self.can(crate::proto::CAN_LIFECYCLE) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        serde_json::from_value(self.request(Op::Lifecycle { restart_when_idle })?)
            .map_err(io::Error::other)
    }

    /// The machine the server runs on.
    pub fn info(&self) -> io::Result<HostInfo> {
        serde_json::from_value(self.request(Op::Info)?).map_err(io::Error::other)
    }

    /// Join, poll, edit or explicitly save a host-owned document. A lost reply to
    /// an edit or save is ambiguous: the caller must never replay the request.
    pub fn collaborate(
        &self,
        request: crate::collab::Request,
    ) -> io::Result<crate::collab::Snapshot> {
        if !self.can(crate::proto::CAN_COLLAB) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the host robotou server does not support collaborative editing",
            ));
        }
        self.typed(Op::Collaborate { request })
    }

    /// Newest first, including the current layout. Never send this operation to old servers.
    pub fn workspace_layout_history(
        &self,
        root: &str,
    ) -> io::Result<Vec<crate::workspace_layout::Revision>> {
        if !self.can(crate::proto::CAN_LAYOUT_HISTORY) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let entries: Vec<crate::workspace_layout::Revision> =
            self.typed(Op::WorkspaceLayoutHistory { root: root.into() })?;
        if entries.len() > crate::workspace_layout::HISTORY_LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for entry in &entries {
            entry.snapshot.paths()?;
        }
        Ok(entries)
    }

    /// Explicitly replace or retrieve the last layout saved for this project.
    pub fn workspace_layout(
        &self,
        root: &str,
        save: Option<&crate::workspace_layout::Snapshot>,
    ) -> io::Result<Option<crate::workspace_layout::Snapshot>> {
        self.workspace_layout_checked(root, save, None)
    }

    /// With an expected fingerprint, a competing update returns its current
    /// layout instead of being overwritten. [0; 32] expects no prior layout.
    pub fn workspace_layout_checked(
        &self,
        root: &str,
        save: Option<&crate::workspace_layout::Snapshot>,
        expected: Option<[u8; 32]>,
    ) -> io::Result<Option<crate::workspace_layout::Snapshot>> {
        if !self.can(crate::proto::CAN_WORKSPACE_LAYOUT) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if let Some(layout) = save {
            layout.paths()?;
        }
        let snapshot: Option<crate::workspace_layout::Snapshot> =
            self.typed(Op::WorkspaceLayout {
                root: root.into(),
                save: save.cloned(),
                expected,
            })?;
        if let Some(layout) = &snapshot {
            layout.paths()?;
        }
        Ok(snapshot)
    }

    /// Read a collaboration bookmark. Older daemons still support explicit file joins.
    pub fn collab_progress(
        &self,
        root: &str,
        session: &str,
    ) -> io::Result<Option<crate::collab::Progress>> {
        if !self.can(crate::proto::CAN_COLLAB_PROGRESS) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let progress: Option<crate::collab::Progress> = self.typed(Op::CollabProgress {
            root: root.into(),
            session: session.into(),
        })?;
        if let Some(p) = &progress {
            crate::collab::validate_path(&p.path)?;
        }
        Ok(progress)
    }

    /// A receipt lookup is never downgraded to an ordinary document poll.
    pub fn collaborate_tracked(
        &self,
        request: crate::collab::Request,
        tracking: crate::collab::Tracking,
    ) -> io::Result<crate::collab::Snapshot> {
        if !self.can(crate::proto::CAN_COLLAB_RECEIPTS) || !self.can(crate::proto::CAN_COLLAB) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.typed(Op::CollaborateTracked { request, tracking })
    }

    /// Whether the server supports live host telemetry ([`Op::Metrics`]).
    pub fn supports_metrics(&self) -> bool {
        self.can(CAN_METRICS)
    }

    /// Whether the server supports confined host files for previews and recursive transfers.
    pub fn supports_scoped_files(&self) -> bool {
        self.can(CAN_SCOPED_FILES)
    }

    fn require_scoped_files(&self) -> io::Result<()> {
        if self.supports_scoped_files() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the host robotou is too old for scoped file previews or folder transfers",
            ))
        }
    }

    /// Live host telemetry from the server, paired with the measured RPC round-trip duration.
    ///
    /// Returns `Ok(None)` without sending a request when talking to an older server that does not
    /// advertise [`CAN_METRICS`].
    pub fn metrics(&self) -> io::Result<Option<(HostMetrics, Duration)>> {
        self.workspace_metrics(None)
    }

    /// Used only for older Linux workspace hosts, on an existing connection.
    /// Spawn through the regular process API, never through the local shell.
    pub fn legacy_linux_readings(
        &self,
        root: &str,
    ) -> Option<(Option<crate::DiskSpace>, Option<f32>)> {
        if !root.starts_with('/') || self.can(crate::proto::CAN_WORKSPACE_METRICS_V2) {
            return None;
        }
        let linux = match &self.welcome().info {
            Some(info) => info.os == "linux",
            None => self.info().ok()?.os == "linux",
        };
        if !linux {
            return None;
        }
        self.probe_linux_readings(root)
    }

    pub(crate) fn probe_linux_readings(
        &self,
        root: &str,
    ) -> Option<(Option<crate::DiskSpace>, Option<f32>)> {
        let ran = self
            .run(
                &["/bin/sh".into(), "-s".into()],
                root,
                &Default::default(),
                include_bytes!("metrics/legacy-linux.sh"),
                Duration::from_secs(2),
            )
            .ok()?;
        if ran.code != Some(0) || ran.stdout.len() > 16 * 1024 {
            return None;
        }
        crate::metrics::legacy_readings(&ran.stdout)
    }

    /// Older daemons continue to serve host counters without a disk capacity reading.
    pub fn workspace_metrics(
        &self,
        root: Option<&str>,
    ) -> io::Result<Option<(HostMetrics, Duration)>> {
        self.workspace_metrics_since(root, None)
    }

    /// Request address changes on a slow cadence over the existing metrics channel.
    pub fn workspace_metrics_since(
        &self,
        root: Option<&str>,
        known: Option<u64>,
    ) -> io::Result<Option<(HostMetrics, Duration)>> {
        if !self.supports_metrics() {
            return Ok(None);
        }
        let op = match root {
            Some(path) if self.can(crate::proto::CAN_WORKSPACE_METRICS) => Op::WorkspaceMetrics {
                root: path.into(),
                known_addresses: known.filter(|_| self.can(crate::proto::CAN_NETWORK_ADDRESSES)),
            },
            _ => Op::Metrics,
        };
        let started = Instant::now();
        let metrics: HostMetrics = self.typed(op)?;
        Ok(Some((metrics, started.elapsed())))
    }

    /// Change only the label of an existing session. An empty value restores its default.
    pub fn set_session_label(&self, name: &str, label: &str) -> io::Result<()> {
        if !self.can(crate::proto::CAN_SESSION_LABELS) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.request(Op::SetSessionLabel {
            name: name.into(),
            label: label.into(),
        })
        .map(drop)
    }

    /// A dedicated control channel. Each data frame is a JSON string, including the initial
    /// snapshot. Intermediate updates can coalesce. Close the channel to unsubscribe.
    pub fn watch_session_label(&self, name: &str) -> io::Result<Channel> {
        if !self.can(crate::proto::CAN_SESSION_LABELS) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.open(Op::WatchSessionLabel { name: name.into() })
            .map(|(channel, _)| channel)
    }

    /// The sessions running.
    pub fn list(&self) -> io::Result<Vec<SessionInfo>> {
        serde_json::from_value(self.request(Op::List)?).map_err(io::Error::other)
    }

    /// Group live sessions by declared workspace. Older servers cannot prove ownership.
    pub fn workspaces(&self) -> io::Result<crate::proto::WorkspaceList> {
        if self.can(crate::proto::CAN_SESSION_WORKSPACES) {
            return self.typed(Op::Workspaces);
        }
        Ok(crate::proto::WorkspaceList {
            workspaces: Vec::new(),
            unassigned: self
                .list()?
                .into_iter()
                .map(|session| crate::proto::LiveSession {
                    session,
                    instance: None,
                })
                .collect(),
        })
    }

    /// Resume only a listed instance. A legacy Attach could create a replacement shell.
    pub fn resume(
        &self,
        name: &str,
        instance: &str,
        history: Option<crate::proto::HistoryLimit>,
    ) -> io::Result<(Attached, crate::proto::ResumeInfo)> {
        if !self.can(crate::proto::CAN_SESSION_WORKSPACES)
            || (history.is_some() && !self.can(crate::proto::CAN_SESSION_HISTORY))
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let (channel, reply) = self.terminal_link(name, false)?.open(Op::Resume {
            name: name.into(),
            instance: instance.into(),
            history,
        })?;
        let reply: crate::proto::TerminalOpened =
            serde_json::from_value(reply).map_err(io::Error::other)?;
        let info = reply.resume.ok_or(io::ErrorKind::InvalidData)?;
        Ok((Attached::from_opened(channel, reply.opened), info))
    }

    /// Types Ctrl+C into the session `name`.
    pub fn interrupt(&self, name: &str) -> io::Result<()> {
        self.request(Op::Interrupt {
            name: name.to_string(),
        })
        .map(drop)
    }

    /// Stops showing the session `name` to every other client (they are told, and do not
    /// show it again on their own); how many were showing it.
    pub fn detach_others(&self, name: &str) -> io::Result<u64> {
        let value = self.terminal_link(name, false)?.request(Op::Detach {
            name: name.to_string(),
        })?;
        Ok(value.get("detached").and_then(Value::as_u64).unwrap_or(0))
    }

    /// Ends the session `name`.
    pub fn kill(&self, name: &str) -> io::Result<()> {
        self.request(Op::Kill {
            name: name.to_string(),
        })
        .map(drop)
    }

    /// Ends every session and the server unless collaborative drafts are unsaved or busy.
    pub fn stop(&self) -> io::Result<()> {
        self.stop_server(false)
    }

    pub(crate) fn stop_server(&self, discard_drafts: bool) -> io::Result<()> {
        let op = if discard_drafts && self.can(crate::proto::CAN_COLLAB) {
            Op::StopDiscardDrafts
        } else {
            Op::Stop
        };
        match self.request(op) {
            Ok(_) => Ok(()),
            // It went before its answer was read (on Windows, closing the pipe drops what was
            // not read yet): it stopped, as asked.
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn typed<T: for<'de> serde::Deserialize<'de>>(&self, op: Op) -> io::Result<T> {
        serde_json::from_value(self.request(op)?).map_err(io::Error::other)
    }

    /// The entries of `dir` under `root` on the server's machine, by the workspace's rules.
    pub fn fs_list(&self, root: &str, dir: &str, all: bool) -> io::Result<Vec<FileEntry>> {
        self.typed(Op::FsList {
            root: root.into(),
            dir: dir.into(),
            all,
        })
    }

    /// Every file under `root`, relative, after at most `cap` entries visited.
    pub fn fs_walk(&self, root: &str, cap: usize) -> io::Result<Vec<RelPath>> {
        let answer = self.request(Op::FsWalk {
            root: root.into(),
            cap,
            joined: true,
        })?;
        // A path this machine does not take is left out.
        let path = |text: &str| RelPath::parse(text).ok();
        Ok(match &answer {
            Value::String(files) if files.is_empty() => Vec::new(),
            Value::String(files) => files.split(BETWEEN_PATHS).filter_map(path).collect(),
            // An older server.
            Value::Array(files) => {
                let files = files.iter().filter_map(Value::as_str);
                files.filter_map(path).collect()
            }
            _ => return Err(other("the server did not answer with files")),
        })
    }

    /// What is at `path`, not following a link; `None` when nothing is.
    pub fn fs_stat(&self, path: &str) -> io::Result<Option<FileStat>> {
        self.typed(Op::FsStat { path: path.into() })
    }

    /// Whether `path` stays in `root` where links lead (and outside `.git` with `writing`);
    /// `PermissionDenied` when not, `Unsupported` from a server that cannot tell.
    pub fn fs_inside(&self, root: &str, path: &str, writing: bool) -> io::Result<()> {
        self.request(Op::FsInside {
            root: root.into(),
            path: path.into(),
            writing,
        })
        .map(drop)
    }

    /// Makes the folder `path`; `AlreadyExists` when something is there.
    pub fn fs_mkdir(&self, path: &str) -> io::Result<()> {
        self.request(Op::FsMkdir { path: path.into() }).map(drop)
    }

    /// Moves `from` to `to`, never over something (`AlreadyExists`).
    pub fn fs_rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.request(Op::FsRename {
            from: from.into(),
            to: to.into(),
        })
        .map(drop)
    }

    /// Deletes `path` under `root` for good, a folder with everything in it; `Unsupported` from a
    /// server that cannot.
    pub fn fs_remove(&self, root: &str, path: &str) -> io::Result<()> {
        self.request(Op::FsRemove {
            root: root.into(),
            path: path.into(),
        })
        .map(drop)
    }

    /// Follows changes under `root` (M8-3b): batches of paths relative to it, with `/`. Dropping
    /// the watch closes its channel, which stops it on the server; it ends with the connection.
    pub fn fs_watch(&self, root: &str) -> io::Result<robotou_core::watch::Watch<String>> {
        use robotou_core::watch::{Changed, Watch, QUEUED_BATCHES};
        let (channel, _) = self.open(Op::FsWatch { root: root.into() })?;
        let (tx, changes) = std::sync::mpsc::sync_channel(QUEUED_BATCHES);
        let reader = channel.clone();
        std::thread::spawn(move || {
            while let Ok(Some(ChannelEvent::Data(bytes))) = reader.recv() {
                let Ok(batch) = serde_json::from_slice::<crate::proto::WatchBatch>(&bytes) else {
                    continue;
                };
                let batch = if batch.all {
                    Changed::All
                } else {
                    Changed::Paths(batch.changed)
                };
                if tx.send(batch).is_err() {
                    let _ = reader.close();
                    return;
                }
            }
        });
        Ok(Watch::new(changes, CloseOnDrop(channel)))
    }

    /// The agent's search on the server's machine.
    pub fn fs_search(
        &self,
        root: &str,
        dir: &str,
        pattern: &str,
        max: usize,
    ) -> io::Result<String> {
        self.typed(Op::FsSearch {
            root: root.into(),
            dir: dir.into(),
            pattern: pattern.into(),
            max,
        })
    }

    /// Unfiltered entries under an explicit host root. A reply with `complete == false` must not
    /// be treated as a complete transfer inventory.
    pub fn scoped_list(&self, root: &str, dir: &str, cap: usize) -> io::Result<ScopedListReply> {
        self.require_scoped_files()?;
        self.typed(Op::ScopedList {
            root: root.into(),
            dir: dir.into(),
            cap,
        })
    }

    /// Confined no-follow metadata under an explicit host root.
    pub fn scoped_stat(&self, root: &str, path: &str) -> io::Result<Option<ScopedMetadata>> {
        self.require_scoped_files()?;
        self.typed(Op::ScopedStat {
            root: root.into(),
            path: path.into(),
        })
    }

    /// Makes one confined directory. `created == false` means it already existed as a directory.
    pub fn scoped_mkdir(&self, root: &str, path: &str) -> io::Result<ScopedMkdirReply> {
        self.require_scoped_files()?;
        self.typed(Op::ScopedMkdir {
            root: root.into(),
            path: path.into(),
        })
    }

    pub fn scoped_image(
        &self,
        root: &str,
        path: &str,
        view: crate::pixels::View,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<(crate::pixels::Frame, FileVersion)> {
        self.scoped_image_after(root, path, view, None, cancel)
    }

    pub fn scoped_image_after(
        &self,
        root: &str,
        path: &str,
        view: crate::pixels::View,
        previous: Option<&crate::pixels::Previous>,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<(crate::pixels::Frame, FileVersion)> {
        self.require_scoped_files()?;
        view.validate()?;
        if !self.can(crate::pixels::CAP) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let previous = previous.filter(|p| {
            p.base.view.zoom == view.zoom
                && match view.zoom {
                    0 => false,
                    1000 => self.can(crate::pixels::PAN_CAP),
                    _ => self.can(crate::pixels::SCALED_PAN_CAP),
                }
        });
        let (channel, reply) = self.open(Op::ScopedImage {
            previous: previous.map(|p| p.base),
            root: root.into(),
            path: path.into(),
            view,
        })?;
        let opened: crate::pixels::Opened =
            serde_json::from_value(reply).map_err(io::Error::other)?;
        let shape = view.shape(opened.source)?;
        let bytes = read_cancellable(&channel, crate::pixels::MAX_WIRE, path, cancel)?;
        let reuse = if opened.reused {
            let old = previous.ok_or(io::ErrorKind::InvalidData)?;
            let overlap = crate::pixels::overlap(old.base, view, opened.version, opened.source)
                .ok_or(io::ErrorKind::InvalidData)?;
            Some((old, overlap))
        } else {
            None
        };
        Ok((crate::pixels::unpack(&bytes, shape, reuse)?, opened.version))
    }

    pub fn scoped_block(
        &self,
        root: &str,
        path: &str,
        offset: u64,
    ) -> io::Result<(Vec<u8>, crate::proto::BlockStamp)> {
        use crate::proto::{BlockOpened, CAN_SCOPED_BLOCK, MEDIA_BLOCK};
        self.require_scoped_files()?;
        if !self.can(CAN_SCOPED_BLOCK) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let (channel, reply) = self.open(Op::ScopedBlock {
            root: root.into(),
            path: path.into(),
            offset,
        })?;
        let opened: BlockOpened = serde_json::from_value(reply).map_err(io::Error::other)?;
        let len = opened.stamp[0]
            .checked_sub(offset)
            .ok_or(io::ErrorKind::InvalidData)?
            .min(MEDIA_BLOCK as u64);
        let data = read_bounded_channel(&channel, len, path)?;
        if data.len() as u64 != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok((data, opened.stamp))
    }

    /// Reads a confined regular file and returns the version of exactly the returned bytes.
    pub fn scoped_read(
        &self,
        root: &str,
        path: &str,
        limit: u64,
    ) -> io::Result<(Vec<u8>, FileVersion)> {
        self.require_scoped_files()?;
        let (channel, reply) = self.open(Op::ScopedRead {
            root: root.into(),
            path: path.into(),
            limit,
        })?;
        let opened: ScopedReadOpened = serde_json::from_value(reply).map_err(io::Error::other)?;
        let data = read_bounded_channel(&channel, limit, path)?;
        if data.len() as u64 != opened.version.size
            || crate::proto::fnv1a(&data) != opened.version.hash
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the scoped read version does not match its bytes",
            ));
        }
        Ok((data, opened.version))
    }

    /// The regular file `path` and its modification time; refused past `limit` bytes.
    pub fn fs_read(&self, path: &str, limit: u64) -> io::Result<(Vec<u8>, Option<u32>)> {
        let (channel, reply) = self.open(Op::FsRead {
            path: path.into(),
            limit,
        })?;
        let mtime = reply
            .get("mtime")
            .and_then(Value::as_u64)
            .and_then(|m| u32::try_from(m).ok());
        let mut data = Vec::new();
        loop {
            match channel.recv()? {
                Some(ChannelEvent::Data(bytes)) => {
                    data.extend_from_slice(&bytes);
                    if data.len() as u64 > limit {
                        let _ = channel.close();
                        return Err(io::Error::new(
                            io::ErrorKind::FileTooLarge,
                            format!("{path} grew past the limit of {limit} bytes"),
                        ));
                    }
                }
                Some(ChannelEvent::Closed(Closed { code: Some(0), .. })) => {
                    return Ok((data, mtime))
                }
                Some(ChannelEvent::Closed(how)) => {
                    return Err(other(how.error.unwrap_or_else(|| "cut off".into())))
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the server went",
                    ))
                }
            }
        }
    }

    /// Replaces `path` with `data` if it is still `base`: the new version, or `Ok(Err(why))`
    /// when it is not (nothing changed then).
    pub fn fs_write(
        &self,
        path: &str,
        base: WriteBase,
        data: &[u8],
    ) -> io::Result<Result<FileVersion, String>> {
        self.write(path, base, data, false)
    }

    /// As [`Client::fs_write`], but into the file itself, where links lead, as an editor on the
    /// same machine does. `Unsupported` from a server that cannot: it would replace the file.
    pub fn fs_write_in_place(
        &self,
        path: &str,
        base: WriteBase,
        data: &[u8],
    ) -> io::Result<Result<FileVersion, String>> {
        if !self.can(CAN_WRITE_IN_PLACE) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the robotou server is too old to write into a file",
            ));
        }
        self.write(path, base, data, true)
    }

    fn write(
        &self,
        path: &str,
        base: WriteBase,
        data: &[u8],
        in_place: bool,
    ) -> io::Result<Result<FileVersion, String>> {
        let (channel, _) = self.open(Op::FsWrite {
            path: path.into(),
            base,
            in_place,
        })?;
        finish_write_channel(&channel, data)
    }

    /// Checked commit to a confined destination. Unknown outcomes are returned as connection
    /// errors; callers must reconcile read-only and must not blindly replay them.
    pub fn scoped_write(
        &self,
        root: &str,
        path: &str,
        base: WriteBase,
        data: &[u8],
    ) -> io::Result<Result<FileVersion, String>> {
        self.require_scoped_files()?;
        let (channel, _) = self.open(Op::ScopedWrite {
            root: root.into(),
            path: path.into(),
            base,
        })?;
        finish_write_channel(&channel, data)
    }

    /// Opens the content-free notice stream for a relay attachment.
    pub fn probe_watch(&self, name: &str, attachment: u64) -> io::Result<(Channel, u64, u64)> {
        if !self.can(CAN_PROBE_ADMISSION) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "probe admission is unavailable",
            ));
        }
        let (channel, reply) = self.open(Op::ProbeWatch {
            name: name.to_string(),
            attachment,
        })?;
        let opened: Opened = serde_json::from_value(reply).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad ProbeWatch reply: {error}"),
            )
        })?;
        Ok((channel, opened.foreign_sequence, opened.foreign_count))
    }

    /// Enqueues a probe and waits only on this dedicated probe connection for its verdict.
    pub fn probe(
        &self,
        name: &str,
        attachment: u64,
        written_bytes: u64,
        foreign_sequence: u64,
        foreign_count: u64,
        bytes: &[u8],
    ) -> io::Result<crate::proto::ProbeVerdict> {
        if !self.can(CAN_PROBE_ADMISSION) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "probe admission is unavailable",
            ));
        }
        let value = self.request(Op::Probe {
            name: name.to_string(),
            attachment,
            written_bytes,
            foreign_sequence,
            foreign_count,
            bytes: bytes.to_vec(),
        })?;
        serde_json::from_value(value).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad probe verdict: {error}"),
            )
        })
    }

    /// Shows the session `name` without requesting shell integration (compatibility API).
    pub fn attach(
        &self,
        name: &str,
        cwd: &str,
        shell: &str,
        rows: u16,
        cols: u16,
    ) -> io::Result<Attached> {
        self.attach_with_options(name, cwd, shell, rows, cols, AttachOptions::default())
    }

    /// Shows a session with optional, capability-gated shell integration.
    pub fn attach_with_options(
        &self,
        name: &str,
        cwd: &str,
        shell: &str,
        rows: u16,
        cols: u16,
        options: AttachOptions,
    ) -> io::Result<Attached> {
        let supported = self.can(CAN_SHELL_INTEGRATION) && self.can(CAN_PROBE_ADMISSION);
        let integration = (supported && options.integration).then_some(ShellIntegrationRequest {
            load_bash_completion: options.load_bash_completion,
            history_exclude: options.history_exclude.clone(),
        });
        let environment = (supported && options.integration)
            .then_some(options.environment)
            .flatten();
        let (channel, reply) = self.terminal_link(name, true)?.open(Op::Attach {
            workspace_root: options
                .workspace_root
                .filter(|_| self.can(crate::proto::CAN_SESSION_WORKSPACES)),
            name: name.to_string(),
            cwd: cwd.to_string(),
            shell: shell.to_string(),
            rows,
            cols,
            integration,
            environment,
            subscribe_integration: supported && options.integration,
            agent_checkpoint: options.agent_checkpoint,
            attachment: options.attachment,
        })?;
        let opened: Opened = serde_json::from_value(reply).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad Attach reply: {error}"),
            )
        })?;
        Ok(Attached::from_opened(channel, opened))
    }
}

fn read_bounded_channel(channel: &Channel, limit: u64, path: &str) -> io::Result<Vec<u8>> {
    read_cancellable(channel, limit, path, &|| false)
}

fn read_cancellable(
    channel: &Channel,
    limit: u64,
    path: &str,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    loop {
        if cancel() {
            let _ = channel.close();
            return Err(io::ErrorKind::Interrupted.into());
        }
        match channel.recv()? {
            Some(ChannelEvent::Data(bytes)) => {
                data.extend_from_slice(&bytes);
                if data.len() as u64 > limit {
                    let _ = channel.close();
                    return Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        format!("{path} grew past the limit of {limit} bytes"),
                    ));
                }
            }
            Some(ChannelEvent::Closed(Closed { code: Some(0), .. })) => return Ok(data),
            Some(ChannelEvent::Closed(how)) => {
                return Err(other(how.error.unwrap_or_else(|| "cut off".into())))
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the server went",
                ))
            }
        }
    }
}

fn finish_write_channel(channel: &Channel, data: &[u8]) -> io::Result<Result<FileVersion, String>> {
    // A failed send is explained by the channel's end, read below. Never reopen or replay here.
    if channel.send(data).is_ok() {
        let _ = channel.close();
    }
    loop {
        match channel.recv()? {
            Some(ChannelEvent::Data(_)) => {}
            Some(ChannelEvent::Closed(how)) => {
                if let Some(why) = how
                    .result
                    .as_ref()
                    .and_then(|r| r.get("conflict"))
                    .and_then(Value::as_str)
                {
                    return Ok(Err(why.to_string()));
                }
                if how.code == Some(0) {
                    let version = how.result.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "the write may have committed but its version acknowledgement is missing",
                        )
                    })?;
                    return serde_json::from_value(version).map(Ok).map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            format!(
                                "the write may have committed but its version acknowledgement is invalid: {error}"
                            ),
                        )
                    });
                }
                return Err(other(how.error.unwrap_or_else(|| "cut off".into())));
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the server went",
                ))
            }
        }
    }
}

/// The error kind of a reply's error code.
fn kind_of(code: &str) -> io::ErrorKind {
    match code {
        "exists" => io::ErrorKind::AlreadyExists,
        "missing" => io::ErrorKind::NotFound,
        "too_large" => io::ErrorKind::FileTooLarge,
        "denied" => io::ErrorKind::PermissionDenied,
        "invalid" => io::ErrorKind::InvalidInput,
        "changed" => io::ErrorKind::InvalidData,
        // A request the server does not know (it is older).
        "unsupported" => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::Other,
    }
}

/// Gives `reply` to the one waiting for it.
fn hand_on(shared: &Shared, reply: Reply, encoded_len: usize) {
    let waiter = lock(&shared.replies).remove(&reply.id);
    match waiter {
        Some(ReplyWaiter::Legacy(waiter)) => {
            // Registered before the reply is handed on, so the channel's first data, which may
            // come right behind it, has somewhere to go.
            for id in reply.opened() {
                let (tx, rx) = channel();
                let window = Arc::new(Window::default());
                lock(&shared.channels).insert(id, ChannelEnd { tx, window });
                lock(&shared.opened).insert(id, rx);
            }
            let _ = waiter.send(reply);
        }
        Some(ReplyWaiter::Deadline(waiter)) => {
            if let Some(ticket) = waiter.upgrade() {
                if encoded_len > MAX_DEADLINE_REPLY {
                    ticket.invalid_data();
                } else {
                    ticket.accept_reply(reply, shared.deadline_runtime.now());
                }
            }
        }
        None => {}
    }
}

#[derive(Clone)]
enum ReplyOwner {
    Legacy,
    Deadline(Arc<TicketState>),
    DeadlineGone,
    Unowned,
    Missing,
}

impl ReplyOwner {
    fn limit(&self, shared: &Shared, id: u64) -> Option<usize> {
        match self {
            ReplyOwner::Legacy => {
                matches!(lock(&shared.replies).get(&id), Some(ReplyWaiter::Legacy(_)))
                    .then_some(MAX_REPLY)
            }
            ReplyOwner::Deadline(ticket) => {
                let registered = matches!(
                    lock(&shared.replies).get(&id),
                    Some(ReplyWaiter::Deadline(waiter))
                        if waiter.ptr_eq(&Arc::downgrade(ticket))
                );
                (registered
                    && ticket.is_pending()
                    && shared.deadline_runtime.now() < ticket.deadline)
                    .then_some(MAX_DEADLINE_REPLY)
            }
            ReplyOwner::DeadlineGone | ReplyOwner::Unowned | ReplyOwner::Missing => None,
        }
    }

    fn is_isolated(&self) -> bool {
        matches!(
            self,
            ReplyOwner::Deadline(_) | ReplyOwner::DeadlineGone | ReplyOwner::Unowned
        )
    }
}

struct PartialReply {
    owner: ReplyOwner,
    body: Vec<u8>,
}

fn classify_reply(shared: &Shared, id: u64) -> ReplyOwner {
    enum Snapshot {
        Legacy,
        Deadline(Weak<TicketState>),
        Missing,
    }
    let snapshot = {
        let replies = lock(&shared.replies);
        match replies.get(&id) {
            Some(ReplyWaiter::Legacy(_)) => Snapshot::Legacy,
            Some(ReplyWaiter::Deadline(waiter)) => Snapshot::Deadline(waiter.clone()),
            None => Snapshot::Missing,
        }
    };
    match snapshot {
        Snapshot::Legacy => ReplyOwner::Legacy,
        Snapshot::Deadline(waiter) => waiter
            .upgrade()
            .map_or(ReplyOwner::DeadlineGone, ReplyOwner::Deadline),
        Snapshot::Missing => {
            shared.deadline_runtime.classification_before_lane();
            let ticket = shared.deadline_lane().and_then(|lane| lane.ticket(id));
            ticket.map_or_else(
                || {
                    if id < shared.next_id.load(Ordering::Acquire) {
                        ReplyOwner::Unowned
                    } else {
                        ReplyOwner::Missing
                    }
                },
                ReplyOwner::Deadline,
            )
        }
    }
}

fn reject_deadline_owner(shared: &Shared, id: u64, owner: &ReplyOwner) -> bool {
    match owner {
        ReplyOwner::Deadline(ticket) => {
            ticket.invalid_data();
            let mut replies = lock(&shared.replies);
            if matches!(
                replies.get(&id),
                Some(ReplyWaiter::Deadline(waiter)) if waiter.ptr_eq(&Arc::downgrade(ticket))
            ) {
                replies.remove(&id);
            }
            true
        }
        ReplyOwner::DeadlineGone | ReplyOwner::Unowned => true,
        ReplyOwner::Legacy | ReplyOwner::Missing => false,
    }
}

fn reject_mismatched_envelope(
    shared: &Shared,
    envelope_id: u64,
    envelope_owner: &ReplyOwner,
    reply_id: u64,
) -> bool {
    if envelope_id == reply_id {
        return false;
    }
    let reply_owner = classify_reply(shared, reply_id);
    if !envelope_owner.is_isolated() && !reply_owner.is_isolated() {
        return false;
    }
    reject_deadline_owner(shared, envelope_id, envelope_owner);
    reject_deadline_owner(shared, reply_id, &reply_owner);
    true
}

/// Reads complete frames without owning the waiters they will answer.
fn read_frames(reads: SyncSender<ReadEvent>, mut reader: Box<dyn Read + Send>) {
    while let Ok(Some(frame)) = read_frame(&mut reader) {
        if reads.send(ReadEvent::Frame(frame)).is_err() {
            return;
        }
    }
    let _ = reads.send(ReadEvent::ReaderEnded);
}

/// Hands frames on until the connection or its write-failure drain ends.
fn read_all(shared: &Shared, reads: Receiver<ReadEvent>) {
    // Long answers on their way, by request. Their owner is fixed by the first envelope.
    let mut parts: HashMap<u64, PartialReply> = HashMap::new();
    let mut write_failed: Option<Instant> = None;
    loop {
        parts.retain(|id, partial| partial.owner.limit(shared, *id).is_some());
        #[cfg(test)]
        shared
            .partial_replies
            .set(parts.values().map(|partial| partial.body.len()).sum());
        if write_failed.is_none() {
            write_failed = shared.write_failure();
        }
        shared.deadline_runtime.reader_between_failure_and_end();
        if write_failed.is_none() && shared.ended.load(Ordering::Acquire) {
            // A failed writer publishes its flag before `ended`; recheck after observing end so
            // that the failed-write drain cannot be mistaken for an explicit shutdown.
            write_failed = shared.write_failure();
            if write_failed.is_none() {
                break;
            }
        }
        let event = if let Some(at) = write_failed {
            let left = FAILED_WRITE_DRAIN.saturating_sub(at.elapsed());
            if left.is_zero() {
                break;
            }
            shared.deadline_runtime.reader_before_receive();
            match reads.recv_timeout(left) {
                Ok(event) => event,
                Err(_) => break,
            }
        } else {
            // Rechecked above under every coalesced wake before blocking again.
            shared.deadline_runtime.reader_before_receive();
            match reads.recv() {
                Ok(event) => event,
                Err(_) => break,
            }
        };
        let frame = match event {
            ReadEvent::Frame(frame) => {
                shared.deadline_runtime.reader_received_frame();
                frame
            }
            ReadEvent::ReaderEnded => break,
            ReadEvent::WriteFailed(at) => {
                write_failed = Some(at);
                continue;
            }
            ReadEvent::DeadlineChanged => {
                shared.deadline_runtime.reader_after_deadline_wake();
                continue;
            }
        };
        match frame.kind {
            Kind::Reply => {
                let reply = match frame.parse::<Reply>() {
                    Ok(reply) => reply,
                    Err(_) => {
                        let id = serde_json::from_slice::<Value>(&frame.body)
                            .ok()
                            .and_then(|value| value.get("id")?.as_u64());
                        if id.is_some_and(|id| {
                            let owner = classify_reply(shared, id);
                            shared.deadline_runtime.reader_after_owner_classified();
                            reject_deadline_owner(shared, id, &owner)
                        }) {
                            continue;
                        }
                        break;
                    }
                };
                hand_on(shared, reply, frame.body.len());
            }
            Kind::Part => {
                let Ok((id, last, bytes)) = frame.parse_part() else {
                    break;
                };
                let owner = parts
                    .get(&id)
                    .map(|partial| partial.owner.clone())
                    .unwrap_or_else(|| classify_reply(shared, id));
                shared.deadline_runtime.reader_after_owner_classified();
                let Some(limit) = owner.limit(shared, id) else {
                    parts.remove(&id);
                    continue;
                };
                let partial = parts.entry(id).or_insert_with(|| PartialReply {
                    owner: owner.clone(),
                    body: Vec::new(),
                });
                let Some(new_len) = partial.body.len().checked_add(bytes.len()) else {
                    if reject_deadline_owner(shared, id, &partial.owner) {
                        parts.remove(&id);
                        continue;
                    }
                    break;
                };
                if new_len > limit {
                    if reject_deadline_owner(shared, id, &partial.owner) {
                        parts.remove(&id);
                        continue;
                    }
                    break;
                }
                partial.body.extend_from_slice(bytes);
                shared.partial_replies.add(bytes.len());
                if last {
                    let partial = parts.remove(&id).expect("part was inserted");
                    shared.partial_replies.remove(partial.body.len());
                    shared.deadline_runtime.reader_before_multipart_validation();
                    let Ok(reply) = serde_json::from_slice::<Reply>(&partial.body) else {
                        if reject_deadline_owner(shared, id, &partial.owner) {
                            continue;
                        }
                        break;
                    };
                    if reject_mismatched_envelope(shared, id, &partial.owner, reply.id) {
                        continue;
                    }
                    hand_on(shared, reply, partial.body.len());
                }
            }
            Kind::Data => {
                let Ok((id, bytes)) = frame.channel() else {
                    break;
                };
                if let Some(end) = lock(&shared.channels).get(&id) {
                    let _ = end.tx.send(ChannelEvent::Data(bytes.to_vec()));
                }
            }
            Kind::Credit => {
                let Ok((id, n)) = frame.parse_credit() else {
                    break;
                };
                if let Some(end) = lock(&shared.channels).get(&id) {
                    shared.deadline_runtime.legacy_before_credit_give();
                    end.window.give(n);
                }
            }
            Kind::Close => {
                let Ok((id, how)) = frame.parse_close() else {
                    break;
                };
                if let Some(end) = lock(&shared.channels).remove(&id) {
                    end.window.close();
                    let _ = end.tx.send(ChannelEvent::Closed(how));
                }
            }
            _ => break,
        }
        if write_failed.is_none() {
            // The failure notice can lose a race with the one queued frame.
            write_failed = shared.write_failure();
        }
    }
    shared.partial_replies.set(0);
    shared.end();
}

/// A channel of a client. Cloning it gives another handle on the same channel.
#[derive(Clone)]
pub struct Channel {
    client: Client,
    id: u32,
    rx: Arc<Mutex<Receiver<ChannelEvent>>>,
    window: Arc<Window>,
}

impl Channel {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The client the channel is on.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Sends `bytes`, waiting while the other end is behind. An error once the channel ended.
    pub fn send(&self, bytes: &[u8]) -> io::Result<()> {
        if self.send_interruptibly(bytes, || true, |_| {})? {
            Ok(())
        } else {
            unreachable!("an unconditional send cannot be interrupted")
        }
    }

    /// Check cancellation while waiting for channel credit and between
    /// chunks. A false return can mean a partial write. The caller must then
    /// abandon the stream, never replay the bytes on another connection.
    pub fn send_interruptibly(
        &self,
        bytes: &[u8],
        mut keep_waiting: impl FnMut() -> bool,
        mut sent: impl FnMut(usize),
    ) -> io::Result<bool> {
        for chunk in bytes.chunks(CHUNK) {
            loop {
                if !keep_waiting() {
                    return Ok(false);
                }
                match self.window.take(chunk.len(), Some(SEND_POLL)) {
                    Taken::Yes => break,
                    Taken::TimedOut => continue,
                    Taken::Closed => return Err(other("the channel ended")),
                }
            }
            self.client.shared.send(&Frame::data(self.id, chunk))?;
            sent(chunk.len());
        }
        Ok(true)
    }

    /// The next data or the end. `None` when the connection ended. Data received is handed back
    /// to the sender as credit.
    pub fn recv(&self) -> io::Result<Option<ChannelEvent>> {
        let event = lock(&self.rx).recv().ok();
        self.received(event)
    }

    /// As [`Channel::recv`], but returns `TimedOut` when nothing arrives within `wait`.
    pub fn recv_timeout(&self, wait: Duration) -> io::Result<Option<ChannelEvent>> {
        let event = self.recv_timeout_uncredited(wait)?;
        self.received(event)
    }

    /// Receives without returning stream credit. A resumable reader uses this and confirms only
    /// bytes it has actually delivered.
    pub fn recv_timeout_uncredited(&self, wait: Duration) -> io::Result<Option<ChannelEvent>> {
        match lock(&self.rx).recv_timeout(wait) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, "no channel data"))
            }
        }
    }

    fn received(&self, event: Option<ChannelEvent>) -> io::Result<Option<ChannelEvent>> {
        if let Some(ChannelEvent::Data(bytes)) = &event {
            let n = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
            let _ = self.client.shared.send(&Frame::credit(self.id, n));
        }
        Ok(event)
    }

    /// Confirms bytes received without automatic credit.
    pub fn confirm(&self, count: usize) -> io::Result<()> {
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        self.client.shared.send(&Frame::credit(self.id, count))
    }

    /// Sends one positioned part of kept-process input. The returned number is the total credit
    /// that proves this part reached the process.
    pub fn send_positioned(&self, position: u64, bytes: &[u8]) -> io::Result<u64> {
        if bytes.len() > CHUNK.saturating_sub(8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a kept process input part is too large",
            ));
        }
        let mut body = Vec::with_capacity(8 + bytes.len());
        body.extend_from_slice(&position.to_be_bytes());
        body.extend_from_slice(bytes);
        if self.window.take(body.len(), None) != Taken::Yes {
            return Err(other("the channel ended"));
        }
        let wanted = self.window.taken();
        self.client.shared.send(&Frame::data(self.id, &body))?;
        Ok(wanted)
    }

    /// Waits for the credit returned after positioned input was written.
    pub fn wait_credited(&self, wanted: u64, wait: Duration) -> Taken {
        self.window.wait_credited(wanted, wait)
    }

    /// Ends the channel from this side.
    pub fn close(&self) -> io::Result<()> {
        self.client
            .shared
            .send(&Frame::close(self.id, &Closed::default()))
    }

    /// Ends the local reader too; this kind of channel gets no close answer from the server.
    fn close_locally(&self) -> io::Result<()> {
        self.client.shared.forget_channel(self.id);
        self.close()
    }
}

/// Everything a channel carries until it closes, and how it closed. An error when the connection
/// ended first.
fn read_to_end(channel: &Channel) -> io::Result<(Vec<u8>, Closed)> {
    let mut bytes = Vec::new();
    loop {
        match channel.recv()? {
            Some(ChannelEvent::Data(data)) => bytes.extend_from_slice(&data),
            Some(ChannelEvent::Closed(how)) => return Ok((bytes, how)),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the server went",
                ))
            }
        }
    }
}

/// One attachment to a process kept by the server.
#[derive(Clone)]
pub struct KeptProcess {
    /// Unguessable id needed to take the process over or stop it.
    pub process: String,
    pub channel: Channel,
    pub stderr: Channel,
    /// Input bytes that reached the process.
    pub input: u64,
    /// First stdout byte this attachment sends.
    pub stdout: u64,
    /// First stderr byte this attachment sends.
    pub errors: u64,
}

/// A program started with [`Client::spawn`]: its input and output on `channel`, its errors on
/// `stderr`. Cloning it gives another handle on the same program.
#[derive(Clone)]
pub struct Process {
    pub channel: Channel,
    pub stderr: Channel,
}

impl Process {
    /// Gives the program `input` and waits for its end and all it says, at most `timeout`; then it
    /// is stopped, and the error is `TimedOut`.
    pub fn finish(&self, input: &[u8], timeout: Duration) -> io::Result<Ran> {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let (process, done, timed_out) =
                (self.clone(), Arc::clone(&done), Arc::clone(&timed_out));
            std::thread::spawn(move || {
                let since = Instant::now();
                while since.elapsed() < timeout {
                    if done.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if !done.load(Ordering::Relaxed) {
                    timed_out.store(true, Ordering::Relaxed);
                    let _ = process.signal(Signal::Kill);
                }
            });
        }
        let errors = {
            let stderr = self.stderr.clone();
            std::thread::spawn(move || read_to_end(&stderr).map(|(bytes, _)| bytes))
        };
        if self.channel.send(input).is_ok() {
            let _ = self.channel.close();
        }
        let read = read_to_end(&self.channel);
        let errors = errors.join().unwrap_or_else(|_| Ok(Vec::new()));
        // Also when the connection ended: the thread above would wait on for all of `timeout`.
        done.store(true, Ordering::Relaxed);
        let ((stdout, how), stderr) = (read?, errors?);
        if timed_out.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        Ok(Ran {
            code: how.code,
            stdout,
            stderr,
            error: how.error,
        })
    }

    /// Stops the program as `signal` says.
    pub fn signal(&self, signal: Signal) -> io::Result<()> {
        self.channel
            .client
            .request(Op::Signal {
                channel: self.channel.id,
                signal,
            })
            .map(drop)
    }
}

/// How a program run with [`Client::run`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    /// Its exit code; `None` when it was stopped by a signal.
    pub code: Option<u32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// What stopped it, when no code.
    pub error: Option<String>,
}

/// What an attached session sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Output(Vec<u8>),
    Exited(u32),
    /// Another client took the session for itself ([`Client::detach_others`]).
    Detached,
}

/// Optional behavior for a newly created attachment. Older servers ignore it client-side.
#[derive(Debug, Clone)]
pub struct AttachOptions {
    /// Host-native root, independent of the initial and current shell directory.
    pub workspace_root: Option<String>,
    /// Only internal terminal panes, not raw terminals, may request a checkpoint.
    pub agent_checkpoint: bool,
    pub integration: bool,
    pub load_bash_completion: bool,
    pub history_exclude: Vec<String>,
    pub environment: Option<Environment>,
    pub attachment: Option<u64>,
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self {
            workspace_root: None,
            agent_checkpoint: false,
            integration: false,
            load_bash_completion: true,
            history_exclude: Vec::new(),
            environment: None,
            attachment: None,
        }
    }
}

/// A session shown on a channel. Cloning it gives another handle on it, so one thread can read
/// while others write.
#[derive(Clone)]
pub struct Attached {
    channel: Channel,
    created: bool,
    snapshot_bytes: Option<u64>,
    integration: Option<robotou_core::shell_integration::IntegrationMetadata>,
    attachment: Option<u64>,
    foreign_sequence: u64,
    foreign_count: u64,
}

impl Attached {
    fn from_opened(channel: Channel, opened: Opened) -> Self {
        Self {
            channel,
            created: opened.created,
            snapshot_bytes: opened.snapshot_bytes,
            integration: opened.integration,
            attachment: opened.attachment,
            foreign_sequence: opened.foreign_sequence,
            foreign_count: opened.foreign_count,
        }
    }

    /// Whether this attachment made the session rather than finding it already running.
    pub fn created(&self) -> bool {
        self.created
    }

    /// Bytes in the initial screen snapshot, when the server reports its boundary.
    pub fn snapshot_bytes(&self) -> Option<u64> {
        self.snapshot_bytes
    }

    /// Text-free state retained by an integration-aware server.
    pub fn integration(&self) -> Option<&robotou_core::shell_integration::IntegrationMetadata> {
        self.integration.as_ref()
    }

    /// Types `bytes` into the session.
    pub fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.channel.send(bytes)
    }

    pub fn attachment_id(&self) -> Option<u64> {
        self.attachment
    }

    pub fn foreign_sequence(&self) -> u64 {
        self.foreign_sequence
    }

    pub fn foreign_count(&self) -> u64 {
        self.foreign_count
    }

    /// Types while `keep_waiting` permits waiting for flow-control credit. Returns false when
    /// the wait was stopped before all bytes were sent.
    #[doc(hidden)]
    pub fn input_interruptibly(
        &self,
        bytes: &[u8],
        keep_waiting: impl FnMut() -> bool,
        sent: impl FnMut(usize),
    ) -> io::Result<bool> {
        self.channel.send_interruptibly(bytes, keep_waiting, sent)
    }

    /// Tells the session its new size.
    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        self.channel.client.notify(Op::Resize {
            channel: self.channel.id,
            rows,
            cols,
        })
    }

    /// Stops showing the session; it keeps running.
    pub fn detach(&self) {
        let _ = self.channel.close_locally();
    }

    /// The next output or the session's end. `None` when the server went away or stopped
    /// showing it.
    pub fn next(&self) -> io::Result<Option<Incoming>> {
        self.next_event(self.channel.recv()?)
    }

    /// As [`Attached::next`], with a real receive deadline.
    pub fn next_timeout(&self, wait: Duration) -> io::Result<Option<Incoming>> {
        self.next_event(self.channel.recv_timeout(wait)?)
    }

    fn next_event(&self, event: Option<ChannelEvent>) -> io::Result<Option<Incoming>> {
        Ok(match event {
            Some(ChannelEvent::Data(bytes)) => Some(Incoming::Output(bytes)),
            Some(ChannelEvent::Closed(Closed {
                code: Some(code), ..
            })) => Some(Incoming::Exited(code)),
            Some(ChannelEvent::Closed(Closed {
                error: Some(why), ..
            })) if why == crate::proto::DETACHED => Some(Incoming::Detached),
            Some(ChannelEvent::Closed(_)) | None => None,
        })
    }
}

/// Connects to a server at `place`, where none answers, starting it with `start`. One that is just
/// stopping still holds the place, and a server started then goes at once, taking that one for
/// serving: so it is started when the place is free, and again when nothing came of it.
pub(crate) fn start_and_connect(
    place: &Place,
    start: impl Fn() -> io::Result<()>,
) -> io::Result<Client> {
    let since = Instant::now();
    let mut started: Option<Instant> = None;
    loop {
        if started.is_none_or(|at| at.elapsed() > START_AGAIN) && !crate::daemon::holds(place) {
            start()?;
            started = Some(Instant::now());
        }
        match Client::connect(place) {
            Err(e) if no_server(&e) && since.elapsed() < START_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Starts `exe server run --dir <place>` apart from this process and its terminal, so it
/// outlives both.
pub(crate) fn start(place: &Place, exe: &Path) -> io::Result<()> {
    let args = [
        "server".to_string(),
        "run".to_string(),
        "--dir".to_string(),
        place.dir().to_string_lossy().into_owned(),
    ];
    start_apart(exe, &args, None)
}

/// Starts `exe args` apart from this process and its terminal (a session of its own on Unix, a
/// detached process on Windows), so it outlives both: the server, and the keepers of jobs.
pub(crate) fn start_apart(
    exe: &Path,
    args: &[String],
    environment: Option<&Environment>,
) -> io::Result<()> {
    let mut command = Command::new(exe);
    if let Some(whole) = environment {
        command.env_clear().envs(&whole.0);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // A session of its own, without a controlling terminal: the hangup of the terminal it
        // was started from does not reach it.
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        keep_standard_handles();
        // Out of robotou's job too where that is allowed, so closing robotou spares it.
        command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Ok(_) => Ok(()),
            Err(_) => {
                command.creation_flags(flags);
                command.spawn().map(drop)
            }
        }
    }
}

/// Windows hands every inheritable handle to a child, even one started with null streams. A
/// process that outlives this one would keep the pipe of our caller open, and a caller reading to
/// its end would wait for that process. Children given our streams on purpose get duplicates.
#[cfg(windows)]
fn keep_standard_handles() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: clears one flag of a handle this process owns. A missing or invalid handle only
        // makes the call fail, and then there is nothing to inherit.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Closes its channel when dropped.
struct CloseOnDrop(Channel);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "gone"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn welcome() -> Welcome {
        Welcome {
            commit: None,
            can: Vec::new(),
            version: VERSION,
            server: String::new(),
            error: None,
            info: None,
        }
    }

    fn client_with_gone_writer(reader: impl Read + Send + 'static) -> Client {
        Client::start(Box::new(reader), Box::new(Gone), welcome(), None)
    }

    #[derive(Clone, Default)]
    struct RecordingWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ReleaseHook(Option<SyncSender<()>>);

    impl ReleaseHook {
        fn release(&mut self) {
            if let Some(release) = self.0.take() {
                let _ = release.send(());
            }
        }
    }

    impl Drop for ReleaseHook {
        fn drop(&mut self) {
            self.release();
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RacePhase {
        ChannelsContended,
        Returned,
    }

    #[test]
    fn concurrent_detach_cannot_return_before_the_removed_window_closes() {
        let (client_in, _server_out) = std::io::pipe().unwrap();
        let writer = RecordingWriter::default();
        let written = Arc::clone(&writer.0);
        let (parked_tx, parked_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel(1);
        let release_rx = Mutex::new(release_rx);
        let (phase_tx, phase_rx) = channel();
        let contended_tx = phase_tx.clone();
        let runtime = DeadlineRuntime::default()
            .with_legacy_channel_hooks(Arc::new(|| {}), Arc::new(|| {}))
            .with_channels_contended_hook(Arc::new(move || {
                let _ = contended_tx.send(RacePhase::ChannelsContended);
            }));
        let client = Client::start_with_deadline_runtime(
            Box::new(client_in),
            Box::new(writer),
            welcome(),
            None,
            runtime,
        );
        let (tx, rx) = channel();
        let window = Arc::new(Window::with_test_hooks(
            Arc::new(move || {
                let _ = parked_tx.send(());
                let _ = lock(&release_rx).recv();
            }),
            Arc::new(|| {}),
            Arc::new(|| {}),
        ));
        lock(&client.shared.channels).insert(
            41,
            ChannelEnd {
                tx,
                window: Arc::clone(&window),
            },
        );
        let attached = Attached {
            channel: Channel {
                client,
                id: 41,
                rx: Arc::new(Mutex::new(rx)),
                window,
            },
            created: false,
            snapshot_bytes: None,
            integration: None,
            attachment: None,
            foreign_sequence: 0,
            foreign_count: 0,
        };
        let mut release = ReleaseHook(Some(release_tx));

        let first_detach = {
            let attached = attached.clone();
            std::thread::spawn(move || attached.detach())
        };
        parked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let channels_was_held = attached.channel.client.shared.channels.try_lock().is_err();
        let second_detach = {
            let attached = attached.clone();
            std::thread::spawn(move || {
                attached.detach();
                let _ = phase_tx.send(RacePhase::Returned);
            })
        };
        match phase_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            RacePhase::ChannelsContended => {
                release.release();
                assert_eq!(
                    phase_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                    RacePhase::Returned
                );
            }
            RacePhase::Returned => {}
        }

        let input_failed = attached.input(b"must-not-be-data").is_err();
        let _writer = lock(&attached.channel.client.shared.writer);
        let bytes = lock(&written).clone();
        let mut frames = std::io::Cursor::new(bytes);
        let mut wrote_data = false;
        while let Some(frame) = read_frame(&mut frames).unwrap() {
            wrote_data |= frame.kind == Kind::Data;
        }
        drop(_writer);

        release.release();
        first_detach.join().unwrap();
        second_detach.join().unwrap();
        assert!(
            input_failed,
            "input succeeded when the second detach returned"
        );
        assert!(
            !wrote_data,
            "Data was written when the second detach returned"
        );
        assert!(channels_was_held);
    }

    #[test]
    fn shutdown_and_incoming_credit_have_one_ordered_window_boundary() {
        let (client_in, mut server_out) = std::io::pipe().unwrap();
        let (parked_tx, parked_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel(1);
        let release_rx = Mutex::new(release_rx);
        let (give_done_tx, give_done_rx) = sync_channel(1);
        let (phase_tx, phase_rx) = channel();
        let contended_tx = phase_tx.clone();
        let runtime = DeadlineRuntime::default()
            .with_legacy_channel_hooks(Arc::new(|| {}), Arc::new(|| {}))
            .with_channels_contended_hook(Arc::new(move || {
                let _ = contended_tx.send(RacePhase::ChannelsContended);
            }));
        let client = Client::start_with_deadline_runtime(
            Box::new(client_in),
            Box::new(io::sink()),
            welcome(),
            None,
            runtime,
        );
        let (tx, rx) = channel();
        let window = Arc::new(Window::with_test_hooks(
            Arc::new(|| {}),
            Arc::new(move || {
                let _ = parked_tx.send(());
                let _ = lock(&release_rx).recv();
            }),
            Arc::new(move || {
                let _ = give_done_tx.send(());
            }),
        ));
        lock(&client.shared.channels).insert(
            42,
            ChannelEnd {
                tx,
                window: Arc::clone(&window),
            },
        );
        let channel = Channel {
            client: client.clone(),
            id: 42,
            rx: Arc::new(Mutex::new(rx)),
            window,
        };
        let mut release = ReleaseHook(Some(release_tx));

        write_frame(&mut server_out, &Frame::credit(42, 1)).unwrap();
        parked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let channels_was_held = client.shared.channels.try_lock().is_err();
        let mut shutdown = Some(std::thread::spawn(move || {
            client.shutdown();
            let _ = phase_tx.send(RacePhase::Returned);
        }));
        match phase_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            RacePhase::ChannelsContended => {
                release.release();
                shutdown.take().unwrap().join().unwrap();
            }
            RacePhase::Returned => {}
        }

        let before = channel.wait_credited(1, Duration::from_millis(1));
        release.release();
        give_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the parked Credit was not applied");
        if let Some(shutdown) = shutdown {
            shutdown.join().unwrap();
        }
        let after = channel.wait_credited(1, Duration::from_millis(1));

        assert_eq!(
            before, after,
            "wait_credited changed after shutdown returned"
        );
        assert!(channels_was_held);
    }

    #[test]
    fn a_failed_write_ends_the_client_before_its_reader_notices() {
        let (reader, keep_open) = std::io::pipe().unwrap();
        let client = client_with_gone_writer(reader);

        assert!(client.request(Op::Info).is_err());
        assert!(client.is_closed());
        assert_eq!(
            client.notify(Op::Info).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        drop(keep_open);
    }

    #[cfg(unix)]
    #[test]
    fn a_pending_request_is_released_after_the_write_half_fails() {
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;

        let (socket, mut server) = UnixStream::pair().unwrap();
        write_frame(
            &mut server,
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    can: Vec::new(),
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                },
            ),
        )
        .unwrap();
        let client = Client::over(socket.try_clone().unwrap(), socket).unwrap();
        assert_eq!(read_frame(&mut server).unwrap().unwrap().kind, Kind::Hello);

        let (tx, rx) = channel();
        let requester = client.clone();
        let worker = std::thread::spawn(move || tx.send(requester.request(Op::Info)).unwrap());
        assert_eq!(
            read_frame(&mut server).unwrap().unwrap().kind,
            Kind::Request
        );
        server.shutdown(Shutdown::Read).unwrap();
        assert_eq!(
            client.notify(Op::Info).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        let before_eof = rx.recv_timeout(Duration::from_secs(1));
        drop(server);
        if before_eof.is_err() {
            assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        }
        worker.join().unwrap();
        let reply = before_eof.expect("the pending request waited for read EOF");
        assert_eq!(reply.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn a_close_on_its_way_is_handed_on_after_a_credit_write_fails() {
        let (reader, mut server) = std::io::pipe().unwrap();
        let client = client_with_gone_writer(reader);
        let (tx, rx) = channel();
        let window = Arc::new(Window::default());
        lock(&client.shared.channels).insert(
            7,
            ChannelEnd {
                tx,
                window: Arc::clone(&window),
            },
        );
        let channel = Channel {
            client: client.clone(),
            id: 7,
            rx: Arc::new(Mutex::new(rx)),
            window,
        };

        write_frame(&mut server, &Frame::data(7, b"before")).unwrap();
        assert_eq!(
            channel.recv().unwrap(),
            Some(ChannelEvent::Data(b"before".to_vec()))
        );
        assert!(client.is_closed());
        let closed = Closed {
            code: Some(0),
            ..Closed::default()
        };
        write_frame(&mut server, &Frame::close(7, &closed)).unwrap();
        drop(server);
        assert_eq!(channel.recv().unwrap(), Some(ChannelEvent::Closed(closed)));
    }
}
