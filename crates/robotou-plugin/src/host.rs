//! A running plugin: its program, the JSON-RPC messages to and from it, and its log.
//!
//! Messages are JSON-RPC 2.0 objects, one per line, on the program's standard input and output.
//! Lines that are not JSON objects are written to the log and otherwise ignored; so is what the
//! program writes to its standard error. Nothing here blocks the caller: answers and the
//! plugin's own requests come back through [`Plugin::poll`].

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::manifest::Manifest;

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
    child: Arc<Mutex<Child>>,
    stdin: Option<ChildStdin>,
    incoming: Receiver<Incoming>,
    next_id: u64,
    log: Arc<Mutex<Option<std::fs::File>>>,
    ended: bool,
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

fn log_line(log: &Mutex<Option<std::fs::File>>, line: &str) {
    if let Some(file) = log.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(file, "{line}");
    }
}

impl Plugin {
    /// Starts the plugin of `manifest` in `dir` (its folder; an MCP server's, the workspace),
    /// appending what it says on its
    /// standard error (and lines that are not messages) to `log`.
    pub fn start(manifest: &Manifest, dir: &Path, log: &Path) -> Result<Plugin> {
        if let Some(parent) = log.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log = Arc::new(Mutex::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .ok(),
        ));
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
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;
        let child = Arc::new(Mutex::new(child));
        let (tx, incoming) = channel();

        let err_log = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                match line {
                    Ok(line) => log_line(&err_log, &line),
                    Err(_) => break,
                }
            }
        });

        let out_log = Arc::clone(&log);
        let waited = Arc::clone(&child);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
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
            let code = waited
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .wait()
                .ok()
                .and_then(|status| status.code());
            log_line(
                &out_log,
                &format!(
                    "--- ended: {}",
                    code.map_or("no exit code".into(), |c| c.to_string())
                ),
            );
            let _ = tx.send(Incoming::Exited { code });
        });

        Ok(Plugin {
            name: manifest.name.clone(),
            child,
            stdin,
            incoming,
            next_id: 1,
            log,
            ended: false,
        })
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
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .with_context(|| format!("plugin {} has ended", self.name))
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
        let child = Arc::clone(&self.child);
        std::thread::spawn(move || {
            let until = Instant::now() + grace;
            while Instant::now() < until {
                let done = child
                    .try_lock()
                    .map(|mut c| matches!(c.try_wait(), Ok(Some(_))))
                    // The reader is waiting on it: it is ending.
                    .unwrap_or(false);
                if done {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Ok(mut child) = child.try_lock() {
                let _ = child.kill();
            }
        });
    }
}

/// A line as a message, `None` when it is not one.
fn parse(line: &str) -> Option<Incoming> {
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
        let child = Arc::clone(&plugin.child);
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
