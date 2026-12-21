//! Local token-authenticated loopback Web Mail + Mail Agent UI server and app-mode launcher.
//!
//! Architecture & security boundaries:
//! 1. **Loopback-only binding**: binds strictly to `127.0.0.1:0` (ephemeral local port).
//! 2. **Session token & Origin/Host lock**: generates a 256-bit random session token via
//!    [`robotou_mail::oauth::random_text`]. Every request must match the exact `Host`
//!    (`127.0.0.1:<port>`), have no foreign `Origin` or cross-site `Sec-Fetch-Site`, and present
//!    the session token (`X-Robotou-Token` header or `token` query parameter).
//! 3. **Sandboxed HTML mail rendering**: untrusted HTML email bodies are NEVER injected into the
//!    SPA DOM; they are served exclusively from `/api/message/html` with `cid:` inline images
//!    resolved via [`robotou_mail::page::html`] and locked behind strict CSP
//!    (`default-src 'none'; style-src 'unsafe-inline'; img-src data:; form-action 'none';
//!    sandbox allow-popups allow-popups-to-escape-sandbox`) inside a sandboxed `<iframe>`.
//! 4. **Shared Mail Agent**: exposes the same [`MailAgentSession`] confirmation-gated engine used
//!    by the TUI fallback, with interactive Approve/Reject cards and live SSE/polling updates.
//! 5. **Zero new dependencies**: built solely on `std::net::TcpListener`, `serde_json`, `url`,
//!    `tempfile`, `robotou_mail`, and `crate::agent` so static Linux musl builds stay intact.

#![allow(dead_code)]

mod local;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use robotou_core::i18n::{current as current_language, Lang};
use robotou_mail::compose::{AttachmentData, Draft};
use robotou_mail::message::SearchFilter;
use robotou_mail::oauth::random_text;
use robotou_mail::{group_threads, page};
use robotou_otp::Keyring;
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::agent::{
    MailAgentEvent, MailAgentSession, MailAgentSnapshot, MailBackend, MailFolderInfo, MailMutation,
    MailMutationError, MutationOutcomeTracker,
};
#[cfg(test)]
use crate::agent::{MailCopyOutcome, MailMutationSuccess};

#[path = "i18n.rs"]
#[doc(hidden)]
pub mod web_i18n;

/// Maximum HTTP request header section size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum HTTP request body size (25 MiB, allowing base64 attachment uploads).
const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
/// Maximum number of concurrent HTTP/SSE connections accepted by the local Web Mail server.
const MAX_CONCURRENT_CONNS: usize = 32;
/// Maximum buffered SSE agent events kept for incremental catch-up.
const MAX_AGENT_EVENT_BUFFER: usize = 256;

#[cfg(test)]
struct ScopedTestHook {
    token: String,
    reached: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static FOLDER_CREATE_DISPATCH_HOOK: Mutex<Option<ScopedTestHook>> = Mutex::new(None);
#[cfg(test)]
static SSE_SNAPSHOT_PREPARED_HOOK: Mutex<Option<ScopedTestHook>> = Mutex::new(None);

#[cfg(test)]
fn wait_on_test_hook(hook: &Mutex<Option<ScopedTestHook>>, token: &str) {
    let pair = {
        let mut slot = hook.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|hook| hook.token == token) {
            slot.take()
        } else {
            None
        }
    };
    if let Some(hook) = pair {
        let _ = hook.reached.send(());
        let _ = hook.release.recv();
    }
}
/// Default message list limit when omitted by the client.
const DEFAULT_PAGE_LIMIT: u32 = 50;
/// Maximum message list limit accepted by the API.
const MAX_PAGE_LIMIT: u32 = 200;

/// How the local Web Mail UI window was launched (or why it fell back to TUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    /// Opened in an independent app-mode Chromium/Edge/Chrome/Brave window (`--app=<url>`).
    AppWindow(String),
    /// Opened in the user's default system browser.
    SystemBrowser(String),
    /// No GUI display or browser launcher available; caller should fall back to TUI Mail modal.
    Unavailable(String),
}

/// Outcome returned when starting/launching the Web Mail window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebLaunchResult {
    pub url: String,
    pub mode: LaunchMode,
}

/// Hook for locating an executable on `PATH` (injectable for deterministic unit tests).
pub type BinaryLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;
/// Hook for spawning a browser/launcher command (injectable for deterministic unit tests).
pub type CommandLauncher<'a> = dyn Fn(&str, &[String]) -> Result<(), String> + 'a;

/// Detects whether a local GUI desktop session is available for opening a browser window.
pub fn detect_gui_available() -> bool {
    detect_gui_available_with(|key| std::env::var(key).ok())
}

