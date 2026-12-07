//! One shell session: a PTY with a child process, and a vt100 screen that a reader thread
//! fills. A detached session has no PTY. It echoes what is written to it, which lets tests
//! see the input without starting a shell. A session on a host (M8-5) has no PTY here either:
//! it is shown through the host's robotou server, on the connection the workspace uses (see
//! [`use_host`]).

use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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

/// Locks a parser, recovering from a poisoned lock (the parser state is still usable).
pub fn lock(parser: &Mutex<vt100::Parser>) -> MutexGuard<'_, vt100::Parser> {
    parser.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_parser(size: Size) -> vt100::Parser {
    vt100::Parser::new(nonzero(size.0), nonzero(size.1), SCROLLBACK)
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

/// The live part of a session on the host: what shows it, and how it ended (its exit code, or
/// [`LOST`] when the connection went).
struct OnHost {
    attached: robotou_server::Attached,
    ended: Arc<Mutex<Option<u32>>>,
    /// Another robotou took the session for itself: not to be shown again on its own.
    detached: Arc<AtomicBool>,
}

/// A shell (or a detached stand-in) with its screen and state.
pub struct TermSession {
    /// Name shown on the sub-tab.
    pub name: String,
    /// Directory the session was started in.
    pub cwd: PathBuf,
    pty: Option<Pty>,
    host: Option<OnHost>,
    parser: Arc<Mutex<vt100::Parser>>,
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
    /// the host's server (see [`use_host`]).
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
        let attached = dialer()
            .and_then(|client| client.attach(session, dir, "", size.0, size.1))
            .with_context(|| t!("cannot show the terminal on the host"))?;
        let parser = Arc::new(Mutex::new(new_parser(size)));
        let dirty = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(Mutex::new(None));
        let detached = Arc::new(AtomicBool::new(false));
        {
            let (attached, parser, dirty, exited, ended, detached) = (
                attached.clone(),
                Arc::clone(&parser),
                Arc::clone(&dirty),
                Arc::clone(&exited),
                Arc::clone(&ended),
                Arc::clone(&detached),
            );
            std::thread::spawn(move || {
                let code = loop {
                    match attached.next() {
                        Ok(Some(robotou_server::Incoming::Output(bytes))) => {
                            let (_, answers) =
                                robotou_server::take_queries(&mut lock(&parser), &bytes);
                            if !answers.is_empty() {
                                let _ = attached.input(&answers);
                            }
                            dirty.store(true, Ordering::Relaxed);
                        }
                        Ok(Some(robotou_server::Incoming::Exited(code))) => break code,
                        Ok(Some(robotou_server::Incoming::Detached)) => {
                            detached.store(true, Ordering::Relaxed);
                            break LOST;
                        }
                        Ok(None) | Err(_) => break LOST,
                    }
                };
                *ended.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
                exited.store(true, Ordering::Relaxed);
                dirty.store(true, Ordering::Relaxed);
            });
        }
        Ok(TermSession {
            name: name.to_string(),
            cwd: cwd.to_path_buf(),
            pty: None,
            host: Some(OnHost {
                attached,
                ended,
                detached,
            }),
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

    /// A session with no PTY. Writes are kept in [`TermSession::unsent`] and echoed on screen.
    pub fn detached(name: &str, cwd: &Path, size: Size) -> TermSession {
        let size = clamp_size(size);
        TermSession {
            name: name.to_string(),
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
            .is_some_and(|host| host.detached.load(Ordering::Relaxed))
    }

    /// Returns the dirty flag and clears it.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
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
            let _ = host.attached.resize(size.0, size.1);
        }
    }

    /// Sends bytes to the shell. Writes to an exited session are dropped.
    pub fn write(&mut self, bytes: &[u8]) {
        if let Some(host) = &self.host {
            if !self.exited.load(Ordering::Relaxed) {
                if let Err(err) = host.attached.input(bytes) {
                    tracing::debug!("terminal write failed: {err}");
                }
            }
            return;
        }
        match &mut self.pty {
            Some(pty) => {
                if self.exited.load(Ordering::Relaxed) {
                    return;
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
        if self.status.is_none() && self.exited() {
            if let Some(pty) = &mut self.pty {
                self.status = pty.child.try_wait().ok().flatten();
            }
            if let Some(host) = &self.host {
                let code = *host.ended.lock().unwrap_or_else(PoisonError::into_inner);
                self.status = code.map(portable_pty::ExitStatus::with_exit_code);
            }
        }
        self.status.clone()
    }

    /// Clears the screen and the scrollback, then asks the program to draw itself again
    /// (Ctrl+L: a shell shows its prompt at the top).
    pub fn clear(&mut self) {
        *lock(&self.parser) = new_parser(self.size);
        self.dirty.store(true, Ordering::Relaxed);
        self.write(b"\x0c");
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
            host.attached.detach();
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
    parser: Arc<Mutex<vt100::Parser>>,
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
