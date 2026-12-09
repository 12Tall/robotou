use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::testing::{commands, fake_adapter};
use crate::{Session, SessionState};

fn wait(session: &mut Session, what: &str, done: impl Fn(&Session) -> bool) {
    let start = Instant::now();
    while !done(session) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{what}: {:?}",
            session.state()
        );
        session.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn poll_for(session: &mut Session, duration: Duration) {
    let start = Instant::now();
    while start.elapsed() < duration {
        session.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn stopped_at(session: &Session) -> Option<u32> {
    // Stopped, with the stack and the locals in.
    let has_locals = session.scopes().first().is_some_and(|s| !s.rows.is_empty());
    match session.state() {
        SessionState::Stopped { .. } if has_locals => session.current_location().map(|(_, l)| l),
        _ => None,
    }
}

fn source() -> PathBuf {
    PathBuf::from("/work/src/main.rs")
}

fn start(lines: u32, breakpoints: &[u32]) -> (Session, crate::testing::Received) {
    let (client, received) = fake_adapter();
    let mut wanted = BTreeMap::new();
    wanted.insert(source(), breakpoints.to_vec());
    let launch = json!({"program": "/work/target/debug/app", "source": source(), "lines": lines});
    (Session::start(client, launch, wanted), received)
}

#[test]
fn a_run_stops_at_breakpoints_shows_the_stack_and_variables_and_exits() {
    let (mut s, received) = start(10, &[3, 7]);
    wait(&mut s, "never stopped at 3", |s| stopped_at(s) == Some(3));
    // The protocol's order: breakpoints go between `initialized` and `configurationDone`.
    let sent = commands(&received);
    assert_eq!(
        sent[..4],
        [
            "initialize",
            "launch",
            "setBreakpoints",
            "configurationDone"
        ]
    );
    assert_eq!(s.frames().len(), 2);
    assert_eq!(s.frames()[0].name, "inner");
    assert_eq!(s.current_location(), Some((source().as_path(), 3)));
    let locals = &s.scopes()[0];
    assert_eq!(locals.name, "Locals");
    assert_eq!(locals.rows[0].name, "line");
    assert_eq!(locals.rows[0].value, "3");
    assert_eq!(locals.rows[0].type_name.as_deref(), Some("u32"));
    // An expensive scope is listed but not fetched by itself.
    assert!(s.scopes()[1].expensive && s.scopes()[1].rows.is_empty());
    let bps = &s.breakpoints()[&source()];
    assert!(bps.iter().all(|b| b.verified), "{bps:?}");

    s.step_over();
    assert_eq!(s.state(), &SessionState::Running, "running at once");
    wait(&mut s, "never stepped to 4", |s| stopped_at(s) == Some(4));
    s.resume();
    wait(&mut s, "never stopped at 7", |s| stopped_at(s) == Some(7));
    s.resume();
    wait(&mut s, "never ended", Session::ended);
    assert_eq!(
        s.state(),
        &SessionState::Ended("the program exited with code 0".into())
    );
    assert_eq!(s.exit_code(), Some(0));
    assert!(
        s.output().iter().any(|l| l == "ran from 7"),
        "{:?}",
        s.output()
    );
    assert!(s.current_location().is_none());
}

#[test]
fn variables_expand_and_collapse_and_an_expensive_scope_is_fetched_on_demand() {
    let (mut s, _) = start(10, &[2]);
    wait(&mut s, "never stopped", |s| stopped_at(s) == Some(2));
    assert_eq!(s.scopes()[0].rows.len(), 2);
    s.toggle(0, 1);
    wait(&mut s, "point never expanded", |s| {
        s.scopes()[0].rows.len() == 4
    });
    let rows: Vec<(usize, &str)> = s.scopes()[0]
        .rows
        .iter()
        .map(|r| (r.depth, r.name.as_str()))
        .collect();
    assert_eq!(rows, [(0, "line"), (0, "point"), (1, "x"), (1, "y")]);
    s.toggle(0, 1);
    assert_eq!(s.scopes()[0].rows.len(), 2, "collapsed");
    // A row without children does nothing.
    s.toggle(0, 0);
    assert_eq!(s.scopes()[0].rows.len(), 2);

    s.toggle(1, 0);
    wait(&mut s, "registers never came", |s| {
        !s.scopes()[1].rows.is_empty()
    });
    assert_eq!(s.scopes()[1].rows[0].name, "rip");

    // Another frame's scopes.
    s.select_frame(1);
    assert_eq!(s.selected_frame(), 1);
    wait(&mut s, "frame 1's scopes never came", |s| {
        stopped_at(s).is_some()
    });
    assert_eq!(s.current_location(), Some((source().as_path(), 1)));
}

#[test]
fn a_failed_step_leaves_the_program_where_it_was() {
    let (mut s, _) = start(10, &[5]);
    wait(&mut s, "never stopped", |s| stopped_at(s) == Some(5));
    s.step_in();
    assert_eq!(s.state(), &SessionState::Running);
    wait(&mut s, "never came back to 5", |s| stopped_at(s) == Some(5));
    assert!(
        s.output()
            .iter()
            .any(|l| l == "stepIn: cannot step in here"),
        "{:?}",
        s.output()
    );
}

#[test]
fn breakpoints_set_while_running_are_sent_at_once_and_pause_stops() {
    let (mut s, received) = start(10, &[2]);
    wait(&mut s, "never stopped", |s| stopped_at(s) == Some(2));
    s.set_breakpoints(&source(), vec![6]);
    s.resume();
    wait(&mut s, "never stopped at the new breakpoint", |s| {
        stopped_at(s) == Some(6)
    });
    assert_eq!(
        commands(&received)
            .iter()
            .filter(|c| *c == "setBreakpoints")
            .count(),
        2
    );
    // Breakpoints of a file the program does not have are kept, not verified.
    s.set_breakpoints(Path::new("/elsewhere.rs"), vec![1]);
    wait(&mut s, "never answered", |s| {
        s.breakpoints().contains_key(Path::new("/elsewhere.rs"))
    });
    assert!(!s.breakpoints()[Path::new("/elsewhere.rs")][0].verified);

    s.stop();
    assert_eq!(s.state(), &SessionState::Ended("stopped".into()));
    let start = Instant::now();
    while commands(&received).last().map(String::as_str) != Some("disconnect") {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "never disconnected"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn an_outage_blocks_commands_and_resends_breakpoints_when_it_recovers() {
    let (client, received) = fake_adapter();
    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let client = client.with_connection_status(
        Arc::new(move || watch.load(Ordering::SeqCst)),
        Arc::new(|| None),
    );
    let mut wanted = BTreeMap::new();
    wanted.insert(source(), vec![2]);
    let launch = json!({"program": "/work/target/debug/app", "source": source(), "lines": 10});
    let mut s = Session::start(client, launch, wanted);
    wait(&mut s, "never stopped", |s| stopped_at(s) == Some(2));

    lost.store(true, Ordering::SeqCst);
    assert!(s.poll());
    assert!(s.waiting());
    let sent = commands(&received).len();
    s.set_breakpoints(&source(), vec![8]);
    s.step_over();
    assert_eq!(
        commands(&received).len(),
        sent,
        "no request crossed the outage"
    );
    assert!(matches!(s.state(), SessionState::Stopped { .. }));

    lost.store(false, Ordering::SeqCst);
    assert!(s.poll());
    wait(&mut s, "breakpoints were not resent", |_| {
        commands(&received)
            .iter()
            .filter(|command| *command == "setBreakpoints")
            .count()
            == 2
    });
    assert!(!s.waiting());
    assert_eq!(stopped_at(&s), Some(2), "the same pause survived");
    s.step_over();
    wait(&mut s, "a step after reconnect did not work", |s| {
        stopped_at(s) == Some(3)
    });
    s.stop();
}

struct EndsWhen(Receiver<()>);

impl Read for EndsWhen {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        self.0.recv().ok();
        Ok(0)
    }
}

impl BufRead for EndsWhen {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.0.recv().ok();
        Ok(&[])
    }

    fn consume(&mut self, _amount: usize) {}
}

#[test]
fn an_initialize_response_during_an_outage_keeps_the_launch_request() {
    let (client, received) = fake_adapter();
    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let client = client.with_connection_status(
        Arc::new(move || watch.load(Ordering::SeqCst)),
        Arc::new(|| None),
    );
    let mut wanted = BTreeMap::new();
    wanted.insert(source(), vec![2]);
    let launch = json!({"program": "/work/target/debug/app", "source": source(), "lines": 10});
    let mut session = Session::start(client, launch, wanted);

    lost.store(true, Ordering::SeqCst);
    poll_for(&mut session, Duration::from_millis(200));
    assert_eq!(commands(&received), ["initialize"]);

    lost.store(false, Ordering::SeqCst);
    wait(&mut session, "the launch request was lost", |s| {
        stopped_at(s) == Some(2)
    });
    session.stop();
}

#[test]
fn a_stopped_event_during_an_outage_keeps_its_stack_and_variables_requests() {
    let (client, received) = fake_adapter();
    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let client = client.with_connection_status(
        Arc::new(move || watch.load(Ordering::SeqCst)),
        Arc::new(|| None),
    );
    let mut wanted = BTreeMap::new();
    wanted.insert(source(), vec![2]);
    let launch = json!({"program": "/work/target/debug/app", "source": source(), "lines": 10});
    let mut session = Session::start(client, launch, wanted);
    wait(&mut session, "never stopped", |s| stopped_at(s) == Some(2));

    session.step_over();
    lost.store(true, Ordering::SeqCst);
    poll_for(&mut session, Duration::from_millis(200));
    assert!(matches!(session.state(), SessionState::Stopped { .. }));

    lost.store(false, Ordering::SeqCst);
    wait(&mut session, "the stopped state was not restored", |s| {
        stopped_at(s) == Some(3)
    });
    assert!(commands(&received)
        .iter()
        .any(|command| command == "stackTrace"));
    session.stop();
}

/// A client whose connection is lost while the flag is set.
fn losable(client: crate::DapClient) -> (crate::DapClient, Arc<AtomicBool>) {
    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let waiting = Arc::new(move || watch.load(Ordering::SeqCst));
    let client = client.with_connection_status(waiting, Arc::new(|| None));
    (client, lost)
}

#[test]
fn a_request_made_as_the_connection_goes_is_kept() {
    // Connected when the request is made, lost at every later look until it is back.
    let (client, received) = fake_adapter();
    let looks = std::sync::atomic::AtomicUsize::new(0);
    let back = Arc::new(AtomicBool::new(false));
    let is_back = Arc::clone(&back);
    let mut client = client.with_connection_status(
        Arc::new(move || {
            looks.fetch_add(1, Ordering::SeqCst) > 0 && !is_back.load(Ordering::SeqCst)
        }),
        Arc::new(|| None),
    );
    assert!(client.request("initialize", json!({})).is_some());
    assert!(client.request("threads", json!({})).is_some());
    back.store(true, Ordering::SeqCst);
    assert!(client.flush_deferred());
    let start = Instant::now();
    while commands(&received).len() < 2 {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(commands(&received), ["initialize", "threads"]);
}

#[test]
fn breakpoints_changed_in_an_outage_at_startup_arrive_before_the_program_runs() {
    let (client, received) = fake_adapter();
    let (mut client, lost) = losable(client);
    let at =
        |path: &str, line: u32| json!({"source": {"path": path}, "breakpoints": [{"line": line}]});
    lost.store(true, Ordering::SeqCst);
    let first = client.set_breakpoints(at("/a.rs", 8));
    client.request("configurationDone", json!({})).unwrap();
    assert_eq!(client.set_breakpoints(at("/a.rs", 2)), first, "replaced");
    client.set_breakpoints(at("/b.rs", 5)).unwrap();
    assert!(commands(&received).is_empty());

    lost.store(false, Ordering::SeqCst);
    assert!(client.flush_deferred());
    let start = Instant::now();
    while commands(&received).len() < 3 {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        commands(&received),
        ["setBreakpoints", "setBreakpoints", "configurationDone"]
    );
    let lines: Vec<_> = received.lock().unwrap()[..2]
        .iter()
        .map(|m| m["arguments"]["breakpoints"][0]["line"].clone())
        .collect();
    assert_eq!(lines, [2, 5], "the latest lines");
}

struct EndsOnDisconnect {
    written: Vec<u8>,
    ended: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
}

impl Write for EndsOnDisconnect {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.written.extend_from_slice(data);
        if self
            .written
            .windows(b"\"command\":\"disconnect\"".len())
            .any(|part| part == b"\"command\":\"disconnect\"")
        {
            self.disconnected.store(true, Ordering::SeqCst);
            self.ended.store(true, Ordering::SeqCst);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Healthy {
    ended: Arc<AtomicBool>,
    killed: Arc<AtomicBool>,
}

impl robotou_lsp::process::Process for Healthy {
    fn ended(&mut self) -> io::Result<bool> {
        Ok(self.ended.load(Ordering::SeqCst))
    }

    fn kill(&mut self) {
        self.killed.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_healthy_adapter_ends_normally_before_the_deadline() {
    let ended = Arc::new(AtomicBool::new(false));
    let disconnected = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(AtomicBool::new(false));
    let client = crate::DapClient::over(
        robotou_lsp::process::Started {
            stdout: Box::new(io::empty()),
            stdin: Box::new(EndsOnDisconnect {
                written: Vec::new(),
                ended: Arc::clone(&ended),
                disconnected: Arc::clone(&disconnected),
            }),
            stderr: None,
            process: Box::new(Healthy {
                ended,
                killed: Arc::clone(&killed),
            }),
        },
        None,
    );
    let mut session = Session::start(client, json!({}), BTreeMap::new());
    session.stop_now(Instant::now() + Duration::from_millis(300));

    assert!(disconnected.load(Ordering::SeqCst));
    assert!(!killed.load(Ordering::SeqCst));
    assert!(session.ended());
}

/// A process on a host that does not answer: ending it waits until the test is over.
struct Frozen(Receiver<()>);

impl robotou_lsp::process::Process for Frozen {
    fn ended(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    fn kill(&mut self) {
        let _ = self.0.recv();
    }
}

#[test]
fn quitting_waits_only_shortly_for_a_debugger_that_does_not_answer() {
    let (over, held) = std::sync::mpsc::channel();
    let (end, ending) = std::sync::mpsc::channel();
    let client = crate::DapClient::over(
        robotou_lsp::process::Started {
            stdout: Box::new(EndsWhen(ending)),
            stdin: Box::new(io::sink()),
            stderr: None,
            process: Box::new(Frozen(held)),
        },
        None,
    );
    let mut session = Session::start(client, json!({}), BTreeMap::new());
    let rescue = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        drop(over);
    });
    let start = Instant::now();
    session.stop_now(start + Duration::from_millis(50));
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "quitting waited {took:?}");
    assert!(session.ended());
    drop((end, rescue));
}

#[test]
fn a_lost_process_after_server_restart_has_a_clear_terminal_reason() {
    let (end, ending) = std::sync::mpsc::channel();
    let client = crate::DapClient::from_io(EndsWhen(ending), io::sink(), None)
        .with_connection_status(
            Arc::new(|| false),
            Arc::new(|| Some("host server restarted or kept process ended".into())),
        );
    let mut session = Session::start(client, json!({}), BTreeMap::new());
    end.send(()).unwrap();
    wait(
        &mut session,
        "the ended transport was not reported",
        Session::ended,
    );
    assert_eq!(
        session.state(),
        &SessionState::Ended(
            "the debugger ended because the host's robotou server restarted or the process ended"
                .into()
        )
    );
}

#[test]
fn without_breakpoints_the_program_runs_to_its_end() {
    let (mut s, _) = start(3, &[]);
    wait(&mut s, "never ended", Session::ended);
    assert_eq!(s.exit_code(), Some(0));
}

#[cfg(unix)]
#[test]
fn paths_are_host_paths_for_the_adapter_and_cache_paths_here() {
    use crate::testing::fake_adapter_mapped;
    use std::sync::Arc;

    let map = robotou_lsp::UriMap::new(Path::new("/cache/dev/home/deb/p"), "/home/deb/p").unwrap();
    let (client, received) = fake_adapter_mapped(Some(Arc::new(map)));
    let local = PathBuf::from("/cache/dev/home/deb/p/src/main.rs");
    let mut wanted = BTreeMap::new();
    wanted.insert(local.clone(), vec![4]);
    let launch =
        json!({"program": "/cache/dev/home/deb/p/target/debug/p", "source": local, "lines": 9});
    let mut s = Session::start(client, launch, wanted);
    wait(&mut s, "never stopped", |s| stopped_at(s) == Some(4));
    let sent = received.lock().unwrap().clone();
    assert_eq!(
        sent[1]["arguments"]["program"],
        "/home/deb/p/target/debug/p"
    );
    assert_eq!(
        sent[2]["arguments"]["source"]["path"],
        "/home/deb/p/src/main.rs"
    );
    assert_eq!(s.current_location(), Some((local.as_path(), 4)));
    assert!(s.breakpoints().contains_key(&local));
}

#[test]
fn an_adapter_that_cannot_start_ends_the_session_and_says_why() {
    let argv = vec!["robotou-no-such-debugger".to_string()];
    assert!(crate::DapClient::spawn(&argv, Path::new("."), None).is_err());

    // One that exits at once: the session ends with its last words.
    #[cfg(unix)]
    {
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo 'gdb: command not found' >&2; exit 127".to_string(),
        ];
        let client = crate::DapClient::spawn(&argv, Path::new("."), None).unwrap();
        let mut s = Session::start(client, json!({}), BTreeMap::new());
        wait(&mut s, "never ended", Session::ended);
        assert_eq!(
            s.state(),
            &SessionState::Ended("the debugger ended: gdb: command not found".into())
        );
    }
}