/// Testable GUI availability check parameterized by an environment-variable reader.
pub fn detect_gui_available_with<F>(env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let truthy = |key: &str| {
        env(key).is_some_and(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
    };
    if truthy("ROBOTOU_MAIL_WEB_HEADLESS") {
        return false;
    }
    if truthy("ROBOTOU_MAIL_WEB_GUI") {
        return true;
    }
    detect_gui_available_for_platform(cfg!(target_os = "windows"), cfg!(target_os = "macos"), &env)
}

fn detect_gui_available_for_platform<F>(is_windows: bool, is_macos: bool, env: &F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| env(key).is_some_and(|v| !v.trim().is_empty());
    if is_windows {
        // On Windows, a local interactive desktop is available unless running over pure SSH
        // without an interactive session.
        if non_empty("SSH_CONNECTION") || non_empty("SSH_CLIENT") || non_empty("SSH_TTY") {
            return false;
        }
        return true;
    }
    if is_macos {
        if non_empty("SSH_CONNECTION") || non_empty("SSH_CLIENT") || non_empty("SSH_TTY") {
            return non_empty("DISPLAY");
        }
        return true;
    }
    // Linux / BSD: require an X11 or Wayland display socket.
    non_empty("DISPLAY") || non_empty("WAYLAND_DISPLAY")
}

/// Launches `url` in an independent app-mode browser window when possible, falling back to the
/// system browser, or returning [`LaunchMode::Unavailable`] in headless environments.
pub fn launch_mail_window(url: &str) -> LaunchMode {
    let gui = detect_gui_available();
    let finder = |bin: &str| find_binary_on_path(bin);
    let spawner = |bin: &str, args: &[String]| spawn_detached(bin, args);
    launch_mail_window_with(url, gui, &finder, &spawner)
}

/// Testable window launcher with injectable GUI detection, binary lookup, and command spawner.
pub fn launch_mail_window_with(
    url: &str,
    gui_available: bool,
    find_binary: &BinaryLookup<'_>,
    spawn_command: &CommandLauncher<'_>,
) -> LaunchMode {
    if !gui_available {
        return LaunchMode::Unavailable(
            "no GUI display detected (headless or SSH session without DISPLAY/WAYLAND_DISPLAY)"
                .into(),
        );
    }

    let app_candidates: &[&str] = if cfg!(target_os = "windows") {
        &["msedge", "chrome", "brave", "chromium"]
    } else if cfg!(target_os = "macos") {
        &[
            "google-chrome",
            "chromium",
            "microsoft-edge",
            "brave-browser",
        ]
    } else {
        &[
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave-browser",
            "brave",
        ]
    };

    let mut errors = Vec::new();
    for candidate in app_candidates {
        if let Some(resolved) = find_binary(candidate) {
            let args = vec![format!("--app={url}"), "--new-window".to_string()];
            match spawn_command(&resolved, &args) {
                Ok(()) => return LaunchMode::AppWindow(resolved),
                Err(err) => errors.push(format!("{resolved}: {err}")),
            }
        }
    }

    // Fallback to the platform's system default browser.
    let (sys_bin, sys_args): (&str, Vec<String>) = if cfg!(target_os = "windows") {
        (
            "rundll32",
            vec!["url.dll,FileProtocolHandler".into(), url.to_string()],
        )
    } else if cfg!(target_os = "macos") {
        ("open", vec![url.to_string()])
    } else {
        ("xdg-open", vec![url.to_string()])
    };

    if let Some(resolved) = find_binary(sys_bin) {
        match spawn_command(&resolved, &sys_args) {
            Ok(()) => return LaunchMode::SystemBrowser(resolved),
            Err(err) => errors.push(format!("{resolved}: {err}")),
        }
    } else {
        errors.push(format!("{sys_bin}: not found on PATH"));
    }

    LaunchMode::Unavailable(format!(
        "could not launch browser window ({})",
        errors.join("; ")
    ))
}

fn find_binary_on_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(target_os = "windows") {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };

    for dir in std::env::split_paths(&path_var) {
        for ext in &exts {
            let candidate = if ext.is_empty()
                || name
                    .to_ascii_lowercase()
                    .ends_with(&ext.to_ascii_lowercase())
            {
                dir.join(name)
            } else {
                dir.join(format!("{name}{ext}"))
            };
            if is_executable_file(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        for extra in windows_browser_paths(name) {
            let p = PathBuf::from(&extra);
            if p.is_file() {
                return Some(extra);
            }
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn windows_browser_paths(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bases = [
        std::env::var("PROGRAMFILES").ok(),
        std::env::var("PROGRAMFILES(X86)").ok(),
        std::env::var("LOCALAPPDATA").ok(),
    ];
    let rels: &[&str] = match name {
        "msedge" => &["Microsoft\\Edge\\Application\\msedge.exe"],
        "chrome" => &["Google\\Chrome\\Application\\chrome.exe"],
        "brave" => &["BraveSoftware\\Brave-Browser\\Application\\brave.exe"],
        "chromium" => &["Chromium\\Application\\chrome.exe"],
        _ => &[],
    };
    for base in bases.into_iter().flatten() {
        for rel in rels {
            out.push(format!("{base}\\{rel}"));
        }
    }
    out
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn spawn_detached(binary: &str, args: &[String]) -> Result<(), String> {
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_millis(150);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!("exited immediately with status {status}"));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(format!("failed to check launcher process: {e}")),
        }
    }
}

struct LockedMailBackend;

impl MailBackend for LockedMailBackend {
    fn list_accounts(&mut self) -> Result<Vec<crate::agent::MailAccountInfo>, String> {
        Err("mail vault is locked".into())
    }

    fn list_folders(&mut self, _account: &str) -> Result<Vec<MailFolderInfo>, String> {
        Err("mail vault is locked".into())
    }

    fn list_messages(
        &mut self,
        _account: &str,
        _folder: &str,
        _limit: u32,
    ) -> Result<crate::agent::MailListPage, String> {
        Err("mail vault is locked".into())
    }

    fn search_messages(
        &mut self,
        _account: &str,
        _folder: &str,
        _filter: &SearchFilter,
        _limit: u32,
    ) -> Result<crate::agent::MailListPage, String> {
        Err("mail vault is locked".into())
    }

    fn read_message(
        &mut self,
        _account: &str,
        _folder: &str,
        _uid: u32,
    ) -> Result<crate::agent::MailMessageDetail, String> {
        Err("mail vault is locked".into())
    }

    fn execute_mutation(&mut self, _action: &MailMutation) -> Result<String, String> {
        Err("mail vault is locked".into())
    }
}

/// Shared state backing the local Web Mail + Mail Agent HTTP/SSE API.
pub struct MailWebState {
    backend: Arc<Mutex<dyn MailBackend>>,
    backend_released: bool,
    agent: Option<MailAgentSession>,
    agent_outcomes: Option<MutationOutcomeTracker>,
    agent_error: Option<String>,
    keyring: Option<Arc<Keyring>>,
    session_generation: Option<u64>,
    locked: bool,
    locked_flag: Arc<AtomicBool>,
    active_account: Option<String>,
    active_folder: String,
    selected_uid: Option<u32>,
    selected_subject: Option<String>,
    // UIDVALIDITY and highest observed UID, independent of the visible page.
    known_uids: HashMap<(String, String), (u32, u32)>,
    unread_counts: HashMap<(String, String), u32>,
    agent_events: Vec<(u64, MailAgentEvent)>,
    next_event_seq: u64,
    shutdown: Arc<AtomicBool>,
}

impl MailWebState {
    pub fn new(backend: Arc<Mutex<dyn MailBackend>>, agent: Option<MailAgentSession>) -> Self {
        Self::new_inner(backend, agent, None, None)
    }

    /// Creates a Web session bound to one currently unlocked shared-keyring generation.
    pub fn new_shared(
        backend: Arc<Mutex<dyn MailBackend>>,
        agent: Option<MailAgentSession>,
        keyring: Arc<Keyring>,
        session_generation: u64,
    ) -> Self {
        Self::new_inner(backend, agent, Some(keyring), Some(session_generation))
    }

    fn new_inner(
        backend: Arc<Mutex<dyn MailBackend>>,
        mut agent: Option<MailAgentSession>,
        keyring: Option<Arc<Keyring>>,
        session_generation: Option<u64>,
    ) -> Self {
        if let (Some(agent), Some(keyring), Some(generation)) =
            (&mut agent, keyring.as_ref(), session_generation)
        {
            agent.bind_generation(Arc::clone(keyring), generation);
        }
        let agent_outcomes = agent
            .as_ref()
            .map(MailAgentSession::mutation_outcome_tracker);
        Self {
            backend,
            backend_released: false,
            agent,
            agent_outcomes,
            agent_error: None,
            keyring,
            session_generation,
            locked: false,
            locked_flag: Arc::new(AtomicBool::new(false)),
            active_account: None,
            active_folder: "INBOX".into(),
            selected_uid: None,
            selected_subject: None,
            known_uids: HashMap::new(),
            unread_counts: HashMap::new(),
            agent_events: Vec::new(),
            next_event_seq: 1,
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_agent_error(&mut self, error: Option<String>) {
        self.agent_error = error;
    }

    pub fn is_locked(&self) -> bool {
        self.locked || self.locked_flag.load(Ordering::SeqCst)
    }

    /// Locks this Web session and releases sensitive backend, account/cache, and Agent state.
    /// The authenticated HTTP shell remains available so the client can confirm the lock.
    pub fn lock(&mut self) {
        if self.locked {
            return;
        }
        self.locked = true;
        self.locked_flag.store(true, Ordering::SeqCst);
        self.active_account = None;
        self.active_folder.clear();
        self.selected_uid = None;
        self.selected_subject = None;
        self.known_uids.clear();
        self.unread_counts.clear();
        let preserve_pending = self
            .agent
            .as_mut()
            .is_some_and(MailAgentSession::suspend_pending_for_lock);
        if !preserve_pending {
            if let Some(mut agent) = self.agent.take() {
                agent.cancel();
                agent.clear();
            }
        }
        self.agent_error = None;
        self.agent_events.clear();
        self.backend = Arc::new(Mutex::new(LockedMailBackend));
        self.backend_released = true;
    }

    fn sync_keyring(&mut self) -> bool {
        let valid = match (&self.keyring, self.session_generation) {
            (Some(keyring), Some(generation)) => keyring.is_generation_unlocked(generation),
            _ => true,
        };
        if !valid {
            self.lock();
        }
        valid
    }

    fn poll_agent(&mut self) -> Vec<(u64, MailAgentEvent)> {
        let Some(agent) = &mut self.agent else {
            return Vec::new();
        };
        let events = agent.poll();
        self.record_agent_events(events)
    }

    fn record_agent_events(&mut self, events: Vec<MailAgentEvent>) -> Vec<(u64, MailAgentEvent)> {
        let mut stamped = Vec::with_capacity(events.len());
        for ev in events {
            let seq = self.next_event_seq;
            self.next_event_seq += 1;
            self.agent_events.push((seq, ev.clone()));
            stamped.push((seq, ev));
        }
        if self.agent_events.len() > MAX_AGENT_EVENT_BUFFER {
            let excess = self.agent_events.len() - MAX_AGENT_EVENT_BUFFER;
            self.agent_events.drain(0..excess);
        }
        stamped
    }

    fn events_since(&self, after_seq: u64) -> Vec<(u64, MailAgentEvent)> {
        self.agent_events
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .cloned()
            .collect()
    }

    fn current_event_seq(&self) -> u64 {
        self.next_event_seq.saturating_sub(1)
    }

    fn sync_agent_context(&mut self) {
        let account = self.active_account.clone();
        let folder = Some(self.active_folder.clone());
        let uid = self.selected_uid;
        let subject = self.selected_subject.clone();
        if let Some(agent) = &mut self.agent {
            agent.set_context_hint(account, folder);
            agent.set_selected_message_hint(uid, subject);
        }
    }

    fn agent_snapshot(&self) -> Option<MailAgentSnapshot> {
        self.agent.as_ref().map(MailAgentSession::snapshot)
    }

    fn resolve_account(&mut self, requested: Option<&str>) -> Result<String, String> {
        let generation_gate = self.keyring.clone().zip(self.session_generation);
        let accounts = {
            let mut backend = self.backend.lock().unwrap_or_else(|e| e.into_inner());
            if generation_gate
                .as_ref()
                .is_some_and(|(keyring, generation)| !keyring.is_generation_unlocked(*generation))
            {
                return Err("mail session generation changed before backend dispatch".into());
            }
            backend.list_accounts()?
        };
        if accounts.is_empty() {
            return Err("no mail accounts configured".into());
        }
        if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            let matched = accounts
                .iter()
                .find(|a| a.address.eq_ignore_ascii_case(req))
                .map(|a| a.address.clone())
                .ok_or_else(|| format!("unknown mail account: {req}"))?;
            self.active_account = Some(matched.clone());
            return Ok(matched);
        }
        if let Some(existing) = self.active_account.as_deref() {
            if let Some(found) = accounts
                .iter()
                .find(|a| a.address.eq_ignore_ascii_case(existing))
            {
                return Ok(found.address.clone());
            }
        }
        let chosen = accounts
            .iter()
            .find(|a| a.active)
            .unwrap_or(&accounts[0])
            .address
            .clone();
        self.active_account = Some(chosen.clone());
        Ok(chosen)
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_RECOVERING_START: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Local token-authenticated loopback HTTP server hosting the Web Mail + Agent UI.
pub struct MailWebServer {
    addr: SocketAddr,
    token: String,
    state: Arc<Mutex<MailWebState>>,
    locked: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    agent_settings: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    accept_thread: Option<JoinHandle<()>>,
}

impl MailWebServer {
    /// Starts the loopback HTTP server on `127.0.0.1:0` with a fresh 256-bit session token.
    pub fn start(
        backend: Arc<Mutex<dyn MailBackend>>,
        agent: Option<MailAgentSession>,
    ) -> std::io::Result<Self> {
        let state = Arc::new(Mutex::new(MailWebState::new(backend, agent)));
        Self::start_with_state(state)
    }

    /// Starts a server bound to one currently unlocked shared-keyring generation.
    pub fn start_shared(
        backend: Arc<Mutex<dyn MailBackend>>,
        agent: Option<MailAgentSession>,
        keyring: Arc<Keyring>,
        session_generation: u64,
    ) -> std::io::Result<Self> {
        Self::start_shared_recovering_agent(backend, agent, keyring, session_generation)
            .map_err(|error| error.0)
    }

    /// Starts a shared server while returning an Agent session if listener/thread setup fails.
    /// This lets a caller keep a suspended approval durable across a later retry.
    pub fn start_shared_recovering_agent(
        backend: Arc<Mutex<dyn MailBackend>>,
        agent: Option<MailAgentSession>,
        keyring: Arc<Keyring>,
        session_generation: u64,
    ) -> Result<Self, Box<(std::io::Error, Option<MailAgentSession>)>> {
        let state = Arc::new(Mutex::new(MailWebState::new_shared(
            backend,
            agent,
            keyring,
            session_generation,
        )));
        #[cfg(test)]
        let started = if FAIL_NEXT_RECOVERING_START.with(|fail| fail.replace(false)) {
            Err(std::io::Error::other("test Web Mail startup failure"))
        } else {
            Self::start_with_state(Arc::clone(&state))
        };
        #[cfg(not(test))]
        let started = Self::start_with_state(Arc::clone(&state));
        match started {
            Ok(server) => Ok(server),
            Err(error) => {
                let agent = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .agent
                    .take();
                Err(Box::new((error, agent)))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_next_recovering_start() {
        FAIL_NEXT_RECOVERING_START.with(|fail| fail.set(true));
    }

    /// Starts the loopback HTTP server using a pre-constructed [`MailWebState`].
    pub fn start_with_state(state: Arc<Mutex<MailWebState>>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let token = random_text(32);
        let (locked, shutdown, keyring, session_generation) = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(&guard.locked_flag),
                Arc::clone(&guard.shutdown),
                guard.keyring.clone(),
                guard.session_generation,
            )
        };
        let active_conns = Arc::new(AtomicUsize::new(0));

        let locals = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let backend = guard.backend.lock().unwrap_or_else(|e| e.into_inner());
            backend.local_handles()
        };
        let agent_settings = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(ServerContext {
            agent_settings: agent_settings.clone(),
            one_click: Mutex::default(),
            locals,
            port: addr.port(),
            expected_host: format!("127.0.0.1:{}", addr.port()),
            expected_origin: format!("http://127.0.0.1:{}", addr.port()),
            token: token.clone(),
            state: Arc::clone(&state),
            locked: Arc::clone(&locked),
            shutdown: Arc::clone(&shutdown),
            keyring,
            session_generation,
            language: current_language(),
            active_conns: Arc::clone(&active_conns),
        });

        let accept_shutdown = Arc::clone(&shutdown);
        let accept_ctx = Arc::clone(&ctx);
        let handle = thread::Builder::new()
            .name(format!("mail-web-{}", addr.port()))
            .spawn(move || accept_loop(listener, accept_ctx, accept_shutdown))?;

        Ok(Self {
            addr,
            token,
            state,
            locked,
            shutdown,
            active_conns,
            agent_settings,
            accept_thread: Some(handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn take_agent_settings(&self) -> bool {
        self.agent_settings.swap(false, Ordering::AcqRel) && !self.is_locked()
    }

    pub fn app_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/app?token={}",
            self.addr.port(),
            self.token
        )
    }

    pub fn state(&self) -> Arc<Mutex<MailWebState>> {
        Arc::clone(&self.state)
    }

    #[cfg(test)]
    pub(crate) fn pending_action_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .agent
            .as_ref()
            .and_then(MailAgentSession::pending_action)
            .map(|action| action.id.clone())
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    /// Removes a suspended waiting Agent confirmation so a newly authenticated Web session can
    /// rebind it to fresh mailbox workers.
    pub fn take_suspended_agent(&self) -> Option<MailAgentSession> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state
            .agent
            .as_ref()
            .is_some_and(|agent| agent.pending_action().is_some())
        {
            state.agent.take()
        } else {
            None
        }
    }

    pub fn is_running(&self) -> bool {
        !self.shutdown.load(Ordering::SeqCst)
    }

    /// Launches the Web Mail UI in an app-mode window (or falls back to system browser / TUI).
    pub fn launch(&self) -> WebLaunchResult {
        let url = self.app_url();
        let mode = launch_mail_window(&url);
        WebLaunchResult { url, mode }
    }

    /// Publishes the lock immediately, then clears retained private state without making the TUI
    /// wait for a request that currently owns the Web-state mutex.
    pub fn lock_session(&self) {
        self.locked.store(true, Ordering::SeqCst);
        match self.state.try_lock() {
            Ok(mut guard) => guard.lock(),
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner().lock(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let state = Arc::clone(&self.state);
                let _ = thread::Builder::new()
                    .name("mail-web-lock-cleanup".into())
                    .spawn(move || {
                        state.lock().unwrap_or_else(|e| e.into_inner()).lock();
                    });
            }
        }
    }

    /// Cleanly locks local state, stops the accept loop, and joins its thread.
    pub fn shutdown(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.lock();
        }
        self.locked.store(true, Ordering::SeqCst);
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MailWebServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ServerContext {
    agent_settings: Arc<AtomicBool>,
    one_click: Mutex<Vec<robotou_mail::unsubscribe::Ticket>>,
    locals: Vec<std::sync::Weak<robotou_mail::offline::Local>>,
    port: u16,
    expected_host: String,
    expected_origin: String,
    token: String,
    state: Arc<Mutex<MailWebState>>,
    locked: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    keyring: Option<Arc<Keyring>>,
    session_generation: Option<u64>,
    language: Lang,
    active_conns: Arc<AtomicUsize>,
}

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener, ctx: Arc<ServerContext>, shutdown: Arc<AtomicBool>) {
    while !shutdown.load(Ordering::SeqCst) {
        // Release private URL targets on expiry or lock even if no more messages are opened.
        if let Ok(mut pending) = ctx.one_click.try_lock() {
            if ctx.locked.load(Ordering::SeqCst) {
                pending.clear();
            } else {
                pending.retain(|ticket| ticket.current());
            }
        }
        // Agent progression is server-owned: closing or hiding the browser must not pause a
        // provider stream between tool rounds or while it waits for confirmation.
        if let Ok(mut state) = ctx.state.try_lock() {
            if state.sync_keyring() && !state.is_locked() {
                state.poll_agent();
            }
        }
        match listener.accept() {
            Ok((mut stream, _peer)) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let acquired = ctx
                    .active_conns
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                        (n < MAX_CONCURRENT_CONNS).then_some(n + 1)
                    })
                    .is_ok();
                if !acquired {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let _ = HttpResponse::error(503, "too many concurrent connections")
                        .write_to(&mut stream);
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let _ = stream.set_nonblocking(true);
                    let mut drain = [0u8; 4096];
                    let _ = stream.read(&mut drain);
                    continue;
                }
                let guard = ConnGuard(Arc::clone(&ctx.active_conns));
                let ctx = Arc::clone(&ctx);
                let _ = thread::Builder::new()
                    .name("mail-web-conn".into())
                    .spawn(move || {
                        let _guard = guard;
                        let _ = handle_connection(stream, &ctx);
                    });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn query_param(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: String,
    extra_headers: Vec<(String, String)>,
    frame_policy: FramePolicy,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
enum FramePolicy {
    Deny,
    SameOrigin,
}

impl HttpResponse {
    fn json(status: u16, value: &Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason: status_reason(status),
            content_type: "application/json; charset=utf-8".into(),
            extra_headers: Vec::new(),
            frame_policy: FramePolicy::Deny,
            body,
        }
    }

    fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, &json!({ "error": message.into() }))
    }

    fn mutation_error(error: MailMutationError) -> Self {
        let message = error.to_string();
        if error.is_unknown_outcome() {
            Self::json(
                500,
                &json!({
                    "code": "mutation_outcome_unknown",
                    "error": message,
                }),
            )
        } else {
            Self::error(500, message)
        }
    }

    fn html(status: u16, html: String, csp: String, frame_policy: FramePolicy) -> Self {
        Self {
            status,
            reason: status_reason(status),
            content_type: "text/html; charset=utf-8".into(),
            extra_headers: vec![("Content-Security-Policy".into(), csp)],
            frame_policy,
            body: html.into_bytes(),
        }
    }

    fn bytes(
        status: u16,
        content_type: impl Into<String>,
        extra_headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        Self {
            status,
            reason: status_reason(status),
            content_type: content_type.into(),
            extra_headers,
            frame_policy: FramePolicy::Deny,
            body,
        }
    }

    fn write_to(&self, stream: &mut TcpStream) -> std::io::Result<()> {
        let xfo = match self.frame_policy {
            FramePolicy::Deny => "DENY",
            FramePolicy::SameOrigin => "SAMEORIGIN",
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\n\
             Content-Type: {}\r\n\
             Content-Length: {}\r\n\
             X-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\n\
             Cache-Control: no-store\r\n\
             X-DNS-Prefetch-Control: off\r\n\
             X-Frame-Options: {xfo}\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len()
        );
        for (k, v) in &self.extra_headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("Connection: close\r\n\r\n");
        stream.write_all(head.as_bytes())?;
        stream.write_all(&self.body)?;
        stream.flush()
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        423 => "Locked",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_http_request(stream: &TcpStream) -> Result<HttpRequest, HttpResponse> {
    // Strictly cap bytes read while parsing headers so an unterminated line without '\n'
    // cannot allocate unbounded memory.
    let mut reader = BufReader::new(stream.take((MAX_HEADER_BYTES + 1) as u64));
    let mut request_line = String::new();
    let mut total_header_bytes = 0usize;
    match reader.read_line(&mut request_line) {
        Ok(0) => return Err(HttpResponse::error(400, "empty request")),
        Ok(n) => total_header_bytes += n,
        Err(_) => return Err(HttpResponse::error(400, "failed to read request line")),
    }
    if total_header_bytes > MAX_HEADER_BYTES {
        return Err(HttpResponse::error(400, "request line too large"));
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpResponse::error(400, "missing HTTP method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| HttpResponse::error(400, "missing request target"))?;

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|_| HttpResponse::error(400, "failed to read headers"))?;
        total_header_bytes += n;
        if total_header_bytes > MAX_HEADER_BYTES {
            return Err(HttpResponse::error(400, "headers too large"));
        }
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    // Preserve any body bytes already prefetched into BufReader's internal buffer.
    let buffered_body_prefix = reader.buffer().to_vec();
    drop(reader);

    let content_length = headers
        .get("content-length")
        .map(|raw| {
            raw.parse::<usize>()
                .map_err(|_| HttpResponse::error(400, "invalid Content-Length"))
        })
        .transpose()?
        .unwrap_or(0);

    if content_length > MAX_BODY_BYTES {
        return Err(HttpResponse::error(413, "request body too large"));
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let mut body_reader = Cursor::new(buffered_body_prefix).chain(stream);
        body_reader
            .read_exact(&mut body)
            .map_err(|_| HttpResponse::error(400, "incomplete request body"))?;
    }

    let full_url = format!("http://127.0.0.1{target}");
    let parsed =
        Url::parse(&full_url).map_err(|_| HttpResponse::error(400, "malformed request target"))?;
    let path = parsed.path().to_string();
    let mut query = HashMap::new();
    for (k, v) in parsed.query_pairs() {
        query.insert(k.into_owned(), v.into_owned());
    }

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn validate_origin_and_host(req: &HttpRequest, ctx: &ServerContext) -> Result<(), HttpResponse> {
    let Some(host) = req.header("host") else {
        return Err(HttpResponse::error(403, "missing Host header"));
    };
    if !host.eq_ignore_ascii_case(&ctx.expected_host) {
        return Err(HttpResponse::error(
            403,
            format!("forbidden Host header: {host}"),
        ));
    }

    if let Some(origin) = req.header("origin") {
        if !origin.eq_ignore_ascii_case(&ctx.expected_origin) {
            return Err(HttpResponse::error(
                403,
                format!("forbidden Origin header: {origin}"),
            ));
        }
    }

    if let Some(fetch_site) = req.header("sec-fetch-site") {
        let lower = fetch_site.to_ascii_lowercase();
        if lower != "same-origin" && lower != "none" {
            return Err(HttpResponse::error(
                403,
                format!("forbidden Sec-Fetch-Site: {fetch_site}"),
            ));
        }
    }

    Ok(())
}

fn validate_token(req: &HttpRequest, ctx: &ServerContext) -> Result<(), HttpResponse> {
    let provided = req
        .header("x-robotou-token")
        .or_else(|| req.query_param("token"));
    match provided {
        Some(tok) if constant_time_eq(tok.as_bytes(), ctx.token.as_bytes()) => Ok(()),
        _ => Err(HttpResponse::error(401, "missing or invalid session token")),
    }
}

fn handle_connection(mut stream: TcpStream, ctx: &ServerContext) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;

    let req = match read_http_request(&stream) {
        Ok(r) => r,
        Err(resp) => return resp.write_to(&mut stream),
    };

    if let Err(resp) = validate_origin_and_host(&req, ctx) {
        return resp.write_to(&mut stream);
    }

    if req.method == "OPTIONS" {
        let resp = HttpResponse::bytes(204, "text/plain; charset=utf-8", Vec::new(), Vec::new());
        return resp.write_to(&mut stream);
    }

    // Browsers request the page icon without copying the app URL's session token.
    if req.method == "GET" && req.path == "/favicon.ico" {
        return favicon_response().write_to(&mut stream);
    }

    if let Err(resp) = validate_token(&req, ctx) {
        return resp.write_to(&mut stream);
    }

    // Explicit lock invalidates the shared generation before waiting for any in-flight backend
    // request that currently owns the Web state mutex.
    if req.method == "POST" && req.path == "/api/lock" {
        if ctx.shutdown.load(Ordering::SeqCst) {
            return HttpResponse::error(503, "mail web server is shutting down")
                .write_to(&mut stream);
        }
        if let (Some(keyring), Some(generation)) = (&ctx.keyring, ctx.session_generation) {
            if keyring.hold_generation(generation).is_none() {
                let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                state.lock();
                return HttpResponse::error(423, "mail session is no longer current")
                    .write_to(&mut stream);
            }
        }
        let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lock();
        ctx.locked.store(true, Ordering::SeqCst);
        return HttpResponse::json(200, &json!({ "ok": true, "locked": true }))
            .write_to(&mut stream);
    }

    if ctx.shutdown.load(Ordering::SeqCst) {
        return HttpResponse::error(503, "mail web server is shutting down").write_to(&mut stream);
    }

    if req.method == "POST" && req.path == "/api/local" {
        return local::handle(&req, ctx).write_to(&mut stream);
    }

    // Genuine activity admission must never queue behind mailbox I/O holding the state mutex.
    if req.method == "POST" && req.path == "/api/activity" {
        return handle_activity(&req, ctx).write_to(&mut stream);
    }

    if req.method == "GET" && req.path == "/api/agent/events" {
        return handle_agent_sse(&mut stream, &req, ctx);
    }

    // Follow shared generation changes before routing. The old token remains useful only for the
    // retained locked shell and its authenticated state response.
    {
        let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sync_keyring();
    }
    let retained_locked_route = matches!(
        (req.method.as_str(), req.path.as_str()),
        ("GET", "/app") | ("GET", "/") | ("GET", "/api/state") | ("POST", "/api/lock")
    );
    if ctx.locked.load(Ordering::SeqCst) && !retained_locked_route {
        return HttpResponse::error(423, "mail vault is locked; reopen from robotou to unlock")
            .write_to(&mut stream);
    }
    let mut resp = dispatch_request(&req, ctx);
    // A TUI/OTP lock may arrive while a backend call is running. Never return a late private
    // result from the invalidated generation (a remote mutation may nevertheless have completed).
    // `/api/state` is retained only so an already-locked shell can read a redacted snapshot; an
    // unlocked state request that finishes after generation invalidation must be redacted too.
    let generation_valid = match (&ctx.keyring, ctx.session_generation) {
        (Some(keyring), Some(generation)) => keyring.is_generation_unlocked(generation),
        _ => true,
    };
    if !generation_valid {
        let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lock();
        resp = if req.method == "GET" && req.path == "/api/state" {
            locked_state_response(&state)
        } else if !matches!(req.path.as_str(), "/app" | "/") {
            HttpResponse::json(
                423,
                &json!({
                    "code": "mutation_outcome_unknown",
                    "error": "mail vault locked while the request was running; mutation outcome may be unknown",
                }),
            )
        } else {
            resp
        };
    }
    resp.write_to(&mut stream)
}

fn favicon_response() -> HttpResponse {
    HttpResponse::bytes(
        200,
        "image/x-icon",
        Vec::new(),
        include_bytes!("../../../robotou-core/assets/robotou.ico").to_vec(),
    )
}

fn dispatch_request(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/app") | ("GET", "/") => serve_app_page(ctx.language),
        ("GET", "/api/state") => handle_state(req, ctx),
        ("GET", "/api/folders") => handle_folders(req, ctx),
        ("POST", "/api/activity") => handle_activity(req, ctx),
        ("POST", "/api/account/select") => handle_select_account(req, ctx),
        ("POST", "/api/lock") => handle_lock(ctx),
        ("POST", "/api/shutdown") => handle_shutdown(ctx),
        ("GET", "/api/messages") => handle_messages(req, ctx),
        ("GET", "/api/contacts") | ("POST", "/api/contacts") => handle_contacts(req, ctx),
        ("GET", "/api/signature") | ("POST", "/api/signature") => handle_signature(req, ctx),
        ("POST", "/api/search") => handle_search(req, ctx),
        ("GET", "/api/message") => handle_read_message(req, ctx),
        ("GET", "/api/message/html") => handle_message_html(req, ctx),
        ("GET", "/api/attachment") => handle_attachment(req, ctx),
        ("POST", "/api/export") => handle_export(req, ctx),
        ("POST", "/api/message/flags") => handle_flags(req, ctx),
        ("POST", "/api/message/move") => handle_move(req, ctx),
        ("POST", "/api/message/delete") => handle_delete(req, ctx),
        ("POST", "/api/draft/save") => handle_save_draft(req, ctx),
        ("POST", "/api/send") => handle_send_mail(req, ctx),
        ("POST", "/api/folder/create") => handle_folder_create(req, ctx),
        ("POST", "/api/folder/rename") => handle_folder_rename(req, ctx),
        ("POST", "/api/folder/delete") => handle_folder_delete(req, ctx),
        ("POST", "/api/folder/empty") => handle_folder_empty(req, ctx),
        ("GET", "/api/agent/snapshot") => handle_agent_snapshot(ctx),
        ("POST", "/api/agent/send") => handle_agent_send(req, ctx),
        ("POST", "/api/agent/target") => handle_agent_target(ctx),
        ("POST", "/api/agent/settings") => {
            // Only request the native dialog. No configuration crosses the web boundary.
            ctx.agent_settings.store(true, Ordering::Release);
            HttpResponse::json(200, &json!({"ok": true}))
        }
        ("POST", "/api/agent/approve") => handle_agent_approve(req, ctx),
        ("POST", "/api/agent/reject") => handle_agent_reject(req, ctx),
        ("POST", "/api/agent/cancel") => handle_agent_cancel(ctx),
        ("POST", "/api/agent/clear") => handle_agent_clear(ctx),
        _ => HttpResponse::error(
            404,
            format!("unknown endpoint: {} {}", req.method, req.path),
        ),
    }
}

fn serve_app_page(language: Lang) -> HttpResponse {
    let csp = "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
               img-src 'self' data:; connect-src 'self'; frame-src 'self'; \
               frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
        .to_string();
    HttpResponse::html(
        200,
        web_i18n::localized_page(SPA_HTML, language),
        csp,
        FramePolicy::Deny,
    )
}

fn parse_json_body<T: for<'de> Deserialize<'de>>(req: &HttpRequest) -> Result<T, HttpResponse> {
    serde_json::from_slice(&req.body)
        .map_err(|e| HttpResponse::error(400, format!("invalid JSON body: {e}")))
}

fn require_unlocked(state: &MailWebState) -> Result<(), HttpResponse> {
    if state.locked {
        Err(HttpResponse::error(
            423,
            "mail vault is locked; reopen from robotou to unlock",
        ))
    } else {
        Ok(())
    }
}

fn locked_state_response(state: &MailWebState) -> HttpResponse {
    HttpResponse::json(
        200,
        &json!({
            "locked": true,
            "accounts": [],
            "active_account": null,
            "active_folder": null,
            "folders": [],
            "unread_total": 0,
            "agent_available": false,
            "agent_error": null,
            "agent": null,
            "mutation_outcomes": state.agent_outcomes.as_ref().map(MutationOutcomeTracker::snapshot).unwrap_or_default(),
            "session_generation": state.session_generation,
            "idle_seconds": null,
            "idle_timeout_seconds": null,
            "idle_deferred": false,
            "idle_deferred_millis_remaining": null,
            "backend_released": state.backend_released
        }),
    )
}

fn handle_state(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    state.sync_keyring();
    state.poll_agent();
    if state.locked {
        return locked_state_response(&state);
    }

    let accounts = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        match backend.list_accounts() {
            Ok(a) => a,
            Err(err) => return HttpResponse::error(500, err),
        }
    };

    let active_account = if accounts.is_empty() {
        None
    } else {
        match state.resolve_account(req.query_param("account")) {
            Ok(a) => Some(a),
            Err(err) => return HttpResponse::error(400, err),
        }
    };

    let mut offline = false;
    let mut folders: Vec<MailFolderInfo> = if let Some(ref acct) = active_account {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        match backend.list_folders(acct) {
            Ok(f) => f,
            Err(_) if !ctx.locals.is_empty() => {
                offline = true;
                Vec::new()
            }
            Err(err) => return HttpResponse::error(500, err),
        }
    } else {
        Vec::new()
    };

    // A folder can overlap Inbox (e.g. All Mail). Only one Inbox per
    // account contributes to the badge. Unknown propagates through the sum.
    let shared = |address: &str| {
        ctx.locals
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|l| l.address().eq_ignore_ascii_case(address))
            .and_then(|l| l.sync_snapshot(None))
    };
    if let Some(acct) = active_account.as_deref() {
        let live = shared(acct);
        for folder in &mut folders {
            let key = (acct.to_ascii_lowercase(), folder.name.clone());
            if let Some(sync) = &live {
                folder.unread = sync.folder(&folder.name).and_then(|c| c.unread);
            } else if let Some(n) = folder.unread {
                state.unread_counts.insert(key, n);
            } else {
                folder.unread = state.unread_counts.get(&key).copied();
            }
        }
    }
    let mut unread_total = Some(0u64);
    let account_summaries: Vec<Value> = accounts.iter().map(|a| {
        let lower=a.address.to_ascii_lowercase();
        let unread=match shared(&a.address) {
            Some(sync)=>sync.folder("INBOX").and_then(|c|c.unread),
            None=>state.unread_counts.iter().find(|((addr,folder),_)|addr==&lower && folder.eq_ignore_ascii_case("INBOX")).map(|(_,n)| *n),
        };
        unread_total=unread_total.zip(unread).map(|(total,n)|total+u64::from(n));
        json!({
            "address":a.address,"display_name":a.display_name,
            "active":active_account.as_deref().is_some_and(|act|act.eq_ignore_ascii_case(&a.address)),
            "unread":unread
        })
    }).collect();
    state.sync_agent_context();

    HttpResponse::json(
        200,
        &json!({
            "locked": false,
            "accounts": account_summaries,
            "offline":offline,
            "active_account": active_account,
            "active_folder": state.active_folder,
            "folders": folders,
            "unread_total": unread_total,
            "agent_available": state.agent.is_some(),
            "agent_error": state.agent_error,
            "agent": state.agent_snapshot(),
            "event_seq": state.current_event_seq(),
            "session_generation": state.session_generation,
            "idle_seconds": state.keyring.as_ref().map(|keyring| keyring.idle().as_secs()),
            "idle_timeout_seconds": null,
            "idle_deferred": state.keyring.as_ref().is_some_and(|keyring| keyring.has_activity_lease()),
            "idle_deferred_millis_remaining": state.keyring.as_ref().and_then(|keyring| keyring.activity_lease_remaining()).map(|remaining| remaining.as_millis() as u64),
            "backend_released": state.backend_released
        }),
    )
}

fn handle_folders(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let account = match req.query_param("account").map(str::trim) {
        Some(account) if !account.is_empty() => account,
        _ => return HttpResponse::error(400, "missing account"),
    };
    let state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(response) = require_unlocked(&state) {
        return response;
    }
    let accounts = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        match backend.list_accounts() {
            Ok(accounts) => accounts,
            Err(error) => return HttpResponse::error(500, error),
        }
    };
    let Some(canonical) = accounts
        .iter()
        .find(|candidate| candidate.address.eq_ignore_ascii_case(account))
        .map(|candidate| candidate.address.clone())
    else {
        return HttpResponse::error(400, "unknown mail account");
    };
    let folders = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        match backend.list_folders(&canonical) {
            Ok(folders) => folders,
            Err(error) => return HttpResponse::error(500, error),
        }
    };
    HttpResponse::json(200, &json!({ "account": canonical, "folders": folders }))
}

#[derive(Deserialize)]
struct SelectAccountReq {
    account: String,
}

fn handle_select_account(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: SelectAccountReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let resolved = match state.resolve_account(Some(&body.account)) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        let _ = backend.set_active_account(&resolved);
    }
    state.active_folder = "INBOX".into();
    state.selected_uid = None;
    state.selected_subject = None;
    state.sync_agent_context();
    HttpResponse::json(
        200,
        &json!({
            "ok": true,
            "active_account": resolved,
            "active_folder": state.active_folder
        }),
    )
}

#[derive(Deserialize)]
struct ActivityReq {
    generation: u64,
}

fn handle_activity(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: ActivityReq = match parse_json_body(req) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let accepted = ctx.session_generation == Some(body.generation)
        && ctx
            .keyring
            .as_ref()
            .is_some_and(|keyring| keyring.touch_generation(body.generation));
    if !accepted {
        ctx.locked.store(true, Ordering::SeqCst);
        return HttpResponse::error(
            423,
            "mail session is locked or belongs to an old vault generation",
        );
    }
    HttpResponse::json(
        200,
        &json!({
            "ok": true,
            "generation": body.generation,
            "idle_seconds": ctx.keyring.as_ref().map(|keyring| keyring.idle().as_secs())
        }),
    )
}

fn handle_lock(ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    state.lock();
    ctx.locked.store(true, Ordering::SeqCst);
    HttpResponse::json(200, &json!({ "ok": true, "locked": true }))
}

fn handle_shutdown(ctx: &ServerContext) -> HttpResponse {
    ctx.shutdown.store(true, Ordering::SeqCst);
    HttpResponse::json(200, &json!({ "ok": true }))
}

#[derive(Deserialize)]
struct SignatureChange {
    account: String,
    signature: String,
}

fn handle_contacts(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Edit {
        account: String,
        change: robotou_mail::contacts::Change,
    }
    let (account, change) = if req.method == "POST" {
        let edit: Edit = match parse_json_body(req) {
            Ok(edit) => edit,
            Err(response) => return response,
        };
        (edit.account, Some(edit.change))
    } else {
        (
            req.query_param("account").unwrap_or_default().to_owned(),
            None,
        )
    };
    let book = {
        let state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_locked() || !outbound_generation_valid(ctx) {
            return HttpResponse::error(423, "mail session is locked");
        }
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        backend.contacts(&account)
    };
    let Some(book) = book else {
        return HttpResponse::error(400, "unknown mail account");
    };
    let snapshot = match change {
        Some(edit) => book.change(edit),
        None => book.snapshot(),
    };
    match snapshot {
        Some(data) => HttpResponse::json(200, &json!(&*data)),
        None => HttpResponse::error(400, "contacts unavailable or invalid contact"),
    }
}

fn handle_signature(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let change: Option<SignatureChange> = if req.method == "POST" {
        match parse_json_body(req) {
            Ok(body) => Some(body),
            Err(response) => return response,
        }
    } else {
        None
    };
    let (account, replace) = match &change {
        Some(body) => (body.account.as_str(), Some(body.signature.as_str())),
        None => (req.query_param("account").unwrap_or_default(), None),
    };
    if account.trim().is_empty()
        || replace
            .is_some_and(|s| s.chars().count() > crate::signature::MAX_CHARS || s.contains('\0'))
    {
        return HttpResponse::error(400, "invalid signature or account");
    }
    // A compose account may differ from the reader and Agent targets.
    let state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if state.is_locked() || !outbound_generation_valid(ctx) {
        return HttpResponse::error(423, "mail session is locked");
    }
    match backend.signature(account, replace) {
        Ok(value) => HttpResponse::json(200, &json!({"signature": value})),
        Err(_) => HttpResponse::error(500, "mail signature unavailable"),
    }
}

fn handle_messages(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let folder = req
        .query_param("folder")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("INBOX")
        .to_string();
    let limit = req
        .query_param("limit")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .clamp(1, MAX_PAGE_LIMIT);
    let threaded = req
        .query_param("threaded")
        .is_some_and(|v| matches!(v, "1" | "true" | "yes"));

    // A continuous list may link replies across page boundaries. Supply
    // normalized subjects without sending a second copy of every preview.
    let thread_subjects = |messages: &[robotou_mail::Summary]| {
        (req.query_param("threaded") == Some("keys")).then(|| {
            messages
                .iter()
                .map(|m| robotou_mail::thread::normalize_subject(&m.subject))
                .collect::<Vec<_>>()
        })
    };

    // History must never consume new-mail notifications, update the
    // unread badge, or retarget the active reader/Agent on a late request.
    if req.query_param("before").is_some() || req.query_param("uid_validity").is_some() {
        let positive = |key| req.query_param(key)?.parse::<u32>().ok().filter(|&v| v > 0);
        let (Some(account), Some(before), Some(epoch)) = (
            req.query_param("account").filter(|a| !a.trim().is_empty()),
            positive("before"),
            positive("uid_validity"),
        ) else {
            return HttpResponse::error(400, "invalid mail history cursor");
        };
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_locked() || !outbound_generation_valid(ctx) {
            return HttpResponse::error(423, "mail session is locked");
        }
        let page = match backend.older_messages(account, &folder, epoch, before) {
            Ok(page) => page,
            Err(e) if e == robotou_mail::MailError::MailboxChanged.to_string() => {
                return HttpResponse::error(409, "mailbox identity changed")
            }
            Err(e) => return HttpResponse::error(500, e),
        };
        let threads = threaded.then(|| group_threads(&page.messages));
        return HttpResponse::json(
            200,
            &json!({
                "account": page.account, "folder": page.folder, "uid_validity": page.uid_validity,
                "messages": page.messages, "threads": threads, "total": page.total,
                "thread_subjects": thread_subjects(&page.messages),
                "more": page.truncated,
            }),
        );
    }

    let account = match state.resolve_account(req.query_param("account")) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let page_res = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        backend.list_messages(&account, &folder, limit)
    };
    let page = match page_res {
        Ok(p) => p,
        Err(err) => return HttpResponse::error(500, err),
    };

    // The outcome checker is a side view: never switch the main mailbox,
    // retarget the Agent, or consume new-mail notifications while checking.
    if req.query_param("review") == Some("1") {
        return HttpResponse::json(
            200,
            &json!({
                "account": page.account, "folder": page.folder,
                "uid_validity": page.uid_validity, "messages": page.messages, "total": page.total
            }),
        );
    }
    state.active_account = Some(account.clone());
    state.active_folder = folder.clone();
    state.sync_agent_context();

    let key = (account.to_ascii_lowercase(), folder.clone());
    let new_unread: Vec<Value> = match state.known_uids.get(&key) {
        Some(&(epoch, highest)) if epoch == page.uid_validity => page
            .messages
            .iter()
            .filter(|m| !m.seen && m.uid > highest)
            .map(|m| json!({"uid": m.uid}))
            .collect(),
        _ => Vec::new(),
    };
    let highest = page
        .messages
        .iter()
        .map(|m| m.uid)
        .max()
        .unwrap_or_default();
    let previous = state
        .known_uids
        .get(&key)
        .filter(|(epoch, _)| *epoch == page.uid_validity)
        .map_or(0, |(_, uid)| *uid);
    state
        .known_uids
        .insert(key.clone(), (page.uid_validity, highest.max(previous)));

    let shared = ctx
        .locals
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .find(|l| l.address().eq_ignore_ascii_case(&account))
        .and_then(|l| l.sync_snapshot(None));
    let unread_count = match shared {
        Some(ref s) => s
            .folder(&folder)
            .filter(|c| c.epoch == page.uid_validity && c.total == page.total)
            .and_then(|c| c.unread),
        None if page.messages.len() == page.total as usize => {
            Some(page.messages.iter().filter(|m| !m.seen).count() as u32)
        }
        None => None,
    };
    if let Some(n) = unread_count {
        state.unread_counts.insert(key, n);
    } else {
        state.unread_counts.remove(&key);
    }

    let threads = if threaded {
        Some(group_threads(&page.messages))
    } else {
        None
    };

    HttpResponse::json(
        200,
        &json!({
            "account": page.account,
            "folder": page.folder,
            "total": page.total,
            "uid_validity": page.uid_validity,
            "unread_count": unread_count,
            "thread_subjects": thread_subjects(&page.messages),
            "more": page.total as usize > page.messages.len(),
            "messages": page.messages,
            "threads": threads,
            "new_unread": new_unread
        }),
    )
}

#[derive(Deserialize)]
struct SearchReq {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    query: String,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    unread_only: bool,
    #[serde(default)]
    starred_only: bool,
    #[serde(default)]
    has_attachment: bool,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    threaded: bool,
    #[serde(default)]
    scope: Option<String>,
}

fn handle_search(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: SearchReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = body
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();
    let limit = body
        .limit
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .clamp(1, MAX_PAGE_LIMIT);

    let filter = SearchFilter {
        query: body.query,
        from: body.from.filter(|s| !s.trim().is_empty()),
        subject: body.subject.filter(|s| !s.trim().is_empty()),
        unread_only: body.unread_only,
        starred_only: body.starred_only,
        has_attachment: body.has_attachment,
    };

    let all_folders = body.scope.as_deref() == Some("all");
    let backend = Arc::clone(&state.backend);
    drop(state);
    let mut backend = backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    if all_folders {
        let folders = match backend.list_folders(&account) {
            Ok(folders) => folders,
            Err(error) => return HttpResponse::error(500, error),
        };
        let folder_count = folders.len();
        let mut total = 0u32;
        let mut messages = Vec::new();
        let mut truncated = folder_count > 50;
        let mut approximate = folder_count > 50;
        let deadline = Instant::now() + Duration::from_secs(10);
        for candidate in folders.into_iter().take(50) {
            if Instant::now() >= deadline {
                truncated = true;
                approximate = true;
                break;
            }
            if !outbound_generation_valid(ctx) {
                return HttpResponse::error(423, "mail session locked during search");
            }
            let page = match backend.search_messages(&account, &candidate.name, &filter, limit) {
                Ok(page) => page,
                Err(error) => return HttpResponse::error(500, error),
            };
            total = total.saturating_add(page.total);
            approximate |= page.truncated;
            truncated |= page.truncated || page.total as usize > page.messages.len();
            for message in page.messages {
                let mut value = serde_json::to_value(message).unwrap_or_else(|_| json!({}));
                if let Some(object) = value.as_object_mut() {
                    object.insert("folder".into(), json!(page.folder));
                    object.insert("folder_shown".into(), json!(candidate.shown));
                    object.insert("uid_validity".into(), json!(page.uid_validity));
                }
                messages.push(value);
            }
        }
        // UIDs are mailbox-local. Stable sorting preserves folder and server order on ties.
        messages.sort_by_key(|message| std::cmp::Reverse(message["date"].as_i64().unwrap_or(0)));
        truncated |= messages.len() > limit as usize;
        messages.truncate(limit as usize);
        return HttpResponse::json(
            200,
            &json!({
                "account": account,
                "folder": folder,
                "scope": "all",
                "total": total,
                "uid_validity": null,
                "messages": messages,
                "threads": null,
                "truncated": truncated,
                "approximate": approximate
            }),
        );
    }

    let page = match backend.search_messages(&account, &folder, &filter, limit) {
        Ok(page) => page,
        Err(error) => return HttpResponse::error(500, error),
    };
    let threads = body.threaded.then(|| group_threads(&page.messages));
    HttpResponse::json(
        200,
        &json!({
            "account": page.account,
            "folder": page.folder,
            "scope": "folder",
            "total": page.total,
            "uid_validity": page.uid_validity,
            "truncated": page.truncated || page.total as usize > page.messages.len(),
            "approximate": page.truncated,
            "messages": page.messages,
            "threads": threads
        }),
    )
}

fn expected_uid_validity(req: &HttpRequest) -> Result<Option<u32>, HttpResponse> {
    match req.query_param("uid_validity") {
        None => Ok(None),
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|value| *value > 0)
            .map(Some)
            .ok_or_else(|| {
                HttpResponse::error(
                    400,
                    "uid_validity query parameter must be a positive integer",
                )
            }),
    }
}

fn check_uid_validity(
    backend: &mut dyn MailBackend,
    account: &str,
    folder: &str,
    expected: Option<u32>,
) -> Result<(), HttpResponse> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let current = backend
        .folder_uid_validity(account, folder)
        .map_err(|err| HttpResponse::error(500, err))?;
    if current == Some(expected) {
        Ok(())
    } else {
        Err(HttpResponse::error(
            409,
            "mailbox identity changed; refresh before reading this message",
        ))
    }
}

