//! A real server on a temporary place, with real shells: sessions outlive their clients, show
//! their screen again on reattach, and end with their program.

use std::sync::mpsc::channel;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::client::{other_version, Attached, Client, Incoming};
use crate::daemon::{serve, ServeError};
use crate::place::Place;
use crate::proto::{read_frame, write_frame, Frame, Hello, Kind, Welcome, VERSION};

#[cfg(unix)]
fn wait_for_shell_exit(
    deadline: Instant,
    mut next: impl FnMut(Duration) -> std::io::Result<Option<Incoming>>,
) -> std::io::Result<u32> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "shell did not report its exit before the deadline",
            ));
        }
        match next(remaining.min(Duration::from_millis(100))) {
            Ok(Some(Incoming::Exited(code))) => return Ok(code),
            Ok(Some(Incoming::Output(_))) => {}
            Ok(Some(Incoming::Detached)) | Ok(None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "attachment closed without a shell exit event",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
struct ShellHomes {
    home: Option<tempfile::TempDir>,
    robotou_home: Option<tempfile::TempDir>,
    exit_confirmed: bool,
}

#[cfg(unix)]
impl ShellHomes {
    fn new() -> Self {
        Self {
            home: Some(tempfile::tempdir().unwrap()),
            robotou_home: Some(tempfile::tempdir().unwrap()),
            exit_confirmed: false,
        }
    }

    fn home(&self) -> &std::path::Path {
        self.home.as_ref().unwrap().path()
    }

    fn robotou_home(&self) -> &std::path::Path {
        self.robotou_home.as_ref().unwrap().path()
    }

    fn confirm_exit(
        &mut self,
        deadline: Instant,
        next: impl FnMut(Duration) -> std::io::Result<Option<Incoming>>,
    ) -> std::io::Result<u32> {
        let code = wait_for_shell_exit(deadline, next)?;
        self.exit_confirmed = true;
        Ok(code)
    }
}

#[cfg(unix)]
impl Drop for ShellHomes {
    fn drop(&mut self) {
        if !self.exit_confirmed {
            if let Some(home) = self.home.take() {
                let _ = home.keep();
            }
            if let Some(home) = self.robotou_home.take() {
                let _ = home.keep();
            }
        }
    }
}

#[cfg(unix)]
fn run_with_test_deadline<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(timeout).ok()
}

#[cfg(unix)]
fn bash_available() -> bool {
    use std::process::{Command, Stdio};

    let mut child = match Command::new("bash")
        .arg("--version")
        .env_clear()
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let kill_deadline = Instant::now() + Duration::from_secs(1);
                while Instant::now() < kill_deadline {
                    if !matches!(child.try_wait(), Ok(None)) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                return false;
            }
        }
    }
}

#[cfg(unix)]
struct AttachDeadlineHooks {
    /// The worker holds its finished result until the caller's deadline has passed. A one-way
    /// channel, not a barrier: the timed caller signals and never waits for the worker.
    release_after_timeout: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::SyncSender<()>,
    /// Whether the queued offer held an attachment that created its session.
    offered: std::sync::mpsc::SyncSender<bool>,
    offered_rx: std::sync::mpsc::Receiver<bool>,
    retired: std::sync::mpsc::SyncSender<()>,
}

#[cfg(unix)]
fn retire_unaccepted_attachment(result: std::io::Result<Attached>, place: &Place, name: &str) {
    if let Ok(attached) = result {
        let created = attached.created();
        attached.detach();
        if created {
            let place = place.clone();
            let name = name.to_string();
            let _ = run_with_test_deadline(Duration::from_secs(5), move || {
                Client::connect(&place).and_then(|client| client.kill(&name))
            });
        }
        drop(attached);
    }
}

