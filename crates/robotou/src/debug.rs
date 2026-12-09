//! Debugging in the app (M7.7): the session, the breakpoints and the commands.
//!
//! The adapter is gdb's own (`gdb -q -i dap`), started in the project root. `debug <program>
//! [args…]` starts the program under it; F5 continues (or starts the last program again), F10,
//! F11 and Shift+F11 step, Shift+F5 stops, and F9 sets or clears a breakpoint on the cursor line.
//! Breakpoints live here, so they are kept between runs and sent to every new session. Editors
//! get the breakpoints and the paused line as [`DebugMarks`]; the debug pane gets a
//! [`DebugView`] snapshot. When the program pauses, its line is shown in the editor.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_core::{
    DebugFrame, DebugMarks, DebugScope, DebugVar, DebugView, LspPos, PaneEvent, PaneKind,
};
use robotou_dap::{DapClient, Session, SessionState};
use robotou_lsp::UriMap;

use crate::app::{App, Focus};

/// Starts a debug adapter on this machine, through its server: the link, the adapter's command,
/// the directory.
pub type SpawnAdapter =
    fn(Option<&Arc<robotou_remote::HostLink>>, &[String], &Path) -> io::Result<DapClient>;

/// Starts a debug adapter on the remote workspace's host, through its server: the link, the
/// adapter's command, the folder on the host, whether it is Windows, the path map.
pub type SpawnOnHost = Arc<
    dyn Fn(
            &Arc<robotou_remote::HostLink>,
            &[String],
            &str,
            bool,
            Option<Arc<UriMap>>,
        ) -> io::Result<DapClient>
        + Send
        + Sync,
>;

/// Starts a debug adapter on this machine, through its server.
pub fn spawn_here(
    link: Option<&Arc<robotou_remote::HostLink>>,
    argv: &[String],
    cwd: &Path,
) -> io::Result<DapClient> {
    let link = link.ok_or_else(|| io::Error::other(t!("no connection to the robotou server")))?;
    robotou_remote::server_process::start_here(link, argv, cwd)
        .map(|started| DapClient::over(started, None))
}

/// The adapter used: gdb's built-in DAP server (GDB 14 or later).
pub const GDB_DAP: [&str; 4] = ["gdb", "-q", "-i", "dap"];

/// An adapter that is being started on the host.
struct PendingDebug {
    result: mpsc::Receiver<io::Result<DapClient>>,
    words: Vec<String>,
    launch: serde_json::Value,
}

/// Debugging state the app keeps.
pub struct DebugState {
    /// The current or last session; kept after it ends, for its output and exit status.
    pub session: Option<Session>,
    /// Breakpoint lines (one based) per file.
    pub breakpoints: BTreeMap<PathBuf, BTreeSet<u32>>,
    /// The adapter's command.
    pub adapter: Vec<String>,
    /// Starts the adapter; a fake in tests.
    pub spawn: SpawnAdapter,
    /// Starts the adapter on the host; a fake in tests.
    pub spawn_on_host: SpawnOnHost,
    /// A remote adapter whose process is being started.
    pending: Option<PendingDebug>,
    /// Cancelled starts: each ends once its process was told to stop, or there is none.
    cancelled: Vec<mpsc::Receiver<()>>,
    /// The program and arguments last started, for F5 with no session.
    last: Option<Vec<String>>,
    /// The session was paused at a known place at the last poll, so a new pause is shown once.
    was_paused: bool,
    /// The session runs on the host of the remote workspace.
    on_host: bool,
    /// What was sent last, so panes hear only of changes.
    sent_marks: Option<Arc<DebugMarks>>,
    sent_view: Option<Arc<DebugView>>,
}

