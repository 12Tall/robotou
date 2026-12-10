//! One shell session: a PTY with a child process, and a vt100 screen that a reader thread
//! fills. A detached session has no PTY. It echoes what is written to it, which lets tests
//! see the input without starting a shell. A session on a host (M8-5) has no PTY here either:
//! it is shown through the host's robotou server, on the connection the workspace uses (see
//! [`use_host`]).

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use robotou_core::t;

/// The program name that stands for a session on the host: `[robotou:host, <session>, <cwd>]`.
pub const HOST_PROGRAM: &str = "robotou:host";

/// Makes the connection to the host's robotou server, for sessions shown there.
pub type HostDialer = Arc<dyn Fn() -> std::io::Result<robotou_server::Client> + Send + Sync>;

static HOST: Mutex<Option<HostDialer>> = Mutex::new(None);

/// The connection to use for sessions on the host while a remote workspace whose host has
/// robotou's server is open; `None` when it closes.
pub fn use_host(dialer: Option<HostDialer>) {
    *HOST.lock().unwrap_or_else(PoisonError::into_inner) = dialer;
}

/// Exit code standing for "the connection was lost", as `ssh` reports it.
const LOST: u32 = 255;

/// Scrollback lines kept by each session.
pub const SCROLLBACK: usize = 2000;
/// Size of one read from a PTY.
const READ_CHUNK: usize = 8192;
/// Input waiting for one host terminal. A write that crosses it is refused whole.
pub const HOST_INPUT_LIMIT: usize = 4 * 1024 * 1024;
/// Leaves time inside a caller's deadline to send the end request after stopping stuck input.
const HOST_END_RESERVE: Duration = Duration::from_millis(50);
/// How long a manual End waits without input making progress.
const HOST_END_STALL: Duration = Duration::from_secs(2);
/// How long a killing cleanup waits for the server to forget the session.
const HOST_NAME_REAP: Duration = Duration::from_secs(2);
/// How often a killing cleanup checks whether the session is gone.
const HOST_NAME_POLL: Duration = Duration::from_millis(20);

type HostNameTurns = Mutex<HashMap<(usize, String), Weak<HostNameTurn>>>;

/// Turns for one `(connection, session name)` have two states. Enqueuing and dropping jobs only
/// change `waiting`:
/// - `Idle`: no worker owns the name; only the front job's worker changes it to `Running`.
/// - `Running(id)`: that worker owns one attach request or one whole cleanup; only its guard
///   changes it back to `Idle`. A live attachment owns no turn.
struct HostNameTurnState {
    phase: HostNameTurnPhase,
    next: u64,
    waiting: VecDeque<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostNameTurnPhase {
    Idle,
    Running(u64),
}

struct HostNameTurn {
    state: Mutex<HostNameTurnState>,
    changed: Condvar,
}

struct HostNameJob {
    turn: Arc<HostNameTurn>,
    id: Option<u64>,
}

struct HostNameGuard {
    turn: Arc<HostNameTurn>,
    id: u64,
}

/// Attachments and cleanups of one name take turns, but live attachments do not hold one.
static HOST_NAME_TURNS: OnceLock<HostNameTurns> = OnceLock::new();

/// Rows and columns of a terminal.
pub type Size = (u16, u16);

/// Raises both dimensions to at least one cell.
pub fn clamp_size((rows, cols): Size) -> Size {
    (rows.max(1), cols.max(1))
}

pub use robotou_server::default_shell;

/// A short name for a shell program, such as `bash` for `/usr/bin/bash`.
pub fn shell_name(program: &str) -> String {
    Path::new(program)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "shell".into())
}

/// The screen of a session, with what its program asked to copy.
pub type Parser = vt100::Parser<Copies>;

/// Most text one copy from a program may hold; a longer one is dropped.
const MAX_COPY: usize = 1 << 20;

/// Text the program in a session asked to put on the clipboard with OSC 52 (as Claude Code,
/// tmux and vim do), not yet taken by the pane.
#[derive(Default)]
pub struct Copies(Vec<String>);

impl vt100::Callbacks for Copies {
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        use base64::Engine as _;
        if data.len() > MAX_COPY.div_ceil(3) * 4 {
            return;
        }
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return;
        };
        if let Ok(text) = String::from_utf8(bytes) {
            if !text.is_empty() {
                self.0.push(text);
            }
        }
    }
}

