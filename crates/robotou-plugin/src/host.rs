//! A running plugin: its program, the JSON-RPC messages to and from it, and its log.
//!
//! Messages are JSON-RPC 2.0 objects, one per line, on the program's standard input and output.
//! Lines that are not JSON objects are written to the log and otherwise ignored; so is what the
//! program writes to its standard error. Nothing here blocks the caller: answers and the
//! plugin's own requests come back through [`Plugin::poll`].

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::manifest::Manifest;

/// The longest line read from a plugin; the rest of a longer one is left out, so it is no message.
pub(crate) const MAX_LINE: usize = 16 * 1024 * 1024;

/// The most characters of a line written to the log.
const MAX_LOG_LINE: usize = 4_000;

/// Messages kept for a plugin that does not read them, and from one not yet polled. Past it,
/// sending fails, and the plugin waits.
pub(crate) const QUEUE: usize = 256;

/// How long a program may go on after closing its output: robotou cannot hear it any more.
const SILENT_GRACE: Duration = Duration::from_secs(5);

/// What came from a plugin.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// The plugin asks robotou something: answer with [`Plugin::respond`]. Without an id it is a
    /// notification, which is not answered.
    Request {
        id: Option<Value>,
        method: String,
        params: Value,
    },
    /// The answer to [`Plugin::call`] number `id`.
    Response {
        id: u64,
        result: std::result::Result<Value, String>,
    },
    /// The program ended, with its exit code when it has one.
    Exited { code: Option<i32> },
}

/// A plugin's program, started.
pub struct Plugin {
    name: String,
    /// `None` for an MCP server over HTTP.
    child: Option<Arc<Mutex<Child>>>,
    /// To the thread that writes its standard input, which is closed when this is dropped.
    stdin: Option<SyncSender<String>>,
    incoming: Receiver<Incoming>,
    next_id: u64,
    log: Log,
    ended: bool,
}

pub(crate) type Log = Arc<Mutex<Option<std::fs::File>>>;

/// The log at `path`, to append to; what is written goes nowhere when it cannot be opened.
pub(crate) fn open_log(path: &Path) -> Log {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    Arc::new(Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok(),
    ))
}

/// The program of `manifest`, as run in its folder `dir`: a first word with a `/` (or `\`) is a
/// path in the folder; anything else is found on the PATH.
fn program(manifest: &Manifest, dir: &Path) -> PathBuf {
    let first = &manifest.command[0];
    let path = Path::new(first);
    if path.is_relative() && (first.contains('/') || first.contains('\\')) {
        dir.join(path)
    } else {
        path.to_path_buf()
    }
}

pub(crate) fn log_line(log: &Mutex<Option<std::fs::File>>, line: &str) {
    if let Some(file) = log.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let line: String = line.chars().take(MAX_LOG_LINE).collect();
        let _ = writeln!(file, "{line}");
    }
}

/// The next line of `reader`, without its end, at most [`MAX_LINE`] bytes of it. `None` at the end.
pub(crate) fn read_line(reader: &mut impl BufRead) -> Option<String> {
    let mut line = Vec::new();
    let limit = MAX_LINE as u64;
    if reader.take(limit).read_until(b'\n', &mut line).ok()? == 0 {
        return None;
    }
    if line.last() != Some(&b'\n') && line.len() == MAX_LINE {
        skip_line(reader).ok()?;
    }
    Some(
        String::from_utf8_lossy(&line)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    )
}

/// Reads to the end of the line, keeping nothing.
fn skip_line(reader: &mut impl BufRead) -> io::Result<()> {
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(());
        }
        let end = buf.iter().position(|b| *b == b'\n');
        let used = end.map_or(buf.len(), |at| at + 1);
        reader.consume(used);
        if end.is_some() {
            return Ok(());
        }
    }
}

