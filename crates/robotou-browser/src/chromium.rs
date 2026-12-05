//! A headless Chromium driven over the DevTools protocol: it loads pages with their JavaScript
//! run, hands back the finished HTML for the text layout, and streams frames of the page for the
//! pixel view, taking clicks, wheel and keys.
//!
//! One browser process serves the whole app ([`shared`]); each browser pane has its own
//! [`Page`] (a Chromium tab). A worker thread owns the WebSocket: it sends requests, matches
//! replies, keeps recent events and the latest frame of each page.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use robotou_core::t;
use serde_json::{json, Value};
use url::Url;

use crate::fetch::{FetchRequest, Method};

/// How long one DevTools request may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a page may take to load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);

/// How long Chromium may take to start. Its first start on a machine builds caches (fonts
/// among them) and can take tens of seconds.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// After the load event, how long scripts may keep changing the page before it is read.
const SETTLE_MAX: Duration = Duration::from_secs(3);
/// Events kept for waiting on, newest last.
const EVENTS_KEPT: usize = 2000;

/// Where to look for a Chromium: `configured` first, then the usual names on `PATH`, the
/// usual install places, and Playwright's downloads. Chrome, Chromium, Edge and Chrome's
/// headless shell all work.
pub fn find(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = configured.filter(|p| !p.trim().is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
        return on_path(&path);
    }
    let names = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
        "chrome-headless-shell",
        "microsoft-edge",
        "msedge",
    ];
    if let Some(found) = names.iter().find_map(|name| on_path(Path::new(name))) {
        return Some(found);
    }
    let mut places: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        for app in [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ] {
            places.push(Path::new("/Applications").join(app));
        }
    }
    if cfg!(windows) {
        for base in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(base) {
                let base = PathBuf::from(base);
                places.push(base.join("Google/Chrome/Application/chrome.exe"));
                places.push(base.join("Microsoft/Edge/Application/msedge.exe"));
                places.push(base.join("Chromium/Application/chrome.exe"));
            }
        }
    }
    if let Some(found) = places.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    playwright()
}

/// `name` on `PATH`, when it is a bare name found there.
fn on_path(name: &Path) -> Option<PathBuf> {
    if name.components().count() != 1 {
        return None;
    }
    let exe = if cfg!(windows) && name.extension().is_none() {
        name.with_extension("exe")
    } else {
        name.to_path_buf()
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file())
}

/// A Chromium downloaded by Playwright (`npx playwright install chromium`): the headless
/// shell first, as it is lighter, newest version first.
fn playwright() -> Option<PathBuf> {
    playwright_in(&playwright_root()?)
}

/// Where Playwright keeps its browsers.
fn playwright_root() -> Option<PathBuf> {
    Some(match std::env::var_os("PLAYWRIGHT_BROWSERS_PATH") {
        Some(path) => PathBuf::from(path),
        None => {
            let dirs = directories::BaseDirs::new()?;
            if cfg!(target_os = "macos") {
                dirs.home_dir().join("Library/Caches/ms-playwright")
            } else if cfg!(windows) {
                dirs.data_local_dir().join("ms-playwright")
            } else {
                dirs.cache_dir().join("ms-playwright")
            }
        }
    })
}

/// The Chromium Playwright downloaded under `root`.
fn playwright_in(root: &Path) -> Option<PathBuf> {
    let mut found: Vec<(u8, String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let (rank, candidates): (u8, &[&str]) = if name.starts_with("chromium_headless_shell-") {
            (
                0,
                &[
                    "chrome-headless-shell-linux64/chrome-headless-shell",
                    "chrome-linux/headless_shell",
                    "chrome-headless-shell-mac-arm64/chrome-headless-shell",
                    "chrome-headless-shell-mac-x64/chrome-headless-shell",
                    "chrome-headless-shell-win64/chrome-headless-shell.exe",
                ],
            )
        } else if name.starts_with("chromium-") {
            (
                1,
                &[
                    "chrome-linux64/chrome",
                    "chrome-linux/chrome",
                    "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
                    "chrome-win64/chrome.exe",
                    "chrome-win/chrome.exe",
                ],
            )
        } else {
            continue;
        };
        if let Some(path) = candidates
            .iter()
            .map(|c| entry.path().join(c))
            .find(|p| p.is_file())
        {
            found.push((rank, name, path));
        }
    }
    // Headless shell before full Chromium; within each, the highest version.
    found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    found.into_iter().next().map(|(_, _, path)| path)
}

/// The app's Chromium, started on first use with the binary `find` picks for `configured`.
/// An error (none found, or it would not start) is kept, so it is not retried on every page.
pub fn shared(configured: Option<&str>) -> Result<Arc<Browser>, String> {
    let cell = BROWSER.get_or_init(|| Mutex::new(None));
    let mut slot = cell
        .lock()
        .map_err(|_| "chromium lock poisoned".to_string())?;
    if let Some(Ok(browser)) = slot.as_ref() {
        if !browser.alive() {
            *slot = None;
        }
    }
    if slot.is_none() {
        let started = match find(configured) {
            None => Err(t!(
                "no Chromium found: install Chrome, Chromium or Edge, or set [browser] chromium"
            )),
            Some(binary) => Browser::launch(&binary)
                .map(Arc::new)
                .map_err(|e| format!("{}: {e:#}", binary.display())),
        };
        *slot = Some(started);
    }
    slot.clone().expect("just set")
}