#[cfg(unix)]
fn attach_with_test_deadline_inner(
    server: &TestServer,
    name: &str,
    cwd: &str,
    shell: &str,
    options: crate::client::AttachOptions,
    deadline: Duration,
    hooks: Option<AttachDeadlineHooks>,
) -> Result<Attached, String> {
    struct Offer {
        result: std::sync::Arc<std::sync::Mutex<Option<std::io::Result<Attached>>>>,
        accepted: std::sync::mpsc::Sender<()>,
    }

    let place = server.place.clone();
    let name = name.to_string();
    let worker_name = name.clone();
    let cwd = cwd.to_string();
    let shell = shell.to_string();
    let (release_after_timeout, offered, retired, caller_hooks) = match hooks {
        Some(hooks) => (
            Some(hooks.release_after_timeout),
            Some(hooks.offered),
            Some(hooks.retired),
            Some((hooks.release, hooks.offered_rx)),
        ),
        None => (None, None, None, None),
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = Client::connect(&place).and_then(|client| {
            client.attach_with_options(&worker_name, &cwd, &shell, 24, 80, options)
        });
        let created = matches!(&result, Ok(attached) if attached.created());
        if let Some(release) = release_after_timeout {
            let _ = release.recv_timeout(Duration::from_secs(10));
        }
        let result = std::sync::Arc::new(std::sync::Mutex::new(Some(result)));
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let sent = tx.send(Offer {
            result: std::sync::Arc::clone(&result),
            accepted: accepted_tx,
        });
        if sent.is_ok() {
            if let Some(offered) = offered {
                let _ = offered.send(created);
            }
            if accepted_rx.recv_timeout(Duration::from_secs(10)).is_ok() {
                return;
            }
        }
        if let Some(result) = result.lock().unwrap().take() {
            retire_unaccepted_attachment(result, &place, &worker_name);
        }
        if let Some(retired) = retired {
            let _ = retired.send(());
        }
    });

    match rx.recv_timeout(deadline) {
        Ok(offer) => {
            offer
                .accepted
                .send(())
                .map_err(|_| "Attach offer worker ended before acceptance".to_string())?;
            offer
                .result
                .lock()
                .unwrap()
                .take()
                .expect("accepted Attach offer retained its result")
                .map_err(|error| format!("kept Attach setup failed: {error}"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if let Some((release, offered_rx)) = caller_hooks {
                // Capacity one and a single send: this never blocks the timed caller.
                let _ = release.try_send(());
                let created = offered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("late Attach offer was queued while its receiver remained alive");
                assert!(
                    created,
                    "the late Attach created the session it must retire"
                );
            }
            Err("kept connection/Attach setup exceeded its deadline".to_string())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("kept connection/Attach setup worker disconnected".to_string())
        }
    }
}

#[cfg(unix)]
fn attach_with_test_deadline(
    server: &TestServer,
    name: &str,
    cwd: &str,
    shell: &str,
    options: crate::client::AttachOptions,
) -> Attached {
    attach_with_test_deadline_inner(
        server,
        name,
        cwd,
        shell,
        options,
        Duration::from_secs(10),
        None,
    )
    .expect("kept connection/Attach setup")
}

#[cfg(unix)]
fn isolated_bash_environment(
    home: &std::path::Path,
    robotou_home: &std::path::Path,
) -> crate::proto::Environment {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::set_permissions(robotou_home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let inputrc = home.join("inputrc");
    std::fs::write(&inputrc, b"").unwrap();
    let mut values = std::collections::BTreeMap::new();
    values.insert("HOME".into(), home.to_string_lossy().into_owned());
    values.insert(
        robotou_core::config::HOME_ENV.into(),
        robotou_home.to_string_lossy().into_owned(),
    );
    values.insert("INPUTRC".into(), inputrc.to_string_lossy().into_owned());
    values.insert(
        "HISTFILE".into(),
        home.join("history").to_string_lossy().into_owned(),
    );
    values.insert("LC_ALL".into(), "C.UTF-8".into());
    values.insert("LANG".into(), "C.UTF-8".into());
    values.insert("PATH".into(), std::env::var("PATH").unwrap_or_default());
    crate::proto::Environment(values)
}

struct TestServer {
    place: Place,
    thread: Option<JoinHandle<Result<(), ServeError>>>,
    dir: Option<tempfile::TempDir>,
}

impl TestServer {
    fn start() -> TestServer {
        Self::start_with_kept_idle(crate::daemon::KEPT_PROCESS_IDLE)
    }

    fn start_with_kept_idle(kept_idle: Duration) -> TestServer {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        let (ready_tx, ready_rx) = channel();
        let thread = {
            let place = place.clone();
            std::thread::spawn(move || {
                crate::daemon::serve_with_kept_idle(
                    &place,
                    Duration::from_secs(600),
                    kept_idle,
                    move || {
                        let _ = ready_tx.send(());
                    },
                )
            })
        };
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the server started");
        TestServer {
            place,
            thread: Some(thread),
            dir: Some(dir),
        }
    }

    fn client(&self) -> Client {
        Client::connect(&self.place).unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let place = self.place.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let stop_worker = std::thread::Builder::new()
            .name("robotou-test-server-stop".into())
            .spawn(move || {
                let result = Client::connect(&place).and_then(|client| client.stop());
                let _ = tx.send(result);
            });
        let stop_completed = match stop_worker {
            Ok(worker) => {
                let received = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_ok();
                while received && !worker.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if worker.is_finished() {
                    let _ = worker.join();
                    received
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        let server_completed = if let Some(thread) = self.thread.take() {
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if thread.is_finished() {
                let _ = thread.join();
                true
            } else {
                false
            }
        } else {
            true
        };
        if !(stop_completed && server_completed) {
            if let Some(dir) = self.dir.take() {
                let _ = dir.keep();
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn test_deadline_retires_a_queued_unaccepted_attachment() {
    let server = TestServer::start();
    let (release, release_after_timeout) = std::sync::mpsc::sync_channel(1);
    let (offered_tx, offered_rx) = std::sync::mpsc::sync_channel(1);
    let (retired_tx, retired_rx) = std::sync::mpsc::sync_channel(1);
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let result = attach_with_test_deadline_inner(
        &server,
        "late-attachment",
        &cwd,
        "/bin/sh",
        crate::client::AttachOptions::default(),
        Duration::from_millis(20),
        Some(AttachDeadlineHooks {
            release_after_timeout,
            release,
            offered: offered_tx,
            offered_rx,
            retired: retired_tx,
        }),
    );
    let error = match result {
        Ok(_) => panic!("the blocked Attach offer unexpectedly met its deadline"),
        Err(error) => error,
    };
    assert!(error.contains("Attach setup exceeded its deadline"));
    retired_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the timed-out worker retired its queued attachment");
    let gone_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < gone_deadline
        && server
            .client()
            .list()
            .unwrap()
            .iter()
            .any(|session| session.name == "late-attachment")
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!server
        .client()
        .list()
        .unwrap()
        .iter()
        .any(|session| session.name == "late-attachment"));

    let replacement = attach_with_test_deadline(
        &server,
        "late-attachment",
        &cwd,
        "/bin/sh",
        crate::client::AttachOptions::default(),
    );
    assert!(replacement.created());
    replacement.detach();
    server.client().kill("late-attachment").unwrap();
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
                Ok(Some(end)) => break Err(end),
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

#[cfg(unix)]
#[test]
fn closing_a_probe_watch_detaches_it_without_ending_the_kept_shell() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let attached = attach_with_test_deadline(
        &server,
        "watch-detach",
        &cwd,
        "/bin/sh",
        crate::client::AttachOptions {
            integration: true,
            attachment: Some(77),
            ..crate::client::AttachOptions::default()
        },
    );
    let client = server.client();
    let (watch, _, _) = client.probe_watch("watch-detach", 77).unwrap();
    watch.close().unwrap();
    let (closed, done) = channel();
    std::thread::spawn(move || {
        let _ = closed.send(watch.recv());
    });
    assert!(matches!(
        done.recv_timeout(Duration::from_secs(2)).unwrap(),
        Ok(Some(crate::client::ChannelEvent::Closed(_))) | Ok(None)
    ));

    attached.input(b"echo $((40+2))\r").unwrap();
    assert!(read_until(&attached, "42").unwrap().contains("42"));
    assert!(server
        .client()
        .list()
        .unwrap()
        .iter()
        .any(|session| session.name == "watch-detach"));
    server.client().kill("watch-detach").unwrap();
}

#[cfg(unix)]
#[test]
fn pending_probe_connection_can_cancel_while_pty_writer_is_blocked() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let attached = attach_with_test_deadline(
        &server,
        "blocked-probe-cancel",
        &cwd,
        "/bin/sh",
        crate::client::AttachOptions {
            integration: true,
            attachment: Some(78),
            ..crate::client::AttachOptions::default()
        },
    );
    // Raw mode, so the line discipline stops taking input once its buffer is full; in
    // canonical mode it keeps discarding typed bytes and the write would slowly drain.
    let command: &[u8] = b"stty raw -echo; echo RE''ADY; sleep 30\r";
    attached.input(command).unwrap();
    read_until(&attached, "READY").expect("the shell switched to raw mode");
    let blocked = vec![b'x'; crate::proto::WINDOW as usize];
    attached.input(&blocked).unwrap();

    // The probe travels on its own connection, so on a busy machine it can reach the daemon
    // before the attachment's large write has been queued. The daemon then rightly defers it
    // at once. Ask again on a fresh connection until one is held behind the blocked write.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(
            Instant::now() < deadline,
            "no probe was ever held behind the blocked write"
        );
        let client = server.client();
        let (watch, sequence, count) = client.probe_watch("blocked-probe-cancel", 78).unwrap();
        let request_client = client.clone();
        let (finished, result) = channel();
        std::thread::spawn(move || {
            let verdict = request_client.probe(
                "blocked-probe-cancel",
                78,
                command.len() as u64 + crate::proto::WINDOW,
                sequence,
                count,
                b"probe",
            );
            let _ = finished.send(verdict);
        });
        match result.recv_timeout(Duration::from_millis(300)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Ok(crate::proto::ProbeVerdict::Deferred)) => continue,
            other => panic!("the probe was answered instead of waiting: {other:?}"),
        }

        client.shutdown();
        match result.recv_timeout(Duration::from_secs(2)).unwrap() {
            Err(_) => {}
            // Answered just before the shutdown: this attempt raced the write too.
            Ok(crate::proto::ProbeVerdict::Deferred) => continue,
            other => panic!("cancelling the connection did not end the probe: {other:?}"),
        }
        assert!(matches!(watch.recv(), Ok(None) | Err(_)));
        break;
    }

    let survivor = server.client();
    assert!(survivor
        .list()
        .unwrap()
        .iter()
        .any(|session| session.name == "blocked-probe-cancel"));
    survivor.kill("blocked-probe-cancel").unwrap();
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
fn interrupt_types_ctrl_c_into_a_session() {
    let server = TestServer::start();
    let attached = attach(&server, "si");
    let (_, sum) = shell_and_sum();
    let long: &[u8] = if cfg!(windows) {
        b"ping -n 60 127.0.0.1\r"
    } else {
        b"sleep 60\r"
    };
    attached.input(long).unwrap();
    read_until(&attached, if cfg!(windows) { "ping" } else { "sleep" }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    server.client().interrupt("si").unwrap();
    // The shell is back: what is typed now runs (well before the long one would have ended).
    attached.input(sum).unwrap();
    read_until(&attached, "42").unwrap();
    assert!(server.client().interrupt("nothing").is_err());
}

#[test]
fn detach_takes_a_session_from_the_other_clients_who_are_told() {
    let server = TestServer::start();
    let mine = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let (shell, sum) = shell_and_sum();
    let here = mine.attach("sd", &cwd, shell, 24, 80).unwrap();
    let there = attach(&server, "sd");
    let also_there = attach(&server, "sd");
    assert_eq!(mine.detach_others("sd").unwrap(), 2);
    for other in [&there, &also_there] {
        assert!(matches!(
            read_until(other, "never printed"),
            Err(Incoming::Detached)
        ));
    }
    // Still shown here, and still running.
    here.input(sum).unwrap();
    read_until(&here, "42").unwrap();
    let listed = server.client().list().unwrap();
    assert_eq!(listed.iter().find(|s| s.name == "sd").unwrap().clients, 1);
}

/// A request the server does not know (a newer robotou's) is answered with an error, and the
/// connection goes on.
#[test]
fn an_unknown_request_is_refused_and_the_connection_goes_on() {
    let server = TestServer::start();
    let stream = server.place.connect().unwrap();
    let token = server.place.read_token().unwrap();
    write_frame(
        &mut &stream,
        &Frame::json(
            Kind::Hello,
            &Hello {
                version: VERSION,
                token,
                parts: false,
            },
        ),
    )
    .unwrap();
    let welcome: Welcome = read_frame(&mut &stream).unwrap().unwrap().parse().unwrap();
    assert_eq!(welcome.error, None);
    let ask = |body: serde_json::Value| -> serde_json::Value {
        write_frame(&mut &stream, &Frame::json(Kind::Request, &body)).unwrap();
        read_frame(&mut &stream).unwrap().unwrap().parse().unwrap()
    };
    let refused = ask(serde_json::json!({"id": 4, "op": "from_the_future", "x": 1}));
    assert_eq!(refused["id"], 4);
    assert_eq!(refused["error"]["code"], "unsupported", "{refused}");
    let listed = ask(serde_json::json!({"id": 5, "op": "list"}));
    assert_eq!(listed["id"], 5);
    assert!(listed["ok"].is_array(), "{listed}");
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
                    parts: false,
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

/// A process that is just being started has this one's open files until it runs its program.
#[cfg(unix)]
#[test]
fn a_free_place_stays_free_while_other_processes_start() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    place.create_dir().unwrap();
    std::fs::write(place.lock_path(), "").unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    let taken = std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::process::Command::new("true").status();
                }
            });
        }
        let since = Instant::now();
        let mut taken = 0;
        while since.elapsed() < Duration::from_millis(500) {
            taken += usize::from(crate::daemon::holds(&place));
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        taken
    });
    assert_eq!(taken, 0, "the place was taken by nobody");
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
fn upgrade_reuses_a_busy_daemon_and_releases_it_after_the_last_session() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let (tx, rx) = channel();
    let thread = {
        let p = place.clone();
        std::thread::spawn(move || serve(&p, Duration::from_millis(350), || tx.send(()).unwrap()))
    };
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let client = Client::connect(&place).unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let terminal = client
        .attach("existing", &cwd, shell_and_sum().0, 24, 80)
        .unwrap();
    for _ in 0..5 {
        assert_eq!(crate::stdio::workspace_place(&place).unwrap(), place);
    }
    drop(terminal);
    drop(client);
    std::thread::sleep(Duration::from_millis(850));
    assert!(crate::daemon::holds(&place));
    assert!(place.running_beside().is_empty());
    let reconnected = Client::connect(&place).unwrap();
    assert_eq!(reconnected.list().unwrap()[0].name, "existing");
    let terminal = reconnected
        .attach("existing", &cwd, shell_and_sum().0, 24, 80)
        .unwrap();
    terminal.input(shell_and_sum().1).unwrap();
    read_until(&terminal, "42").unwrap();
    reconnected.kill("existing").unwrap();
    drop(terminal);
    drop(reconnected);
    wait_for("idle daemon kept running after upgrade", || {
        thread.is_finished()
    });
    thread.join().unwrap().unwrap();
    assert!(!crate::daemon::holds(&place));
    assert!(!place.token_path().exists());
    #[cfg(unix)]
    assert!(!place.socket_path().exists());
}

#[test]
fn upgrade_uses_one_sibling_for_an_incompatible_server_without_stopping_it() {
    let dir = tempfile::tempdir().unwrap();
    let main = Place::at(dir.path().join("run"));
    let old = old_server(&main, 2);
    let beside = crate::stdio::workspace_place(&main).unwrap();
    assert_eq!(beside, main.protocol_sibling());
    let (tx, rx) = channel();
    let sibling = {
        let p = beside.clone();
        std::thread::spawn(move || serve(&p, Duration::from_secs(10), || tx.send(()).unwrap()))
    };
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(crate::stdio::workspace_place(&main).unwrap(), beside);
    assert_eq!(crate::legacy::sessions(&main).unwrap(), 2);
    assert!(Client::connect(&beside).unwrap().list().unwrap().is_empty());
    crate::legacy::stop(&main).unwrap();
    old.join().unwrap();
    assert_eq!(crate::stdio::workspace_place(&main).unwrap(), beside);
    Client::connect(&beside).unwrap().stop().unwrap();
    sibling.join().unwrap().unwrap();
    assert_eq!(crate::stdio::workspace_place(&main).unwrap(), main);
}

#[test]
fn an_idle_server_goes_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let start = Instant::now();
    serve(&place, Duration::from_millis(300), || {}).unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn one_connection_shows_several_sessions() {
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let (shell, _) = shell_and_sum();
    let a = client.attach("m1", &cwd, shell, 24, 80).unwrap();
    let b = client.attach("m2", &cwd, shell, 24, 80).unwrap();
    let (line_a, line_b): (&[u8], &[u8]) = if cfg!(windows) {
        (b"set /a 600+11\r", b"set /a 700+22\r")
    } else {
        (b"echo $((600+11))\r", b"echo $((700+22))\r")
    };
    a.input(line_a).unwrap();
    b.input(line_b).unwrap();
    let seen_b = read_until(&b, "722").unwrap();
    let seen_a = read_until(&a, "611").unwrap();
    assert!(
        !seen_a.contains("722") && !seen_b.contains("611"),
        "each sees its own"
    );
    assert_eq!(client.list().unwrap().len(), 2);
    // Every session shows one client: the one connection.
    assert!(client.list().unwrap().iter().all(|s| s.clients == 1));
}

/// A session that prints far more than its window, unread, does not hold up another session on
/// the same connection.
#[cfg(unix)]
#[test]
fn a_busy_unread_channel_does_not_hold_up_another() {
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let busy = client.attach("busy", &cwd, "/bin/sh", 24, 80).unwrap();
    busy.input(b"head -c 20000000 /dev/zero | od -v\r").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let quiet = client.attach("quiet", &cwd, "/bin/sh", 24, 80).unwrap();
    quiet.input(b"echo $((800+33))\r").unwrap();
    read_until(&quiet, "833").unwrap();
    drop(busy);
}

#[test]
fn a_client_over_the_stdio_relay_gets_the_host_and_its_sessions() {
    let server = TestServer::start();
    let (relay_in, to_relay) = std::io::pipe().unwrap();
    let (from_relay, relay_out) = std::io::pipe().unwrap();
    let relay = {
        let place = server.place.clone();
        std::thread::spawn(move || {
            crate::stdio::relay(
                &place,
                std::path::Path::new("not-started"),
                relay_in,
                relay_out,
            )
        })
    };
    let client = Client::over(from_relay, to_relay).unwrap();
    let info = client
        .welcome()
        .info
        .clone()
        .expect("host info in the welcome");
    assert_eq!(info.os, std::env::consts::OS);
    // The same host, asked again; its clock may have moved on a second.
    let again = client.info().unwrap();
    assert!(again.now.abs_diff(info.now) <= 5, "{again:?} {info:?}");
    assert_eq!(
        crate::proto::HostInfo { now: 0, ..again },
        crate::proto::HostInfo { now: 0, ..info }
    );
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let attached = client
        .attach("over-stdio", &cwd, shell_and_sum().0, 24, 80)
        .unwrap();
    attached.input(shell_and_sum().1).unwrap();
    read_until(&attached, "42").unwrap();
    drop(attached);
    drop(client);
    wait_for("the relay did not end with its client", || {
        relay.is_finished()
    });
    assert!(relay.join().unwrap().is_ok());
    // The session stays, as with a local client.
    assert_eq!(server.client().list().unwrap()[0].name, "over-stdio");
}

/// A `server stdio` relay to `server` on a thread, greeted: its input, its output and the thread.
fn greeted_relay(
    server: &TestServer,
) -> (
    std::io::PipeWriter,
    std::io::PipeReader,
    JoinHandle<std::io::Result<()>>,
) {
    let (relay_in, mut to_relay) = std::io::pipe().unwrap();
    let (mut from_relay, relay_out) = std::io::pipe().unwrap();
    let place = server.place.clone();
    let relay = std::thread::spawn(move || {
        let exe = std::path::Path::new("not-started");
        crate::stdio::relay(&place, exe, relay_in, relay_out)
    });
    let hello = Hello {
        version: VERSION,
        token: String::new(),
        parts: true,
    };
    write_frame(&mut to_relay, &Frame::json(Kind::Hello, &hello)).unwrap();
    let welcome = read_frame(&mut from_relay).unwrap().unwrap();
    assert_eq!(welcome.kind, Kind::Welcome);
    (to_relay, from_relay, relay)
}

fn relay_ended(relay: JoinHandle<std::io::Result<()>>, server: TestServer) {
    let start = Instant::now();
    while !relay.is_finished() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let ended = relay.is_finished();
    drop(server);
    let _ = relay.join().unwrap();
    assert!(ended, "the relay kept the connection after its input ended");
}

#[test]
fn an_abrupt_input_end_closes_both_sides_of_the_stdio_relay() {
    let server = TestServer::start();
    let (mut to_relay, mut from_relay, relay) = greeted_relay(&server);
    let info = crate::proto::Request {
        id: 7,
        op: crate::proto::Op::Info,
    };
    write_frame(&mut to_relay, &Frame::json(Kind::Request, &info)).unwrap();
    drop(to_relay);
    let reply = read_frame(&mut from_relay).unwrap().unwrap();
    assert_eq!(reply.kind, Kind::Reply, "the last input reached the server");
    assert_eq!(reply.parse::<crate::proto::Reply>().unwrap().id, 7);
    relay_ended(relay, server);
}

#[test]
fn a_frame_cut_in_the_stdio_relay_is_not_passed_on() {
    use std::io::{Read as _, Write as _};
    let server = TestServer::start();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = std::thread::spawn(move || {
        let mut got = Vec::new();
        // The end may come as a reset; what arrived before it counts.
        let _ = listener.accept().unwrap().0.read_to_end(&mut got);
        got
    });
    let (mut to_relay, mut from_relay, relay) = greeted_relay(&server);
    let connect = crate::proto::Request {
        id: 1,
        op: crate::proto::Op::Connect {
            host: "127.0.0.1".into(),
            port,
        },
    };
    write_frame(&mut to_relay, &Frame::json(Kind::Request, &connect)).unwrap();
    let reply = read_frame(&mut from_relay).unwrap().unwrap();
    let opened = reply.parse::<crate::proto::Reply>().unwrap().ok.unwrap();
    let channel = u32::try_from(opened["channel"].as_u64().unwrap()).unwrap();

    let mut cut = Vec::new();
    write_frame(&mut cut, &Frame::data(channel, &[b'x'; 200])).unwrap();
    to_relay.write_all(&cut[..cut.len() - 24]).unwrap();
    drop(to_relay);
    assert_eq!(target.join().unwrap(), b"");
    relay_ended(relay, server);
}

/// A version 1 server: just enough to answer the handshake, `list` and `stop`.
fn old_server(place: &Place, sessions: usize) -> JoinHandle<()> {
    use interprocess::local_socket::{prelude::*, ListenerOptions};
    use serde_json::{json, Value};
    place.create_dir().unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(place.lock_path())
        .unwrap();
    lock.try_lock().unwrap();
    let token = place.write_new_token().unwrap();
    let listener = ListenerOptions::new()
        .name(place.name().unwrap())
        .try_overwrite(true)
        .create_sync()
        .unwrap();
    let place = place.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let hello: Value = match read_frame(&mut &stream) {
                Ok(Some(frame)) => frame.parse().unwrap(),
                _ => continue,
            };
            let error = if hello["version"] != 1 {
                Some(format!(
                    "protocol version {} (this server speaks 1)",
                    hello["version"]
                ))
            } else if hello["token"] != token.as_str() {
                Some("wrong token".to_string())
            } else {
                None
            };
            let refused = error.is_some();
            let welcome = json!({ "version": 1, "server": "0.old", "error": error });
            write_frame(&mut &stream, &Frame::json(Kind::Welcome, &welcome)).unwrap();
            if refused {
                continue;
            }
            let mut stopped = false;
            while let Ok(Some(frame)) = read_frame(&mut &stream) {
                let request: Value = frame.parse().unwrap();
                let ok = match request["op"].as_str() {
                    Some("list") => json!(vec![json!({"name": "old"}); sessions]),
                    Some("stop") => {
                        stopped = true;
                        Value::Null
                    }
                    _ => Value::Null,
                };
                let reply = json!({ "id": request["id"], "ok": ok });
                write_frame(&mut &stream, &Frame::json(Kind::Reply, &reply)).unwrap();
                if stopped {
                    break;
                }
            }
            if stopped {
                break;
            }
        }
        // The socket file is Unix's; a pipe goes with its listener.
        #[cfg(unix)]
        let _ = std::fs::remove_file(place.socket_path());
        #[cfg(not(unix))]
        drop(place);
        drop(lock);
    })
}