fn handle_read_message(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(req.query_param("account")) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = req
        .query_param("folder")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();
    let Some(uid) = req
        .query_param("uid")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&u| u > 0)
    else {
        return HttpResponse::error(400, "uid query parameter must be a positive integer");
    };
    let expected_uid_validity = match expected_uid_validity(req) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let (detail, has_html, unsubscribe, one_click, invitation, categories) = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        if let Err(response) =
            check_uid_validity(&mut *backend, &account, &folder, expected_uid_validity)
        {
            return response;
        }
        let detail = match backend.read_message(&account, &folder, uid) {
            Ok(d) => d,
            Err(err) => return HttpResponse::error(500, err),
        };
        if req.query_param("review") == Some("1") {
            // BODY.PEEK only, plain text. Do not change selection, fetch rich
            // content, or make the reviewed message the Agent's new target.
            return HttpResponse::json(200, &json!(detail));
        }
        let raw = backend
            .read_raw_message(&account, &folder, uid)
            .ok()
            .flatten();
        let has_html = raw.as_deref().and_then(page::html).is_some();
        let unsubscribe = raw
            .as_deref()
            .map(robotou_mail::unsubscribe::offers)
            .unwrap_or_default();
        let one_click = raw.as_deref().and_then(|bytes| {
            let local = ctx
                .locals
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .find(|l| l.address() == account)?;
            let id = robotou_mail::offline::Identity {
                folder: folder.clone(),
                uid,
                epoch: expected_uid_validity.unwrap_or_default(),
            };
            let mut preview = local.one_click(&id, bytes)?;
            if let Some(ticket) = preview.ticket.take() {
                let mut pending = ctx.one_click.lock().ok()?;
                pending.retain(|t| t.current());
                if pending.len() >= 16 {
                    pending.remove(0);
                }
                pending.push(ticket);
            }
            Some(preview)
        });
        let invitation = raw.as_deref().and_then(|bytes| {
            let local = ctx
                .locals
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .find(|l| l.address() == account)?;
            local.invitation(bytes)
        });
        let categories = raw.as_deref().and_then(|bytes| {
            expected_uid_validity.filter(|v| *v != 0)?;
            let local = ctx
                .locals
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .find(|l| l.address() == account)?;
            local.categories_for(
                &robotou_mail::offline::Identity {
                    folder: folder.clone(),
                    epoch: expected_uid_validity?,
                    uid,
                },
                bytes,
                None,
            )
        });
        (
            detail,
            has_html,
            unsubscribe,
            one_click,
            invitation,
            categories,
        )
    };

    if state.active_account.as_deref() == Some(account.as_str()) && state.active_folder == folder {
        state.selected_uid = Some(uid);
        state.selected_subject = Some(detail.subject.clone());
        state.sync_agent_context();
    }

    let mut payload = serde_json::to_value(&detail).unwrap_or_else(|_| json!({}));
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("has_html".into(), json!(has_html));
        if let Some(categories) = categories {
            obj.insert("categories".into(), json!(categories));
        }
        if let Some(invitation) = invitation {
            obj.insert("invitation".into(), json!(invitation));
        }
        if let Some(preview) = one_click {
            obj.insert("one_click".into(), json!(preview));
        }
        if !unsubscribe.is_empty() {
            obj.insert("unsubscribe".into(), json!(unsubscribe));
        }
    }
    HttpResponse::json(200, &payload)
}

fn handle_message_html(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(req.query_param("account")) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = req
        .query_param("folder")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();
    let Some(uid) = req
        .query_param("uid")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&u| u > 0)
    else {
        return HttpResponse::error(400, "uid query parameter must be a positive integer");
    };
    let pictures = req
        .query_param("pictures")
        .is_some_and(|v| matches!(v, "1" | "true"));
    let expected_uid_validity = match expected_uid_validity(req) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let raw_opt = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        if let Err(response) =
            check_uid_validity(&mut *backend, &account, &folder, expected_uid_validity)
        {
            return response;
        }
        match backend.read_raw_message(&account, &folder, uid) {
            Ok(raw) => raw,
            Err(err) => return HttpResponse::error(500, err),
        }
    };

    let Some(raw) = raw_opt else {
        return HttpResponse::error(404, "raw HTML body not available for this message");
    };
    let Some(html) = page::html(&raw) else {
        return HttpResponse::error(404, "message does not contain an HTML part");
    };

    let img_src = if pictures {
        "data: https: http:"
    } else {
        "data:"
    };
    let csp = format!(
        "default-src 'none'; style-src 'unsafe-inline'; img-src {img_src}; \
         form-action 'none'; frame-ancestors 'self'; \
         sandbox allow-popups allow-popups-to-escape-sandbox"
    );
    let document = format!("<!DOCTYPE html><meta charset=\"utf-8\"><base target=\"_blank\">{html}");
    HttpResponse::html(200, document, csp, FramePolicy::SameOrigin)
}

fn handle_attachment(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(req.query_param("account")) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = req
        .query_param("folder")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();
    let Some(uid) = req
        .query_param("uid")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&u| u > 0)
    else {
        return HttpResponse::error(400, "uid query parameter must be a positive integer");
    };
    let Some(index) = req
        .query_param("index")
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return HttpResponse::error(400, "index query parameter must be a non-negative integer");
    };
    let expected_uid_validity = match expected_uid_validity(req) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let raw_opt = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        if let Err(response) =
            check_uid_validity(&mut *backend, &account, &folder, expected_uid_validity)
        {
            return response;
        }
        match backend.read_raw_message(&account, &folder, uid) {
            Ok(raw) => raw,
            Err(err) => return HttpResponse::error(500, err),
        }
    };
    let Some(raw) = raw_opt else {
        return HttpResponse::error(404, "raw message not available for attachment download");
    };
    let parsed = robotou_mail::message::parse(&raw);
    let Some(bytes) = robotou_mail::message::attachment(&raw, index) else {
        return HttpResponse::error(404, format!("attachment index {index} not found"));
    };
    let name = parsed
        .attachments
        .get(index)
        .map(|a| sanitize_filename(&a.name))
        .unwrap_or_else(|| format!("attachment-{}", index + 1));

    HttpResponse::bytes(
        200,
        "application/octet-stream",
        vec![(
            "Content-Disposition".into(),
            format!("attachment; filename=\"{name}\""),
        )],
        bytes,
    )
}

#[derive(Deserialize)]
struct ExportTarget {
    account: String,
    folder: String,
    uid_validity: u32,
    uid: u32,
}

#[derive(Deserialize)]
struct ExportReq {
    messages: Vec<ExportTarget>,
}

fn export_filename(raw: &[u8], extension: &str) -> String {
    let message = robotou_mail::message::parse(raw);
    let stem = sanitize_filename(&format!("{}-{}", message.date, message.subject));
    format!("{stem}.{extension}")
}

fn handle_export(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: ExportReq = match parse_json_body(req) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.messages.is_empty() || body.messages.len() > MAX_PAGE_LIMIT as usize {
        return HttpResponse::error(400, "messages must contain between 1 and 200 entries");
    }
    if body.messages.iter().any(|target| {
        target.uid == 0
            || target.uid_validity == 0
            || target.account.trim().is_empty()
            || target.folder.trim().is_empty()
    }) {
        return HttpResponse::error(
            400,
            "every export target needs account, folder, uid_validity, and positive uid",
        );
    }
    let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
    if let Err(response) = require_unlocked(&state) {
        return response;
    }
    let mut raws = Vec::with_capacity(body.messages.len());
    {
        let mut backend = state
            .backend
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        for target in &body.messages {
            if !outbound_generation_valid(ctx) {
                return HttpResponse::error(423, "mail session locked during export");
            }
            if let Err(response) = check_uid_validity(
                &mut *backend,
                target.account.trim(),
                target.folder.trim(),
                Some(target.uid_validity),
            ) {
                return response;
            }
            if !outbound_generation_valid(ctx) {
                return HttpResponse::error(423, "mail session locked during export");
            }
            match backend.read_raw_message(target.account.trim(), target.folder.trim(), target.uid)
            {
                Ok(Some(raw)) => raws.push(raw),
                Ok(None) => {
                    return HttpResponse::error(404, "raw message is not available for export")
                }
                Err(error) => return HttpResponse::error(500, error),
            }
        }
    }
    if raws.len() == 1 {
        let raw = raws.pop().expect("one raw message");
        let filename = export_filename(&raw, "eml");
        return HttpResponse::bytes(
            200,
            "message/rfc822",
            vec![(
                "Content-Disposition".into(),
                format!("attachment; filename=\"{filename}\""),
            )],
            raw,
        );
    }
    let mut mbox = Vec::new();
    for raw in raws {
        append_mbox_message(&mut mbox, &raw);
    }
    HttpResponse::bytes(
        200,
        "application/mbox",
        vec![(
            "Content-Disposition".into(),
            "attachment; filename=\"robotou-mail.mbox\"".into(),
        )],
        mbox,
    )
}

pub(crate) fn append_mbox_message(mbox: &mut Vec<u8>, raw: &[u8]) {
    mbox.extend_from_slice(b"From robotou@localhost Thu Jan 01 00:00:00 1970\r\n");
    append_mboxrd_message(mbox, raw);
    if !raw.ends_with(b"\n") {
        mbox.extend_from_slice(b"\r\n");
    }
    mbox.extend_from_slice(b"\r\n");
}

