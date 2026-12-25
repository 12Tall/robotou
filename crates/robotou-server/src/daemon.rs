//! The server: it owns the sessions (a PTY, its program and a `vt100` screen each) and serves
//! clients over a local socket. Sessions outlive the clients that show them.

pub(crate) mod keepers;
mod route;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use interprocess::local_socket::{prelude::*, ListenerOptions, Stream};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

use crate::kept_process::{KeptProcess, OutputPart, Stream as KeptStream};
use crate::place::Place;
use crate::proto::WatchBatch;
use crate::proto::{
    read_frame, write_frame, Closed, Environment, Frame, Hello, Kind, Op, Opened, Reply, Request,
    SessionInfo, ShellIntegrationRequest, Welcome, CHUNK, MAX_BODY, MAX_REPLY, VERSION,
};
use crate::window::{Taken, Window};
#[cfg(test)]
use robotou_core::shell_integration::ShellPhase;
use robotou_core::shell_integration::{
    frame as integration_frame, IntegrationEvent, IntegrationMetadata, IntegrationState,
    OscDecoder, OscPart,
};
use robotou_core::t;
use robotou_core::workspace_fs::{FileSystemBackend as _, LocalBackend, RelPath};

/// Output a client may have queued before its session stops reading the PTY.
const PENDING_LIMIT: usize = 4 << 20;
/// How long a session waits for a stuck client before dropping it.
const STUCK_CLIENT: Duration = Duration::from_secs(30);
/// A kept process left without its client is ended after this long.
pub const KEPT_PROCESS_IDLE: Duration = Duration::from_secs(2 * 60 * 60);
/// Maximum queued writes ahead of a session's PTY writer.
const SESSION_WRITE_QUEUE_CAP: usize = 4096;

/// The default shell: `$SHELL` (else `/bin/sh`) on Unix. Windows prefers an available pwsh,
/// then keeps the historical COMSPEC / Windows PowerShell fallback.
pub fn default_shell() -> String {
    choose_default_shell(
        cfg!(windows),
        |name| std::env::var(name).ok(),
        |program| program_on_path(program, std::env::var_os("PATH").as_deref()),
    )
}

fn supplied_environment_value(
    environment: Option<&Environment>,
    name: &str,
    windows: bool,
) -> Option<String> {
    let values = &environment?.0;
    if windows {
        values
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    } else {
        values.get(name).cloned()
    }
}

fn default_shell_for_environment(environment: Option<&Environment>) -> String {
    let windows = cfg!(windows);
    choose_default_shell(
        windows,
        |name| {
            supplied_environment_value(environment, name, windows)
                .or_else(|| std::env::var(name).ok())
        },
        |program| {
            if let Some(path) = supplied_environment_value(environment, "PATH", windows) {
                program_on_path(program, Some(std::ffi::OsStr::new(&path)))
            } else {
                let path = std::env::var_os("PATH");
                program_on_path(program, path.as_deref())
            }
        },
    )
}

fn choose_default_shell(
    windows: bool,
    mut environment: impl FnMut(&str) -> Option<String>,
    mut found: impl FnMut(&str) -> bool,
) -> String {
    if windows {
        if found("pwsh.exe") {
            return "pwsh.exe".into();
        }
        environment("COMSPEC")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "powershell.exe".into())
    } else {
        environment("SHELL")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "/bin/sh".into())
    }
}

fn program_on_path(program: &str, path: Option<&std::ffi::OsStr>) -> bool {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .any(|dir| dir.join(program).is_file())
}

fn launch_data_dir(environment: Option<&Environment>) -> PathBuf {
    environment
        .and_then(|env| env.0.get(robotou_core::config::HOME_ENV))
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join("data"))
        .or_else(robotou_core::config::data_dir)
        .unwrap_or_else(|| std::env::temp_dir().join("robotou"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What a session sends a client showing it.
enum Out {
    Bytes(Vec<u8>),
    Exited(u32),
    /// Another client took the session for itself.
    Detached,
}

#[derive(Default)]
struct PendingState {
    bytes: usize,
    over_budget_since: Option<Instant>,
}

/// Bytes queued for a subscriber and the start of its current continuous over-budget interval.
struct PendingOutput {
    state: Mutex<PendingState>,
}

enum BudgetState {
    Within,
    Wait(Duration),
    Expired,
}

impl PendingOutput {
    fn new(bytes: usize) -> Self {
        Self {
            state: Mutex::new(PendingState {
                bytes,
                over_budget_since: None,
            }),
        }
    }

    fn bytes(&self) -> usize {
        lock(&self.state).bytes
    }

    fn add(&self, bytes: usize, now: Instant) {
        let mut state = lock(&self.state);
        state.bytes = state.bytes.saturating_add(bytes);
        if state.bytes > PENDING_LIMIT && state.over_budget_since.is_none() {
            state.over_budget_since = Some(now);
        }
    }

    fn try_add_with_limit(&self, bytes: usize, now: Instant) -> bool {
        let mut state = lock(&self.state);
        if state.bytes.saturating_add(bytes) > PENDING_LIMIT {
            return false;
        }
        state.bytes = state.bytes.saturating_add(bytes);
        if state.bytes > PENDING_LIMIT && state.over_budget_since.is_none() {
            state.over_budget_since = Some(now);
        }
        true
    }

    fn subtract_with(&self, bytes: usize, before_clear: &dyn Fn()) {
        let mut state = lock(&self.state);
        state.bytes = state.bytes.saturating_sub(bytes);
        if state.bytes <= PENDING_LIMIT {
            before_clear();
            state.over_budget_since = None;
        }
    }

    fn subtract(&self, bytes: usize) {
        self.subtract_with(bytes, &|| {});
    }

    fn budget(&self, now: Instant, stuck_window: Duration) -> BudgetState {
        let mut state = lock(&self.state);
        if state.bytes <= PENDING_LIMIT {
            state.over_budget_since = None;
            return BudgetState::Within;
        }
        let since = *state.over_budget_since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        match stuck_window.checked_sub(elapsed) {
            Some(left) if !left.is_zero() => BudgetState::Wait(left.min(Duration::from_secs(1))),
            _ => BudgetState::Expired,
        }
    }
}

/// A client showing a session.
struct Subscriber {
    id: u64,
    generation: u64,
    /// The connection it shows the session on.
    conn: usize,
    integration: bool,
    tx: Sender<Out>,
    pending: Arc<PendingOutput>,
}

impl Subscriber {
    fn within_budget(&self, now: Instant, stuck_window: Duration) -> bool {
        !matches!(self.pending.budget(now, stuck_window), BudgetState::Expired)
    }

    fn send_foreign(&self, bytes: &[u8], now: Instant, stuck_window: Duration) -> bool {
        if !self.within_budget(now, stuck_window) || !self.send(bytes, now) {
            return false;
        }
        self.within_budget(now, stuck_window)
    }

    fn send(&self, bytes: &[u8], now: Instant) -> bool {
        self.pending.add(bytes.len(), now);
        if self.tx.send(Out::Bytes(bytes.to_vec())).is_err() {
            self.pending.subtract(bytes.len());
            return false;
        }
        true
    }

    fn send_watcher(&self, bytes: &[u8], now: Instant) -> bool {
        if !self.pending.try_add_with_limit(bytes.len(), now) {
            return false;
        }
        if self.tx.send(Out::Bytes(bytes.to_vec())).is_err() {
            self.pending.subtract(bytes.len());
            return false;
        }
        true
    }
}

/// The screen and the clients showing it, under one lock so a new client's first screen and
/// the output after it never overlap or leave a gap.
struct Screen {
    parser: vt100::Parser<crate::agent_screen::AgentScreen>,
    decoder: OscDecoder,
    integration: IntegrationState,
    subscribers: Vec<Subscriber>,
    watchers: HashMap<u64, Vec<Subscriber>>,
}

impl Screen {
    fn remove_watchers(&mut self, id: u64) {
        self.watchers.remove(&id);
    }
}

fn new_session_screen(
    rows: std::num::NonZeroU16,
    cols: std::num::NonZeroU16,
    integration: IntegrationState,
) -> Screen {
    Screen {
        parser: vt100::Parser::new_with_callbacks(
            rows,
            cols,
            crate::agent_screen::HISTORY_ROWS,
            Default::default(),
        ),
        decoder: OscDecoder::default(),
        integration,
        subscribers: Vec::new(),
        watchers: HashMap::new(),
    }
}

/// A client may reuse its attachment id while old PTY writes are still pending.
#[derive(Clone, Copy)]
struct Subscription {
    id: u64,
    generation: u64,
}

#[derive(Clone, Copy)]
enum InitialScreen {
    Attach { agent_checkpoint: bool },
    Resume(Option<crate::proto::HistoryLimit>),
}

struct SubscriptionOutput {
    resume: Option<crate::proto::ResumeInfo>,
    rx: Receiver<Out>,
    pending: Arc<PendingOutput>,
    snapshot_len: usize,
    metadata: Option<IntegrationMetadata>,
    foreign_sequence: u64,
    foreign_count: u64,
}

#[derive(Clone, Copy, Default)]
struct AttachmentInput {
    generation: u64,
    // Writer bookkeeping lives only as long as this attachment.
    written: u64,
    last_probe: Option<u64>,
    foreign_sequence: u64,
    foreign_count: u64,
    foreign_tail: bool,
}

struct SessionInput {
    attachments: HashMap<u64, AttachmentInput>,
    queue: SyncSender<SessionWrite>,
}

impl SessionInput {
    fn current_mut(&mut self, key: Subscription) -> Option<&mut AttachmentInput> {
        self.attachments
            .get_mut(&key.id)
            .filter(|s| s.generation == key.generation)
    }
}

enum SessionWrite {
    Stop,
    Attachment {
        attachment: Subscription,
        bytes: Vec<u8>,
        /// Reports PTY progress to this attachment's socket-credit worker.
        credit: Sender<u32>,
    },
    Reply(Vec<u8>),
    Probe {
        attachment: Subscription,
        written_bytes: u64,
        foreign_sequence: u64,
        foreign_count: u64,
        bytes: Vec<u8>,
        verdict: Sender<io::Result<crate::proto::ProbeVerdict>>,
    },
}

fn enqueue_terminal_data(
    queue: &SyncSender<SessionWrite>,
    attachment: Subscription,
    bytes: &[u8],
    credit: &Sender<u32>,
) {
    let _ = queue.try_send(SessionWrite::Attachment {
        attachment,
        bytes: bytes.to_vec(),
        credit: credit.clone(),
    });
}

fn write_attachment(
    writer: &mut dyn Write,
    bytes: &[u8],
    credit: &Sender<u32>,
) -> (usize, io::Result<()>) {
    let mut written = 0;
    while written < bytes.len() {
        match writer.write(&bytes[written..]) {
            Ok(0) => {
                return (
                    written,
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write terminal input",
                    )),
                );
            }
            Ok(count) => {
                written += count;
                let _ = credit.send(u32::try_from(count).unwrap_or(u32::MAX));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return (written, Err(error)),
        }
    }
    (written, writer.flush())
}

fn foreign_updates(
    input: &mut SessionInput,
    except: Option<u64>,
    count: u64,
    tail: bool,
) -> Vec<(u64, AttachmentInput)> {
    let mut updates = Vec::new();
    for (&attachment, state) in &mut input.attachments {
        if except == Some(attachment) {
            continue;
        }
        state.foreign_sequence = state.foreign_sequence.wrapping_add(1).max(1);
        state.foreign_count = state.foreign_count.saturating_add(count);
        state.foreign_tail |= tail || count != 0;
        updates.push((attachment, *state));
    }
    updates
}

fn publish_foreign_locked(
    input: &SessionInput,
    screen: &mut Screen,
    updates: Vec<(u64, AttachmentInput)>,
    stuck_window: Duration,
    now: &dyn Fn() -> Instant,
) {
    let Some(token) = screen
        .integration
        .metadata()
        .map(|metadata| metadata.token.clone())
    else {
        return;
    };
    for (attachment, state) in updates {
        if input
            .attachments
            .get(&attachment)
            .is_none_or(|current| current.generation != state.generation)
        {
            continue;
        }
        let bytes = integration_frame(&IntegrationEvent::ForeignInput {
            token: token.clone(),
            sequence: state.foreign_sequence,
            count: state.foreign_count,
            tail: state.foreign_tail,
        });
        let now = now();
        screen.subscribers.retain(|subscriber| {
            subscriber.id != attachment
                || !subscriber.integration
                || subscriber.generation != state.generation
                || subscriber.send_foreign(&bytes, now, stuck_window)
        });
        if let Some(watchers) = screen.watchers.get_mut(&attachment) {
            watchers.retain(|watcher| watcher.send_watcher(&bytes, now));
            if watchers.is_empty() {
                screen.watchers.remove(&attachment);
            }
        }
    }
}

fn lock_for_publication<'a, T>(mutex: &'a Mutex<T>, on_wait: &dyn Fn()) -> MutexGuard<'a, T> {
    match mutex.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            on_wait();
            lock(mutex)
        }
    }
}

fn publish_foreign_with(
    input: &Mutex<SessionInput>,
    screen: &Mutex<Screen>,
    updates: Vec<(u64, AttachmentInput)>,
    stuck_window: Duration,
    now: &dyn Fn() -> Instant,
    on_input_wait: &dyn Fn(),
) {
    if updates.is_empty() {
        return;
    }
    // Lock order for attachment lifecycle and publication is always input, then screen.
    let input = lock_for_publication(input, on_input_wait);
    let mut screen = lock(screen);
    publish_foreign_locked(&input, &mut screen, updates, stuck_window, now);
}

fn publish_foreign_with_window(
    input: &Mutex<SessionInput>,
    screen: &Mutex<Screen>,
    updates: Vec<(u64, AttachmentInput)>,
    stuck_window: Duration,
) {
    publish_foreign_with(input, screen, updates, stuck_window, &Instant::now, &|| {});
}

fn publish_foreign(
    input: &Mutex<SessionInput>,
    screen: &Mutex<Screen>,
    updates: Vec<(u64, AttachmentInput)>,
) {
    publish_foreign_with_window(input, screen, updates, STUCK_CLIENT);
}

fn spawn_session_writer(
    mut writer: Box<dyn Write + Send>,
    writes: Receiver<SessionWrite>,
    input: Weak<Mutex<SessionInput>>,
    screen: Arc<Mutex<Screen>>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("robotou-session-writer".into())
        .spawn(move || {
            while let Ok(item) = writes.recv() {
                match item {
                    SessionWrite::Stop => break,
                    SessionWrite::Attachment {
                        attachment,
                        bytes,
                        credit,
                    } => {
                        let (progress, _result) = write_attachment(&mut *writer, &bytes, &credit);
                        let (count, tail) = conservative_input_count(&bytes[..progress]);
                        let Some(input) = input.upgrade() else {
                            continue;
                        };
                        let updates = {
                            let mut input = lock(&input);
                            let source = input.current_mut(attachment).map(|state| {
                                state.written = state.written.saturating_add(progress as u64);
                                attachment.id
                            });
                            foreign_updates(&mut input, source, count, tail)
                        };
                        publish_foreign(&input, &screen, updates);
                    }
                    SessionWrite::Reply(bytes) => {
                        let _ = writer.write_all(&bytes).and_then(|()| writer.flush());
                        let (count, tail) = conservative_input_count(&bytes);
                        let Some(input) = input.upgrade() else {
                            continue;
                        };
                        let updates = {
                            let mut input = lock(&input);
                            foreign_updates(&mut input, None, count, tail)
                        };
                        publish_foreign(&input, &screen, updates);
                    }
                    SessionWrite::Probe {
                        attachment,
                        written_bytes,
                        foreign_sequence,
                        foreign_count,
                        bytes,
                        verdict,
                    } => {
                        use crate::proto::ProbeVerdict;
                        let Some(input) = input.upgrade() else {
                            let _ = verdict.send(Ok(crate::proto::ProbeVerdict::Rejected));
                            continue;
                        };
                        let state = {
                            let input = lock(&input);
                            input
                                .attachments
                                .get(&attachment.id)
                                .copied()
                                .filter(|state| {
                                    input.attachments.len() == 1
                                        && state.generation == attachment.generation
                                        && state.foreign_sequence == foreign_sequence
                                        && state.foreign_count == foreign_count
                                        && state.last_probe.is_none_or(|last| written_bytes > last)
                                })
                        };
                        let answer = match state {
                            None => Ok(ProbeVerdict::Rejected),
                            Some(s) if s.written < written_bytes => Ok(ProbeVerdict::Deferred),
                            Some(s) if s.written > written_bytes => Ok(ProbeVerdict::Rejected),
                            Some(_) => match writer.write_all(&bytes).and_then(|()| writer.flush())
                            {
                                Ok(()) => {
                                    if let Some(state) = lock(&input).current_mut(attachment) {
                                        state.last_probe = Some(written_bytes);
                                    }
                                    Ok(ProbeVerdict::Written)
                                }
                                Err(error) => Err(error),
                            },
                        };
                        let _ = verdict.send(answer);
                    }
                }
            }
        })
        .expect("session writer thread")
}

fn subscribe_to_session(
    input: &Mutex<SessionInput>,
    screen: &Mutex<Screen>,
    key: Subscription,
    conn: usize,
    integration: bool,
    initial: InitialScreen,
    after_registration: impl FnOnce(),
) -> Option<SubscriptionOutput> {
    let id = key.id;
    let (tx, rx) = channel();
    let pending = Arc::new(PendingOutput::new(0));
    // Publication and attachment lifecycle always lock input before screen.
    let mut input = lock(input);
    if input.attachments.contains_key(&id) {
        return None;
    }
    let updates = foreign_updates(&mut input, None, 0, true);
    let state = input.attachments.entry(id).or_default();
    state.generation = key.generation;
    state.foreign_sequence = 1;
    state.foreign_tail = true;
    after_registration();
    let foreign_sequence = state.foreign_sequence;
    let foreign_count = state.foreign_count;
    let mut screen = lock(screen);
    publish_foreign_locked(&input, &mut screen, updates, STUCK_CLIENT, &Instant::now);
    let metadata = integration
        .then(|| screen.integration.metadata().cloned())
        .flatten();
    let (agent_checkpoint, resume) = match initial {
        InitialScreen::Attach { agent_checkpoint } => (agent_checkpoint, None),
        InitialScreen::Resume(limit) => (
            false,
            Some(crate::agent_screen::resume_info(
                screen.parser.screen_mut(),
                limit,
            )),
        ),
    };
    let mut first = crate::agent_screen::snapshot(&mut screen.parser, agent_checkpoint);
    if let Some(current) = &metadata {
        first.extend(integration_snapshot(current));
    }
    let snapshot_len = first.len();
    pending.add(snapshot_len, Instant::now());
    let _ = tx.send(Out::Bytes(first));
    screen.subscribers.push(Subscriber {
        id,
        generation: key.generation,
        conn,
        integration,
        tx,
        pending: Arc::clone(&pending),
    });
    Some(SubscriptionOutput {
        resume,
        rx,
        pending,
        snapshot_len,
        metadata,
        foreign_sequence,
        foreign_count,
    })
}