#[test]
fn an_older_server_is_replaced_only_when_it_keeps_no_sessions() {
    // With sessions: left alone, and the error says how to end them.
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let old = old_server(&place, 2);
    let e = Client::connect(&place).err().expect("refused");
    assert_eq!(other_version(&e), Some(1));
    assert_eq!(crate::legacy::sessions(&place).unwrap(), 2);
    let e = crate::legacy::replace(&place).unwrap_err();
    assert!(e.to_string().contains("server stop"), "{e}");
    assert!(crate::daemon::holds(&place));
    // `server stop` ends it.
    crate::legacy::stop(&place).unwrap();
    old.join().unwrap();
    assert!(!crate::daemon::holds(&place));

    // Without sessions: stopped, and a new server takes the place.
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let old = old_server(&place, 0);
    crate::legacy::replace(&place).unwrap();
    old.join().unwrap();
    let new = {
        let place = place.clone();
        std::thread::spawn(move || serve(&place, Duration::from_millis(500), || {}))
    };
    wait_for("the new server never answered", || {
        Client::connect(&place).is_ok()
    });
    drop(new);
}

/// Keys piling up in a session whose program does not read them do not hold up another session
/// on the same connection.
#[cfg(unix)]
#[test]
fn keys_a_program_does_not_read_do_not_hold_up_another_session() {
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let stuffed = client.attach("stuffed", &cwd, "/bin/sh", 24, 80).unwrap();
    // Raw mode: the terminal driver holds input back instead of dropping it past its buffer.
    stuffed.input(b"stty raw -echo; sleep 30\r").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    {
        let stuffed = stuffed.clone();
        // Blocks once the session's input is full; ends with the connection.
        std::thread::spawn(move || {
            let _ = stuffed.input(&vec![b'x'; 1 << 20]);
        });
    }
    std::thread::sleep(Duration::from_millis(300));
    let since = Instant::now();
    let quiet = client.attach("quiet", &cwd, "/bin/sh", 24, 80).unwrap();
    quiet.input(b"echo $((900+44))\r").unwrap();
    read_until(&quiet, "944").unwrap();
    // Well before `sleep 30` ends and the stuffed session's shell reads its keys.
    assert!(
        since.elapsed() < Duration::from_secs(10),
        "held up for {:?}",
        since.elapsed()
    );
    client.kill("stuffed").unwrap();
}

#[test]
fn files_go_both_ways_through_the_server_with_their_checks() {
    use crate::proto::WriteBase;
    let server = TestServer::start();
    let client = server.client();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    std::fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
    std::fs::create_dir(dir.path().join("build")).unwrap();

    // Bigger than the window, so the upload and the download wait for credit on the way.
    let big: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
    let v1 = client
        .fs_write(&at("big.bin"), WriteBase::New, &big)
        .unwrap()
        .unwrap();
    assert_eq!(v1.size, big.len() as u64);
    let (back, mtime) = client.fs_read(&at("big.bin"), 2_000_000).unwrap();
    assert!(back == big && mtime == v1.mtime);
    assert_eq!(
        client.fs_read(&at("big.bin"), 1000).unwrap_err().kind(),
        std::io::ErrorKind::FileTooLarge
    );

    // A save over another version is a conflict and changes nothing.
    let conflict = client
        .fs_write(&at("big.bin"), WriteBase::New, b"other")
        .unwrap();
    assert!(conflict.is_err(), "{conflict:?}");
    let v2 = client
        .fs_write(&at("big.bin"), WriteBase::Version(v1), b"small")
        .unwrap()
        .unwrap();
    assert!(client
        .fs_write(&at("big.bin"), WriteBase::Version(v1), b"late")
        .unwrap()
        .is_err());
    assert_eq!(client.fs_read(&at("big.bin"), 100).unwrap().0, b"small");
    assert_eq!(
        client.fs_stat(&at("big.bin")).unwrap().unwrap().size,
        v2.size
    );
    assert_eq!(client.fs_stat(&at("nothing")).unwrap(), None);
    // An empty file is a file too.
    client
        .fs_write(&at("empty"), WriteBase::New, b"")
        .unwrap()
        .unwrap();

    // Listings by the workspace's rules; folders and renames never replace.
    let mut names: Vec<_> = client
        .fs_list(&root, "", false)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(names, [".gitignore", "big.bin", "empty"]);
    client.fs_mkdir(&at("src")).unwrap();
    assert_eq!(
        client.fs_mkdir(&at("src")).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    client.fs_rename(&at("empty"), &at("src/empty")).unwrap();
    assert_eq!(
        client
            .fs_rename(&at("big.bin"), &at("src"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    let mut files = client.fs_walk(&root, 100).unwrap();
    files.sort();
    let files: Vec<&str> = files.iter().map(|f| f.as_str()).collect();
    assert_eq!(files, [".gitignore", "big.bin", "src/empty"]);
    let found = client.fs_search(&root, "", "^small$", 10).unwrap();
    assert!(found.starts_with("big.bin:1:"), "{found}");
    client.fs_remove(&root, "src").unwrap();
    assert_eq!(client.fs_stat(&at("src/empty")).unwrap(), None);
    for (path, kind) in [
        ("src", std::io::ErrorKind::NotFound),
        ("", std::io::ErrorKind::PermissionDenied),
    ] {
        assert_eq!(client.fs_remove(&root, path).unwrap_err().kind(), kind);
    }
    // No temporary files were left beside the saved ones.
    let left = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".robotou-"))
        .count();
    assert_eq!(left, 0);
}

#[test]
fn scoped_host_files_are_confined_bounded_and_checked_over_the_wire() {
    use crate::proto::{Op, ScopedFileKind, ScopedIssueCode, ScopedListItem, WriteBase};

    let server = TestServer::start();
    let client = server.client();
    assert!(client.supports_scoped_files());
    let dir = tempfile::tempdir().unwrap();
    let root = dir
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::create_dir(dir.path().join("ignored")).unwrap();
    std::fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
    std::fs::write(dir.path().join(".hidden"), b"hidden").unwrap();
    std::fs::write(dir.path().join("ignored/kept"), b"ignored but transferred").unwrap();
    #[cfg(unix)]
    let _special = std::os::unix::net::UnixListener::bind(dir.path().join("special")).unwrap();
    let bytes: Vec<u8> = (0..700_000u32).map(|n| (n % 251) as u8).collect();
    std::fs::write(dir.path().join("nested/data.bin"), &bytes).unwrap();

    let listing = client.scoped_list(&root, "", 20).unwrap();
    assert!(listing.complete);
    assert!(listing.items.iter().any(|item| matches!(item,
        ScopedListItem::Entry { name, metadata } if name == ".hidden" && metadata.kind == ScopedFileKind::File)));
    assert!(listing.items.iter().any(|item| matches!(item,
        ScopedListItem::Entry { name, metadata } if name == "ignored" && metadata.kind == ScopedFileKind::Directory)));
    assert!(listing.items.iter().any(|item| matches!(item,
        ScopedListItem::Error { name: Some(name), code: ScopedIssueCode::Excluded, .. } if name == ".git")));
    #[cfg(unix)]
    assert!(listing.items.iter().any(|item| matches!(item,
        ScopedListItem::Entry { name, metadata } if name == "special" && metadata.kind == ScopedFileKind::Other)));
    assert!(client
        .scoped_list(&root, "empty", 1)
        .unwrap()
        .items
        .is_empty());
    let truncated = client.scoped_list(&root, "", 1).unwrap();
    assert!(!truncated.complete);
    assert!(truncated.items.iter().any(|item| matches!(
        item,
        ScopedListItem::Error {
            code: ScopedIssueCode::LimitExceeded,
            ..
        }
    )));

    let (back, version) = client
        .scoped_read(&root, "nested/data.bin", bytes.len() as u64)
        .unwrap();
    assert_eq!(back, bytes);
    assert_eq!(version.hash, crate::proto::fnv1a(&back));
    assert_eq!(
        client
            .scoped_read(&root, "nested/data.bin", 10)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::FileTooLarge
    );
    // A reader disappearing while the sender is held at its credit window releases the channel;
    // the same server remains usable and shuts down normally at the end of the test.
    let abandoned = server.client();
    let (unread, _) = abandoned
        .open(Op::ScopedRead {
            root: root.clone(),
            path: "nested/data.bin".into(),
            limit: bytes.len() as u64,
        })
        .unwrap();
    drop(unread);
    drop(abandoned);
    assert!(server
        .client()
        .scoped_stat(&root, "nested/data.bin")
        .unwrap()
        .is_some());
    assert_eq!(client.scoped_stat(&root, "missing").unwrap(), None);
    assert!(client.scoped_mkdir(&root, "made").unwrap().created);
    assert!(!client.scoped_mkdir(&root, "made").unwrap().created);
    std::fs::write(dir.path().join("not-dir"), b"x").unwrap();
    assert_eq!(
        client.scoped_mkdir(&root, "not-dir").unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );

    let v1 = client
        .scoped_write(&root, "new.bin", WriteBase::New, b"one")
        .unwrap()
        .unwrap();
    assert!(client
        .scoped_write(&root, "new.bin", WriteBase::New, b"other")
        .unwrap()
        .is_err());
    let v2 = client
        .scoped_write(&root, "new.bin", WriteBase::Version(v1), b"two")
        .unwrap()
        .unwrap();
    assert!(client
        .scoped_write(&root, "new.bin", WriteBase::Version(v1), b"late")
        .unwrap()
        .is_err());
    assert_eq!(client.scoped_read(&root, "new.bin", 10).unwrap().1, v2);
    assert_eq!(std::fs::read(dir.path().join("new.bin")).unwrap(), b"two");

    for unsafe_path in ["../escape", "/absolute", "a//b"] {
        assert_eq!(
            client.scoped_stat(&root, unsafe_path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert_eq!(
            client.scoped_stat(&root, "link").unwrap().unwrap().kind,
            ScopedFileKind::Link
        );
        assert_eq!(
            client.scoped_stat(&root, "special").unwrap().unwrap().kind,
            ScopedFileKind::Other
        );
        assert_eq!(
            client
                .scoped_read(&root, "link/secret", 100)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(client
            .scoped_write(&root, "link/new", WriteBase::New, b"bad")
            .is_err());
    }

    // Ending the connection before channel close drops staging and leaves the destination intact.
    let interrupted = server.client();
    let (channel, _) = interrupted
        .open(Op::ScopedWrite {
            root: root.clone(),
            path: "new.bin".into(),
            base: WriteBase::Any,
        })
        .unwrap();
    channel.send(b"partial").unwrap();
    drop(channel);
    drop(interrupted);
    wait_for("scoped upload staging was not cleaned", || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().contains(".robotou-"))
    });
    assert_eq!(std::fs::read(dir.path().join("new.bin")).unwrap(), b"two");
}

#[test]
fn a_watch_sends_what_changes_under_its_root_until_it_is_dropped() {
    use robotou_core::watch::Changed;
    let server = TestServer::start();
    let client = server.client();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let watch = client.fs_watch(&root.to_string_lossy()).unwrap();
    std::fs::write(root.join("src").join("new.rs"), "").unwrap();
    let start = std::time::Instant::now();
    loop {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "no batch"
        );
        match watch.next(std::time::Duration::from_millis(100)) {
            Ok(Some(Changed::Paths(paths))) if paths.contains(&"src/new.rs".to_string()) => break,
            Ok(Some(Changed::All)) => break,
            Ok(_) => {}
            Err(_) => panic!("the watch ended"),
        }
    }
    // Dropped: the server stops it and the connection carries on.
    drop(watch);
    std::fs::write(root.join("src").join("more.rs"), "").unwrap();
    assert!(client.fs_stat(&root.join("src").to_string_lossy()).is_ok());
    // A folder that is not there cannot be watched.
    assert!(client
        .fs_watch(&root.join("nowhere").to_string_lossy())
        .is_err());
}

#[test]
fn a_program_runs_with_its_input_output_errors_and_code() {
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let env = std::collections::BTreeMap::from([("ROBOTOU_X".to_string(), "seen".to_string())]);
    let (argv, input): (Vec<String>, &[u8]) = if cfg!(windows) {
        (
            [
                "cmd",
                "/c",
                "findstr x & echo %ROBOTOU_X% & echo oops 1>&2 & exit 3",
            ]
            .map(String::from)
            .to_vec(),
            b"axb\r\nnope\r\n",
        )
    } else {
        (
            ["sh", "-c", "grep x; echo $ROBOTOU_X; echo oops >&2; exit 3"]
                .map(String::from)
                .to_vec(),
            b"axb\nnope\n",
        )
    };
    let ran = client
        .run(&argv, &cwd, &env, input, Duration::from_secs(20))
        .unwrap();
    let out = String::from_utf8_lossy(&ran.stdout);
    assert_eq!(ran.code, Some(3), "{ran:?}");
    assert!(
        out.contains("axb") && !out.contains("nope") && out.contains("seen"),
        "{out:?}"
    );
    assert!(String::from_utf8_lossy(&ran.stderr).contains("oops"));

    // Output bigger than the window comes whole.
    let big: Vec<String> = if cfg!(windows) {
        ["cmd", "/c", "for /l %i in (1,1,40000) do @echo line-%i"]
            .map(String::from)
            .to_vec()
    } else {
        ["sh", "-c", "seq 1 200000"].map(String::from).to_vec()
    };
    let ran = client
        .run(
            &big,
            &cwd,
            &Default::default(),
            b"",
            Duration::from_secs(60),
        )
        .unwrap();
    let last = if cfg!(windows) {
        "line-40000"
    } else {
        "\n200000\n"
    };
    assert!(String::from_utf8_lossy(&ran.stdout).contains(last));

    // A program that does not end is stopped at the timeout, with what it started.
    let slow: Vec<String> = if cfg!(windows) {
        ["cmd", "/c", "ping -n 30 127.0.0.1"]
            .map(String::from)
            .to_vec()
    } else {
        ["sh", "-c", "sleep 30 & sleep 30"]
            .map(String::from)
            .to_vec()
    };
    let since = Instant::now();
    let e = client
        .run(
            &slow,
            &cwd,
            &Default::default(),
            b"",
            Duration::from_millis(500),
        )
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    assert!(since.elapsed() < Duration::from_secs(10));
    // A program that is not there is an error, not a hang.
    assert!(client
        .run(
            &["robotou-no-such-program".to_string()],
            &cwd,
            &Default::default(),
            b"",
            Duration::from_secs(5)
        )
        .is_err());
}

fn send_kept(process: &crate::KeptProcess, position: &mut u64, bytes: &[u8]) {
    for chunk in bytes.chunks(crate::proto::CHUNK - 8) {
        let wanted = process.channel.send_positioned(*position, chunk).unwrap();
        assert_eq!(
            process
                .channel
                .wait_credited(wanted, Duration::from_secs(20)),
            crate::window::Taken::Yes
        );
        *position += chunk.len() as u64;
    }
}

fn read_kept(
    channel: &crate::Channel,
    output: &mut Vec<u8>,
    wanted: usize,
) -> Option<crate::proto::Closed> {
    while output.len() < wanted {
        match channel.recv_timeout(Duration::from_secs(20)).unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => return Some(how),
            None => panic!("the kept process connection ended"),
        }
    }
    None
}

fn fixed_echo(lines: usize) -> Vec<String> {
    if cfg!(windows) {
        let script = format!(
            "for($n=0;$n -lt {lines};$n++){{$line=[Console]::In.ReadLine();\
             if($null -eq $line){{exit 2}};[Console]::Out.WriteLine($line);\
             [Console]::Out.Flush()}}"
        );
        ["powershell", "-NoProfile", "-Command", &script]
            .map(String::from)
            .to_vec()
    } else {
        let script = format!(
            "i=0; while [ \"$i\" -lt {lines} ]; do IFS= read -r line || exit 2; \
             printf '%s\\n' \"$line\"; i=$((i+1)); done"
        );
        ["sh", "-c", &script].map(String::from).to_vec()
    }
}

#[test]
fn a_kept_process_carries_exact_bytes_over_many_connection_cuts() {
    let server = TestServer::start();
    let line_count = 1800;
    let ending: &[u8] = if cfg!(windows) { b"\r\n" } else { b"\n" };
    let mut data = Vec::new();
    let mut line_ends = Vec::new();
    for line in 0..line_count {
        let prefix = format!("{line:08}:");
        data.extend_from_slice(prefix.as_bytes());
        let body = 900 + line * 37 % 200;
        data.extend((0..body).map(|n| b'a' + ((line + n) % 26) as u8));
        data.extend_from_slice(ending);
        line_ends.push(data.len());
    }
    let total = data.len();
    assert!(total > crate::kept_process::OUTPUT_LIMIT);
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let mut attached = server
        .client()
        .keep_spawn(&fixed_echo(line_count), &cwd, &Default::default())
        .unwrap();
    let id = attached.process.clone();
    let mut input = 0u64;
    let mut output = Vec::new();
    let mut seed = 0x6d2b_79f5u32;
    let mut line = 0usize;
    while input < total as u64 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let start = input as usize;
        let count = (1 + seed as usize % 137).min(line_count - line);
        line += count;
        let end = line_ends[line - 1];
        send_kept(&attached, &mut input, &data[start..end]);
        let ended = read_kept(&attached.channel, &mut output, input as usize);
        assert!(
            ended.is_none(),
            "ended at {input}/{total}, output {}: {ended:?}",
            output.len()
        );
        assert_eq!(output, data[..output.len()]);
        if input < total as u64 {
            drop(attached);
            attached = server
                .client()
                .keep_attach(&id, output.len() as u64, 0)
                .unwrap();
            assert_eq!(attached.input, input);
        }
    }
    let how = loop {
        match attached
            .channel
            .recv_timeout(Duration::from_secs(20))
            .unwrap()
        {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => break how,
            None => panic!("the kept process connection ended"),
        }
    };
    assert_eq!(output, data);
    assert_eq!(how.code, Some(0));
    server.client().keep_forget(&id).unwrap();
}

