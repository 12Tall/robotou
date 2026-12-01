use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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
