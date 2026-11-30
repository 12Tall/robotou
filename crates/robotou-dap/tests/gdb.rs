//! The session against a real adapter: gdb's own (`gdb -i dap`, GDB 14 or later), debugging a
//! small Rust program built here with debug info. Opt-in: needs gdb and rustc on PATH.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use robotou_dap::{DapClient, Session, SessionState};
use serde_json::json;

const PROGRAM: &str = "fn add(a: u32, b: u32) -> u32 {
    let sum = a + b;
    sum
}

fn main() {
    let x = 2;
    let y = add(x, 3);
    println!(\"sum is {y}\");
}
";

fn build(dir: &Path) -> (PathBuf, PathBuf) {
    let source = dir.join("prog.rs");
    std::fs::write(&source, PROGRAM).unwrap();
    let program = dir.join("prog");
    let status = std::process::Command::new("rustc")
        .args(["-g", "-o"])
        .arg(&program)
        .arg(&source)
        .status()
        .expect("run rustc");
    assert!(status.success());
    (source, program)
}

fn wait(session: &mut Session, what: &str, done: impl Fn(&Session) -> bool) {
    let start = Instant::now();
    while !done(session) {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{what}: {:?}; frames: {:?}; scopes: {:?}; output: {:?}",
            session.state(),
            session.frames(),
            session.scopes(),
            session.output()
        );
        session.poll();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The value of `name` in any scope of the selected frame.
fn value(session: &Session, name: &str) -> Option<String> {
    session
        .scopes()
        .iter()
        .flat_map(|s| &s.rows)
        .find(|r| r.name == name)
        .map(|r| r.value.clone())
}

#[test]
#[ignore = "needs gdb 14+ and rustc"]
fn gdb_stops_at_a_breakpoint_shows_arguments_steps_and_runs_to_the_end() {
    let dir = std::env::temp_dir().join(format!("robotou-dap-gdb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (source, program) = build(&dir);

    let argv: Vec<String> = ["gdb", "-q", "-i", "dap"].map(String::from).to_vec();
    let client = DapClient::spawn(&argv, &dir, None).expect("start gdb");
    let mut breakpoints = BTreeMap::new();
    breakpoints.insert(source.clone(), vec![2]);
    let mut s = Session::start(client, json!({"program": program, "cwd": dir}), breakpoints);

    wait(&mut s, "never stopped in add", |s| {
        s.current_location().is_some_and(|(_, line)| line == 2) && value(s, "b").is_some()
    });
    assert_eq!(s.current_location().unwrap().0, source.as_path());
    assert!(s.frames()[0].name.contains("add"), "{:?}", s.frames());
    assert!(s.frames().iter().any(|f| f.name.contains("main")));
    assert_eq!(value(&s, "a").as_deref(), Some("2"));
    assert_eq!(value(&s, "b").as_deref(), Some("3"));
    assert!(s.breakpoints()[&source][0].verified);

    // Over the addition: still in `add`, further down (which line rustc gives the tail
    // expression varies, so only "forward" is checked).
    s.step_over();
    wait(&mut s, "never stepped on", |s| {
        s.current_location().is_some_and(|(_, line)| line > 2) && !s.scopes().is_empty()
    });
    assert!(s.frames()[0].name.contains("add"), "{:?}", s.frames());

    // The caller's frame.
    s.select_frame(1);
    wait(&mut s, "main's variables never came", |s| {
        value(s, "x").is_some()
    });
    assert_eq!(value(&s, "x").as_deref(), Some("2"));

    s.resume();
    wait(&mut s, "never ended", Session::ended);
    assert_eq!(
        s.state(),
        &SessionState::Ended("the program exited with code 0".into())
    );
    assert!(
        s.output().iter().any(|l| l.contains("sum is 5")),
        "{:?}",
        s.output()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