#[test]
fn a_partly_consumed_output_frame_resumes_after_the_last_delivered_byte() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let expected = b"abcdefghij";
    let command = if cfg!(windows) {
        shell("<nul set /p =abcdefghij& exit 0")
    } else {
        shell("printf abcdefghij")
    };
    let first = server
        .client()
        .keep_spawn(&command, &cwd, &Default::default())
        .unwrap();
    let id = first.process.clone();
    let bytes = match first
        .channel
        .recv_timeout_uncredited(Duration::from_secs(20))
        .unwrap()
    {
        Some(crate::ChannelEvent::Data(bytes)) => bytes,
        other => panic!("expected output, got {other:?}"),
    };
    assert_eq!(bytes, expected);
    first.channel.confirm(1).unwrap();
    drop(first);

    let again = server.client().keep_attach(&id, 1, 0).unwrap();
    let mut output = Vec::new();
    let how = loop {
        match again.channel.recv_timeout(Duration::from_secs(20)).unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => break how,
            None => panic!("the kept process connection ended"),
        }
    };
    assert_eq!(output, expected[1..]);
    assert_eq!(how.code, Some(0));
    server.client().keep_forget(&id).unwrap();
}

#[test]
fn kept_output_waits_past_its_limit_and_is_not_dropped() {
    let server = TestServer::start();
    let total = crate::kept_process::OUTPUT_LIMIT * 2 + 123;
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let argv = if cfg!(windows) {
        let script = format!(
            "$o=[Console]::OpenStandardOutput();\
             $b=[Text.Encoding]::ASCII.GetBytes(('x' * 65536));\
             $left={total};while($left -gt 0){{\
             $n=[Math]::Min($b.Length,$left);$o.Write($b,0,$n);$o.Flush();$left-=$n}}"
        );
        ["powershell", "-NoProfile", "-Command", &script]
            .map(String::from)
            .to_vec()
    } else {
        [
            "sh",
            "-c",
            &format!("head -c {total} /dev/zero | tr '\\0' x"),
        ]
        .map(String::from)
        .to_vec()
    };
    let first = server
        .client()
        .keep_spawn(&argv, &cwd, &Default::default())
        .unwrap();
    let id = first.process.clone();
    drop(first);
    std::thread::sleep(Duration::from_millis(300));
    let again = server.client().keep_attach(&id, 0, 0).unwrap();
    let mut output = Vec::new();
    let how = loop {
        match again.channel.recv_timeout(Duration::from_secs(20)).unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => break how,
            None => panic!("the kept process connection ended"),
        }
    };
    assert_eq!(output.len(), total);
    assert!(output.iter().all(|byte| *byte == b'x'));
    assert_eq!(how.code, Some(0));
    server.client().keep_forget(&id).unwrap();
}

#[test]
fn resent_input_is_not_written_twice() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let command = if cfg!(windows) {
        [
            "powershell",
            "-NoProfile",
            "-Command",
            "$x=[Console]::In.ReadLine();[Console]::Out.Write($x);\
             [Console]::Out.Flush();$null=[Console]::In.ReadLine()",
        ]
        .map(String::from)
        .to_vec()
    } else {
        [
            "sh",
            "-c",
            "IFS= read -r x; printf %s \"$x\"; IFS= read -r done",
        ]
        .map(String::from)
        .to_vec()
    };
    let first = server
        .client()
        .keep_spawn(&command, &cwd, &Default::default())
        .unwrap();
    let id = first.process.clone();
    let first_ack = first.channel.send_positioned(0, b"mine\n").unwrap();
    assert_eq!(
        first
            .channel
            .wait_credited(first_ack, Duration::from_secs(20)),
        crate::window::Taken::Yes
    );
    let again = server.client().keep_attach(&id, 0, 0).unwrap();
    assert_eq!(again.input, 5, "the first write reached the process");
    let wanted = again.channel.send_positioned(0, b"mine\n").unwrap();
    assert_eq!(
        again.channel.wait_credited(wanted, Duration::from_secs(20)),
        crate::window::Taken::Yes
    );
    let mut output = Vec::new();
    assert!(read_kept(&again.channel, &mut output, 4).is_none());
    assert_eq!(output, b"mine");

    let mut position = again.input;
    send_kept(&again, &mut position, b"done\n");
    let how = loop {
        match again.channel.recv_timeout(Duration::from_secs(20)).unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => break how,
            None => panic!("the kept process connection ended"),
        }
    };
    assert_eq!(output, b"mine");
    assert_eq!(how.code, Some(0));
    server.client().keep_forget(&id).unwrap();
}

#[cfg(unix)]
#[test]
fn kept_input_backpressure_does_not_block_output_credit_or_other_requests() {
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let command = ["sh", "-c", "head -c 2097152 /dev/zero; IFS= read -r x"].map(String::from);
    let kept = client
        .keep_spawn(&command, &cwd, &Default::default())
        .unwrap();
    let bytes = vec![b'x'; crate::proto::CHUNK - 8];
    kept.channel.send_positioned(0, &bytes).unwrap();
    let mut second = bytes.clone();
    *second.last_mut().unwrap() = b'\n';
    kept.channel
        .send_positioned(bytes.len() as u64, &second)
        .unwrap();

    let (first, saw_first) = channel();
    let output = kept.channel.clone();
    let reader = std::thread::spawn(move || {
        let mut first = Some(first);
        while let Some(event) = output.recv().unwrap() {
            if matches!(event, crate::ChannelEvent::Closed(_)) {
                break;
            }
            if let Some(first) = first.take() {
                first.send(()).unwrap();
            }
        }
    });
    let errors = kept.stderr.clone();
    let error_reader =
        std::thread::spawn(
            move || {
                while let Ok(Some(crate::ChannelEvent::Data(_))) = errors.recv() {}
            },
        );
    saw_first.recv_timeout(Duration::from_secs(5)).unwrap();

    let (answer, answered) = channel();
    let asking = client.clone();
    std::thread::spawn(move || {
        let _ = answer.send(asking.info());
    });
    let result = answered.recv_timeout(Duration::from_secs(1));

    server
        .client()
        .keep_signal(&kept.process, crate::proto::Signal::Kill, true)
        .unwrap();
    server.client().stop().unwrap();
    reader.join().unwrap();
    error_reader.join().unwrap();
    assert!(
        matches!(&result, Ok(Ok(_))),
        "input backpressure blocked an unrelated request: {result:?}"
    );
}

#[test]
fn a_new_client_takes_a_kept_process_from_a_frozen_one() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let command = if cfg!(windows) {
        ["cmd", "/v:on", "/c", "set /p x=& echo got-!x!"]
            .map(String::from)
            .to_vec()
    } else {
        ["sh", "-c", "IFS= read -r x; printf 'got-%s\\n' \"$x\""]
            .map(String::from)
            .to_vec()
    };
    let frozen = server
        .client()
        .keep_spawn(&command, &cwd, &Default::default())
        .unwrap();
    let mine = server.client().keep_attach(&frozen.process, 0, 0).unwrap();
    let mut position = mine.input;
    send_kept(
        &mine,
        &mut position,
        if cfg!(windows) {
            b"mine\r\n"
        } else {
            b"mine\n"
        },
    );
    let mut output = Vec::new();
    let how = loop {
        match mine.channel.recv_timeout(Duration::from_secs(20)).unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => break how,
            None => panic!("the kept process connection ended"),
        }
    };
    assert!(String::from_utf8_lossy(&output).contains("got-mine"));
    assert_eq!(how.code, Some(0));
    let wanted = frozen.channel.send_positioned(0, b"old\n").unwrap();
    assert_ne!(
        frozen
            .channel
            .wait_credited(wanted, Duration::from_millis(200)),
        crate::window::Taken::Yes
    );
    server.client().keep_forget(&mine.process).unwrap();
}

#[test]
fn a_taken_over_client_cannot_acknowledge_the_new_clients_output() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let command = if cfg!(windows) {
        shell("<nul set /p =abcdefghij& ping -n 30 127.0.0.1 >nul")
    } else {
        shell("printf abcdefghij; sleep 30")
    };
    let frozen = server
        .client()
        .keep_spawn(&command, &cwd, &Default::default())
        .unwrap();
    let bytes = match frozen
        .channel
        .recv_timeout_uncredited(Duration::from_secs(20))
        .unwrap()
    {
        Some(crate::ChannelEvent::Data(bytes)) => bytes,
        other => panic!("expected output, got {other:?}"),
    };
    assert_eq!(bytes, b"abcdefghij");
    let second = server.client().keep_attach(&frozen.process, 0, 0).unwrap();
    frozen.channel.confirm(bytes.len()).unwrap();
    let third = server
        .client()
        .keep_attach(&frozen.process, 0, 0)
        .expect("the stale acknowledgement did not discard output");
    let mut output = Vec::new();
    assert!(read_kept(&third.channel, &mut output, bytes.len()).is_none());
    assert_eq!(output, bytes);
    server
        .client()
        .keep_signal(&third.process, crate::proto::Signal::Kill, true)
        .unwrap();
    drop(second);
}

#[test]
fn a_kept_process_that_ends_while_away_keeps_its_output_and_code() {
    let server = TestServer::start();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let line = if cfg!(windows) {
        "echo ended-away& exit 7"
    } else {
        "printf 'ended-away\\n'; exit 7"
    };
    let first = server
        .client()
        .keep_spawn(&shell(line), &cwd, &Default::default())
        .unwrap();
    let id = first.process.clone();
    drop(first);
    std::thread::sleep(Duration::from_millis(300));
    let again = server.client().keep_attach(&id, 0, 0).unwrap();
    let mut output = Vec::new();
    let how = loop {
        match again.channel.recv_timeout(Duration::from_secs(20)).unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => break how,
            None => panic!("the kept process connection ended"),
        }
    };
    assert!(String::from_utf8_lossy(&output).contains("ended-away"));
    assert_eq!(how.code, Some(7));
    server.client().keep_forget(&id).unwrap();
}