/// Whether a browser of this process uses the kept profile.
static KEPT_IN_USE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a Chromium of another process has `profile` open, from the lock Chrome keeps in it:
/// on Linux a `SingletonLock` link naming the owner's process, on Windows a `lockfile` that
/// cannot be removed while it is open. Elsewhere, unknown: false.
fn profile_busy(profile: &Path) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(target) = std::fs::read_link(profile.join("SingletonLock")) {
        let pid = target
            .to_string_lossy()
            .rsplit('-')
            .next()
            .and_then(|pid| pid.parse::<u32>().ok());
        if let Some(pid) = pid {
            return Path::new(&format!("/proc/{pid}")).exists();
        }
    }
    #[cfg(windows)]
    {
        let lock = profile.join("lockfile");
        if lock.exists() && std::fs::remove_file(&lock).is_err() {
            return true;
        }
    }
    let _ = profile;
    false
}

/// The first argument that makes robotou the Chromium watchdog: see [`watchdog_main`].
pub const WATCHDOG_ARG: &str = "__chromium-watchdog";

/// The program to run as the watchdog, once [`use_watchdog`] was called.
static WATCHDOG: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Starts Chromium through a watchdog from now on: this program run with [`WATCHDOG_ARG`],
/// which must call [`watchdog_main`]. Called by robotou at start.
pub fn use_watchdog() {
    let _ = WATCHDOG.set(std::env::current_exe().ok());
}

