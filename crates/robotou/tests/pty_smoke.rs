//! Smoke test of the real binary in a pseudo terminal: start, open a file with go-to-file, edit
//! it, save and quit. It checks what a user would see on screen, not internal state. Ignored by
//! default because it depends on the platform's pseudo terminal; CI runs it
//! on Linux, Windows and macOS with `cargo test -p robotou --test pty_smoke -- --ignored`.
//!
//! `ROBOTOU_HOME` points the app's config, sessions and logs at a temporary folder.

use std::fs;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

/// The PTY input, shared by the test (key presses) and the reader (answers to queries).
type Input = Arc<Mutex<Box<dyn Write + Send>>>;

const ROWS: u16 = 30;
const COLS: u16 = 100;
const TIMEOUT: Duration = Duration::from_secs(30);

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("screen size is not zero")
}

/// The app running in a PTY, with a terminal emulator that keeps its screen.
struct App {
    child: Box<dyn Child + Send + Sync>,
    input: Input,
    /// Kept open for the whole run; closing it ends the session on some platforms.
    _master: Box<dyn MasterPty + Send>,
    screen: Arc<Mutex<vt100::Parser>>,
}

impl App {
    /// Starts robotou in `project` with its data under `home`. `fresh` ignores the saved session.
    fn start(project: &Path, home: &Path, session: &str, fresh: bool) -> App {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pseudo terminal");
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_robotou"));
        cmd.args(["--session", session]);
        if fresh {
            cmd.arg("--fresh");
        }
        cmd.cwd(project);
        cmd.env("TERM", "xterm-256color");
        cmd.env(robotou_core::config::HOME_ENV, home);
        let child = pair.slave.spawn_command(cmd).expect("start robotou");
        // The parent must not keep the slave open, or the reader never sees the end of output.
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().expect("PTY reader");
        let input: Input = Arc::new(Mutex::new(pair.master.take_writer().expect("PTY writer")));
        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            nonzero(ROWS),
            nonzero(COLS),
            0,
        )));
        spawn_reader(reader, Arc::clone(&input), Arc::clone(&screen));
        App {
            child,
            input,
            _master: pair.master,
            screen,
        }
    }

    fn contents(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    /// Waits until the screen shows `text`; on timeout fails with the screen as it is.
    fn wait_for(&self, text: &str) {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            if self.contents().contains(text) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "screen did not show {text:?} within {TIMEOUT:?}:\n{}",
            self.contents()
        );
    }

    /// Waits until the screen no longer shows `text`; on timeout fails with the screen.
    fn wait_gone(&self, text: &str) {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            if !self.contents().contains(text) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "screen still showed {text:?} after {TIMEOUT:?}:\n{}",
            self.contents()
        );
    }

    fn send(&mut self, bytes: &[u8]) {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes).expect("write to the PTY");
        input.flush().expect("flush the PTY");
        drop(input);
        // Separate presses, so an Escape prefix is not read as a lone Escape key or vice versa.
        thread::sleep(Duration::from_millis(150));
    }

    /// Waits for the process to end and returns whether it succeeded.
    fn wait_exit(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            if let Some(status) = self.child.try_wait().expect("poll robotou") {
                return status.success();
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        panic!(
            "robotou did not exit within {TIMEOUT:?}:\n{}",
            self.contents()
        );
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
    }
}

/// Feeds PTY output to the emulator and answers the terminal queries the app and the platform
/// send at startup, which a real terminal would answer: cursor position (`CSI 6n`, sent by the
/// Windows console host) and device attributes (`CSI c`, which crossterm waits for when it probes
/// keyboard enhancement).
fn spawn_reader(mut reader: Box<dyn Read + Send>, input: Input, screen: Arc<Mutex<vt100::Parser>>) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // The end of the previous read, so a query split across two reads is still seen.
        let mut tail: Vec<u8> = Vec::new();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            screen.lock().unwrap().process(&buf[..n]);
            let mut window = std::mem::take(&mut tail);
            let carried = window.len();
            window.extend_from_slice(&buf[..n]);
            for (query, answer) in [
                (&b"\x1b[6n"[..], &b"\x1b[1;1R"[..]),
                (&b"\x1b[c"[..], &b"\x1b[?62;22c"[..]),
            ] {
                let found = window
                    .windows(query.len())
                    .enumerate()
                    // A match entirely inside the carried tail was answered last time.
                    .any(|(at, w)| w == query && at + query.len() > carried);
                if found {
                    let mut input = input.lock().unwrap();
                    let _ = input.write_all(answer);
                    let _ = input.flush();
                }
            }
            let keep = window.len().saturating_sub(8);
            tail = window[keep..].to_vec();
        }
    });
}

/// A fresh, empty directory for one run.
fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("robotou-pty-smoke-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn open_edit_save_and_quit() {
    let project = scratch_dir("project");
    let home = scratch_dir("home");
    let file = project.join("notes.txt");
    fs::write(&file, "pty-smoke-marker\n").unwrap();
    let session = format!("pty-smoke-{}", std::process::id());

    let mut app = App::start(&project, &home, &session, true);
    // Go to file (Alt+N), pick notes.txt, and check its text is shown in the editor.
    app.wait_for("notes.txt");
    app.send(b"\x1bn");
    app.wait_for("Go to file");
    app.send(b"notes");
    // The file list loads in the background; Enter before it arrives would pick nothing.
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("pty-smoke-marker");

    // Type at the start of the file, save with Ctrl+S, and quit with Alt+Q.
    app.send(b"edited-");
    app.wait_for("edited-pty-smoke-marker");
    app.send(b"\x13");
    let saved = Instant::now();
    while fs::read_to_string(&file).unwrap() != "edited-pty-smoke-marker\n" {
        assert!(
            saved.elapsed() < TIMEOUT,
            "the file was not saved:\n{}",
            app.contents()
        );
        thread::sleep(Duration::from_millis(50));
    }
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);

    // Quitting saves the session; finding it here shows the app honoured ROBOTOU_HOME.
    let session_file = home
        .join("data")
        .join("sessions")
        .join(format!("{session}.json"));
    let session_saved = session_file.is_file();
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert!(session_saved, "no session at {}", session_file.display());
}

#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn a_remote_session_is_refused_and_left_as_it_was() {
    let project = scratch_dir("remote-project");
    let home = scratch_dir("remote-home");
    fs::write(project.join("local.txt"), "").unwrap();
    let session = format!("pty-remote-{}", std::process::id());
    let session_file = home
        .join("data")
        .join("sessions")
        .join(format!("{session}.json"));

    // A real session file, then marked as a remote workspace.
    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    app.send(b"\x1bq");
    assert!(app.wait_exit(), "first run failed:\n{}", app.contents());
    drop(app);
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&session_file).unwrap()).unwrap();
    json["target"] = serde_json::json!({ "kind": "ssh", "host": "dev", "root": "/srv/project" });
    let remote = serde_json::to_string_pretty(&json).unwrap();
    fs::write(&session_file, &remote).unwrap();

    // Loading it must not show it as a local workspace, and quitting must not save over it.
    let mut app = App::start(&project, &home, &session, false);
    app.wait_for("remote workspace");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let after = fs::read_to_string(&session_file).unwrap();
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert_eq!(after, remote, "the remote session was written over");
}
