//! One debug run: the requests the protocol expects, in its order, and what the app shows.
//!
//! `initialize`, then `launch`; when the adapter says `initialized`, every breakpoint is sent and
//! then `configurationDone` (gdb answers `launch` only after that). When the program stops, the
//! stack of the stopped thread is asked for, then the scopes of the selected frame, then their
//! variables. Answers that belong to an earlier stop (the program ran on meanwhile) are dropped.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use robotou_core::t;
use serde_json::{json, Value};

use crate::client::{DapClient, Incoming};

/// Lines of program and adapter output kept.
const OUTPUT_KEEP: usize = 2000;

/// Where a session stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// Started; the program is being loaded.
    Starting,
    /// The program runs.
    Running,
    /// The program is paused in `thread`, for `reason` (`breakpoint`, `step`, `pause`, …).
    Stopped { thread: i64, reason: String },
    /// The session is over, with this description.
    Ended(String),
}

/// One stack frame of the stopped thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: i64,
    pub name: String,
    /// The source file, when the adapter knows it.
    pub path: Option<PathBuf>,
    /// 1-based, as are all lines here.
    pub line: u32,
    pub column: u32,
}

/// One row of a scope's variable tree, flattened: children follow their parent, one level
/// deeper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarRow {
    pub depth: usize,
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    /// Non-zero when it has children to ask for.
    pub reference: i64,
    pub expanded: bool,
}

/// A scope of the selected frame (`Locals`, `Arguments`, `Registers`, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub name: String,
    pub reference: i64,
    /// Not fetched by itself: the adapter says it is costly (globals), or it holds registers,
    /// which gdb does not mark costly but which would push everything else out of view.
    pub expensive: bool,
    pub rows: Vec<VarRow>,
}

/// A breakpoint as the adapter reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breakpoint {
    pub line: u32,
    /// The adapter found code at the line (or `false` while the program is not loaded yet).
    pub verified: bool,
    pub id: Option<i64>,
    pub message: Option<String>,
}

/// What a request was for, to know what to do with its answer.
#[derive(Debug, Clone)]
enum Pending {
    Initialize,
    Launch,
    SetBreakpoints(PathBuf),
    ConfigurationDone,
    /// Answers for stop number `generation` only.
    StackTrace {
        generation: u64,
    },
    Scopes {
        generation: u64,
    },
    Variables {
        generation: u64,
        scope: i64,
        /// The row it expands; `None` for the scope's own top level.
        parent: Option<i64>,
    },
    /// A command whose failure is worth showing (`continue`, `next`, …), sent while stopped
    /// like this (`None` for `pause`).
    Command {
        name: String,
        before: Option<(i64, String)>,
    },
}

/// One debug run.
pub struct Session {
    client: Option<DapClient>,
    state: SessionState,
    launch: Value,
    pending: HashMap<i64, Pending>,
    /// Lines per source file, as the user set them.
    wanted: BTreeMap<PathBuf, Vec<u32>>,
    /// What the adapter made of them.
    breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    configured: bool,
    /// Counts stops, so answers about an earlier stop can be told apart.
    generation: u64,
    frames: Vec<Frame>,
    selected: usize,
    scopes: Vec<Scope>,
    output: Vec<String>,
    exit_code: Option<i64>,
    /// The program is to be ended: the adapter's own end is no surprise.
    stopping: bool,
    was_waiting: bool,
}