/// Waits for `child` without holding its lock, and ends it when it goes on past `grace`.
fn wait_or_kill(child: &Mutex<Child>, grace: Duration) -> Option<i32> {
    let until = Instant::now() + grace;
    loop {
        {
            let mut child = child.lock().unwrap_or_else(|e| e.into_inner());
            match child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) if Instant::now() < until => {}
                Ok(None) => {
                    let _ = child.kill();
                    return child.wait().ok().and_then(|status| status.code());
                }
                Err(_) => return None,
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Plugin {
    /// Starts the plugin of `manifest` in `dir` (its folder; an MCP server's, the workspace),
    /// appending what it says on its
    /// standard error (and lines that are not messages) to `log`.
    pub fn start(manifest: &Manifest, dir: &Path, log: &Path) -> Result<Plugin> {
        let log = open_log(log);
        log_line(
            &log,
            &format!("--- started: {}", manifest.command.join(" ")),
        );
        let mut command = Command::new(program(manifest, dir));
        command
            .args(&manifest.command[1..])
            .envs(&manifest.env)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("cannot start {}", manifest.command[0]))?;
        let mut input = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;
        let child = Arc::new(Mutex::new(child));
        let (tx, incoming) = sync_channel(QUEUE);

        // On a thread: a plugin that does not read its input must not hold robotou up.
        let (stdin, lines) = sync_channel::<String>(QUEUE);
        std::thread::spawn(move || {
            for line in lines {
                if input
                    .write_all(line.as_bytes())
                    .and_then(|()| input.flush())
                    .is_err()
                {
                    break;
                }
            }
        });

        let err_log = Arc::clone(&log);
        std::thread::spawn(move || {
            let mut stderr = BufReader::new(stderr);
            while let Some(line) = read_line(&mut stderr) {
                log_line(&err_log, &line);
            }
        });

        let out_log = Arc::clone(&log);
        let waited = Arc::clone(&child);
        std::thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            while let Some(line) = read_line(&mut stdout) {
                match parse(&line) {
                    Some(message) => {
                        if tx.send(message).is_err() {
                            return;
                        }
                    }
                    None if line.trim().is_empty() => {}
                    None => log_line(&out_log, &format!("(not a message) {line}")),
                }
            }
            let code = wait_or_kill(&waited, SILENT_GRACE);
            log_line(
                &out_log,
                &format!(
                    "--- ended: {}",
                    code.map_or("no exit code".into(), |c| c.to_string())
                ),
            );
            let _ = tx.send(Incoming::Exited { code });
        });

        Ok(Plugin::from_parts(
            &manifest.name,
            Some(child),
            stdin,
            incoming,
            log,
        ))
    }

    /// One whose messages go to `outgoing` and come from `incoming`.
    pub(crate) fn from_parts(
        name: &str,
        child: Option<Arc<Mutex<Child>>>,
        outgoing: SyncSender<String>,
        incoming: Receiver<Incoming>,
        log: Log,
    ) -> Plugin {
        Plugin {
            name: name.to_string(),
            child,
            stdin: Some(outgoing),
            incoming,
            next_id: 1,
            log,
            ended: false,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .with_context(|| format!("plugin {} has ended", self.name))?;
        let mut line = serde_json::to_string(message)?;
        line.push('\n');
        stdin.try_send(line).map_err(|e| match e {
            TrySendError::Full(_) => anyhow!("plugin {} does not read its messages", self.name),
            TrySendError::Disconnected(_) => anyhow!("plugin {} has ended", self.name),
        })
    }

    /// Asks the plugin `method`; the answer comes as [`Incoming::Response`] with the id returned.
    pub fn call(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    /// Tells the plugin `method`, with no answer.
    pub fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Answers the plugin's request `id`.
    pub fn respond(&mut self, id: Value, result: std::result::Result<Value, String>) -> Result<()> {
        let message = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(message) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": message}})
            }
        };
        self.send(&message)
    }

    /// The next message from the plugin, if one has come.
    pub fn poll(&mut self) -> Option<Incoming> {
        match self.incoming.try_recv() {
            Ok(message) => {
                if matches!(message, Incoming::Exited { .. }) {
                    self.ended = true;
                    self.stdin = None;
                }
                Some(message)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) if !self.ended => {
                self.ended = true;
                self.stdin = None;
                Some(Incoming::Exited { code: None })
            }
            Err(TryRecvError::Disconnected) => None,
        }
    }

    /// Whether the program has ended (as of the last [`Plugin::poll`]).
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Asks the plugin to stop (`shutdown`, then its input closed) and ends it if it has not
    /// within `grace`. Does not wait.
    pub fn stop(mut self, grace: Duration) {
        if !self.ended {
            let _ = self.notify("shutdown", Value::Null);
        }
        self.stdin = None;
        log_line(&self.log, "--- stopping");
        if let Some(child) = self.child.take() {
            std::thread::spawn(move || {
                wait_or_kill(&child, grace);
            });
        }
    }
}

/// A line as a message, `None` when it is not one.
pub(crate) fn parse(line: &str) -> Option<Incoming> {
    let value: Value = serde_json::from_str(line).ok()?;
    let object = value.as_object()?;
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        return Some(Incoming::Request {
            id: object.get("id").filter(|id| !id.is_null()).cloned(),
            method: method.to_string(),
            params: object.get("params").cloned().unwrap_or(Value::Null),
        });
    }
    let id = object.get("id")?.as_u64()?;
    let result = match (object.get("result"), object.get("error")) {
        (_, Some(error)) => Err(error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), str::to_string)),
        (Some(result), None) => Ok(result.clone()),
        (None, None) => return None,
    };
    Some(Incoming::Response { id, result })
}