/// The watchdog: runs Chromium (`args`: its path, then its arguments) with this process's
/// stderr, and stops it when stdin closes, which happens when robotou ends in any way, even
/// killed. Ends when Chromium does.
pub fn watchdog_main(args: Vec<std::ffi::OsString>) -> ! {
    let mut args = args.into_iter();
    let Some(binary) = args.next() else {
        std::process::exit(2);
    };
    let mut chromium = match Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            eprintln!("could not start Chromium: {e}");
            std::process::exit(1);
        }
    };
    let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&gone);
    std::thread::spawn(move || {
        // Nothing is ever written: this returns when robotou's end of the pipe closes.
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        flag.store(true, Ordering::SeqCst);
    });
    loop {
        if let Ok(Some(status)) = chromium.try_wait() {
            std::process::exit(status.code().unwrap_or(0));
        }
        if gone.load(Ordering::SeqCst) {
            let _ = chromium.kill();
            let _ = chromium.wait();
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The app's Chromium once [`shared`] started it, or why it could not start.
static BROWSER: OnceLock<Mutex<Option<Started>>> = OnceLock::new();

/// The app's Chromium, or why it could not start.
type Started = Result<Arc<Browser>, String>;

/// Stops the app's Chromium, if it was started. Called on quit: panes still hold it, so it
/// would not stop by being dropped.
pub fn shutdown() {
    let Some(cell) = BROWSER.get() else {
        return;
    };
    if let Ok(mut slot) = cell.lock() {
        if let Some(Ok(browser)) = slot.take() {
            browser.kill();
        }
    }
}

/// One frame of a page's screencast.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Counts up with each frame of the page.
    pub seq: u64,
    /// The encoded image (JPEG).
    pub data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct State {
    replies: HashMap<u64, Result<Value, String>>,
    /// Requests whose answers nobody waits for.
    ignored: std::collections::HashSet<u64>,
    /// Events with their sequence number, oldest first.
    events: VecDeque<(u64, Value)>,
    event_seq: u64,
    /// The latest frame of each page, by session id.
    frames: HashMap<String, Frame>,
    alive: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

/// A running Chromium and its DevTools connection.
pub struct Browser {
    out: Mutex<Sender<String>>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    /// The process, killed when the browser is dropped or on [`shutdown`].
    child: Mutex<Option<Child>>,
    /// A profile made for this run only, removed when the process ends.
    temporary_profile: Option<PathBuf>,
    /// It uses the kept profile: free it for the next one when the process ends.
    kept_profile: bool,
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Browser {
    /// Starts `binary` headless and connects to it. Its profile (cookies, logins) is kept
    /// in robotou's cache; when another robotou is using it, a profile of this run only.
    pub fn launch(binary: &Path) -> Result<Browser> {
        // One start at a time: starts at once slow each other down (a first start builds
        // caches each would build again), and the kept profile is checked and taken in turn.
        static STARTING: Mutex<()> = Mutex::new(());
        let _turn = STARTING.lock().unwrap_or_else(|e| e.into_inner());
        let kept = directories::ProjectDirs::from("", "", "robotou")
            .map(|dirs| dirs.cache_dir().join("chromium-profile"))
            .unwrap_or_else(|| std::env::temp_dir().join("robotou-chromium-profile"));
        // A profile in use makes Chrome try to hand over to its owner, which can stall for
        // half a minute: check first, and only fall back after a failed start otherwise.
        let mut first = None;
        if !KEPT_IN_USE.swap(true, Ordering::SeqCst) {
            if profile_busy(&kept) {
                KEPT_IN_USE.store(false, Ordering::SeqCst);
            } else {
                match Browser::launch_with(binary, &kept) {
                    Ok(mut browser) => {
                        browser.kept_profile = true;
                        return Ok(browser);
                    }
                    Err(e) => {
                        KEPT_IN_USE.store(false, Ordering::SeqCst);
                        first = Some(e);
                    }
                }
            }
        }
        static RUN: AtomicU64 = AtomicU64::new(0);
        let own = std::env::temp_dir().join(format!(
            "robotou-chromium-{}-{}",
            std::process::id(),
            RUN.fetch_add(1, Ordering::Relaxed)
        ));
        match Browser::launch_with(binary, &own) {
            Ok(mut browser) => {
                browser.temporary_profile = Some(own);
                Ok(browser)
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&own);
                Err(first.unwrap_or(e))
            }
        }
    }

    fn launch_with(binary: &Path, profile: &Path) -> Result<Browser> {
        std::fs::create_dir_all(profile).ok();
        // Through the watchdog when robotou set it up, so Chromium ends with robotou however
        // robotou ends; else directly.
        let watchdog = WATCHDOG.get().and_then(|exe| exe.clone());
        let mut command = match &watchdog {
            Some(exe) => {
                let mut command = Command::new(exe);
                command.arg(WATCHDOG_ARG).arg(binary);
                // Out of reach of what ends robotou with its terminal (the hangup when the
                // window closes): the watchdog must outlive robotou to stop Chromium.
                #[cfg(unix)]
                std::os::unix::process::CommandExt::process_group(&mut command, 0);
                #[cfg(windows)]
                {
                    const DETACHED_PROCESS: u32 = 0x0000_0008;
                    std::os::windows::process::CommandExt::creation_flags(
                        &mut command,
                        DETACHED_PROCESS,
                    );
                }
                command
            }
            None => Command::new(binary),
        };
        command
            .arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-gpu",
                "--hide-scrollbars",
                "--mute-audio",
                "--disable-extensions",
                "--disable-background-networking",
                "--disable-sync",
                "about:blank",
            ])
            .stdin(if watchdog.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if std::env::var_os("ROBOTOU_CHROMIUM_NO_SANDBOX").is_some() {
            command.arg("--no-sandbox");
        }
        let mut child = command.spawn().context("could not start it")?;
        let stderr = child.stderr.take().context("no stderr")?;
        let (found_tx, found_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut found_tx = Some(found_tx);
            // Its error lines (a crash dump follows them), else its last lines.
            let mut errors = Vec::new();
            let mut tail = Vec::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(url) = line.strip_prefix("DevTools listening on ") {
                    if let Some(tx) = found_tx.take() {
                        let _ = tx.send(Ok(url.trim().to_string()));
                    }
                } else if found_tx.is_some() {
                    if (line.contains("FATAL") || line.contains("ERROR")) && errors.len() < 3 {
                        errors.push(line.trim().to_string());
                    }
                    tail.push(line);
                    if tail.len() > 5 {
                        tail.remove(0);
                    }
                }
            }
            // It ended before saying where it listens: pass on why.
            if let Some(tx) = found_tx {
                let said = if errors.is_empty() { tail } else { errors };
                let _ = tx.send(Err(said.join("\n")));
            }
        });
        let ws_url = match found_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(url)) => url,
            Ok(Err(said)) => {
                let _ = child.kill();
                let _ = child.wait();
                if said.to_lowercase().contains("sandbox") {
                    bail!(
                        "it exited: its sandbox is not available on this system ({said}); \
                         set ROBOTOU_CHROMIUM_NO_SANDBOX=1 to run it without one (less safe), \
                         or [browser] engine = \"text\""
                    );
                }
                bail!("it exited: {said}");
            }
            Err(_) => {
                let _ = child.kill();
                bail!("it did not start within {} s", START_TIMEOUT.as_secs());
            }
        };
        match Browser::connect(&ws_url) {
            Ok(browser) => {
                *browser.child.lock().map_err(|_| anyhow!("poisoned"))? = Some(child);
                Ok(browser)
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    /// Connects to the DevTools WebSocket at `ws_url` and starts the worker thread.
    fn connect(ws_url: &str) -> Result<Browser> {
        let url = Url::parse(ws_url).context("DevTools address")?;
        let host = url.host_str().context("DevTools host")?;
        let port = url.port().context("DevTools port")?;
        let stream = TcpStream::connect((host, port)).context("DevTools connect")?;
        stream.set_nodelay(true).ok();
        let (mut socket, _) =
            tungstenite::client(ws_url, stream).map_err(|e| anyhow!("DevTools handshake: {e}"))?;
        socket
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(15)))
            .ok();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                alive: true,
                ..State::default()
            }),
            changed: Condvar::new(),
        });
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let worker = Arc::clone(&shared);
        std::thread::spawn(move || drive(socket, out_rx, worker));
        Ok(Browser {
            out: Mutex::new(out_tx),
            shared,
            next_id: AtomicU64::new(1),
            child: Mutex::new(None),
            temporary_profile: None,
            kept_profile: false,
        })
    }

    /// Stops the process.
    fn kill(&self) {
        if let Ok(mut child) = self.child.lock() {
            if let Some(mut child) = child.take() {
                match child.stdin.take() {
                    // The watchdog: closing its pipe makes it stop Chromium, then itself.
                    Some(pipe) => {
                        drop(pipe);
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        let _ = child.kill();
                    }
                    None => {
                        let _ = child.kill();
                    }
                }
                let _ = child.wait();
            }
        }
        if let Some(profile) = &self.temporary_profile {
            let _ = std::fs::remove_dir_all(profile);
        }
        if self.kept_profile {
            KEPT_IN_USE.store(false, Ordering::SeqCst);
        }
    }

    /// Whether the connection is still up.
    pub fn alive(&self) -> bool {
        self.shared.state.lock().map(|s| s.alive).unwrap_or(false)
    }

    /// Sends `method` to the page `session` without waiting for the answer: for input, which
    /// must never hold up the screen.
    fn send(&self, session: &str, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({ "id": id, "method": method, "params": params, "sessionId": session });
        if let Ok(out) = self.out.lock() {
            let _ = out.send(message.to_string());
        }
        // Nobody waits for it: drop the answer when it comes.
        if let Ok(mut state) = self.shared.state.lock() {
            state.ignored.insert(id);
        }
    }

    /// Sends `method` (to the page `session`, or to the browser) and waits for its result.
    fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.out
            .lock()
            .map_err(|_| anyhow!("chromium lock poisoned"))?
            .send(message.to_string())
            .map_err(|_| anyhow!("Chromium is gone"))?;
        let deadline = Instant::now() + CALL_TIMEOUT;
        let mut state = self.shared.state.lock().map_err(|_| anyhow!("poisoned"))?;
        loop {
            if let Some(reply) = state.replies.remove(&id) {
                return reply.map_err(|e| anyhow!("{method}: {e}"));
            }
            if !state.alive {
                bail!("Chromium is gone");
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("{method}: no answer from Chromium");
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, left)
                .map_err(|_| anyhow!("poisoned"))?
                .0;
        }
    }

    /// The sequence number of the newest event: events after it are the ones still to come.
    fn mark(&self) -> u64 {
        self.shared.state.lock().map(|s| s.event_seq).unwrap_or(0)
    }

    /// The first event after `mark` that `matches`, waiting up to `timeout` for it.
    fn wait_event(
        &self,
        mark: u64,
        timeout: Duration,
        matches: impl Fn(&Value) -> bool,
    ) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state.lock().ok()?;
        loop {
            if let Some((_, event)) = state
                .events
                .iter()
                .find(|(seq, event)| *seq > mark && matches(event))
            {
                return Some(event.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !state.alive {
                return None;
            }
            state = self.shared.changed.wait_timeout(state, left).ok()?.0;
        }
    }

    /// Every event after `mark` that `matches`, without waiting.
    fn events_since(&self, mark: u64, matches: impl Fn(&Value) -> bool) -> Vec<Value> {
        self.shared
            .state
            .lock()
            .map(|s| {
                s.events
                    .iter()
                    .filter(|(seq, event)| *seq > mark && matches(event))
                    .map(|(_, event)| event.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Opens a new tab and attaches to it.
    pub fn new_page(self: &Arc<Self>) -> Result<Page> {
        let target = self.call(None, "Target.createTarget", json!({ "url": "about:blank" }))?;
        let target_id = target["targetId"]
            .as_str()
            .context("no target id")?
            .to_string();
        let attached = self.call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )?;
        let session = attached["sessionId"]
            .as_str()
            .context("no session id")?
            .to_string();
        let page = Page {
            browser: Arc::clone(self),
            session,
            target_id,
            frame_seq: AtomicU64::new(0),
        };
        page.call("Page.enable", json!({}))?;
        page.call("Network.enable", json!({}))?;
        page.call("Runtime.enable", json!({}))?;
        // A headless tab is never the focused window: without this, keys reach nothing.
        page.call(
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }),
        )?;
        page.call("Page.bringToFront", json!({}))?;
        Ok(page)
    }
}

/// The worker: writes what is queued, reads what comes, until either side closes.
fn drive(
    mut socket: tungstenite::WebSocket<TcpStream>,
    out: Receiver<String>,
    shared: Arc<Shared>,
) {
    use tungstenite::{Error, Message};
    let stop = |shared: &Shared| {
        if let Ok(mut state) = shared.state.lock() {
            state.alive = false;
        }
        shared.changed.notify_all();
    };
    loop {
        loop {
            match out.try_recv() {
                Ok(text) => {
                    if socket.send(Message::text(text)).is_err() {
                        return stop(&shared);
                    }
                }
                Err(TryRecvError::Empty) => break,
                // The browser handle is gone: close the connection.
                Err(TryRecvError::Disconnected) => {
                    let _ = socket.close(None);
                    return stop(&shared);
                }
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(ack) = receive(&shared, message) {
                    if socket.send(Message::text(ack)).is_err() {
                        return stop(&shared);
                    }
                }
            }
            Ok(_) => {}
            Err(Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                let _ = socket.flush();
            }
            Err(_) => return stop(&shared),
        }
    }
}

/// Files one message from Chromium. Returns the acknowledgement a screencast frame needs.
fn receive(shared: &Shared, message: Value) -> Option<String> {
    let Ok(mut state) = shared.state.lock() else {
        return None;
    };
    let mut ack = None;
    if let Some(id) = message.get("id").and_then(Value::as_u64) {
        let reply = match message.get("error") {
            Some(error) => Err(error["message"].as_str().unwrap_or("error").to_string()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        if !state.ignored.remove(&id) {
            state.replies.insert(id, reply);
        }
    } else if message["method"] == "Page.screencastFrame" {
        let session = message["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let params = &message["params"];
        ack = Some(
            json!({
                "id": 0,
                "method": "Page.screencastFrameAck",
                "params": { "sessionId": params["sessionId"] },
                "sessionId": session,
            })
            .to_string(),
        );
        if let Some(data) = params["data"]
            .as_str()
            .and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok())
        {
            let seq = state.frames.get(&session).map_or(1, |f| f.seq + 1);
            state.frames.insert(
                session,
                Frame {
                    seq,
                    data: Arc::new(data),
                },
            );
        }
    } else {
        state.event_seq += 1;
        let seq = state.event_seq;
        state.events.push_back((seq, message));
        while state.events.len() > EVENTS_KEPT {
            state.events.pop_front();
        }
    }
    drop(state);
    shared.changed.notify_all();
    ack
}

/// A page loaded by Chromium.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// Where the page ended up, after redirects and script navigations.
    pub final_url: Url,
    /// HTTP status of the document, 200 when unknown.
    pub status: u16,
    /// The document's MIME type, such as `text/html`.
    pub mime: String,
    /// The page's HTML as scripts left it.
    pub html: String,
}

/// One Chromium tab.
pub struct Page {
    browser: Arc<Browser>,
    session: String,
    target_id: String,
    /// The last frame [`Page::frame`] handed out.
    frame_seq: AtomicU64,
}

impl Drop for Page {
    fn drop(&mut self) {
        let _ = self.browser.call(
            None,
            "Target.closeTarget",
            json!({ "targetId": self.target_id }),
        );
    }
}

impl Page {
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.browser.call(Some(&self.session), method, params)
    }

    fn is_mine(&self, event: &Value) -> bool {
        event["sessionId"].as_str() == Some(self.session.as_str())
    }

    /// The value of the JavaScript `expression` (awaited when it is a promise).
    pub fn eval(&self, expression: &str) -> Result<Value> {
        let reply = self.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
        )?;
        if let Some(details) = reply.get("exceptionDetails") {
            let text = details["exception"]["description"]
                .as_str()
                .or(details["text"].as_str())
                .unwrap_or("script error");
            bail!("{text}");
        }
        Ok(reply["result"]["value"].clone())
    }

    /// Loads `req` (a GET by navigating, a POST by submitting a form built for it), waits for
    /// the load and for scripts to settle, and reads the result.
    pub fn load(&self, req: &FetchRequest) -> Result<Loaded> {
        let mark = self.browser.mark();
        match &req.method {
            Method::Get => {
                let mut params = json!({ "url": req.url.as_str() });
                if let Some(referer) = &req.referer {
                    params["referrer"] = json!(referer.as_str());
                }
                let reply = self.call("Page.navigate", params)?;
                if let Some(error) = reply["errorText"].as_str().filter(|e| !e.is_empty()) {
                    bail!("{error}");
                }
            }
            Method::Post { form } => {
                let script = format!(
                    "(() => {{ const f = document.createElement('form'); f.method = 'post'; \
                     f.action = {}; for (const [k, v] of {}) {{ const i = \
                     document.createElement('input'); i.type = 'hidden'; i.name = k; i.value = v; \
                     f.appendChild(i); }} (document.body || document.documentElement)\
                     .appendChild(f); f.submit(); return true; }})()",
                    json!(req.url.as_str()),
                    json!(form)
                );
                self.eval(&script)?;
            }
        }
        if !self.wait_loaded(mark) {
            // Some pages never finish loading (a stream, a hung script): read what is there.
            log_note(&format!(
                "{}: not loaded in time, reading it anyway",
                req.url
            ));
        }
        let document = self
            .browser
            .events_since(mark, |e| {
                self.is_mine(e)
                    && e["method"] == "Network.responseReceived"
                    && e["params"]["type"] == "Document"
            })
            .pop();
        let (status, mime) = match &document {
            Some(event) => (
                event["params"]["response"]["status"]
                    .as_u64()
                    .unwrap_or(200) as u16,
                event["params"]["response"]["mimeType"]
                    .as_str()
                    .unwrap_or("text/html")
                    .to_string(),
            ),
            None => (200, "text/html".to_string()),
        };
        self.settle();
        let href = self.eval("location.href")?;
        let final_url = href
            .as_str()
            .and_then(|h| Url::parse(h).ok())
            .unwrap_or_else(|| req.url.clone());
        let html = if mime.contains("html") {
            self.eval("document.documentElement ? document.documentElement.outerHTML : ''")?
                .as_str()
                .unwrap_or_default()
                .to_string()
        } else {
            String::new()
        };
        Ok(Loaded {
            final_url,
            status,
            mime,
            html,
        })
    }

    /// Waits for the navigation started after `mark` to load: its load event, or, should that
    /// be missed, a document that is complete at an address other than `about:blank`. False
    /// after [`LOAD_TIMEOUT`].
    fn wait_loaded(&self, mark: u64) -> bool {
        let deadline = Instant::now() + LOAD_TIMEOUT;
        while Instant::now() < deadline {
            let event = self
                .browser
                .wait_event(mark, Duration::from_millis(250), |e| {
                    self.is_mine(e) && e["method"] == "Page.loadEventFired"
                });
            if event.is_some() {
                return true;
            }
            let state = self
                .eval("document.readyState + ' ' + location.href")
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            if state.starts_with("complete ") && !state.ends_with(" about:blank") {
                // A complete document from before the navigation would still be the old page:
                // only trust it once the navigation was seen to commit.
                let committed = !self
                    .browser
                    .events_since(mark, |e| {
                        self.is_mine(e) && e["method"] == "Page.frameNavigated"
                    })
                    .is_empty();
                if committed {
                    return true;
                }
            }
        }
        false
    }

    /// Waits until the page stops changing (its HTML length the same 300 ms apart), for at most
    /// [`SETTLE_MAX`].
    fn settle(&self) {
        let start = Instant::now();
        let length = || {
            self.eval("document.documentElement ? document.documentElement.outerHTML.length : 0")
                .ok()
                .and_then(|v| v.as_u64())
        };
        let mut last = length();
        while start.elapsed() < SETTLE_MAX {
            std::thread::sleep(Duration::from_millis(300));
            let now = length();
            if now == last {
                return;
            }
            last = now;
        }
    }

    /// Where the page is now, and its HTML: after the pixel view followed links or ran scripts.
    pub fn current(&self) -> Result<(Url, String)> {
        let href = self.eval("location.href")?;
        let url = Url::parse(href.as_str().unwrap_or("about:blank"))?;
        let html = self
            .eval("document.documentElement ? document.documentElement.outerHTML : ''")?
            .as_str()
            .unwrap_or_default()
            .to_string();
        Ok((url, html))
    }

    /// Lays the page out for a `width` × `height` pixel window at `zoom` (1 is 100%: a zoomed
    /// page has fewer CSS pixels, each drawn as `zoom` pixels, so it stays sharp) and streams it
    /// from now on.
    pub fn start_frames(&self, width: u32, height: u32, zoom: f64) {
        let css = |px: u32| ((f64::from(px) / zoom).round() as u32).max(1);
        // A screencast already running keeps its old size: start it afresh.
        self.send("Page.stopScreencast", json!({}));
        self.send(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": css(width), "height": css(height), "deviceScaleFactor": zoom, "mobile": false }),
        );
        self.send(
            "Page.startScreencast",
            json!({ "format": "jpeg", "quality": 80, "maxWidth": width, "maxHeight": height }),
        );
    }

    /// Stops streaming frames and gives the page its usual size back.
    pub fn stop_frames(&self) {
        self.send("Page.stopScreencast", json!({}));
        self.send("Emulation.clearDeviceMetricsOverride", json!({}));
    }

    /// The newest frame, when it is newer than the last one handed out.
    pub fn frame(&self) -> Option<Frame> {
        let frame = self
            .browser
            .shared
            .state
            .lock()
            .ok()?
            .frames
            .get(&self.session)
            .cloned()?;
        let seen = self.frame_seq.swap(frame.seq, Ordering::Relaxed);
        (frame.seq != seen).then_some(frame)
    }

    fn send(&self, method: &str, params: Value) {
        self.browser.send(&self.session, method, params);
    }

    /// The sequence number of the newest frame, without taking it.
    pub fn frame_seq(&self) -> u64 {
        self.browser
            .shared
            .state
            .lock()
            .ok()
            .and_then(|s| s.frames.get(&self.session).map(|f| f.seq))
            .unwrap_or(0)
    }

    /// Where the page went last, from its navigation events: links followed and scripts that
    /// changed the address. `None` until it navigated.
    pub fn url(&self) -> Option<Url> {
        let event = self
            .browser
            .events_since(0, |e| {
                self.is_mine(e)
                    && ((e["method"] == "Page.frameNavigated"
                        && e["params"]["frame"]["parentId"].is_null())
                        || e["method"] == "Page.navigatedWithinDocument")
            })
            .pop()?;
        let url = event["params"]["frame"]["url"]
            .as_str()
            .or(event["params"]["url"].as_str())?;
        Url::parse(url).ok()
    }

    /// A click with the left button at (`x`, `y`) in page pixels.
    pub fn click(&self, x: f64, y: f64) {
        for kind in ["mousePressed", "mouseReleased"] {
            self.send(
                "Input.dispatchMouseEvent",
                json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 }),
            );
        }
    }

    /// Scrolls by `dy` pixels (down when positive) at (`x`, `y`).
    pub fn wheel(&self, x: f64, y: f64, dy: f64) {
        self.send(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": 0, "deltaY": dy }),
        );
    }

    /// Types `text` into whatever has focus in the page.
    pub fn type_text(&self, text: &str) {
        self.send("Input.insertText", json!({ "text": text }));
    }

    /// Presses and releases a named key: `Enter`, `Backspace`, `Tab`, `ArrowUp`, …; false for
    /// a key it does not know.
    pub fn press(&self, key: &str, shift: bool) -> bool {
        let keycode = match key {
            "Enter" => 13,
            "Backspace" => 8,
            "Tab" => 9,
            "Escape" => 27,
            "Delete" => 46,
            "ArrowUp" => 38,
            "ArrowDown" => 40,
            "ArrowLeft" => 37,
            "ArrowRight" => 39,
            "PageUp" => 33,
            "PageDown" => 34,
            "Home" => 36,
            "End" => 35,
            _ => return false,
        };
        let modifiers = if shift { 8 } else { 0 };
        let event = |kind: &str| {
            json!({
                "type": kind, "key": key, "code": key,
                "windowsVirtualKeyCode": keycode, "modifiers": modifiers,
            })
        };
        self.send("Input.dispatchKeyEvent", event("rawKeyDown"));
        if key == "Enter" {
            // Enter also types a carriage return, as a keyboard does: that submits forms.
            self.send(
                "Input.dispatchKeyEvent",
                json!({ "type": "char", "key": "Enter", "text": "\r", "unmodifiedText": "\r",
                    "windowsVirtualKeyCode": 13, "modifiers": modifiers }),
            );
        }
        self.send("Input.dispatchKeyEvent", event("keyUp"));
        true
    }

    /// Goes back in the page's own history.
    pub fn back(&self) {
        self.send(
            "Runtime.evaluate",
            json!({ "expression": "history.back()" }),
        );
    }
}