impl DebugState {
    pub fn new() -> DebugState {
        DebugState {
            session: None,
            breakpoints: BTreeMap::new(),
            adapter: GDB_DAP.map(String::from).to_vec(),
            spawn: if cfg!(test) {
                // A test never starts a real debugger by accident.
                |_, _, _| Err(io::Error::other("this test did not set DebugState::spawn"))
            } else {
                spawn_here
            },
            spawn_on_host: if cfg!(test) {
                Arc::new(|_, _, _, _, _| {
                    Err(io::Error::other(
                        "this test did not set DebugState::spawn_on_host",
                    ))
                })
            } else {
                Arc::new(|link, argv, root, windows, map| {
                    let (started, status) = robotou_remote::server_process::start_kept_on_host(
                        link, argv, root, windows,
                    )?;
                    let client = DapClient::over(started, map);
                    Ok(match status {
                        Some(status) => {
                            let waiting = Arc::clone(&status);
                            client.with_connection_status(
                                Arc::new(move || waiting.waiting()),
                                Arc::new(move || status.failure()),
                            )
                        }
                        None => client,
                    })
                })
            },
            pending: None,
            cancelled: Vec::new(),
            last: None,
            was_paused: false,
            on_host: false,
            sent_marks: None,
            sent_view: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_pending_for_test(&mut self, result: mpsc::Receiver<io::Result<DapClient>>) {
        self.pending = Some(PendingDebug {
            result,
            words: Vec::new(),
            launch: serde_json::Value::Null,
        });
    }

    /// A session runs (paused or not).
    fn active(&self) -> bool {
        self.pending.is_some() || self.session.as_ref().is_some_and(|s| !s.ended())
    }

    fn marks(&self) -> DebugMarks {
        let reported = self.session.as_ref().map(Session::breakpoints);
        let breakpoints = self
            .breakpoints
            .iter()
            .map(|(path, lines)| {
                let found = |line: u32| {
                    reported
                        .and_then(|r| r.get(path))
                        .is_some_and(|list| list.iter().any(|b| b.line == line && b.verified))
                };
                let marks = lines
                    .iter()
                    .map(|&l| (l.saturating_sub(1) as usize, found(l)))
                    .collect();
                (path.clone(), marks)
            })
            .collect();
        let stopped_at = self
            .session
            .as_ref()
            .and_then(Session::current_location)
            .map(|(path, line)| (path.to_path_buf(), line.saturating_sub(1) as usize));
        DebugMarks {
            breakpoints,
            stopped_at,
        }
    }

    fn view(&self, marks: &DebugMarks) -> DebugView {
        let breakpoints = marks
            .breakpoints
            .iter()
            .flat_map(|(path, lines)| {
                lines
                    .iter()
                    .map(move |(line, found)| (path.clone(), line + 1, *found))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let Some(session) = &self.session else {
            return DebugView {
                status: if self.pending.is_some() {
                    t!("starting…")
                } else {
                    t!("No debug session.")
                },
                active: self.pending.is_some(),
                breakpoints,
                ..DebugView::default()
            };
        };
        let waiting = session.waiting();
        let status = if waiting {
            t!("connection lost; debug session is waiting")
        } else {
            match session.state() {
                SessionState::Starting => "starting…".to_string(),
                SessionState::Running => "running".to_string(),
                SessionState::Stopped { reason, .. } => match session.current_location() {
                    Some((path, line)) => format!(
                        "paused ({reason}) at {}:{line}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    None => format!("paused ({reason})"),
                },
                SessionState::Ended(how) => how.clone(),
            }
        };
        let paused = matches!(session.state(), SessionState::Stopped { .. });
        DebugView {
            status,
            active: !session.ended(),
            paused,
            waiting,
            frames: session
                .frames()
                .iter()
                .map(|f| DebugFrame {
                    name: f.name.clone(),
                    place: f.path.clone().map(|p| (p, f.line as usize)),
                })
                .collect(),
            selected_frame: session.selected_frame(),
            scopes: session
                .scopes()
                .iter()
                .map(|s| DebugScope {
                    name: s.name.clone(),
                    expensive: s.expensive,
                    rows: s
                        .rows
                        .iter()
                        .map(|r| DebugVar {
                            depth: r.depth,
                            name: r.name.clone(),
                            value: r.value.clone(),
                            type_name: r.type_name.clone(),
                            expandable: r.reference != 0,
                            expanded: r.expanded,
                        })
                        .collect(),
                })
                .collect(),
            output: session.output().to_vec(),
            breakpoints,
        }
    }
}

impl App {
    /// Runs a `debug.*` command.
    pub(crate) fn debug_command(&mut self, id: &str, args: &[String]) {
        match id {
            "debug.start" => self.debug_start(args),
            "debug.continue" => {
                let session = self.debug.session.as_ref();
                if session.is_some_and(Session::waiting) {
                    self.notify(t!("debug connection lost; the session is waiting"));
                } else if session.is_some_and(|s| matches!(s.state(), SessionState::Stopped { .. }))
                {
                    self.with_session(Session::resume);
                } else if self.debug.active() {
                    self.notify(t!("the program is running; Shift+F5 stops it"));
                } else {
                    self.debug_start(&[]);
                }
            }
            "debug.step_over" => self.with_session(Session::step_over),
            "debug.step_in" => self.with_session(Session::step_in),
            "debug.step_out" => self.with_session(Session::step_out),
            "debug.pause" => self.with_session(Session::pause),
            "debug.stop" => {
                if self.debug.pending.is_some() {
                    self.cancel_debug_start();
                } else if let Some(session) = self.debug.session.as_mut().filter(|s| !s.ended()) {
                    session.stop();
                    self.debug_changed();
                } else {
                    self.notify(t!("no program is being debugged"));
                }
            }
            "debug.toggle_breakpoint" => self.toggle_breakpoint(),
            "debug.frame" => {
                let index = args.first().and_then(|a| a.parse().ok()).unwrap_or(0);
                self.with_session(|s| s.select_frame(index));
                self.reveal_paused_line();
            }
            "debug.toggle_var" => {
                let n = |i: usize| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(0);
                let (scope, row) = (n(0), n(1));
                self.with_session(|s| s.toggle(scope, row));
            }
            "debug.open" => self.open_debug_pane(true),
            _ => self.notify(t!("unknown debug command {id}", id)),
        }
    }

    fn with_session(&mut self, act: impl FnOnce(&mut Session)) {
        match self.debug.session.as_mut() {
            Some(session) if session.waiting() => {
                return self.notify(t!("debug connection lost; the session is waiting"))
            }
            Some(session) if !session.ended() => act(session),
            _ => {
                return self.notify(t!(
                    "no program is being debugged; debug <program> starts one"
                ))
            }
        }
        self.debug_changed();
    }

    /// `debug <program> [args…]`: starts `program` (relative to the project root) under the
    /// debugger; with no arguments, the program started last. In a remote workspace gdb runs on
    /// the host, in the workspace's root there, and paths are mapped between the cache and the
    /// host both ways; the program is only on the host, so gdb says when it is not there.
    fn debug_start(&mut self, args: &[String]) {
        let words =
            if args.is_empty() {
                match self.debug.last.clone() {
                    Some(words) => words,
                    None => return self.notify(
                        "usage: debug <program> [args…], e.g. debug target/debug/app (build it \
                         with debug info first)",
                    ),
                }
            } else {
                args.to_vec()
            };
        // In a remote workspace gdb is started on the host, on the files' connection.
        let host = match self.remote.workspace.as_ref() {
            Some(ws) => match ws.file_ops.host_link() {
                Some(link) => Some((link, ws.root.clone(), ws.windows)),
                None => return self.notify(t!("no connection to the host's robotou server")),
            },
            None => None,
        };
        let (root, map) = match &host {
            Some((_, host_root, _)) => {
                let cache_root = self.files_root();
                let map = UriMap::new(&cache_root, host_root).map(Arc::new);
                (cache_root, map)
            }
            None => (self.local_root(), None),
        };
        // `/` as typed becomes the platform's separator, so the path is spelled like the
        // editor's (the adapter and the gutter compare paths as text).
        let program = root.join(words[0].replace('/', std::path::MAIN_SEPARATOR_STR));
        if host.is_none() && !program.is_file() {
            return self.notify(t!(
                "no program at {program}; build it first (e.g. cargo build)",
                program = program.display()
            ));
        }
        self.cancel_debug_start();
        if let Some(mut old) = self.debug.session.take() {
            old.stop();
        }
        let launch = serde_json::json!({
            "program": program,
            "args": &words[1..],
            "cwd": root,
        });
        if let Some((link, host_root, windows)) = host {
            let (sent, result) = mpsc::channel();
            let spawn = Arc::clone(&self.debug.spawn_on_host);
            let adapter = self.debug.adapter.clone();
            std::thread::spawn(move || {
                let _ = sent.send(spawn(&link, &adapter, &host_root, windows, map));
            });
            self.debug.pending = Some(PendingDebug {
                result,
                words,
                launch,
            });
            self.debug.was_paused = false;
            self.open_debug_pane(false);
            self.debug_changed();
            return;
        }
        let client = match (self.debug.spawn)(self.local_link.as_ref(), &self.debug.adapter, &root)
        {
            Ok(client) => client,
            Err(err) => {
                return self.notify(t!(
                    "cannot start the debugger ({adapter}): {err}",
                    adapter = self.debug.adapter.join(" "),
                    err
                ))
            }
        };
        let wanted = self
            .debug
            .breakpoints
            .iter()
            .map(|(path, lines)| (path.clone(), lines.iter().copied().collect()))
            .collect();
        self.debug.session = Some(Session::start(client, launch, wanted));
        self.debug.last = Some(words);
        self.debug.on_host = false;
        self.debug.was_paused = false;
        self.open_debug_pane(false);
        self.debug_changed();
    }

    /// Breakpoints set by another name of a remote workspace's copy go to its own name.
    pub(crate) fn name_breakpoints_as_copies(&mut self) {
        let renamed: Vec<(PathBuf, PathBuf)> = self
            .debug
            .breakpoints
            .keys()
            .filter_map(|path| Some((path.clone(), self.remote_copy_path(path)?)))
            .filter(|(path, own)| path != own)
            .collect();
        for (path, own) in renamed {
            let lines = self.debug.breakpoints.remove(&path).unwrap_or_default();
            let now = self.debug.breakpoints.entry(own.clone()).or_default();
            now.extend(lines);
            let now = now.iter().copied().collect();
            if let Some(session) = self.debug.session.as_mut().filter(|s| !s.ended()) {
                session.set_breakpoints(&path, Vec::new());
                session.set_breakpoints(&own, now);
            }
        }
        self.debug_changed();
    }

    /// F9: sets or clears a breakpoint on the cursor line of the editor.
    fn toggle_breakpoint(&mut self) {
        let place = self
            .location_pane()
            .and_then(|id| self.panes.get(&id))
            .and_then(|pane| pane.location());
        let Some((path, pos)) = place else {
            return self.notify(t!("open a file in the editor first"));
        };
        let line = pos.line + 1;
        let lines = self.debug.breakpoints.entry(path.clone()).or_default();
        if !lines.remove(&line) {
            lines.insert(line);
        }
        let now: Vec<u32> = lines.iter().copied().collect();
        if now.is_empty() {
            self.debug.breakpoints.remove(&path);
        }
        if let Some(session) = self.debug.session.as_mut().filter(|s| !s.ended()) {
            session.set_breakpoints(&path, now);
        }
        self.debug_changed();
    }

    /// `debug show`: shows the debug pane, opening it when it is not there.
    fn open_debug_pane(&mut self, toggle: bool) {
        let id = match self.find_center_pane(&PaneKind::Debug) {
            Some(id)
                if toggle && self.focus == Focus::Center && self.ws.active_tab().focus == id =>
            {
                self.run_command("pane.close", Vec::new());
                return;
            }
            Some(id) => id,
            None => {
                let id = self.open_center_pane(PaneKind::Debug);
                // A new pane gets the current state at once.
                self.debug.sent_view = None;
                id
            }
        };
        self.focus_pane(id);
        self.debug_changed();
    }

    /// Cancels a start on the host. A worker stops the process when it comes.
    pub(crate) fn cancel_debug_start(&mut self) {
        let Some(pending) = self.debug.pending.take() else {
            return;
        };
        let (done, stopped) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(Ok(client)) = pending.result.recv() {
                client.stop(Duration::ZERO);
            }
            let _ = done.send(());
        });
        self.debug
            .cancelled
            .retain(|start| matches!(start.try_recv(), Err(mpsc::TryRecvError::Empty)));
        self.debug.cancelled.push(stopped);
        self.debug_changed();
    }

    /// Before leaving: cancels a start and waits, at most until `deadline`, until the processes of
    /// all cancelled ones were told to stop. The workers end with the app.
    pub(crate) fn cancel_debug_start_before(&mut self, deadline: Instant) {
        self.cancel_debug_start();
        self.wait_for_cancelled_debug_starts_before(deadline);
    }

    /// Waits for starts already cancelled, at most until `deadline`.
    pub(crate) fn wait_for_cancelled_debug_starts_before(&mut self, deadline: Instant) {
        for start in std::mem::take(&mut self.debug.cancelled) {
            let _ = start.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }

    /// The remote workspace closes: a session on its host stops (gdb would be left running
    /// there), and F5 no longer starts the host's program.
    pub(crate) fn stop_host_debugging(&mut self) {
        self.cancel_debug_start();
        if !self.debug.on_host {
            return;
        }
        self.debug.on_host = false;
        self.debug.last = None;
        if let Some(session) = self.debug.session.as_mut().filter(|s| !s.ended()) {
            session.stop();
        }
        self.debug_changed();
    }

    /// Handles what the adapter sent; true when something changed.
    pub(crate) fn poll_debug(&mut self) -> bool {
        let pending =
            self.debug
                .pending
                .as_ref()
                .and_then(|pending| match pending.result.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err(io::Error::other(t!("the debugger start stopped"))))
                    }
                });
        let mut changed = false;
        if let Some(result) = pending {
            let pending = self.debug.pending.take().expect("pending debugger start");
            match result {
                Ok(client) => {
                    let wanted = self
                        .debug
                        .breakpoints
                        .iter()
                        .map(|(path, lines)| (path.clone(), lines.iter().copied().collect()))
                        .collect();
                    self.debug.session = Some(Session::start(client, pending.launch, wanted));
                    self.debug.last = Some(pending.words);
                    self.debug.on_host = true;
                }
                Err(err) => {
                    self.notify(t!(
                        "cannot start the debugger ({adapter}): {err}",
                        adapter = self.debug.adapter.join(" "),
                        err
                    ));
                }
            }
            self.debug_changed();
            changed = true;
        }
        changed |= self.debug.session.as_mut().is_some_and(Session::poll);
        if changed {
            self.debug_changed();
        }
        // The debugger may be the first to notice a lost connection, and only waits for a new one.
        if self.debug.session.as_ref().is_some_and(Session::waiting) {
            self.check_debug_connection();
        }
        let paused_at = self
            .debug
            .session
            .as_ref()
            .and_then(Session::current_location)
            .is_some();
        if paused_at && !self.debug.was_paused {
            self.reveal_paused_line();
        }
        self.debug.was_paused = paused_at;
        changed
    }

    /// Has a connection that is said to be up checked when the debugger has none. The connection
    /// owns every later retry and its interval.
    fn check_debug_connection(&mut self) {
        let link = self.remote.workspace.as_ref();
        let link = link.and_then(|ws| ws.file_ops.host_link());
        let up =
            self.remote.connection.as_ref().is_some_and(|c| {
                matches!(c.state(), robotou_remote::ConnectionState::Connected(_))
            });
        if up && link.is_none_or(|link| link.connected().is_none()) {
            self.remote_check_connection();
        }
    }

    /// Opens the editor where the program is paused (the selected frame).
    fn reveal_paused_line(&mut self) {
        let place = self
            .debug
            .session
            .as_ref()
            .and_then(Session::current_location)
            .map(|(path, line)| (path.to_path_buf(), line));
        if let Some((path, line)) = place {
            self.open_place(&path, LspPos::new(line.saturating_sub(1), 0));
        }
    }

    /// Tells the panes about the session, when anything they show changed.
    fn debug_changed(&mut self) {
        let mut marks = self.debug.marks();
        // The debugger may know a remote workspace's copy by its other name.
        if let Some((path, _)) = &mut marks.stopped_at {
            if let Some(own) = self.remote_copy_path(path) {
                *path = own;
            }
        }
        let view = self.debug.view(&marks);
        if self.debug.sent_marks.as_deref() != Some(&marks) {
            let marks = Arc::new(marks);
            self.debug.sent_marks = Some(Arc::clone(&marks));
            self.broadcast(&PaneEvent::DebugMarks(marks));
        }
        if self.debug.sent_view.as_deref() != Some(&view) {
            let view = Arc::new(view);
            self.debug.sent_view = Some(Arc::clone(&view));
            self.broadcast(&PaneEvent::Debug(view));
        }
    }
}