/// When a plugin that keeps ending may be started again: after 1 s, then 2, 4… up to a minute
/// after its last end; after 5 ends within 5 minutes, not until it is reloaded.
#[derive(Debug, Default)]
pub struct Backoff {
    ends: Vec<Instant>,
}

impl Backoff {
    const GIVE_UP_AFTER: usize = 5;
    const WINDOW: Duration = Duration::from_secs(300);

    /// It ended without being asked to.
    pub fn ended(&mut self, now: Instant) {
        self.ends
            .retain(|t| now.saturating_duration_since(*t) < Self::WINDOW);
        self.ends.push(now);
    }

    /// It has ended too often to be started again by itself.
    pub fn given_up(&self, now: Instant) -> bool {
        self.ends
            .iter()
            .filter(|t| now.saturating_duration_since(**t) < Self::WINDOW)
            .count()
            >= Self::GIVE_UP_AFTER
    }

    /// How long until it may be started again; zero when it may now.
    pub fn wait(&self, now: Instant) -> Duration {
        let Some(last) = self.ends.last() else {
            return Duration::ZERO;
        };
        let shift = (self.ends.len() - 1).min(6) as u32;
        let delay = Duration::from_secs(1 << shift).min(Duration::from_secs(60));
        delay.saturating_sub(now.saturating_duration_since(*last))
    }