/// Which engine loads pages, from `[browser] engine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Engine {
    /// Chromium when one is found, else the built-in text engine.
    #[default]
    Auto,
    /// Chromium, and an error when there is none.
    Chromium,
    /// Only the built-in engine: no JavaScript.
    Text,
}

impl Engine {
    /// Reads `auto`, `chromium` or `text`.
    pub fn parse(text: &str) -> Option<Engine> {
        Some(match text {
            "auto" => Engine::Auto,
            "chromium" => Engine::Chromium,
            "text" => Engine::Text,
            _ => return None,
        })
    }
}

#[derive(Default)]
struct LinkState {
    engine: Engine,
    binary: Option<String>,
    page: Option<Arc<Page>>,
    /// Why Chromium is not used, under [`Engine::Auto`].
    unavailable: Option<String>,
}

/// What a browser pane and its fetcher share: the engine in use and the pane's Chromium tab,
/// opened the first time a page needs it.
#[derive(Clone, Default)]
pub struct Link {
    state: Arc<Mutex<LinkState>>,
}

impl Link {
    /// A link that only ever uses the built-in engine.
    pub fn text_only() -> Link {
        let link = Link::default();
        link.configure(Engine::Text, None);
        link
    }

    /// Uses `engine`, with the Chromium at `binary` when set. A change drops the tab.
    pub fn configure(&self, engine: Engine, binary: Option<String>) {
        if let Ok(mut state) = self.state.lock() {
            if state.engine != engine || state.binary != binary {
                *state = LinkState {
                    engine,
                    binary,
                    ..LinkState::default()
                };
            }
        }
    }