#[test]
fn a_kept_process_is_ended_after_its_outage_limit() {
    let server = TestServer::start_with_kept_idle(Duration::from_millis(150));
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let slow = if cfg!(windows) {
        ["cmd", "/c", "ping -n 30 127.0.0.1 >nul"]
            .map(String::from)
            .to_vec()
    } else {
        ["sh", "-c", "sleep 30"].map(String::from).to_vec()
    };
    let first = server
        .client()
        .keep_spawn(&slow, &cwd, &Default::default())
        .unwrap();
    let id = first.process.clone();
    drop(first);
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        server.client().keep_attach(&id, 0, 0).is_err(),
        "the kept process did not expire"
    );
    assert!(
        server.client().info().is_ok(),
        "the server stayed available"
    );
}

#[test]
fn stopping_a_kept_process_ends_what_it_started() {
    let server = TestServer::start();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("child-finished");
    let command = if cfg!(windows) {
        // Wait until keep_spawn has attached the parent to the job object.
        // Let the child signal readiness directly, without a PowerShell job
        // broker racing startup or buffering the parent's first stdout line.
        std::fs::write(
            dir.path().join("parent.cmd"),
            "@echo off\r\nset /p gate=\r\ncmd.exe /d /c child.cmd\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("child.cmd"),
            "@echo off\r\necho started\r\nping -n 3 127.0.0.1 >nul\r\necho child>child-finished\r\n",
        ).unwrap();
        ["cmd.exe", "/d", "/c", "parent.cmd"]
            .map(String::from)
            .to_vec()
    } else {
        shell(&format!(
            "(sleep 2; printf child > '{}') & printf 'started\\n'; wait",
            marker.display()
        ))
    };
    let cwd = dir.path().to_string_lossy().into_owned();
    let kept = server
        .client()
        .keep_spawn(&command, &cwd, &Default::default())
        .unwrap();
    if cfg!(windows) {
        send_kept(&kept, &mut 0, b"start\r\n");
    }
    let mut started = Vec::new();
    assert!(read_kept(&kept.channel, &mut started, 7).is_none());
    assert!(String::from_utf8_lossy(&started).contains("started"));
    server
        .client()
        .keep_signal(&kept.process, crate::proto::Signal::Kill, true)
        .unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        assert!(!marker.exists(), "a child survived the stopped process");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_file_is_written_in_place_through_the_server() {
    use crate::proto::WriteBase;
    let server = TestServer::start();
    let client = server.client();
    let dir = tempfile::tempdir().unwrap();
    let (file, other) = (dir.path().join("file"), dir.path().join("other name"));
    std::fs::write(&file, "old").unwrap();
    std::fs::hard_link(&file, &other).unwrap();
    let path = file.to_string_lossy().into_owned();
    // More than the credit window.
    let big = vec![b'x'; 3_000_000];
    let v1 = client
        .fs_write_in_place(&path, WriteBase::Any, &big)
        .unwrap()
        .unwrap();
    assert!(std::fs::read(&other).unwrap() == big);
    std::fs::write(&other, "changed").unwrap();
    let why = client
        .fs_write_in_place(&path, WriteBase::Version(v1), b"mine")
        .unwrap()
        .unwrap_err();
    assert!(!why.contains("host"), "{why}");
    assert_eq!(std::fs::read(&file).unwrap(), b"changed");
}

#[test]
fn a_tcp_connection_is_carried_both_ways_with_half_close() {
    use std::io::{Read as _, Write as _};
    let server = TestServer::start();
    let client = server.client();
    // An upper-casing echo on the "host": reads to the end, then answers and closes.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut all = Vec::new();
        stream.read_to_end(&mut all).unwrap();
        stream.write_all(&all.to_ascii_uppercase()).unwrap();
    });
    let channel = client.tcp("127.0.0.1", port).unwrap();
    // More than the credit window each way.
    let sent: Vec<u8> = (0..1_500_000u32)
        .map(|i| b"abcdefgh"[i as usize % 8])
        .collect();
    let sender = channel.clone();
    let data = sent.clone();
    let writer = std::thread::spawn(move || {
        sender.send(&data).unwrap();
        sender.close().unwrap();
    });
    let mut back = Vec::new();
    while let Some(crate::ChannelEvent::Data(bytes)) = channel.recv().unwrap() {
        back.extend_from_slice(&bytes);
    }
    writer.join().unwrap();
    assert_eq!(back, sent.to_ascii_uppercase());

    // Nothing listening: an error, at once. A port that was just free can be in use again by a
    // test beside this one; port 1 is never given out.
    assert!(client.tcp("127.0.0.1", 1).is_err());
}

/// Everything job `id`'s channel carries from `from`, and the job as it closed.
fn job_output(
    client: &Client,
    id: &str,
    from: u64,
    follow: bool,
) -> (Vec<u8>, crate::jobs::JobInfo) {
    let (channel, _) = client.job_attach(id, from, follow).unwrap();
    let mut out = Vec::new();
    loop {
        match channel.recv().unwrap() {
            Some(crate::ChannelEvent::Data(bytes)) => out.extend_from_slice(&bytes),
            Some(crate::ChannelEvent::Closed(how)) => {
                let Some(job) = how.result else {
                    panic!("no job: {:?}", how.error);
                };
                return (out, serde_json::from_value(job).unwrap());
            }
            None => panic!("the connection ended"),
        }
    }
}

fn shell(line: &str) -> Vec<String> {
    if cfg!(windows) {
        ["cmd", "/c", line].map(String::from).to_vec()
    } else {
        ["sh", "-c", line].map(String::from).to_vec()
    }
}

#[test]
fn a_kept_job_is_followed_read_again_stopped_and_forgotten() {
    use crate::jobs::JobState;
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let none = Default::default();
    let line = if cfg!(windows) {
        "echo one& echo two 1>&2& exit 3"
    } else {
        "echo one; echo two >&2; exit 3"
    };
    let id = client
        .job_start(&shell(line), &cwd, &none, "two lines", "/w")
        .unwrap();
    let (out, job) = job_output(&client, &id, 0, true);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("one") && text.contains("two"), "{text:?}");
    assert_eq!((job.state, job.code), (JobState::Ended, Some(3)));
    // Read again, from a position: only what comes after it.
    let (rest, _) = job_output(&client, &id, 2, false);
    assert_eq!(rest, out[2..]);
    let listed = client.jobs(Some("/w")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].written, out.len() as u64);
    assert!(client.jobs(Some("/other")).unwrap().is_empty());

    // A long one: running, then stopped with what it started.
    let slow = if cfg!(windows) {
        "echo started& ping -n 60 127.0.0.1"
    } else {
        "echo started; sleep 60 & sleep 60"
    };
    let long = client
        .job_start(&shell(slow), &cwd, &none, "slow", "/w")
        .unwrap();
    let since = Instant::now();
    loop {
        let (out, job) = job_output(&client, &long, 0, false);
        if String::from_utf8_lossy(&out).contains("started") {
            assert_eq!(job.state, JobState::Running);
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(10), "started");
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(client.job_forget(&long).is_err(), "a running job stays");
    client
        .job_signal(&long, crate::proto::Signal::Kill)
        .unwrap();
    let since = Instant::now();
    let (_, job) = job_output(&client, &long, 0, true);
    assert!(since.elapsed() < Duration::from_secs(10));
    assert_eq!(job.state, JobState::Ended);

    client.job_forget(&id).unwrap();
    client.job_forget(&long).unwrap();
    assert!(client.jobs(None).unwrap().is_empty());
    assert!(client.job_attach(&id, 0, false).is_err());
    // A program that is not there: a job that ended with the reason.
    let missing = client
        .job_start(
            &["robotou-no-such-program".to_string()],
            &cwd,
            &none,
            "x",
            "/w",
        )
        .unwrap();
    let (_, job) = job_output(&client, &missing, 0, true);
    assert_eq!((job.state, job.code), (JobState::Ended, None));
    assert!(job.error.is_some());
}

#[cfg(unix)]
#[test]
fn a_jobs_output_past_its_cap_keeps_the_newest_part() {
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let id = client
        .job_start(
            &shell("head -c 20000000 /dev/zero | tr '\\0' 'x'; echo end"),
            &cwd,
            &Default::default(),
            "big",
            "/w",
        )
        .unwrap();
    let (channel, _) = client.job_attach(&id, 0, true).unwrap();
    // Drained as it comes; then read again from the start, which is gone.
    while let Some(crate::ChannelEvent::Data(_)) = channel.recv().unwrap() {}
    let (start_channel, start) = client.job_attach(&id, 0, false).unwrap();
    let mut out = Vec::new();
    while let Some(crate::ChannelEvent::Data(bytes)) = start_channel.recv().unwrap() {
        out.extend_from_slice(&bytes);
    }
    assert!(start > 0, "the start was trimmed");
    assert_eq!(start + out.len() as u64, 20_000_004);
    assert!(out.len() as u64 <= crate::jobs::OUT_CAP);
    assert!(out.ends_with(b"xend\n"));
}

/// A job can be renamed while it runs, and keeps the name when it ends; on Linux and Windows
/// the listing says what it uses.
#[test]
fn a_running_job_is_renamed_and_its_use_is_listed() {
    use crate::jobs::JobState;
    let server = TestServer::start();
    let client = server.client();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let spin = if cfg!(windows) {
        "for /l %i in (0,0,1) do @rem"
    } else {
        "while :; do :; done"
    };
    let id = client
        .job_start(&shell(spin), &cwd, &Default::default(), "spin", "/w")
        .unwrap();
    client.job_rename(&id, "  busy loop ").unwrap();
    assert!(client.job_rename(&id, " ").is_err(), "a name is needed");
    let listed = || client.jobs(Some("/w")).unwrap().remove(0);
    if cfg!(any(target_os = "linux", windows)) {
        wait_for("its use was never listed", || {
            listed().usage.is_some_and(|u| u.cpu_ms > 0 && u.memory > 0)
        });
    }
    assert_eq!(listed().name, "busy loop");
    client.job_signal(&id, crate::proto::Signal::Kill).unwrap();
    wait_for("it never ended", || listed().state == JobState::Ended);
    let ended = listed();
    assert_eq!(ended.name, "busy loop");
    assert_eq!(ended.usage, None);
}

/// The other end can be gone while what is sent still goes somewhere (a pipe's buffer).
#[test]
fn a_request_on_a_connection_that_ended_fails_instead_of_waiting_for_ever() {
    let mut greeting = Vec::new();
    let welcome = Welcome {
        commit: None,
        version: VERSION,
        server: String::new(),
        error: None,
        info: None,
        can: Vec::new(),
    };
    write_frame(&mut greeting, &Frame::json(Kind::Welcome, &welcome)).unwrap();
    let client = Client::over(std::io::Cursor::new(greeting), std::io::sink()).unwrap();
    let since = Instant::now();
    while !client.is_closed() {
        assert!(since.elapsed() < Duration::from_secs(10), "not ended");
        std::thread::sleep(Duration::from_millis(1));
    }
    // It did not say it can: it would use its own environment without a word.
    let environment = crate::proto::Environment::here();
    let refused = client.clone().with_environment(environment);
    assert_eq!(
        refused.err().map(|e| e.kind()),
        Some(std::io::ErrorKind::Unsupported)
    );
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(client.tcp("127.0.0.1", 1).map(drop)));
    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the request never came back");
    assert_eq!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionAborted
    );
}

#[test]
fn programs_and_jobs_run_in_the_environment_of_the_client_that_gives_one() {
    use crate::proto::Environment;
    let server = TestServer::start();
    // Set by cargo for this process, and so for the server in it.
    let theirs = "CARGO_MANIFEST_DIR";
    assert!(std::env::var_os(theirs).is_some());
    let mut mine = Environment::here();
    mine.0.remove(theirs);
    mine.0.insert("ROBOTOU_TEST_KEY".into(), "k-31".into());
    assert!(!format!("{mine:?}").contains("k-31"), "not in logs");
    let line = if cfg!(windows) {
        "echo [%ROBOTOU_TEST_KEY%] [%ROBOTOU_TEST_MORE%]& if defined CARGO_MANIFEST_DIR echo theirs"
    } else {
        "echo \"[$ROBOTOU_TEST_KEY] [$ROBOTOU_TEST_MORE] ${CARGO_MANIFEST_DIR:+theirs}\""
    };
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let more = std::collections::BTreeMap::from([("ROBOTOU_TEST_MORE".into(), "added".into())]);
    let wait = Duration::from_secs(20);

    let plain = server.client();
    let ran = plain.run(&shell(line), &cwd, &more, b"", wait).unwrap();
    let out = String::from_utf8_lossy(&ran.stdout).into_owned();
    assert!(out.contains("theirs") && !out.contains("k-31"), "{out}");

    let client = server.client().with_environment(mine).unwrap();
    let ran = client.run(&shell(line), &cwd, &more, b"", wait).unwrap();
    let out = String::from_utf8_lossy(&ran.stdout).into_owned();
    assert!(
        out.contains("[k-31] [added]") && !out.contains("theirs"),
        "{out}"
    );

    let id = client
        .job_start(&shell(line), &cwd, &more, "env", "/w")
        .unwrap();
    let (out, job) = job_output(&client, &id, 0, true);
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("[k-31] [added]") && !out.contains("theirs"),
        "{out}"
    );
    assert_eq!(job.env, more, "only what was added is kept");
}

/// A server of this version that can do only `can`, at `place`: it only greets.
fn older_server(place: &Place, can: &'static [&'static str]) {
    use interprocess::local_socket::{prelude::*, ListenerOptions};
    place.create_dir().unwrap();
    let listener = ListenerOptions::new()
        .name(place.name().unwrap())
        .create_sync()
        .unwrap();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for stream in listener.incoming().flatten() {
            let _ = read_frame(&mut &stream);
            let welcome = Welcome {
                commit: None,
                version: VERSION,
                server: "older".into(),
                error: None,
                info: None,
                can: can.iter().map(|c| c.to_string()).collect(),
            };
            let _ = write_frame(&mut &stream, &Frame::json(Kind::Welcome, &welcome));
            open.push(stream);
        }
    });
}

/// Serves at `place` on a thread, as a server started apart would.
fn serve_there(place: &Place) -> std::io::Result<()> {
    let place = place.clone();
    std::thread::spawn(move || serve(&place, Duration::from_secs(600), || {}));
    Ok(())
}

#[test]
fn the_local_server_is_started_once_and_used_again() {
    use crate::{local::connect_with, proto::Environment};
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let first = connect_with(&place, Environment::here(), serve_there).unwrap();
    assert_eq!(first.on_a_thread, None);
    let again = connect_with(&place, Environment::here(), |_| panic!("one runs already")).unwrap();
    assert!(!place.beside().dir().exists());
    again.client.stop().unwrap();
}

