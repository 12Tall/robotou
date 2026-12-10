//! The PTY harness shared by the terminal tests: starts the real binary in a pseudo terminal,
//! keeps its screen with a terminal emulator, and answers the queries a real terminal would.
#![allow(dead_code)]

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
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The emulator of the outer terminal, keeping what the app asked it to copy.
type Screen = vt100::Parser<Copies>;

/// The data (base64, as sent) of each OSC 52 copy the app sent to the outer terminal.
#[derive(Default)]
struct Copies(Vec<String>);

impl vt100::Callbacks for Copies {
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        self.0.push(String::from_utf8_lossy(data).into_owned());
    }
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("screen size is not zero")
}

/// The app running in a PTY, with a terminal emulator that keeps its screen.
pub struct App {
    child: Box<dyn Child + Send + Sync>,
    input: Input,
    /// Kept open for the whole run; closing it ends the session on some platforms.
    _master: Box<dyn MasterPty + Send>,
    screen: Arc<Mutex<Screen>>,
}

impl App {
    /// Starts robotou in `project` with its data under `home`. `fresh` ignores the saved session.
    pub fn start(project: &Path, home: &Path, session: &str, fresh: bool) -> App {
        App::start_with(project, home, session, fresh, &[])
    }

    /// [`App::start`] with more environment variables.
    pub fn start_with(
        project: &Path,
        home: &Path,
        session: &str,
        fresh: bool,
        env: &[(&str, &Path)],
    ) -> App {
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
        for (name, value) in env {
            cmd.env(name, value);
        }
        let child = pair.slave.spawn_command(cmd).expect("start robotou");
        // The parent must not keep the slave open, or the reader never sees the end of output.
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().expect("PTY reader");
        let input: Input = Arc::new(Mutex::new(pair.master.take_writer().expect("PTY writer")));
        let screen = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            nonzero(ROWS),
            nonzero(COLS),
            0,
            Copies::default(),
        )));
        spawn_reader(reader, Arc::clone(&input), Arc::clone(&screen));
        App {
            child,
            input,
            _master: pair.master,
            screen,
        }
    }

    pub fn contents(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    /// The data (base64) of each OSC 52 copy the app sent to this terminal, oldest first.
    pub fn copies(&self) -> Vec<String> {
        self.screen.lock().unwrap().callbacks().0.clone()
    }

    /// Waits until the screen shows `text`; on timeout fails with the screen as it is.
    pub fn wait_for(&self, text: &str) {
        self.wait_for_within(text, TIMEOUT);
    }

    /// [`App::wait_for`] with a timeout of its own, for something slow (a download).
    pub fn wait_for_within(&self, text: &str, timeout: Duration) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if self.contents().contains(text) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "screen did not show {text:?} within {timeout:?}:\n{}",
            self.contents()
        );
    }

    /// Waits until the screen no longer shows `text`; on timeout fails with the screen.
    pub fn wait_gone(&self, text: &str) {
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

    pub fn send(&mut self, bytes: &[u8]) {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes).expect("write to the PTY");
        input.flush().expect("flush the PTY");
        drop(input);
        // Separate presses, so an Escape prefix is not read as a lone Escape key or vice versa.
        thread::sleep(Duration::from_millis(150));
    }

    /// Waits for the process to end and returns whether it succeeded.
    pub fn wait_exit(&mut self) -> bool {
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
fn spawn_reader(mut reader: Box<dyn Read + Send>, input: Input, screen: Arc<Mutex<Screen>>) {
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
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("robotou-pty-smoke-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