    /// The engine in use.
    pub fn engine(&self) -> Engine {
        self.state.lock().map(|s| s.engine).unwrap_or_default()
    }

    /// The Chromium tab to load pages in, opened (and Chromium started) when needed; `None`
    /// for the built-in engine, or under [`Engine::Auto`] when Chromium cannot be had.
    pub fn page(&self) -> Result<Option<Arc<Page>>, String> {
        let mut state = self.state.lock().map_err(|_| "poisoned".to_string())?;
        if state.engine == Engine::Text || state.unavailable.is_some() {
            return Ok(None);
        }
        // Tests start Chromium only when they ask for it, never by default.
        if cfg!(any(test, feature = "testing")) && state.engine == Engine::Auto {
            return Ok(None);
        }
        if let Some(page) = state.page.as_ref().filter(|p| p.browser.alive()) {
            return Ok(Some(Arc::clone(page)));
        }
        let opened = shared(state.binary.as_deref()).and_then(|browser| {
            browser
                .new_page()
                .map(Arc::new)
                .map_err(|e| format!("{e:#}"))
        });
        match opened {
            Ok(page) => {
                state.page = Some(Arc::clone(&page));
                Ok(Some(page))
            }
            Err(e) if state.engine == Engine::Auto => {
                state.unavailable = Some(e);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// The tab, only if it is already open.
    pub fn open_page(&self) -> Option<Arc<Page>> {
        self.state.lock().ok()?.page.clone()
    }

    /// Why pages are not loaded by Chromium although the engine is `auto`.
    pub fn unavailable(&self) -> Option<String> {
        self.state.lock().ok()?.unavailable.clone()
    }
}

/// Notes something worth knowing while debugging, without bothering the user.
fn log_note(text: &str) {
    if std::env::var_os("ROBOTOU_CHROMIUM_DEBUG").is_some() {
        eprintln!("chromium: {text}");
    }
}

/// Held by each test that runs a real Chromium: one at a time, so a small CI machine is not
/// slowed past the time limits by several at once.
#[cfg(test)]
pub(crate) fn one_chromium_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The Chromium a test may start: only with `ROBOTOU_TEST_CHROMIUM=1` (the browser is on hold,
/// and its tests are flaky on CI runners), and only when one is installed.
#[cfg(test)]
pub(crate) fn test_chromium() -> Option<PathBuf> {
    if std::env::var_os("ROBOTOU_TEST_CHROMIUM").is_none_or(|v| v != "1") {
        eprintln!("Chromium tests are opt-in (ROBOTOU_TEST_CHROMIUM=1): skipped");
        return None;
    }
    let found = find(None);
    if found.is_none() {
        eprintln!("no Chromium here: skipped");
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playwright_downloads_are_found_headless_shell_first() {
        let root = std::env::temp_dir().join(format!("robotou-pw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let full = root.join("chromium-1200/chrome-linux64/chrome");
        let shell_old = root.join(
            "chromium_headless_shell-1100/chrome-headless-shell-linux64/chrome-headless-shell",
        );
        let shell_new = root.join(
            "chromium_headless_shell-1200/chrome-headless-shell-linux64/chrome-headless-shell",
        );
        for path in [&full, &shell_old, &shell_new] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let found = playwright_in(&root);
        let _ = std::fs::remove_dir_all(&root);
        if cfg!(target_os = "linux") {
            assert_eq!(found, Some(shell_new));
        }
    }

    /// The page's JavaScript runs, a POST reaches the server with its form, and frames stream.
    /// Opt-in (`ROBOTOU_TEST_CHROMIUM=1`); skipped when there is no Chromium on this machine.
    #[test]
    fn chromium_runs_the_scripts_posts_forms_and_streams_frames() {
        let _one = one_chromium_test();
        let Some(binary) = test_chromium() else {
            return;
        };
        let base = crate::testing::serve(|req| {
            if req.target.starts_with("/posted") {
                crate::testing::Reply::text(
                    200,
                    &format!("<p>got {}</p>", String::from_utf8_lossy(&req.body)),
                )
            } else {
                crate::testing::Reply::text(
                    200,
                    "<title>T</title><div id=x>static</div>\
                     <script>document.getElementById('x').textContent = 'from js'</script>",
                )
            }
        });
        let browser = Arc::new(
            Browser::launch(&binary)
                .map_err(|e| format!("{e:#}"))
                .expect("launch"),
        );
        let page = browser.new_page().expect("page");
        let url = Url::parse(&format!("{base}/page")).unwrap();
        let loaded = page.load(&FetchRequest::get(url.clone())).expect("load");
        assert_eq!(loaded.status, 200);
        assert_eq!(loaded.final_url, url);
        assert!(loaded.html.contains("from js"), "{}", loaded.html);

        let post = FetchRequest {
            url: Url::parse(&format!("{base}/posted")).unwrap(),
            method: Method::Post {
                form: vec![("q".into(), "a b".into())],
            },
            referer: None,
        };
        let loaded = page.load(&post).expect("post");
        assert!(loaded.html.contains("got q=a+b"), "{}", loaded.html);

        // Frames come at about the size asked for: scaled to fit it, so a few pixels short on
        // one side where the browser's own window differs (full Chrome on CI: 316 x 200).
        page.start_frames(320, 200, 1.0);
        let start = Instant::now();
        let mut sizes = Vec::new();
        loop {
            if let Some(frame) = page.frame() {
                let image = image::load_from_memory(&frame.data).expect("a JPEG");
                let (width, height) = (image.width(), image.height());
                sizes.push((width, height));
                if (312..=320).contains(&width) && (192..=200).contains(&height) {
                    break;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no frame of about 320 x 200; got {sizes:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        page.stop_frames();
    }

    /// Keys and clicks sent to the page act on it: Tab and Enter follow a link, a click runs a
    /// button's handler. Opt-in (`ROBOTOU_TEST_CHROMIUM=1`).
    #[test]
    fn keys_and_clicks_reach_the_page() {
        let _one = one_chromium_test();
        let Some(binary) = test_chromium() else {
            return;
        };
        let base = crate::testing::serve(|req| {
            let body = if req.target.starts_with("/two") {
                "<title>two</title>page two"
            } else {
                "<button id=b style='position:absolute;left:10px;top:10px;width:100px;\
                 height:40px' onclick=\"this.textContent='hit'\">B</button>\
                 <a id=l href='/two' style='position:absolute;top:100px'>next</a>"
            };
            crate::testing::Reply::text(200, body)
        });
        let browser = Arc::new(
            Browser::launch(&binary)
                .map_err(|e| format!("{e:#}"))
                .expect("launch"),
        );
        let page = browser.new_page().expect("page");
        let url = Url::parse(&format!("{base}/one")).unwrap();
        page.load(&FetchRequest::get(url)).expect("load");
        let wait_for = |script: &str, want: &str| {
            let start = Instant::now();
            loop {
                let got = page.eval(script).expect("eval");
                if got.as_str() == Some(want) {
                    return;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "{script}: {got}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        // Keys work before anything was clicked: the page has focus from the start.
        page.press("Tab", false);
        wait_for("document.activeElement.id", "b");
        page.click(60.0, 30.0);
        wait_for("document.getElementById('b').textContent", "hit");
        page.press("Tab", false);
        wait_for("document.activeElement.id", "l");
        page.press("Enter", false);
        wait_for("location.pathname", "/two");
        assert_eq!(
            page.url().map(|u| u.path().to_string()).as_deref(),
            Some("/two")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_profile_locked_by_a_live_process_is_busy() {
        let dir = std::env::temp_dir().join(format!("robotou-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!profile_busy(&dir), "no lock");
        let lock = dir.join("SingletonLock");
        std::os::unix::fs::symlink(format!("host-{}", std::process::id()), &lock).unwrap();
        assert!(profile_busy(&dir), "this process holds it");
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink("host-999999999", &lock).unwrap();
        assert!(!profile_busy(&dir), "a stale lock");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_configured_path_that_is_not_there_finds_nothing() {
        assert_eq!(find(Some("/no/such/chromium")), None);
    }
}