    /// Reloaded by the user: a fresh start.
    pub fn reset(&mut self) {
        self.ends.clear();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Marks a run of this test binary as the fake plugin (a filter that names no test).
    const MARKER: &str = "robotou-fake-plugin-marker";

    /// The fake plugin: this test, when the binary is run with [`MARKER`]. Otherwise it does
    /// nothing. It answers `initialize`, `echo` and `command/run` (`hello` asks robotou
    /// `ui/pick` and tells what it got; `crash` exits with 3), and stops on `shutdown`.
    #[test]
    fn fake_plugin() {
        if !std::env::args().any(|a| a == MARKER) {
            return;
        }
        eprintln!("fake plugin on stderr");
        let mut out = std::io::stdout();
        let mut say = |value: Value| {
            let _ = writeln!(out, "{value}");
            let _ = out.flush();
        };
        // The test harness has printed `test … ` without ending the line.
        let _ = writeln!(std::io::stdout());
        say(json!("not an object"));
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            match message.get("method").and_then(Value::as_str) {
                Some("initialize") => say(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
                Some("echo") => {
                    say(json!({"jsonrpc": "2.0", "id": id, "result": message["params"].clone()}))
                }
                Some("command/run") => match message["params"]["id"].as_str() {
                    Some("hello") => {
                        say(json!({"jsonrpc": "2.0", "id": "p1", "method": "ui/pick",
                                   "params": {"items": ["a", "b"]}}));
                        say(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                    }
                    Some("crash") => std::process::exit(3),
                    _ => say(json!({"jsonrpc": "2.0", "id": id,
                                    "error": {"code": 1, "message": "no such command"}})),
                },
                Some("shutdown") => std::process::exit(0),
                Some(_) => {}
                // An answer to its ui/pick.
                None => say(json!({"jsonrpc": "2.0", "method": "ui/notify",
                                   "params": {"text": format!("got {}", message["result"])}})),
            }
        }
        std::process::exit(0);
    }

    /// A manifest that runs [`fake_plugin`].
    pub(crate) fn fake_manifest() -> Manifest {
        let exe = std::env::current_exe().unwrap();
        let mut m = Manifest::parse("name = \"fake\"\ncommand = [\"x\"]\n").unwrap();
        m.command = vec![
            exe.to_string_lossy().into_owned(),
            "--exact".into(),
            "host::tests::fake_plugin".into(),
            MARKER.into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        m
    }

    pub(crate) fn next(plugin: &mut Plugin) -> Incoming {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(message) = plugin.poll() {
                return message;
            }
            assert!(Instant::now() < until, "no message from the plugin");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn messages_go_both_ways_and_the_rest_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("logs").join("fake.log");
        let mut plugin = Plugin::start(&fake_manifest(), dir.path(), &log).unwrap();
        let init = plugin.call("initialize", json!({})).unwrap();
        assert_eq!(
            next(&mut plugin),
            Incoming::Response {
                id: init,
                result: Ok(json!({}))
            }
        );
        let echo = plugin.call("echo", json!({"x": [1, 2]})).unwrap();
        assert_eq!(
            next(&mut plugin),
            Incoming::Response {
                id: echo,
                result: Ok(json!({"x": [1, 2]}))
            }
        );
        let run = plugin
            .call("command/run", json!({"id": "hello", "args": []}))
            .unwrap();
        assert_eq!(
            next(&mut plugin),
            Incoming::Request {
                id: Some(json!("p1")),
                method: "ui/pick".into(),
                params: json!({"items": ["a", "b"]})
            }
        );
        assert_eq!(
            next(&mut plugin),
            Incoming::Response {
                id: run,
                result: Ok(json!({}))
            }
        );
        plugin.respond(json!("p1"), Ok(json!("b"))).unwrap();
        assert_eq!(
            next(&mut plugin),
            Incoming::Request {
                id: None,
                method: "ui/notify".into(),
                params: json!({"text": "got \"b\""})
            }
        );
        let unknown = plugin.call("command/run", json!({"id": "nope"})).unwrap();
        assert_eq!(
            next(&mut plugin),
            Incoming::Response {
                id: unknown,
                result: Err("no such command".into())
            }
        );
        plugin.call("command/run", json!({"id": "crash"})).unwrap();
        assert_eq!(next(&mut plugin), Incoming::Exited { code: Some(3) });
        assert!(plugin.ended());
        assert!(plugin.call("echo", json!(1)).is_err(), "nothing goes to it");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("fake plugin on stderr"), "{text}");
        assert!(text.contains("(not a message) \"not an object\""), "{text}");
        assert!(text.contains("--- ended: 3"), "{text}");
    }

    #[test]
    fn stop_asks_then_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut plugin =
            Plugin::start(&fake_manifest(), dir.path(), &dir.path().join("log")).unwrap();
        plugin.call("initialize", json!({})).unwrap();
        next(&mut plugin);
        let child = Arc::clone(plugin.child.as_ref().unwrap());
        plugin.stop(Duration::from_secs(5));
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(mut c) = child.try_lock() {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    break;
                }
            }
            assert!(Instant::now() < until, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_line_without_end_is_cut_and_the_next_is_whole() {
        let mut text = vec![b'x'; MAX_LINE + 10];
        text.extend_from_slice(b"\n\xff ok\r\nlast");
        let mut reader = BufReader::new(text.as_slice());
        assert_eq!(read_line(&mut reader).unwrap().len(), MAX_LINE);
        assert_eq!(read_line(&mut reader).unwrap(), "\u{fffd} ok");
        assert_eq!(read_line(&mut reader).unwrap(), "last");
        assert_eq!(read_line(&mut reader), None);
    }

    /// A plugin run by `sh`.
    #[cfg(unix)]
    fn sh(script: &str, dir: &Path) -> Plugin {
        let mut m = fake_manifest();
        m.command = vec!["sh".into(), "-c".into(), script.into()];
        Plugin::start(&m, dir, &dir.join("log")).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn stop_ends_a_plugin_that_closed_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = sh("echo $$ > pid; exec >&- 2>&-; exec sleep 60", dir.path());
        std::thread::sleep(Duration::from_millis(300));
        let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        plugin.stop(Duration::from_millis(100));
        std::thread::sleep(Duration::from_secs(2));
        let alive = Path::new("/proc").join(pid.trim()).join("stat");
        let state = std::fs::read_to_string(alive).unwrap_or_default();
        assert!(state.is_empty() || state.contains(") Z "), "{state}");
    }

    #[cfg(unix)]
    #[test]
    fn a_plugin_that_does_not_read_holds_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut plugin = sh("exec sleep 8", dir.path());
        let started = Instant::now();
        let _ = plugin.call("echo", json!("x".repeat(1 << 20)));
        assert!(started.elapsed() < Duration::from_secs(2), "it blocked");
        plugin.stop(Duration::ZERO);
    }

    #[test]
    fn a_program_that_is_not_there_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = fake_manifest();
        m.command = vec!["./not-there".into()];
        let err = Plugin::start(&m, dir.path(), &dir.path().join("log"))
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("cannot start ./not-there"),
            "{err:#}"
        );
    }

    #[test]
    fn a_plugin_that_keeps_ending_waits_longer_then_is_given_up() {
        let mut backoff = Backoff::default();
        let t0 = Instant::now();
        assert_eq!(backoff.wait(t0), Duration::ZERO);
        backoff.ended(t0);
        assert_eq!(backoff.wait(t0), Duration::from_secs(1));
        assert_eq!(backoff.wait(t0 + Duration::from_secs(2)), Duration::ZERO);
        backoff.ended(t0 + Duration::from_secs(2));
        assert_eq!(
            backoff.wait(t0 + Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        for s in [5, 10, 20] {
            assert!(!backoff.given_up(t0 + Duration::from_secs(s)));
            backoff.ended(t0 + Duration::from_secs(s));
        }
        assert!(backoff.given_up(t0 + Duration::from_secs(21)));
        // Long after, the old ends no longer count.
        assert!(!backoff.given_up(t0 + Duration::from_secs(400)));
        backoff.reset();
        assert_eq!(backoff.wait(t0), Duration::ZERO);
    }
}