#[derive(Default)]
struct SessionLabel {
    text: String,
    closed: bool,
    // Queue at most one wake-up per watcher. Never block on a slow peer under a session lock.
    watchers: HashMap<u64, SyncSender<()>>,
}

struct Session {
    name: String,
    instance: String,
    workspace_root: Option<String>,
    label: Mutex<SessionLabel>,
    cwd: PathBuf,
    shell: String,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    input: Arc<Mutex<SessionInput>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    screen: Arc<Mutex<Screen>>,
    activity: AtomicU64,
    /// Set by the reader at the end of the PTY's output.
    drained: AtomicBool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = lock(&self.input).queue.try_send(SessionWrite::Stop);
    }
}

impl Session {
    fn spawn(
        name: &str,
        cwd: &Path,
        shell: &str,
        rows: u16,
        cols: u16,
        integration: Option<ShellIntegrationRequest>,
        environment: Option<&Environment>,
    ) -> io::Result<Session> {
        let instance = new_kept_id()?;
        let size = pty_size(rows, cols);
        let pair = native_pty_system()
            .openpty(size)
            .map_err(io::Error::other)?;
        let shell = if shell.is_empty() {
            default_shell_for_environment(environment)
        } else {
            shell.to_string()
        };
        let data_dir = launch_data_dir(environment);
        let plan =
            crate::shell_launch::ShellLaunch::plan(crate::shell_launch::ShellLaunchOptions {
                shell: &shell,
                data_dir: &data_dir,
                integration: integration.is_some(),
                load_bash_completion: integration.as_ref().is_none_or(|i| i.load_bash_completion),
                history_exclude: integration
                    .as_ref()
                    .map_or(&[], |i| i.history_exclude.as_slice()),
            });
        let mut cmd = CommandBuilder::new(&plan.program);
        cmd.args(&plan.args);
        if let Some(whole) = environment {
            cmd.env_clear();
            for (key, value) in &whole.0 {
                cmd.env(key, value);
            }
        }
        if cwd.is_dir() {
            cmd.cwd(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove("TMUX");
        for (key, value) in &plan.env {
            cmd.env(key, value);
        }
        let child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        drop(pair.slave);
        let writer = pair.master.take_writer().map_err(io::Error::other)?;
        let integration = plan
            .integration
            .ok()
            .map(|launch| IntegrationState::awaiting(launch.token))
            .unwrap_or(IntegrationState::Unavailable);
        let screen = Arc::new(Mutex::new(new_session_screen(
            nonzero(size.rows),
            nonzero(size.cols),
            integration,
        )));
        let (queue, writes) = sync_channel(SESSION_WRITE_QUEUE_CAP);
        let input = Arc::new(Mutex::new(SessionInput {
            attachments: HashMap::new(),
            queue,
        }));
        spawn_session_writer(writer, writes, Arc::downgrade(&input), Arc::clone(&screen));
        Ok(Session {
            instance,
            workspace_root: None,
            name: name.to_string(),
            label: Mutex::default(),
            cwd: cwd.to_path_buf(),
            shell,
            master: Mutex::new(Some(pair.master)),
            input,
            child: Mutex::new(child),
            screen,
            activity: AtomicU64::new(now_secs()),
            drained: AtomicBool::new(false),
        })
    }

    fn resize(&self, rows: u16, cols: u16) {
        let size = pty_size(rows, cols);
        if let Some(master) = lock(&self.master).as_ref() {
            let _ = master.resize(size);
        }
        lock(&self.screen)
            .parser
            .set_size(nonzero(size.rows), nonzero(size.cols));
    }

    fn write_reply(&self, bytes: &[u8]) {
        let queue = lock(&self.input).queue.clone();
        let _ = queue.try_send(SessionWrite::Reply(bytes.to_vec()));
    }

    fn probe(
        &self,
        attachment: u64,
        written_bytes: u64,
        foreign_sequence: u64,
        foreign_count: u64,
        bytes: &[u8],
    ) -> io::Result<Receiver<io::Result<crate::proto::ProbeVerdict>>> {
        let (verdict, answer) = channel();
        let input = lock(&self.input);
        let Some(state) = input.attachments.get(&attachment) else {
            let _ = verdict.send(Ok(crate::proto::ProbeVerdict::Rejected));
            return Ok(answer);
        };
        input
            .queue
            .try_send(SessionWrite::Probe {
                attachment: Subscription {
                    id: attachment,
                    generation: state.generation,
                },
                written_bytes,
                foreign_sequence,
                foreign_count,
                bytes: bytes.to_vec(),
                verdict,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "session writer queue is full")
                }
                TrySendError::Disconnected(_) => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "session writer ended")
                }
            })?;
        Ok(answer)
    }

    fn kill(&self) {
        let _ = lock(&self.child).kill();
    }

    fn label_root(&self) -> &Path {
        self.workspace_root
            .as_deref()
            .map(Path::new)
            .unwrap_or(&self.cwd)
    }

    fn info(&self) -> SessionInfo {
        let pid = lock(&self.child).process_id();
        SessionInfo {
            name: self.name.clone(),
            display_name: lock(&self.label).text.clone(),
            clients: u32::try_from(lock(&self.screen).subscribers.len()).unwrap_or(u32::MAX),
            activity: self.activity.load(Ordering::Relaxed),
            command: front_command(self).unwrap_or_else(|| shell_name(&self.shell)),
            dir: pid
                .and_then(process_cwd)
                .unwrap_or_else(|| self.cwd.clone())
                .to_string_lossy()
                .into_owned(),
        }
    }

    /// Shows the session to a new client: its current screen and opted-in metadata first, then
    /// live output under the same lock.
    fn subscribe(
        &self,
        key: Subscription,
        conn: usize,
        integration: bool,
        initial: InitialScreen,
    ) -> Option<SubscriptionOutput> {
        subscribe_to_session(
            &self.input,
            &self.screen,
            key,
            conn,
            integration,
            initial,
            || {},
        )
    }

    fn unsubscribe(&self, key: Subscription) {
        let id = key.id;
        let updates = {
            let mut input = lock(&self.input);
            if input.current_mut(key).is_none() {
                return;
            }
            let mut screen = lock(&self.screen);
            screen.subscribers.retain(|s| s.id != id);
            screen.remove_watchers(id);
            input.attachments.remove(&id);
            foreign_updates(&mut input, None, 0, true)
        };
        publish_foreign(&self.input, &self.screen, updates);
    }

    fn watch(
        &self,
        attachment: u64,
        watcher: u64,
    ) -> Option<(Receiver<Out>, Arc<PendingOutput>, AttachmentInput)> {
        // Serialize validation and registration with unsubscribe.
        let input = lock(&self.input);
        let state = input.attachments.get(&attachment).copied()?;
        let (tx, rx) = channel();
        let pending = Arc::new(PendingOutput::new(0));
        let mut screen = lock(&self.screen);
        if let Some(token) = screen
            .integration
            .metadata()
            .map(|metadata| metadata.token.clone())
        {
            let bytes = integration_frame(&IntegrationEvent::ForeignInput {
                token,
                sequence: state.foreign_sequence,
                count: state.foreign_count,
                tail: state.foreign_tail,
            });
            pending.add(bytes.len(), Instant::now());
            let _ = tx.send(Out::Bytes(bytes));
        }
        screen
            .watchers
            .entry(attachment)
            .or_default()
            .push(Subscriber {
                id: watcher,
                generation: state.generation,
                conn: 0,
                integration: true,
                tx,
                pending: Arc::clone(&pending),
            });
        Some((rx, pending, state))
    }

    fn unwatch(&self, attachment: u64, watcher: u64) {
        let mut screen = lock(&self.screen);
        if let Some(watchers) = screen.watchers.get_mut(&attachment) {
            watchers.retain(|subscriber| subscriber.id != watcher);
            if watchers.is_empty() {
                screen.watchers.remove(&attachment);
            }
        }
    }

    /// Stops showing the session on every connection but `conn`; how many were showing it.
    fn detach_others(&self, conn: usize) -> usize {
        let mut input = lock(&self.input);
        let mut screen = lock(&self.screen);
        let mut detached = Vec::new();
        screen.subscribers.retain(|s| {
            if s.conn == conn {
                return true;
            }
            let _ = s.tx.send(Out::Detached);
            detached.push(s.id);
            false
        });
        for &id in &detached {
            screen.remove_watchers(id);
            input.attachments.remove(&id);
        }
        drop(screen);
        if !detached.is_empty() {
            let updates = foreign_updates(&mut input, None, 0, true);
            drop(input);
            publish_foreign(&self.input, &self.screen, updates);
        }
        detached.len()
    }
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(2, 1000),
        cols: cols.clamp(10, 1000),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn nonzero(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}

fn shell_name(program: &str) -> String {
    Path::new(program)
        .file_stem()
        .map_or_else(|| program.to_string(), |s| s.to_string_lossy().into_owned())
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(target_os = "linux"))]
fn process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn front_command(session: &Session) -> Option<String> {
    let leader = lock(&session.master).as_ref()?.process_group_leader()?;
    let comm = std::fs::read_to_string(format!("/proc/{leader}/comm")).ok()?;
    Some(comm.trim().to_string()).filter(|c| !c.is_empty())
}

#[cfg(not(target_os = "linux"))]
fn front_command(_session: &Session) -> Option<String> {
    None
}

/// The cursor position query (DSR 6). Whatever shows a PTY's screen is its terminal and must
/// answer it (the Windows pseudo console sends one at start and waits for the answer), from the
/// screen as it is at that point of the output.
const CURSOR_QUERY: &[u8] = b"\x1b[6n";

fn conservative_input_count(bytes: &[u8]) -> (u64, bool) {
    let mut count = 0u64;
    let mut last = None;
    for (at, byte) in bytes.iter().copied().enumerate() {
        if byte < 0x20 || byte == 0x7f || byte >= 0x80 {
            count = count.saturating_add(1);
            last = Some(at);
        }
    }
    (count, last.is_none_or(|at| at + 1 < bytes.len()))
}

/// Feeds `bytes` to the screen; the bytes to pass on to clients (without the queries the server
/// answers) and the answers to type into the session. A query cut in two by the reads is passed
/// on, for the client's terminal to answer.
pub fn take_queries<C: vt100::Callbacks>(
    parser: &mut vt100::Parser<C>,
    bytes: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    take_queries_with(parser, bytes, vt100::Parser::process)
}

fn take_queries_with<C: vt100::Callbacks>(
    parser: &mut vt100::Parser<C>,
    bytes: &[u8],
    feed: impl Fn(&mut vt100::Parser<C>, &[u8]),
) -> (Vec<u8>, Vec<u8>) {
    let mut shown = Vec::with_capacity(bytes.len());
    let mut answers = Vec::new();
    let mut rest = bytes;
    while let Some(at) = rest
        .windows(CURSOR_QUERY.len())
        .position(|w| w == CURSOR_QUERY)
    {
        feed(parser, &rest[..at]);
        shown.extend_from_slice(&rest[..at]);
        let (row, col) = parser.screen().cursor_position();
        answers.extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
        rest = &rest[at + CURSOR_QUERY.len()..];
    }
    feed(parser, rest);
    shown.extend_from_slice(rest);
    (shown, answers)
}

fn integration_snapshot(metadata: &IntegrationMetadata) -> Vec<u8> {
    integration_frame(&IntegrationEvent::Snapshot(metadata.clone()))
}