#[test]
fn an_older_local_server_is_left_alone_and_a_new_one_runs_beside_it() {
    use crate::{local::connect_with, proto::Environment};
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    older_server(&place, &[]);
    let local = connect_with(&place, Environment::here(), |at| {
        assert_eq!(*at, place.beside());
        serve_there(at)
    })
    .unwrap();
    assert_eq!(local.on_a_thread, None);
    // The older one still answers, and the next robotou uses the one beside it.
    assert_eq!(Client::connect(&place).unwrap().welcome().server, "older");
    connect_with(&place, Environment::here(), |_| panic!("one runs already")).unwrap();
    // A job started through it is among the jobs of the place itself.
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let id = local
        .client
        .job_start(&shell("echo hi"), &cwd, &Default::default(), "hi", "/w")
        .unwrap();
    job_output(&local.client, &id, 0, true);
    let jobs = crate::jobs::list(&place, Some("/w")).unwrap();
    assert_eq!(jobs.iter().map(|j| &j.id).collect::<Vec<_>>(), [&id]);
    local.client.stop().unwrap();
}

/// One from before files could be deleted is an older one too: deleting would fail with it.
#[test]
fn a_local_server_that_cannot_delete_is_not_used() {
    use crate::{local::connect_with, proto::Environment};
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    older_server(&place, &["environment", "parts", "write-in-place"]);
    let local = connect_with(&place, Environment::here(), serve_there).unwrap();
    assert_ne!(local.client.welcome().server, "older");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("a"), "x").unwrap();
    let root = project.path().to_string_lossy().into_owned();
    local.client.fs_remove(&root, "a").unwrap();
    assert!(!project.path().join("a").exists());
    local.client.stop().unwrap();
}

#[test]
fn where_no_server_can_run_apart_it_runs_on_a_thread() {
    use crate::{local::connect_with, proto::Environment};
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    let mut environment = Environment::here();
    environment
        .0
        .insert("ROBOTOU_TEST_KEY".into(), "k-8".into());
    let refuse = |_: &Place| Err(std::io::Error::other("no background programs here"));
    let local = connect_with(&place, environment, refuse).unwrap();
    let why = local.on_a_thread.unwrap();
    assert!(why.contains("no background programs"), "{why}");
    let line = if cfg!(windows) {
        "echo %ROBOTOU_TEST_KEY%"
    } else {
        "echo $ROBOTOU_TEST_KEY"
    };
    let wait = Duration::from_secs(20);
    let ran = local
        .client
        .run(&shell(line), "", &Default::default(), b"", wait)
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "k-8");

    // Nothing can be written (a folder cannot be made in a file): known without waiting for a
    // server that could not start.
    std::fs::write(dir.path().join("file"), "").unwrap();
    let nowhere = Place::at(dir.path().join("file").join("run"));
    let since = Instant::now();
    let again = connect_with(&nowhere, Environment::here(), |_| Ok(())).unwrap();
    assert!(again.on_a_thread.is_some());
    assert!(since.elapsed() < Duration::from_secs(8), "waited for it");

    // Its folder goes with it.
    let folder = crate::local::thread_dir().unwrap();
    assert!(folder.exists());
    crate::local::end();
    assert!(!folder.exists(), "left behind");
}

#[test]
fn a_server_is_started_once_the_one_stopping_has_let_go_of_the_place() {
    use crate::{local::connect_with, proto::Environment};
    let dir = tempfile::tempdir().unwrap();
    let place = Place::at(dir.path().join("run"));
    place.create_dir().unwrap();
    // As a server does that no longer listens and waits for its clients to go.
    let stopping = std::fs::File::create(place.lock_path()).unwrap();
    stopping.lock().unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(stopping);
    });
    let local = connect_with(&place, Environment::here(), serve_there).unwrap();
    assert_eq!(local.on_a_thread, None);
    local.client.stop().unwrap();
}