fn append_mboxrd_message(out: &mut Vec<u8>, raw: &[u8]) {
    let mut start = 0;
    while start < raw.len() {
        let end = raw[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(raw.len(), |offset| start + offset + 1);
        let line = &raw[start..end];
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        let from_offset = content.iter().take_while(|byte| **byte == b'>').count();
        if content[from_offset..].starts_with(b"From ") {
            out.push(b'>');
        }
        out.extend_from_slice(line);
        start = end;
    }
}

#[derive(Deserialize)]
struct FlagsReq {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    uids: Vec<u32>,
    #[serde(default)]
    read: Option<bool>,
    #[serde(default)]
    starred: Option<bool>,
    #[serde(default)]
    uid_validity: Option<u32>,
}

fn handle_flags(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: FlagsReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if body.uids.is_empty() {
        return HttpResponse::error(400, "uids must not be empty");
    }
    if body.read.is_none() && body.starred.is_none() {
        return HttpResponse::error(400, "specify read and/or starred");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = body
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();

    let action = MailMutation::SetFlags {
        account,
        folder,
        uids: body.uids,
        read: body.read,
        starred: body.starred,
        uid_validity: body.uid_validity,
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.execute_mutation_outcome(&action) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct MoveReq {
    spam: Option<bool>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    from_folder: Option<String>,
    to_folder: String,
    uids: Vec<u32>,
    #[serde(default)]
    uid_validity: Option<u32>,
}

fn handle_move(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: MoveReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if body.uids.is_empty() {
        return HttpResponse::error(400, "uids must not be empty");
    }
    let to_folder = body.to_folder.trim().to_string();
    if to_folder.is_empty() {
        return HttpResponse::error(400, "to_folder must not be empty");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let from_folder = body
        .from_folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();

    if body.spam.is_some()
        && (body.uid_validity.unwrap_or_default() == 0
            || body.uids.contains(&0)
            || body.uids.len() > 1000)
    {
        return HttpResponse::error(400, "invalid message selection");
    }
    let action = MailMutation::MoveMessages {
        spam: body.spam,
        account,
        from_folder,
        to_folder,
        uids: body.uids,
        uid_validity: body.uid_validity,
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.execute_mutation_outcome(&action) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct DeleteReq {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    uids: Vec<u32>,
    #[serde(default)]
    permanent: bool,
    #[serde(default)]
    uid_validity: Option<u32>,
}

fn handle_delete(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: DeleteReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if body.uids.is_empty() {
        return HttpResponse::error(400, "uids must not be empty");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = body
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.active_folder)
        .to_string();

    let action = MailMutation::DeleteMessages {
        account,
        folder,
        uids: body.uids,
        permanent: body.permanent,
        uid_validity: body.uid_validity,
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.execute_mutation_outcome(&action) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct UploadAttachment {
    name: String,
    data_base64: String,
    #[serde(default)]
    mime: Option<String>,
}

#[derive(Deserialize)]
struct SaveDraftReq {
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    in_reply_to: Option<String>,
    #[serde(default)]
    references: Vec<String>,
    #[serde(default)]
    replace_uid: Option<u32>,
    #[serde(default)]
    uid_validity: Option<u32>,
    #[serde(default)]
    attachments: Vec<UploadAttachment>,
}

struct PreparedAttachments {
    _tempdir: Option<tempfile::TempDir>,
    paths: Vec<PathBuf>,
    inline: Vec<AttachmentData>,
}

fn split_upload_attachments(uploads: &[UploadAttachment]) -> Result<PreparedAttachments, String> {
    let mut file_uploads = Vec::new();
    let mut inline = Vec::new();
    for item in uploads {
        if let Some(mime) = item
            .mime
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            let bytes = decode_base64(&item.data_base64)
                .map_err(|e| format!("invalid base64 for attachment '{}': {e}", item.name))?;
            inline.push(AttachmentData {
                name: sanitize_filename(&item.name),
                mime: mime.to_string(),
                bytes,
            });
        } else {
            file_uploads.push(item);
        }
    }
    let (tempdir, paths) = materialize_attachments(&file_uploads)?;
    Ok(PreparedAttachments {
        _tempdir: tempdir,
        paths,
        inline,
    })
}

fn handle_save_draft(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: SaveDraftReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let folder = body
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Drafts")
        .to_string();

    let prepared = match split_upload_attachments(&body.attachments) {
        Ok(p) => p,
        Err(err) => return HttpResponse::error(400, err),
    };

    let action = MailMutation::SaveDraft {
        account,
        folder,
        to: body.to,
        cc: body.cc,
        bcc: body.bcc,
        subject: body.subject,
        body: body.body,
        in_reply_to: body.in_reply_to.filter(|s| !s.trim().is_empty()),
        references: body.references,
        replace_uid: body.replace_uid,
        uid_validity: body.uid_validity,
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.save_draft_with_attachments_outcome(&action, &prepared.paths, &prepared.inline) {
        Ok(saved) => HttpResponse::json(
            200,
            &json!({
                "ok": true,
                "message": saved.message,
                "folder": saved.folder,
                "uid_validity": saved.uid_validity,
                "uid": saved.uid
            }),
        ),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct SendMailReq {
    due: Option<robotou_mail::scheduler::Due>,
    #[serde(default)]
    send_now: bool,
    #[serde(default)]
    account: Option<String>,
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    in_reply_to: Option<String>,
    #[serde(default)]
    references: Vec<String>,
    #[serde(default)]
    attachments: Vec<UploadAttachment>,
}

fn handle_send_mail(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: SendMailReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let draft_check = Draft {
        to: body.to.clone(),
        cc: body.cc.clone(),
        bcc: body.bcc.clone(),
        subject: body.subject.clone(),
        body: body.body.clone(),
        attachments: Vec::new(),
        inline_attachments: Vec::new(),
        in_reply_to: body.in_reply_to.clone(),
        references: body.references.clone(),
    };
    if let Err(err) = draft_check.recipients() {
        return HttpResponse::error(400, err.to_string());
    }

    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };

    if body.due.is_some() || !cfg!(test) || !ctx.locals.is_empty() {
        let mut draft = draft_check;
        draft.in_reply_to = draft.in_reply_to.filter(|id| !id.trim().is_empty());
        for upload in body.attachments {
            let Ok(bytes) = decode_base64(&upload.data_base64) else {
                return HttpResponse::error(400, "invalid attachment");
            };
            draft.inline_attachments.push(AttachmentData {
                name: sanitize_filename(&upload.name),
                mime: upload.mime.unwrap_or_default(),
                bytes,
            });
        }
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(423, "mail session locked");
        }
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(due) = body.due {
            if body.send_now {
                return HttpResponse::error(400, "conflicting send modes");
            }
            return match backend.schedule_web(&account, &draft, due) {
                Some(id) => HttpResponse::json(200, &json!({"ok":true,"scheduled":id})),
                None => HttpResponse::error(409, "outbox unavailable"),
            };
        }
        return match backend.queue_web(&account, &draft, body.send_now) {
            Some(status) => HttpResponse::json(200, &json!({"ok":true,"queued":status})),
            None => HttpResponse::error(409, "outbox unavailable"),
        };
    }

    let prepared = match split_upload_attachments(&body.attachments) {
        Ok(p) => p,
        Err(err) => return HttpResponse::error(400, err),
    };

    let action = MailMutation::SendMessage {
        account,
        to: body.to,
        cc: body.cc,
        bcc: body.bcc,
        subject: body.subject,
        body: body.body,
        in_reply_to: body.in_reply_to.filter(|s| !s.trim().is_empty()),
        references: body.references,
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.execute_mutation_with_all_attachments_result(
        &action,
        &prepared.paths,
        &prepared.inline,
    ) {
        Ok(result) => HttpResponse::json(
            200,
            &json!({
                "ok": true,
                "message": result.message,
                "copy_outcome": result.copy_outcome,
            }),
        ),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct FolderNameReq {
    #[serde(default)]
    account: Option<String>,
    name: String,
}

fn protected_folder(
    backend: &mut dyn MailBackend,
    account: &str,
    name: &str,
) -> Result<bool, String> {
    Ok(backend.list_folders(account)?.iter().any(|folder| {
        folder.name.eq_ignore_ascii_case(name)
            && (folder.role.as_deref() == Some("inbox")
                || (folder.special_use
                    && matches!(folder.role.as_deref(), Some("sent" | "drafts" | "trash"))))
    }))
}

fn handle_folder_create(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: FolderNameReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return HttpResponse::error(400, "folder name must not be empty");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(test)]
    wait_on_test_hook(&FOLDER_CREATE_DISPATCH_HOOK, &ctx.token);
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.execute_mutation_outcome(&MailMutation::CreateFolder { account, name }) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct FolderRenameReq {
    #[serde(default)]
    account: Option<String>,
    from: String,
    to: String,
}

fn handle_folder_rename(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: FolderRenameReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let from = body.from.trim().to_string();
    let to = body.to.trim().to_string();
    if from.is_empty() || to.is_empty() {
        return HttpResponse::error(400, "from and to folder names must not be empty");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let active_was_renamed = state.active_folder == from;
    let result = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        match protected_folder(&mut *backend, &account, &from) {
            Ok(true) => return HttpResponse::error(400, "special-use folders cannot be renamed"),
            Ok(false) => {}
            Err(error) => return HttpResponse::error(500, error),
        }
        backend.execute_mutation_outcome(&MailMutation::RenameFolder {
            account,
            from,
            to: to.clone(),
        })
    };
    match result {
        Ok(message) => {
            if active_was_renamed {
                state.active_folder = to;
                state.selected_uid = None;
                state.selected_subject = None;
                state.sync_agent_context();
            }
            HttpResponse::json(200, &json!({ "ok": true, "message": message }))
        }
        Err(err) => HttpResponse::mutation_error(err),
    }
}

fn handle_folder_delete(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: FolderNameReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return HttpResponse::error(400, "folder name must not be empty");
    }
    if name.eq_ignore_ascii_case("INBOX") {
        return HttpResponse::error(400, "INBOX cannot be deleted");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let active_was_deleted = state.active_folder == name;
    let result = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !outbound_generation_valid(ctx) {
            return HttpResponse::error(
                423,
                "mail session generation changed before backend dispatch",
            );
        }
        match protected_folder(&mut *backend, &account, &name) {
            Ok(true) => return HttpResponse::error(400, "special-use folders cannot be deleted"),
            Ok(false) => {}
            Err(error) => return HttpResponse::error(500, error),
        }
        backend.execute_mutation_outcome(&MailMutation::DeleteFolder { account, name })
    };
    match result {
        Ok(message) => {
            if active_was_deleted {
                state.active_folder = "INBOX".into();
                state.selected_uid = None;
                state.selected_subject = None;
                state.sync_agent_context();
            }
            HttpResponse::json(200, &json!({ "ok": true, "message": message }))
        }
        Err(err) => HttpResponse::mutation_error(err),
    }
}

#[derive(Deserialize)]
struct FolderEmptyReq {
    #[serde(default)]
    account: Option<String>,
    folder: String,
}

fn handle_folder_empty(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: FolderEmptyReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let folder = body.folder.trim().to_string();
    if folder.is_empty() {
        return HttpResponse::error(400, "folder must not be empty");
    }
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let account = match state.resolve_account(body.account.as_deref()) {
        Ok(a) => a,
        Err(err) => return HttpResponse::error(400, err),
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    if !outbound_generation_valid(ctx) {
        return HttpResponse::error(
            423,
            "mail session generation changed before backend dispatch",
        );
    }
    match backend.execute_mutation_outcome(&MailMutation::EmptyFolder { account, folder }) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::mutation_error(err),
    }
}

fn handle_agent_snapshot(ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    state.poll_agent();
    HttpResponse::json(
        200,
        &json!({
            "available": state.agent.is_some(),
            "error": state.agent_error,
            "snapshot": state.agent_snapshot(),
            "event_seq": state.current_event_seq()
        }),
    )
}

#[derive(Deserialize)]
struct AgentSendReq {
    text: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    uid: Option<u32>,
    #[serde(default)]
    subject: Option<String>,
}

fn handle_agent_send(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: AgentSendReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    state.poll_agent();
    if let Some(acct) = body.account.filter(|s| !s.trim().is_empty()) {
        state.active_account = Some(acct);
    }
    if let Some(folder) = body.folder.filter(|s| !s.trim().is_empty()) {
        state.active_folder = folder;
    }
    state.selected_uid = body.uid;
    state.selected_subject = body.subject;
    state.sync_agent_context();

    let Some(agent) = &mut state.agent else {
        return HttpResponse::error(
            503,
            state
                .agent_error
                .clone()
                .unwrap_or_else(|| "mail agent is not configured".into()),
        );
    };
    if let Err(err) = agent.send_user_message(body.text) {
        return HttpResponse::error(400, err);
    }
    HttpResponse::json(
        200,
        &json!({
            "ok": true,
            "snapshot": state.agent_snapshot(),
            "event_seq": state.current_event_seq()
        }),
    )
}

fn handle_agent_target(ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    state.sync_agent_context();
    let result = match &mut state.agent {
        Some(agent) => agent.use_current_context_as_target(),
        None => return HttpResponse::error(503, "mail agent is not configured"),
    };
    match result {
        Ok(()) => HttpResponse::json(
            200,
            &json!({
                "ok": true,
                "snapshot": state.agent_snapshot(),
                "event_seq": state.current_event_seq()
            }),
        ),
        Err(err) => HttpResponse::error(409, err),
    }
}

#[derive(Deserialize)]
struct AgentApproveReq {
    action_id: String,
}

fn handle_agent_approve(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: AgentApproveReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    state.poll_agent();
    let res = match &mut state.agent {
        Some(agent) => agent.approve(&body.action_id),
        None => return HttpResponse::error(503, "mail agent is not configured"),
    };
    match res {
        Ok(events) => {
            let stamped = state.record_agent_events(events.clone());
            let _ = stamped;
            HttpResponse::json(
                200,
                &json!({
                    "ok": true,
                    "events": events,
                    "snapshot": state.agent_snapshot(),
                    "event_seq": state.current_event_seq()
                }),
            )
        }
        Err(err) => HttpResponse::error(400, err),
    }
}

#[derive(Deserialize)]
struct AgentRejectReq {
    action_id: String,
    #[serde(default)]
    reason: Option<String>,
}

fn handle_agent_reject(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let body: AgentRejectReq = match parse_json_body(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    state.poll_agent();
    let res = match &mut state.agent {
        Some(agent) => agent.reject(&body.action_id, body.reason.as_deref()),
        None => return HttpResponse::error(503, "mail agent is not configured"),
    };
    match res {
        Ok(events) => {
            state.record_agent_events(events.clone());
            HttpResponse::json(
                200,
                &json!({
                    "ok": true,
                    "events": events,
                    "snapshot": state.agent_snapshot(),
                    "event_seq": state.current_event_seq()
                }),
            )
        }
        Err(err) => HttpResponse::error(400, err),
    }
}

fn handle_agent_cancel(ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    let Some(agent) = &mut state.agent else {
        return HttpResponse::error(503, "mail agent is not configured");
    };
    let events = agent.cancel();
    state.record_agent_events(events.clone());
    HttpResponse::json(
        200,
        &json!({
            "ok": true,
            "events": events,
            "snapshot": state.agent_snapshot(),
            "event_seq": state.current_event_seq()
        }),
    )
}

fn handle_agent_clear(ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(resp) = require_unlocked(&state) {
        return resp;
    }
    if let Some(agent) = &mut state.agent {
        agent.clear();
    }
    state.agent_events.clear();
    HttpResponse::json(
        200,
        &json!({
            "ok": true,
            "snapshot": state.agent_snapshot(),
            "event_seq": state.current_event_seq()
        }),
    )
}

fn outbound_generation_valid(ctx: &ServerContext) -> bool {
    match (&ctx.keyring, ctx.session_generation) {
        (Some(keyring), Some(generation)) => keyring.is_generation_unlocked(generation),
        _ => true,
    }
}

fn write_sse_locked(stream: &mut TcpStream) -> std::io::Result<()> {
    stream
        .write_all(b"event: locked\ndata: {\"locked\":true,\"reason\":\"session_invalid\"}\n\n")?;
    stream.flush()
}

// Count events share the authenticated stream, independent of Agent event
// IDs. Reconnecting starts with a snapshot instead of replaying alerts.
fn write_mail_sync(
    stream: &mut TcpStream,
    ctx: &ServerContext,
    revisions: &mut [Option<u64>],
) -> std::io::Result<()> {
    for (handle, previous) in ctx.locals.iter().zip(revisions) {
        let Some(local) = handle.upgrade() else {
            continue;
        };
        let Some(sync) = local.sync_snapshot(*previous) else {
            continue;
        };
        let data = json!({"account":local.address(),"initial":previous.is_none(),"snapshot":sync});
        if ctx.locked.load(Ordering::SeqCst) || !outbound_generation_valid(ctx) {
            return Ok(());
        }
        write!(stream, "event: mail-sync\ndata: {data}\n\n")?;
        stream.flush()?;
        *previous = Some(sync.revision);
    }
    Ok(())
}

fn handle_agent_sse(
    stream: &mut TcpStream,
    req: &HttpRequest,
    ctx: &ServerContext,
) -> std::io::Result<()> {
    let once = req
        .query_param("once")
        .is_some_and(|v| matches!(v, "1" | "true"));
    let mut cursor = req
        .query_param("after")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);

    let head = "HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream; charset=utf-8\r\n\
                Cache-Control: no-store\r\n\
                X-Content-Type-Options: nosniff\r\n\
                Referrer-Policy: no-referrer\r\n\
                X-Frame-Options: DENY\r\n\
                Connection: keep-alive\r\n\r\n";
    stream.write_all(head.as_bytes())?;

    // Send initial snapshot immediately.
    let init_payload = {
        let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sync_keyring();
        state.poll_agent();
        let seq = state.current_event_seq();
        if cursor == 0 {
            cursor = seq;
        }
        json!({
            "locked": state.locked,
            "available": state.agent.is_some(),
            "error": state.agent_error,
            "snapshot": state.agent_snapshot(),
            "event_seq": seq
        })
    };
    #[cfg(test)]
    wait_on_test_hook(&SSE_SNAPSHOT_PREPARED_HOOK, &ctx.token);
    if !outbound_generation_valid(ctx) {
        return write_sse_locked(stream);
    }
    write!(stream, "event: snapshot\ndata: {}\n\n", init_payload)?;
    let mut revisions = vec![None; ctx.locals.len()];
    write_mail_sync(stream, ctx, &mut revisions)?;
    stream.flush()?;

    if once {
        return Ok(());
    }

    let mut last_ping = Instant::now();
    loop {
        if ctx.shutdown.load(Ordering::SeqCst) {
            break;
        }
        write_mail_sync(stream, ctx, &mut revisions)?;
        let (pending, snap_opt, locked) = {
            let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
            state.sync_keyring();
            state.poll_agent();
            let pending = state.events_since(cursor);
            let snap = if pending.is_empty() {
                None
            } else {
                Some(state.agent_snapshot())
            };
            (pending, snap, state.locked)
        };
        if locked || !outbound_generation_valid(ctx) {
            let _ = write_sse_locked(stream);
            break;
        }

        if !pending.is_empty() {
            for (seq, ev) in pending {
                if !outbound_generation_valid(ctx) {
                    let _ = write_sse_locked(stream);
                    return Ok(());
                }
                cursor = seq;
                let line = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                if write!(stream, "id: {seq}\nevent: agent\ndata: {line}\n\n").is_err() {
                    return Ok(());
                }
            }
            if let Some(snap) = snap_opt {
                let payload = json!({
                    "locked": locked,
                    "snapshot": snap,
                    "event_seq": cursor
                });
                if !outbound_generation_valid(ctx) {
                    let _ = write_sse_locked(stream);
                    break;
                }
                if write!(stream, "event: snapshot\ndata: {payload}\n\n").is_err() {
                    return Ok(());
                }
            }
            if stream.flush().is_err() {
                return Ok(());
            }
            last_ping = Instant::now();
        } else if last_ping.elapsed() >= Duration::from_secs(15) {
            if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err() {
                return Ok(());
            }
            last_ping = Instant::now();
        }
        thread::sleep(Duration::from_millis(60));
    }
    Ok(())
}

fn sanitize_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("attachment")
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '/' | '\\'))
        .collect();
    let trimmed = cleaned.trim_matches('.').trim();
    if trimmed.is_empty() {
        "attachment".into()
    } else {
        trimmed.chars().take(180).collect()
    }
}

fn materialize_attachments(
    uploads: &[&UploadAttachment],
) -> Result<(Option<tempfile::TempDir>, Vec<PathBuf>), String> {
    if uploads.is_empty() {
        return Ok((None, Vec::new()));
    }
    let dir = tempfile::TempDir::new().map_err(|e| format!("temp attachment dir failed: {e}"))?;
    let mut paths = Vec::with_capacity(uploads.len());
    let mut used_names = HashSet::new();
    for (idx, item) in uploads.iter().enumerate() {
        let bytes = decode_base64(&item.data_base64)
            .map_err(|e| format!("invalid base64 for attachment '{}': {e}", item.name))?;
        let mut safe = sanitize_filename(&item.name);
        if !used_names.insert(safe.to_ascii_lowercase()) {
            safe = format!("{}_{}", idx + 1, safe);
            used_names.insert(safe.to_ascii_lowercase());
        }
        let path = dir.path().join(&safe);
        std::fs::write(&path, bytes)
            .map_err(|e| format!("failed to write temporary attachment '{safe}': {e}"))?;
        paths.push(path);
    }
    Ok((Some(dir), paths))
}

/// Pure-Rust standard Base64 decoder (ignores ASCII whitespace; avoids adding a crate dep).
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if !cleaned.len().is_multiple_of(4) {
        return Err("base64 length must be a multiple of 4".into());
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' | b'-' => Ok(62),
            b'/' | b'_' => Ok(63),
            _ => Err(format!("invalid base64 byte: 0x{b:02x}")),
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let (chunks, _) = cleaned.as_chunks::<4>();
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let is_last = (chunk_idx + 1) * 4 == cleaned.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            return Err("unexpected padding before end of base64".into());
        }
        if pad2 && !pad3 {
            return Err("invalid base64 padding".into());
        }
        let c = if pad2 { 0 } else { val(chunk[2])? };
        let d = if pad3 { 0 } else { val(chunk[3])? };
        out.push((a << 2) | (b >> 4));
        if !pad2 {
            out.push((b << 4) | (c >> 2));
        }
        if !pad3 {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

/// Complete self-contained Single-Page Web Mail + Mail Agent UI (zero CDN / external assets).
const SPA_HTML: &str = include_str!("app.html");

#[cfg(test)]
mod tests {
    mod history_compose;
    use super::*;
    use std::collections::VecDeque;

    use robotou_agent::provider::{Provider, ProviderConfig, ProviderKind};
    use robotou_agent::testing::{turn as make_turn, Reply as FakeReply};
    use robotou_agent::types::{Block, ChatRequest, StopReason, StreamEvent, Turn};
    use robotou_mail::message::{matches_summary, Summary};
    use robotou_otp::keyring::KeyringClock;
    use robotou_otp::{Cost, PassphraseStore, SealKey, Unlocked};
    use std::sync::atomic::AtomicU64;
    use zeroize::Zeroizing;

    use crate::agent::{
        MailAccountInfo, MailAgentConfig, MailAttachmentInfo, MailListPage, MailMessageDetail,
        SavedDraftResult, SessionStatus,
    };

    #[derive(Default)]
    struct ManualClock(AtomicU64);

    impl ManualClock {
        fn advance(&self, duration: Duration) {
            self.0.fetch_add(duration.as_secs(), Ordering::SeqCst);
        }
    }

    impl KeyringClock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_secs(self.0.load(Ordering::SeqCst))
        }
    }

    #[derive(Default)]
    struct MemoryStore(Mutex<Option<String>>);

    impl PassphraseStore for MemoryStore {
        fn load(&self) -> Result<Option<Zeroizing<String>>, String> {
            Ok(self.0.lock().unwrap().clone().map(Zeroizing::new))
        }

        fn save(&self, passphrase: &str) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(passphrase.to_string());
            Ok(())
        }

        fn forget(&self) -> Result<(), String> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    // ---- Deterministic Mock MailBackend ----

    struct MockBackend {
        accounts: Vec<MailAccountInfo>,
        folders: HashMap<String, Vec<MailFolderInfo>>,
        messages: HashMap<(String, String), Vec<Summary>>,
        raw_messages: HashMap<(String, String, u32), Vec<u8>>,
        mutations: Vec<MailMutation>,
        recorded_attachments: Vec<Vec<String>>,
        recorded_inline_attachments: Vec<Vec<AttachmentData>>,
        next_draft_uid: u32,
        state_started: Option<std::sync::mpsc::Sender<()>>,
        state_release: Option<std::sync::mpsc::Receiver<()>>,
        read_started: Option<std::sync::mpsc::Sender<()>>,
        read_release: Option<std::sync::mpsc::Receiver<()>>,
        mutation_started: Option<std::sync::mpsc::Sender<()>>,
        mutation_release: Option<std::sync::mpsc::Receiver<()>>,
        mutation_error_after_release: bool,
        sent_copy_unknown: bool,
    }

    impl MockBackend {
        fn sample() -> Self {
            let mut folders = HashMap::new();
            folders.insert(
                "me@example.com".into(),
                vec![
                    MailFolderInfo {
                        name: "INBOX".into(),
                        shown: "Inbox".into(),
                        delimiter: Some("/".into()),
                        special_use: true,
                        role: Some("inbox".into()),
                        unread: Some(1),
                        total: Some(2),
                    },
                    MailFolderInfo {
                        name: "Drafts".into(),
                        shown: "Drafts".into(),
                        delimiter: Some("/".into()),
                        special_use: true,
                        role: Some("drafts".into()),
                        unread: Some(0),
                        total: Some(0),
                    },
                    MailFolderInfo {
                        name: "Archive".into(),
                        shown: "Archive".into(),
                        delimiter: Some("/".into()),
                        special_use: false,
                        role: Some("archive".into()),
                        unread: Some(0),
                        total: Some(1),
                    },
                    MailFolderInfo {
                        name: "Trash".into(),
                        shown: "Trash".into(),
                        delimiter: Some("/".into()),
                        special_use: true,
                        role: Some("trash".into()),
                        unread: Some(0),
                        total: Some(0),
                    },
                ],
            );

            let mut messages = HashMap::new();
            messages.insert(
                ("me@example.com".into(), "INBOX".into()),
                vec![
                    Summary {
                        uid: 10,
                        from: "Alice <alice@example.com>".into(),
                        subject: "Project Launch".into(),
                        date: 1_700_000_100,
                        seen: false,
                        flagged: true,
                        answered: false,
                        size: 1200,
                        message_id: Some("<m10@example.com>".into()),
                        in_reply_to: None,
                        references: Vec::new(),
                        has_attachments: true,
                        preview: robotou_mail::message::MessagePreview::available(
                            "Real launch preview".into(),
                        ),
                    },
                    Summary {
                        uid: 11,
                        from: "Bob <bob@example.com>".into(),
                        subject: "Re: Project Launch".into(),
                        date: 1_700_000_200,
                        seen: true,
                        flagged: false,
                        answered: false,
                        size: 900,
                        message_id: Some("<m11@example.com>".into()),
                        in_reply_to: Some("<m10@example.com>".into()),
                        references: vec!["<m10@example.com>".into()],
                        has_attachments: false,
                        preview: robotou_mail::message::MessagePreview::available(
                            "Latest real launch preview".into(),
                        ),
                    },
                ],
            );
            messages.insert(
                ("me@example.com".into(), "Archive".into()),
                vec![Summary {
                    uid: 10,
                    from: "Archive Sender <archive@example.com>".into(),
                    subject: "Archived identity".into(),
                    date: 1_690_000_000,
                    seen: true,
                    flagged: false,
                    answered: false,
                    size: 256,
                    message_id: Some("<archive-10@example.com>".into()),
                    in_reply_to: None,
                    references: Vec::new(),
                    has_attachments: false,
                    preview: robotou_mail::message::MessagePreview::available(
                        "Archive preview for reused UID".into(),
                    ),
                }],
            );

            let raw_html_mail = b"From: Alice <alice@example.com>\r\n\
                To: Me <me@example.com>\r\n\
                Subject: Project Launch\r\n\
                Date: Tue, 14 Nov 2023 22:15:00 +0000\r\n\
                Message-ID: <m10@example.com>\r\n\
                Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
                --outer\r\n\
                Content-Type: multipart/related; boundary=rel\r\n\r\n\
                --rel\r\n\
                Content-Type: text/html; charset=utf-8\r\n\r\n\
                <p>Hello Launch</p><img src=\"cid:logo@x\"><img src=\"https://tracker.example/pixel.gif\">\r\n\
                --rel\r\n\
                Content-Type: image/png\r\n\
                Content-Disposition: inline\r\n\
                Content-ID: <logo@x>\r\n\
                Content-Transfer-Encoding: base64\r\n\r\n\
                aGk=\r\n\
                --rel--\r\n\
                --outer\r\n\
                Content-Type: text/plain; name=\"notes.txt\"\r\n\
                Content-Disposition: attachment; filename=\"notes.txt\"\r\n\r\n\
                Secret launch notes\r\n\
                --outer--\r\n"
                .to_vec();

            let mut raw_messages = HashMap::new();
            raw_messages.insert(("me@example.com".into(), "INBOX".into(), 10), raw_html_mail);
            raw_messages.insert(
                ("me@example.com".into(), "Archive".into(), 10),
                b"From: Archive Sender <archive@example.com>\r\n\
                    To: Me <me@example.com>\r\n\
                    Subject: Archived identity\r\n\
                    Date: Tue, 19 Jul 2023 00:00:00 +0000\r\n\
                    Message-ID: <archive-10@example.com>\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\r\n\
                    Archive body for reused UID\r\n"
                    .to_vec(),
            );

            Self {
                accounts: vec![MailAccountInfo {
                    address: "me@example.com".into(),
                    display_name: "Me".into(),
                    active: true,
                }],
                folders,
                messages,
                raw_messages,
                mutations: Vec::new(),
                recorded_attachments: Vec::new(),
                recorded_inline_attachments: Vec::new(),
                next_draft_uid: 100,
                state_started: None,
                state_release: None,
                read_started: None,
                read_release: None,
                mutation_started: None,
                mutation_release: None,
                mutation_error_after_release: false,
                sent_copy_unknown: false,
            }
        }
    }

    impl MailBackend for MockBackend {
        fn list_accounts(&mut self) -> Result<Vec<MailAccountInfo>, String> {
            if let Some(started) = self.state_started.take() {
                let _ = started.send(());
            }
            if let Some(release) = self.state_release.take() {
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            Ok(self.accounts.clone())
        }

        fn list_folders(&mut self, account: &str) -> Result<Vec<MailFolderInfo>, String> {
            self.folders
                .get(account)
                .cloned()
                .ok_or_else(|| format!("unknown account: {account}"))
        }

        fn list_messages(
            &mut self,
            account: &str,
            folder: &str,
            limit: u32,
        ) -> Result<MailListPage, String> {
            let msgs = self
                .messages
                .get(&(account.to_string(), folder.to_string()))
                .cloned()
                .unwrap_or_default();
            let total = msgs.len() as u32;
            let limited: Vec<Summary> = msgs.into_iter().take(limit as usize).collect();
            Ok(MailListPage {
                account: account.to_string(),
                folder: folder.to_string(),
                total,
                uid_validity: 1,
                messages: limited,
                truncated: false,
                examined: total,
            })
        }

        fn search_messages(
            &mut self,
            account: &str,
            folder: &str,
            filter: &SearchFilter,
            limit: u32,
        ) -> Result<MailListPage, String> {
            let matching: Vec<Summary> = self
                .messages
                .get(&(account.to_string(), folder.to_string()))
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| matches_summary(m, filter))
                .collect();
            let total = matching.len() as u32;
            let msgs = matching.into_iter().take(limit as usize).collect();
            Ok(MailListPage {
                account: account.to_string(),
                folder: folder.to_string(),
                total,
                uid_validity: 1,
                messages: msgs,
                truncated: total > limit,
                examined: total,
            })
        }

        fn folder_uid_validity(
            &mut self,
            account: &str,
            folder: &str,
        ) -> Result<Option<u32>, String> {
            let known = self
                .folders
                .get(account)
                .is_some_and(|folders| folders.iter().any(|candidate| candidate.name == folder));
            if known {
                Ok(Some(1))
            } else {
                Err(format!("unknown folder: {account}/{folder}"))
            }
        }

        fn read_message(
            &mut self,
            account: &str,
            folder: &str,
            uid: u32,
        ) -> Result<MailMessageDetail, String> {
            if let Some(started) = self.read_started.take() {
                let _ = started.send(());
            }
            if let Some(release) = self.read_release.take() {
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            if let Some(raw) =
                self.raw_messages
                    .get(&(account.to_string(), folder.to_string(), uid))
            {
                let parsed = robotou_mail::message::parse(raw);
                return Ok(MailMessageDetail::from_parsed(
                    account, folder, uid, &parsed,
                ));
            }
            Ok(MailMessageDetail {
                account: account.to_string(),
                folder: folder.to_string(),
                uid,
                from: vec!["Bob <bob@example.com>".into()],
                to: vec!["Me <me@example.com>".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: "Re: Project Launch".into(),
                date: "Wed, 15 Nov 2023 09:00:00 +0000".into(),
                message_id: Some("<m11@example.com>".into()),
                in_reply_to: Some("<m10@example.com>".into()),
                references: vec!["<m10@example.com>".into()],
                text: "Sounds good!".into(),
                attachments: Vec::<MailAttachmentInfo>::new(),
            })
        }

        fn read_raw_message(
            &mut self,
            account: &str,
            folder: &str,
            uid: u32,
        ) -> Result<Option<Vec<u8>>, String> {
            Ok(self
                .raw_messages
                .get(&(account.to_string(), folder.to_string(), uid))
                .cloned())
        }

        fn execute_mutation_outcome(
            &mut self,
            action: &MailMutation,
        ) -> Result<String, MailMutationError> {
            let uncertain = self.mutation_error_after_release;
            self.execute_mutation(action).map_err(|err| {
                if uncertain {
                    MailMutationError::UnknownOutcome(err)
                } else {
                    MailMutationError::Definite(err)
                }
            })
        }

        fn execute_mutation(&mut self, action: &MailMutation) -> Result<String, String> {
            if let Some(started) = self.mutation_started.take() {
                let _ = started.send(());
            }
            if let Some(release) = self.mutation_release.take() {
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            self.mutations.push(action.clone());
            if self.mutation_error_after_release {
                return Err("synthetic uncertain result after dispatch".into());
            }
            if let MailMutation::SendMessage { subject, .. } = action {
                if subject == "__browser_fail_500__" {
                    return Err("synthetic backend failure after dispatch".into());
                }
                if subject == "__browser_delay_send__" {
                    thread::sleep(Duration::from_millis(900));
                }
            }
            match action {
                MailMutation::CreateFolder { account, name } => {
                    self.folders
                        .entry(account.clone())
                        .or_default()
                        .push(MailFolderInfo {
                            name: name.clone(),
                            shown: name.clone(),
                            delimiter: Some("/".into()),
                            special_use: false,
                            role: None,
                            unread: Some(0),
                            total: Some(0),
                        });
                    Ok(format!("Created folder '{name}'."))
                }
                MailMutation::SaveDraft { folder, .. } => Ok(format!("Saved draft to {folder}.")),
                MailMutation::SendMessage { to, subject, .. } => {
                    Ok(format!("Sent email \"{subject}\" to {to}."))
                }
                MailMutation::DeleteMessages { folder, uids, .. } => {
                    Ok(format!("Deleted {} message(s) from {folder}.", uids.len()))
                }
                MailMutation::MoveMessages {
                    from_folder,
                    to_folder,
                    uids,
                    ..
                } => Ok(format!(
                    "Moved {} message(s) from {from_folder} to {to_folder}.",
                    uids.len()
                )),
                MailMutation::SetFlags { folder, uids, .. } => {
                    Ok(format!("Updated {} message(s) in {folder}.", uids.len()))
                }
                MailMutation::RenameFolder { account, from, to } => {
                    if let Some(folder) = self
                        .folders
                        .get_mut(account)
                        .and_then(|folders| folders.iter_mut().find(|folder| folder.name == *from))
                    {
                        folder.name = to.clone();
                        folder.shown = to.clone();
                    }
                    Ok(format!("Renamed folder '{from}' to '{to}'."))
                }
                MailMutation::DeleteFolder { account, name } => {
                    if let Some(folders) = self.folders.get_mut(account) {
                        folders.retain(|folder| folder.name != *name);
                    }
                    Ok(format!("Deleted folder '{name}'."))
                }
                MailMutation::EmptyFolder { folder, .. } => {
                    Ok(format!("Emptied folder '{folder}'."))
                }
            }
        }

        fn execute_mutation_with_attachments(
            &mut self,
            action: &MailMutation,
            attachments: &[PathBuf],
        ) -> Result<String, String> {
            let names: Vec<String> = attachments
                .iter()
                .map(|p| {
                    assert!(p.is_file(), "temp attachment should exist during mutation");
                    p.file_name().unwrap().to_string_lossy().into_owned()
                })
                .collect();
            self.recorded_attachments.push(names);
            self.execute_mutation(action)
        }

        fn execute_mutation_with_all_attachments(
            &mut self,
            action: &MailMutation,
            attachments: &[PathBuf],
            inline_attachments: &[AttachmentData],
        ) -> Result<String, String> {
            if !inline_attachments.is_empty() {
                self.recorded_inline_attachments
                    .push(inline_attachments.to_vec());
            }
            self.execute_mutation_with_attachments(action, attachments)
        }

        fn execute_mutation_with_all_attachments_result(
            &mut self,
            action: &MailMutation,
            attachments: &[PathBuf],
            inline_attachments: &[AttachmentData],
        ) -> Result<MailMutationSuccess, MailMutationError> {
            let message = self
                .execute_mutation_with_all_attachments(action, attachments, inline_attachments)
                .map_err(MailMutationError::Definite)?;
            Ok(MailMutationSuccess {
                message,
                copy_outcome: (self.sent_copy_unknown
                    && matches!(action, MailMutation::SendMessage { .. }))
                .then_some(MailCopyOutcome::Unknown),
            })
        }

        fn save_draft_with_attachments(
            &mut self,
            action: &MailMutation,
            attachments: &[PathBuf],
            inline_attachments: &[AttachmentData],
        ) -> Result<SavedDraftResult, String> {
            let folder = match action {
                MailMutation::SaveDraft { folder, .. } => folder.clone(),
                _ => return Err("expected SaveDraft".into()),
            };
            let uid = self.next_draft_uid;
            self.next_draft_uid += 1;
            let message = self.execute_mutation_with_all_attachments(
                action,
                attachments,
                inline_attachments,
            )?;
            Ok(SavedDraftResult {
                message,
                folder,
                uid_validity: Some(2),
                uid: Some(uid),
            })
        }
    }

    // ---- Deterministic Mock Provider ----

    struct MockProvider {
        replies: Mutex<VecDeque<FakeReply>>,
    }

    impl MockProvider {
        fn new(replies: Vec<FakeReply>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(VecDeque::from(replies)),
            })
        }
    }

    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn stream(
            &self,
            _req: &ChatRequest,
            _cancel: &AtomicBool,
            sink: &mut dyn FnMut(StreamEvent),
        ) -> anyhow::Result<Turn> {
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| FakeReply::text(&["done"]));
            for step in reply.steps {
                match step {
                    robotou_agent::testing::Step::Emit(ev) => sink(ev),
                    robotou_agent::testing::Step::Fail(msg) => anyhow::bail!("{msg}"),
                    robotou_agent::testing::Step::Wait(_) => {}
                }
            }
            Ok(reply.turn)
        }
    }

    fn test_agent_config() -> MailAgentConfig {
        MailAgentConfig {
            provider: ProviderConfig {
                name: "mock".into(),
                kind: ProviderKind::OpenAi,
                model: "mock-mail-1".into(),
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key_env: None,
                api_key_file: None,
                api_key_command: None,
                fallbacks: false,
            },
            effort: None,
            max_tool_rounds: 6,
        }
    }

    fn tool_turn(calls: Vec<(&str, &str, Value)>) -> FakeReply {
        let blocks = calls
            .into_iter()
            .map(|(id, name, input)| Block::ToolUse {
                id: id.into(),
                name: name.into(),
                input,
            })
            .collect();
        FakeReply::turn(make_turn(blocks, StopReason::ToolUse, None))
    }

    // ---- Raw HTTP client helper for tests ----

    struct RawResp {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    impl RawResp {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("valid JSON response")
        }

        fn header(&self, k: &str) -> Option<&str> {
            self.headers
                .get(&k.to_ascii_lowercase())
                .map(String::as_str)
        }
    }

    fn raw_request(
        addr: SocketAddr,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> RawResp {
        let mut s = TcpStream::connect(addr).expect("connect loopback");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut req = format!("{method} {target} HTTP/1.1\r\n");
        let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
        if !has_host {
            req.push_str(&format!("Host: 127.0.0.1:{}\r\n", addr.port()));
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).unwrap();
        if let Some(b) = body {
            s.write_all(b).unwrap();
        }
        s.flush().unwrap();

        let mut buf = Vec::new();
        match s.read_to_end(&mut buf) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !buf.is_empty() => {}
            Err(err) => panic!("read_to_end failed: {err}"),
        }
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let head_str = String::from_utf8_lossy(&buf[..split]);
        let mut lines = head_str.lines();
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut hdrs = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        RawResp {
            status,
            headers: hdrs,
            body: buf[split + 4..].to_vec(),
        }
    }

    fn start_test_server(replies: Vec<FakeReply>) -> (MailWebServer, Arc<Mutex<MockBackend>>) {
        let mock = Arc::new(Mutex::new(MockBackend::sample()));
        let backend_dyn: Arc<Mutex<dyn MailBackend>> = mock.clone();
        let provider = MockProvider::new(replies);
        let session = MailAgentSession::with_provider(
            test_agent_config(),
            provider,
            Arc::clone(&backend_dyn),
        );
        let server = MailWebServer::start(backend_dyn, Some(session)).expect("start server");
        (server, mock)
    }

    fn start_shared_test_server() -> (
        MailWebServer,
        Arc<Mutex<MockBackend>>,
        Arc<Keyring>,
        Arc<ManualClock>,
        u64,
    ) {
        let mock = Arc::new(Mutex::new(MockBackend::sample()));
        let backend_dyn: Arc<Mutex<dyn MailBackend>> = mock.clone();
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("synthetic lifecycle passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("synthetic lifecycle passphrase".into()),
        });
        let server =
            MailWebServer::start_shared(backend_dyn, None, Arc::clone(&keyring), generation)
                .expect("start shared server");
        (server, mock, keyring, clock, generation)
    }

    fn wait_agent_state(server: &MailWebServer, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let resp = raw_request(
                server.addr(),
                "GET",
                "/api/agent/snapshot",
                &[("X-Robotou-Token", server.token())],
                None,
            );
            assert_eq!(resp.status, 200);
            let val = resp.json();
            if predicate(&val) {
                return val;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for agent snapshot, last={val}"
            );
            thread::sleep(Duration::from_millis(15));
        }
    }

    /// Manual development fixture for `target/mail-otp-remediation/web-development/browser-cdp.mjs`.
    /// It is ignored by ordinary Cargo tests and serves only synthetic mail on a fresh loopback
    /// port until the harness creates `stop` in `ROBOTOU_MAIL_WEB_FIXTURE_DIR`.
    #[test]
    #[ignore = "started explicitly by the Web Mail CDP development harness"]
    fn browser_development_fixture_server() {
        let fixture_dir = std::env::var("ROBOTOU_MAIL_WEB_FIXTURE_DIR")
            .map(PathBuf::from)
            .expect("ROBOTOU_MAIL_WEB_FIXTURE_DIR");
        std::fs::create_dir_all(&fixture_dir).expect("create fixture directory");
        let stop_path = fixture_dir.join("stop");
        let _ = std::fs::remove_file(&stop_path);

        let language = std::env::var("ROBOTOU_MAIL_WEB_FIXTURE_LANG")
            .ok()
            .and_then(|value| Lang::parse(&value))
            .unwrap_or(Lang::En);
        let mock = Arc::new(Mutex::new(MockBackend::sample()));
        let backend_dyn: Arc<Mutex<dyn MailBackend>> = mock;
        let provider = MockProvider::new(vec![
            tool_turn(vec![(
                "browser-confirmation",
                "mail_set_flags",
                json!({ "folder": "INBOX", "uids": [10], "read": true }),
            )]),
            FakeReply::text(&["Synthetic action completed."]),
        ]);
        let session = MailAgentSession::with_provider(
            test_agent_config(),
            provider,
            Arc::clone(&backend_dyn),
        );
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("synthetic browser fixture passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("synthetic browser fixture passphrase".into()),
        });
        let server = robotou_core::i18n::with_lang(language, || {
            MailWebServer::start_shared(backend_dyn, Some(session), keyring, generation)
                .expect("start browser fixture server")
        });
        let ready = json!({
            "url": format!("{}/app?token={}", server.origin(), server.token()),
            "origin": server.origin(),
            "token": server.token(),
            "locale": language.code(),
        });
        std::fs::write(
            fixture_dir.join("ready.json"),
            serde_json::to_vec_pretty(&ready).unwrap(),
        )
        .expect("write fixture readiness");
        println!("ROBOTOU_MAIL_WEB_FIXTURE={ready}");

        let timeout = std::env::var("ROBOTOU_MAIL_WEB_FIXTURE_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(180);
        let deadline = Instant::now() + Duration::from_secs(timeout);
        while !stop_path.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            stop_path.exists(),
            "browser fixture timed out before stop signal"
        );
    }

    #[test]
    fn security_rejects_missing_or_wrong_token_and_foreign_origin_or_host() {
        let (server, _) = start_test_server(vec![]);

        // Missing token -> 401
        let r = raw_request(server.addr(), "GET", "/api/state", &[], None);
        assert_eq!(r.status, 401);
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(r.header("x-frame-options"), Some("DENY"));

        // Wrong token -> 401
        let r = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", "wrong-token")],
            None,
        );
        assert_eq!(r.status, 401);

        // Foreign Origin even with valid token -> 403
        let r = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[
                ("X-Robotou-Token", server.token()),
                ("Origin", "https://evil.example.com"),
            ],
            None,
        );
        assert_eq!(r.status, 403);

        // Wrong Host (DNS rebinding attempt) -> 403
        let r = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[
                ("Host", "rebind.attacker.test"),
                ("X-Robotou-Token", server.token()),
            ],
            None,
        );
        assert_eq!(r.status, 403);

        // Cross-site Sec-Fetch-Site -> 403
        let r = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[
                ("X-Robotou-Token", server.token()),
                ("Sec-Fetch-Site", "cross-site"),
            ],
            None,
        );
        assert_eq!(r.status, 403);

        // Exact Origin + valid token -> 200
        let origin = server.origin();
        let r = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", server.token()), ("Origin", &origin)],
            None,
        );
        assert_eq!(r.status, 200);
    }

    #[test]
    fn shared_activity_uses_server_time_and_background_reads_do_not_extend_idle() {
        let (server, _mock, keyring, clock, generation) = start_shared_test_server();
        let token = server.token();

        clock.advance(Duration::from_secs(9 * 60 + 59));
        let background = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", token)],
            None,
        );
        assert_eq!(background.status, 200);
        clock.advance(Duration::from_secs(2));
        assert!(keyring.lock_if_idle(Duration::from_secs(10 * 60)).is_some());

        let locked = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", token)],
            None,
        );
        assert_eq!(locked.status, 200);
        assert_eq!(locked.json()["locked"], true);
        assert_eq!(locked.json()["backend_released"], true);

        let stale_activity = serde_json::to_vec(&json!({ "generation": generation })).unwrap();
        let rejected = raw_request(
            server.addr(),
            "POST",
            "/api/activity",
            &[("X-Robotou-Token", token)],
            Some(&stale_activity),
        );
        assert_eq!(rejected.status, 423);
    }

    #[test]
    fn genuine_web_activity_atomically_extends_only_its_current_generation() {
        let (server, _mock, keyring, clock, generation) = start_shared_test_server();
        let activity = serde_json::to_vec(&json!({ "generation": generation })).unwrap();

        clock.advance(Duration::from_secs(9 * 60));
        let accepted = raw_request(
            server.addr(),
            "POST",
            "/api/activity",
            &[("X-Robotou-Token", server.token())],
            Some(&activity),
        );
        assert_eq!(accepted.status, 200);
        clock.advance(Duration::from_secs(9 * 60));
        assert_eq!(keyring.lock_if_idle(Duration::from_secs(10 * 60)), None);

        keyring.lock();
        let new_generation = keyring.unlock(Unlocked {
            key: SealKey::new("fresh synthetic passphrase", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("fresh synthetic passphrase".into()),
        });
        assert_ne!(new_generation, generation);
        let rejected = raw_request(
            server.addr(),
            "POST",
            "/api/activity",
            &[("X-Robotou-Token", server.token())],
            Some(&activity),
        );
        assert_eq!(rejected.status, 423);
        assert!(keyring.is_generation_unlocked(new_generation));
    }

    #[test]
    fn activity_admission_does_not_wait_behind_stalled_mailbox_io() {
        let (server, mock, keyring, clock, generation) = start_shared_test_server();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut backend = mock.lock().unwrap();
            backend.state_started = Some(started_tx);
            backend.state_release = Some(release_rx);
        }
        clock.advance(Duration::from_secs(9 * 60));
        let addr = server.addr();
        let token = server.token().to_string();
        let stalled = thread::spawn(move || {
            raw_request(
                addr,
                "GET",
                "/api/state",
                &[("X-Robotou-Token", &token)],
                None,
            )
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let activity = serde_json::to_vec(&json!({ "generation": generation })).unwrap();
        let accepted = raw_request(
            server.addr(),
            "POST",
            "/api/activity",
            &[("X-Robotou-Token", server.token())],
            Some(&activity),
        );
        assert_eq!(accepted.status, 200);
        clock.advance(Duration::from_secs(9 * 60));
        assert_eq!(keyring.lock_if_idle(Duration::from_secs(10 * 60)), None);

        release_tx.send(()).unwrap();
        assert_eq!(stalled.join().unwrap().status, 200);
    }

    #[test]
    fn queued_web_backend_work_is_rejected_before_dispatch_after_generation_change() {
        let (server, mock, keyring, _clock, _generation) = start_shared_test_server();
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *FOLDER_CREATE_DISPATCH_HOOK.lock().unwrap() = Some(ScopedTestHook {
            token: server.token().to_string(),
            reached: reached_tx,
            release: release_rx,
        });
        let addr = server.addr();
        let token = server.token().to_string();
        let body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "name": "NeverCreated"
        }))
        .unwrap();
        let request = thread::spawn(move || {
            raw_request(
                addr,
                "POST",
                "/api/folder/create",
                &[("X-Robotou-Token", &token)],
                Some(&body),
            )
        });
        reached_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("request reached the mutation-dispatch generation check");
        keyring.lock();
        release_tx.send(()).unwrap();

        let response = request.join().unwrap();
        assert_eq!(response.status, 423, "{}", response.text());
        assert!(mock.lock().unwrap().mutations.is_empty());
    }

    #[test]
    fn started_web_mutation_reports_unknown_after_generation_invalidation() {
        let (server, mock, keyring, _clock, _generation) = start_shared_test_server();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut backend = mock.lock().unwrap();
            backend.mutation_started = Some(started_tx);
            backend.mutation_release = Some(release_rx);
        }
        let addr = server.addr();
        let token = server.token().to_string();
        let body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "name": "MayExist"
        }))
        .unwrap();
        let request = thread::spawn(move || {
            raw_request(
                addr,
                "POST",
                "/api/folder/create",
                &[("X-Robotou-Token", &token)],
                Some(&body),
            )
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        keyring.lock();
        release_tx.send(()).unwrap();

        let response = request.join().unwrap();
        assert_eq!(response.status, 423);
        assert!(response.text().contains("outcome may be unknown"));
        assert_eq!(response.json()["code"], "mutation_outcome_unknown");
        assert_eq!(mock.lock().unwrap().mutations.len(), 1);
    }

    #[test]
    fn agent_mutation_outcome_survives_web_lock_as_unknown() {
        let backend = Arc::new(Mutex::new(MockBackend::sample()));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut guard = backend.lock().unwrap();
            guard.mutation_started = Some(started_tx);
            guard.mutation_release = Some(release_rx);
            guard.mutation_error_after_release = true;
        }
        let backend_dyn: Arc<Mutex<dyn MailBackend>> = backend;
        let mut agent = MailAgentSession::new(test_agent_config(), Arc::clone(&backend_dyn));
        agent.seed_controls_for_test();
        let action_id = agent.pending_action().unwrap().id.clone();
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("web agent lock outcome", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("web agent lock outcome".into()),
        });
        let server =
            MailWebServer::start_shared(backend_dyn, Some(agent), Arc::clone(&keyring), generation)
                .unwrap();
        let approve = serde_json::to_vec(&json!({ "action_id": action_id })).unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/agent/approve",
                &[("X-Robotou-Token", server.token())],
                Some(&approve),
            )
            .status,
            200
        );
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/lock",
                &[("X-Robotou-Token", server.token())],
                Some(b"{}"),
            )
            .status,
            200
        );
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = raw_request(
                server.addr(),
                "GET",
                "/api/state",
                &[("X-Robotou-Token", server.token())],
                None,
            );
            if state.json()["mutation_outcomes"][0]["code"] == "unknown" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mutation outcome remained pending after lock"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn pending_agent_approval_survives_web_lock_and_reauthentication() {
        let backend: Arc<Mutex<dyn MailBackend>> = Arc::new(Mutex::new(MockBackend::sample()));
        let mut agent = MailAgentSession::new(test_agent_config(), Arc::clone(&backend));
        agent.seed_controls_for_test();
        let action_id = agent.pending_action().unwrap().id.clone();
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("web pending approval", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("web pending approval".into()),
        });
        let server = MailWebServer::start_shared(
            Arc::clone(&backend),
            Some(agent),
            Arc::clone(&keyring),
            generation,
        )
        .unwrap();

        server.lock_session();
        assert!(server.is_locked());
        let mut pending = server
            .take_suspended_agent()
            .expect("waiting approval must survive Web lock");
        assert_eq!(pending.pending_action().unwrap().id, action_id);

        let next_generation = keyring.unlock(Unlocked {
            key: SealKey::new("web pending approval again", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("web pending approval again".into()),
        });
        let fresh_backend: Arc<Mutex<dyn MailBackend>> =
            Arc::new(Mutex::new(MockBackend::sample()));
        pending.resume_pending_after_unlock(fresh_backend, Arc::clone(&keyring), next_generation);
        pending.approve(&action_id).unwrap();
        assert!(pending.pending_action().is_none());
    }

    #[test]
    fn delayed_sse_snapshot_is_redacted_after_generation_invalidation() {
        let backend = Arc::new(Mutex::new(MockBackend::sample()));
        let backend_dyn: Arc<Mutex<dyn MailBackend>> = backend;
        let mut agent = MailAgentSession::new(test_agent_config(), Arc::clone(&backend_dyn));
        agent.seed_controls_for_test();
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: SealKey::new("private delayed SSE", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("private delayed SSE".into()),
        });
        let server =
            MailWebServer::start_shared(backend_dyn, Some(agent), Arc::clone(&keyring), generation)
                .unwrap();
        assert!(
            serde_json::to_string(&server.state().lock().unwrap().agent_snapshot())
                .unwrap()
                .contains("fixture@example.com")
        );
        let (prepared_tx, prepared_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *SSE_SNAPSHOT_PREPARED_HOOK.lock().unwrap() = Some(ScopedTestHook {
            token: server.token().to_string(),
            reached: prepared_tx,
            release: release_rx,
        });
        let addr = server.addr();
        let token = server.token().to_string();
        let request = thread::spawn(move || {
            raw_request(
                addr,
                "GET",
                "/api/agent/events?once=1",
                &[("X-Robotou-Token", &token)],
                None,
            )
        });
        prepared_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("private SSE snapshot was prepared");
        keyring.lock();
        release_tx.send(()).unwrap();

        let response = request.join().unwrap();
        assert_eq!(response.status, 200);
        let body = response.text();
        assert!(body.contains("event: locked"), "{body}");
        assert!(!body.contains("event: snapshot"), "{body}");
        assert!(!body.contains("fixture@example.com"), "{body}");
        assert!(!body.contains("draft@example.com"), "{body}");
    }

    #[test]
    fn tui_lock_publication_does_not_wait_for_stalled_web_state() {
        let (server, mock, keyring, _clock, _generation) = start_shared_test_server();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut backend = mock.lock().unwrap();
            backend.state_started = Some(started_tx);
            backend.state_release = Some(release_rx);
        }
        let addr = server.addr();
        let token = server.token().to_string();
        let request = thread::spawn(move || {
            raw_request(
                addr,
                "GET",
                "/api/state",
                &[("X-Robotou-Token", &token)],
                None,
            )
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let state = server.state();
        keyring.lock();
        thread::scope(|scope| {
            let (returned_tx, returned_rx) = std::sync::mpsc::channel();
            let server_ref = &server;
            scope.spawn(move || {
                server_ref.lock_session();
                returned_tx.send(()).unwrap();
            });
            let prompt = returned_rx.recv_timeout(Duration::from_millis(100));
            release_tx.send(()).unwrap();
            prompt.expect("lock_session must not wait for stalled backend I/O");
        });
        assert!(server.is_locked());
        let response = request.join().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["locked"], true);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if state.lock().unwrap().backend_released {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "async lock cleanup did not finish"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn generation_invalidation_redacts_a_late_state_response() {
        let (server, mock, keyring, _clock, _generation) = start_shared_test_server();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut backend = mock.lock().unwrap();
            backend.state_started = Some(started_tx);
            backend.state_release = Some(release_rx);
        }

        let addr = server.addr();
        let token = server.token().to_string();
        let request = thread::spawn(move || {
            raw_request(
                addr,
                "GET",
                "/api/state",
                &[("X-Robotou-Token", &token)],
                None,
            )
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        keyring.lock();
        release_tx.send(()).unwrap();

        let response = request.join().unwrap();
        assert_eq!(
            response.status, 200,
            "the retained shell gets a redacted state"
        );
        let body = response.json();
        assert_eq!(body["locked"], true);
        assert_eq!(body["accounts"], json!([]));
        assert_eq!(body["active_account"], Value::Null);
        assert_eq!(body["active_folder"], Value::Null);
        assert_eq!(body["agent"], Value::Null);
        assert!(!response.text().contains("me@example.com"));
    }

    #[test]
    fn generation_invalidation_rejects_a_late_private_read_and_releases_backend() {
        let (server, mock, keyring, _clock, _generation) = start_shared_test_server();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut backend = mock.lock().unwrap();
            backend.read_started = Some(started_tx);
            backend.read_release = Some(release_rx);
        }

        let addr = server.addr();
        let token = server.token().to_string();
        let request = thread::spawn(move || {
            raw_request(
                addr,
                "GET",
                "/api/message?account=me@example.com&folder=INBOX&uid=10",
                &[("X-Robotou-Token", &token)],
                None,
            )
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        keyring.lock();
        release_tx.send(()).unwrap();

        let response = request.join().unwrap();
        assert_eq!(response.status, 423);
        assert!(!response.text().contains("Project Launch"));
        let state = server.state();
        let state = state.lock().unwrap();
        assert!(state.is_locked());
        assert!(state.backend_released);
    }

    #[test]
    fn web_explicit_lock_invalidates_generation_before_a_blocked_read_finishes() {
        let (server, mock, keyring, _clock, generation) = start_shared_test_server();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut backend = mock.lock().unwrap();
            backend.read_started = Some(started_tx);
            backend.read_release = Some(release_rx);
        }

        let addr = server.addr();
        let read_token = server.token().to_string();
        let read = thread::spawn(move || {
            raw_request(
                addr,
                "GET",
                "/api/message?account=me@example.com&folder=INBOX&uid=10",
                &[("X-Robotou-Token", &read_token)],
                None,
            )
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let lock_addr = server.addr();
        let lock_token = server.token().to_string();
        let lock = thread::spawn(move || {
            raw_request(
                lock_addr,
                "POST",
                "/api/lock",
                &[("X-Robotou-Token", &lock_token)],
                Some(b"{}"),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while keyring.is_generation_unlocked(generation) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !keyring.is_generation_unlocked(generation),
            "Web lock must invalidate the shared generation without waiting for the read"
        );
        release_tx.send(()).unwrap();
        assert_eq!(read.join().unwrap().status, 423);
        assert_eq!(lock.join().unwrap().status, 200);
    }

    #[test]
    fn web_explicit_lock_holds_remembered_credentials_and_retains_locked_shell() {
        let (server, _mock, keyring, _clock, _generation) = start_shared_test_server();
        let store = Arc::new(MemoryStore::default());
        store.save("synthetic lifecycle passphrase").unwrap();
        keyring.set_store(store);

        let locked = raw_request(
            server.addr(),
            "POST",
            "/api/lock",
            &[("X-Robotou-Token", server.token())],
            Some(b"{}"),
        );
        assert_eq!(locked.status, 200);
        assert_eq!(keyring.recall_state(), robotou_otp::Recall::Held);
        assert!(keyring.get().0.is_none());
        assert!(server.is_running(), "locked shell stays reachable");

        let state = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", server.token())],
            None,
        );
        assert_eq!(state.status, 200);
        assert_eq!(state.json()["locked"], true);
        assert_eq!(state.json()["backend_released"], true);
        assert!(!keyring.recall(Vec::new()), "hold forbids implicit recall");
    }

    #[test]
    fn export_preserves_original_rfc5322_bytes_and_builds_one_mbox() {
        let (server, mock) = start_test_server(vec![]);
        let expected = mock
            .lock()
            .unwrap()
            .raw_messages
            .get(&("me@example.com".into(), "INBOX".into(), 10))
            .unwrap()
            .clone();
        let other_raw =
            b"From: other@example.com\r\nSubject: Other account\r\n\r\nBody\r\n".to_vec();
        {
            let mut backend = mock.lock().unwrap();
            backend.folders.insert(
                "other@example.com".into(),
                vec![MailFolderInfo {
                    name: "INBOX".into(),
                    shown: "Inbox".into(),
                    delimiter: Some("/".into()),
                    special_use: true,
                    role: Some("inbox".into()),
                    unread: Some(0),
                    total: Some(1),
                }],
            );
            backend.raw_messages.insert(
                ("other@example.com".into(), "INBOX".into(), 10),
                other_raw.clone(),
            );
        }
        let one = serde_json::to_vec(&json!({
            "messages": [{"account": "me@example.com", "folder": "INBOX", "uid_validity": 1, "uid": 10}]
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/export",
            &[("X-Robotou-Token", server.token())],
            Some(&one),
        );
        assert_eq!(response.status, 200);
        assert_eq!(response.body, expected);
        assert_eq!(response.header("content-type"), Some("message/rfc822"));

        let other = serde_json::to_vec(&json!({
            "messages": [{"account": "other@example.com", "folder": "INBOX", "uid_validity": 1, "uid": 10}]
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/export",
                &[("X-Robotou-Token", server.token())],
                Some(&other),
            )
            .body,
            other_raw
        );

        let stale = serde_json::to_vec(&json!({
            "messages": [{"account": "me@example.com", "folder": "INBOX", "uid_validity": 999, "uid": 10}]
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/export",
                &[("X-Robotou-Token", server.token())],
                Some(&stale),
            )
            .status,
            409
        );

        let many = serde_json::to_vec(&json!({
            "messages": [
                {"account": "me@example.com", "folder": "INBOX", "uid_validity": 1, "uid": 10},
                {"account": "me@example.com", "folder": "Archive", "uid_validity": 1, "uid": 10}
            ]
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/export",
            &[("X-Robotou-Token", server.token())],
            Some(&many),
        );
        assert_eq!(response.status, 200);
        assert_eq!(response.header("content-type"), Some("application/mbox"));
        assert!(response
            .body
            .windows(expected.len())
            .any(|part| part == expected));
        assert_eq!(
            response
                .body
                .windows(b"From robotou@localhost".len())
                .filter(|part| *part == b"From robotou@localhost")
                .count(),
            2
        );
    }

    #[test]
    fn mboxrd_quoting_round_trips_from_lines_and_existing_quotes() {
        let messages = [
            b"Subject: one\n\nFrom body\n>From quoted\nlast".as_slice(),
            b"Subject: two\r\n\r\n>>From already\r\n".as_slice(),
        ];
        for original in messages {
            let mut quoted = Vec::new();
            append_mboxrd_message(&mut quoted, original);
            let mut restored = Vec::new();
            let mut start = 0;
            while start < quoted.len() {
                let end = quoted[start..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(quoted.len(), |offset| start + offset + 1);
                let line = &quoted[start..end];
                let content = line.strip_suffix(b"\n").unwrap_or(line);
                let content = content.strip_suffix(b"\r").unwrap_or(content);
                let from_offset = content.iter().take_while(|byte| **byte == b'>').count();
                if from_offset > 0 && content[from_offset..].starts_with(b"From ") {
                    restored.extend_from_slice(&line[1..]);
                } else {
                    restored.extend_from_slice(line);
                }
                start = end;
            }
            assert_eq!(restored, original);
        }
    }

    #[test]
    fn all_folder_search_returns_each_result_with_mailbox_identity() {
        let (server, _) = start_test_server(vec![]);
        let body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "query": "identity",
            "scope": "all",
            "limit": 20
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/search",
            &[("X-Robotou-Token", server.token())],
            Some(&body),
        );
        assert_eq!(response.status, 200);
        let data = response.json();
        assert_eq!(data["scope"], "all");
        assert_eq!(data["messages"][0]["folder"], "Archive");
        assert_eq!(data["messages"][0]["uid_validity"], 1);
    }

    #[test]
    fn all_folder_search_does_not_compare_uids_across_mailboxes_on_date_ties() {
        let (server, mock) = start_test_server(vec![]);
        {
            let mut backend = mock.lock().unwrap();
            for (folder, uid) in [("INBOX", 1), ("Archive", 900)] {
                let messages = backend
                    .messages
                    .get_mut(&("me@example.com".into(), folder.into()))
                    .unwrap();
                messages.truncate(1);
                messages[0].date = 123;
                messages[0].subject = "tied".into();
                messages[0].uid = uid;
            }
        }
        let body = serde_json::to_vec(&json!({
            "account": "me@example.com", "query": "tied", "scope": "all", "limit": 1
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/search",
            &[("X-Robotou-Token", server.token())],
            Some(&body),
        );
        let data = response.json();
        assert_eq!(data["total"], 2);
        assert_eq!(data["messages"][0]["folder"], "INBOX");
        assert_eq!(data["messages"][0]["uid"], 1);
    }

    #[test]
    fn all_folder_search_collects_top_k_across_folders_and_reports_scope_caps() {
        let (server, mock) = start_test_server(vec![]);
        {
            let mut backend = mock.lock().unwrap();
            let mut old = backend
                .messages
                .get(&("me@example.com".into(), "INBOX".into()))
                .unwrap()[0]
                .clone();
            old.subject = "identity old".into();
            old.date = 1;
            backend
                .messages
                .insert(("me@example.com".into(), "INBOX".into()), vec![old]);
        }
        let body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "query": "identity",
            "scope": "all",
            "limit": 1
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/search",
            &[("X-Robotou-Token", server.token())],
            Some(&body),
        );
        let data = response.json();
        assert_eq!(data["messages"][0]["folder"], "Archive");
        assert_eq!(data["truncated"], true);

        {
            let mut backend = mock.lock().unwrap();
            let folders = backend.folders.get_mut("me@example.com").unwrap();
            for index in 0..51 {
                folders.push(MailFolderInfo {
                    name: format!("Bulk/{index}"),
                    shown: format!("Bulk/{index}"),
                    delimiter: Some("/".into()),
                    special_use: false,
                    role: None,
                    unread: Some(0),
                    total: Some(0),
                });
            }
            let mut beyond_cap = backend
                .messages
                .get(&("me@example.com".into(), "Archive".into()))
                .unwrap()[0]
                .clone();
            beyond_cap.subject = "identity beyond folder cap".into();
            backend.messages.insert(
                ("me@example.com".into(), "Bulk/50".into()),
                vec![beyond_cap],
            );
        }
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/search",
            &[("X-Robotou-Token", server.token())],
            Some(&body),
        );
        let capped = response.json();
        assert_eq!(capped["truncated"], true);
        assert!(capped["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| { message["folder"] != "Bulk/50" }));
    }

    #[test]
    fn mail_page_links_and_serves_the_embedded_favicon() {
        assert!(SPA_HTML.contains("rel=\"icon\" href=\"/favicon.ico\""));
        let response = favicon_response();
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/x-icon");
        assert_eq!(
            response.body,
            include_bytes!("../../../robotou-core/assets/robotou.ico")
        );
    }

    #[test]
    fn app_page_serves_full_spa_with_security_headers_and_sandboxed_iframe() {
        let (server, _) = start_test_server(vec![]);

        // /app without token -> 401
        let unauth = raw_request(server.addr(), "GET", "/app", &[], None);
        assert_eq!(unauth.status, 401);

        // /app?token=... -> 200 with independent tree, list, reader/composer and Agent regions.
        let r = raw_request(
            server.addr(),
            "GET",
            &format!("/app?token={}", server.token()),
            &[],
            None,
        );
        assert_eq!(r.status, 200);
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(r.header("x-frame-options"), Some("DENY"));
        let html = r.text();
        assert!(html.contains("robotou Mail"));
        assert!(html.contains("Mail Agent"));
        assert!(html.contains("allow-popups allow-popups-to-escape-sandbox"));
        assert!(html.contains("/api/message/html"));
        assert!(html.contains("Open Agent Draft"));
        assert!(html.contains("class=\"mail-grid\""));
        assert!(html.contains("class=\"tree-pane\""));
        assert!(html.contains("class=\"message-pane\""));
        assert!(html.contains("class=\"center\""));
        assert!(html.contains("/api/folders?account="));
        assert!(!html.contains("__ROBOTOU_I18N_JSON__"));
        assert!(!html.contains("__ROBOTOU_LOCALE_JSON__"));
        assert!(!html.contains("__ROBOTOU_HTML_LANG__"));
        // Must not embed external CDN script/style links.
        assert!(!html.contains("https://cdn."));
        assert!(!html.contains("http://cdn."));
    }

    #[test]
    fn app_page_captures_each_selected_locale_without_changing_global_language() {
        use robotou_core::i18n::{current, with_lang, Lang};

        let before = current();
        for (lang, phrases) in [
            (
                Lang::En,
                ["Accounts and folders", "Cancel", "Close", "Notifications"],
            ),
            (Lang::ZhCn, ["账户与文件夹", "取消", "关闭", "通知"]),
        ] {
            let (server, _) = with_lang(lang, || start_test_server(vec![]));
            let page = raw_request(
                server.addr(),
                "GET",
                &format!("/app?token={}", server.token()),
                &[],
                None,
            );
            assert_eq!(page.status, 200);
            let html = page.text();
            assert!(html.contains(&format!("const WEB_LOCALE = \"{}\"", lang.code())));
            for phrase in phrases {
                assert!(
                    html.contains(phrase),
                    "{} page dictionary: {html}",
                    lang.code()
                );
            }
        }
        assert_eq!(current(), before);
    }

    #[test]
    fn message_html_enforces_strict_csp_and_inlines_cid_images_and_attachment_downloads() {
        let (server, _) = start_test_server(vec![]);

        // Default pictures=0 blocks remote images and scripts, inlines cid: image.
        let r0 = raw_request(
            server.addr(),
            "GET",
            &format!(
                "/api/message/html?account=me@example.com&folder=INBOX&uid=10&pictures=0&token={}",
                server.token()
            ),
            &[],
            None,
        );
        assert_eq!(r0.status, 200);
        let csp0 = r0.header("content-security-policy").unwrap();
        assert!(csp0.contains("default-src 'none'"), "{csp0}");
        assert!(csp0.contains("img-src data:;"), "{csp0}");
        assert!(csp0.contains("form-action 'none'"), "{csp0}");
        assert!(
            csp0.contains("sandbox allow-popups allow-popups-to-escape-sandbox"),
            "{csp0}"
        );
        assert!(!csp0.contains("allow-scripts"), "{csp0}");
        let body0 = r0.text();
        assert!(body0.contains("Hello Launch"));
        assert!(body0.contains("data:image/png;base64,aGk="));

        // pictures=1 switches img-src to allow http:/https: images only.
        let r1 = raw_request(
            server.addr(),
            "GET",
            &format!(
                "/api/message/html?account=me@example.com&folder=INBOX&uid=10&pictures=1&token={}",
                server.token()
            ),
            &[],
            None,
        );
        assert_eq!(r1.status, 200);
        let csp1 = r1.header("content-security-policy").unwrap();
        assert!(csp1.contains("default-src 'none'"), "{csp1}");
        assert!(csp1.contains("img-src data: https: http:;"), "{csp1}");
        assert!(!csp1.contains("allow-scripts"), "{csp1}");

        // Attachment download works with Content-Disposition: attachment (index 1 is notes.txt
        // after the inline image/png part at index 0).
        let att = raw_request(
            server.addr(),
            "GET",
            &format!(
                "/api/attachment?account=me@example.com&folder=INBOX&uid=10&index=1&token={}",
                server.token()
            ),
            &[],
            None,
        );
        assert_eq!(att.status, 200);
        assert_eq!(
            att.header("content-disposition"),
            Some("attachment; filename=\"notes.txt\"")
        );
        assert!(att.text().contains("Secret launch notes"));
    }

    #[test]
    fn api_endpoints_end_to_end_mail_and_mutations() {
        let (server, mock) = start_test_server(vec![]);
        let tok = server.token();

        // GET /api/state
        let st = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(st.status, 200);
        let st_json = st.json();
        assert_eq!(st_json["locked"], false);
        assert_eq!(st_json["active_account"], "me@example.com");
        assert_eq!(st_json["folders"].as_array().unwrap().len(), 4);

        // GET /api/folders is read-only and can expand an account without switching the active
        // reading target.
        let folders = raw_request(
            server.addr(),
            "GET",
            "/api/folders?account=me@example.com",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(folders.status, 200);
        assert_eq!(folders.json()["folders"].as_array().unwrap().len(), 4);
        let state_after_folders = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(
            state_after_folders.json()["active_account"],
            "me@example.com"
        );
        assert_eq!(state_after_folders.json()["active_folder"], "INBOX");

        let review_state = || {
            let shared = server.state();
            let state = shared.lock().unwrap();
            (
                state.active_account.clone(),
                state.active_folder.clone(),
                state.selected_uid,
                state.selected_subject.clone(),
                state.known_uids.clone(),
                state.unread_counts.clone(),
            )
        };
        let before = review_state();
        for url in [
            "/api/messages?review=1&account=me@example.com&folder=Drafts",
            "/api/messages?review=1&account=me@example.com&folder=INBOX",
            "/api/message?review=1&account=me@example.com&folder=INBOX&uid=10&uid_validity=1",
        ] {
            let response =
                raw_request(server.addr(), "GET", url, &[("X-Robotou-Token", tok)], None);
            assert_eq!(response.status, 200);
            let data = response.json();
            if url.contains("uid=10") {
                assert_eq!(data["subject"], "Project Launch");
                assert!(data.get("has_html").is_none());
            } else {
                assert_eq!(data["uid_validity"], 1);
                assert!(data["messages"].is_array());
            }
            assert_eq!(review_state(), before);
        }

        // GET /api/messages (threaded=1)
        let list = raw_request(
            server.addr(),
            "GET",
            "/api/messages?account=me@example.com&folder=INBOX&limit=20&threaded=1",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(list.status, 200);
        let list_json = list.json();
        assert_eq!(list_json["messages"].as_array().unwrap().len(), 2);
        assert_eq!(list_json["threads"].as_array().unwrap().len(), 1);
        assert_eq!(list_json["unread_count"], 1);
        assert_eq!(list_json["messages"][0]["preview"]["state"], "available");
        assert_eq!(
            list_json["messages"][0]["preview"]["text"],
            "Real launch preview"
        );

        // POST /api/search
        let search_body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "folder": "INBOX",
            "query": "Project",
            "unread_only": true,
            "has_attachment": true
        }))
        .unwrap();
        let search = raw_request(
            server.addr(),
            "POST",
            "/api/search",
            &[("X-Robotou-Token", tok)],
            Some(&search_body),
        );
        assert_eq!(search.status, 200);
        let search_json = search.json();
        assert_eq!(search_json["messages"].as_array().unwrap().len(), 1);
        assert_eq!(search_json["messages"][0]["uid"], 10);

        // GET /api/message
        let msg = raw_request(
            server.addr(),
            "GET",
            "/api/message?account=me@example.com&folder=INBOX&uid=10",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(msg.status, 200);
        let msg_json = msg.json();
        assert_eq!(msg_json["subject"], "Project Launch");
        assert_eq!(msg_json["has_html"], true);
        let att_names: Vec<&str> = msg_json["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["name"].as_str())
            .collect();
        assert!(att_names.contains(&"notes.txt"), "{att_names:?}");

        // Reader resources are bound to the list's UIDVALIDITY, so a reused UID cannot read a
        // different mailbox generation.
        for path in [
            "/api/message?account=me@example.com&folder=INBOX&uid=10&uid_validity=999",
            "/api/message?review=1&account=me@example.com&folder=INBOX&uid=10&uid_validity=999",
            "/api/message/html?account=me@example.com&folder=INBOX&uid=10&uid_validity=999&pictures=0",
            "/api/attachment?account=me@example.com&folder=INBOX&uid=10&uid_validity=999&index=1",
        ] {
            let stale = raw_request(
                server.addr(),
                "GET",
                path,
                &[("X-Robotou-Token", tok)],
                None,
            );
            assert_eq!(stale.status, 409, "stale reader resource: {path}");
        }
        let offscreen_read = raw_request(
            server.addr(),
            "GET",
            "/api/message?account=me@example.com&folder=Archive&uid=10&uid_validity=1",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(offscreen_read.status, 200);
        assert_eq!(offscreen_read.json()["subject"], "Archived identity");
        let after_offscreen = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(after_offscreen.json()["active_folder"], "INBOX");

        // POST /api/draft/save (with base64 attachment)
        let draft_body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "to": "alice@example.com",
            "subject": "Draft Subject",
            "body": "Work in progress",
            "attachments": [{ "name": "hello.txt", "data_base64": "aGVsbG8=" }]
        }))
        .unwrap();
        let draft = raw_request(
            server.addr(),
            "POST",
            "/api/draft/save",
            &[("X-Robotou-Token", tok)],
            Some(&draft_body),
        );
        assert_eq!(draft.status, 200);
        assert_eq!(draft.json()["ok"], true);

        // POST /api/folder/create
        let folder_body = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "name": "Receipts"
        }))
        .unwrap();
        let created = raw_request(
            server.addr(),
            "POST",
            "/api/folder/create",
            &[("X-Robotou-Token", tok)],
            Some(&folder_body),
        );
        assert_eq!(created.status, 200);
        assert_eq!(created.json()["ok"], true);

        // Verify mutations recorded on mock backend.
        let guard = mock.lock().unwrap();
        assert_eq!(guard.mutations.len(), 2);
        assert!(matches!(guard.mutations[0], MailMutation::SaveDraft { .. }));
        assert!(matches!(
            guard.mutations[1],
            MailMutation::CreateFolder { ref name, .. } if name == "Receipts"
        ));
        assert_eq!(
            guard.recorded_attachments,
            vec![vec!["hello.txt".to_string()]]
        );
    }

    #[test]
    fn web_send_returns_structured_sent_copy_unknown_success() {
        let (server, mock) = start_test_server(Vec::new());
        mock.lock().unwrap().sent_copy_unknown = true;
        let body = serde_json::to_vec(&json!({
            "to": "alice@example.com",
            "subject": "Partial",
            "body": "Sent"
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/send",
            &[("X-Robotou-Token", server.token())],
            Some(&body),
        );

        assert_eq!(response.status, 200);
        let json = response.json();
        assert_eq!(json["ok"], true);
        assert_eq!(json["copy_outcome"], "unknown");
    }

    #[test]
    fn unknown_mutation_response_has_stable_code_and_retry_blocking_status() {
        let response = HttpResponse::mutation_error(MailMutationError::UnknownOutcome(
            "the operation may have completed".into(),
        ));
        assert_eq!(response.status, 500);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["code"], "mutation_outcome_unknown");
        assert_eq!(body["error"], "the operation may have completed");

        let definite = HttpResponse::mutation_error(MailMutationError::Definite("refused".into()));
        assert_eq!(definite.status, 500);
        let body: Value = serde_json::from_slice(&definite.body).unwrap();
        assert!(body.get("code").is_none());
    }

    #[test]
    fn web_change_target_control_is_explicit_and_navigation_does_not_retarget() {
        let (server, _mock) = start_test_server(Vec::new());
        {
            let mut state = server.state.lock().unwrap();
            state.active_account = Some("me@example.com".into());
            state.active_folder = "INBOX".into();
            state.sync_agent_context();
        }
        let first = raw_request(
            server.addr(),
            "POST",
            "/api/agent/target",
            &[("X-Robotou-Token", server.token())],
            Some(b"{}"),
        );
        assert_eq!(first.status, 200);
        assert_eq!(first.json()["snapshot"]["target"]["folders"][0], "INBOX");

        {
            let mut state = server.state.lock().unwrap();
            state.active_folder = "Archive".into();
            state.sync_agent_context();
            assert_eq!(
                state.agent_snapshot().unwrap().target.unwrap().folders,
                vec!["INBOX".to_string()]
            );
        }
        let changed = raw_request(
            server.addr(),
            "POST",
            "/api/agent/target",
            &[("X-Robotou-Token", server.token())],
            Some(b"{}"),
        );
        assert_eq!(changed.status, 200);
        assert_eq!(
            changed.json()["snapshot"]["target"]["folders"][0],
            "Archive"
        );
    }

    #[test]
    fn server_progresses_agent_after_web_client_goes_away() {
        let (server, _mock) = start_test_server(vec![
            tool_turn(vec![(
                "read-1",
                "mail_read_message",
                json!({"folder": "INBOX", "uid": 10}),
            )]),
            FakeReply::text(&["Finished in the background."]),
        ]);
        let body = serde_json::to_vec(&json!({
            "text": "Read this message",
            "account": "me@example.com",
            "folder": "INBOX",
            "uid": 10
        }))
        .unwrap();
        let response = raw_request(
            server.addr(),
            "POST",
            "/api/agent/send",
            &[("X-Robotou-Token", server.token())],
            Some(&body),
        );
        assert_eq!(response.status, 200);

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let done = {
                let state = server.state.lock().unwrap();
                state.agent.as_ref().is_some_and(|agent| {
                    matches!(agent.status(), SessionStatus::Idle)
                        && agent.items().iter().any(|item| {
                            matches!(
                                item,
                                crate::agent::MailChatItem::Assistant { text, .. }
                                    if text.contains("Finished in the background")
                            )
                        })
                })
            };
            if done {
                break;
            }
            assert!(Instant::now() < deadline, "background Agent did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn web_agent_settings_requests_one_native_dialog_only_while_unlocked() {
        let (server, _mock) = start_test_server(vec![]);
        let request = || {
            raw_request(
                server.addr(),
                "POST",
                "/api/agent/settings",
                &[("X-Robotou-Token", server.token())],
                Some(b"{}"),
            )
        };
        assert!(!server.take_agent_settings());
        assert_eq!(request().status, 200);
        assert!(server.take_agent_settings());
        assert!(!server.take_agent_settings());
        server.lock_session();
        assert_ne!(request().status, 200);
        assert!(!server.take_agent_settings());
    }

    #[test]
    fn api_agent_send_approve_and_reject_end_to_end() {
        let (server, mock) = start_test_server(vec![
            // Turn 1: propose changing a message in the captured folder (requires confirmation)
            tool_turn(vec![(
                "call-1",
                "mail_set_flags",
                json!({ "folder": "INBOX", "uids": [10], "read": true }),
            )]),
            // After approval -> assistant confirms
            FakeReply::text(&["Marked the message read as requested."]),
            // Turn 2: propose deleting a message -> user rejects
            tool_turn(vec![(
                "call-2",
                "mail_delete_messages",
                json!({ "folder": "INBOX", "uids": [10], "permanent": true }),
            )]),
            // After rejection -> assistant acknowledges refusal
            FakeReply::text(&["Understood, I did not delete the message."]),
        ]);
        let tok = server.token();

        // 1. Send message -> agent pauses waiting for confirmation.
        let send_body = serde_json::to_vec(&json!({
            "text": "Mark this message read",
            "account": "me@example.com",
            "folder": "INBOX",
            "uid": 10,
            "subject": "Project Launch"
        }))
        .unwrap();
        let r = raw_request(
            server.addr(),
            "POST",
            "/api/agent/send",
            &[("X-Robotou-Token", tok)],
            Some(&send_body),
        );
        assert_eq!(r.status, 200);

        let waiting = wait_agent_state(&server, |v| {
            v["snapshot"]["status"]["state"] == "waiting_confirmation"
        });
        let action_id = waiting["snapshot"]["pending_action"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let busy_state = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(
            busy_state.json()["idle_deferred"],
            false,
            "waiting approval is busy UI state, not leased work"
        );
        // Before approval, zero mutations have executed!
        assert!(mock.lock().unwrap().mutations.is_empty());

        // 2. Approve via POST /api/agent/approve
        let approve_body = serde_json::to_vec(&json!({ "action_id": action_id })).unwrap();
        let apr = raw_request(
            server.addr(),
            "POST",
            "/api/agent/approve",
            &[("X-Robotou-Token", tok)],
            Some(&approve_body),
        );
        assert_eq!(apr.status, 200);
        let done1 = wait_agent_state(&server, |v| v["snapshot"]["status"]["state"] == "idle");
        assert_eq!(done1["snapshot"]["pending_action"], Value::Null);
        assert_eq!(mock.lock().unwrap().mutations.len(), 1);

        // 3. Second turn: propose permanent delete, then reject via POST /api/agent/reject.
        let send2 = serde_json::to_vec(&json!({ "text": "Delete message 10" })).unwrap();
        let r2 = raw_request(
            server.addr(),
            "POST",
            "/api/agent/send",
            &[("X-Robotou-Token", tok)],
            Some(&send2),
        );
        assert_eq!(r2.status, 200);
        let waiting2 = wait_agent_state(&server, |v| {
            v["snapshot"]["status"]["state"] == "waiting_confirmation"
        });
        let reject_id = waiting2["snapshot"]["pending_action"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let rej_body = serde_json::to_vec(&json!({
            "action_id": reject_id,
            "reason": "Keep that message"
        }))
        .unwrap();
        let rej = raw_request(
            server.addr(),
            "POST",
            "/api/agent/reject",
            &[("X-Robotou-Token", tok)],
            Some(&rej_body),
        );
        assert_eq!(rej.status, 200);
        let _done2 = wait_agent_state(&server, |v| v["snapshot"]["status"]["state"] == "idle");

        // Still only the 1 approved mutation executed — rejected delete NEVER touched backend!
        assert_eq!(mock.lock().unwrap().mutations.len(), 1);

        // SSE endpoint responds with event-stream snapshot (using ?once=1 for deterministic test).
        let sse = raw_request(
            server.addr(),
            "GET",
            &format!("/api/agent/events?once=1&token={tok}"),
            &[],
            None,
        );
        assert_eq!(sse.status, 200);
        assert!(sse
            .header("content-type")
            .unwrap()
            .starts_with("text/event-stream"));
        assert!(sse.text().contains("event: snapshot"));
    }

    #[test]
    fn launcher_detects_headless_ssh_and_prefers_app_mode_browser() {
        // Linux headless / SSH without DISPLAY or WAYLAND_DISPLAY -> false
        assert!(!detect_gui_available_for_platform(false, false, &|_| None));
        assert!(!detect_gui_available_for_platform(false, false, &|k| {
            if k == "SSH_CONNECTION" {
                Some("1.2.3.4 55555 5.6.7.8 22".into())
            } else {
                None
            }
        }));
        // Linux with DISPLAY or WAYLAND_DISPLAY -> true
        assert!(detect_gui_available_for_platform(false, false, &|k| {
            (k == "DISPLAY").then(|| ":0".into())
        }));
        assert!(detect_gui_available_for_platform(false, false, &|k| {
            (k == "WAYLAND_DISPLAY").then(|| "wayland-0".into())
        }));
        // Windows interactive vs SSH
        assert!(detect_gui_available_for_platform(true, false, &|_| None));
        assert!(!detect_gui_available_for_platform(true, false, &|k| {
            (k == "SSH_CONNECTION").then(|| "1.2.3.4".into())
        }));
        // Explicit override env forces headless
        assert!(!detect_gui_available_with(|k| match k {
            "DISPLAY" => Some(":0".into()),
            "ROBOTOU_MAIL_WEB_HEADLESS" => Some("1".into()),
            _ => None,
        }));

        // When GUI unavailable -> Unavailable without calling spawner.
        let mode = launch_mail_window_with(
            "http://127.0.0.1:9999/app?token=t",
            false,
            &|_| Some("/usr/bin/chromium".into()),
            &|_, _| panic!("must not spawn in headless mode"),
        );
        assert!(matches!(mode, LaunchMode::Unavailable(_)));

        // When GUI available and Chromium is present -> prefers --app=<url> AppWindow.
        let captured = Mutex::new(Vec::<(String, Vec<String>)>::new());
        let mode = launch_mail_window_with(
            "http://127.0.0.1:9999/app?token=t",
            true,
            &|bin| {
                matches!(bin, "google-chrome" | "chrome").then(|| "/usr/bin/google-chrome".into())
            },
            &|bin, args| {
                captured
                    .lock()
                    .unwrap()
                    .push((bin.to_string(), args.to_vec()));
                Ok(())
            },
        );
        assert_eq!(mode, LaunchMode::AppWindow("/usr/bin/google-chrome".into()));
        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            vec![
                "--app=http://127.0.0.1:9999/app?token=t".to_string(),
                "--new-window".to_string()
            ]
        );

        // When no Chromium-family browser exists -> falls back to system browser.
        let mode_sys = launch_mail_window_with(
            "http://127.0.0.1:9999/app?token=t",
            true,
            &|bin| {
                matches!(bin, "xdg-open" | "open" | "rundll32").then(|| format!("/usr/bin/{bin}"))
            },
            &|_, _| Ok(()),
        );
        assert!(matches!(mode_sys, LaunchMode::SystemBrowser(_)));

        // When spawning fails -> Unavailable (triggers TUI fallback).
        let mode_fail = launch_mail_window_with(
            "http://127.0.0.1:9999/app?token=t",
            true,
            &|_| None,
            &|_, _| Err("boom".into()),
        );
        assert!(matches!(mode_fail, LaunchMode::Unavailable(_)));
    }

    #[test]
    fn api_lock_folder_ops_send_and_flags_work() {
        let (server, mock) = start_test_server(vec![]);
        let tok = server.token();

        // POST /api/message/flags
        let flags_body = serde_json::to_vec(&json!({
            "folder": "INBOX",
            "uids": [10, 11],
            "read": true,
            "starred": false
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/message/flags",
                &[("X-Robotou-Token", tok)],
                Some(&flags_body)
            )
            .status,
            200
        );

        // POST /api/message/move
        let move_body = serde_json::to_vec(&json!({
            "from_folder": "INBOX",
            "to_folder": "Archive",
            "uids": [11]
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/message/move",
                &[("X-Robotou-Token", tok)],
                Some(&move_body)
            )
            .status,
            200
        );

        // POST /api/message/delete
        let del_body = serde_json::to_vec(&json!({
            "folder": "INBOX",
            "uids": [10],
            "permanent": false
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/message/delete",
                &[("X-Robotou-Token", tok)],
                Some(&del_body)
            )
            .status,
            200
        );

        // POST /api/send validates recipient and sends
        let bad_send = serde_json::to_vec(&json!({
            "to": "not-an-email",
            "subject": "Hi",
            "body": "Body"
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/send",
                &[("X-Robotou-Token", tok)],
                Some(&bad_send)
            )
            .status,
            400
        );

        let good_send = serde_json::to_vec(&json!({
            "to": "alice@example.com",
            "subject": "Hi",
            "body": "Body"
        }))
        .unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/send",
                &[("X-Robotou-Token", tok)],
                Some(&good_send)
            )
            .status,
            200
        );

        // Folder rename, delete (INBOX rejected with 400), empty
        let ren = serde_json::to_vec(&json!({ "from": "Old", "to": "New" })).unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/folder/rename",
                &[("X-Robotou-Token", tok)],
                Some(&ren)
            )
            .status,
            200
        );
        let del_inbox = serde_json::to_vec(&json!({ "name": "INBOX" })).unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/folder/delete",
                &[("X-Robotou-Token", tok)],
                Some(&del_inbox)
            )
            .status,
            400
        );
        let del_folder = serde_json::to_vec(&json!({ "name": "New" })).unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/folder/delete",
                &[("X-Robotou-Token", tok)],
                Some(&del_folder)
            )
            .status,
            200
        );
        let empty = serde_json::to_vec(&json!({ "folder": "Trash" })).unwrap();
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/folder/empty",
                &[("X-Robotou-Token", tok)],
                Some(&empty)
            )
            .status,
            200
        );
        assert_eq!(mock.lock().unwrap().mutations.len(), 7);

        // POST /api/lock locks vault, clears Agent/backend state, and retains a locked shell.
        assert_eq!(
            raw_request(
                server.addr(),
                "POST",
                "/api/lock",
                &[("X-Robotou-Token", tok)],
                Some(b"{}")
            )
            .status,
            200
        );
        assert!(server.is_locked());
        assert!(server.is_running());
        assert!(server.state().lock().unwrap().is_locked());
        assert!(server.state().lock().unwrap().backend_released);

        let rejected = raw_request(
            server.addr(),
            "GET",
            "/api/messages?folder=INBOX",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(rejected.status, 423);
        let retained = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", tok)],
            None,
        );
        assert_eq!(retained.status, 200);
        assert_eq!(retained.json()["locked"], true);
    }

    #[test]
    fn server_shuts_down_cleanly_on_drop_and_releases_port() {
        let (server, _) = start_test_server(vec![]);
        let addr = server.addr();
        let tok = server.token().to_string();

        let ok = raw_request(
            addr,
            "GET",
            "/api/state",
            &[("X-Robotou-Token", &tok)],
            None,
        );
        assert_eq!(ok.status, 200);

        let state = server.state();
        drop(server);

        assert!(
            state.lock().unwrap().is_locked(),
            "dropping server must lock state and clear Agent session"
        );
        // After drop, accepting thread has joined and the address can be rebound. Parallel tests
        // may briefly receive the same ephemeral port, so wait for that unrelated listener too.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match TcpListener::bind(addr) {
                Ok(listener) => {
                    drop(listener);
                    break;
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::AddrInUse
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("released Web Mail address did not become bindable: {error}"),
            }
        }
    }

    fn javascript_function(name: &str) -> &str {
        let async_marker = format!("async function {name}(");
        let marker = format!("function {name}(");
        let start = SPA_HTML
            .find(&async_marker)
            .or_else(|| SPA_HTML.find(&marker))
            .expect("JavaScript function exists");
        let body = &SPA_HTML[start..];
        // A default argument such as `fallback = {}` is not the function body.
        let open = body.find(") {").expect("function body starts") + 2;
        let mut depth = 0usize;
        for (offset, ch) in body[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &body[..open + offset + 1];
                    }
                }
                _ => {}
            }
        }
        panic!("unterminated JavaScript function {name}")
    }

    #[test]
    fn spa_recovery_is_bounded_and_requires_a_confirmed_session() {
        let mut script = String::from("'use strict';\n");
        for name in [
            "stopLifecycleWork",
            "clearSensitiveClientState",
            "showPrivacyOverlay",
            "hidePrivacyOverlay",
            "enterConfirmedLock",
            "enterTransportUncertain",
            "scheduleReadRecovery",
            "recoverReadOnly",
            "retryService",
            "localizedApiError",
            "revalidateEstimatedLock",
            "api",
            "mutationApi",
            "refreshState",
            "loadContacts",
            "regroupFolder",
            "groupLoadedMessages",
            "folderPage",
            "loadMessages",
            "buildUrl",
            "connectAgentStream",
            "startBackgroundPolling",
            "setServiceStatus",
            "confirmLockAndReadOutcomes",
        ] {
            script.push_str(javascript_function(name));
            script.push('\n');
        }
        let start = SPA_HTML.find("const state = {").unwrap();
        let end = SPA_HTML[start..].find("\n  };").unwrap();
        script.push_str(&SPA_HTML[start..start + end + 5]);
        script.push_str(r#"
const assert = require('node:assert/strict');
const historyObserver = null;
const document = {title:'(7) robotou Mail'};
const TOKEN = 'synthetic', READ_RETRY_DELAYS = [1, 2, 3];
const noop = () => {}, hasActiveSearch = () => false;
const t = (key, vars = {}) => key.replace('{action}', vars.action);
const renderAgent = noop, renderAccountTree = noop, renderMessages = noop,
      resetIdleWarning = noop, closeMailboxCheck = noop, closeSafeDialog = noop,
      renderLockedMutationOutcomes = noop, requestAnimationFrame = noop, showToast = noop;
const elements = new Map();
function $(id) {
  if (!elements.has(id)) elements.set(id, {style:{}, classList:{add:noop,remove:noop}, focus:noop});
  return elements.get(id);
}
let selectionAnchor = 'first';
const messageMenu = $('messageMenu');
messageMenu.open = true;
messageMenu.close = () => { messageMenu.open = false; };
let recoveryFinished = false;
process.once('beforeExit', () => assert.ok(recoveryFinished, 'recovery stalled'));
const timers = [];
const setTimeout = (run, delay) => {
  const timer = {run, delay};
  timers.push(timer);
  return timer;
}, setInterval = setTimeout;
function clearTimeout(timer) { if (timer) timer.cancelled = true; }
const clearInterval = clearTimeout;
class EventSource {
  addEventListener(type, callback) { this[type] = callback; }
  close() { this.closed = true; }
}
const live = {locked:false, session_generation:7, accounts:[], active_account:'a', active_folder:'INBOX', folders:[]};
let session = live, listDown = true, writes = 0, lists = 0, stall = null;
let heldRequest;
function holdNextRequest() {
  let resolve, reject;
  heldRequest = new Promise((ok, fail) => { resolve = ok; reject = fail; });
  return {resolve, reject};
}
async function fetch(path, opts) {
  if (opts.method === 'POST') {
    assert.ok(!opts.signal);
    writes++;
  }
  if (stall && path.startsWith(stall.path)) {
    const wait = () => new Promise((resolve, reject) => {
      opts.signal.addEventListener('abort', () => reject(Error('deadline')));
      stall.ready(timers.at(-1));
    });
    return stall.body ? {ok:true, json:wait} : wait();
  }
  if (heldRequest) {
    const pending = heldRequest;
    heldRequest = null;
    return pending;
  }
  if (opts.method === 'POST') throw Error('lost acknowledgement');
  if (path.startsWith('/api/messages?')) {
    lists++;
    if (listDown === 'body') return {ok:true, json:async () => { throw TypeError('body interrupted'); }};
    if (listDown) throw Error('list unreachable');
    return {ok:true, json:async () => ({messages:[]})};
  }
  if (!session) throw Error('state unreachable');
  return {ok:true, json:async () => session};
}
(async () => {
  const failures = [];
  function check(ok, message) { if (!ok) failures.push(message); }
  await refreshState();
  await assert.rejects(mutationApi('/api/send', {}, 'Send'), e => e.outcomeUnknown);
  assert.ok(state.hidden && !state.locked && state.mutationUnknown);
  assert.equal(messageMenu.open, false);
  assert.equal(selectionAnchor, null);
  for (const delay of READ_RETRY_DELAYS) {
    const timer = state.readRetryTimer;
    assert.ok(timer && !timer.cancelled);
    check(timer.delay === delay, 'retry budget restarted after /state alone');
    await timer.run();
    assert.ok(state.hidden && !state.locked);
  }
  check(!state.readRetryTimer && !state.pollTimer && !state.sse, 'partial recovery kept retrying');
  assert.equal(lists, READ_RETRY_DELAYS.length);
  // A successful HTTP response is not by itself proof of an unlocked session.
  listDown = false;
  session = {};
  await retryService();
  check(state.hidden && !state.locked, 'missing lock status revealed mail');
  enterTransportUncertain();
  const pending = state.readRetryTimer;
  session = live;
  await retryService();
  check(!state.readRetryTimer && pending?.cancelled, 'manual recovery left an old retry queued');
  assert.ok(!state.hidden && state.pollTimer && state.sse);
  assert.ok(state.mutationUnknown);
  function checkSendWarning(context) {
    const status = $('serviceStatus');
    check(status.className.includes('danger') &&
          status.textContent === 'Send result unknown. Check before trying again.',
          context + ' hid the unresolved send warning');
  }
  checkSendWarning('recovery');
  await assert.rejects(mutationApi('/api/send', {}, 'Send'));
  assert.equal(writes, 1);
  // Fetch can resolve at the headers and lose the connection during the body.
  listDown = 'body';
  await loadMessages(true);
  check(state.hidden && !state.locked && state.readRetryTimer, 'truncated body left mailbox visible');
  listDown = false;
  await retryService();
  assert.equal(writes, 1);
  // Hung headers and stalled JSON must both let bounded recovery advance.
  for (const [path, body, ms] of [['/api/state', false, 15000], ['/api/messages', true, 30000]]) {
    enterTransportUncertain();
    const ready = new Promise(resolve => { stall = {path, body, ready:resolve}; });
    const recovery = state.readRetryTimer.run();
    const timer = await ready;
    assert.equal(timer.delay, ms);
    assert.ok(!timer.cancelled);
    timer.run();
    await recovery;
    assert.ok(timer.cancelled && state.hidden && state.readRetryTimer);
    assert.equal(state.readRetryAttempt, 2);
    stall = null;
    await state.readRetryTimer.run();
    assert.ok(!state.hidden && state.mutationUnknown && !state.readRetryTimer);
    assert.equal(writes, 1);
  }
  assert.ok(timers.filter(timer => [15000,30000].includes(timer.delay)).every(timer => timer.cancelled));
  // Manual retry can win while the automatic /state request is already on the wire.
  for (const result of ['success', 'failure', 'truncated']) {
    enterTransportUncertain();
    const old = holdNextRequest();
    const automatic = state.readRetryTimer.run();
    await retryService();
    const {sse, pollTimer} = state;
    const before = lists;
    if (result === 'failure') old.reject(Error('late disconnect'));
    else old.resolve({ok:true, json:async () => {
      if (result === 'truncated') throw Error('late body failure');
      return live;
    }});
    await automatic;
    check(!state.hidden && !state.readRetryTimer && lists === before &&
          state.sse === sse && !sse.closed && state.pollTimer === pollTimer,
          'superseded retry disrupted recovered session: ' + result);
    if (state.hidden) await retryService();
  }
  // The deferred-lock timer has its own failure handler. A failure from a
  // previous session must reach it as stale, even if no JSON was received.
  for (const result of ['failure', 'truncated']) {
    session = {...live, idle_deferred:true, idle_deferred_millis_remaining:100};
    await refreshState();
    const lease = holdNextRequest();
    state.leaseRefreshTimer.run();
    enterTransportUncertain();
    session = live;
    await retryService();
    if (result === 'failure') lease.reject(Error('old lease disconnected'));
    else lease.resolve({ok:true, json:async () => { throw Error('old lease truncated'); }});
    await new Promise(setImmediate);
    check(!state.hidden && !state.readRetryTimer, 'stale lease check hid recovered mail: ' + result);
    if (state.hidden) await retryService();
  }
  const idleRead = holdNextRequest();
  const idle = revalidateEstimatedLock();
  enterTransportUncertain();
  await retryService();
  idleRead.resolve({ok:true, json:async () => live});
  await idle;
  check(!state.hidden && !state.readRetryTimer, 'stale idle check hid recovered mail');
  if (state.hidden) await retryService();
  await revalidateEstimatedLock();
  checkSendWarning('idle check');
  assert.equal(writes, 1);

  // Neither routine activity nor a failed background read resolves a write.
  setServiceStatus('Session activity confirmed by an explicit user action.');
  checkSendWarning('activity');
  const background = holdNextRequest();
  const poll = loadMessages(true);
  background.resolve({ok:false, status:503, json:async () => ({})});
  await poll;
  checkSendWarning('background 503');

  // Manual recovery may itself stall. Allow another attempt to take over.
  enterTransportUncertain();
  const held = holdNextRequest();
  const first = retryService();
  check($('overlayRetryBtn').style.display !== 'none', 'stalled manual recovery blocked retry');
  await retryService();
  held.reject(Error('superseded manual request'));
  await first;
  assert.ok(!state.hidden && !state.readRetryTimer && state.mutationUnknown);
  assert.equal(writes, 1);

  // A trusted lock notification is authoritative even if the outcome lookup fails.
  // Warn about an in-flight send immediately, not only when its response arrives.
  state.mutationUnknown = null; // user has checked the previous send
  const pendingSend = holdNextRequest();
  const send = mutationApi('/api/send', {}, 'Send');
  session = null;
  const stream = state.sse;
  await stream.locked({data:'{"locked":true}'});
  check(state.locked && state.hidden && !state.readRetryTimer && stream.closed,
        'confirmed lock was downgraded to a retryable connection error');
  check($('lockedText').textContent.includes('in-flight'), 'lock hid in-flight send warning');
  pendingSend.resolve({ok:true, json:async () => ({ok:true})});
  await assert.rejects(send, e => e.stale && e.outcomeUnknown);
  assert.ok(state.locked && state.hidden && !state.mutationUnknown && !state.readRetryTimer);
  assert.equal(writes, 2);
  assert.deepEqual(failures, []);
  recoveryFinished = true;
})().catch(error => { console.error(error); process.exitCode = 1; });
"#);
        run_spa_script(script);
    }

    #[test]
    fn spa_bulk_actions_follow_the_loaded_selection() {
        let mut script = String::from("'use strict';\n");
        for name in ["messageIdentity", "messageKey", "updateBulkControls"] {
            script.push_str(javascript_function(name));
            script.push('\n');
        }
        script.push_str(
            r#"
const assert = require('node:assert/strict');
const t = (key, vars) => key.replace('{count}', String(vars.count));
const elements = new Map();
function $(id) {
  if (!elements.has(id)) elements.set(id, {});
  return elements.get(id);
}
const state = {listStatus:'ready', selectedMessageKeys:new Set(), messages:[]};
const all = $('selectAllBox');
const document = {activeElement:null};
$('bulkActions').contains = node => [ $('bulkReadBtn'), $('bulkMoveBtn'), $('bulkExportBtn') ].includes(node);
$('msgList').focus = () => { document.activeElement = $('msgList'); };
function check(hidden, checked, mixed, disabled) {
  updateBulkControls();
  assert.deepEqual([$('bulkActions').hidden, all.checked, all.indeterminate, all.disabled],
                   [hidden, checked, mixed, disabled]);
}
check(true, false, false, true);
state.messages = [1, 2].map(uid => ({uid, account:'a', folder:'INBOX', uid_validity:7}));
check(true, false, false, false);
const select = m => state.selectedMessageKeys.add(messageKey(messageIdentity(m)));
select(state.messages[0]);
check(false, false, true, false);
assert.equal($('selectionCount').textContent, '1 selected');
assert.equal($('bulkMoveBtn').disabled, false);
document.activeElement = $('bulkMoveBtn');
state.messages[1].folder = 'Archive';
select(state.messages[1]);
check(false, true, false, false);
assert.equal($('selectionCount').textContent, '2 selected');
assert.equal($('bulkMoveBtn').disabled, true);
assert.equal($('bulkExportBtn').disabled, false);
assert.equal(document.activeElement, $('msgList'));
document.activeElement = $('bulkExportBtn');
check(false, true, false, false);
assert.equal(document.activeElement, $('bulkExportBtn'));
state.listStatus = 'loading';
check(true, false, false, true);
assert.equal($('selectionCount').textContent, '');
assert.equal(document.activeElement, $('msgList'));
state.listStatus = 'ready';
state.messages = [{...state.messages[0], uid_validity:8}];
check(true, false, false, false);
"#,
        );
        run_spa_script(script);
    }

    #[test]
    fn spa_distinguishes_sent_copy_uncertainty_from_an_unknown_send() {
        let mut script = String::from("'use strict';\n");
        for name in [
            "localizedAgentText",
            "sentCopyWarning",
            "renderLockedMutationOutcomes",
            "actionPresentation",
            "buildConfirmationCard",
            "renderAgent",
        ] {
            script.push_str(javascript_function(name));
            script.push('\n');
        }
        script.push_str(r#"
const assert = require('node:assert/strict');
const t = text => text;
function element() {
  return {
    style: {}, dataset: {}, children: [],
    append(...nodes) { this.children.push(...nodes); },
    appendChild(node) { this.children.push(node); }
  };
}
const document = { createElement: element };
const elements = new Map();
function $(id) {
  if (!elements.has(id)) elements.set(id, element());
  return elements.get(id);
}
const copy = { action_id: 'copy', code: 'succeeded', copy_outcome: 'unknown', account: 'private@example.test' };
const sent = { action_id: 'sent', code: 'succeeded' };
const unknown = { action_id: 'unknown', code: 'unknown' };
const warning = 'Email sent, but whether a copy was kept in Sent is unknown.';
const state = {
  agentAvailable: true, agentLeaseState: null, lockedMutationOutcomes: [],
  agent: {
    items: [{ kind: 'confirmation', decision: 'approved', action: { action: { kind: 'send_message' } }, outcome: copy }],
    mutation_outcomes: [copy, sent, unknown]
  }
};
renderAgent();
const [card, retained, success, uncertain] = $('agentTimeline').children;
assert.equal(retained.textContent, warning);
assert.equal(card.children.at(-1).children.at(-1).textContent, warning);
assert.equal(success.textContent, 'Mailbox change completed.');
assert.match(uncertain.textContent, /Mailbox change outcome is unknown/);
renderLockedMutationOutcomes([copy, sent]);
const recovery = $('lockedRecoveryText');
assert.ok(recovery.textContent.includes(warning));
assert.doesNotMatch(recovery.textContent, /private|repeat|trying again|resend/i);
renderLockedMutationOutcomes([copy, unknown]);
assert.ok(recovery.textContent.includes(warning));
assert.match(recovery.textContent, /Mailbox change outcome is unknown/);
assert.doesNotMatch(recovery.textContent, /private/);
renderLockedMutationOutcomes([sent]);
assert.ok(!recovery.textContent.includes(warning));
"#);
        run_spa_script(script);
    }

    #[test]
    fn spa_characterizes_dirty_draft_navigation_and_lock_clearing() {
        assert!(SPA_HTML.contains("function canLeaveDirtyDraft()"));
        assert!(SPA_HTML.contains("if (!await canLeaveDirtyDraft()) return;"));
        assert!(!SPA_HTML.contains("window.confirm("));
        assert!(SPA_HTML.contains("$('dialogCancelBtn').focus()"));
        assert!(SPA_HTML.contains("state.selectedMessageKeys.clear();"));

        let script = format!(
            r#"
'use strict';
const historyObserver = null;
let confirmResult = false;
global.confirmAction = async () => {{
  expect(state.confirmingDiscard, 'discard must pause autosave');
  return confirmResult;
}};
global.scheduleDraftSave = () => {{ global.resumed = true; }};
global.closeSafeDialog = () => {{}};
global.t = (text) => text;
const elements = new Map();
global.$ = (id) => {{
  if (!elements.has(id)) elements.set(id, {{
    textContent: 'private-dom', value: 'private-value', checked: true, disabled: false,
    style: {{}}, className: '', inert: false,
    classList: {{ add() {{}}, remove() {{}} }}, focus() {{}}
  }});
  return elements.get(id);
}};
global.clearTimeout = () => {{}};
global.clearInterval = () => {{}};
global.requestAnimationFrame = (callback) => callback();
global.renderAccountTree = () => {{}};
global.renderMessages = () => {{}};
global.renderCenterTop = () => {{}};
global.setCompactView = () => {{}};
global.loadMessages = async () => {{ global.loaded = true; }};
global.mutationApi = async () => {{}};
global.api = async () => {{ global.apiCalls += 1; return {{ uid: 7, subject: 'opened' }}; }};
global.showToast = () => {{}};
global.showPrivacyOverlay = () => {{ global.overlayShown = true; }};
global.renderLockedMutationOutcomes = () => {{}};
global.setServiceStatus = () => {{}};
let state = {{
  mode: 'composer', compose: {{ subject: 'private-subject' }}, draftDirty: true,
  activeAccount: 'old@example.test', activeFolder: 'INBOX', navigationEpoch: 0,
  composeSeq: 0, listSeq: 0, msgSeq: 0, sessionEpoch: 0, contacts: new Map(),
  folderCache: new Map([['new@example.test', [{{ name: 'Archive' }}]]]),
  selectedMessageKeys: new Set(['private-selection']), expandedAccounts: new Set(['private-account']),
  folderLoadSeq: new Map([['private', 1]]), messages: [{{ subject: 'private-message' }}],
  accounts: [{{ address: 'private@example.test' }}], folders: [{{ name: 'private-folder' }}],
  activeMessage: {{ subject: 'private-active' }}, currentThread: {{ subject: 'private-thread' }},
  focusedMessageKey: 'private-key', agent: {{ private: true }}, lockedMutationOutcomes: [],
  mutationUnknown: null, sse: null
}};
function expect(condition, message) {{ if (!condition) throw new Error(message); }}
function seedDirty(subject) {{
  state.mode = 'composer';
  state.compose = {{ subject }};
  state.draftDirty = true;
}}
{load_contacts}
{can_leave}
{activate_folder}
{open_message}
{start_compose}
{stop_work}
{clear_sensitive}
{enter_lock}
(async () => {{
  confirmResult = false;
  seedDirty('folder-decline');
  state.draftSaving = true;
  expect(!await canLeaveDirtyDraft(), 'must not discard while a draft save is in flight');
  state.draftSaving = false;
  await activateFolder('new@example.test', {{ name: 'Archive' }});
  expect(state.compose.subject === 'folder-decline' && state.activeFolder === 'INBOX',
    'activateFolder decline did not preserve the dirty composer');
  expect(global.resumed && !state.confirmingDiscard, 'declining discard did not resume autosave');
  confirmResult = true;
  await activateFolder('new@example.test', {{ name: 'Archive' }});
  expect(state.compose === null && state.activeFolder === 'Archive' && global.loaded,
    'activateFolder accept did not navigate through the real entry point');

  confirmResult = false;
  global.apiCalls = 0;
  seedDirty('message-decline');
  state.activeMessage = {{ subject: 'old-message' }};
  await openMessage(7, 'new@example.test', 'Archive', 9);
  expect(state.compose.subject === 'message-decline' && state.activeMessage.subject === 'old-message' && global.apiCalls === 0,
    'openMessage decline did not preserve the dirty composer');
  confirmResult = true;
  await openMessage(7, 'new@example.test', 'Archive', 9);
  expect(state.compose === null && state.mode === 'reader' && state.activeMessage.uid === 7 && global.apiCalls === 1,
    'openMessage accept did not open through the real entry point');

  confirmResult = false;
  seedDirty('compose-decline');
  expect(await startCompose({{ subject: 'replacement' }}) === false && state.compose.subject === 'compose-decline',
    'startCompose decline did not preserve the dirty composer');
  confirmResult = true;
  expect(await startCompose({{ subject: 'replacement' }}) === true && state.compose.subject === 'replacement',
    'startCompose accept did not replace through the real entry point');

  // Seed every private state/DOM surface immediately before invoking the real lock transition.
  state.accounts = [{{ address: 'private@example.test' }}];
  state.folders = [{{ name: 'private-folder' }}];
  global.document = {{title:'(17) robotou Mail'}};
  state.mailSync = new Map([['private@example.test', {{ unread: 17 }}]]);
  state.folderCache = new Map([['private@example.test', [{{ name: 'cached-folder' }}]]]);
  state.expandedAccounts = new Set(['private@example.test']);
  state.folderLoadSeq = new Map([['private@example.test', 4]]);
  state.messages = [{{ subject: 'cached-private-message' }}];
  state.threads = [{{ subject: 'cached-private-thread' }}];
  state.currentThread = {{ subject: 'private-current-thread' }};
  state.compose = {{ subject: 'private-lock-subject' }};
  state.activeMessage = {{ subject: 'private-lock-message' }};
  state.selectedMessageKeys = new Set(['private-lock-selection']);
  state.focusedMessageKey = 'private-focus';
  state.agent = {{ timeline: ['private-agent-event'], state: 'private-agent-state' }};
  state.draftOutcomeUnknown = true;
  state.mutationInFlight = {{ label: 'private-in-flight' }};
  state.mutationUnknown = {{ label: 'private-unknown' }};
  $('resolveUnknownBtn').style.display = '';
  for (const id of ['centerTop', 'msgList', 'accountTree', 'agentTimeline']) $(id).textContent = 'private-' + id;
  $('searchInput').value = 'private-search';
  $('agentInput').value = 'private-agent-input';
  enterConfirmedLock();
  expect(state.locked, 'confirmed lock was not entered');
  expect(document.title === 'robotou Mail','title retained private count');
  expect(state.compose === null, 'lock retained composer state');
  expect(state.activeMessage === null, 'lock retained active message');
  expect(state.selectedMessageKeys.size === 0, 'lock retained message selection');
  expect(state.accounts.length === 0, 'lock retained accounts');
  expect(state.folders.length === 0 && state.folderCache.size === 0 && state.mailSync.size === 0 && state.expandedAccounts.size === 0 && state.folderLoadSeq.size === 0,
    'lock retained folder/account caches');
  expect(state.messages.length === 0 && state.threads === null, 'lock retained cached messages');
  expect(state.currentThread === null, 'lock retained current thread');
  expect(state.agent === null, 'lock retained Agent state');
  expect(state.draftOutcomeUnknown === false && state.mutationInFlight === null && state.mutationUnknown === null,
    'lock retained mutation or draft recovery state');
  expect($('resolveUnknownBtn').style.display === 'none', 'lock retained unknown-result control');
  expect($('notificationStack').textContent === '', 'lock retained notifications');
  expect($('centerTop').textContent === '', 'lock retained reader DOM');
  expect($('msgList').textContent === '', 'lock retained message-list DOM');
  expect($('accountTree').textContent === '', 'lock retained account-tree DOM');
  expect($('agentTimeline').textContent === '', 'lock retained Agent timeline DOM');
  expect($('searchInput').value === '' && $('agentInput').value === '', 'lock retained private input values');
  expect(global.overlayShown, 'lock did not show the privacy overlay');
}})().catch((error) => {{ console.error(error.stack || error); process.exit(1); }});
"#,
            load_contacts = javascript_function("loadContacts"),
            can_leave = javascript_function("canLeaveDirtyDraft"),
            activate_folder = javascript_function("activateFolder"),
            open_message = javascript_function("openMessage"),
            start_compose = javascript_function("startCompose"),
            stop_work = javascript_function("stopLifecycleWork"),
            clear_sensitive = javascript_function("clearSensitiveClientState"),
            enter_lock = javascript_function("enterConfirmedLock"),
        );
        run_spa_script(script);
    }

    #[test]
    fn web_title_uses_only_known_distinct_inboxes_and_hides_on_lock() {
        let mut script = String::from(javascript_function("mailTitle"));
        script.push_str(r#"
const assert = require('node:assert/strict');
const t = () => "Localized Mail";
const state = {accounts:[{address:"a",unread:2},{address:"A",unread:2},{address:"b",unread:0}],mailSync:new Map()};
assert.equal(mailTitle(), "(2) Localized Mail");
state.mailSync.set("b", {folders:{INBOX:{unread:97},Archive:{unread:40}}});
assert.equal(mailTitle(), "(99) Localized Mail");
state.mailSync.get("b").folders.INBOX.unread=98;
assert.equal(mailTitle(), "(99+) Localized Mail");
state.locked=true;
assert.equal(mailTitle(), "Localized Mail");
state.locked=false;
state.hidden=true;
assert.equal(mailTitle(), "Localized Mail");
state.hidden=false;
state.mailSync.get("b").folders.INBOX.unread=null;
assert.equal(mailTitle(), "Localized Mail");
state.accounts=[];
assert.equal(mailTitle(), "Localized Mail");
"#);
        run_spa_script(script);
    }

    fn run_spa_script(script: String) {
        let node = match std::process::Command::new("node").arg("--version").output() {
            Ok(output) if output.status.success() => "node",
            Ok(output) => panic!(
                "node --version failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(error) if std::env::var_os("CI").is_none() => {
                eprintln!(
                    "skipping Web Mail JavaScript execution because node is unavailable: {error}"
                );
                return;
            }
            Err(error) => panic!("node is required for Web Mail JavaScript tests in CI: {error}"),
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mail-web-characterization.js");
        std::fs::write(&path, script).unwrap();
        let output = std::process::Command::new(node)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Web Mail JavaScript characterization failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn spa_binds_reader_actions_to_active_message_and_uses_sequence_counters() {
        // Active message tracking with account/folder/uid.
        assert!(SPA_HTML.contains("activeMessage: null"));
        assert!(SPA_HTML.contains("listSeq: 0"));
        assert!(SPA_HTML.contains("msgSeq: 0"));
        assert!(SPA_HTML.contains("const seq = ++state.listSeq;"));
        assert!(SPA_HTML.contains("if (seq !== state.listSeq"));
        assert!(SPA_HTML.contains("const seq = ++state.msgSeq;"));
        assert!(SPA_HTML.contains("if (seq !== state.msgSeq) return;"));

        // Reader actions bind strictly to activeMessage's account/folder/uid, not activeFolder.
        assert!(SPA_HTML.contains("const msg = state.activeMessage;"));
        assert!(SPA_HTML.contains(
            "const msgTarget = { account: msg.account, folder: msg.folder, uidValidity: msg.uidValidity };"
        ));
        assert!(SPA_HTML.contains("isDraftsFolder(msg.folder)"));
        assert!(SPA_HTML.contains("setFlags([msg.uid], false, null, msgTarget)"));
        assert!(SPA_HTML.contains("setFlags([msg.uid], null, true, msgTarget)"));
        assert!(SPA_HTML.contains("promptMove([msg.uid], msgTarget)"));
        assert!(SPA_HTML.contains("deleteMessages([msg.uid], false, msgTarget)"));
        assert!(SPA_HTML.contains("openMessage(m.uid, msg.account, msg.folder, msg.uidValidity)"));
        let activate_folder = SPA_HTML
            .split_once("async function activateFolder(account, folder) {")
            .and_then(|(_, rest)| rest.split_once("function renderAccountTree()"))
            .map(|(body, _)| body)
            .expect("activateFolder source");
        assert!(!activate_folder.contains("state.activeMessage = null;"));
        assert!(!activate_folder.contains("state.currentThread = null;"));
        assert!(SPA_HTML.contains("const validity = target && target.uidValidity"));
        assert!(SPA_HTML.contains("uid_validity: validity,"));
        assert!(SPA_HTML.contains("validityChanged"));
        assert!(SPA_HTML.contains("uid_validity: String(uidValidity)"));
        assert!(SPA_HTML.contains("uid_validity: String(msg.uidValidity)"));
        assert!(!SPA_HTML.contains("selectedUids"));
        assert!(SPA_HTML.contains("const rowKeys = identities.map(messageKey);"));
        assert!(SPA_HTML.contains("cb.checked = rowKeys.every"));
        assert!(SPA_HTML.contains("exportMessages(selectedTargets())"));
        assert!(SPA_HTML.contains("if (state.listStatus !== 'ready') return null;"));
        assert!(SPA_HTML.contains("const blob = await response.blob();"));
        assert!(
            SPA_HTML.contains("if (epoch !== state.sessionEpoch || state.locked || state.hidden)")
        );
        assert!(SPA_HTML.contains("state.activityLeased = !!data.idle_deferred;"));
        assert!(SPA_HTML.contains("data.idle_deferred_millis_remaining"));
        assert!(SPA_HTML.contains("state.leaseRefreshTimer = setTimeout"));
        assert!(SPA_HTML.contains("state.agentLeaseState !== leaseState"));
        assert!(SPA_HTML.contains("refreshState().catch((error) =>"));
        assert!(!SPA_HTML.contains(
            "state.locked || state.hidden || state.agentBusy || state.sessionGeneration === null"
        ));

        // Editing drafts preserves Bcc and attachments, and repeated saves update replace_uid.
        assert!(SPA_HTML.contains("bcc: (msg.bcc || []).join(', ')"));
        assert!(SPA_HTML.contains("targetCompose.replace_uid = res.uid;"));
        assert!(SPA_HTML.contains("account: submittedAccount"));
        assert!(SPA_HTML.contains("if (state.draftSaving)"));
        assert!(SPA_HTML.contains("beforeunload"));
        assert!(SPA_HTML.contains("!e.isComposing && e.keyCode !== 229"));
        assert!(SPA_HTML.contains("['keydown', 'input', 'paste', 'click', 'pointerdown', 'wheel', 'touchstart', 'touchmove']"));
        assert!(!SPA_HTML.contains("'scroll']"));
        assert!(SPA_HTML.contains(
            "error.transport || error.stale || error.invalidResponse || error.status === 423 || error.status >= 500"
        ));
        assert!(SPA_HTML.contains(
            "if (!state.mutationUnknown) setServiceStatus(t('Local service connected. Account status available.'), '');"
        ));
    }

    #[test]
    fn api_draft_save_returns_structured_metadata_and_preserves_bcc_and_mime_attachments() {
        let (server, mock) = start_test_server(vec![]);
        let tok = server.token();

        let body1 = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "folder": "Drafts",
            "to": "alice@example.com",
            "bcc": "secret@example.com",
            "subject": "Draft v1",
            "body": "Hello",
            "attachments": [{
                "name": "doc.pdf",
                "mime": "application/pdf",
                "data_base64": "JVBERi0xLjQK"
            }]
        }))
        .unwrap();
        let r1 = raw_request(
            server.addr(),
            "POST",
            "/api/draft/save",
            &[("X-Robotou-Token", tok)],
            Some(&body1),
        );
        assert_eq!(r1.status, 200);
        let j1 = r1.json();
        assert_eq!(j1["ok"], true);
        assert_eq!(j1["folder"], "Drafts");
        assert_eq!(j1["uid_validity"], 2);
        let uid1 = j1["uid"].as_u64().unwrap() as u32;

        // Second save passes returned uid + uid_validity to replace the first draft cleanly.
        let body2 = serde_json::to_vec(&json!({
            "account": "me@example.com",
            "folder": "Drafts",
            "to": "alice@example.com",
            "bcc": "secret@example.com",
            "subject": "Draft v2",
            "body": "Updated",
            "replace_uid": uid1,
            "uid_validity": 2,
            "attachments": [{
                "name": "doc.pdf",
                "mime": "application/pdf",
                "data_base64": "JVBERi0xLjQK"
            }]
        }))
        .unwrap();
        let r2 = raw_request(
            server.addr(),
            "POST",
            "/api/draft/save",
            &[("X-Robotou-Token", tok)],
            Some(&body2),
        );
        assert_eq!(r2.status, 200);
        let j2 = r2.json();
        assert_eq!(j2["uid"], uid1 + 1);

        let guard = mock.lock().unwrap();
        assert_eq!(guard.recorded_inline_attachments.len(), 2);
        assert_eq!(guard.recorded_inline_attachments[0][0].name, "doc.pdf");
        assert_eq!(
            guard.recorded_inline_attachments[0][0].mime,
            "application/pdf"
        );
        assert_eq!(guard.recorded_inline_attachments[0][0].bytes, b"%PDF-1.4\n");
        assert!(matches!(
            &guard.mutations[1],
            MailMutation::SaveDraft {
                bcc,
                replace_uid: Some(u),
                uid_validity: Some(2),
                ..
            } if bcc == "secret@example.com" && *u == uid1
        ));
    }

    #[cfg(unix)]
    #[test]
    fn launcher_detects_immediate_nonzero_exit_and_falls_back() {
        let false_bin = if std::path::Path::new("/bin/false").is_file() {
            "/bin/false"
        } else {
            "/usr/bin/false"
        };
        let true_bin = if std::path::Path::new("/bin/true").is_file() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };

        assert!(
            spawn_detached(false_bin, &[]).is_err(),
            "immediate nonzero exit must be treated as spawn failure"
        );
        assert!(spawn_detached(true_bin, &[]).is_ok());

        // Candidate 1 exits nonzero -> falls back to system browser candidate 2 which succeeds.
        let mode = launch_mail_window_with(
            "http://127.0.0.1:9999/app?token=t",
            true,
            &|bin| match bin {
                "chromium" => Some(false_bin.into()),
                "xdg-open" | "open" => Some(true_bin.into()),
                _ => None,
            },
            &spawn_detached,
        );
        assert_eq!(mode, LaunchMode::SystemBrowser(true_bin.into()));

        // When all candidates exit nonzero -> LaunchMode::Unavailable.
        let unavailable = launch_mail_window_with(
            "http://127.0.0.1:9999/app?token=t",
            true,
            &|bin| match bin {
                "chromium" | "xdg-open" | "open" => Some(false_bin.into()),
                _ => None,
            },
            &spawn_detached,
        );
        assert!(matches!(unavailable, LaunchMode::Unavailable(_)));
    }

    #[test]
    fn http_header_limit_bounds_unterminated_line_and_caps_concurrent_conns() {
        let (server, _) = start_test_server(vec![]);

        // 1. Sending > MAX_HEADER_BYTES with NO newline is rejected immediately with 400.
        let mut s = TcpStream::connect(server.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let oversized = vec![b'A'; MAX_HEADER_BYTES + 2048];
        let _ = s.write_all(&oversized);
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 400 "),
            "oversized unterminated header line must return 400: {text}"
        );

        // Wait for the first connection thread's ConnGuard to finish dropping before saturating.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while server.active_conns.load(Ordering::SeqCst) != 0 && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }

        // 2. When active_conns reaches MAX_CONCURRENT_CONNS, excess connections get 503.
        server
            .active_conns
            .store(MAX_CONCURRENT_CONNS, Ordering::SeqCst);
        let overloaded = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", server.token())],
            None,
        );
        assert_eq!(overloaded.status, 503);
        server.active_conns.store(0, Ordering::SeqCst);

        // Once below limit, requests succeed again.
        let ok = raw_request(
            server.addr(),
            "GET",
            "/api/state",
            &[("X-Robotou-Token", server.token())],
            None,
        );
        assert_eq!(ok.status, 200);
    }
}