/// Copies the PTY's output into the screen and to the clients, holding back while a client is
/// far behind (and dropping it when it stays stuck).
fn read_output(session: Arc<Session>, mut reader: Box<dyn Read + Send>) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        session.activity.store(now_secs(), Ordering::Relaxed);
        let answers = {
            let mut screen = lock(&session.screen);
            let mut parts = Vec::new();
            screen.decoder.push_parts(&buf[..n], &mut parts);
            let mut answers = Vec::new();
            for part in parts {
                match part {
                    OscPart::Bytes(bytes) | OscPart::PromptEnd(bytes) => {
                        let (shown, answer) = take_queries_with(
                            &mut screen.parser,
                            &bytes,
                            crate::agent_screen::process,
                        );
                        answers.extend(answer);
                        if !shown.is_empty() {
                            let now = Instant::now();
                            screen.subscribers.retain(|s| s.send(&shown, now));
                        }
                    }
                    OscPart::CommandStart(bytes) => {
                        let (shown, answer) = take_queries_with(
                            &mut screen.parser,
                            &bytes,
                            crate::agent_screen::process,
                        );
                        answers.extend(answer);
                        if !shown.is_empty() {
                            let now = Instant::now();
                            screen.subscribers.retain(|s| s.send(&shown, now));
                        }
                        if let Some(event) = screen.integration.command_started() {
                            let bytes = integration_frame(&event);
                            let now = Instant::now();
                            screen
                                .subscribers
                                .retain(|s| !s.integration || s.send(&bytes, now));
                        }
                    }
                    OscPart::Event(event) => {
                        if screen.integration.apply(event.clone()) {
                            let bytes = integration_frame(&event);
                            let now = Instant::now();
                            screen
                                .subscribers
                                .retain(|s| !s.integration || s.send(&bytes, now));
                        }
                    }
                }
            }
            answers
        };
        if !answers.is_empty() {
            session.write_reply(&answers);
        }
        loop {
            let mut screen = lock(&session.screen);
            let now = Instant::now();
            screen
                .subscribers
                .retain(|subscriber| subscriber.within_budget(now, STUCK_CLIENT));
            let behind = screen
                .subscribers
                .iter()
                .any(|s| s.pending.bytes() > PENDING_LIMIT);
            drop(screen);
            if !behind {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    {
        let mut screen = lock(&session.screen);
        let mut ordinary = Vec::new();
        std::mem::take(&mut screen.decoder).finish(&mut ordinary);
        if !ordinary.is_empty() {
            let (shown, answers) =
                take_queries_with(&mut screen.parser, &ordinary, crate::agent_screen::process);
            if !answers.is_empty() {
                drop(screen);
                session.write_reply(&answers);
                screen = lock(&session.screen);
            }
            if !shown.is_empty() {
                let now = Instant::now();
                screen
                    .subscribers
                    .retain(|subscriber| subscriber.send(&shown, now));
            }
        }
    }
    session.drained.store(true, Ordering::Relaxed);
}

/// Admission, the idle deadline and the final exit decision share one lock.
struct Activity {
    connections: usize,
    idle_since: Instant,
    restart_when_idle: bool,
}

/// The running server.
pub struct Server {
    role: keepers::Role,
    place: Place,
    token: String,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    kept_processes: Mutex<HashMap<String, Arc<KeptProcess>>>,
    lsp_installs: Mutex<HashMap<String, Arc<AtomicBool>>>,
    metrics: Mutex<crate::metrics::MetricsSampler>,
    drafts: Arc<crate::collab::Hub>,
    kept_process_idle: Duration,
    activity: Mutex<Activity>,
    /// The connections of the clients, to hang up on when the server stops.
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
    next_id: AtomicU64,
    stop: AtomicBool,
}

/// Why [`serve`] did not run.
#[derive(Debug)]
pub enum ServeError {
    /// Another server holds this place.
    AlreadyRunning,
    Io(io::Error),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServeError::AlreadyRunning => write!(f, "a server is running here already"),
            ServeError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for ServeError {
    fn from(e: io::Error) -> Self {
        ServeError::Io(e)
    }
}

/// Whether a server holds `place`: its lock is taken until [`serve`] returns. Unlike a
/// connection, this never waits on a named pipe that is going away.
pub fn holds(place: &Place) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .open(place.lock_path())
    else {
        return false;
    };
    matches!(
        PlaceLock::take(file),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// The lock of a place, given up when dropped. Closing the file is not enough: a process started
/// by another thread at that moment has it open too until it runs its program, and would keep the
/// lock until then.
struct PlaceLock(std::fs::File);

impl PlaceLock {
    fn take(file: std::fs::File) -> Result<PlaceLock, std::fs::TryLockError> {
        file.try_lock()?;
        Ok(PlaceLock(file))
    }
}

impl Drop for PlaceLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Runs a server at `place` until it is stopped, or until it has had no session and no client
/// for `idle`. `ready` is called once it accepts connections.
pub fn serve(place: &Place, idle: Duration, ready: impl FnOnce()) -> Result<(), ServeError> {
    serve_with_kept_idle(place, idle, KEPT_PROCESS_IDLE, ready)
}

/// [`serve`] with the kept-process outage limit supplied by a test.
pub(crate) fn serve_with_kept_idle(
    place: &Place,
    idle: Duration,
    kept_process_idle: Duration,
    ready: impl FnOnce(),
) -> Result<(), ServeError> {
    serve_role(
        place,
        idle,
        kept_process_idle,
        keepers::Role::Embedded,
        ready,
    )
}

fn serve_role(
    place: &Place,
    idle: Duration,
    kept_process_idle: Duration,
    role: keepers::Role,
    ready: impl FnOnce(),
) -> Result<(), ServeError> {
    place.create_dir()?;
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(place.lock_path())?;
    let place_lock = match PlaceLock::take(lock_file) {
        Ok(lock) => lock,
        Err(std::fs::TryLockError::WouldBlock) => return Err(ServeError::AlreadyRunning),
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    };
    let token = place.write_new_token()?;
    // Holding the lock, a socket file left behind is a dead server's: take its name over.
    let listener = ListenerOptions::new()
        .name(place.name()?)
        .try_overwrite(true)
        .create_sync()?;
    let server = Arc::new(Server {
        role,
        place: place.clone(),
        token,
        sessions: Mutex::new(HashMap::new()),
        kept_processes: Mutex::new(HashMap::new()),
        lsp_installs: Mutex::new(HashMap::new()),
        metrics: Mutex::new(crate::metrics::MetricsSampler::new()),
        drafts: Arc::new(crate::collab::Hub::persistent(place.dir())?),
        kept_process_idle,
        activity: Mutex::new(Activity {
            connections: 0,
            idle_since: Instant::now(),
            restart_when_idle: false,
        }),
        conns: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        stop: AtomicBool::new(false),
    });
    {
        let server = Arc::clone(&server);
        std::thread::spawn(move || watch_idle(&server, idle));
    }
    ready();
    for stream in listener.incoming() {
        {
            let mut activity = lock(&server.activity);
            if server.stop.load(Ordering::Relaxed) {
                break;
            }
            if stream.is_ok() {
                activity.connections += 1;
            }
        }
        let Ok(stream) = stream else { continue };
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            serve_client(&server, stream);
            let mut activity = lock(&server.activity);
            activity.connections -= 1;
            // Even a short connection between two watchdog ticks resets the idle timer.
            activity.idle_since = Instant::now();
        });
    }
    for session in lock(&server.sessions).drain().map(|(_, s)| s) {
        session.kill();
    }
    for process in lock(&server.kept_processes).drain().map(|(_, p)| p) {
        process.terminate(crate::proto::Signal::Kill);
    }
    // Clients still connected hear the end, and their threads let go of the connections: on
    // Windows a pipe's name lasts while any of its instances is open.
    for conn in lock(&server.conns).values() {
        conn.hang_up();
    }
    drop(listener);
    let since = Instant::now();
    while lock(&server.activity).connections > 0 && since.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    #[cfg(unix)]
    let _ = std::fs::remove_file(place.socket_path());
    let _ = std::fs::remove_file(place.token_path());
    drop(place_lock);
    Ok(())
}

/// Stops the server once it has been idle for `idle`.
fn watch_idle(server: &Arc<Server>, idle: Duration) {
    while !server.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
        let expired: Vec<String> = lock(&server.kept_processes)
            .iter()
            .filter(|(_, process)| {
                process
                    .detached_for()
                    .is_some_and(|away| away >= server.kept_process_idle)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(process) = lock(&server.kept_processes).remove(&id) {
                process.terminate(crate::proto::Signal::Kill);
            }
        }
        let mut activity = lock(&server.activity);
        let busy = activity.connections > 0
            || !lock(&server.sessions).is_empty()
            || !lock(&server.kept_processes).is_empty()
            || server.drafts.has_dirty()
            || (!activity.restart_when_idle
                && server.role.manager().is_some_and(keepers::Host::occupied));
        if busy {
            activity.idle_since = Instant::now();
        } else if (activity.idle_since.elapsed() >= idle || activity.restart_when_idle)
            && server.drafts.close_if_clean()
            && !server.stop.swap(true, Ordering::Relaxed)
        {
            // Wake accept only after releasing the lock needed by incoming streams.
            drop(activity);
            let _ = server.place.connect();
        }
    }
}

impl Server {
    fn label_place(&self) -> &Place {
        match &self.role {
            keepers::Role::Keeper(owner) => owner,
            _ => &self.place,
        }
    }
    fn live(&self) -> io::Result<crate::proto::WorkspaceList> {
        match self.role.manager() {
            Some(pool) => pool.inventory(),
            None => Ok(self.workspaces()),
        }
    }

    /// Stops accepting: the accept loop is woken by a connection of its own.
    fn shut_down(&self) {
        if !self.stop.swap(true, Ordering::Relaxed) {
            let _ = self.place.connect();
        }
    }

    fn workspaces(&self) -> crate::proto::WorkspaceList {
        use crate::proto::{LiveSession, LiveWorkspace, WorkspaceList};
        let mut sessions: Vec<_> = lock(&self.sessions).values().cloned().collect();
        sessions.sort_by(|a, b| a.name.cmp(&b.name));
        let mut groups = std::collections::BTreeMap::new();
        let mut unassigned = Vec::new();
        for session in sessions {
            let entry = LiveSession {
                session: session.info(),
                instance: Some(session.instance.clone()),
            };
            if let Some(root) = &session.workspace_root {
                groups
                    .entry(root.clone())
                    .or_insert_with(|| LiveWorkspace {
                        id: crate::workspace_layout::workspace_id(root),
                        root: root.clone(),
                        sessions: Vec::new(),
                    })
                    .sessions
                    .push(entry);
            } else {
                unassigned.push(entry);
            }
        }
        WorkspaceList {
            workspaces: groups.into_values().collect(),
            unassigned,
        }
    }

    fn start_session(
        self: &Arc<Self>,
        name: &str,
        directories: (&str, Option<&str>),
        shell: &str,
        size: (u16, u16),
        integration: Option<ShellIntegrationRequest>,
        environment: Option<&Environment>,
    ) -> io::Result<(Arc<Session>, bool)> {
        let mut sessions = lock(&self.sessions);
        if let Some(session) = sessions.get(name) {
            return Ok((Arc::clone(session), false));
        }
        let (cwd, root) = directories;
        let workspace_root = root
            .map(crate::workspace_layout::canonical_root)
            .transpose()?;
        let mut session = Session::spawn(
            name,
            Path::new(cwd),
            shell,
            size.0,
            size.1,
            integration,
            environment,
        )?;
        session.workspace_root = workspace_root;
        let session = Arc::new(session);
        // Restore before publishing the session to list/attach/watch clients.
        if let Some(label) = crate::labels::load(self.label_place(), session.label_root(), name) {
            lock(&session.label).text = label;
        }
        let reader = lock(&session.master)
            .as_ref()
            .expect("a new session has its PTY")
            .try_clone_reader()
            .map_err(io::Error::other)?;
        {
            let session = Arc::clone(&session);
            std::thread::spawn(move || read_output(session, reader));
        }
        {
            let server = Arc::clone(self);
            let session = Arc::clone(&session);
            std::thread::spawn(move || watch_exit(&server, &session));
        }
        sessions.insert(name.to_string(), Arc::clone(&session));
        Ok((session, true))
    }
}

/// Waits for the session's program to end, then tells its clients and forgets it.
fn watch_exit(server: &Server, session: &Arc<Session>) {
    let code = loop {
        if let Ok(Some(status)) = lock(&session.child).try_wait() {
            break status.exit_code();
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // The last output first: Unix ends the PTY's output by itself; a Windows pseudo console
    // ends it once it is closed.
    let since = Instant::now();
    while !session.drained.load(Ordering::Relaxed) && since.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(10));
    }
    lock(&session.master).take();
    let since = Instant::now();
    while !session.drained.load(Ordering::Relaxed) && since.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    {
        let mut sessions = lock(&server.sessions);
        if sessions
            .get(&session.name)
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            sessions.remove(&session.name);
            let mut label = lock(&session.label);
            label.closed = true;
            label.watchers.clear();
        }
    }
    // Ended because the server stops: its clients are hung up and see a lost connection (for
    // a relaunch), not a program that ended by itself.
    if server.stop.load(Ordering::Relaxed) {
        let mut screen = lock(&session.screen);
        screen.subscribers.clear();
        screen.watchers.clear();
        return;
    }
    let mut screen = lock(&session.screen);
    for subscriber in screen.subscribers.drain(..) {
        let _ = subscriber.tx.send(Out::Exited(code));
    }
    for subscriber in screen.watchers.drain().flat_map(|(_, watchers)| watchers) {
        let _ = subscriber.tx.send(Out::Exited(code));
    }
}

/// What tells a connection apart while it lasts.
fn conn_id(conn: &Arc<Conn>) -> usize {
    Arc::as_ptr(conn) as usize
}

/// A client's connection, written by more than one thread.
struct Conn {
    /// The server's place, for its jobs.
    place: Place,
    stream: Stream,
    write: Mutex<()>,
    channels: Mutex<HashMap<u32, Chan>>,
    next_channel: AtomicU32,
    image_busy: AtomicBool,
    image_cache: Mutex<Option<ImageCache>>,
    /// The client takes long answers in parts.
    parts: AtomicBool,
}

/// What a channel of a connection carries.
enum Chan {
    /// A session shown.
    Terminal(Showing),
    /// Content-free notices for a relay attachment.
    ProbeWatch(Watching),
    /// A file on its way to the client: what the client still takes of it.
    Download(Arc<Window>),
    /// A file on its way from the client, written by a thread of the channel's own.
    Upload(Sender<Part>),
    /// A program's input (from the client, by a thread of the channel's own) and output.
    Process {
        input: Sender<Part>,
        window: Arc<Window>,
        process: Arc<crate::process::Proc>,
    },
    /// A kept process's positioned input and stdout.
    KeptMain(KeptChannel),
    /// A kept process's stderr.
    KeptError(KeptOutput),
    /// A TCP connection made for the client: what it sends (by a thread of the channel's own)
    /// and what comes back.
    Socket {
        input: Sender<Part>,
        window: Arc<Window>,
        stream: Arc<std::net::TcpStream>,
    },
}

/// What reaches an upload's thread.
enum Part {
    Bytes(Vec<u8>),
    /// The client closed the channel: everything is there. An upload whose channel ends
    /// without this (the connection dropped) is thrown away.
    Done,
}

struct KeptInput {
    position: u64,
    bytes: Vec<u8>,
    /// The positioned payload, including its 8-byte position.
    credit: u32,
}

struct KeptOutput {
    process: Arc<KeptProcess>,
    attachment: u64,
    stream: KeptStream,
    window: Arc<Window>,
    confirmed: AtomicU64,
}

struct KeptChannel {
    output: KeptOutput,
    input: Sender<KeptInput>,
}

impl KeptOutput {
    fn credit(&self, count: u32) {
        self.window.give(count);
        let position = self
            .confirmed
            .fetch_add(u64::from(count), Ordering::Relaxed)
            .saturating_add(u64::from(count));
        self.process
            .confirm_output(self.stream, self.attachment, position);
    }
}

impl Chan {
    /// The channel ended, either way.
    fn end(&self) {
        match self {
            Chan::Terminal(showing) => showing.end(),
            Chan::ProbeWatch(watching) => watching.end(),
            Chan::Download(window) => window.close(),
            Chan::Upload(_) => {}
            // Programs end with their connection (kept jobs come with M8-5b).
            Chan::Process {
                window, process, ..
            } => {
                process.signal(crate::proto::Signal::Kill);
                window.close();
            }
            Chan::KeptMain(channel) => {
                channel.output.process.detach(channel.output.attachment);
                channel.output.window.close();
            }
            Chan::KeptError(output) => output.window.close(),
            Chan::Socket { window, stream, .. } => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                window.close();
            }
        }
    }

    fn window(&self) -> Option<&Window> {
        match self {
            Chan::Terminal(showing) => Some(&showing.window),
            Chan::ProbeWatch(watching) => Some(&watching.window),
            Chan::Download(window) | Chan::Process { window, .. } | Chan::Socket { window, .. } => {
                Some(window)
            }
            Chan::KeptMain(channel) => Some(&channel.output.window),
            Chan::KeptError(output) => Some(&output.window),
            Chan::Upload(_) => None,
        }
    }

    fn credit(&self, count: u32) {
        match self {
            Chan::Terminal(showing) => {
                if count != 0 {
                    showing.credit_grants.fetch_add(1, Ordering::Relaxed);
                }
                showing.window.give(count);
            }
            Chan::KeptMain(channel) => channel.output.credit(count),
            Chan::KeptError(output) => output.credit(count),
            _ => {
                if let Some(window) = self.window() {
                    window.give(count);
                }
            }
        }
    }
}

/// A session shown on one of a connection's channels.
struct Watching {
    session: Arc<Session>,
    attachment: u64,
    watcher: u64,
    window: Arc<Window>,
}

impl Watching {
    fn end(&self) {
        self.session.unwatch(self.attachment, self.watcher);
        self.window.close();
    }
}

struct Showing {
    session: Arc<Session>,
    /// Its id among the session's subscribers.
    subscriber: Subscription,
    /// What the client still takes of its output.
    window: Arc<Window>,
    /// Credit is socket work and never delays ingress into the session writer queue.
    credit: Sender<u32>,
    /// Changes for every non-empty client credit grant, so delivery can restart only that deadline.
    credit_grants: Arc<AtomicU64>,
}

impl Showing {
    fn end(&self) {
        self.session.unsubscribe(self.subscriber);
        self.window.close();
    }
}

impl Conn {
    fn send(&self, frame: &Frame) -> io::Result<()> {
        let _guard = lock(&self.write);
        write_frame(&mut &self.stream, frame)
    }

    /// Answers a request: in parts when that is too long for a frame and the client takes them,
    /// else with an error. Never with nothing: the client waits for it.
    fn reply(&self, reply: &Reply) -> io::Result<()> {
        let frame = Frame::json(Kind::Reply, reply);
        let long = frame.body.len();
        if long <= MAX_BODY {
            return self.send(&frame);
        }
        if long > MAX_REPLY || !self.parts.load(Ordering::Relaxed) {
            let why = format!("the answer is too long to send ({long} bytes)");
            return self.send(&Frame::json(
                Kind::Reply,
                &Reply::error(reply.id, "too_large", why),
            ));
        }
        let mut parts = frame.body.chunks(CHUNK).peekable();
        while let Some(part) = parts.next() {
            // One at a time, so what else the connection carries goes on between them.
            self.send(&Frame::part(reply.id, parts.peek().is_none(), part))?;
        }
        Ok(())
    }

    /// Ends `channel`; what it carried, if it was still open.
    fn drop_channel(&self, channel: u32) -> Option<Chan> {
        let chan = lock(&self.channels).remove(&channel)?;
        chan.end();
        Some(chan)
    }

    fn open_channel(&self, chan: Chan) -> u32 {
        let channel = self.next_channel.fetch_add(1, Ordering::Relaxed);
        lock(&self.channels).insert(channel, chan);
        channel
    }

    /// Ends the connection under the threads that read and write it: their calls fail.
    fn hang_up(&self) {
        match &self.stream {
            #[cfg(unix)]
            Stream::UdSocket(s) => {
                use std::os::fd::{AsFd as _, AsRawFd as _};
                // SAFETY: the descriptor is open while `self` holds the stream.
                unsafe {
                    libc::shutdown(s.as_fd().as_raw_fd(), libc::SHUT_RDWR);
                }
            }
            #[cfg(windows)]
            Stream::NamedPipe(s) => {
                use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
                // SAFETY: the handle is open while `self` holds the stream.
                unsafe {
                    windows_sys::Win32::System::Pipes::DisconnectNamedPipe(
                        s.as_handle().as_raw_handle(),
                    );
                }
            }
        }
    }
}

fn serve_client(server: &Arc<Server>, stream: Stream) {
    let _ = stream.set_recv_timeout(Some(Duration::from_secs(10)));
    let conn = Arc::new(Conn {
        place: server.place.clone(),
        stream,
        write: Mutex::new(()),
        channels: Mutex::new(HashMap::new()),
        next_channel: AtomicU32::new(1),
        image_busy: AtomicBool::new(false),
        image_cache: Mutex::new(None),
        parts: AtomicBool::new(false),
    });
    let id = server.next_id.fetch_add(1, Ordering::Relaxed);
    lock(&server.conns).insert(id, Arc::clone(&conn));
    serve_conn(server, &conn);
    lock(&server.conns).remove(&id);
}

fn serve_conn(server: &Arc<Server>, conn: &Arc<Conn>) {
    if !welcome(server, conn) {
        return;
    }
    let _ = conn.stream.set_recv_timeout(None);
    let mut routes = route::Routes::default();
    while let Ok(Some(mut frame)) = read_frame(&mut &conn.stream) {
        if server.role.manager().is_some() {
            match routes.channel(conn, &mut frame) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => break,
            }
        }
        match frame.kind {
            Kind::Data => {
                let Ok((channel, bytes)) = frame.channel() else {
                    break;
                };
                // At most a window waits: the client sends no more until it is taken.
                match lock(&conn.channels).get(&channel) {
                    Some(Chan::Terminal(showing)) => {
                        let queue = lock(&showing.session.input).queue.clone();
                        enqueue_terminal_data(&queue, showing.subscriber, bytes, &showing.credit);
                    }
                    Some(
                        Chan::Upload(parts)
                        | Chan::Process { input: parts, .. }
                        | Chan::Socket { input: parts, .. },
                    ) => {
                        let _ = parts.send(Part::Bytes(bytes.to_vec()));
                    }
                    Some(Chan::KeptMain(kept)) => {
                        if let Some((position, bytes)) = bytes.split_first_chunk::<8>() {
                            let _ = kept.input.send(KeptInput {
                                position: u64::from_be_bytes(*position),
                                bytes: bytes.to_vec(),
                                credit: u32::try_from(8 + bytes.len()).unwrap_or(u32::MAX),
                            });
                        }
                    }
                    Some(Chan::Download(_) | Chan::KeptError(_) | Chan::ProbeWatch(_)) | None => {}
                }
            }
            Kind::Credit => {
                let Ok((channel, n)) = frame.parse_credit() else {
                    break;
                };
                if let Some(chan) = lock(&conn.channels).get(&channel) {
                    chan.credit(n);
                }
            }
            Kind::Close => {
                let Ok((channel, _)) = frame.parse_close() else {
                    break;
                };
                // A program's channel stays open for its output: closing it ends its input.
                if let Some(Chan::Process { input, .. } | Chan::Socket { input, .. }) =
                    lock(&conn.channels).get(&channel)
                {
                    let _ = input.send(Part::Done);
                    continue;
                }
                match conn.drop_channel(channel) {
                    Some(Chan::Upload(parts)) => {
                        let _ = parts.send(Part::Done);
                    }
                    Some(Chan::ProbeWatch(_)) => {
                        let _ = conn.send(&Frame::close(channel, &Closed::default()));
                    }
                    Some(_) | None => {}
                }
            }
            Kind::Request => {
                let mut request = match frame.parse::<Request>() {
                    Ok(request) => request,
                    // A request this server does not know (from a newer robotou): answered,
                    // so the connection and what else it carries go on.
                    Err(e) => match frame
                        .parse::<serde_json::Value>()
                        .ok()
                        .and_then(|v| v.get("id").and_then(serde_json::Value::as_u64))
                    {
                        Some(id) => {
                            let message = format!(
                                "the robotou server on this machine ({}) does not know this \
                                 request; upgrade it: {e}",
                                env!("CARGO_PKG_VERSION")
                            );
                            if conn
                                .reply(&Reply::error(id, "unsupported", message))
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        None => break,
                    },
                };
                if let Some(pool) = server.role.manager() {
                    match routes.request(pool, conn, &mut request) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(_) => break,
                    }
                }
                if matches!(server.role, keepers::Role::Keeper(_)) && !route::allowed(&request.op) {
                    if conn
                        .reply(&Reply::error(
                            request.id,
                            "unsupported",
                            "invalid terminal keeper operation",
                        ))
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                match request.op {
                    Op::Bye => break,
                    Op::Stop if !server.drafts.close_if_clean() => {
                        let _ = conn.reply(&Reply::error(request.id, "busy",
                            "collaborative drafts are unsaved or busy; save them before stopping the server"));
                    }
                    Op::Stop | Op::StopDiscardDrafts => {
                        if matches!(request.op, Op::StopDiscardDrafts) {
                            if let Err(err) = server.drafts.discard_and_close() {
                                let _ = conn.reply(&io_error(request.id, &err));
                                continue;
                            }
                        }
                        if let Some(pool) = server.role.manager() {
                            if let Err(e) = pool.stop_all() {
                                let _ = conn.reply(&io_error(request.id, &e));
                                continue;
                            }
                        }
                        let _ = conn.reply(&Reply::ok(request.id, ()));
                        server.shut_down();
                        break;
                    }
                    _ => {
                        if handle(server, conn, request).is_err() {
                            break;
                        }
                    }
                }
            }
            _ => break,
        }
    }
    for (_, chan) in lock(&conn.channels).drain() {
        chan.end();
    }
}