/// A folder with more in it than one frame names: the answer comes in parts, or as an error to a
/// client that does not take them. It used to be dropped, and the client waited for ever.
#[test]
fn an_answer_too_long_for_a_frame_comes_in_parts() {
    let server = TestServer::start();
    let project = tempfile::tempdir().unwrap();
    let mut names: Vec<String> = (0..6000)
        .map(|n| format!("{n:04}-{}", "long".repeat(50)))
        .collect();
    for name in &names {
        std::fs::write(project.path().join(name), "").unwrap();
    }
    let root = project.path().to_string_lossy().into_owned();
    let client = Client::connect(&server.place).unwrap();
    let listed = client.fs_walk(&root, 100_000).unwrap();
    let mut listed: Vec<&str> = listed.iter().map(|f| f.as_str()).collect();
    listed.sort();
    names.sort();
    assert!(listed == names, "{} of {} files", listed.len(), names.len());
    client.info().expect("the connection goes on");

    let stream = server.place.connect().unwrap();
    let hello = Hello {
        version: VERSION,
        token: server.place.read_token().unwrap(),
        parts: false,
    };
    write_frame(&mut &stream, &Frame::json(Kind::Hello, &hello)).unwrap();
    read_frame(&mut &stream).unwrap().unwrap();
    let ask = serde_json::json!({"id": 7, "op": "fs_walk", "root": root, "cap": 100_000});
    write_frame(&mut &stream, &Frame::json(Kind::Request, &ask)).unwrap();
    let frame = read_frame(&mut &stream).unwrap().unwrap();
    assert_eq!(frame.kind, Kind::Reply);
    let refused: serde_json::Value = frame.parse().unwrap();
    assert_eq!(refused["id"], 7);
    assert_eq!(refused["error"]["code"], "too_large", "{refused}");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_workspace_fallback_reads_the_remote_process_cwd() {
    let server = TestServer::start();
    let client = server.client();
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("folder with spaces $HOME '");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    assert!(
        client.legacy_linux_readings(path).is_none(),
        "native servers skip the script"
    );
    let (disk, temp) = client
        .probe_linux_readings(path)
        .expect("legacy probe over server connection");
    let disk = disk.unwrap();
    assert!(disk.used <= disk.total && disk.total > 0);
    assert!(temp.is_none_or(|c| (-40.0..=150.0).contains(&c)));
    assert!(client
        .probe_linux_readings(dir.join("missing").to_str().unwrap())
        .is_none());
}

#[test]
fn client_metrics_returns_live_host_telemetry_and_rtt() {
    let server = TestServer::start();
    let client = server.client();
    assert!(client.supports_metrics());
    assert!(client.can(crate::proto::CAN_METRICS));

    let (first, first_rtt) = client
        .metrics()
        .unwrap()
        .expect("server advertises metrics");
    assert!(first_rtt < Duration::from_secs(5), "rtt={first_rtt:?}");
    #[cfg(target_os = "linux")]
    {
        assert!(first.network_addresses.is_none());
        let directory = tempfile::tempdir().unwrap();
        let request = |known| {
            client
                .workspace_metrics_since(directory.path().to_str(), known)
                .unwrap()
                .unwrap()
                .0
        };
        let full = request(Some(0));
        let addresses = full
            .network_addresses
            .as_ref()
            .expect("Linux interface inventory");
        assert!(addresses
            .iter()
            .any(|(name, ip)| !name.is_empty() && ip.is_loopback()));
        assert!(addresses.len() <= 256);
        let version = full.address_version();
        assert_ne!(version, 0);
        let unchanged = request(Some(version));
        assert!(unchanged.network_addresses.is_none());
        assert!(request(None).network_addresses.is_none());
        assert_eq!(
            request(Some(version.wrapping_add(1)))
                .network_addresses
                .as_ref(),
            Some(addresses)
        );
        let mut legacy = serde_json::to_value(&full).unwrap();
        let full_size = serde_json::to_vec(&legacy).unwrap().len();
        let count = addresses.len();
        let bytes = serde_json::to_vec(&unchanged).unwrap().len();
        eprintln!("metrics payload: {bytes} B, with {count} addresses: {full_size} B");
        legacy.as_object_mut().unwrap().remove("network_addresses");
        assert!(serde_json::from_value::<crate::HostMetrics>(legacy)
            .unwrap()
            .network_addresses
            .is_none());
    }

    // The macOS host can return the same CPU counters for several polls.
    // Require a live delta, with a bounded wait instead of assuming 120 ms.
    let deadline = Instant::now() + Duration::from_secs(4);
    let (second, second_rtt) = loop {
        std::thread::sleep(Duration::from_millis(120));
        let sample = client
            .metrics()
            .unwrap()
            .expect("server advertises metrics");
        if !cfg!(target_os = "macos")
            || sample.0.cpu_percent.is_some()
            || Instant::now() >= deadline
        {
            break sample;
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let (workspace, _) = client
        .workspace_metrics(dir.path().to_str())
        .unwrap()
        .unwrap();
    assert!(workspace
        .workspace_disk
        .is_some_and(|d| d.total > 0 && d.used <= d.total));
    assert!(first.workspace_disk.is_none());
    let missing = dir.path().join("missing");
    let (missing, _) = client.workspace_metrics(missing.to_str()).unwrap().unwrap();
    assert!(missing.workspace_disk.is_none());
    assert!(second_rtt < Duration::from_secs(5), "rtt={second_rtt:?}");

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        assert!(first.cpu_cores.is_some_and(|c| c >= 1), "{first:?}");
        let total = second.mem_total_bytes.expect("mem_total_bytes");
        let used = second.mem_used_bytes.expect("mem_used_bytes");
        assert!(total > 0 && used <= total, "used={used} total={total}");
        assert!(
            second
                .cpu_percent
                .is_some_and(|p| (0.0..=100.0).contains(&p)),
            "{second:?}"
        );
        assert!(second.uptime_secs.is_some(), "{second:?}");
    }
    #[cfg(target_os = "linux")]
    {
        assert!(second.load_avg.is_some(), "{second:?}");
        assert!(second.hostname.is_some(), "{second:?}");
    }
}

#[test]
fn older_server_without_metrics_capability_degrades_gracefully() {
    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();

    let mock_server = std::thread::spawn(move || -> Vec<String> {
        let hello = read_frame(&mut server_in).unwrap().unwrap();
        assert_eq!(hello.kind, Kind::Hello);
        let welcome = Welcome {
            version: VERSION,
            server: "0.older".into(),
            commit: None,
            error: None,
            info: None,
            can: vec!["environment".into(), "parts".into()],
        };
        write_frame(&mut server_out, &Frame::json(Kind::Welcome, &welcome)).unwrap();

        let mut ops = Vec::new();
        while let Ok(Some(frame)) = read_frame(&mut server_in) {
            if frame.kind == Kind::Request {
                let value: serde_json::Value = frame.parse().unwrap();
                if let Some(op) = value["op"].as_str() {
                    ops.push(op.to_string());
                    if op == "bye" {
                        break;
                    }
                }
            }
        }
        ops
    });

    let client = Client::over(client_in, client_out).unwrap();
    assert!(!client.supports_metrics());
    assert_eq!(
        client
            .workspace_layout_history("/project")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Unsupported
    );
    assert_eq!(
        client
            .workspace_layout("/project", None)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Unsupported
    );
    assert_eq!(client.metrics().unwrap(), None);
    assert!(!client.supports_scoped_files());
    let error = client.scoped_stat("/root", "file").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("host robotou is too old"));
    drop(client);

    let seen_ops = mock_server.join().unwrap();
    assert!(
        !seen_ops.iter().any(|op| op == "metrics"
            || op == "workspace_layout"
            || op == "workspace_layout_history"),
        "must not send Op::Metrics to an older server; saw {seen_ops:?}"
    );
    assert!(
        !seen_ops.iter().any(|op| op.starts_with("scoped_")),
        "must not send scoped operations to an older server; saw {seen_ops:?}"
    );
}

#[test]
fn integration_options_fall_back_to_an_ordinary_attach_on_an_old_server() {
    use crate::client::AttachOptions;
    use crate::proto::{Opened, Reply};

    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let mock_server = std::thread::spawn(move || {
        let _hello = read_frame(&mut server_in).unwrap().unwrap();
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    version: VERSION,
                    server: "old".into(),
                    commit: None,
                    error: None,
                    info: None,
                    can: Vec::new(),
                },
            ),
        )
        .unwrap();
        let list: crate::proto::Request = read_frame(&mut server_in)
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(list.op, crate::proto::Op::List);
        let sessions = serde_json::json!([{
            "name":"old","clients":0,"activity":0,"command":"sh","dir":"/tmp"
        }]);
        write_frame(
            &mut server_out,
            &Frame::json(Kind::Reply, &Reply::ok(list.id, sessions)),
        )
        .unwrap();
        let request = read_frame(&mut server_in).unwrap().unwrap();
        let value: serde_json::Value = request.parse().unwrap();
        assert_eq!(value["op"], "attach");
        assert!(value.get("integration").is_none(), "{value}");
        assert!(value.get("environment").is_none(), "{value}");
        assert!(value.get("subscribe_integration").is_none(), "{value}");
        assert!(value.get("workspace_root").is_none(), "{value}");
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Reply,
                &Reply::ok(
                    value["id"].as_u64().unwrap(),
                    Opened {
                        channel: 7,
                        attachment: None,
                        foreign_sequence: 0,
                        foreign_count: 0,
                        created: true,
                        snapshot_bytes: None,
                        integration: None,
                    },
                ),
            ),
        )
        .unwrap();
        while let Ok(Some(frame)) = read_frame(&mut server_in) {
            if frame.kind == Kind::Request {
                let value: serde_json::Value = frame.parse().unwrap();
                if value["op"] == "bye" {
                    break;
                }
            }
        }
    });
    let client = Client::over(client_in, client_out).unwrap();
    assert!(
        matches!(client.resume("old", "stale", None), Err(e) if e.kind() == std::io::ErrorKind::Unsupported)
    );
    let list = client.workspaces().unwrap();
    assert!(list.workspaces.is_empty());
    assert_eq!(list.unassigned[0].session.dir, "/tmp");
    assert!(list.unassigned[0].instance.is_none());
    let attached = client
        .attach_with_options(
            "old",
            ".",
            "bash",
            24,
            80,
            AttachOptions {
                workspace_root: Some("/project".into()),
                integration: true,
                ..AttachOptions::default()
            },
        )
        .unwrap();
    assert!(attached.created() && attached.integration().is_none());
    drop(attached);
    drop(client);
    mock_server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn kept_bash_startup_preserves_errexit_nounset_and_hook_status() {
    use crate::client::AttachOptions;
    use robotou_core::shell_integration::{IntegrationEvent, KeymapClass, OscDecoder};

    if !bash_available() {
        eprintln!("skipped: Bash is not installed");
        return;
    }
    let server = TestServer::start();
    for (index, options) in ["", "set -e", "set -u", "set -e; set -u"]
        .into_iter()
        .enumerate()
    {
        let mut homes = ShellHomes::new();
        std::fs::write(
            homes.home().join(".bashrc"),
            format!(
                "{options}\nstatus=global-status\ncommand=global-command\nnext=global-next\nPS1='${{status}}:${{command}}:${{next}}> '\nPROMPT_COMMAND='printf \"%s|%s|%s|%s\\n\" \"$?\" \"$status\" \"$command\" \"$next\" >> \"$HOME/statuses\"; status=hook-status; command=hook-command; next=hook-next'\n"
            ),
        )
        .unwrap();
        let environment = isolated_bash_environment(homes.home(), homes.robotou_home());
        let attached = attach_with_test_deadline(
            &server,
            &format!("options-{index}"),
            &std::env::temp_dir().to_string_lossy(),
            "bash",
            AttachOptions {
                agent_checkpoint: false,
                workspace_root: None,
                integration: true,
                load_bash_completion: false,
                history_exclude: Vec::new(),
                environment: Some(environment),
                attachment: None,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let startup_ready = attached
            .integration()
            .is_some_and(|metadata| metadata.ready && metadata.keymap == Some(KeymapClass::Emacs));
        let mut decoder = OscDecoder::default();
        let mut events = Vec::new();
        let mut ordinary = Vec::new();
        let expect_ready = !options.contains("set -e");
        while Instant::now() < deadline
            && (!std::fs::read(homes.home().join("statuses"))
                .is_ok_and(|bytes| bytes == b"0|global-status|global-command|global-next\n")
                || (expect_ready
                    && !startup_ready
                    && !events.iter().any(|event| {
                        matches!(
                            event,
                            IntegrationEvent::Ready {
                                keymap: KeymapClass::Emacs,
                                ..
                            }
                        )
                    })))
        {
            match attached.next_timeout(Duration::from_millis(200)) {
                Ok(Some(Incoming::Output(bytes))) => {
                    decoder.push(&bytes, &mut ordinary, &mut events)
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                other => panic!("kept shell ended before startup: {other:?}"),
            }
        }
        let became_ready = startup_ready
            || events.iter().any(|event| {
                matches!(
                    event,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Emacs,
                        ..
                    }
                )
            });
        assert_eq!(
            became_ready,
            expect_ready,
            "options={options}; events={events:?}; output={}",
            String::from_utf8_lossy(&ordinary)
        );
        assert_eq!(
            std::fs::read(homes.home().join("statuses")).unwrap(),
            b"0|global-status|global-command|global-next\n"
        );
        attached.input(b"! true\r").unwrap();
        while Instant::now() < deadline
            && !std::fs::read(homes.home().join("statuses"))
                .is_ok_and(|bytes| bytes.ends_with(b"1|hook-status|hook-command|hook-next\n"))
        {
            match attached.next_timeout(Duration::from_millis(200)) {
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => break,
            }
        }
        assert!(
            std::fs::read(homes.home().join("statuses"))
                .unwrap()
                .ends_with(b"1|hook-status|hook-command|hook-next\n"),
            "options: {options}"
        );
        attached.input(b"exit\r").unwrap();
        homes
            .confirm_exit(Instant::now() + Duration::from_secs(10), |wait| {
                attached.next_timeout(wait)
            })
            .expect("kept shell did not report exit before home teardown");
    }
}

#[cfg(unix)]
#[test]
fn kept_bash_hook_toggled_promptvars_keeps_literal_prompt_geometry() {
    use crate::client::AttachOptions;
    use robotou_core::shell_integration::OscDecoder;

    if !bash_available() {
        eprintln!("skipped: Bash is not installed");
        return;
    }
    let server = TestServer::start();
    let mut homes = ShellHomes::new();
    std::fs::write(
        homes.home().join(".bashrc"),
        "PS0='KEPT-PS0'\nPS1='KEPT $(printf visible)> '\nPROMPT_COMMAND=('shopt -u promptvars' ':')\ntrap ': > \"$HOME/exit-complete\"' EXIT\n",
    )
    .unwrap();
    let environment = isolated_bash_environment(homes.home(), homes.robotou_home());
    let attached = attach_with_test_deadline(
        &server,
        "promptvars-off",
        &std::env::temp_dir().to_string_lossy(),
        "bash",
        AttachOptions {
            agent_checkpoint: false,
            workspace_root: None,
            integration: true,
            load_bash_completion: false,
            history_exclude: Vec::new(),
            environment: Some(environment),
            attachment: None,
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut decoder = OscDecoder::default();
    let mut ordinary = Vec::new();
    let mut events = Vec::new();
    while Instant::now() < deadline
        && !ordinary
            .windows(b"KEPT $(printf visible)> ".len())
            .any(|window| window == b"KEPT $(printf visible)> ")
    {
        match attached.next_timeout(Duration::from_millis(200)) {
            Ok(Some(Incoming::Output(bytes))) => decoder.push(&bytes, &mut ordinary, &mut events),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            other => panic!("kept promptvars shell ended: {other:?}"),
        }
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            robotou_core::shell_integration::IntegrationEvent::Ready { .. }
        )),
        "integration did not survive promptvars toggle: {events:?}"
    );
    assert!(
        ordinary
            .windows(b"KEPT $(printf visible)> ".len())
            .any(|window| window == b"KEPT $(printf visible)> "),
        "{}",
        String::from_utf8_lossy(&ordinary)
    );
    assert!(!String::from_utf8_lossy(&ordinary).contains("__robotou"));
    attached.input(b"exit\r").unwrap();
    // Sending `exit` only queues input. Bash can still write history until it exits.
    homes
        .confirm_exit(Instant::now() + Duration::from_secs(10), |wait| {
            attached.next_timeout(wait)
        })
        .expect("promptvars shell did not report exit before home teardown");
    assert!(
        homes.home().join("exit-complete").is_file(),
        "Bash still needs its home at teardown"
    );
}

#[cfg(unix)]
#[test]
fn integration_attach_uses_client_environment_and_reattaches_with_metadata() {
    use crate::client::AttachOptions;
    use robotou_core::shell_integration::{IntegrationEvent, KeymapClass, OscDecoder};

    if !bash_available() {
        eprintln!("skipped: Bash is not installed");
        return;
    }
    let server = TestServer::start();
    let mut homes = ShellHomes::new();
    std::fs::write(homes.home().join(".bashrc"), "PS1='KEPT> '\n").unwrap();
    let mut environment = isolated_bash_environment(homes.home(), homes.robotou_home());
    environment
        .0
        .insert("ROBOTOU_ATTACH_ENV".into(), "from-client".into());
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let options = AttachOptions {
        agent_checkpoint: false,
        workspace_root: None,
        integration: true,
        load_bash_completion: false,
        history_exclude: Vec::new(),
        environment: Some(environment),
        attachment: None,
    };
    let first = attach_with_test_deadline(&server, "integrated", &cwd, "bash", options.clone());
    assert!(first.created());
    let startup_metadata = first.integration().cloned();
    let mut decoder = OscDecoder::default();
    let mut events = Vec::new();
    let mut startup_output = Vec::new();
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(10)
        && !startup_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.ready && metadata.keymap == Some(KeymapClass::Emacs))
        && !events.iter().any(|event| {
            matches!(
                event,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )
        })
    {
        if let Some(Incoming::Output(bytes)) = first
            .next_timeout(Duration::from_millis(200))
            .or_else(|error| {
                (error.kind() == std::io::ErrorKind::TimedOut)
                    .then_some(None)
                    .ok_or(error)
            })
            .unwrap()
        {
            decoder.push(&bytes, &mut startup_output, &mut events);
        }
    }
    assert!(
        startup_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.ready && metadata.keymap == Some(KeymapClass::Emacs))
            || events.iter().any(|event| matches!(
                event,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
        "{events:?}; output={}",
        String::from_utf8_lossy(&startup_output)
    );
    let first_epoch = startup_metadata
        .as_ref()
        .map(|metadata| metadata.prompt_epoch)
        .into_iter()
        .chain(events.iter().filter_map(|event| match event {
            IntegrationEvent::Ready { prompt_epoch, .. } => Some(*prompt_epoch),
            _ => None,
        }))
        .max()
        .unwrap();
    let attachment = first.attachment_id().unwrap();
    assert_eq!(
        server
            .client()
            .probe(
                "integrated",
                attachment,
                0,
                first.foreign_sequence(),
                first.foreign_count(),
                b"",
            )
            .unwrap(),
        crate::proto::ProbeVerdict::Written
    );
    first
        .input(b"printf '%s\\n' \"$ROBOTOU_ATTACH_ENV\"\r")
        .unwrap();
    let mut ordinary = Vec::new();
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(10) {
        if String::from_utf8_lossy(&ordinary).contains("from-client")
            && events.iter().any(|event| {
                matches!(
                    event,
                    IntegrationEvent::Ready { prompt_epoch, .. } if *prompt_epoch > first_epoch
                )
            })
        {
            break;
        }
        if let Some(Incoming::Output(bytes)) = first
            .next_timeout(Duration::from_millis(200))
            .or_else(|error| {
                (error.kind() == std::io::ErrorKind::TimedOut)
                    .then_some(None)
                    .ok_or(error)
            })
            .unwrap()
        {
            decoder.push(&bytes, &mut ordinary, &mut events);
        }
    }
    assert!(String::from_utf8_lossy(&ordinary).contains("from-client"));
    assert!(events.iter().any(|event| matches!(
        event,
        IntegrationEvent::Ready { prompt_epoch, .. } if *prompt_epoch > first_epoch
    )));

    let compatibility = server
        .client()
        .attach("integrated", &cwd, "bash", 24, 80)
        .unwrap();
    let rejected = server
        .client()
        .probe(
            "integrated",
            attachment,
            0,
            first.foreign_sequence(),
            first.foreign_count(),
            b"",
        )
        .unwrap();
    assert_eq!(rejected, crate::proto::ProbeVerdict::Rejected);
    compatibility.detach();

    events.clear();
    ordinary.clear();
    first
        .input(b"printf '<blocked-reader>'; read -s secret; printf '<read:%s>\\n' \"$secret\"\r")
        .unwrap();
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(10)
        && (!String::from_utf8_lossy(&ordinary).contains("<blocked-reader>")
            || !events.iter().any(|event| {
                matches!(
                    event,
                    IntegrationEvent::Phase {
                        phase: robotou_core::shell_integration::ShellPhase::Executing,
                        ..
                    }
                )
            }))
    {
        if let Some(Incoming::Output(bytes)) = first
            .next_timeout(Duration::from_millis(200))
            .or_else(|error| {
                (error.kind() == std::io::ErrorKind::TimedOut)
                    .then_some(None)
                    .ok_or(error)
            })
            .unwrap()
        {
            decoder.push(&bytes, &mut ordinary, &mut events);
        }
    }
    assert!(String::from_utf8_lossy(&ordinary).contains("<blocked-reader>"));
    first.detach();

    let second = attach_with_test_deadline(&server, "integrated", &cwd, "bash", options.clone());
    assert!(!second.created());
    let metadata = second
        .integration()
        .expect("server retained text-free metadata while the reader is blocked");
    assert_eq!(
        metadata.phase,
        robotou_core::shell_integration::ShellPhase::Executing
    );
    assert!(!metadata.ready && metadata.keymap.is_none());
    assert!(second.snapshot_bytes().is_some());
    second.input(b"reader-value\r").unwrap();

    let mut second_decoder = OscDecoder::default();
    let mut second_events = Vec::new();
    let mut second_output = Vec::new();
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(10)
        && (!String::from_utf8_lossy(&second_output).contains("<read:reader-value>")
            || !second_events.iter().any(|event| {
                matches!(
                    event,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Emacs,
                        ..
                    }
                )
            }))
    {
        if let Some(Incoming::Output(bytes)) = second
            .next_timeout(Duration::from_millis(200))
            .or_else(|error| {
                (error.kind() == std::io::ErrorKind::TimedOut)
                    .then_some(None)
                    .ok_or(error)
            })
            .unwrap()
        {
            second_decoder.push(&bytes, &mut second_output, &mut second_events);
        }
    }
    assert!(String::from_utf8_lossy(&second_output).contains("<read:reader-value>"));

    second_events.clear();
    second.input(b"set -e; ! true\r").unwrap();
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(10)
        && !second_events.iter().any(|event| {
            matches!(
                event,
                IntegrationEvent::Phase {
                    phase: robotou_core::shell_integration::ShellPhase::Suspended,
                    ..
                }
            )
        })
    {
        if let Some(Incoming::Output(bytes)) = second
            .next_timeout(Duration::from_millis(200))
            .or_else(|error| {
                (error.kind() == std::io::ErrorKind::TimedOut)
                    .then_some(None)
                    .ok_or(error)
            })
            .unwrap()
        {
            second_decoder.push(&bytes, &mut second_output, &mut second_events);
        }
    }
    assert!(second_events.iter().any(|event| matches!(
        event,
        IntegrationEvent::Phase {
            phase: robotou_core::shell_integration::ShellPhase::Suspended,
            ..
        }
    )));
    second.detach();

    let third = attach_with_test_deadline(&server, "integrated", &cwd, "bash", options);
    let metadata = third
        .integration()
        .expect("server retained disabled integration metadata");
    assert_eq!(
        metadata.phase,
        robotou_core::shell_integration::ShellPhase::Suspended
    );
    assert!(!metadata.ready && metadata.keymap.is_none());
    third.input(b": > \"$HOME/still-alive\"\r").unwrap();
    let alive_path = homes.home().join("still-alive");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !alive_path.exists() {
        let _ = third.next_timeout(Duration::from_millis(100));
    }
    assert!(alive_path.exists());
    third.input(b"exit\r").unwrap();
    homes
        .confirm_exit(Instant::now() + Duration::from_secs(10), |wait| {
            third.next_timeout(wait)
        })
        .expect("integrated shell did not report exit before home teardown");
}

#[cfg(unix)]
#[test]
fn shell_exit_wait_is_bounded_while_output_continues() {
    let since = Instant::now();
    let result = wait_for_shell_exit(Instant::now() + Duration::from_millis(30), |_| {
        Ok(Some(Incoming::Output(vec![b'x'])))
    });
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    assert!(since.elapsed() < Duration::from_secs(1));
}

#[cfg(unix)]
#[test]
fn shell_exit_wait_rejects_channel_closure_without_an_exit_event() {
    let result = wait_for_shell_exit(Instant::now() + Duration::from_secs(1), |_| Ok(None));
    assert_eq!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

#[cfg(unix)]
fn assert_unconfirmed_shell_homes_are_kept(
    expected: std::io::ErrorKind,
    deadline: Instant,
    next: impl FnMut(Duration) -> std::io::Result<Option<Incoming>>,
) {
    let mut homes = ShellHomes::new();
    let home = homes.home().to_path_buf();
    let robotou_home = homes.robotou_home().to_path_buf();
    std::fs::write(home.join("owner-marker"), "home").unwrap();
    std::fs::write(robotou_home.join("owner-marker"), "robotou-home").unwrap();
    let error = homes.confirm_exit(deadline, next).unwrap_err();
    assert_eq!(error.kind(), expected);
    drop(homes);
    assert!(home.join("owner-marker").exists());
    assert!(robotou_home.join("owner-marker").exists());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(robotou_home).unwrap();
}

#[cfg(unix)]
#[test]
fn shell_home_owners_are_kept_when_exit_times_out() {
    assert_unconfirmed_shell_homes_are_kept(
        std::io::ErrorKind::TimedOut,
        Instant::now() + Duration::from_millis(30),
        |_| Ok(Some(Incoming::Output(vec![b'x']))),
    );
}

#[cfg(unix)]
#[test]
fn shell_home_owners_are_kept_when_attachment_closes_without_exit() {
    assert_unconfirmed_shell_homes_are_kept(
        std::io::ErrorKind::UnexpectedEof,
        Instant::now() + Duration::from_secs(1),
        |_| Ok(None),
    );
}

#[cfg(unix)]
mod recovery;

#[test]
fn terminal_labels_notify_two_clients_without_retargeting_or_polluting_the_pty() {
    use crate::ChannelEvent;
    let server = TestServer::start();
    let terminal = attach(&server, "stable");
    let a = server.client();
    let b = server.client();
    assert!(a.can(crate::proto::CAN_SESSION_LABELS));
    let first = a.watch_session_label("stable").unwrap();
    let second = b.watch_session_label("stable").unwrap();
    let expect = |ch: &crate::Channel, want: &str| {
        let frame = ch.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            frame,
            Some(ChannelEvent::Data(serde_json::to_vec(want).unwrap()))
        );
    };
    expect(&first, "");
    expect(&second, "");
    a.set_session_label("stable", " 编译 1 ").unwrap();
    expect(&first, "编译 1");
    expect(&second, "编译 1");
    let rows = b.list().unwrap();
    assert_eq!(rows[0].name, "stable");
    assert_eq!(rows[0].display_name, "编译 1");
    assert_eq!(rows[0].clients, 1);
    assert!(a.set_session_label("missing", "no").is_err());
    assert!(a.set_session_label("stable", "bad\nlabel").is_err());
    assert!(a.set_session_label("stable", &"🐱".repeat(33)).is_err());
    let fresh = server.client().watch_session_label("stable").unwrap();
    expect(&fresh, "编译 1");
    fresh.close().unwrap();
    b.set_session_label("stable", "").unwrap();
    expect(&first, "");
    expect(&second, "");
    terminal.input(shell_and_sum().1).unwrap();
    assert!(!read_until(&terminal, "42").unwrap().contains("编译"));
    a.set_session_label("stable", "old").unwrap();
    expect(&first, "old");
    a.kill("stable").unwrap();
    assert!(matches!(
        first.recv_timeout(Duration::from_secs(8)),
        Ok(Some(ChannelEvent::Closed(_)))
    ));
    let _replacement = attach(&server, "stable");
    assert_eq!(a.list().unwrap()[0].display_name, "");
}

#[test]
fn terminal_labels_restore_only_the_same_workspace_and_can_be_cleared() {
    let server = TestServer::start();
    let client = server.client();
    let first = attach(&server, "build");
    client.set_session_label("build", "编译").unwrap();
    client.set_session_label("build", "编译 2").unwrap();
    let exit = |term: Attached| {
        term.input(b"exit\r").unwrap();
        wait_for("expected shell exit", || client.list().unwrap().is_empty());
    };
    exit(first);
    let other = tempfile::tempdir().unwrap();
    let second = client
        .attach(
            "build",
            &other.path().to_string_lossy(),
            shell_and_sum().0,
            24,
            80,
        )
        .unwrap();
    assert_eq!(client.list().unwrap()[0].display_name, "");
    client.set_session_label("build", "unrelated").unwrap();
    exit(second);
    let third = attach(&server, "build");
    assert_eq!(client.list().unwrap()[0].display_name, "编译 2");
    let watch = client.watch_session_label("build").unwrap();
    assert_eq!(
        watch.recv_timeout(Duration::from_secs(3)).unwrap(),
        Some(crate::ChannelEvent::Data(
            serde_json::to_vec("编译 2").unwrap()
        ))
    );
    client.set_session_label("build", "").unwrap();
    exit(third);
    let _last = attach(&server, "build");
    assert_eq!(client.list().unwrap()[0].display_name, "");
}

#[test]
fn terminal_label_write_failure_does_not_publish_or_prevent_attachment() {
    let server = TestServer::start();
    std::fs::write(server.place.dir().join("workspace-labels-v1"), b"blocked").unwrap();
    let _term = attach(&server, "build");
    let client = server.client();
    assert!(client.set_session_label("build", "new").is_err());
    assert_eq!(client.list().unwrap()[0].display_name, "");
}

#[test]
fn label_protocol_keeps_older_lists_and_public_cli_arities() {
    let old: crate::SessionInfo =
        serde_json::from_str(r#"{"name":"t","clients":0,"activity":0,"command":"sh","dir":"."}"#)
            .unwrap();
    assert!(old.display_name.is_empty());
    assert!(serde_json::to_value(old)
        .unwrap()
        .get("display_name")
        .is_none());
    assert!(crate::cli::validate_args(&["labels".into()]).is_ok());
    for cmd in ["label", "watch-label"] {
        assert!(crate::cli::validate_args(&[cmd.into(), "t".into()]).is_ok());
        assert!(crate::cli::validate_args(&[cmd.into()]).is_err());
    }
}

#[test]
fn terminal_image_tiles_use_scoped_reads_and_versioned_binary_channels() {
    use crate::pixels::{self, View};
    let server = TestServer::start();
    let client = server.client();
    assert!(client.can(pixels::CAP));
    let dir = tempfile::tempdir().unwrap();
    let root = dir
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let image = image::RgbImage::from_fn(1200, 720, |x, y| {
        image::Rgb([x as u8, y as u8, (x ^ y) as u8])
    });
    let bytes = pixels::png(&image).unwrap();
    std::fs::write(dir.path().join("test.png"), &bytes).unwrap();
    let mut view = View {
        width: 700,
        height: 560,
        zoom: 1000,
        center: Some((800, 400)),
    };
    let (frame, version) = client
        .scoped_image(&root, "test.png", view, &|| false)
        .unwrap();
    assert_eq!(version.hash, crate::proto::fnv1a(&bytes));
    assert_eq!(frame.shape.origin, (450, 120));
    assert_eq!(frame.rgb.dimensions(), (700, 560));
    for (x, y) in [(0, 0), (511, 511), (512, 512), (699, 559)] {
        assert_eq!(frame.rgb[(x, y)], image[(450 + x, 120 + y)]);
    }
    assert!(client.can(pixels::PAN_CAP));
    assert!(client.can(pixels::SCALED_PAN_CAP));
    let scaled = View { zoom: 1375, ..view };
    let (prior, _) = client
        .scoped_image(&root, "test.png", scaled, &|| false)
        .unwrap();
    let previous = pixels::Previous {
        base: pixels::Base {
            view: scaled,
            version,
        },
        rgb: prior.rgb,
    };
    let moved = View {
        center: Some((713, 371)),
        ..scaled
    };
    let (after, _) = client
        .scoped_image_after(&root, "test.png", moved, Some(&previous), &|| false)
        .unwrap();
    assert_eq!(after.rgb, pixels::render(&image, moved).unwrap().rgb);
    let base = pixels::Previous {
        base: pixels::Base { view, version },
        rgb: frame.rgb,
    };
    let panned = View {
        center: Some((650, 330)),
        ..view
    };
    let (next, v) = client
        .scoped_image_after(&root, "test.png", panned, Some(&base), &|| false)
        .unwrap();
    assert_eq!(v, version);
    assert_eq!(next.rgb, pixels::render(&image, panned).unwrap().rgb);
    let replacement = image::RgbImage::from_pixel(1200, 720, image::Rgb([33, 66, 99]));
    std::fs::write(
        dir.path().join("test.png"),
        pixels::png(&replacement).unwrap(),
    )
    .unwrap();
    let (changed, v) = client
        .scoped_image_after(&root, "test.png", panned, Some(&base), &|| false)
        .unwrap();
    assert_ne!(v, version);
    assert!(changed.rgb.pixels().all(|p| p.0 == [33, 66, 99]));
    view.zoom = 0;
    let (fit, _) = client
        .scoped_image(&root, "test.png", view, &|| false)
        .unwrap();
    assert_eq!(fit.rgb.dimensions(), (700, 420));
    assert!(client
        .scoped_image(&root, "../test.png", view, &|| false)
        .is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path().join("test.png"), dir.path().join("link.png"))
            .unwrap();
        assert!(client
            .scoped_image(&root, "link.png", view, &|| false)
            .is_err());
    }
    let err = client
        .scoped_image(&root, "test.png", view, &|| true)
        .err()
        .unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    std::fs::write(dir.path().join("test.png"), b"truncated").unwrap();
    assert!(client
        .scoped_image(&root, "test.png", view, &|| false)
        .is_err());
    assert!(client.scoped_stat(&root, "test.png").unwrap().is_some());
}

#[test]
fn resource_guard_can_be_inspected_and_configured_over_protocol() {
    let server = TestServer::start();
    let client = server.client();
    assert!(client.supports_resource_guard());
    assert!(client.can(crate::proto::CAN_RESOURCE_GUARD));

    let initial = client
        .resource_guard()
        .unwrap()
        .expect("server advertises CAN_RESOURCE_GUARD");
    assert_eq!(initial.source, "default");

    let updated = client
        .set_resource_guard(&crate::resource_guard::GuardPolicy {
            mode: Some("off".into()),
            memory_max: Some("4G".into()),
            tasks_max: Some("512".into()),
            slice: Some("robotou-proto.slice".into()),
            protected_services: vec!["tailscaled".into(), "cloudflared.service".into()],
        })
        .unwrap();
    assert_eq!(updated.source, "file");
    assert_eq!(
        updated.effective.mode,
        crate::resource_guard::GuardMode::Off
    );
    assert_eq!(
        updated.effective.memory,
        crate::resource_guard::MemoryLimit::Bytes(4 * 1024 * 1024 * 1024)
    );
    assert_eq!(
        updated.effective.tasks,
        crate::resource_guard::TasksLimit::Max(512)
    );
    assert_eq!(updated.effective.slice, "robotou-proto.slice");
    assert_eq!(
        updated.policy.protected_services,
        vec!["tailscaled.service", "cloudflared.service"]
    );
    assert!(updated
        .plan
        .files
        .iter()
        .any(|f| f.path.contains("tailscaled.service.d")));
    assert!(updated
        .plan
        .files
        .iter()
        .any(|f| f.path.contains("cloudflared.service.d")));

    // Invalid service names or memory limits must be rejected over protocol.
    assert!(client
        .set_resource_guard(&crate::resource_guard::GuardPolicy {
            protected_services: vec!["../bad.service".into()],
            ..Default::default()
        })
        .is_err());

    // On Linux, flipping guard mode via protocol takes effect immediately for spawned commands.
    #[cfg(target_os = "linux")]
    {
        let parent_oom: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let ran_off = client
            .run(
                &[
                    "sh".into(),
                    "-c".into(),
                    "cat /proc/self/oom_score_adj".into(),
                ],
                "",
                &Default::default(),
                b"",
                Duration::from_secs(10),
            )
            .unwrap();
        let oom_off: i32 = String::from_utf8_lossy(&ran_off.stdout)
            .trim()
            .parse()
            .unwrap();
        assert_eq!(oom_off, parent_oom);

        let _ = client
            .set_resource_guard(&crate::resource_guard::GuardPolicy {
                mode: Some("auto".into()),
                ..updated.policy.clone()
            })
            .unwrap();
        let ran_auto = client
            .run(
                &[
                    "sh".into(),
                    "-c".into(),
                    "cat /proc/self/oom_score_adj".into(),
                ],
                "",
                &Default::default(),
                b"",
                Duration::from_secs(10),
            )
            .unwrap();
        let oom_auto: i32 = String::from_utf8_lossy(&ran_auto.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!(
            oom_auto >= crate::resource_guard::DEFAULT_OOM_SCORE_ADJ,
            "expected >= 500, got {oom_auto}"
        );
    }

    // CLI argument validation accepts guard subcommands and rejects invalid flags.
    let valid = |args: &[&str]| {
        crate::cli::validate_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).is_ok()
    };
    assert!(valid(&["guard"]));
    assert!(valid(&["guard", "--json"]));
    assert!(valid(&[
        "guard",
        "set",
        "--mode",
        "strict",
        "--memory",
        "4G",
        "--protect",
        "cloudflared.service",
        "--protect",
        "tailscaled.service"
    ]));
    assert!(valid(&["guard", "setup", "--dry-run", "--no-restart"]));
    assert!(valid(&["guard", "undo", "--dry-run"]));
    assert!(!valid(&["guard", "bogus"]));
    assert!(!valid(&["guard", "set", "--mode"]));
}