impl Session {
    /// Starts a session on `client`: `launch` is the `launch` request's arguments (they depend on
    /// the adapter), `breakpoints` the lines set so far per source file.
    pub fn start(
        mut client: DapClient,
        launch: Value,
        breakpoints: BTreeMap<PathBuf, Vec<u32>>,
    ) -> Session {
        let mut pending = HashMap::new();
        if let Some(seq) = client.request(
            "initialize",
            json!({
                "clientID": "robotou",
                "clientName": "robotou",
                "adapterID": "robotou",
                "pathFormat": "path",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "supportsVariableType": true,
                "supportsRunInTerminalRequest": false,
            }),
        ) {
            pending.insert(seq, Pending::Initialize);
        }
        Session {
            client: Some(client),
            state: SessionState::Starting,
            launch,
            pending,
            wanted: breakpoints,
            breakpoints: BTreeMap::new(),
            configured: false,
            generation: 0,
            frames: Vec::new(),
            selected: 0,
            scopes: Vec::new(),
            output: Vec::new(),
            exit_code: None,
            stopping: false,
            was_waiting: false,
        }
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// The stack of the stopped thread, innermost first; empty while running.
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    /// The index of the frame whose scopes are shown.
    pub fn selected_frame(&self) -> usize {
        self.selected
    }

    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    /// Program and adapter output, one entry per line.
    pub fn output(&self) -> &[String] {
        &self.output
    }

    /// Breakpoints as the adapter reported them, per file.
    pub fn breakpoints(&self) -> &BTreeMap<PathBuf, Vec<Breakpoint>> {
        &self.breakpoints
    }

    pub fn exit_code(&self) -> Option<i64> {
        self.exit_code
    }

    /// Whether the session is over.
    pub fn ended(&self) -> bool {
        matches!(self.state, SessionState::Ended(_))
    }

    /// The adapter still runs on a host, waiting for its connection to come back.
    pub fn waiting(&self) -> bool {
        self.client.as_ref().is_some_and(DapClient::connection_lost)
    }

    /// Where the program is paused: the selected frame's file and line.
    pub fn current_location(&self) -> Option<(&Path, u32)> {
        if !matches!(self.state, SessionState::Stopped { .. }) {
            return None;
        }
        let frame = self.frames.get(self.selected)?;
        Some((frame.path.as_deref()?, frame.line))
    }

    /// Handles what arrived from the adapter; true when anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(message) = self.client.as_ref().and_then(|c| c.try_recv()) {
            changed = true;
            match message {
                Incoming::Response {
                    request_seq,
                    command,
                    success,
                    message,
                    body,
                } => self.response(request_seq, &command, success, message, body),
                Incoming::Event { event, body } => self.event(&event, &body),
                Incoming::Closed(stderr) => self.closed(&stderr),
            }
        }
        let waiting = self.waiting();
        if waiting != self.was_waiting {
            changed = true;
        }
        if !waiting && !self.ended() {
            if let Some(client) = self.client.as_mut() {
                client.flush_deferred();
            }
        }
        self.was_waiting = waiting;
        changed
    }

    /// Sets the breakpoints of `path` to `lines` (all of them: an empty list clears them).
    pub fn set_breakpoints(&mut self, path: &Path, lines: Vec<u32>) {
        self.wanted.insert(path.to_path_buf(), lines);
        if self.configured {
            self.send_breakpoints(path.to_path_buf());
        }
    }

    /// Lets the stopped program run on.
    pub fn resume(&mut self) {
        self.thread_command("continue");
    }

    /// Steps over the current line.
    pub fn step_over(&mut self) {
        self.thread_command("next");
    }

    /// Steps into a call on the current line.
    pub fn step_in(&mut self) {
        self.thread_command("stepIn");
    }

    /// Runs until the current function returns.
    pub fn step_out(&mut self) {
        self.thread_command("stepOut");
    }

    /// Pauses the running program.
    pub fn pause(&mut self) {
        if self.state == SessionState::Running {
            // gdb pauses every thread whatever the id; 0 stands for "the program".
            let what = Pending::Command {
                name: "pause".into(),
                before: None,
            };
            let _ = self.send_user("pause", json!({"threadId": 0}), what);
        }
    }

    /// Ends the program and the adapter.
    pub fn stop(&mut self) {
        self.stopping = true;
        if let Some(client) = self.client.take() {
            stop_in_background(client, Duration::from_secs(2));
        }
        self.mark_stopped();
    }

    /// Ends it by `deadline` and waits for the process to be stopped, since robotou exits next.
    pub fn stop_now(&mut self, deadline: Instant) {
        self.stopping = true;
        if let Some(client) = self.client.take() {
            stop_before(client, deadline);
        }
        self.mark_stopped();
    }

    fn mark_stopped(&mut self) {
        if !self.ended() {
            self.state = SessionState::Ended("stopped".into());
        }
    }

    /// Shows the scopes of frame `index` of the stack.
    pub fn select_frame(&mut self, index: usize) {
        if self.waiting() {
            return;
        }
        self.select_frame_now(index);
    }

    fn select_frame_now(&mut self, index: usize) {
        if index >= self.frames.len() || !matches!(self.state, SessionState::Stopped { .. }) {
            return;
        }
        self.selected = index;
        self.scopes.clear();
        let frame_id = self.frames[index].id;
        let generation = self.generation;
        let _ = self.send(
            "scopes",
            json!({"frameId": frame_id}),
            Pending::Scopes { generation },
        );
    }

    /// Expands or collapses row `row` of scope `scope`.
    pub fn toggle(&mut self, scope: usize, row: usize) {
        if self.waiting() {
            return;
        }
        let generation = self.generation;
        let Some(sc) = self.scopes.get_mut(scope) else {
            return;
        };
        if sc.rows.is_empty() && row == 0 && sc.reference != 0 {
            // A scope not fetched yet (an expensive one): fetch it now.
            let reference = sc.reference;
            let _ = self.send(
                "variables",
                json!({"variablesReference": reference}),
                Pending::Variables {
                    generation,
                    scope: reference,
                    parent: None,
                },
            );
            return;
        }
        let Some(item) = sc.rows.get_mut(row) else {
            return;
        };
        if item.reference == 0 {
            return;
        }
        if item.expanded {
            item.expanded = false;
            let depth = item.depth;
            let end = sc.rows[row + 1..]
                .iter()
                .position(|r| r.depth <= depth)
                .map_or(sc.rows.len(), |i| row + 1 + i);
            sc.rows.drain(row + 1..end);
        } else {
            item.expanded = true;
            let (scope_ref, reference) = (sc.reference, item.reference);
            let _ = self.send(
                "variables",
                json!({"variablesReference": reference}),
                Pending::Variables {
                    generation,
                    scope: scope_ref,
                    parent: Some(reference),
                },
            );
        }
    }

    fn thread_command(&mut self, command: &str) {
        let SessionState::Stopped { thread, reason } = self.state.clone() else {
            return;
        };
        let what = Pending::Command {
            name: command.into(),
            before: Some((thread, reason)),
        };
        if self.send_user(command, json!({"threadId": thread}), what) {
            // The program runs from here; the `continued` event may never come (gdb does not send
            // it for a request it was asked to do).
            self.running();
        }
    }

    fn running(&mut self) {
        self.state = SessionState::Running;
        self.generation += 1;
        self.frames.clear();
        self.scopes.clear();
        self.selected = 0;
    }

    fn send(&mut self, command: &str, arguments: Value, what: Pending) -> bool {
        if let Some(seq) = self
            .client
            .as_mut()
            .and_then(|c| c.request(command, arguments))
        {
            self.pending.insert(seq, what);
            true
        } else {
            false
        }
    }

    fn send_user(&mut self, command: &str, arguments: Value, what: Pending) -> bool {
        !self.waiting() && self.send(command, arguments, what)
    }

    fn send_breakpoints(&mut self, path: PathBuf) {
        let lines = self.wanted.get(&path).cloned().unwrap_or_default();
        let list: Vec<Value> = lines.iter().map(|l| json!({"line": l})).collect();
        let arguments = json!({"source": {"path": path}, "breakpoints": list});
        let sent = self.client.as_mut();
        if let Some(seq) = sent.and_then(|c| c.set_breakpoints(arguments)) {
            self.pending.insert(seq, Pending::SetBreakpoints(path));
        }
    }

    fn note(&mut self, text: &str) {
        for line in text.trim_end_matches('\n').split('\n') {
            self.output.push(line.trim_end_matches('\r').to_string());
        }
        let extra = self.output.len().saturating_sub(OUTPUT_KEEP);
        self.output.drain(..extra);
    }

    fn response(
        &mut self,
        seq: i64,
        command: &str,
        success: bool,
        message: Option<String>,
        body: Value,
    ) {
        let Some(what) = self.pending.remove(&seq) else {
            return;
        };
        let why = message.unwrap_or_else(|| t!("{command} failed", command));
        match what {
            Pending::Initialize if success => {
                let launch = self.launch.clone();
                let _ = self.send("launch", launch, Pending::Launch);
            }
            Pending::Initialize | Pending::Launch if !success => {
                self.end(t!("could not start: {why}", why));
            }
            Pending::SetBreakpoints(path) => {
                if !success {
                    self.note(&t!(
                        "breakpoints in {path}: {why}",
                        path = path.display(),
                        why
                    ));
                    return;
                }
                let lines = self.wanted.get(&path).cloned().unwrap_or_default();
                let found = body["breakpoints"].as_array().cloned().unwrap_or_default();
                let list = lines
                    .iter()
                    .enumerate()
                    .map(|(i, line)| {
                        let b = found.get(i).cloned().unwrap_or(Value::Null);
                        Breakpoint {
                            line: b["line"].as_u64().map_or(*line, |l| l as u32),
                            verified: b["verified"].as_bool().unwrap_or(false),
                            id: b["id"].as_i64(),
                            message: b["message"].as_str().map(str::to_string),
                        }
                    })
                    .collect();
                self.breakpoints.insert(path, list);
            }
            Pending::StackTrace { generation } if generation == self.generation => {
                if !success {
                    return self.note(&t!("stack: {why}", why));
                }
                self.frames = body["stackFrames"]
                    .as_array()
                    .map(|frames| frames.iter().map(frame_of).collect())
                    .unwrap_or_default();
                self.selected = 0;
                self.select_frame_now(0);
            }
            Pending::Scopes { generation } if generation == self.generation => {
                if !success {
                    return self.note(&t!("scopes: {why}", why));
                }
                self.scopes = body["scopes"]
                    .as_array()
                    .map(|scopes| {
                        scopes
                            .iter()
                            .map(|s| Scope {
                                name: s["name"].as_str().unwrap_or("?").to_string(),
                                reference: s["variablesReference"].as_i64().unwrap_or(0),
                                expensive: s["expensive"].as_bool().unwrap_or(false)
                                    || s["presentationHint"] == "registers",
                                rows: Vec::new(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let wanted: Vec<i64> = self
                    .scopes
                    .iter()
                    .filter(|s| !s.expensive && s.reference != 0)
                    .map(|s| s.reference)
                    .collect();
                for reference in wanted {
                    let _ = self.send(
                        "variables",
                        json!({"variablesReference": reference}),
                        Pending::Variables {
                            generation,
                            scope: reference,
                            parent: None,
                        },
                    );
                }
            }
            Pending::Variables {
                generation,
                scope,
                parent,
            } if generation == self.generation && success => {
                self.variables(scope, parent, &body);
            }
            Pending::Command { name, before } if !success => {
                self.note(&format!("{name}: {why}"));
                // It did not run after all: it is still stopped where it was.
                if let (Some((thread, reason)), SessionState::Running) = (before, &self.state) {
                    self.stopped(thread, reason);
                }
            }
            Pending::ConfigurationDone if !success => {
                self.end(t!("could not start: {why}", why));
            }
            _ => {}
        }
    }

    fn variables(&mut self, scope: i64, parent: Option<i64>, body: &Value) {
        let Some(sc) = self.scopes.iter_mut().find(|s| s.reference == scope) else {
            return;
        };
        let (at, depth) = match parent {
            None => (0, 0),
            Some(reference) => match sc.rows.iter().position(|r| r.reference == reference) {
                Some(i) if sc.rows[i].expanded => (i + 1, sc.rows[i].depth + 1),
                _ => return,
            },
        };
        let rows: Vec<VarRow> = body["variables"]
            .as_array()
            .map(|vars| {
                vars.iter()
                    .map(|v| VarRow {
                        depth,
                        name: v["name"].as_str().unwrap_or("?").to_string(),
                        value: v["value"].as_str().unwrap_or_default().to_string(),
                        type_name: v["type"].as_str().map(str::to_string),
                        reference: v["variablesReference"].as_i64().unwrap_or(0),
                        expanded: false,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if parent.is_none() {
            sc.rows = rows;
        } else {
            sc.rows.splice(at..at, rows);
        }
    }

    fn event(&mut self, event: &str, body: &Value) {
        match event {
            "initialized" => {
                self.configured = true;
                let paths: Vec<PathBuf> = self.wanted.keys().cloned().collect();
                for path in paths {
                    self.send_breakpoints(path);
                }
                let _ = self.send("configurationDone", json!({}), Pending::ConfigurationDone);
            }
            "stopped" => {
                let thread = body["threadId"].as_i64().unwrap_or(1);
                let reason = body["reason"].as_str().unwrap_or("paused").to_string();
                self.stopped(thread, reason);
            }
            "continued" => {
                if self.state != SessionState::Running {
                    self.running();
                }
            }
            "output" => {
                let category = body["category"].as_str().unwrap_or("console");
                if category != "telemetry" {
                    let text = body["output"].as_str().unwrap_or_default().to_string();
                    self.note(&text);
                }
            }
            "breakpoint" => {
                let b = &body["breakpoint"];
                let Some(id) = b["id"].as_i64() else {
                    return;
                };
                for list in self.breakpoints.values_mut() {
                    for known in list.iter_mut().filter(|k| k.id == Some(id)) {
                        known.verified = b["verified"].as_bool().unwrap_or(known.verified);
                        if let Some(line) = b["line"].as_u64() {
                            known.line = line as u32;
                        }
                    }
                }
            }
            "exited" => self.exit_code = body["exitCode"].as_i64(),
            "terminated" => {
                let how = match self.exit_code {
                    Some(code) => t!("the program exited with code {code}", code),
                    None => t!("the program ended"),
                };
                self.end(how);
            }
            _ => {}
        }
    }

    /// The program is paused in `thread`: show its stack.
    fn stopped(&mut self, thread: i64, reason: String) {
        self.generation += 1;
        self.state = SessionState::Stopped { thread, reason };
        self.frames.clear();
        self.scopes.clear();
        let generation = self.generation;
        let _ = self.send(
            "stackTrace",
            json!({"threadId": thread, "startFrame": 0, "levels": 64}),
            Pending::StackTrace { generation },
        );
    }

    fn closed(&mut self, stderr: &str) {
        self.client = None;
        if self.ended() {
            return;
        }
        let why = if self.stopping {
            "stopped".to_string()
        } else if stderr.is_empty() {
            t!("the debugger ended")
        } else if stderr == "host server restarted or kept process ended" {
            t!("the debugger ended because the host's robotou server restarted or the process ended")
        } else {
            let last = stderr.lines().rev().find(|l| !l.trim().is_empty());
            t!(
                "the debugger ended: {last}",
                last = last.unwrap_or_default().trim()
            )
        };
        self.state = SessionState::Ended(why);
    }

    fn end(&mut self, how: String) {
        self.state = SessionState::Ended(how);
        self.frames.clear();
        self.scopes.clear();
        if let Some(client) = self.client.take() {
            stop_in_background(client, Duration::from_millis(500));
        }
    }
}

/// Ends `client` off the UI thread: an adapter slow to leave must not freeze the app.
fn stop_in_background(client: DapClient, grace: Duration) {
    std::thread::spawn(move || client.stop(grace));
}

/// Ends `client` by `deadline`. The small margin lets a local process finish being killed after
/// using all of its grace; a host whose stop call is stuck is still left to its worker.
fn stop_before(client: DapClient, deadline: Instant) {
    let (done, stopped) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        client.stop(deadline.saturating_duration_since(Instant::now()));
        drop(done);
    });
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = stopped.recv_timeout(remaining + Duration::from_millis(100));
}

/// Ends `client` and waits for it, but not for long: a host that does not answer ends the
/// debugger by itself later.
fn stop_and_wait(client: DapClient, grace: Duration) {
    let (done, stopped) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        client.stop(grace);
        drop(done);
    });
    let _ = stopped.recv_timeout(grace + Duration::from_secs(1));
}

impl Drop for Session {
    /// Waits for the adapter, so none is left behind when robotou exits.
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            stop_and_wait(client, Duration::from_millis(500));
        }
    }
}

fn frame_of(f: &Value) -> Frame {
    Frame {
        id: f["id"].as_i64().unwrap_or(0),
        name: f["name"].as_str().unwrap_or("?").to_string(),
        path: f["source"]["path"].as_str().map(PathBuf::from),
        line: f["line"].as_u64().unwrap_or(0) as u32,
        column: f["column"].as_u64().unwrap_or(0) as u32,
    }
}