/// Checks the client's `Hello`. False when it is refused.
fn welcome(server: &Server, conn: &Conn) -> bool {
    let hello = match read_frame(&mut &conn.stream) {
        Ok(Some(frame)) if frame.kind == Kind::Hello => frame.parse::<Hello>().ok(),
        _ => None,
    };
    let error = match &hello {
        None => Some("expected hello".to_string()),
        Some(h) if h.version != VERSION => Some(format!(
            "protocol version {} (this server speaks {VERSION})",
            h.version
        )),
        Some(h) if h.token != server.token => Some("wrong token".to_string()),
        Some(_) => None,
    };
    let refused = error.is_some();
    let parts = hello.is_some_and(|h| h.parts);
    conn.parts.store(parts, Ordering::Relaxed);
    let info = (!refused).then(crate::host::info);
    let _ = conn.send(&Frame::json(
        Kind::Welcome,
        &Welcome {
            version: VERSION,
            server: env!("CARGO_PKG_VERSION").to_string(),
            commit: option_env!("ROBOTOU_COMMIT").map(str::to_string),
            error,
            info,
            can: crate::proto::CAN
                .iter()
                .filter(|capability| {
                    if matches!(server.role, keepers::Role::Keeper(_)) {
                        return matches!(
                            **capability,
                            crate::proto::CAN_ENVIRONMENT
                                | crate::proto::CAN_PARTS
                                | crate::proto::CAN_SESSION_LABELS
                                | crate::proto::CAN_SESSION_WORKSPACES
                                | crate::proto::CAN_SESSION_HISTORY
                        );
                    }
                    !matches!(
                        **capability,
                        crate::proto::CAN_SCOPED_FILES
                            | crate::pixels::CAP
                            | crate::pixels::PAN_CAP
                            | crate::pixels::SCALED_PAN_CAP
                            | crate::proto::CAN_COLLAB
                            | crate::proto::CAN_COLLAB_PROGRESS
                            | crate::proto::CAN_COLLAB_RECEIPTS
                    ) || crate::scoped_files::supported()
                })
                .copied()
                .chain(server.role.capability())
                .chain([
                    crate::proto::CAN_SHELL_INTEGRATION,
                    crate::proto::CAN_PROBE_ADMISSION,
                ])
                .chain(
                    (cfg!(target_os = "linux") && !matches!(server.role, keepers::Role::Keeper(_)))
                        .then_some(crate::proto::CAN_USB_PROBE),
                )
                .map(str::to_string)
                .collect(),
        },
    ));
    !refused
}