/// Locks a parser, recovering from a poisoned lock (the parser state is still usable).
pub fn lock(parser: &Mutex<Parser>) -> MutexGuard<'_, Parser> {
    parser.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_parser(size: Size) -> Parser {
    vt100::Parser::new_with_callbacks(
        nonzero(size.0),
        nonzero(size.1),
        SCROLLBACK,
        Copies::default(),
    )
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

fn pty_size((rows, cols): Size) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// The live part of a session: the PTY master, its writer and the child process.
struct Pty {
    master: Box<dyn MasterPty + Send>,
    /// Shared with the reader, which answers the terminal queries the program sends.
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn Child + Send + Sync>,
}

/// Work that changes one attachment. The worker takes these in order.
enum HostOperation {
    Input { target: HostTarget, bytes: Vec<u8> },
    Resize { target: HostTarget, size: Size },
    Close(HostCleanup),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostTarget {
    /// Input kept until the first attachment succeeds.
    First,
    /// A resize made while an attachment is being opened.
    Pending,
    Attachment(u64),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HostClose {
    /// A closed tab detaches an attachment, but ends a session a late attachment just made.
    Normal,
    /// Leaving robotou deliberately keeps even a session made by a late attachment.
    Preserve,
    /// Quit and an explicit end stop the session on the host.
    Kill,
}

struct HostCleanup {
    mode: HostClose,
    turn: Option<HostNameJob>,
}

struct HostAttach {
    id: u64,
    client: robotou_server::Client,
    size: Size,
    turn: HostNameJob,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostPhase {
    Waiting,
    Connecting { id: u64 },
    Attached(u64),
    Closed,
}

pub(crate) enum HostEvent {
    Attached,
    AttachFailed { connection: bool, error: String },
}

struct HostState {
    phase: HostPhase,
    attach: Option<HostAttach>,
    operations: VecDeque<HostOperation>,
    input_bytes: usize,
    current_size: Size,
    next_attachment: u64,
    ever_attached: bool,
    closing: Option<HostClose>,
    close_deadline: Option<Instant>,
    close_stall: Option<Duration>,
    last_progress: Instant,
    name_turn: Option<Arc<HostNameTurn>>,
    worker: Option<u64>,
    done: bool,
    events: VecDeque<HostEvent>,
}

struct HostShared {
    session: String,
    dir: String,
    state: Mutex<HostState>,
    changed: Condvar,
    parser: Arc<Mutex<Parser>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    ended: Arc<Mutex<Option<u32>>>,
    /// Another robotou took the session for itself: not to be shown again on its own.
    detached: Arc<AtomicBool>,
}

/// The live part of a session on the host. Its worker owns every blocking write.
struct OnHost {
    shared: Arc<HostShared>,
    dialer: HostDialer,
}

/// A shell (or a detached stand-in) with its screen and state.
pub struct TermSession {
    /// Name shown on the sub-tab.
    pub name: String,
    pub(crate) scroll_content: robotou_core::scrollbar::ScrollContent,
    /// Directory the session was started in.
    pub cwd: PathBuf,
    pty: Option<Pty>,
    host: Option<OnHost>,
    parser: Arc<Mutex<Parser>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    size: Size,
    /// Output arrived while the session was not shown; cleared when it is shown.
    pub(crate) unread: bool,
    /// Bytes written to a detached session, kept for tests.
    unsent: Vec<u8>,
    /// How the child ended, once it has been reaped.
    status: Option<portable_pty::ExitStatus>,
    /// Set for a session that is started again after a lost connection (a remote terminal).
    pub relaunch: Option<crate::relaunch::Relaunch>,
    /// The local session its shell is kept in (see [`crate::kept`]).
    pub kept: Option<String>,
}

impl TermSession {
    /// Starts `program` in a new PTY of `size`, in `cwd`.
    pub fn spawn(name: &str, cwd: &Path, size: Size, program: &str) -> Result<TermSession> {
        TermSession::spawn_argv(name, cwd, size, program, &[])
    }

    /// Starts `program` with `args` in a new PTY of `size`, in `cwd`.
    pub fn spawn_argv(
        name: &str,
        cwd: &Path,
        size: Size,
        program: &str,
        args: &[String],
    ) -> Result<TermSession> {
        TermSession::spawn_argv_with_host(name, cwd, size, program, args, None)
    }

    pub(crate) fn spawn_argv_with_host(
        name: &str,
        cwd: &Path,
        size: Size,
        program: &str,
        args: &[String],
        host: Option<&HostDialer>,
    ) -> Result<TermSession> {
        if program == HOST_PROGRAM {
            return TermSession::on_host(name, cwd, size, args, host.cloned());
        }
        let size = clamp_size(size);
        let pair = native_pty_system()
            .openpty(pty_size(size))
            .with_context(|| t!("cannot open a pseudo terminal"))?;
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        if cwd.is_dir() {
            cmd.cwd(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        // robotou may itself run inside tmux, but what runs in this terminal does not.
        cmd.env_remove("TMUX");
        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| t!("cannot start {program}", program))?;
        // The parent must not keep the slave open, or the reader never sees the end of output.
        drop(pair.slave);
        let reader = pair
            .master
            .try_clone_reader()
            .with_context(|| t!("cannot read from the terminal"))?;
        let writer = pair
            .master
            .take_writer()
            .with_context(|| t!("cannot write to the terminal"))?;

        let writer = Arc::new(Mutex::new(writer));
        let parser = Arc::new(Mutex::new(new_parser(size)));
        let dirty = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));
        spawn_reader(
            reader,
            Arc::clone(&writer),
            Arc::clone(&parser),
            Arc::clone(&dirty),
            Arc::clone(&exited),
        );
        Ok(TermSession {
            name: name.to_string(),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            cwd: cwd.to_path_buf(),
            pty: Some(Pty {
                master: pair.master,
                writer,
                child,
            }),
            host: None,
            parser,
            dirty,
            exited,
            size,
            unread: false,
            unsent: Vec::new(),
            status: None,
            relaunch: None,
            kept: None,
        })
    }

    /// The session `args[0]` on the host, made in `args[1]` when it is not there, shown through
    /// the host's server (see [`use_host`]). The attachment itself runs on its worker.
    fn on_host(
        name: &str,
        cwd: &Path,
        size: Size,
        args: &[String],
        host: Option<HostDialer>,
    ) -> Result<TermSession> {
        let [session, dir, ..] = args else {
            anyhow::bail!("{HOST_PROGRAM} needs a session name and a folder");
        };
        let dialer = match host {
            Some(dialer) => dialer,
            None => HOST
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or_else(|| anyhow::anyhow!(t!("no connection to the host's robotou server")))?,
        };
        let size = clamp_size(size);
        let parser = Arc::new(Mutex::new(new_parser(size)));
        let dirty = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(Mutex::new(None));
        let detached = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(HostShared {
            session: session.clone(),
            dir: dir.clone(),
            state: Mutex::new(HostState {
                phase: HostPhase::Waiting,
                attach: None,
                operations: VecDeque::new(),
                input_bytes: 0,
                current_size: size,
                next_attachment: 0,
                ever_attached: false,
                closing: None,
                close_deadline: None,
                close_stall: None,
                last_progress: Instant::now(),
                name_turn: None,
                worker: None,
                done: false,
                events: VecDeque::new(),
            }),
            changed: Condvar::new(),
            parser: Arc::clone(&parser),
            dirty: Arc::clone(&dirty),
            exited: Arc::clone(&exited),
            ended,
            detached,
        });
        let mut term = TermSession {
            name: name.to_string(),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            cwd: cwd.to_path_buf(),
            pty: None,
            host: Some(OnHost { shared, dialer }),
            parser,
            dirty,
            exited,
            size,
            unread: false,
            unsent: Vec::new(),
            status: None,
            relaunch: None,
            kept: None,
        };
        let _ = term.begin_host_attachment();
        Ok(term)
    }

    /// A session with no PTY. Writes are kept in [`TermSession::unsent`] and echoed on screen.
    pub fn detached(name: &str, cwd: &Path, size: Size) -> TermSession {
        let size = clamp_size(size);
        TermSession {
            name: name.to_string(),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            cwd: cwd.to_path_buf(),
            pty: None,
            host: None,
            parser: Arc::new(Mutex::new(new_parser(size))),
            dirty: Arc::new(AtomicBool::new(false)),
            exited: Arc::new(AtomicBool::new(false)),
            size,
            unread: false,
            unsent: Vec::new(),
            status: None,
            relaunch: None,
            kept: None,
        }
    }

    /// Starts this host session's next attachment. The dialer is nonblocking; attachment waits
    /// only on the worker.
    pub(crate) fn begin_host_attachment(&mut self) -> bool {
        let Some(host) = &self.host else {
            return false;
        };
        if !host.shared.can_start_attachment() {
            return false;
        }
        match (host.dialer)() {
            Ok(client) => host.shared.start_attachment(client),
            Err(error) => host.shared.attachment_not_started(error),
        }
    }

    pub(crate) fn take_host_events(&mut self) -> Vec<HostEvent> {
        let Some(host) = &self.host else {
            return Vec::new();
        };
        host.shared.take_events()
    }

    pub(crate) fn is_on_host(&self) -> bool {
        self.host.is_some()
    }

    pub(crate) fn host_was_shown(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.ever_attached())
    }

    pub(crate) fn host_session_name(&self) -> Option<&str> {
        self.host.as_ref().map(|host| host.shared.session.as_str())
    }

    pub(crate) fn host_is_shown(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.is_attached())
    }

    pub(crate) fn host_is_closing(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.is_closing())
    }

    pub(crate) fn host_attachment_succeeded(&mut self) {
        self.status = None;
    }

    /// Ends a host session after input already queued for its live attachment, no later than the
    /// caller's shutdown deadline. True when its worker owns the kill.
    pub(crate) fn end_host(&self, deadline: Instant) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.close(HostClose::Kill, Some(deadline), None))
    }

    /// Ends a host session by hand, after accepted input while it keeps making progress.
    pub(crate) fn end_host_when_stalled(&self) -> bool {
        self.host.as_ref().is_some_and(|host| {
            host.shared
                .close(HostClose::Kill, None, Some(HOST_END_STALL))
        })
    }

    /// Leaves host sessions running while robotou exits or switches workspaces.
    pub(crate) fn detach_host_for_exit(&self, deadline: Instant) {
        if let Some(host) = &self.host {
            host.shared.close(HostClose::Preserve, Some(deadline), None);
        }
    }

    pub(crate) fn wait_host_closed(&self, deadline: Instant) {
        if let Some(host) = &self.host {
            host.shared.wait_closed(deadline);
        }
    }

    /// The last `max` lines of the screen and the scrollback, oldest first, with trailing blank
    /// rows of the live screen dropped. The view is put back where it was.
    pub fn recent_lines(&self, max: usize) -> Vec<String> {
        let mut parser = lock(&self.parser);
        let saved = parser.screen().scrollback();
        let screen = parser.screen_mut();
        let cols = screen.size().1.get();
        let rows = usize::from(screen.size().0.get());
        let history = screen.scrollback_len();
        // Pages go bottom up. The page starting at absolute line `start` (scrollback lines come
        // first, then the live rows) is read with the view scrolled back `history - start` rows.
        let mut lines: Vec<String> = Vec::new();
        let mut end = history + rows;
        while end > 0 && lines.len() < max {
            let start = end.saturating_sub(rows);
            screen.set_scrollback(history - start);
            let page: Vec<String> = screen.rows(0, cols).collect();
            lines.extend(page.iter().take(end - start).rev().cloned());
            end = start;
        }
        screen.set_scrollback(saved);
        lines.reverse();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        let keep = lines.len().saturating_sub(max);
        lines.split_off(keep)
    }

    /// Text the program asked to copy since the last call, oldest first.
    pub fn take_copies(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.parser).callbacks_mut().0)
    }

    /// Runs `f` with the current screen (scrollback offset applied).
    pub fn screen_with<R>(&self, f: impl FnOnce(&vt100::Screen) -> R) -> R {
        let parser = lock(&self.parser);
        f(parser.screen())
    }

    /// True when the child process has closed its output.
    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    /// A session on the host that another robotou took for itself (it still runs there).
    pub fn taken_elsewhere(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.detached.load(Ordering::Relaxed))
    }

    /// Returns the dirty flag and clears it.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }

    /// Rows retained before the live screen.
    pub fn scrollback_len(&self) -> usize {
        lock(&self.parser).screen().scrollback_len()
    }

    /// Rows of scrollback currently shown; 0 is the live screen.
    pub fn scrollback(&self) -> usize {
        lock(&self.parser).screen().scrollback()
    }

    /// Moves the view into the scrollback; the parser clamps the value.
    pub fn set_scrollback(&self, rows: usize) {
        lock(&self.parser).screen_mut().set_scrollback(rows);
    }

    /// Bytes written to a detached session so far.
    pub fn unsent(&self) -> &[u8] {
        &self.unsent
    }

    /// Changes the size of the PTY and the parser when it differs from the current one.
    pub fn resize(&mut self, size: Size) {
        let size = clamp_size(size);
        if size == self.size {
            return;
        }
        self.size = size;
        lock(&self.parser).set_size(nonzero(size.0), nonzero(size.1));
        if let Some(pty) = &self.pty {
            if let Err(err) = pty.master.resize(pty_size(size)) {
                tracing::debug!("terminal resize failed: {err}");
            }
        }
        if let Some(host) = &self.host {
            host.shared.resize(size);
        }
    }

    /// Sends bytes to the shell. Writes to an exited session are dropped.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if let Some(host) = &self.host {
            return host
                .shared
                .write(bytes)
                .map_err(|()| t!("terminal input queue is full (4 MiB); nothing was sent"));
        }
        match &mut self.pty {
            Some(pty) => {
                if self.exited.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let mut writer = pty.writer.lock().unwrap_or_else(PoisonError::into_inner);
                let result = writer.write_all(bytes);
                let result = result.and_then(|()| writer.flush());
                if let Err(err) = result {
                    tracing::debug!("terminal write failed: {err}");
                }
            }
            None => {
                self.unsent.extend_from_slice(bytes);
                let echo: Vec<u8> = bytes
                    .iter()
                    .flat_map(|&b| {
                        if b == b'\r' {
                            vec![b'\r', b'\n']
                        } else {
                            vec![b]
                        }
                    })
                    .collect();
                lock(&self.parser).process(&echo);
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// The directory the shell is in now. On Linux this reads the child's `/proc` entry; the
    /// starting directory is used when that is not available.
    pub fn current_cwd(&self) -> PathBuf {
        self.pty
            .as_ref()
            .and_then(|pty| pty.child.process_id())
            .and_then(process_cwd)
            .unwrap_or_else(|| self.cwd.clone())
    }

    /// How the child ended, once its output has ended and it has been reaped; `None` while it
    /// runs (or for a detached session).
    pub fn exit_status(&mut self) -> Option<portable_pty::ExitStatus> {
        if !self.exited() {
            self.status = None;
            return None;
        }
        if self.status.is_none() {
            if let Some(pty) = &mut self.pty {
                self.status = pty.child.try_wait().ok().flatten();
            }
            if let Some(host) = &self.host {
                let code = *host
                    .shared
                    .ended
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.status = code.map(portable_pty::ExitStatus::with_exit_code);
            }
        }
        self.status.clone()
    }

    /// Clears the screen and the scrollback, then asks the program to draw itself again
    /// (Ctrl+L: a shell shows its prompt at the top).
    pub fn clear(&mut self) -> Result<(), String> {
        *lock(&self.parser) = new_parser(self.size);
        self.dirty.store(true, Ordering::Relaxed);
        self.write(b"\x0c")
    }

    /// Shows `text` on the screen as if the program had printed it (a note from robotou).
    pub fn note(&self, text: &str) {
        lock(&self.parser).process(text.as_bytes());
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Stops the child process (for a session on the host: stops showing it, and the host keeps
    /// it). Calling it again does nothing harmful.
    pub fn kill(&mut self) {
        if let Some(host) = self.host.take() {
            host.shared.close(HostClose::Normal, None, None);
        }
        if let Some(pty) = &mut self.pty {
            if let Err(err) = pty.child.kill() {
                tracing::debug!("terminal kill failed: {err}");
            }
            // Reap the child so it does not linger as a zombie process.
            let _ = pty.child.try_wait();
        }
    }
}

impl Drop for TermSession {
    fn drop(&mut self) {
        self.kill();
    }
}

impl HostShared {
    fn state(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn can_start_attachment(&self) -> bool {
        let state = self.state();
        state.closing.is_none()
            && !state.done
            && state.worker.is_none()
            && state.phase == HostPhase::Waiting
    }

    fn start_attachment(self: &Arc<Self>, client: robotou_server::Client) -> bool {
        let id = {
            let mut state = self.state();
            if state.closing.is_some()
                || state.done
                || state.worker.is_some()
                || state.phase != HostPhase::Waiting
            {
                return false;
            }
            state.next_attachment = state.next_attachment.wrapping_add(1);
            let id = state.next_attachment;
            let size = state.current_size;
            let name_turn = host_name_turn(&client, &self.session);
            let turn = name_turn.enqueue();
            state.phase = HostPhase::Connecting { id };
            state.attach = Some(HostAttach {
                id,
                client,
                size,
                turn,
            });
            state.name_turn = Some(name_turn);
            state.worker = Some(id);
            self.dirty.store(true, Ordering::Relaxed);
            self.changed.notify_all();
            id
        };
        spawn_host_worker(Arc::clone(self), id);
        true
    }

    fn attachment_not_started(&self, error: std::io::Error) -> bool {
        let mut state = self.state();
        if state.closing.is_some()
            || state.done
            || state.worker.is_some()
            || state.phase != HostPhase::Waiting
        {
            return false;
        }
        state.events.push_back(HostEvent::AttachFailed {
            connection: host_connection_error(&error),
            error: error.to_string(),
        });
        self.dirty.store(true, Ordering::Relaxed);
        true
    }

    fn take_events(&self) -> Vec<HostEvent> {
        self.state().events.drain(..).collect()
    }

    fn ever_attached(&self) -> bool {
        self.state().ever_attached
    }

    fn is_attached(&self) -> bool {
        matches!(self.state().phase, HostPhase::Attached(_))
    }

    fn is_closing(&self) -> bool {
        self.state().closing.is_some()
    }

    fn write(&self, bytes: &[u8]) -> Result<(), ()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.state();
        let target = match state.phase {
            HostPhase::Attached(id) if state.closing.is_none() => HostTarget::Attachment(id),
            HostPhase::Waiting | HostPhase::Connecting { .. }
                if !state.ever_attached && state.closing.is_none() =>
            {
                HostTarget::First
            }
            _ => return Ok(()),
        };
        let Some(total) = state.input_bytes.checked_add(bytes.len()) else {
            return Err(());
        };
        if total > HOST_INPUT_LIMIT {
            return Err(());
        }
        state.input_bytes = total;
        state.operations.push_back(HostOperation::Input {
            target,
            bytes: bytes.to_vec(),
        });
        self.changed.notify_all();
        Ok(())
    }

    fn answer(&self, attachment: u64, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state();
        if state.phase != HostPhase::Attached(attachment) || state.closing.is_some() {
            return;
        }
        let Some(total) = state.input_bytes.checked_add(bytes.len()) else {
            tracing::debug!("terminal answer did not fit in the host input queue");
            return;
        };
        if total > HOST_INPUT_LIMIT {
            tracing::debug!("terminal answer did not fit in the host input queue");
            return;
        }
        state.input_bytes = total;
        state.operations.push_back(HostOperation::Input {
            target: HostTarget::Attachment(attachment),
            bytes,
        });
        self.changed.notify_all();
    }

    fn resize(&self, size: Size) {
        let mut state = self.state();
        state.current_size = size;
        if state.closing.is_some() || state.done {
            return;
        }
        if let Some(attach) = &mut state.attach {
            attach.size = size;
            return;
        }
        let target = match state.phase {
            HostPhase::Connecting { .. } => HostTarget::Pending,
            HostPhase::Attached(id) => HostTarget::Attachment(id),
            HostPhase::Waiting | HostPhase::Closed => return,
        };
        state.operations.retain(|operation| {
            !matches!(operation, HostOperation::Resize { target: queued, .. } if *queued == target)
        });
        state
            .operations
            .push_back(HostOperation::Resize { target, size });
        self.changed.notify_all();
    }

    fn close(&self, mode: HostClose, deadline: Option<Instant>, stall: Option<Duration>) -> bool {
        let deadline = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            let reserve = (left / 2).min(HOST_END_RESERVE);
            deadline.checked_sub(reserve).unwrap_or(deadline)
        });
        let mut state = self.state();
        let worker_owns_kill = mode == HostClose::Kill
            && state.worker.is_some()
            && matches!(
                state.phase,
                HostPhase::Connecting { .. } | HostPhase::Attached(_)
            );
        state.closing = Some(state.closing.map_or(mode, |old| old.max(mode)));
        if let Some(deadline) = deadline {
            state.close_deadline = Some(
                state
                    .close_deadline
                    .map_or(deadline, |old| old.min(deadline)),
            );
        }
        if let Some(stall) = stall {
            state.close_stall = Some(state.close_stall.map_or(stall, |old| old.min(stall)));
            state.last_progress = Instant::now();
        }
        let mode = state.closing.unwrap_or(mode);
        match state.phase {
            HostPhase::Connecting { .. } | HostPhase::Attached(_) => {
                let index = state
                    .operations
                    .iter()
                    .position(|operation| matches!(operation, HostOperation::Close(_)));
                let index = match index {
                    Some(index) => {
                        let HostOperation::Close(cleanup) = &mut state.operations[index] else {
                            unreachable!()
                        };
                        cleanup.mode = cleanup.mode.max(mode);
                        index
                    }
                    None => {
                        state
                            .operations
                            .push_back(HostOperation::Close(HostCleanup { mode, turn: None }));
                        state.operations.len() - 1
                    }
                };
                let reserve =
                    matches!(state.phase, HostPhase::Connecting { .. }) || mode == HostClose::Kill;
                let needs_turn = reserve
                    && matches!(
                        &state.operations[index],
                        HostOperation::Close(HostCleanup { turn: None, .. })
                    );
                if needs_turn {
                    let turn = state.name_turn.as_ref().expect("host name turn").enqueue();
                    let HostOperation::Close(cleanup) = &mut state.operations[index] else {
                        unreachable!()
                    };
                    cleanup.turn = Some(turn);
                }
            }
            HostPhase::Waiting => {
                discard_operations(&mut state, |_| true);
                state.phase = HostPhase::Closed;
                state.name_turn = None;
                state.done = state.worker.is_none();
            }
            HostPhase::Closed => state.done = state.worker.is_none(),
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.changed.notify_all();
        worker_owns_kill
    }

    fn wait_closed(&self, deadline: Instant) {
        let mut state = self.state();
        while !state.done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn take_attachment(&self, worker: u64) -> Option<HostAttach> {
        let mut state = self.state();
        if state.worker != Some(worker) {
            return None;
        }
        state.attach.take()
    }

    fn close_before_attachment(&self, id: u64) -> Option<HostCleanup> {
        let mut state = self.state();
        if state.closing.is_none()
            || !matches!(state.phase, HostPhase::Connecting { id: current } if current == id)
        {
            return None;
        }
        let cleanup = take_host_cleanup(&mut state)?;
        discard_operations(&mut state, |_| true);
        Some(cleanup)
    }

    fn worker_finished(&self, worker: u64) {
        let mut state = self.state();
        if state.worker != Some(worker) {
            return;
        }
        state.worker = None;
        if state.closing.is_some() {
            discard_operations(&mut state, |_| true);
            state.phase = HostPhase::Closed;
            state.name_turn = None;
            state.done = true;
        } else if state.phase == HostPhase::Waiting {
            state.name_turn = None;
        }
        self.changed.notify_all();
    }

    fn attachment_failed(&self, id: u64, error: std::io::Error) -> Option<HostCleanup> {
        let mut state = self.state();
        if !matches!(state.phase, HostPhase::Connecting { id: current } if current == id) {
            return None;
        }
        discard_operations(&mut state, |operation| {
            matches!(
                operation,
                HostOperation::Resize {
                    target: HostTarget::Pending,
                    ..
                }
            )
        });
        let cleanup = if state.closing.is_some() {
            let cleanup = take_host_cleanup(&mut state);
            discard_operations(&mut state, |_| true);
            cleanup
        } else {
            state.phase = HostPhase::Waiting;
            state.events.push_back(HostEvent::AttachFailed {
                connection: host_connection_error(&error),
                error: error.to_string(),
            });
            None
        };
        self.dirty.store(true, Ordering::Relaxed);
        self.changed.notify_all();
        cleanup
    }

    fn prepare_attachment(&self, id: u64) -> PreparedAttachment {
        let mut state = self.state();
        if !matches!(state.phase, HostPhase::Connecting { id: current } if current == id) {
            return PreparedAttachment::Stale;
        }
        if state.closing.is_some() {
            return take_host_cleanup(&mut state)
                .map_or(PreparedAttachment::Stale, PreparedAttachment::Close);
        }
        state.ever_attached = true;
        state.phase = HostPhase::Attached(id);
        for operation in &mut state.operations {
            match operation {
                HostOperation::Input { target, .. } | HostOperation::Resize { target, .. }
                    if matches!(*target, HostTarget::First | HostTarget::Pending) =>
                {
                    *target = HostTarget::Attachment(id);
                }
                _ => {}
            }
        }
        PreparedAttachment::Use(state.current_size)
    }

    fn announce_attachment(&self) {
        let mut state = self.state();
        state.events.push_back(HostEvent::Attached);
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn next_operation(&self, attachment: u64) -> Option<HostOperation> {
        let mut state = self.state();
        loop {
            if state.phase != HostPhase::Attached(attachment) {
                return None;
            }
            let Some(mut operation) = state.operations.pop_front() else {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let current = match &operation {
                HostOperation::Input { target, .. } | HostOperation::Resize { target, .. } => {
                    *target == HostTarget::Attachment(attachment)
                }
                HostOperation::Close(_) => true,
            };
            if current {
                if let HostOperation::Close(cleanup) = &mut operation {
                    if cleanup.turn.is_none() {
                        cleanup.turn = state.name_turn.as_ref().map(|turn| turn.enqueue());
                    }
                }
                return Some(operation);
            }
            if let HostOperation::Input { bytes, .. } = operation {
                state.input_bytes = state.input_bytes.saturating_sub(bytes.len());
            }
        }
    }

    fn release_input(&self, count: usize) {
        let mut state = self.state();
        state.input_bytes = state.input_bytes.saturating_sub(count);
    }

    fn sent_input(&self, attachment: u64) {
        let mut state = self.state();
        if state.phase == HostPhase::Attached(attachment) {
            state.last_progress = Instant::now();
        }
    }

    fn keep_sending(&self, attachment: u64) -> bool {
        let state = self.state();
        let now = Instant::now();
        state.phase == HostPhase::Attached(attachment)
            && state.close_deadline.is_none_or(|deadline| now < deadline)
            && state
                .close_stall
                .is_none_or(|stall| now.duration_since(state.last_progress) < stall)
    }

    fn attachment_ended(&self, attachment: u64, code: u32, was_detached: bool) {
        let changed = {
            let mut state = self.state();
            if state.phase != HostPhase::Attached(attachment) {
                false
            } else {
                if state.closing.is_none() {
                    state.phase = HostPhase::Waiting;
                    discard_operations(&mut state, |operation| match operation {
                        HostOperation::Input { target, .. }
                        | HostOperation::Resize { target, .. } => {
                            *target == HostTarget::Attachment(attachment)
                        }
                        HostOperation::Close(_) => true,
                    });
                }
                self.changed.notify_all();
                true
            }
        };
        if !changed {
            return;
        }
        if was_detached {
            self.detached.store(true, Ordering::Relaxed);
        }
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
        self.exited.store(true, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn finish_closed(&self) {
        let mut state = self.state();
        discard_operations(&mut state, |_| true);
        state.phase = HostPhase::Closed;
        state.name_turn = None;
        state.worker = None;
        state.done = true;
        self.changed.notify_all();
    }

    fn is_current(&self, attachment: u64) -> bool {
        self.state().phase == HostPhase::Attached(attachment)
    }
}

enum PreparedAttachment {
    Use(Size),
    Close(HostCleanup),
    Stale,
}

fn take_host_cleanup(state: &mut HostState) -> Option<HostCleanup> {
    let index = state
        .operations
        .iter()
        .position(|operation| matches!(operation, HostOperation::Close(_)))?;
    let HostOperation::Close(mut cleanup) = state.operations.remove(index)? else {
        unreachable!()
    };
    if cleanup.turn.is_none() {
        cleanup.turn = state.name_turn.as_ref().map(|turn| turn.enqueue());
    }
    Some(cleanup)
}

fn discard_operations(state: &mut HostState, mut discard: impl FnMut(&HostOperation) -> bool) {
    let mut kept = VecDeque::with_capacity(state.operations.len());
    while let Some(operation) = state.operations.pop_front() {
        if discard(&operation) {
            if let HostOperation::Input { bytes, .. } = operation {
                state.input_bytes = state.input_bytes.saturating_sub(bytes.len());
            }
        } else {
            kept.push_back(operation);
        }
    }
    state.operations = kept;
}

fn host_connection_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::NotConnected
            | ErrorKind::TimedOut
            | ErrorKind::UnexpectedEof
            | ErrorKind::WouldBlock
    ) {
        return true;
    }
    let message = error.to_string().to_ascii_lowercase();
    message.contains("the server went")
        || message.contains("connection ended")
        || message.contains("broken pipe")
        || message.contains("connection reset")
}

impl HostNameTurn {
    fn enqueue(self: &Arc<Self>) -> HostNameJob {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.next = state.next.wrapping_add(1);
        let id = state.next;
        state.waiting.push_back(id);
        self.changed.notify_all();
        HostNameJob {
            turn: Arc::clone(self),
            id: Some(id),
        }
    }
}

impl HostNameJob {
    fn acquire(mut self) -> HostNameGuard {
        let id = self.id.take().expect("host name job");
        let mut state = self
            .turn
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            let first = state.waiting.front().copied() == Some(id);
            if state.phase == HostNameTurnPhase::Idle && first {
                state.waiting.pop_front();
                state.phase = HostNameTurnPhase::Running(id);
                return HostNameGuard {
                    turn: Arc::clone(&self.turn),
                    id,
                };
            }
            state = self
                .turn
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for HostNameJob {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let mut state = self
            .turn
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = state.waiting.iter().position(|waiting| *waiting == id) {
            state.waiting.remove(index);
            self.turn.changed.notify_all();
        }
    }
}

impl Drop for HostNameGuard {
    fn drop(&mut self) {
        let mut state = self
            .turn
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.phase == HostNameTurnPhase::Running(self.id) {
            state.phase = HostNameTurnPhase::Idle;
            self.turn.changed.notify_all();
        }
    }
}

fn host_name_turn(client: &robotou_server::Client, session: &str) -> Arc<HostNameTurn> {
    let turns = HOST_NAME_TURNS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut turns = turns.lock().unwrap_or_else(PoisonError::into_inner);
    turns.retain(|_, turn| turn.strong_count() > 0);
    let key = (client.connection_id(), session.to_string());
    if let Some(turn) = turns.get(&key).and_then(Weak::upgrade) {
        return turn;
    }
    let turn = Arc::new(HostNameTurn {
        state: Mutex::new(HostNameTurnState {
            phase: HostNameTurnPhase::Idle,
            next: 0,
            waiting: VecDeque::new(),
        }),
        changed: Condvar::new(),
    });
    turns.insert(key, Arc::downgrade(&turn));
    turn
}

fn spawn_host_worker(shared: Arc<HostShared>, worker: u64) {
    std::thread::spawn(move || host_worker(shared, worker));
}

fn host_worker(shared: Arc<HostShared>, worker: u64) {
    let Some(attach) = shared.take_attachment(worker) else {
        shared.worker_finished(worker);
        return;
    };
    let HostAttach {
        id,
        client,
        size,
        turn,
    } = attach;
    let attach_turn = turn.acquire();
    if let Some(cleanup) = shared.close_before_attachment(id) {
        drop(attach_turn);
        close_host_attachment(&shared, &client, None, cleanup, false);
        shared.finish_closed();
        return;
    }
    let attached = match client.attach(&shared.session, &shared.dir, "", size.0, size.1) {
        Ok(attached) if !client.is_closed() => attached,
        Ok(attached) => {
            let cleanup = shared.attachment_failed(
                id,
                std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "the connection ended",
                ),
            );
            drop(attach_turn);
            if let Some(cleanup) = cleanup {
                close_host_attachment(&shared, &client, Some(&attached), cleanup, true);
                shared.finish_closed();
            } else {
                attached.detach();
                shared.worker_finished(worker);
            }
            return;
        }
        Err(error) => {
            let cleanup = shared.attachment_failed(id, error);
            drop(attach_turn);
            if let Some(cleanup) = cleanup {
                close_host_attachment(&shared, &client, None, cleanup, false);
                shared.finish_closed();
            } else {
                shared.worker_finished(worker);
            }
            return;
        }
    };
    match shared.prepare_attachment(id) {
        PreparedAttachment::Close(cleanup) => {
            drop(attach_turn);
            close_host_attachment(&shared, &client, Some(&attached), cleanup, true);
            shared.finish_closed();
            return;
        }
        PreparedAttachment::Stale => {
            let cleanup = HostCleanup {
                mode: HostClose::Normal,
                turn: Some(host_name_turn(&client, &shared.session).enqueue()),
            };
            drop(attach_turn);
            close_host_attachment(&shared, &client, Some(&attached), cleanup, true);
            shared.worker_finished(worker);
            return;
        }
        PreparedAttachment::Use(size) => {
            *lock(&shared.parser) = new_parser(size);
            *shared.ended.lock().unwrap_or_else(PoisonError::into_inner) = None;
            shared.detached.store(false, Ordering::Relaxed);
            shared.exited.store(false, Ordering::Relaxed);
            shared.announce_attachment();
            drop(attach_turn);
        }
    }
    let reader = spawn_host_reader(Arc::clone(&shared), id, attached.clone());
    loop {
        let Some(operation) = shared.next_operation(id) else {
            let _ = reader.join();
            shared.worker_finished(worker);
            return;
        };
        match operation {
            HostOperation::Input { bytes, .. } => {
                if let Err(error) = attached.input_interruptibly(
                    &bytes,
                    || shared.keep_sending(id),
                    |_| shared.sent_input(id),
                ) {
                    tracing::debug!("terminal write failed: {error}");
                }
                shared.release_input(bytes.len());
            }
            HostOperation::Resize { size, .. } => {
                if let Err(error) = attached.resize(size.0, size.1) {
                    tracing::debug!("terminal resize failed: {error}");
                }
            }
            HostOperation::Close(cleanup) => {
                close_host_attachment(&shared, &client, Some(&attached), cleanup, false);
                let _ = reader.join();
                shared.finish_closed();
                return;
            }
        }
    }
}

fn close_host_attachment(
    shared: &HostShared,
    client: &robotou_server::Client,
    attached: Option<&robotou_server::Attached>,
    cleanup: HostCleanup,
    late: bool,
) {
    let HostCleanup { mode, turn } = cleanup;
    let turn = turn.unwrap_or_else(|| host_name_turn(client, &shared.session).enqueue());
    let _turn = turn.acquire();
    let kill = mode == HostClose::Kill
        || (late
            && mode == HostClose::Normal
            && attached.is_some_and(robotou_server::Attached::created));
    let wait_for_end = if kill {
        match client.kill(&shared.session) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::debug!("ending terminal on the host failed: {error}");
                false
            }
        }
    } else {
        false
    };
    if let Some(attached) = attached {
        attached.detach();
    }
    if wait_for_end {
        wait_for_host_session_end(client, &shared.session);
    }
}

fn wait_for_host_session_end(client: &robotou_server::Client, session: &str) {
    let deadline = Instant::now() + HOST_NAME_REAP;
    loop {
        if client.is_closed() {
            return;
        }
        match client.list() {
            Ok(sessions) if sessions.iter().all(|running| running.name != session) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(HOST_NAME_POLL));
    }
}

fn spawn_host_reader(
    shared: Arc<HostShared>,
    attachment: u64,
    attached: robotou_server::Attached,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let (code, was_detached) = loop {
            match attached.next() {
                Ok(Some(robotou_server::Incoming::Output(bytes))) => {
                    if !shared.is_current(attachment) {
                        return;
                    }
                    let (_, answers) =
                        robotou_server::take_queries(&mut lock(&shared.parser), &bytes);
                    if !answers.is_empty() {
                        shared.answer(attachment, answers);
                    }
                    shared.dirty.store(true, Ordering::Relaxed);
                }
                Ok(Some(robotou_server::Incoming::Exited(code))) => break (code, false),
                Ok(Some(robotou_server::Incoming::Detached)) => break (LOST, true),
                Ok(None) | Err(_) => break (LOST, false),
            }
        };
        shared.attachment_ended(attachment, code, was_detached);
    })
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(target_os = "linux"))]
fn process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

/// Copies PTY output into the parser until the output ends, then marks the session exited.
fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    parser: Arc<Mutex<Parser>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; READ_CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // This pane is the program's terminal: it answers the cursor position
                    // query (the Windows console host sends one at start and waits for it).
                    let (_, answers) = robotou_server::take_queries(&mut lock(&parser), &buf[..n]);
                    if !answers.is_empty() {
                        let mut writer = writer.lock().unwrap_or_else(PoisonError::into_inner);
                        let _ = writer.write_all(&answers).and_then(|()| writer.flush());
                    }
                    dirty.store(true, Ordering::Relaxed);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        exited.store(true, Ordering::Relaxed);
        dirty.store(true, Ordering::Relaxed);
    });
}
