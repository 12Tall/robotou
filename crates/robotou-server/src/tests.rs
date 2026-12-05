//! A real server on a temporary place, with real shells: sessions outlive their clients, show
//! their screen again on reattach, and end with their program.

use std::sync::mpsc::channel;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::client::{Attached, Client, Incoming};
use crate::daemon::{serve, ServeError};
use crate::place::Place;
use crate::proto::{read_frame, write_frame, Frame, Hello, Kind, Welcome, VERSION};

struct TestServer {
    place: Place,
    thread: Option<JoinHandle<Result<(), ServeError>>>,
    _dir: tempfile::TempDir,
}

impl TestServer {
    fn start() -> TestServer {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        let (ready_tx, ready_rx) = channel();
        let thread = {
            let place = place.clone();
            std::thread::spawn(move || {
                serve(&place, Duration::from_secs(600), move || {
                    let _ = ready_tx.send(());
                })
            })
        };
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the server started");
        TestServer {
            place,
            thread: Some(thread),
            _dir: dir,
        }
    }

    fn client(&self) -> Client {
        Client::connect(&self.place).unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Ok(mut client) = Client::connect(&self.place) {
            let _ = client.stop();
        }
        // A server that cannot be stopped is left behind rather than hanging the test run.
        if let Some(thread) = self.thread.take() {
            let start = Instant::now();
            while !thread.is_finished() && start.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

/// A shell and a line that makes it print `42` without `42` in the line itself.
fn shell_and_sum() -> (&'static str, &'static [u8]) {
    if cfg!(windows) {
        ("cmd.exe", b"set /a 40+2\r")
    } else {
        ("/bin/sh", b"echo $((40+2))\r")
    }
}

fn attach(server: &TestServer, name: &str) -> Attached {
    let cwd = std::env::temp_dir();
    server
        .client()
        .attach(name, &cwd.to_string_lossy(), shell_and_sum().0, 24, 80)
        .unwrap()
}

/// Reads output until it holds `needle`; the end, if the session ended first. The reading
/// thread lets go of the connection once it has its answer.
fn read_until(attached: &Attached, needle: &str) -> Result<String, Incoming> {
    let (tx, rx) = channel();
    let reader = attached.clone();
    let wanted = needle.to_string();
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        let result = loop {
            match reader.next() {
                Ok(Some(Incoming::Output(bytes))) => {
                    seen.extend_from_slice(&bytes);
                    let text = String::from_utf8_lossy(&seen).into_owned();
                    if text.contains(&wanted) {
                        break Ok(text);
                    }
                }
                Ok(Some(end @ Incoming::Exited(_))) => break Err(end),
                Ok(None) | Err(_) => break Err(Incoming::Output(seen)),
            }
        };
        let _ = tx.send(result);
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Err(Incoming::Output(seen))) => panic!(
            "the connection ended before {needle:?}; saw {:?}",
            String::from_utf8_lossy(&seen)
        ),
        Ok(result) => result,
        Err(_) => panic!("no {needle:?} in time"),
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_session_outlives_its_client_and_shows_its_screen_again() {
    let server = TestServer::start();
    let first = attach(&server, "s1");
    first.input(shell_and_sum().1).unwrap();
    read_until(&first, "42").unwrap();
    drop(first);
    wait_for("the client never let go", || {
        server.client().list().unwrap()[0].clients == 0
    });
    let list = server.client().list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "s1");

    // The next client sees what was on the screen.
    let again = attach(&server, "s1");
    let screen = read_until(&again, "42").unwrap();
    assert!(screen.contains("42"), "{screen:?}");
    assert_eq!(server.client().list().unwrap()[0].clients, 1);
}

#[test]
fn a_session_ends_with_its_program_and_says_how() {
    let server = TestServer::start();
    let attached = attach(&server, "s2");
    attached.input(b"exit 3\r").unwrap();
    assert_eq!(
        read_until(&attached, "never printed"),
        Err(Incoming::Exited(3))
    );
    wait_for("the ended session is still listed", || {
        server.client().list().unwrap().is_empty()
    });
}

#[test]
fn kill_ends_a_session_and_its_clients_hear_of_it() {
    let server = TestServer::start();
    let attached = attach(&server, "s3");
    server.client().kill("s3").unwrap();
    assert!(matches!(
        read_until(&attached, "never printed"),
        Err(Incoming::Exited(_))
    ));
    assert!(server.client().kill("s3").is_err(), "gone");
}

#[test]
fn clients_without_the_token_or_of_another_version_are_refused() {
    let server = TestServer::start();
    let hello = |version: u32, token: &str| -> Welcome {
        let stream = server.place.connect().unwrap();
        write_frame(
            &mut &stream,
            &Frame::json(
                Kind::Hello,
                &Hello {
                    version,
                    token: token.into(),
                },
            ),
        )
        .unwrap();
        read_frame(&mut &stream).unwrap().unwrap().parse().unwrap()
    };
    let token = server.place.read_token().unwrap();
    assert_eq!(hello(VERSION, &token).error, None);
    assert!(hello(VERSION, "0000").error.unwrap().contains("token"));
    assert!(hello(VERSION + 1, &token)
        .error
        .unwrap()
        .contains("version"));
}

/// Ends the test run, naming the step, when a test is stuck: a hang on one OS shows up as a
/// failure that says where instead of a job that times out.
struct Watchdog {
    step: std::sync::Arc<std::sync::Mutex<&'static str>>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Watchdog {
    fn start(test: &'static str, limit: Duration) -> Watchdog {
        let step = std::sync::Arc::new(std::sync::Mutex::new("start"));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let step = std::sync::Arc::clone(&step);
            let done = std::sync::Arc::clone(&done);
            std::thread::spawn(move || {
                let start = Instant::now();
                while start.elapsed() < limit {
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let step = *step.lock().unwrap_or_else(|e| e.into_inner());
                // Past the test harness's capture of `eprintln!`, which would swallow it.
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "{test}: stuck at '{step}' after {limit:?}"
                );
                std::process::exit(101);
            });
        }
        Watchdog { step, done }
    }

    fn step(&self, step: &'static str) {
        *self.step.lock().unwrap_or_else(|e| e.into_inner()) = step;
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[test]
fn one_server_per_place_and_stop_ends_it() {
    let watchdog = Watchdog::start(
        "one_server_per_place_and_stop_ends_it",
        Duration::from_secs(60),
    );
    let mut server = TestServer::start();
    watchdog.step("a second server");
    assert!(matches!(
        serve(&server.place, Duration::from_secs(1), || {}),
        Err(ServeError::AlreadyRunning)
    ));
    watchdog.step("attach");
    let session = attach(&server, "s4");
    watchdog.step("stop");
    server.client().stop().unwrap();
    watchdog.step("wait for the server");
    let thread = server.thread.take().unwrap();
    let start = Instant::now();
    while !thread.is_finished() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the server never stopped"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(thread.join().unwrap().is_ok());
    watchdog.step("the attached client hears the end");
    while let Ok(Some(_)) = session.next() {}
    watchdog.step("open the pipe of a stopped server");
    match server.place.connect() {
        Err(_) => {}
        Ok(_) => {
            watchdog.step("the pipe of a stopped server opened");
            panic!("the pipe of a stopped server opened");
        }
    }
    watchdog.step("connect to a stopped server");
    if Client::connect(&server.place).is_ok() {
        watchdog.step("a stopped server answered");
        panic!("a stopped server answered");
    }
    watchdog.step("drop the attached client");
    drop(session);
    watchdog.step("drop the test server");
    drop(server);
}

#[test]
fn an_idle_server_goes_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let start = Instant::now();
    serve(&place, Duration::from_millis(300), || {}).unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
}