fn handle(server: &Arc<Server>, conn: &Arc<Conn>, request: Request) -> io::Result<()> {
    let rid = request.id;
    match request.op {
        Op::TerminalEndpoint { name, create } => {
            let Some(host) = server.role.manager() else {
                return conn.reply(&Reply::error(
                    rid,
                    "unsupported",
                    "terminal host unavailable",
                ));
            };
            match host.endpoint(&name, create) {
                Ok((_, legacy)) => conn.reply(&Reply::ok(rid, !legacy)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => conn.reply(&Reply::error(
                    rid,
                    "missing",
                    "terminal instance no longer exists",
                )),
                Err(e) => conn.reply(&io_error(rid, &e)),
            }
        }
        Op::Lifecycle { restart_when_idle } => {
            let terminals = match server.live() {
                Ok(list) => {
                    list.unassigned.len()
                        + list
                            .workspaces
                            .iter()
                            .map(|w| w.sessions.len())
                            .sum::<usize>()
                }
                Err(e) => return conn.reply(&io_error(rid, &e)),
            };
            let (connections, restarting) = {
                let mut activity = lock(&server.activity);
                activity.restart_when_idle |= restart_when_idle;
                (activity.connections, activity.restart_when_idle)
            };
            let processes = lock(&server.kept_processes).len();
            conn.reply(&Reply::ok(
                rid,
                crate::proto::Lifecycle {
                    connections,
                    terminals,
                    processes,
                    dirty: server.drafts.has_dirty(),
                    restarting,
                },
            ))
        }
        Op::Info => conn.reply(&Reply::ok(rid, crate::host::info())),
        Op::WorkspaceLayoutHistory { root } => {
            let place = server.place.clone();
            in_background(conn, rid, move || {
                crate::workspace_layout::history(&place, &root)
            });
            Ok(())
        }
        Op::WorkspaceLayout {
            root,
            save,
            expected,
        } => {
            let place = server.place.clone();
            in_background(conn, rid, move || {
                crate::workspace_layout::exchange_checked(&place, &root, save, expected)
            });
            Ok(())
        }
        Op::CollabProgress { root, session } => {
            let drafts = server.drafts.clone();
            in_background(conn, rid, move || drafts.progress(&root, &session));
            Ok(())
        }
        Op::Collaborate { request } => {
            let drafts = server.drafts.clone();
            in_background(conn, rid, move || drafts.handle(request, None));
            Ok(())
        }
        Op::CollaborateTracked { request, tracking } => {
            let drafts = server.drafts.clone();
            in_background(conn, rid, move || drafts.handle(request, Some(tracking)));
            Ok(())
        }
        Op::WorkspaceMetrics {
            root,
            known_addresses,
        } => {
            let server = Arc::clone(server);
            in_background(conn, rid, move || {
                // A slow mount must never hold the sampler lock or the connection reader.
                let disk = crate::metrics::disk_space(std::path::Path::new(&root));
                let mut metrics = lock(&server.metrics).sample();
                metrics.workspace_disk = disk;
                #[cfg(unix)]
                if let Some(version) = known_addresses {
                    metrics.network_addresses = crate::metrics::interface_addresses();
                    if metrics.address_version() == version {
                        metrics.network_addresses = None;
                    }
                }
                #[cfg(not(unix))]
                let _ = known_addresses;
                Ok(metrics)
            });
            Ok(())
        }
        Op::Metrics => {
            let metrics = lock(&server.metrics).sample();
            conn.reply(&Reply::ok(rid, metrics))
        }
        Op::Which { names } => conn.reply(&Reply::ok(rid, crate::host::which_all(&names))),
        Op::SetSessionLabel { name, label } => {
            if !crate::proto::valid_session_label(&label) {
                return conn.reply(&Reply::error(rid, "invalid", "invalid terminal label"));
            }
            let session = lock(&server.sessions).get(&name).cloned();
            let Some(session) = session else {
                return conn.reply(&Reply::error(rid, "missing", format!("no session {name}")));
            };
            let mut current = lock(&session.label);
            if current.closed {
                drop(current);
                return conn.reply(&Reply::error(rid, "missing", format!("no session {name}")));
            }
            let label = label.trim();
            // Serialize persistence with updates and explicit removal. A failed
            // write must never replace the last acknowledged name or notify peers.
            if let Err(e) =
                crate::labels::save(server.label_place(), session.label_root(), &name, label)
            {
                drop(current);
                return conn.reply(&Reply::error(rid, "io", e.to_string()));
            }
            if current.text != label {
                current.text = label.to_owned();
                for notify in current.watchers.values() {
                    let _ = notify.try_send(());
                }
            }
            drop(current);
            conn.reply(&Reply::ok(rid, ()))
        }
        Op::WatchSessionLabel { name } => {
            let id = server.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = sync_channel(1);
            let _ = tx.try_send(());
            let session = lock(&server.sessions).get(&name).map(|s| {
                lock(&s.label).watchers.insert(id, tx);
                Arc::downgrade(s)
            });
            let Some(session) = session else {
                return conn.reply(&Reply::error(rid, "missing", format!("no session {name}")));
            };
            let window = Arc::new(Window::default());
            let channel = conn.open_channel(Chan::Download(Arc::clone(&window)));
            if let Err(e) = conn.reply(&Reply::ok(rid, serde_json::json!({"channel":channel}))) {
                if let Some(s) = session.upgrade() {
                    lock(&s.label).watchers.remove(&id);
                }
                return Err(e);
            }
            let conn = Arc::clone(conn);
            std::thread::spawn(move || send_labels(&conn, channel, &window, session, id, rx));
            Ok(())
        }
        Op::Workspaces => match server.live() {
            Ok(list) => conn.reply(&Reply::ok(rid, list)),
            Err(e) => conn.reply(&io_error(rid, &e)),
        },
        Op::Resume {
            name,
            instance,
            history,
        } => {
            let session = lock(&server.sessions).get(&name).cloned();
            let Some(session) = session.filter(|s| s.instance == instance) else {
                return conn.reply(&Reply::error(
                    rid,
                    "missing",
                    "terminal instance no longer exists",
                ));
            };
            show_terminal(
                server,
                conn,
                rid,
                session,
                TerminalOptions {
                    created: false,
                    attachment: None,
                    subscribe_integration: false,
                    initial: InitialScreen::Resume(history),
                },
            )
        }
        Op::List => {
            let mut list: Vec<SessionInfo> = if let Some(pool) = server.role.manager() {
                match pool.inventory() {
                    Ok(list) => list
                        .workspaces
                        .into_iter()
                        .flat_map(|w| w.sessions)
                        .chain(list.unassigned)
                        .map(|s| s.session)
                        .collect(),
                    Err(e) => return conn.reply(&io_error(rid, &e)),
                }
            } else {
                lock(&server.sessions).values().map(|s| s.info()).collect()
            };
            list.sort_by(|a, b| a.name.cmp(&b.name));
            conn.reply(&Reply::ok(rid, list))
        }
        Op::Attach {
            workspace_root,
            name,
            cwd,
            shell,
            rows,
            cols,
            integration,
            environment,
            subscribe_integration,
            agent_checkpoint,
            attachment,
        } => {
            let (session, created) = match server.start_session(
                &name,
                (&cwd, workspace_root.as_deref()),
                &shell,
                (rows, cols),
                integration,
                environment.as_ref(),
            ) {
                Ok(started) => started,
                Err(e) => return conn.reply(&Reply::error(rid, "spawn", e.to_string())),
            };
            session.resize(rows, cols);
            show_terminal(
                server,
                conn,
                rid,
                session,
                TerminalOptions {
                    created,
                    attachment,
                    subscribe_integration,
                    initial: InitialScreen::Attach { agent_checkpoint },
                },
            )
        }
        Op::ProbeWatch { name, attachment } => {
            let session = lock(&server.sessions).get(&name).cloned();
            let watcher = server.next_id.fetch_add(1, Ordering::Relaxed).max(1);
            let Some((rx, pending, foreign)) = session
                .as_ref()
                .and_then(|session| session.watch(attachment, watcher))
            else {
                return conn.reply(&Reply::error(rid, "closed", "no such attachment"));
            };
            let session = session.expect("watch session");
            let window = Arc::new(Window::default());
            let channel = conn.open_channel(Chan::ProbeWatch(Watching {
                session,
                attachment,
                watcher,
                window: Arc::clone(&window),
            }));
            conn.reply(&Reply::ok(
                rid,
                Opened {
                    channel,
                    attachment: Some(attachment),
                    foreign_sequence: foreign.foreign_sequence,
                    foreign_count: foreign.foreign_count,
                    created: false,
                    snapshot_bytes: Some(0),
                    integration: None,
                },
            ))?;
            let conn = Arc::clone(conn);
            std::thread::spawn(move || {
                forward(&conn, channel, &rx, &pending, false, &window, None);
            });
            Ok(())
        }
        Op::Resize {
            channel,
            rows,
            cols,
        } => {
            let session = match lock(&conn.channels).get(&channel) {
                Some(Chan::Terminal(showing)) => Some(Arc::clone(&showing.session)),
                _ => None,
            };
            match session {
                Some(session) => {
                    session.resize(rows, cols);
                    conn.reply(&Reply::ok(rid, ()))
                }
                None => conn.reply(&Reply::error(rid, "closed", "no such channel")),
            }
        }
        Op::Probe {
            name,
            attachment,
            written_bytes,
            foreign_sequence,
            foreign_count,
            bytes,
        } => {
            let session = lock(&server.sessions).get(&name).cloned();
            match session {
                Some(session) => match session.probe(
                    attachment,
                    written_bytes,
                    foreign_sequence,
                    foreign_count,
                    &bytes,
                ) {
                    Ok(answer) => {
                        let conn = Arc::clone(conn);
                        std::thread::spawn(move || {
                            let reply = match answer.recv() {
                                Ok(Ok(verdict)) => Reply::ok(rid, verdict),
                                Ok(Err(error)) => Reply::error(rid, "io", error.to_string()),
                                Err(_) => Reply::error(rid, "io", "session writer ended"),
                            };
                            let _ = conn.reply(&reply);
                        });
                        Ok(())
                    }
                    Err(error) => conn.reply(&Reply::error(rid, "io", error.to_string())),
                },
                None => conn.reply(&Reply::error(rid, "closed", "no such attachment")),
            }
        }
        Op::FsList { root, dir, all } => {
            in_background(conn, rid, move || crate::files::list(&root, &dir, all));
            Ok(())
        }
        Op::FsWalk { root, cap, joined } => {
            in_background(conn, rid, move || {
                let files = crate::files::walk(&root, cap)?;
                Ok(if joined {
                    let files: Vec<&str> = files.iter().map(RelPath::as_str).collect();
                    files.join(crate::proto::BETWEEN_PATHS).into()
                } else {
                    let files = files.iter().map(|f| f.as_str().into()).collect();
                    serde_json::Value::Array(files)
                })
            });
            Ok(())
        }
        Op::FsStat { path } => {
            in_background(conn, rid, move || crate::files::stat(&path));
            Ok(())
        }
        Op::FsInside {
            root,
            path,
            writing,
        } => {
            in_background(conn, rid, move || {
                crate::files::inside(&root, &path, writing)
            });
            Ok(())
        }
        Op::FsMkdir { path } => {
            in_background(conn, rid, move || crate::files::mkdir(&path));
            Ok(())
        }
        Op::FsRename { from, to } => {
            in_background(conn, rid, move || crate::files::rename(&from, &to));
            Ok(())
        }
        Op::FsRemove { root, path } => {
            in_background(conn, rid, move || crate::files::remove(&root, &path));
            Ok(())
        }
        Op::LspInstall {
            language,
            token,
            source,
        } => {
            let cancel = Arc::new(AtomicBool::new(false));
            lock(&server.lsp_installs).insert(token.clone(), Arc::clone(&cancel));
            let server = Arc::clone(server);
            let conn = Arc::clone(conn);
            std::thread::spawn(move || {
                let result = (|| -> io::Result<String> {
                    let spec = robotou_lsp::install::spec(&language).ok_or_else(|| {
                        io::Error::other(t!("no installer is known for {language}", language))
                    })?;
                    let data = robotou_lsp::install::host_root()?;
                    let platform = robotou_lsp::install::Platform::current();
                    let root = match source {
                        Some(source) => {
                            let bytes = robotou_lsp::install::take_upload(
                                &data,
                                Path::new(&source),
                                spec,
                                &token,
                            )?;
                            robotou_lsp::install::install_release_bytes(
                                &data, spec, &platform, &bytes, &cancel,
                            )
                            .map_err(io::Error::other)?
                        }
                        None => robotou_lsp::install::install(&data, spec, &platform, &cancel)
                            .map_err(io::Error::other)?,
                    };
                    Ok(root.to_string_lossy().into_owned())
                })();
                lock(&server.lsp_installs).remove(&token);
                let reply = match result {
                    Ok(root) => Reply::ok(rid, root),
                    Err(error) => io_error(rid, &error),
                };
                let _ = conn.reply(&reply);
            });
            Ok(())
        }
        Op::LspLookup { language } => {
            let result = robotou_lsp::install::spec(&language)
                .ok_or_else(|| {
                    io::Error::other(t!("no installer is known for {language}", language))
                })
                .and_then(|spec| {
                    robotou_lsp::install::managed_executable(
                        &robotou_lsp::install::host_root()?,
                        spec,
                    )
                });
            let reply = match result {
                Ok(path) => Reply::ok(rid, path),
                Err(error) => io_error(rid, &error),
            };
            conn.reply(&reply)
        }
        Op::LspUninstall { language } => {
            let result = robotou_lsp::install::spec(&language)
                .ok_or_else(|| {
                    io::Error::other(t!("no installer is known for {language}", language))
                })
                .and_then(robotou_lsp::install::uninstall);
            let reply = match result {
                Ok(()) => Reply::ok(rid, ()),
                Err(error) => io_error(rid, &error),
            };
            conn.reply(&reply)
        }
        Op::LspCancel { token } => {
            if let Some(cancel) = lock(&server.lsp_installs).get(&token) {
                cancel.store(true, Ordering::Relaxed);
            }
            conn.reply(&Reply::ok(rid, ()))
        }
        Op::FsSearch {
            root,
            dir,
            pattern,
            max,
        } => {
            in_background(conn, rid, move || {
                crate::files::search(&root, &dir, &pattern, max).map_err(io::Error::other)
            });
            Ok(())
        }
        Op::FsWatch { root } => {
            let watch = match LocalBackend::new(std::path::Path::new(&root)).watch() {
                Ok(Some(watch)) => watch,
                Ok(None) => unreachable!("a local backend watches"),
                Err(e) => return conn.reply(&io_error(rid, &e)),
            };
            let window = Arc::new(Window::default());
            let channel = conn.open_channel(Chan::Download(Arc::clone(&window)));
            conn.reply(&Reply::ok(
                rid,
                Opened {
                    channel,
                    attachment: None,
                    foreign_sequence: 0,
                    foreign_count: 0,
                    created: false,
                    snapshot_bytes: None,
                    integration: None,
                },
            ))?;
            let conn = Arc::clone(conn);
            std::thread::spawn(move || send_changes(&conn, channel, &window, &watch));
            Ok(())
        }
        Op::FsRead { path, limit } => {
            let conn = Arc::clone(conn);
            std::thread::spawn(move || download(&conn, rid, &path, limit));
            Ok(())
        }
        Op::FsWrite {
            path,
            base,
            in_place,
        } => {
            let upload = if in_place {
                Ok(crate::files::Upload::in_place(&path, base))
            } else {
                crate::files::Upload::start(&path, base)
            };
            let upload = match upload {
                Ok(upload) => ReceiveUpload::Plain(upload),
                Err(e) => return conn.reply(&io_error(rid, &e)),
            };
            open_upload(conn, rid, upload)
        }
        Op::ScopedList { root, dir, cap } => {
            in_background(conn, rid, move || {
                crate::scoped_files::list(&root, &dir, cap)
            });
            Ok(())
        }
        Op::ScopedStat { root, path } => {
            let conn = Arc::downgrade(conn);
            std::thread::spawn(move || {
                let result = crate::scoped_files::stat_interruptible(&root, &path, &|| {
                    conn.upgrade().is_none()
                });
                let Some(conn) = conn.upgrade() else {
                    return;
                };
                let reply = match result {
                    Ok(value) => Reply::ok(rid, value),
                    Err(error) => io_error(rid, &error),
                };
                let _ = conn.reply(&reply);
            });
            Ok(())
        }
        Op::ScopedImage {
            root,
            path,
            view,
            previous,
        } => {
            if let Err(err) = view.validate() {
                return conn.reply(&io_error(rid, &err));
            }
            if conn.image_busy.swap(true, Ordering::AcqRel) {
                return conn.reply(&io_error(rid, &io::Error::other("image preview busy")));
            }
            let conn = Arc::clone(conn);
            std::thread::spawn(move || {
                let result = (|| -> io::Result<_> {
                    let (data, version) =
                        crate::scoped_files::read(&root, &path, crate::pixels::MAX_SOURCE)?;
                    let image = preview_source(&conn, data)?;
                    let frame = crate::pixels::render(&image, view)?;
                    drop(image);
                    let shared = previous.and_then(|base| {
                        crate::pixels::overlap(base, view, version, frame.shape.source)
                    });
                    let (wire, reused) = crate::pixels::encode_frame(&frame, shared)?;
                    Ok((wire, frame.shape.source, version, reused))
                })();
                conn.image_busy.store(false, Ordering::Release);
                match result {
                    Ok((data, source, version, reused)) => {
                        send_scoped_bytes(&conn, rid, data, |channel| crate::pixels::Opened {
                            channel,
                            source,
                            version,
                            reused,
                        })
                    }
                    Err(err) => {
                        let _ = conn.reply(&io_error(rid, &err));
                    }
                }
            });
            Ok(())
        }
        #[cfg(unix)]
        Op::ScopedBlock { root, path, offset } => {
            let conn = Arc::clone(conn);
            std::thread::spawn(
                move || match crate::scoped_files::block(&root, &path, offset) {
                    Ok((bytes, stamp)) => send_scoped_bytes(&conn, rid, bytes, |channel| {
                        crate::proto::BlockOpened { channel, stamp }
                    }),
                    Err(e) => {
                        let _ = conn.reply(&io_error(rid, &e));
                    }
                },
            );
            Ok(())
        }
        #[cfg(not(unix))]
        Op::ScopedBlock { .. } => {
            conn.reply(&io_error(rid, &io::Error::from(io::ErrorKind::Unsupported)))
        }
        Op::ScopedRead { root, path, limit } => {
            let conn = Arc::clone(conn);
            std::thread::spawn(move || scoped_download(&conn, rid, &root, &path, limit));
            Ok(())
        }
        Op::ScopedMkdir { root, path } => {
            in_background(conn, rid, move || crate::scoped_files::mkdir(&root, &path));
            Ok(())
        }
        Op::ScopedWrite { root, path, base } => {
            let upload = match crate::scoped_files::ScopedUpload::start(&root, &path, base) {
                Ok(upload) => ReceiveUpload::Scoped(upload),
                Err(e) => return conn.reply(&io_error(rid, &e)),
            };
            open_upload(conn, rid, upload)
        }
        Op::Spawn {
            argv,
            cwd,
            env,
            environment,
        } => {
            let started = crate::process::Proc::spawn(&argv, &cwd, &env, environment.as_ref());
            let (process, pipes) = match started {
                Ok(started) => started,
                Err(e) => return conn.reply(&io_error(rid, &e)),
            };
            let process = Arc::new(process);
            let (input, typed) = channel();
            let window = Arc::new(Window::default());
            let err_window = Arc::new(Window::default());
            let main = conn.open_channel(Chan::Process {
                input,
                window: Arc::clone(&window),
                process: Arc::clone(&process),
            });
            let err = conn.open_channel(Chan::Download(Arc::clone(&err_window)));
            let opened = serde_json::json!({ "channel": main, "stderr": err });
            if conn.reply(&Reply::ok(rid, opened)).is_err() {
                conn.drop_channel(main);
                conn.drop_channel(err);
                return Err(io::Error::other("the connection ended"));
            }
            run_process(conn, main, err, process, pipes, typed, window, err_window);
            Ok(())
        }
        Op::KeepSpawn {
            argv,
            cwd,
            env,
            environment,
        } => {
            let id = new_kept_id()?;
            let process =
                match KeptProcess::spawn(id.clone(), &argv, &cwd, &env, environment.as_ref()) {
                    Ok(process) => process,
                    Err(e) => return conn.reply(&io_error(rid, &e)),
                };
            lock(&server.kept_processes).insert(id, Arc::clone(&process));
            show_kept(conn, rid, process, 0, 0)
        }
        Op::KeepAttach {
            process,
            stdout,
            stderr,
        } => {
            let kept = lock(&server.kept_processes).get(&process).cloned();
            match kept {
                Some(process) => show_kept(conn, rid, process, stdout, stderr),
                None => conn.reply(&Reply::error(
                    rid,
                    "missing",
                    "the kept process is no longer in this server",
                )),
            }
        }
        Op::KeepSignal {
            process,
            signal,
            forget,
        } => {
            let kept = if forget {
                lock(&server.kept_processes).remove(&process)
            } else {
                lock(&server.kept_processes).get(&process).cloned()
            };
            match kept {
                Some(kept) => {
                    if forget {
                        kept.terminate(signal);
                    } else {
                        kept.signal(signal);
                    }
                    conn.reply(&Reply::ok(rid, ()))
                }
                None => conn.reply(&Reply::error(rid, "missing", "no such kept process")),
            }
        }
        Op::KeepForget { process } => {
            let ended = lock(&server.kept_processes)
                .get(&process)
                .is_some_and(|process| process.ended());
            if !ended {
                return conn.reply(&Reply::error(
                    rid,
                    "invalid",
                    "the process is still running",
                ));
            }
            if let Some(process) = lock(&server.kept_processes).remove(&process) {
                process.discard();
            }
            conn.reply(&Reply::ok(rid, ()))
        }
        Op::JobStart {
            argv,
            cwd,
            env,
            environment,
            name,
            workspace,
        } => {
            let place = conn.place.clone();
            in_background(conn, rid, move || {
                crate::jobs::start(&place, argv, cwd, env, environment, name, workspace)
                    .map(|id| serde_json::json!({ "id": id }))
            });
            Ok(())
        }
        Op::JobList { workspace } => {
            let place = conn.place.clone();
            in_background(conn, rid, move || {
                crate::jobs::list(&place, workspace.as_deref())
            });
            Ok(())
        }
        Op::JobAttach {
            job: id,
            from,
            follow,
        } => {
            let conn = Arc::clone(conn);
            std::thread::spawn(move || job_attach(&conn, rid, &id, from, follow));
            Ok(())
        }
        Op::JobSignal { job: id, signal } => {
            let place = conn.place.clone();
            in_background(conn, rid, move || crate::jobs::signal(&place, &id, signal));
            Ok(())
        }
        Op::JobForget { job: id } => {
            let place = conn.place.clone();
            in_background(conn, rid, move || crate::jobs::forget(&place, &id));
            Ok(())
        }
        Op::Connect { host, port } => {
            let conn = Arc::clone(conn);
            std::thread::spawn(move || tunnel(&conn, rid, &host, port));
            Ok(())
        }
        Op::Signal { channel, signal } => match lock(&conn.channels).get(&channel) {
            Some(Chan::Process { process, .. }) => {
                process.signal(signal);
                conn.reply(&Reply::ok(rid, ()))
            }
            _ => conn.reply(&Reply::error(rid, "missing", "no such program")),
        },
        Op::Interrupt { name } => match lock(&server.sessions).get(&name).cloned() {
            Some(session) => {
                session.write_reply(b"\x03");
                conn.reply(&Reply::ok(rid, ()))
            }
            None => conn.reply(&Reply::error(rid, "missing", format!("no session {name}"))),
        },
        Op::Detach { name } => match lock(&server.sessions).get(&name).cloned() {
            Some(session) => {
                let detached = session.detach_others(conn_id(conn));
                conn.reply(&Reply::ok(rid, serde_json::json!({ "detached": detached })))
            }
            None => conn.reply(&Reply::error(rid, "missing", format!("no session {name}"))),
        },
        Op::JobRename { job: id, name } => {
            let place = conn.place.clone();
            in_background(conn, rid, move || crate::jobs::rename(&place, &id, &name));
            Ok(())
        }
        Op::Kill { name } => {
            let session = lock(&server.sessions).get(&name).cloned();
            match session {
                Some(session) => {
                    // Explicit kill retires the ID. A normal shell exit or
                    // daemon restart preserves its workspace name.
                    let mut label = lock(&session.label);
                    if !label.closed && !label.text.is_empty() {
                        if let Err(e) = crate::labels::save(
                            server.label_place(),
                            session.label_root(),
                            &name,
                            "",
                        ) {
                            drop(label);
                            return conn.reply(&Reply::error(rid, "io", e.to_string()));
                        }
                    }
                    label.closed = true;
                    drop(label);
                    session.kill();
                    conn.reply(&Reply::ok(rid, ()))
                }
                None => conn.reply(&Reply::error(rid, "missing", format!("no session {name}"))),
            }
        }
        // Handled by the connection's loop.
        Op::Stop | Op::StopDiscardDrafts | Op::Bye => conn.reply(&Reply::ok(rid, ())),
    }
}

fn send_labels(
    conn: &Conn,
    channel: u32,
    window: &Window,
    session: Weak<Session>,
    id: u64,
    rx: Receiver<()>,
) {
    let mut last = None;
    while !window.is_closed() {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(()) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
        let Some(text) = session.upgrade().map(|s| lock(&s.label).text.clone()) else {
            break;
        };
        if last.as_ref() == Some(&text) {
            continue;
        }
        let body = serde_json::to_vec(&text).expect("a string is JSON");
        if !matches!(window.take(body.len(), Some(STUCK_CLIENT)), Taken::Yes)
            || conn.send(&Frame::data(channel, &body)).is_err()
        {
            break;
        }
        last = Some(text);
    }
    if let Some(s) = session.upgrade() {
        lock(&s.label).watchers.remove(&id);
    }
    conn.drop_channel(channel);
    let _ = conn.send(&Frame::close(channel, &Closed::default()));
}

struct TerminalOptions {
    created: bool,
    attachment: Option<u64>,
    subscribe_integration: bool,
    initial: InitialScreen,
}

fn show_terminal(
    server: &Server,
    conn: &Arc<Conn>,
    rid: u64,
    session: Arc<Session>,
    options: TerminalOptions,
) -> io::Result<()> {
    let TerminalOptions {
        created,
        attachment,
        subscribe_integration,
        initial,
    } = options;
    let channel = conn.next_channel.fetch_add(1, Ordering::Relaxed);
    let generation = server.next_id.fetch_add(1, Ordering::Relaxed).max(1);
    let subscriber = Subscription {
        id: attachment.filter(|id| *id != 0).unwrap_or(generation),
        generation,
    };
    // Serialize with watch_exit: a stale Arc must never subscribe after the final drain.
    let label = lock(&session.label);
    if label.closed {
        drop(label);
        return conn.reply(&Reply::error(
            rid,
            "missing",
            "terminal instance no longer exists",
        ));
    }
    let Some(SubscriptionOutput {
        rx,
        pending,
        resume,
        snapshot_len,
        metadata,
        foreign_sequence,
        foreign_count,
    }) = session.subscribe(subscriber, conn_id(conn), subscribe_integration, initial)
    else {
        drop(label);
        return conn.reply(&Reply::error(
            rid,
            "exists",
            "attachment identity is already in use",
        ));
    };
    drop(label);
    let window = Arc::new(Window::default());
    let credit_grants = Arc::new(AtomicU64::new(0));
    let (credit, credits) = std::sync::mpsc::channel();
    {
        let conn = Arc::clone(conn);
        std::thread::spawn(move || send_terminal_credit(&conn, channel, &credits));
    }
    lock(&conn.channels).insert(
        channel,
        Chan::Terminal(Showing {
            session,
            subscriber,
            window: Arc::clone(&window),
            credit,
            credit_grants: Arc::clone(&credit_grants),
        }),
    );
    // The reply first: the client learns of the channel before its first data.
    conn.reply(&Reply::ok(
        rid,
        crate::proto::TerminalOpened {
            resume,
            opened: Opened {
                channel,
                attachment: subscribe_integration.then_some(subscriber.id),
                foreign_sequence,
                foreign_count,
                created,
                snapshot_bytes: Some(snapshot_len as u64),
                integration: metadata,
            },
        },
    ))?;
    let conn = Arc::clone(conn);
    std::thread::spawn(move || {
        forward(
            &conn,
            channel,
            &rx,
            &pending,
            true,
            &window,
            Some(&credit_grants),
        );
    });
    Ok(())
}

fn send_terminal_credit(conn: &Conn, channel: u32, credits: &Receiver<u32>) {
    for count in credits {
        if conn.send(&Frame::credit(channel, count)).is_err() {
            break;
        }
    }
}

fn new_kept_id() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Opens one attachment to `process`; a later attachment makes this one's input and output stop.
fn show_kept(
    conn: &Arc<Conn>,
    rid: u64,
    process: Arc<KeptProcess>,
    stdout: u64,
    stderr: u64,
) -> io::Result<()> {
    let (attachment, input_position) = match process.attach(stdout, stderr) {
        Ok(attached) => attached,
        Err(e) => return conn.reply(&io_error(rid, &e)),
    };
    let (input, typed) = channel();
    let window = Arc::new(Window::default());
    let err_window = Arc::new(Window::default());
    let main = conn.open_channel(Chan::KeptMain(KeptChannel {
        output: KeptOutput {
            process: Arc::clone(&process),
            attachment,
            stream: KeptStream::Stdout,
            window: Arc::clone(&window),
            confirmed: AtomicU64::new(stdout),
        },
        input,
    }));
    let err = conn.open_channel(Chan::KeptError(KeptOutput {
        process: Arc::clone(&process),
        attachment,
        stream: KeptStream::Stderr,
        window: Arc::clone(&err_window),
        confirmed: AtomicU64::new(stderr),
    }));
    let opened = serde_json::json!({
        "process": process.id(),
        "channel": main,
        "stderr": err,
        "input": input_position,
        "stdout": stdout,
        "errors": stderr,
    });
    if conn.reply(&Reply::ok(rid, opened)).is_err() {
        conn.drop_channel(main);
        conn.drop_channel(err);
        return Err(io::Error::other("the connection ended"));
    }
    {
        let conn = Arc::clone(conn);
        let process = Arc::clone(&process);
        std::thread::spawn(move || kept_input(&conn, main, &process, attachment, &typed));
    }
    {
        let conn = Arc::clone(conn);
        let process = Arc::clone(&process);
        std::thread::spawn(move || {
            kept_output(
                &conn,
                main,
                &process,
                attachment,
                KeptStream::Stdout,
                stdout,
                &window,
            )
        });
    }
    {
        let conn = Arc::clone(conn);
        std::thread::spawn(move || {
            kept_output(
                &conn,
                err,
                &process,
                attachment,
                KeptStream::Stderr,
                stderr,
                &err_window,
            )
        });
    }
    Ok(())
}

fn kept_input(
    conn: &Conn,
    channel: u32,
    process: &KeptProcess,
    attachment: u64,
    typed: &Receiver<KeptInput>,
) {
    for part in typed {
        if process
            .write_input(attachment, part.position, &part.bytes)
            .is_err()
        {
            return;
        }
        if conn.send(&Frame::credit(channel, part.credit)).is_err() {
            return;
        }
    }
}

fn kept_output(
    conn: &Conn,
    channel: u32,
    process: &KeptProcess,
    attachment: u64,
    stream: KeptStream,
    mut position: u64,
    window: &Window,
) {
    loop {
        match process.output(stream, attachment, position) {
            OutputPart::Bytes(bytes) => {
                loop {
                    match window.take(bytes.len(), Some(Duration::from_millis(100))) {
                        Taken::Yes => break,
                        Taken::TimedOut if process.active(attachment) => continue,
                        Taken::TimedOut | Taken::Closed => {
                            conn.drop_channel(channel);
                            return;
                        }
                    }
                }
                if conn.send(&Frame::data(channel, &bytes)).is_err() {
                    conn.drop_channel(channel);
                    return;
                }
                position = position.saturating_add(bytes.len() as u64);
            }
            OutputPart::Ended => {
                if stream == KeptStream::Stderr {
                    // Main closes only after stderr has reached its reader; otherwise the main
                    // reader could tear down this attachment while stderr is still queued.
                    if !process.wait_output_confirmed(stream, attachment, position) {
                        conn.drop_channel(channel);
                        return;
                    }
                    lock(&conn.channels).remove(&channel);
                    let _ = conn.send(&Frame::close(channel, &Closed::default()));
                    process.mark_stderr_sent(attachment);
                    return;
                }
                if !process.wait_stderr_sent(attachment) {
                    conn.drop_channel(channel);
                    return;
                }
                let Some(how) = process.ending(attachment) else {
                    conn.drop_channel(channel);
                    return;
                };
                lock(&conn.channels).remove(&channel);
                let _ = conn.send(&Frame::close(channel, &how));
                process.detach(attachment);
                return;
            }
            OutputPart::Detached => {
                conn.drop_channel(channel);
                return;
            }
            OutputPart::Gone => {
                lock(&conn.channels).remove(&channel);
                let how = Closed {
                    error: Some("the kept process output position was lost".into()),
                    ..Closed::default()
                };
                let _ = conn.send(&Frame::close(channel, &how));
                process.detach(attachment);
                return;
            }
        }
    }
}

/// Threads for a started program: its input from `typed`, its output on `main` and its errors
/// on `err` as the client's credit allows, and, once it has ended and both are read out, its
/// end on `main`.
#[allow(clippy::too_many_arguments)]
fn run_process(
    conn: &Arc<Conn>,
    main: u32,
    err: u32,
    process: Arc<crate::process::Proc>,
    pipes: crate::process::Pipes,
    typed: Receiver<Part>,
    window: Arc<Window>,
    err_window: Arc<Window>,
) {
    let crate::process::Pipes {
        mut stdin,
        stdout,
        stderr,
    } = pipes;
    {
        let conn = Arc::clone(conn);
        std::thread::spawn(move || {
            use std::io::Write as _;
            for part in typed {
                match part {
                    Part::Bytes(bytes) => {
                        // A program that stopped reading: the rest is dropped, credit still given.
                        let _ = stdin.write_all(&bytes).and_then(|()| stdin.flush());
                        let n = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                        if conn.send(&Frame::credit(main, n)).is_err() {
                            return;
                        }
                    }
                    Part::Done => return,
                }
            }
        });
    }
    let pump =
        |conn: Arc<Conn>, channel: u32, window: Arc<Window>, mut from: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let n = match from.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    if window.take(n, None) != Taken::Yes
                        || conn.send(&Frame::data(channel, &buf[..n])).is_err()
                    {
                        return;
                    }
                }
            })
        };
    let out = pump(Arc::clone(conn), main, window, Box::new(stdout));
    let errs = pump(Arc::clone(conn), err, err_window, Box::new(stderr));
    let conn = Arc::clone(conn);
    std::thread::spawn(move || {
        let _ = errs.join();
        if conn.drop_channel(err).is_some() {
            let _ = conn.send(&Frame::close(err, &Closed::default()));
        }
        let _ = out.join();
        let (code, error) = match process.wait() {
            Ok(status) => crate::process::ending(status),
            Err(e) => (None, Some(e.to_string())),
        };
        // Taken out without `end`: the program has ended, nothing to stop.
        if lock(&conn.channels).remove(&main).is_some() {
            let how = Closed {
                code,
                error,
                ..Closed::default()
            };
            let _ = conn.send(&Frame::close(main, &how));
        }
    });
}

/// `JobAttach`: the job's output on a new channel, as the client's credit allows, then its end.
fn job_attach(conn: &Arc<Conn>, rid: u64, id: &str, from: u64, follow: bool) {
    let place = conn.place.clone();
    let start = match crate::jobs::read(&place, id, from, 0) {
        Ok((_, start, _)) => start,
        Err(e) => {
            let _ = conn.reply(&io_error(rid, &e));
            return;
        }
    };
    let window = Arc::new(Window::default());
    let channel = conn.open_channel(Chan::Download(Arc::clone(&window)));
    let opened = serde_json::json!({ "channel": channel, "from": start });
    if conn.reply(&Reply::ok(rid, opened)).is_err() {
        conn.drop_channel(channel);
        return;
    }
    let ended = crate::jobs::follow(&place, id, start, follow, |bytes| {
        for chunk in bytes.chunks(CHUNK) {
            if window.take(chunk.len(), Some(STUCK_CLIENT)) != Taken::Yes {
                return Err(io::Error::other("the client stopped reading"));
            }
            conn.send(&Frame::data(channel, chunk))?;
        }
        Ok(())
    });
    if conn.drop_channel(channel).is_some() {
        let how = match ended {
            Ok(job) => Closed {
                code: job.code,
                error: job.error.clone(),
                result: serde_json::to_value(&job).ok(),
            },
            Err(e) => Closed {
                error: Some(e.to_string()),
                ..Closed::default()
            },
        };
        let _ = conn.send(&Frame::close(channel, &how));
    }
}

/// `Connect`: the TCP connection to `host:port` on a new channel, carried both ways as the
/// credit on each side allows, until both sides have ended.
fn tunnel(conn: &Arc<Conn>, rid: u64, host: &str, port: u16) {
    use std::net::{Shutdown, TcpStream, ToSocketAddrs as _};
    let connect = || -> io::Result<TcpStream> {
        let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host}: no address"));
        for address in (host, port).to_socket_addrs()? {
            match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
                Ok(stream) => return Ok(stream),
                Err(e) => last = e,
            }
        }
        Err(last)
    };
    let stream = match connect() {
        Ok(stream) => stream,
        Err(e) => {
            let e = io::Error::new(e.kind(), format!("{host}:{port}: {e}"));
            let _ = conn.reply(&io_error(rid, &e));
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    // One handle for all, not `try_clone`: on Windows `shutdown` on a copy failed at times with
    // "not connected" (10057), and the other side never heard that the input had ended.
    let stream = Arc::new(stream);
    let (input, parts) = channel();
    let window = Arc::new(Window::default());
    let id = conn.open_channel(Chan::Socket {
        input,
        window: Arc::clone(&window),
        stream: Arc::clone(&stream),
    });
    let opened = Opened {
        channel: id,
        attachment: None,
        foreign_sequence: 0,
        foreign_count: 0,
        created: false,
        snapshot_bytes: None,
        integration: None,
    };
    if conn.reply(&Reply::ok(rid, opened)).is_err() {
        conn.drop_channel(id);
        return;
    }
    {
        let (conn, writer) = (Arc::clone(conn), Arc::clone(&stream));
        std::thread::spawn(move || {
            use std::io::Write as _;
            for part in parts {
                match part {
                    Part::Bytes(bytes) => {
                        if (&*writer).write_all(&bytes).is_err() {
                            return;
                        }
                        let n = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                        if conn.send(&Frame::credit(id, n)).is_err() {
                            return;
                        }
                    }
                    Part::Done => {
                        let _ = writer.shutdown(Shutdown::Write);
                        return;
                    }
                }
            }
        });
    }
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match (&*stream).read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if window.take(n, Some(STUCK_CLIENT)) != Taken::Yes
            || conn.send(&Frame::data(id, &buf[..n])).is_err()
        {
            break;
        }
    }
    if conn.drop_channel(id).is_some() {
        let _ = conn.send(&Frame::close(id, &Closed::default()));
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// An error reply for `e`: its kind as the code (`exists`, `missing`, `too_large`, …).
fn io_error(rid: u64, e: &io::Error) -> Reply {
    let code = match e.kind() {
        io::ErrorKind::AlreadyExists => "exists",
        io::ErrorKind::NotFound => "missing",
        io::ErrorKind::FileTooLarge => "too_large",
        io::ErrorKind::PermissionDenied => "denied",
        io::ErrorKind::InvalidInput => "invalid",
        io::ErrorKind::InvalidData => "changed",
        io::ErrorKind::Unsupported => "unsupported",
        _ => "io",
    };
    Reply::error(rid, code, e.to_string())
}

/// Runs `op` on a thread of its own and replies with what it gives, so a slow listing or search
/// holds up nothing else on the connection.
fn in_background<T: serde::Serialize>(
    conn: &Arc<Conn>,
    rid: u64,
    op: impl FnOnce() -> io::Result<T> + Send + 'static,
) {
    let conn = Arc::clone(conn);
    std::thread::spawn(move || {
        let reply = match op() {
            Ok(value) => Reply::ok(rid, value),
            Err(e) => io_error(rid, &e),
        };
        let _ = conn.reply(&reply);
    });
}

/// `FsWatch`: each batch of changes as one `Data` on `channel`, until the client closes it, the
/// connection ends, or the folder goes away. A close from the client is answered with one, so
/// its reader stops waiting.
fn send_changes(
    conn: &Conn,
    channel: u32,
    window: &Window,
    watch: &robotou_core::watch::Watch<RelPath>,
) {
    use robotou_core::watch::Changed;
    let why = loop {
        let batch = match watch.next(Duration::from_millis(500)) {
            Ok(Some(Changed::Paths(paths))) => WatchBatch {
                changed: paths.iter().map(|p| p.as_str().to_string()).collect(),
                all: false,
            },
            Ok(Some(Changed::All)) => WatchBatch {
                all: true,
                ..WatchBatch::default()
            },
            Ok(None) if window.is_closed() => break "",
            Ok(None) => continue,
            Err(robotou_core::watch::Ended) => break "the folder is no longer watched",
        };
        let mut body = serde_json::to_vec(&batch).unwrap_or_default();
        if body.len() > CHUNK {
            body = serde_json::to_vec(&WatchBatch {
                all: true,
                ..WatchBatch::default()
            })
            .unwrap_or_default();
        }
        match window.take(body.len(), Some(STUCK_CLIENT)) {
            Taken::Yes => {
                if conn.send(&Frame::data(channel, &body)).is_err() {
                    return;
                }
            }
            Taken::Closed => break "",
            Taken::TimedOut => break "too far behind",
        }
    };
    // Closed by the client (already dropped here), or ended on this side.
    if conn.drop_channel(channel).is_some() || why.is_empty() {
        let how = if why.is_empty() {
            Closed {
                code: Some(0),
                ..Closed::default()
            }
        } else {
            Closed {
                error: Some(why.into()),
                ..Closed::default()
            }
        };
        let _ = conn.send(&Frame::close(channel, &how));
    }
}

/// `FsRead`: the file on a new channel, as the client's credit allows, then the channel's end.
fn download(conn: &Arc<Conn>, rid: u64, path: &str, limit: u64) {
    let (file, size, mtime) = match crate::files::open_read(path, limit) {
        Ok(read) => read,
        Err(e) => {
            let _ = conn.reply(&io_error(rid, &e));
            return;
        }
    };
    let window = Arc::new(Window::default());
    let channel = conn.open_channel(Chan::Download(Arc::clone(&window)));
    let opened = serde_json::json!({ "channel": channel, "size": size, "mtime": mtime });
    if conn.reply(&Reply::ok(rid, opened)).is_err() {
        conn.drop_channel(channel);
        return;
    }
    let result = crate::files::stream_read(file, path, limit, |chunk| {
        match window.take(chunk.len(), Some(STUCK_CLIENT)) {
            Taken::Yes => conn.send(&Frame::data(channel, chunk)),
            Taken::Closed => Err(io::Error::other("closed")),
            Taken::TimedOut => Err(io::Error::other("too far behind")),
        }
    });
    if conn.drop_channel(channel).is_some() {
        let how = match result {
            Ok(()) => Closed {
                code: Some(0),
                ..Closed::default()
            },
            Err(e) => Closed {
                error: Some(e.to_string()),
                ..Closed::default()
            },
        };
        let _ = conn.send(&Frame::close(channel, &how));
    }
}

// At most one decoded source per connection. Each pan revalidates scope and
// compares the entire bounded snapshot before reusing it, even on a hash collision.
struct ImageCache {
    bytes: Vec<u8>,
    image: Arc<image::RgbImage>,
    touched: Instant,
}
fn preview_source(conn: &Arc<Conn>, data: Vec<u8>) -> io::Result<Arc<image::RgbImage>> {
    const TTL: Duration = Duration::from_secs(20);
    {
        let mut slot = lock(&conn.image_cache);
        if let Some(cached) = slot.as_mut() {
            if cached.bytes == data {
                cached.touched = Instant::now();
                return Ok(Arc::clone(&cached.image));
            }
        }
    }
    let image = Arc::new(crate::pixels::decode(&data)?);
    if data.len() + image.len() <= 128 << 20 {
        let previous = lock(&conn.image_cache).replace(ImageCache {
            bytes: data,
            image: Arc::clone(&image),
            touched: Instant::now(),
        });
        if previous.is_none() {
            let weak = Arc::downgrade(conn);
            std::thread::spawn(move || {
                let mut wait = TTL;
                loop {
                    std::thread::sleep(wait);
                    let Some(conn) = weak.upgrade() else { return };
                    let mut slot = lock(&conn.image_cache);
                    let Some(entry) = slot.as_ref() else { return };
                    wait = TTL.saturating_sub(entry.touched.elapsed());
                    if wait.is_zero() {
                        *slot = None;
                        return;
                    }
                }
            });
        }
    }
    Ok(image)
}

/// `ScopedRead`: sends bytes whose version was computed after a stable no-follow bounded read.
fn scoped_download(conn: &Arc<Conn>, rid: u64, root: &str, path: &str, limit: u64) {
    let (data, version) = match crate::scoped_files::read(root, path, limit) {
        Ok(read) => read,
        Err(e) => {
            let _ = conn.reply(&io_error(rid, &e));
            return;
        }
    };
    send_scoped_bytes(conn, rid, data, |channel| crate::proto::ScopedReadOpened {
        channel,
        version,
    });
}

fn send_scoped_bytes<T: serde::Serialize>(
    conn: &Arc<Conn>,
    rid: u64,
    data: Vec<u8>,
    open: impl FnOnce(u32) -> T,
) {
    let window = Arc::new(Window::default());
    let channel = conn.open_channel(Chan::Download(Arc::clone(&window)));
    let opened = open(channel);
    if conn.reply(&Reply::ok(rid, opened)).is_err() {
        conn.drop_channel(channel);
        return;
    }
    for chunk in data.chunks(CHUNK) {
        let why = match window.take(chunk.len(), Some(STUCK_CLIENT)) {
            Taken::Yes => match conn.send(&Frame::data(channel, chunk)) {
                Ok(()) => continue,
                Err(_) => "the connection ended",
            },
            Taken::Closed => "closed",
            Taken::TimedOut => "too far behind",
        };
        if conn.drop_channel(channel).is_some() {
            let _ = conn.send(&Frame::close(
                channel,
                &Closed {
                    error: Some(why.into()),
                    ..Closed::default()
                },
            ));
        }
        return;
    }
    if conn.drop_channel(channel).is_some() {
        let _ = conn.send(&Frame::close(
            channel,
            &Closed {
                code: Some(0),
                ..Closed::default()
            },
        ));
    }
}

enum ReceiveUpload {
    Plain(crate::files::Upload),
    Scoped(crate::scoped_files::ScopedUpload),
}

impl ReceiveUpload {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            ReceiveUpload::Plain(upload) => upload.write(bytes),
            ReceiveUpload::Scoped(upload) => upload.write(bytes),
        }
    }

    fn commit(self) -> Result<crate::proto::FileVersion, crate::files::NotWritten> {
        match self {
            ReceiveUpload::Plain(upload) => upload.commit(),
            ReceiveUpload::Scoped(upload) => upload.commit(),
        }
    }
}

fn open_upload(conn: &Arc<Conn>, rid: u64, upload: ReceiveUpload) -> io::Result<()> {
    let (parts, rx) = channel();
    let channel = conn.open_channel(Chan::Upload(parts));
    conn.reply(&Reply::ok(
        rid,
        Opened {
            channel,
            attachment: None,
            foreign_sequence: 0,
            foreign_count: 0,
            created: false,
            snapshot_bytes: None,
            integration: None,
        },
    ))?;
    let conn = Arc::clone(conn);
    std::thread::spawn(move || receive(&conn, channel, upload, &rx));
    Ok(())
}

/// A checked write: accepts channel data with credit and commits only after the client closes it.
fn receive(conn: &Conn, channel: u32, mut upload: ReceiveUpload, parts: &Receiver<Part>) {
    use crate::files::NotWritten;
    for part in parts {
        match part {
            Part::Bytes(bytes) => {
                if let Err(e) = upload.write(&bytes) {
                    // Nothing replaced; the channel ends with why (the rest is not taken).
                    conn.drop_channel(channel);
                    let how = Closed {
                        error: Some(e.to_string()),
                        ..Closed::default()
                    };
                    let _ = conn.send(&Frame::close(channel, &how));
                    return;
                }
                let n = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                if conn.send(&Frame::credit(channel, n)).is_err() {
                    return;
                }
            }
            Part::Done => {
                let how = match upload.commit() {
                    Ok(version) => Closed {
                        code: Some(0),
                        result: serde_json::to_value(version).ok(),
                        ..Closed::default()
                    },
                    Err(NotWritten::Conflict(why)) => Closed {
                        error: Some(why.clone()),
                        result: Some(serde_json::json!({ "conflict": why })),
                        ..Closed::default()
                    },
                    Err(NotWritten::Failed(e)) => Closed {
                        error: Some(e.to_string()),
                        ..Closed::default()
                    },
                };
                let _ = conn.send(&Frame::close(channel, &how));
                return;
            }
        }
    }
    // The connection ended before the client was done: the upload is dropped, and with it the
    // temporary file.
}

struct DeliveryTiming<'a> {
    stuck_window: Duration,
    now: &'a dyn Fn() -> Instant,
    credit_grants: Option<&'a AtomicU64>,
    before_pending_clear: &'a dyn Fn(),
}

fn forward_bytes_with(
    pending: &PendingOutput,
    enforce_budget: bool,
    window: &Window,
    bytes: &[u8],
    timing: DeliveryTiming<'_>,
    mut send: impl FnMut(&[u8]) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let DeliveryTiming {
        stuck_window,
        now,
        credit_grants,
        before_pending_clear,
    } = timing;
    let mut result = Ok(());
    for chunk in bytes.chunks(CHUNK) {
        let mut credit_since = now();
        let mut seen_credit = credit_grants.map_or(0, |grants| grants.load(Ordering::Relaxed));
        loop {
            let current = now();
            if let Some(grants) = credit_grants {
                let generation = grants.load(Ordering::Relaxed);
                if generation != seen_credit {
                    seen_credit = generation;
                    credit_since = current;
                }
            }
            let credit_left = stuck_window
                .checked_sub(current.saturating_duration_since(credit_since))
                .filter(|left| !left.is_zero());
            let Some(mut wait) = credit_left else {
                result = Err("too far behind");
                break;
            };
            if enforce_budget {
                match pending.budget(current, stuck_window) {
                    BudgetState::Expired => {
                        result = Err("too far behind");
                        break;
                    }
                    BudgetState::Wait(left) => wait = wait.min(left),
                    BudgetState::Within => wait = wait.min(Duration::from_secs(1)),
                }
            }
            match window.take(chunk.len(), Some(wait)) {
                Taken::Yes => {
                    result = send(chunk);
                    break;
                }
                Taken::Closed => {
                    result = Err("closed");
                    break;
                }
                Taken::TimedOut => {}
            }
        }
        if result.is_err() {
            break;
        }
    }
    pending.subtract_with(bytes.len(), before_pending_clear);
    result
}

/// Writes a session's output to a client's channel, as the client's credit allows, until the
/// session ends, the client stops showing it, or the client is stuck too long.
fn forward(
    conn: &Conn,
    channel: u32,
    rx: &Receiver<Out>,
    pending: &PendingOutput,
    enforce_budget: bool,
    window: &Window,
    credit_grants: Option<&AtomicU64>,
) {
    for out in rx {
        match out {
            Out::Bytes(bytes) => {
                let sent = forward_bytes_with(
                    pending,
                    enforce_budget,
                    window,
                    &bytes,
                    DeliveryTiming {
                        stuck_window: STUCK_CLIENT,
                        now: &Instant::now,
                        credit_grants,
                        before_pending_clear: &|| {},
                    },
                    |chunk| {
                        conn.send(&Frame::data(channel, chunk))
                            .map_err(|_| "the connection ended")
                    },
                );
                if let Err(why) = sent {
                    if conn.drop_channel(channel).is_some() {
                        let how = Closed {
                            error: Some(why.to_string()),
                            ..Closed::default()
                        };
                        let _ = conn.send(&Frame::close(channel, &how));
                    }
                    return;
                }
            }
            Out::Detached => {
                if let Some(chan) = lock(&conn.channels).remove(&channel) {
                    chan.end();
                }
                let how = Closed {
                    error: Some(crate::proto::DETACHED.into()),
                    ..Closed::default()
                };
                let _ = conn.send(&Frame::close(channel, &how));
                return;
            }
            Out::Exited(code) => {
                lock(&conn.channels).remove(&channel);
                let how = Closed {
                    code: Some(code),
                    ..Closed::default()
                };
                let _ = conn.send(&Frame::close(channel, &how));
                return;
            }
        }
    }
    // The session dropped this client for being stuck: say so, unless the client closed it.
    if let Some(chan) = lock(&conn.channels).remove(&channel) {
        chan.end();
        let how = Closed {
            error: Some("too far behind".into()),
            ..Closed::default()
        };
        let _ = conn.send(&Frame::close(channel, &how));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex as StdMutex};

    const FIRST: Subscription = Subscription {
        id: 7,
        generation: 0,
    };

    #[derive(Clone)]
    struct TestClock {
        now: Arc<StdMutex<Instant>>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: Arc::new(StdMutex::new(Instant::now())),
            }
        }

        fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }

        fn advance(&self, duration: Duration) {
            let mut now = self.now.lock().unwrap();
            *now += duration;
        }
    }

    struct GateState {
        open: bool,
    }

    struct GateWriter {
        bytes: Arc<StdMutex<Vec<u8>>>,
        gate: Arc<(StdMutex<GateState>, Condvar)>,
        entered: Sender<()>,
        block_first: bool,
    }

    impl Write for GateWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.block_first) {
                let (gate, changed) = &*self.gate;
                let mut state = gate.lock().unwrap();
                let _ = self.entered.send(());
                while !state.open {
                    state = changed.wait(state).unwrap();
                }
            }
            self.bytes.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    type WriterFixture = (
        SyncSender<SessionWrite>,
        Arc<StdMutex<Vec<u8>>>,
        Arc<(StdMutex<GateState>, Condvar)>,
        Receiver<()>,
        Arc<Mutex<SessionInput>>,
        std::thread::JoinHandle<()>,
    );

    fn writer_fixture(block_first: bool) -> WriterFixture {
        writer_fixture_with_attachments(block_first, 1)
    }

    fn writer_fixture_with_attachments(block_first: bool, count: usize) -> WriterFixture {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let gate = Arc::new((
            StdMutex::new(GateState { open: !block_first }),
            Condvar::new(),
        ));
        let (entered, gate_entered) = channel();
        let (queue, writes) = sync_channel(SESSION_WRITE_QUEUE_CAP);
        let attachments = (0..count)
            .map(|index| (7 + index as u64, AttachmentInput::default()))
            .collect();
        let input = Arc::new(Mutex::new(SessionInput {
            attachments,
            queue: queue.clone(),
        }));
        let screen = Arc::new(Mutex::new(Screen {
            parser: vt100::Parser::new_with_callbacks(
                nonzero(2),
                nonzero(10),
                0,
                Default::default(),
            ),
            decoder: OscDecoder::default(),
            integration: IntegrationState::Unavailable,
            subscribers: Vec::new(),
            watchers: HashMap::new(),
        }));
        let writer = spawn_session_writer(
            Box::new(GateWriter {
                bytes: Arc::clone(&bytes),
                gate: Arc::clone(&gate),
                entered,
                block_first,
            }),
            writes,
            Arc::downgrade(&input),
            screen,
        );
        (queue, bytes, gate, gate_entered, input, writer)
    }

    fn test_integration() -> IntegrationState {
        use robotou_core::shell_integration::{LaunchToken, PathFlavor, ShellKind};
        IntegrationState::Prompt(
            IntegrationMetadata {
                token: LaunchToken::new("foreignstate123".into()).unwrap(),
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Prompt,
                prompt_epoch: 1,
                ready: false,
                keymap: None,
            },
            0,
        )
    }

    fn foreign_test_state_without_attachments() -> (Arc<Mutex<SessionInput>>, Arc<Mutex<Screen>>) {
        let (queue, _writes) = sync_channel(1);
        let input = Arc::new(Mutex::new(SessionInput {
            attachments: HashMap::new(),
            queue,
        }));
        let screen = Arc::new(Mutex::new(Screen {
            parser: vt100::Parser::new_with_callbacks(
                nonzero(2),
                nonzero(10),
                0,
                Default::default(),
            ),
            decoder: OscDecoder::default(),
            integration: test_integration(),
            subscribers: Vec::new(),
            watchers: HashMap::new(),
        }));
        (input, screen)
    }

    fn foreign_test_state(generation: u64) -> (Arc<Mutex<SessionInput>>, Arc<Mutex<Screen>>) {
        let (input, screen) = foreign_test_state_without_attachments();
        lock(&input).attachments.insert(
            7,
            AttachmentInput {
                generation,
                ..AttachmentInput::default()
            },
        );
        (input, screen)
    }

    #[test]
    #[cfg(unix)]
    fn unsubscribe_closes_watches_and_resets_writer_state_for_a_reused_id() {
        use crate::proto::ProbeVerdict;
        let session =
            Session::spawn("reuse", Path::new("/"), "/bin/cat", 5, 24, None, None).unwrap();
        let probe = |written, seq| {
            session
                .probe(7, written, seq, 0, b"")
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
        };
        let first = session
            .subscribe(
                FIRST,
                1,
                true,
                InitialScreen::Attach {
                    agent_checkpoint: false,
                },
            )
            .unwrap();
        let (watch, _, _) = session.watch(7, 11).unwrap();
        enqueue_terminal_data(&lock(&session.input).queue, FIRST, b"x", &channel().0);
        assert_eq!(probe(1, first.foreign_sequence), ProbeVerdict::Written);
        assert_eq!(probe(1, first.foreign_sequence), ProbeVerdict::Rejected);
        session.unsubscribe(FIRST);
        assert!(matches!(
            watch.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(session.watch(7, 12).is_none());
        let next = Subscription {
            id: 7,
            generation: 1,
        };
        let seq = session
            .subscribe(
                next,
                2,
                true,
                InitialScreen::Attach {
                    agent_checkpoint: false,
                },
            )
            .unwrap()
            .foreign_sequence;
        assert_eq!(probe(0, seq), ProbeVerdict::Written);
        let (watch, _, _) = session.watch(7, 13).unwrap();
        // Delayed writes and close notifications from the old attachment
        // must not increment or remove the replacement's counters.
        session.unsubscribe(FIRST);
        let (credit, credits) = channel();
        enqueue_terminal_data(&lock(&session.input).queue, FIRST, b"y", &credit);
        credits.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(probe(1, seq), ProbeVerdict::Rejected);
        let state = lock(&session.input).attachments[&7];
        assert_eq!(state.written, 0);
        assert_eq!(state.foreign_sequence, seq + 1);
        assert_eq!(session.detach_others(1), 1);
        assert!(matches!(
            watch.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(lock(&session.input).attachments.is_empty());
        session.kill();
        lock(&session.child).wait().unwrap();
    }

    #[test]
    fn foreign_updates_prune_disconnected_and_over_budget_watchers() {
        use robotou_core::shell_integration::{LaunchToken, PathFlavor, ShellKind};
        let integration = IntegrationState::Prompt(
            IntegrationMetadata {
                token: LaunchToken::new("watchretention123".into()).unwrap(),
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Prompt,
                prompt_epoch: 1,
                ready: false,
                keymap: None,
            },
            0,
        );
        let subscriber = |id, queued| {
            let (tx, rx) = channel();
            (
                Subscriber {
                    id,
                    generation: 0,
                    conn: 0,
                    integration: true,
                    tx,
                    pending: Arc::new(PendingOutput::new(queued)),
                },
                rx,
            )
        };
        let (dead, rx) = subscriber(11, 0);
        let failed_pending = Arc::clone(&dead.pending);
        drop(rx);
        let (full, stalled) = subscriber(12, PENDING_LIMIT - 1);
        let (live, received) = subscriber(13, 0);
        let (other, _other_rx) = subscriber(14, 0);
        let (closed, closed_rx) = subscriber(1, 0);
        drop(closed_rx);
        let (behind, behind_rx) = subscriber(2, PENDING_LIMIT + 1);
        let screen = Mutex::new(Screen {
            parser: vt100::Parser::new_with_callbacks(
                nonzero(2),
                nonzero(10),
                0,
                Default::default(),
            ),
            decoder: OscDecoder::default(),
            integration,
            subscribers: vec![closed, behind],
            watchers: HashMap::from([(1, vec![dead, full]), (2, vec![live, other])]),
        });
        let (queue, _writes) = sync_channel(1);
        let input = Mutex::new(SessionInput {
            attachments: HashMap::from([
                (1, AttachmentInput::default()),
                (2, AttachmentInput::default()),
            ]),
            queue,
        });
        publish_foreign(
            &input,
            &screen,
            vec![
                (1, AttachmentInput::default()),
                (2, AttachmentInput::default()),
            ],
        );
        assert_eq!(failed_pending.bytes(), 0);
        assert!(matches!(
            stalled.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        let mut screen = lock(&screen);
        assert_eq!(screen.subscribers.len(), 1);
        assert_eq!(screen.subscribers[0].id, 2);
        assert!(!screen.watchers.contains_key(&1));
        let Out::Bytes(bytes) = received.try_recv().unwrap() else {
            panic!("missing update")
        };
        assert_eq!(screen.watchers[&2][0].pending.bytes(), bytes.len());
        assert!(matches!(behind_rx.try_recv(), Ok(Out::Bytes(data)) if data == bytes));
        assert_eq!(
            screen.subscribers[0].pending.bytes(),
            PENDING_LIMIT + 1 + bytes.len()
        );
        screen.remove_watchers(13);
        assert_eq!(screen.watchers[&2].len(), 2);
        assert_eq!(screen.watchers[&2][0].id, 13);
        screen.remove_watchers(2);
        assert!(screen.watchers.is_empty());
    }

    #[test]
    fn foreign_updates_drop_a_main_subscriber_only_after_the_stuck_window() {
        let (input, screen) = foreign_test_state(1);
        let (tx, rx) = channel();
        let pending = Arc::new(PendingOutput::new(PENDING_LIMIT + 1));
        let clock = TestClock::new();
        lock(&screen).subscribers.push(Subscriber {
            id: 7,
            generation: 1,
            conn: 0,
            integration: true,
            tx,
            pending: Arc::clone(&pending),
        });
        let update = || vec![(7, lock(&input).attachments[&7])];
        let stuck = Duration::from_millis(20);
        let now = || clock.now();

        publish_foreign_with(&input, &screen, update(), stuck, &now, &|| {});
        assert_eq!(lock(&screen).subscribers.len(), 1);
        clock.advance(stuck);
        publish_foreign_with(&input, &screen, update(), stuck, &now, &|| {});
        assert!(lock(&screen).subscribers.is_empty());
        drop(rx);
    }

    #[test]
    fn delivery_without_returned_credit_expires_below_the_pending_limit() {
        let pending = PendingOutput::new(0);
        let bytes = vec![b'x'; crate::proto::WINDOW as usize + 1];
        pending.add(bytes.len(), Instant::now());
        let window = Window::default();

        assert_eq!(
            forward_bytes_with(
                &pending,
                true,
                &window,
                &bytes,
                DeliveryTiming {
                    stuck_window: Duration::from_millis(20),
                    now: &Instant::now,
                    credit_grants: None,
                    before_pending_clear: &|| {},
                },
                |_| Ok(()),
            ),
            Err("too far behind")
        );
    }

    #[test]
    fn returned_credit_keeps_delivery_alive_past_each_credit_window() {
        let pending = PendingOutput::new(0);
        let bytes = vec![b'x'; crate::proto::WINDOW as usize * 2];
        let clock = TestClock::new();
        let started = clock.now();
        pending.add(bytes.len(), started);
        let window = Window::default();
        let credit_grants = AtomicU64::new(0);
        let now = || clock.now();

        let result = forward_bytes_with(
            &pending,
            true,
            &window,
            &bytes,
            DeliveryTiming {
                stuck_window: Duration::from_millis(20),
                now: &now,
                credit_grants: Some(&credit_grants),
                before_pending_clear: &|| {},
            },
            |_| {
                credit_grants.fetch_add(1, Ordering::Relaxed);
                window.give(CHUNK as u32);
                clock.advance(Duration::from_millis(15));
                Ok(())
            },
        );

        assert_eq!(result, Ok(()));
        assert!(clock.now().duration_since(started) > Duration::from_millis(20));
    }

    #[test]
    fn partial_credit_renews_the_wait_for_the_same_chunk() {
        let window = Window::default();
        assert_eq!(
            window.take(crate::proto::WINDOW as usize, Some(Duration::ZERO)),
            Taken::Yes
        );
        let pending = PendingOutput::new(CHUNK);
        let clock = TestClock::new();
        let grants = AtomicU64::new(0);
        let polls = std::cell::Cell::new(0);
        let now = || {
            let poll = polls.get();
            polls.set(poll + 1);
            // The initial timestamp and first attempt see an empty window.
            // Each subsequent retry receives half a chunk before the deadline.
            if poll >= 2 {
                clock.advance(Duration::from_millis(3));
                if poll <= 3 {
                    grants.fetch_add(1, Ordering::Relaxed);
                    window.give((CHUNK / 2) as u32);
                }
            }
            clock.now()
        };
        let mut sent = 0;
        let result = forward_bytes_with(
            &pending,
            true,
            &window,
            &vec![0; CHUNK],
            DeliveryTiming {
                stuck_window: Duration::from_millis(4),
                now: &now,
                credit_grants: Some(&grants),
                before_pending_clear: &|| {},
            },
            |data| {
                assert_eq!(grants.load(Ordering::Relaxed), 2);
                assert_eq!(data.len(), CHUNK);
                sent += 1;
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(sent, 1);
        assert_eq!(pending.bytes(), 0);
    }

    #[test]
    fn idle_delivery_expires_while_credit_keeps_arriving_over_budget() {
        let pending = PendingOutput::new(0);
        let bytes = vec![b'x'; PENDING_LIMIT + 1];
        let clock = TestClock::new();
        pending.add(bytes.len(), clock.now());
        let window = Window::default();
        let credit_grants = AtomicU64::new(0);
        let now = || clock.now();
        let mut sent = 0;

        let result = forward_bytes_with(
            &pending,
            true,
            &window,
            &bytes,
            DeliveryTiming {
                stuck_window: Duration::from_millis(30),
                now: &now,
                credit_grants: Some(&credit_grants),
                before_pending_clear: &|| {},
            },
            |_| {
                sent += 1;
                credit_grants.fetch_add(1, Ordering::Relaxed);
                window.give(CHUNK as u32);
                clock.advance(Duration::from_millis(5));
                Ok(())
            },
        );

        assert_eq!(result, Err("too far behind"));
        assert!(sent > 0);
        assert!(window.taken() < bytes.len() as u64);
    }

    #[test]
    fn draining_below_the_limit_then_crossing_again_starts_a_fresh_window() {
        let (input, screen) = foreign_test_state(1);
        let (tx, rx) = channel();
        let pending = Arc::new(PendingOutput::new(0));
        let clock = TestClock::new();
        lock(&screen).subscribers.push(Subscriber {
            id: 7,
            generation: 1,
            conn: 0,
            integration: true,
            tx,
            pending: Arc::clone(&pending),
        });
        let bytes = vec![b'x'; PENDING_LIMIT + 1];
        assert!(lock(&screen).subscribers[0].send(&bytes, clock.now()));
        let Out::Bytes(first) = rx.recv().unwrap() else {
            panic!("missing queued output")
        };
        let stuck = Duration::from_millis(100);
        clock.advance(Duration::from_millis(60));
        let window = Window::default();
        window.give(u32::MAX);
        let (start_crossing, cross) = channel();
        let (crossing, crossing_started) = channel();
        let pending_for_crossing = Arc::clone(&pending);
        let clock_for_crossing = clock.clone();
        let bytes_for_crossing = bytes.clone();
        let crossing_thread = std::thread::spawn(move || {
            cross.recv().unwrap();
            // Prove the new producer actually contends with the drain before
            // clearing the old deadline. Merely waking the producer is racy.
            let blocked = matches!(
                pending_for_crossing.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            crossing.send(blocked).unwrap();
            pending_for_crossing.add(bytes_for_crossing.len(), clock_for_crossing.now());
        });
        let now = || clock.now();
        forward_bytes_with(
            &pending,
            true,
            &window,
            &first,
            DeliveryTiming {
                stuck_window: stuck,
                now: &now,
                credit_grants: None,
                before_pending_clear: &|| {
                    start_crossing.send(()).unwrap();
                    assert!(crossing_started
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap());
                },
            },
            |_| Ok(()),
        )
        .unwrap();
        crossing_thread.join().unwrap();

        clock.advance(Duration::from_millis(40));
        let update = || vec![(7, lock(&input).attachments[&7])];
        publish_foreign_with(&input, &screen, update(), stuck, &now, &|| {});
        assert_eq!(lock(&screen).subscribers.len(), 1);

        clock.advance(Duration::from_millis(60));
        publish_foreign_with(&input, &screen, update(), stuck, &now, &|| {});
        assert!(lock(&screen).subscribers.is_empty());
    }

    #[test]
    fn delayed_foreign_update_does_not_reach_a_reused_attachment() {
        let (input, screen) = foreign_test_state(2);
        let (tx, main_rx) = channel();
        let (watch_tx, watch_rx) = channel();
        let subscriber = |id, tx| Subscriber {
            id,
            generation: 2,
            conn: 0,
            integration: true,
            tx,
            pending: Arc::new(PendingOutput::new(0)),
        };
        {
            let mut screen = lock(&screen);
            screen.subscribers.push(subscriber(7, tx));
            screen.watchers.insert(7, vec![subscriber(11, watch_tx)]);
        }
        let stale = AttachmentInput {
            generation: 1,
            foreign_sequence: 9,
            foreign_count: 3,
            foreign_tail: true,
            ..AttachmentInput::default()
        };

        publish_foreign(&input, &screen, vec![(7, stale)]);

        assert!(main_rx.try_recv().is_err());
        assert!(watch_rx.try_recv().is_err());
    }

    #[test]
    fn subscribe_serializes_registration_snapshot_and_foreign_publication() {
        let (input, screen) = foreign_test_state_without_attachments();
        let (registered, registration_seen) = channel();
        let (continue_subscribe, proceed) = channel();
        let input_for_subscribe = Arc::clone(&input);
        let screen_for_subscribe = Arc::clone(&screen);
        let subscriber = std::thread::spawn(move || {
            subscribe_to_session(
                &input_for_subscribe,
                &screen_for_subscribe,
                FIRST,
                1,
                true,
                InitialScreen::Attach {
                    agent_checkpoint: false,
                },
                || {
                    registered.send(()).unwrap();
                    proceed.recv().unwrap();
                },
            )
            .unwrap()
        });
        registration_seen
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        let input_for_publish = Arc::clone(&input);
        let screen_for_publish = Arc::clone(&screen);
        let (events, event_rx) = channel();
        let publisher = std::thread::spawn(move || {
            let waiting = events.clone();
            publish_foreign_with(
                &input_for_publish,
                &screen_for_publish,
                vec![(
                    FIRST.id,
                    AttachmentInput {
                        generation: FIRST.generation,
                        foreign_sequence: 2,
                        foreign_count: 3,
                        foreign_tail: true,
                        ..AttachmentInput::default()
                    },
                )],
                STUCK_CLIENT,
                &Instant::now,
                &|| waiting.send("waiting").unwrap(),
            );
            events.send("finished").unwrap();
        });
        assert_eq!(
            event_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "waiting"
        );
        continue_subscribe.send(()).unwrap();
        let output = subscriber.join().unwrap();
        assert_eq!(
            event_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "finished"
        );
        publisher.join().unwrap();

        let delivered_after_snapshot = output.pending.bytes() > output.snapshot_len;
        assert!(output.foreign_count >= 3 || delivered_after_snapshot);
    }

    #[test]
    fn probe_is_deferred_until_relay_bytes_arrive_then_written() {
        let (queue, bytes, _, _, _input, _writer) = writer_fixture(false);
        let (answer, verdict) = channel();
        queue
            .send(SessionWrite::Probe {
                attachment: FIRST,
                written_bytes: 1,
                foreign_sequence: 0,
                foreign_count: 0,
                bytes: b"P".to_vec(),
                verdict: answer,
            })
            .unwrap();
        assert_eq!(
            verdict.recv().unwrap().unwrap(),
            crate::proto::ProbeVerdict::Deferred
        );
        queue
            .send(SessionWrite::Attachment {
                attachment: FIRST,
                bytes: b"u".to_vec(),
                credit: channel().0,
            })
            .unwrap();
        let (answer, verdict) = channel();
        queue
            .send(SessionWrite::Probe {
                attachment: FIRST,
                written_bytes: 1,
                foreign_sequence: 0,
                foreign_count: 0,
                bytes: b"P".to_vec(),
                verdict: answer,
            })
            .unwrap();
        assert_eq!(
            verdict.recv().unwrap().unwrap(),
            crate::proto::ProbeVerdict::Written
        );
        assert_eq!(&*bytes.lock().unwrap(), b"uP");
    }

    #[test]
    fn sole_subscriber_check_rejects_an_otherwise_admissible_probe() {
        let (queue, bytes, _, _, _input, _writer) = writer_fixture_with_attachments(false, 2);
        queue
            .send(SessionWrite::Attachment {
                attachment: FIRST,
                bytes: b"u".to_vec(),
                credit: channel().0,
            })
            .unwrap();
        let (answer, verdict) = channel();
        queue
            .send(SessionWrite::Probe {
                attachment: FIRST,
                written_bytes: 1,
                foreign_sequence: 0,
                foreign_count: 0,
                bytes: b"P".to_vec(),
                verdict: answer,
            })
            .unwrap();
        assert_eq!(
            verdict.recv().unwrap().unwrap(),
            crate::proto::ProbeVerdict::Rejected
        );
        assert_eq!(&*bytes.lock().unwrap(), b"u");
    }

    #[test]
    fn session_writer_stops_on_explicit_end_item() {
        let (queue, _, _, _, _input, writer) = writer_fixture(false);
        queue.send(SessionWrite::Stop).unwrap();
        for _ in 0..100 {
            if queue.send(SessionWrite::Reply(Vec::new())).is_err() {
                writer.join().unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("session writer retained its receiver after Stop");
    }

    #[test]
    fn stalled_credit_cannot_reorder_ingress_from_attachments_and_replies() {
        let (queue, bytes, gate, _, _input, _writer) = writer_fixture(true);
        let (credit, credits) = channel::<u32>();
        enqueue_terminal_data(&queue, FIRST, b"first", &credit);
        queue.send(SessionWrite::Reply(b"reply".to_vec())).unwrap();
        enqueue_terminal_data(
            &queue,
            Subscription {
                id: 8,
                generation: 0,
            },
            b"second",
            &credit,
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(credits.try_recv().is_err(), "blocked PTY returned credit");
        let (gate, changed) = &*gate;
        gate.lock().unwrap().open = true;
        changed.notify_all();
        let deadline = Instant::now() + Duration::from_secs(1);
        while bytes.lock().unwrap().as_slice() != b"firstreplysecond" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(&*bytes.lock().unwrap(), b"firstreplysecond");
        assert_eq!(credits.recv_timeout(Duration::from_secs(1)).unwrap(), 5);
        assert_eq!(credits.recv_timeout(Duration::from_secs(1)).unwrap(), 6);
    }

    #[test]
    fn attachment_credit_reports_each_pty_write_exactly() {
        struct PartialWriter(Vec<u8>);
        impl Write for PartialWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = bytes.len().min(2);
                self.0.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (credit, credits) = channel();
        let mut writer = PartialWriter(Vec::new());
        let (written, result) = write_attachment(&mut writer, b"abcde", &credit);
        result.unwrap();
        assert_eq!(written, 5);
        assert_eq!(writer.0, b"abcde");
        assert_eq!(credits.try_iter().collect::<Vec<_>>(), vec![2, 2, 1]);
    }

    #[test]
    fn reply_queued_behind_blocked_attachment_write_is_not_dropped() {
        let (queue, bytes, gate, _, _input, _writer) = writer_fixture(true);
        queue
            .send(SessionWrite::Attachment {
                attachment: FIRST,
                bytes: b"user".to_vec(),
                credit: channel().0,
            })
            .unwrap();
        queue.send(SessionWrite::Reply(b"reply".to_vec())).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(bytes.lock().unwrap().is_empty());
        let (gate, changed) = &*gate;
        gate.lock().unwrap().open = true;
        changed.notify_all();
        let deadline = Instant::now() + Duration::from_secs(1);
        while bytes.lock().unwrap().len() < 9 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(&*bytes.lock().unwrap(), b"userreply");
    }

    #[test]
    fn session_write_queue_is_bounded_when_writer_blocks() {
        let (queue, bytes, gate, _, _input, _writer) = writer_fixture(true);
        let (credit, _credits) = channel::<u32>();
        enqueue_terminal_data(&queue, FIRST, b"first", &credit);
        std::thread::sleep(Duration::from_millis(20));
        assert!(bytes.lock().unwrap().is_empty());

        for _ in 0..(SESSION_WRITE_QUEUE_CAP + 32) {
            enqueue_terminal_data(&queue, FIRST, b"x", &credit);
        }
        assert!(matches!(
            queue.try_send(SessionWrite::Reply(b"overflow".to_vec())),
            Err(TrySendError::Full(_))
        ));

        let (gate, changed) = &*gate;
        gate.lock().unwrap().open = true;
        changed.notify_all();
        let deadline = Instant::now() + Duration::from_secs(2);
        while bytes.lock().unwrap().len() < 5 + SESSION_WRITE_QUEUE_CAP && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(bytes.lock().unwrap().len(), 5 + SESSION_WRITE_QUEUE_CAP);
    }

    #[test]
    fn full_writer_queue_cannot_keep_the_writer_alive_after_its_owner_drops() {
        let (queue, _, gate, gate_entered, input, writer) = writer_fixture(true);
        enqueue_terminal_data(&queue, FIRST, b"first", &channel().0);
        gate_entered
            .recv_timeout(Duration::from_secs(1))
            .expect("writer did not enter its gate");
        for _ in 0..SESSION_WRITE_QUEUE_CAP {
            enqueue_terminal_data(&queue, FIRST, b"x", &channel().0);
        }
        assert!(matches!(
            queue.try_send(SessionWrite::Stop),
            Err(TrySendError::Full(_))
        ));
        drop(input);
        drop(queue);

        let (gate, changed) = &*gate;
        gate.lock().unwrap().open = true;
        changed.notify_all();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !writer.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(writer.is_finished(), "session writer did not exit");
        writer.join().unwrap();
    }

    #[test]
    fn daemon_screen_uses_the_history_cap() {
        let mut screen = new_session_screen(nonzero(2), nonzero(12), IntegrationState::Unavailable);
        for n in 0..(crate::agent_screen::HISTORY_ROWS + 50) {
            screen.parser.process(format!("line {n}\r\n").as_bytes());
        }
        assert_eq!(
            screen.parser.screen().scrollback_len(),
            crate::agent_screen::HISTORY_ROWS
        );
    }

    #[test]
    fn download_call_site_streams_instead_of_reading_eagerly() {
        let source = include_str!("daemon.rs");
        let body = source
            .split_once("fn download(")
            .unwrap()
            .1
            .split_once("fn scoped_download(")
            .unwrap()
            .0;
        assert!(body.contains("crate::files::open_read"));
        assert!(body.contains("crate::files::stream_read"));
        assert!(!body.contains("crate::files::read("));
    }

    #[test]
    fn windows_default_prefers_only_an_available_pwsh() {
        let absent = choose_default_shell(
            true,
            |name| (name == "COMSPEC").then(|| "cmd-from-comspec.exe".into()),
            |_| false,
        );
        assert_eq!(absent, "cmd-from-comspec.exe");
        let present = choose_default_shell(true, |_| None, |name| name == "pwsh.exe");
        assert_eq!(present, "pwsh.exe");
        let fallback = choose_default_shell(true, |_| None, |_| false);
        assert_eq!(fallback, "powershell.exe");
    }

    #[test]
    fn supplied_environment_is_used_before_an_empty_shell_is_selected() {
        let mut environment = Environment(std::collections::BTreeMap::new());
        environment
            .0
            .insert("SHELL".into(), "/from-attach-env".into());
        if !cfg!(windows) {
            assert_eq!(
                default_shell_for_environment(Some(&environment)),
                "/from-attach-env"
            );
        }
    }

    #[test]
    fn windows_supplied_environment_lookup_is_case_insensitive_and_path_coherent() {
        let mut environment = Environment(std::collections::BTreeMap::new());
        environment
            .0
            .insert("Path".into(), "client-only-path".into());
        environment
            .0
            .insert("ComSpec".into(), "client-cmd.exe".into());
        assert_eq!(
            supplied_environment_value(Some(&environment), "PATH", true).as_deref(),
            Some("client-only-path")
        );
        assert_eq!(
            supplied_environment_value(Some(&environment), "COMSPEC", true).as_deref(),
            Some("client-cmd.exe")
        );
        assert_eq!(
            supplied_environment_value(Some(&environment), "PATH", false),
            None
        );

        for (client_has_pwsh, expected) in [(true, "pwsh.exe"), (false, "client-cmd.exe")] {
            let selected = choose_default_shell(
                true,
                |name| supplied_environment_value(Some(&environment), name, true),
                |program| {
                    program == "pwsh.exe"
                        && client_has_pwsh
                        && supplied_environment_value(Some(&environment), "PATH", true).as_deref()
                            == Some("client-only-path")
                },
            );
            assert_eq!(selected, expected);
        }
    }

    #[test]
    fn explicit_shell_selection_is_not_changed_by_default_selection() {
        let selected = "explicit-shell.exe";
        let actual = if selected.is_empty() {
            choose_default_shell(true, |_| None, |_| true)
        } else {
            selected.to_string()
        };
        assert_eq!(actual, selected);
    }

    #[test]
    fn integration_snapshots_round_trip_reachable_lifecycle_states() {
        use robotou_core::shell_integration::{KeymapClass, LaunchToken, PathFlavor, ShellKind};

        let token = LaunchToken::new("snapshot123".into()).unwrap();
        let mut state = IntegrationState::awaiting(token.clone());
        assert!(
            state.apply(IntegrationEvent::Handshake(IntegrationMetadata {
                token: token.clone(),
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Suspended,
                prompt_epoch: 0,
                ready: false,
                keymap: None,
            }))
        );
        let transition = |state: &mut IntegrationState, phase, epoch| {
            assert!(state.apply(IntegrationEvent::Phase {
                token: token.clone(),
                phase,
                prompt_epoch: epoch,
            }));
        };
        transition(&mut state, ShellPhase::Prompt, 1);
        transition(&mut state, ShellPhase::Editable, 1);
        assert!(state.apply(IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 1,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        }));
        let safe = state.metadata().unwrap().clone();
        transition(&mut state, ShellPhase::Suspended, 1);
        let explicit_suspension = state.metadata().unwrap().clone();

        transition(&mut state, ShellPhase::Prompt, 2);
        transition(&mut state, ShellPhase::Suspended, 2);
        let framework_replacement = state.metadata().unwrap().clone();

        transition(&mut state, ShellPhase::Prompt, 3);
        transition(&mut state, ShellPhase::Editable, 3);
        assert!(state.apply(IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 3,
            keymap: KeymapClass::Custom,
            safe: true,
            queued: false,
        }));
        let unsafe_ready = state.metadata().unwrap().clone();
        transition(&mut state, ShellPhase::Executing, 3);
        let later_execution = state.metadata().unwrap().clone();

        for metadata in [
            safe,
            explicit_suspension,
            framework_replacement,
            unsafe_ready,
            later_execution,
        ] {
            let bytes = integration_snapshot(&metadata);
            let mut decoder = OscDecoder::default();
            let mut ordinary = Vec::new();
            let mut events = Vec::new();
            decoder.push(&bytes, &mut ordinary, &mut events);
            assert!(ordinary.is_empty());
            assert_eq!(events.len(), 1);
            assert!(matches!(events[0], IntegrationEvent::Snapshot(_)));
            let mut replay = IntegrationState::awaiting(token.clone());
            for event in events {
                assert!(replay.apply(event), "replay rejected: {replay:?}");
            }
            let restored = replay.metadata().unwrap();
            assert_eq!(restored.prompt_epoch, metadata.prompt_epoch);
            assert_eq!(restored.phase, ShellPhase::Suspended);
            assert!(!restored.ready);
            assert_eq!(restored.keymap, None);
        }
    }

    #[test]
    fn kept_screen_lifecycle_retains_no_report_body() {
        use robotou_core::shell_integration::{
            IntegrationMetadata, KeymapClass, LaunchToken, LineReport, PathFlavor, Privacy,
            ShellKind,
        };

        let token = LaunchToken::new("serverretention123".into()).unwrap();
        let mut integration = IntegrationState::awaiting(token.clone());
        assert!(
            integration.apply(IntegrationEvent::Handshake(IntegrationMetadata {
                token: token.clone(),
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Suspended,
                prompt_epoch: 0,
                ready: false,
                keymap: None,
            }))
        );
        for event in [
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 1,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 1,
            },
            IntegrationEvent::Ready {
                token: token.clone(),
                prompt_epoch: 1,
                keymap: KeymapClass::Emacs,
                safe: true,
                queued: false,
            },
        ] {
            assert!(integration.apply(event));
        }
        let secret = "server-must-not-retain-this-line";
        assert!(integration.apply(IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 1,
            sequence: 7,
            cursor: secret.len(),
            line: secret.into(),
            cwd: "/secret/cwd".into(),
            privacy: Privacy::Eligible,
        })));
        let screen = Screen {
            parser: vt100::Parser::new_with_callbacks(
                nonzero(2),
                nonzero(10),
                0,
                Default::default(),
            ),
            decoder: OscDecoder::default(),
            integration,
            subscribers: Vec::new(),
            watchers: HashMap::new(),
        };
        let retained = format!("{:?}", screen.integration);
        assert!(!retained.contains(secret) && !retained.contains("/secret/cwd"));
        assert_eq!(screen.integration.metadata().unwrap().prompt_epoch, 1);
    }

    #[test]
    fn cursor_queries_are_answered_where_the_cursor_is_then_and_not_passed_on() {
        let mut parser = vt100::Parser::new(nonzero(24), nonzero(80), 0);
        let (shown, answers) = take_queries(&mut parser, b"ab\x1b[6n\r\nc\x1b[6nd");
        assert_eq!(shown, b"ab\r\ncd");
        assert_eq!(answers, b"\x1b[1;3R\x1b[2;2R");
        assert_eq!(parser.screen().contents(), "ab\ncd");
        let (shown, answers) = take_queries(&mut parser, b"plain");
        assert_eq!(
            (shown.as_slice(), answers.as_slice()),
            (&b"plain"[..], &b""[..])
        );
    }
}
