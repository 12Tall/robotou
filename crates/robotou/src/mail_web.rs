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
//!    `tempfile`, `robotou_mail`, and `crate::mail_agent` so static Linux musl builds stay intact.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use robotou_mail::compose::{AttachmentData, Draft};
use robotou_mail::message::{diff_new_unread, SearchFilter};
use robotou_mail::oauth::random_text;
use robotou_mail::{group_threads, page};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::mail_agent::{
    MailAgentEvent, MailAgentSession, MailAgentSnapshot, MailBackend, MailFolderInfo, MailMutation,
};

/// Maximum HTTP request header section size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum HTTP request body size (25 MiB, allowing base64 attachment uploads).
const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
/// Maximum number of concurrent HTTP/SSE connections accepted by the local Web Mail server.
const MAX_CONCURRENT_CONNS: usize = 32;
/// Maximum buffered SSE agent events kept for incremental catch-up.
const MAX_AGENT_EVENT_BUFFER: usize = 256;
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
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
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

/// Shared state backing the local Web Mail + Mail Agent HTTP/SSE API.
pub struct MailWebState {
    backend: Arc<Mutex<dyn MailBackend>>,
    agent: Option<MailAgentSession>,
    agent_error: Option<String>,
    locked: bool,
    locked_flag: Arc<AtomicBool>,
    active_account: Option<String>,
    active_folder: String,
    selected_uid: Option<u32>,
    selected_subject: Option<String>,
    known_uids: HashMap<(String, String), HashSet<u32>>,
    unread_counts: HashMap<(String, String), u32>,
    agent_events: Vec<(u64, MailAgentEvent)>,
    next_event_seq: u64,
    shutdown: Arc<AtomicBool>,
}

impl MailWebState {
    pub fn new(backend: Arc<Mutex<dyn MailBackend>>, agent: Option<MailAgentSession>) -> Self {
        Self {
            backend,
            agent,
            agent_error: None,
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

    /// Locks the web session, clears in-memory Mail Agent chat history, and signals server
    /// shutdown so the session cannot continue serving requests.
    pub fn lock(&mut self) {
        self.locked = true;
        self.locked_flag.store(true, Ordering::SeqCst);
        self.shutdown.store(true, Ordering::SeqCst);
        self.selected_uid = None;
        self.selected_subject = None;
        self.known_uids.clear();
        self.unread_counts.clear();
        if let Some(agent) = &mut self.agent {
            agent.clear();
        }
        self.agent_events.clear();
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
        let accounts = {
            let mut backend = self.backend.lock().unwrap_or_else(|e| e.into_inner());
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

/// Local token-authenticated loopback HTTP server hosting the Web Mail + Agent UI.
pub struct MailWebServer {
    addr: SocketAddr,
    token: String,
    state: Arc<Mutex<MailWebState>>,
    locked: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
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

    /// Starts the loopback HTTP server using a pre-constructed [`MailWebState`].
    pub fn start_with_state(state: Arc<Mutex<MailWebState>>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let token = random_text(32);
        let (locked, shutdown) = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&guard.locked_flag), Arc::clone(&guard.shutdown))
        };
        let active_conns = Arc::new(AtomicUsize::new(0));

        let ctx = Arc::new(ServerContext {
            port: addr.port(),
            expected_host: format!("127.0.0.1:{}", addr.port()),
            expected_origin: format!("http://127.0.0.1:{}", addr.port()),
            token: token.clone(),
            state: Arc::clone(&state),
            locked: Arc::clone(&locked),
            shutdown: Arc::clone(&shutdown),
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

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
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

    /// Cleanly locks state (clearing Agent history), stops the accept loop, and joins its thread.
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
    port: u16,
    expected_host: String,
    expected_origin: String,
    token: String,
    state: Arc<Mutex<MailWebState>>,
    locked: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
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

    if let Err(resp) = validate_token(&req, ctx) {
        return resp.write_to(&mut stream);
    }

    // Atomically refuse any request once the session has been locked or shut down.
    if ctx.locked.load(Ordering::SeqCst) {
        return HttpResponse::error(423, "mail vault is locked; reopen from robotou to unlock")
            .write_to(&mut stream);
    }
    if ctx.shutdown.load(Ordering::SeqCst) {
        return HttpResponse::error(503, "mail web server is shutting down").write_to(&mut stream);
    }

    if req.method == "GET" && req.path == "/api/agent/events" {
        return handle_agent_sse(&mut stream, &req, ctx);
    }

    let resp = dispatch_request(&req, ctx);
    resp.write_to(&mut stream)
}

fn dispatch_request(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/app") | ("GET", "/") => serve_app_page(),
        ("GET", "/api/state") => handle_state(req, ctx),
        ("POST", "/api/account/select") => handle_select_account(req, ctx),
        ("POST", "/api/lock") => handle_lock(ctx),
        ("POST", "/api/shutdown") => handle_shutdown(ctx),
        ("GET", "/api/messages") => handle_messages(req, ctx),
        ("POST", "/api/search") => handle_search(req, ctx),
        ("GET", "/api/message") => handle_read_message(req, ctx),
        ("GET", "/api/message/html") => handle_message_html(req, ctx),
        ("GET", "/api/attachment") => handle_attachment(req, ctx),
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

fn serve_app_page() -> HttpResponse {
    let csp = "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
               img-src 'self' data:; connect-src 'self'; frame-src 'self'; \
               frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
        .to_string();
    HttpResponse::html(200, SPA_HTML.to_string(), csp, FramePolicy::Deny)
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

fn handle_state(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    state.poll_agent();
    if state.locked {
        return HttpResponse::json(
            200,
            &json!({
                "locked": true,
                "accounts": [],
                "active_account": null,
                "active_folder": state.active_folder,
                "folders": [],
                "unread_total": 0,
                "agent_available": false,
                "agent_error": "Mail vault is locked.",
                "agent": null
            }),
        );
    }

    let accounts = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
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

    let mut folders: Vec<MailFolderInfo> = if let Some(ref acct) = active_account {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        match backend.list_folders(acct) {
            Ok(f) => f,
            Err(err) => return HttpResponse::error(500, err),
        }
    } else {
        Vec::new()
    };

    if let Some(ref acct) = active_account {
        let acct_lower = acct.to_ascii_lowercase();
        for folder in &mut folders {
            if let Some(u) = folder.unread {
                state
                    .unread_counts
                    .insert((acct_lower.clone(), folder.name.clone()), u);
            } else if let Some(&cached) = state
                .unread_counts
                .get(&(acct_lower.clone(), folder.name.clone()))
            {
                folder.unread = Some(cached);
            }
        }
    }

    let account_summaries: Vec<Value> = accounts
        .iter()
        .map(|a| {
            let lower = a.address.to_ascii_lowercase();
            let unread: u32 = state
                .unread_counts
                .iter()
                .filter(|((acc, _), _)| acc == &lower)
                .map(|(_, &c)| c)
                .sum();
            json!({
                "address": a.address,
                "display_name": a.display_name,
                "active": active_account
                    .as_deref()
                    .is_some_and(|act| act.eq_ignore_ascii_case(&a.address)),
                "unread": unread
            })
        })
        .collect();

    let unread_total: u32 = folders.iter().filter_map(|f| f.unread).sum();
    state.sync_agent_context();

    HttpResponse::json(
        200,
        &json!({
            "locked": false,
            "accounts": account_summaries,
            "active_account": active_account,
            "active_folder": state.active_folder,
            "folders": folders,
            "unread_total": unread_total,
            "agent_available": state.agent.is_some(),
            "agent_error": state.agent_error,
            "agent": state.agent_snapshot(),
            "event_seq": state.current_event_seq()
        }),
    )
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

fn handle_lock(ctx: &ServerContext) -> HttpResponse {
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    state.lock();
    ctx.locked.store(true, Ordering::SeqCst);
    ctx.shutdown.store(true, Ordering::SeqCst);
    HttpResponse::json(200, &json!({ "ok": true, "locked": true }))
}

fn handle_shutdown(ctx: &ServerContext) -> HttpResponse {
    ctx.shutdown.store(true, Ordering::SeqCst);
    HttpResponse::json(200, &json!({ "ok": true }))
}

fn handle_messages(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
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

    let page_res = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        backend.list_messages(&account, &folder, limit)
    };
    let page = match page_res {
        Ok(p) => p,
        Err(err) => return HttpResponse::error(500, err),
    };

    state.active_account = Some(account.clone());
    state.active_folder = folder.clone();
    state.sync_agent_context();

    let key = (account.to_ascii_lowercase(), folder.clone());
    let new_unread: Vec<Value> = match state.known_uids.get(&key) {
        Some(prev) => diff_new_unread(prev, &page.messages)
            .into_iter()
            .map(|m| {
                json!({
                    "uid": m.uid,
                    "from": m.from,
                    "subject": m.subject
                })
            })
            .collect(),
        None => Vec::new(),
    };
    let current_uids: HashSet<u32> = page.messages.iter().map(|m| m.uid).collect();
    state.known_uids.insert(key.clone(), current_uids);

    let unread_count = page.messages.iter().filter(|m| !m.seen).count() as u32;
    state.unread_counts.insert(key, unread_count);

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

    let page = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        match backend.search_messages(&account, &folder, &filter, limit) {
            Ok(p) => p,
            Err(err) => return HttpResponse::error(500, err),
        }
    };

    let threads = if body.threaded {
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
            "messages": page.messages,
            "threads": threads
        }),
    )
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

    let (detail, has_html) = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
        let detail = match backend.read_message(&account, &folder, uid) {
            Ok(d) => d,
            Err(err) => return HttpResponse::error(500, err),
        };
        let has_html = backend
            .read_raw_message(&account, &folder, uid)
            .ok()
            .flatten()
            .and_then(|raw| page::html(&raw))
            .is_some();
        (detail, has_html)
    };

    state.active_account = Some(account);
    state.active_folder = folder;
    state.selected_uid = Some(uid);
    state.selected_subject = Some(detail.subject.clone());
    state.sync_agent_context();

    let mut payload = serde_json::to_value(&detail).unwrap_or_else(|_| json!({}));
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("has_html".into(), json!(has_html));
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

    let raw_opt = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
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

    let raw_opt = {
        let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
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
    match backend.execute_mutation(&action) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
    }
}

#[derive(Deserialize)]
struct MoveReq {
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

    let action = MailMutation::MoveMessages {
        account,
        from_folder,
        to_folder,
        uids: body.uids,
        uid_validity: body.uid_validity,
    };
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    match backend.execute_mutation(&action) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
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
    match backend.execute_mutation(&action) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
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
    match backend.save_draft_with_attachments(&action, &prepared.paths, &prepared.inline) {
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
        Err(err) => HttpResponse::error(500, err),
    }
}

#[derive(Deserialize)]
struct SendMailReq {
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
    match backend.execute_mutation_with_all_attachments(&action, &prepared.paths, &prepared.inline)
    {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
    }
}

#[derive(Deserialize)]
struct FolderNameReq {
    #[serde(default)]
    account: Option<String>,
    name: String,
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
    match backend.execute_mutation(&MailMutation::CreateFolder { account, name }) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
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
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    match backend.execute_mutation(&MailMutation::RenameFolder { account, from, to }) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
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
    let mut backend = state.backend.lock().unwrap_or_else(|e| e.into_inner());
    match backend.execute_mutation(&MailMutation::DeleteFolder { account, name }) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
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
    match backend.execute_mutation(&MailMutation::EmptyFolder { account, folder }) {
        Ok(message) => HttpResponse::json(200, &json!({ "ok": true, "message": message })),
        Err(err) => HttpResponse::error(500, err),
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
    if body.uid.is_some() {
        state.selected_uid = body.uid;
        state.selected_subject = body.subject;
    }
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
    write!(stream, "event: snapshot\ndata: {}\n\n", init_payload)?;
    stream.flush()?;

    if once {
        return Ok(());
    }

    let mut last_ping = Instant::now();
    while !ctx.shutdown.load(Ordering::SeqCst) && !ctx.locked.load(Ordering::SeqCst) {
        let (pending, snap_opt, locked) = {
            let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
            state.poll_agent();
            let pending = state.events_since(cursor);
            let snap = if pending.is_empty() {
                None
            } else {
                Some(state.agent_snapshot())
            };
            (pending, snap, state.locked)
        };

        if !pending.is_empty() {
            for (seq, ev) in pending {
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
const SPA_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>robotou Mail</title>
<style>
:root {
  color-scheme: light dark;
  --bg: #0f1117;
  --panel: #161922;
  --panel-alt: #1c202c;
  --border: #2a3040;
  --text: #e6e9f2;
  --muted: #939bb3;
  --accent: #4f8cff;
  --accent-hover: #3b78f0;
  --danger: #e5534b;
  --warn: #d29922;
  --ok: #3fb950;
  --unread-bg: rgba(79, 140, 255, 0.12);
  --sel-bg: rgba(79, 140, 255, 0.22);
  --shadow: 0 6px 24px rgba(0, 0, 0, 0.35);
}
@media (prefers-color-scheme: light) {
  :root:not([data-theme="dark"]) {
    --bg: #f4f6fa;
    --panel: #ffffff;
    --panel-alt: #f0f3f8;
    --border: #d8dee9;
    --text: #1b2230;
    --muted: #5c677d;
    --accent: #2563eb;
    --accent-hover: #1d4ed8;
    --danger: #dc2626;
    --warn: #b45309;
    --ok: #15803d;
    --unread-bg: rgba(37, 99, 235, 0.08);
    --sel-bg: rgba(37, 99, 235, 0.16);
    --shadow: 0 6px 24px rgba(15, 23, 42, 0.12);
  }
}
:root[data-theme="light"] {
  --bg: #f4f6fa;
  --panel: #ffffff;
  --panel-alt: #f0f3f8;
  --border: #d8dee9;
  --text: #1b2230;
  --muted: #5c677d;
  --accent: #2563eb;
  --accent-hover: #1d4ed8;
  --danger: #dc2626;
  --warn: #b45309;
  --ok: #15803d;
  --unread-bg: rgba(37, 99, 235, 0.08);
  --sel-bg: rgba(37, 99, 235, 0.16);
  --shadow: 0 6px 24px rgba(15, 23, 42, 0.12);
}
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; height: 100%; background: var(--bg); color: var(--text); font: 13.5px/1.45 system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; overflow: hidden; }
button, input, select, textarea { font: inherit; color: inherit; }
button { background: var(--panel-alt); border: 1px solid var(--border); border-radius: 6px; padding: 5px 10px; cursor: pointer; display: inline-flex; align-items: center; gap: 5px; }
button:hover:not(:disabled) { border-color: var(--accent); }
button:disabled { opacity: 0.45; cursor: not-allowed; }
button.primary { background: var(--accent); border-color: var(--accent); color: #fff; font-weight: 600; }
button.primary:hover:not(:disabled) { background: var(--accent-hover); }
button.danger { background: rgba(229, 83, 75, 0.14); border-color: var(--danger); color: var(--danger); }
button.ok { background: rgba(63, 185, 80, 0.14); border-color: var(--ok); color: var(--ok); font-weight: 600; }
button.pill { border-radius: 999px; padding: 3px 9px; font-size: 12px; }
button.pill.active { background: var(--accent); border-color: var(--accent); color: #fff; }
input[type="text"], input[type="search"], select, textarea { background: var(--bg); border: 1px solid var(--border); border-radius: 6px; padding: 6px 9px; outline: none; }
input:focus, select:focus, textarea:focus { border-color: var(--accent); }

.app-shell { display: flex; height: 100vh; width: 100vw; overflow: hidden; }
.sidebar { width: 350px; min-width: 260px; max-width: 520px; background: var(--panel); border-right: 1px solid var(--border); display: flex; flex-direction: column; overflow: hidden; }
.sidebar-top { padding: 10px 12px; border-bottom: 1px solid var(--border); display: flex; flex-direction: column; gap: 8px; }
.brand-row { display: flex; align-items: center; justify-content: space-between; gap: 6px; }
.brand-title { font-weight: 700; font-size: 14.5px; letter-spacing: 0.01em; display: flex; align-items: center; gap: 6px; }
.account-row { display: flex; gap: 6px; align-items: center; }
.account-row select { flex: 1; min-width: 0; }

.folders-box { max-height: 210px; overflow-y: auto; border-bottom: 1px solid var(--border); padding: 6px 8px; }
.folders-head { display: flex; align-items: center; justify-content: space-between; padding: 2px 4px 6px; font-size: 11.5px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.05em; }
.folder-actions { display: flex; gap: 4px; flex-wrap: wrap; }
.folder-actions button { padding: 2px 6px; font-size: 11px; }
.folder-item { display: flex; align-items: center; justify-content: space-between; padding: 5px 8px; border-radius: 6px; cursor: pointer; user-select: none; }
.folder-item:hover { background: var(--panel-alt); }
.folder-item.active { background: var(--sel-bg); font-weight: 600; }
.badge { background: var(--accent); color: #fff; border-radius: 999px; padding: 1px 7px; font-size: 11px; font-weight: 600; }
.badge.muted { background: var(--panel-alt); color: var(--muted); border: 1px solid var(--border); }

.search-box { padding: 8px 10px; border-bottom: 1px solid var(--border); display: flex; flex-direction: column; gap: 6px; }
.search-row { display: flex; gap: 6px; }
.search-row input { flex: 1; min-width: 0; }
.filter-pills { display: flex; gap: 5px; flex-wrap: wrap; }
.bulk-bar { padding: 6px 10px; border-bottom: 1px solid var(--border); display: flex; align-items: center; gap: 5px; flex-wrap: wrap; background: var(--panel-alt); font-size: 12px; }
.bulk-bar button { padding: 3px 7px; font-size: 11.5px; }
.msg-list { flex: 1; overflow-y: auto; }
.msg-row { display: flex; gap: 8px; padding: 9px 10px; border-bottom: 1px solid var(--border); cursor: pointer; align-items: flex-start; }
.msg-row:hover { background: var(--panel-alt); }
.msg-row.unread { background: var(--unread-bg); }
.msg-row.selected { background: var(--sel-bg); }
.msg-meta { flex: 1; min-width: 0; }
.msg-line1 { display: flex; justify-content: space-between; align-items: center; gap: 6px; }
.msg-from { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.msg-row:not(.unread) .msg-from { font-weight: 500; color: var(--muted); }
.msg-date { font-size: 11.5px; color: var(--muted); flex-shrink: 0; }
.msg-subj { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; margin-top: 2px; }
.msg-row.unread .msg-subj { font-weight: 600; }
.msg-icons { display: flex; gap: 5px; align-items: center; margin-top: 3px; font-size: 11.5px; color: var(--muted); }
.star-btn { background: none; border: none; padding: 0 2px; cursor: pointer; font-size: 14px; color: var(--muted); }
.star-btn.starred { color: #f5b301; }

.center { flex: 1; min-width: 0; display: flex; flex-direction: column; overflow: hidden; }
.center-top { flex: 1 1 60%; min-height: 180px; display: flex; flex-direction: column; overflow: hidden; background: var(--panel); }
.split-handle { height: 6px; background: var(--border); cursor: row-resize; flex-shrink: 0; display: flex; align-items: center; justify-content: center; }
.split-handle:hover { background: var(--accent); }
.split-handle::after { content: ""; width: 42px; height: 2px; border-radius: 2px; background: var(--muted); opacity: 0.6; }
.center-bottom { height: 38%; min-height: 180px; max-height: 75%; display: flex; flex-direction: column; overflow: hidden; background: var(--bg); border-top: 1px solid var(--border); }

.reader-toolbar { padding: 8px 12px; border-bottom: 1px solid var(--border); display: flex; align-items: center; gap: 6px; flex-wrap: wrap; background: var(--panel-alt); }
.reader-content { flex: 1; overflow-y: auto; display: flex; flex-direction: column; padding: 14px 16px; gap: 10px; }
.reader-headers { border-bottom: 1px solid var(--border); padding-bottom: 10px; }
.reader-subject { font-size: 17px; font-weight: 700; margin: 0 0 6px; }
.reader-kv { font-size: 12.5px; color: var(--muted); display: flex; flex-direction: column; gap: 2px; }
.reader-kv strong { color: var(--text); }
.thread-strip { border: 1px solid var(--border); border-radius: 8px; padding: 6px 8px; background: var(--panel-alt); display: flex; flex-direction: column; gap: 4px; }
.thread-item { display: flex; justify-content: space-between; align-items: center; padding: 4px 6px; border-radius: 5px; cursor: pointer; font-size: 12.5px; }
.thread-item:hover { background: var(--bg); }
.thread-item.active { background: var(--sel-bg); font-weight: 600; }
.attachments-bar { display: flex; flex-wrap: wrap; gap: 6px; }
.att-chip { display: inline-flex; align-items: center; gap: 5px; padding: 4px 9px; border-radius: 6px; border: 1px solid var(--border); background: var(--panel-alt); text-decoration: none; color: var(--text); font-size: 12px; }
.att-chip:hover { border-color: var(--accent); }
.html-frame { width: 100%; flex: 1; min-height: 280px; border: 1px solid var(--border); border-radius: 8px; background: #fff; }
.plain-body { margin: 0; white-space: pre-wrap; word-break: break-word; font: 13.5px/1.55 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; background: var(--bg); padding: 12px; border-radius: 8px; border: 1px solid var(--border); }
.empty-state { margin: auto; text-align: center; color: var(--muted); padding: 24px; }

.composer { flex: 1; display: flex; flex-direction: column; padding: 12px 16px; gap: 8px; overflow-y: auto; }
.compose-row { display: flex; align-items: center; gap: 8px; }
.compose-row label { width: 64px; font-size: 12.5px; color: var(--muted); flex-shrink: 0; }
.compose-row input { flex: 1; }
.compose-body { flex: 1; min-height: 140px; resize: vertical; font-family: inherit; }
.compose-footer { display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; }

.agent-header { padding: 7px 12px; border-bottom: 1px solid var(--border); background: var(--panel); display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; }
.agent-title { font-weight: 700; display: flex; align-items: center; gap: 8px; }
.status-pill { font-size: 11.5px; padding: 2px 8px; border-radius: 999px; background: var(--panel-alt); border: 1px solid var(--border); color: var(--muted); }
.status-pill.busy { border-color: var(--accent); color: var(--accent); }
.status-pill.warn { border-color: var(--warn); color: var(--warn); }
.agent-timeline { flex: 1; overflow-y: auto; padding: 10px 14px; display: flex; flex-direction: column; gap: 8px; }
.chat-bubble { max-width: 88%; padding: 8px 11px; border-radius: 9px; white-space: pre-wrap; word-break: break-word; }
.chat-user { align-self: flex-end; background: var(--accent); color: #fff; }
.chat-assistant { align-self: flex-start; background: var(--panel); border: 1px solid var(--border); }
.tool-pill { align-self: flex-start; font-size: 12px; padding: 4px 9px; border-radius: 999px; border: 1px solid var(--border); background: var(--panel); color: var(--muted); }
.tool-pill.ok { border-color: var(--ok); color: var(--ok); }
.tool-pill.fail { border-color: var(--danger); color: var(--danger); }
.notice-item { align-self: center; font-size: 12px; color: var(--muted); }
.error-item { align-self: flex-start; font-size: 12.5px; color: var(--danger); background: rgba(229, 83, 75, 0.1); border: 1px solid var(--danger); padding: 6px 10px; border-radius: 8px; }
.confirm-card { align-self: flex-start; width: min(560px, 100%); background: var(--panel); border: 1px solid var(--warn); border-radius: 10px; padding: 10px 12px; display: flex; flex-direction: column; gap: 7px; }
.confirm-card.high { border-color: var(--danger); }
.confirm-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.risk-badge { font-size: 11px; font-weight: 700; text-transform: uppercase; padding: 2px 7px; border-radius: 999px; background: rgba(210, 153, 34, 0.16); color: var(--warn); }
.risk-badge.high { background: rgba(229, 83, 75, 0.16); color: var(--danger); }
.confirm-lines { margin: 0; padding: 7px 9px; background: var(--bg); border: 1px solid var(--border); border-radius: 6px; font: 12px/1.45 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; white-space: pre-wrap; word-break: break-word; }
.confirm-actions { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
.agent-input-bar { padding: 8px 12px; border-top: 1px solid var(--border); background: var(--panel); display: flex; gap: 8px; align-items: flex-end; }
.agent-input-bar textarea { flex: 1; min-height: 36px; max-height: 110px; resize: none; }

.toast { position: fixed; right: 16px; bottom: 16px; background: var(--panel); border: 1px solid var(--accent); box-shadow: var(--shadow); padding: 9px 14px; border-radius: 8px; z-index: 50; display: none; max-width: 360px; }
.toast.show { display: block; }
.locked-overlay { position: fixed; inset: 0; background: var(--bg); display: none; align-items: center; justify-content: center; flex-direction: column; gap: 10px; z-index: 100; }
.locked-overlay.show { display: flex; }

@media (max-width: 820px) {
  .app-shell { flex-direction: column; }
  .sidebar { width: 100%; max-width: none; height: 42vh; border-right: none; border-bottom: 1px solid var(--border); }
}
</style>
</head>
<body>
<div class="app-shell" id="app">
  <aside class="sidebar">
    <div class="sidebar-top">
      <div class="brand-row">
        <div class="brand-title"><span>&#9993;</span><span>robotou Mail</span></div>
        <div style="display:flex;gap:5px;">
          <button id="themeBtn" title="Toggle theme">Theme</button>
          <button id="lockBtn" class="danger" title="Lock vault">Lock</button>
        </div>
      </div>
      <div class="account-row">
        <select id="accountSelect" aria-label="Mail account"></select>
        <button id="composeBtn" class="primary">Compose</button>
      </div>
    </div>

    <div class="folders-box">
      <div class="folders-head">
        <span>Folders</span>
        <div class="folder-actions">
          <button id="newFolderBtn">+ New</button>
          <button id="renameFolderBtn">Rename</button>
          <button id="deleteFolderBtn">Del</button>
          <button id="emptyFolderBtn" class="danger">Empty</button>
        </div>
      </div>
      <div id="folderList"></div>
    </div>

    <div class="search-box">
      <div class="search-row">
        <input id="searchInput" type="search" placeholder="Search mail (from, subject, text)...">
        <button id="searchBtn">Search</button>
        <button id="refreshBtn" title="Refresh folder">&#8635;</button>
      </div>
      <div class="filter-pills">
        <button class="pill" id="pillUnread">Unread</button>
        <button class="pill" id="pillStarred">Starred</button>
        <button class="pill" id="pillAttach">Attachment</button>
        <button class="pill active" id="pillThreaded">Threaded</button>
      </div>
    </div>

    <div class="bulk-bar">
      <label style="display:inline-flex;align-items:center;gap:4px;cursor:pointer;">
        <input type="checkbox" id="selectAllBox"> All
      </label>
      <button id="bulkReadBtn">Read</button>
      <button id="bulkUnreadBtn">Unread</button>
      <button id="bulkStarBtn">Star</button>
      <button id="bulkMoveBtn">Move</button>
      <button id="bulkDeleteBtn" class="danger">Delete</button>
      <span id="pollInfo" style="margin-left:auto;color:var(--muted);font-size:11px;">Auto 60s</span>
    </div>

    <div class="msg-list" id="msgList"></div>
  </aside>

  <main class="center">
    <section class="center-top" id="centerTop">
      <div class="empty-state">Select a message to read, or click <strong>Compose</strong>.</div>
    </section>

    <div class="split-handle" id="splitHandle" title="Drag to resize Mail Agent panel"></div>

    <section class="center-bottom" id="centerBottom">
      <div class="agent-header">
        <div class="agent-title">
          <span>Mail Agent</span>
          <span class="status-pill" id="agentModelPill">loading...</span>
          <span class="status-pill" id="agentStatusPill">Idle</span>
        </div>
        <div style="display:flex;gap:6px;">
          <button id="openAgentDraftBtn" class="primary" style="display:none;">Open Agent Draft</button>
          <button id="agentClearBtn">Clear</button>
        </div>
      </div>
      <div class="agent-timeline" id="agentTimeline"></div>
      <div class="agent-input-bar">
        <textarea id="agentInput" rows="1" placeholder="Ask Mail Agent to search, summarize, draft, or organize mail..."></textarea>
        <button id="agentSendBtn" class="primary">Send</button>
        <button id="agentStopBtn" class="danger" style="display:none;">Stop</button>
      </div>
    </section>
  </main>
</div>

<div class="toast" id="toast"></div>
<div class="locked-overlay" id="lockedOverlay">
  <h2>Mail Vault Locked</h2>
  <p style="color:var(--muted);">Unlock the mail vault from robotou to resume reading email.</p>
</div>

<script>
(() => {
  'use strict';
  const params = new URLSearchParams(window.location.search);
  const TOKEN = params.get('token') || '';
  if (TOKEN && window.history && window.history.replaceState) {
    window.history.replaceState(null, '', '/app');
  }

  const state = {
    locked: false,
    accounts: [],
    activeAccount: null,
    activeFolder: 'INBOX',
    listAccount: null,
    listFolder: null,
    folders: [],
    messages: [],
    threads: null,
    selectedUids: new Set(),
    activeMessage: null,
    currentThread: null,
    listSeq: 0,
    msgSeq: 0,
    composeSeq: 0,
    loadRemotePictures: false,
    forcePlainText: false,
    mode: 'reader',
    compose: null,
    draftDirty: false,
    draftSaving: false,
    draftSaveQueued: false,
    draftSaveQueuedAuto: true,
    draftStatus: '',
    filters: { query: '', unread: false, starred: false, attach: false, threaded: true },
    agent: null,
    agentAvailable: false,
    agentError: null,
    eventSeq: 0,
    sse: null,
    autoSaveTimer: null,
  };

  function isDraftsFolder(folderName) {
    if (!folderName) return false;
    const match = state.folders.find((f) => f.name === folderName);
    if (match && match.role === 'drafts') return true;
    return folderName.toLowerCase().includes('draft');
  }

  function isTrashFolder(folderName) {
    if (!folderName) return false;
    const match = state.folders.find((f) => f.name === folderName);
    if (match && match.role === 'trash') return true;
    const last = folderName.split('/').pop().trim().toLowerCase();
    return ['trash', 'deleted items', 'deleted messages', 'bin', '已删除', 'ごみ箱', '削除済みアイテム'].includes(last);
  }

  const $ = (id) => document.getElementById(id);

  function showToast(msg) {
    const el = $('toast');
    el.textContent = msg;
    el.classList.add('show');
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => el.classList.remove('show'), 4000);
  }

  async function api(method, path, body) {
    const opts = {
      method,
      headers: { 'X-Robotou-Token': TOKEN },
    };
    if (body !== undefined) {
      opts.headers['Content-Type'] = 'application/json';
      opts.body = JSON.stringify(body);
    }
    const res = await fetch(path, opts);
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      if (res.status === 423) {
        state.locked = true;
        $('lockedOverlay').classList.add('show');
      }
      throw new Error(data.error || ('HTTP ' + res.status));
    }
    return data;
  }

  function fmtDate(ts) {
    if (!ts) return '';
    try {
      const d = new Date(ts * 1000);
      const now = new Date();
      if (d.toDateString() === now.toDateString()) {
        return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
      }
      return d.toLocaleDateString([], { month: 'short', day: 'numeric' });
    } catch { return ''; }
  }

  function buildUrl(path, queryObj) {
    const q = new URLSearchParams(queryObj);
    q.set('token', TOKEN);
    return path + '?' + q.toString();
  }

  async function refreshState() {
    const q = state.activeAccount ? ('?account=' + encodeURIComponent(state.activeAccount)) : '';
    const data = await api('GET', '/api/state' + q);
    state.locked = !!data.locked;
    $('lockedOverlay').classList.toggle('show', state.locked);
    if (state.locked) return;
    state.accounts = data.accounts || [];
    state.activeAccount = data.active_account;
    state.folders = data.folders || [];
    if (!state.activeFolder && data.active_folder) state.activeFolder = data.active_folder;
    state.agentAvailable = !!data.agent_available;
    state.agentError = data.agent_error || null;
    if (data.agent) state.agent = data.agent;
    if (data.event_seq) state.eventSeq = data.event_seq;
    renderAccounts();
    renderFolders();
    renderAgent();
  }

  function renderAccounts() {
    const sel = $('accountSelect');
    sel.textContent = '';
    for (const acc of state.accounts) {
      const opt = document.createElement('option');
      opt.value = acc.address;
      const badge = acc.unread > 0 ? (' (' + acc.unread + ')') : '';
      opt.textContent = (acc.display_name ? acc.display_name + ' <' + acc.address + '>' : acc.address) + badge;
      if (acc.address === state.activeAccount) opt.selected = true;
      sel.appendChild(opt);
    }
  }

  function renderFolders() {
    const box = $('folderList');
    box.textContent = '';
    for (const f of state.folders) {
      const row = document.createElement('div');
      row.className = 'folder-item' + (f.name === state.activeFolder ? ' active' : '');
      const left = document.createElement('span');
      left.textContent = f.shown || f.name;
      row.appendChild(left);
      if (f.unread && f.unread > 0) {
        const b = document.createElement('span');
        b.className = 'badge';
        b.textContent = String(f.unread);
        row.appendChild(b);
      }
      row.addEventListener('click', () => {
        state.activeFolder = f.name;
        state.listSeq += 1;
        state.msgSeq += 1;
        state.listAccount = null;
        state.listFolder = null;
        state.messages = [];
        state.threads = null;
        state.activeMessage = null;
        state.selectedUids.clear();
        state.currentThread = null;
        renderFolders();
        renderMessages();
        if (state.mode === 'reader') renderCenterTop();
        loadMessages();
      });
      box.appendChild(row);
    }
  }

  function hasActiveSearch() {
    return !!(state.filters.query.trim() || state.filters.unread || state.filters.starred || state.filters.attach);
  }

  async function loadMessages(isBackground = false) {
    if (state.locked || !state.activeAccount) return;
    const seq = ++state.listSeq;
    const reqAccount = state.activeAccount;
    const reqFolder = state.activeFolder;
    try {
      let data;
      if (hasActiveSearch()) {
        data = await api('POST', '/api/search', {
          account: reqAccount,
          folder: reqFolder,
          query: state.filters.query,
          unread_only: state.filters.unread,
          starred_only: state.filters.starred,
          has_attachment: state.filters.attach,
          threaded: state.filters.threaded,
          limit: 100,
        });
      } else {
        const q = new URLSearchParams({
          account: reqAccount,
          folder: reqFolder,
          limit: '100',
          threaded: state.filters.threaded ? '1' : '0',
        });
        data = await api('GET', '/api/messages?' + q.toString());
      }
      if (seq !== state.listSeq || reqAccount !== state.activeAccount || reqFolder !== state.activeFolder) {
        return;
      }
      state.listAccount = reqAccount;
      state.listFolder = reqFolder;
      state.messages = data.messages || [];
      state.threads = data.threads || null;
      if (isBackground && data.new_unread && data.new_unread.length > 0) {
        const first = data.new_unread[0];
        const extra = data.new_unread.length > 1 ? (' (+' + (data.new_unread.length - 1) + ' more)') : '';
        showToast('New mail from ' + first.from + ': ' + first.subject + extra);
      }
      renderMessages();
    } catch (e) {
      if (seq !== state.listSeq) return;
      if (!isBackground) showToast('Failed to load messages: ' + e.message);
    }
  }

  function renderMessages() {
    const list = $('msgList');
    list.textContent = '';
    const items = (state.filters.threaded && state.threads) ? state.threads : state.messages;
    if (!items || items.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'empty-state';
      empty.textContent = 'No messages in ' + state.activeFolder + '.';
      list.appendChild(empty);
      return;
    }

    const listTarget = { account: state.listAccount, folder: state.listFolder };
    if (state.filters.threaded && state.threads) {
      for (const th of state.threads) {
        const uids = th.messages.map((m) => m.uid);
        const latest = th.messages[th.messages.length - 1];
        const row = document.createElement('div');
        row.className = 'msg-row'
          + (th.unread_count > 0 ? ' unread' : '')
          + (state.activeMessage
            && state.activeMessage.account === listTarget.account
            && state.activeMessage.folder === listTarget.folder
            && uids.includes(state.activeMessage.uid) ? ' selected' : '');

        const cb = document.createElement('input');
        cb.type = 'checkbox';
        cb.checked = uids.every((u) => state.selectedUids.has(u));
        cb.addEventListener('click', (e) => {
          e.stopPropagation();
          if (state.listAccount !== listTarget.account || state.listFolder !== listTarget.folder) return;
          for (const u of uids) {
            if (cb.checked) state.selectedUids.add(u); else state.selectedUids.delete(u);
          }
        });
        row.appendChild(cb);

        const meta = document.createElement('div');
        meta.className = 'msg-meta';
        const l1 = document.createElement('div');
        l1.className = 'msg-line1';
        const from = document.createElement('span');
        from.className = 'msg-from';
        from.textContent = (th.participants && th.participants.length ? th.participants.join(', ') : latest.from) || '(unknown)';
        const dt = document.createElement('span');
        dt.className = 'msg-date';
        dt.textContent = fmtDate(th.latest_timestamp);
        l1.append(from, dt);

        const subj = document.createElement('div');
        subj.className = 'msg-subj';
        subj.textContent = th.subject || '(no subject)';

        const icons = document.createElement('div');
        icons.className = 'msg-icons';
        const star = document.createElement('button');
        star.className = 'star-btn' + (th.starred ? ' starred' : '');
        star.textContent = th.starred ? '\u2605' : '\u2606';
        star.title = 'Toggle star';
        star.addEventListener('click', (e) => {
          e.stopPropagation();
          setFlags([latest.uid], null, !th.starred, listTarget);
        });
        icons.appendChild(star);
        if (th.messages.length > 1) {
          const cnt = document.createElement('span');
          cnt.className = 'badge muted';
          cnt.textContent = th.messages.length + ' msgs';
          icons.appendChild(cnt);
        }
        if (th.messages.some((m) => m.has_attachments)) {
          const att = document.createElement('span');
          att.textContent = '\uD83D\uDCCE';
          icons.appendChild(att);
        }

        meta.append(l1, subj, icons);
        row.appendChild(meta);
        row.addEventListener('click', () => {
          state.currentThread = th;
          openMessage(th.latest_uid, listTarget.account, listTarget.folder);
        });
        list.appendChild(row);
      }
    } else {
      for (const m of state.messages) {
        const row = document.createElement('div');
        row.className = 'msg-row'
          + (!m.seen ? ' unread' : '')
          + (state.activeMessage
            && state.activeMessage.account === listTarget.account
            && state.activeMessage.folder === listTarget.folder
            && state.activeMessage.uid === m.uid ? ' selected' : '');

        const cb = document.createElement('input');
        cb.type = 'checkbox';
        cb.checked = state.selectedUids.has(m.uid);
        cb.addEventListener('click', (e) => {
          e.stopPropagation();
          if (state.listAccount !== listTarget.account || state.listFolder !== listTarget.folder) return;
          if (cb.checked) state.selectedUids.add(m.uid); else state.selectedUids.delete(m.uid);
        });
        row.appendChild(cb);

        const meta = document.createElement('div');
        meta.className = 'msg-meta';
        const l1 = document.createElement('div');
        l1.className = 'msg-line1';
        const from = document.createElement('span');
        from.className = 'msg-from';
        from.textContent = m.from || '(unknown)';
        const dt = document.createElement('span');
        dt.className = 'msg-date';
        dt.textContent = fmtDate(m.date);
        l1.append(from, dt);

        const subj = document.createElement('div');
        subj.className = 'msg-subj';
        subj.textContent = m.subject || '(no subject)';

        const icons = document.createElement('div');
        icons.className = 'msg-icons';
        const star = document.createElement('button');
        star.className = 'star-btn' + (m.flagged ? ' starred' : '');
        star.textContent = m.flagged ? '\u2605' : '\u2606';
        star.addEventListener('click', (e) => {
          e.stopPropagation();
          setFlags([m.uid], null, !m.flagged, listTarget);
        });
        icons.appendChild(star);
        if (m.has_attachments) {
          const att = document.createElement('span');
          att.textContent = '\uD83D\uDCCE';
          icons.appendChild(att);
        }

        meta.append(l1, subj, icons);
        row.appendChild(meta);
        row.addEventListener('click', () => {
          state.currentThread = null;
          openMessage(m.uid, listTarget.account, listTarget.folder);
        });
        list.appendChild(row);
      }
    }
  }

  async function openMessage(uid, account = state.activeAccount, folder = state.activeFolder) {
    const seq = ++state.msgSeq;
    try {
      const q = new URLSearchParams({
        account,
        folder,
        uid: String(uid),
      });
      const detail = await api('GET', '/api/message?' + q.toString());
      if (seq !== state.msgSeq) return;
      state.activeMessage = {
        ...detail,
        account: detail.account || account,
        folder: detail.folder || folder,
        uid: detail.uid || uid,
      };
      state.mode = 'reader';
      state.loadRemotePictures = false;
      state.forcePlainText = false;
      renderMessages();
      renderCenterTop();
    } catch (e) {
      if (seq !== state.msgSeq) return;
      showToast('Failed to read message: ' + e.message);
    }
  }

  function renderCenterTop() {
    const top = $('centerTop');
    top.textContent = '';
    if (state.mode === 'composer' && state.compose) {
      renderComposer(top);
      return;
    }
    if (!state.activeMessage) {
      const empty = document.createElement('div');
      empty.className = 'empty-state';
      empty.textContent = 'Select a message to read, or click Compose.';
      top.appendChild(empty);
      return;
    }
    const msg = state.activeMessage;
    const msgTarget = { account: msg.account, folder: msg.folder };
    const tb = document.createElement('div');
    tb.className = 'reader-toolbar';

    const addBtn = (label, fn, cls = '') => {
      const b = document.createElement('button');
      if (cls) b.className = cls;
      b.textContent = label;
      b.addEventListener('click', fn);
      tb.appendChild(b);
    };
    addBtn('Reply', () => openReply(msg, false));
    addBtn('Reply All', () => openReply(msg, true));
    addBtn('Forward', () => openForward(msg));
    if (isDraftsFolder(msg.folder)) {
      addBtn('Edit Draft', () => openEditDraft(msg), 'primary');
    }
    addBtn('Mark Unread', () => setFlags([msg.uid], false, null, msgTarget));
    addBtn('Star', () => setFlags([msg.uid], null, true, msgTarget));
    addBtn('Move', () => promptMove([msg.uid], msgTarget));
    addBtn('Delete', () => deleteMessages([msg.uid], false, msgTarget), 'danger');
    if (msg.has_html) {
      addBtn(
        state.loadRemotePictures ? 'Hide remote images' : 'Load remote images',
        () => { state.loadRemotePictures = !state.loadRemotePictures; renderCenterTop(); }
      );
      addBtn(
        state.forcePlainText ? 'Show HTML' : 'Plain text',
        () => { state.forcePlainText = !state.forcePlainText; renderCenterTop(); }
      );
    }
    top.appendChild(tb);

    const content = document.createElement('div');
    content.className = 'reader-content';

    if (state.currentThread && state.currentThread.messages.length > 1) {
      const strip = document.createElement('div');
      strip.className = 'thread-strip';
      const title = document.createElement('div');
      title.style.fontSize = '12px';
      title.style.color = 'var(--muted)';
      title.textContent = 'Conversation (' + state.currentThread.messages.length + ' messages)';
      strip.appendChild(title);
      for (const m of state.currentThread.messages) {
        const ti = document.createElement('div');
        ti.className = 'thread-item' + (m.uid === msg.uid ? ' active' : '');
        const left = document.createElement('span');
        left.textContent = (m.from || '(unknown)') + ' \u2014 ' + (m.subject || '(no subject)');
        const right = document.createElement('span');
        right.style.color = 'var(--muted)';
        right.textContent = fmtDate(m.date);
        ti.append(left, right);
        ti.addEventListener('click', () => openMessage(m.uid, msg.account, msg.folder));
        strip.appendChild(ti);
      }
      content.appendChild(strip);
    }

    const hdr = document.createElement('div');
    hdr.className = 'reader-headers';
    const h = document.createElement('h2');
    h.className = 'reader-subject';
    h.textContent = msg.subject || '(no subject)';
    hdr.appendChild(h);
    const kv = document.createElement('div');
    kv.className = 'reader-kv';
    const addKv = (k, v) => {
      if (!v) return;
      const line = document.createElement('div');
      const strong = document.createElement('strong');
      strong.textContent = k + ': ';
      line.append(strong, document.createTextNode(v));
      kv.appendChild(line);
    };
    addKv('From', (msg.from || []).join(', '));
    addKv('To', (msg.to || []).join(', '));
    addKv('Cc', (msg.cc || []).join(', '));
    addKv('Bcc', (msg.bcc || []).join(', '));
    addKv('Date', msg.date || '');
    hdr.appendChild(kv);
    content.appendChild(hdr);

    if (msg.attachments && msg.attachments.length > 0) {
      const ab = document.createElement('div');
      ab.className = 'attachments-bar';
      msg.attachments.forEach((att, idx) => {
        const a = document.createElement('a');
        a.className = 'att-chip';
        a.href = buildUrl('/api/attachment', {
          account: msg.account,
          folder: msg.folder,
          uid: String(msg.uid),
          index: String(idx),
        });
        a.download = att.name;
        a.textContent = '\uD83D\uDCCE ' + att.name + ' (' + att.size + ' B)';
        ab.appendChild(a);
      });
      content.appendChild(ab);
    }

    if (msg.has_html && !state.forcePlainText) {
      const iframe = document.createElement('iframe');
      iframe.className = 'html-frame';
      iframe.setAttribute('sandbox', 'allow-popups allow-popups-to-escape-sandbox');
      iframe.setAttribute('referrerpolicy', 'no-referrer');
      iframe.src = buildUrl('/api/message/html', {
        account: msg.account,
        folder: msg.folder,
        uid: String(msg.uid),
        pictures: state.loadRemotePictures ? '1' : '0',
      });
      content.appendChild(iframe);
    } else {
      const pre = document.createElement('pre');
      pre.className = 'plain-body';
      pre.textContent = msg.text || '';
      content.appendChild(pre);
    }
    top.appendChild(content);
  }

  function startCompose(initial) {
    state.composeSeq += 1;
    state.mode = 'composer';
    state.compose = {
      account: initial.account || state.activeAccount,
      folder: initial.folder || null,
      to: initial.to || '',
      cc: initial.cc || '',
      bcc: initial.bcc || '',
      subject: initial.subject || '',
      body: initial.body || '',
      in_reply_to: initial.in_reply_to || null,
      references: initial.references || [],
      replace_uid: initial.replace_uid || null,
      uid_validity: initial.uid_validity || null,
      attachments: initial.attachments ? [...initial.attachments] : [],
      attachmentsReady: initial.attachmentsReady || null,
      attachmentLoadError: null,
      editVersion: 0,
    };
    state.draftDirty = false;
    state.draftSaveQueued = false;
    state.draftStatus = '';
    renderCenterTop();
  }

  function openReply(msg, all) {
    const account = msg.account || state.activeAccount;
    const to = (msg.reply_to && msg.reply_to.length ? msg.reply_to : msg.from).join(', ');
    const cc = all ? [...(msg.to || []), ...(msg.cc || [])].filter((x) => !x.includes(account || '')).join(', ') : '';
    const subj = /^re:/i.test(msg.subject || '') ? msg.subject : ('Re: ' + (msg.subject || ''));
    const quoted = '\n\nOn ' + (msg.date || '') + ', ' + ((msg.from || [])[0] || '') + ' wrote:\n'
      + (msg.text || '').split('\n').map((l) => '> ' + l).join('\n');
    const refs = [...(msg.references || [])];
    if (msg.message_id) refs.push(msg.message_id);
    startCompose({ account, to, cc, subject: subj, body: quoted, in_reply_to: msg.message_id, references: refs });
  }

  function openForward(msg) {
    const account = msg.account || state.activeAccount;
    const subj = /^fwd?:/i.test(msg.subject || '') ? msg.subject : ('Fwd: ' + (msg.subject || ''));
    const body = '\n\n---------- Forwarded message ----------\nFrom: ' + (msg.from || []).join(', ')
      + '\nDate: ' + (msg.date || '') + '\nSubject: ' + (msg.subject || '') + '\n\n' + (msg.text || '');
    startCompose({ account, subject: subj, body });
  }

  function openEditDraft(msg) {
    startCompose({
      account: msg.account,
      folder: msg.folder,
      to: (msg.to || []).join(', '),
      cc: (msg.cc || []).join(', '),
      bcc: (msg.bcc || []).join(', '),
      subject: msg.subject || '',
      body: msg.text || '',
      in_reply_to: msg.in_reply_to,
      references: msg.references || [],
      replace_uid: msg.uid,
    });
    if (msg.attachments && msg.attachments.length > 0 && state.compose) {
      const seq = state.composeSeq;
      const targetCompose = state.compose;
      targetCompose.attachmentsReady = (async () => {
        for (let idx = 0; idx < msg.attachments.length; idx++) {
          const att = msg.attachments[idx];
          try {
            const url = buildUrl('/api/attachment', {
              account: msg.account,
              folder: msg.folder,
              uid: String(msg.uid),
              index: String(idx),
            });
            const res = await fetch(url, { headers: { 'X-Robotou-Token': TOKEN } });
            if (!res.ok) {
              throw new Error('HTTP ' + res.status);
            }
            const blob = await res.blob();
            const b64 = await fileToBase64(blob);
            if (state.composeSeq !== seq || state.compose !== targetCompose) return;
            targetCompose.attachments.push({
              name: att.name,
              mime: att.mime || 'application/octet-stream',
              data_base64: b64,
            });
          } catch (err) {
            if (state.composeSeq !== seq || state.compose !== targetCompose) return;
            targetCompose.attachmentLoadError = 'Failed to load existing attachment "' + att.name + '": ' + (err && err.message ? err.message : String(err));
            state.draftStatus = targetCompose.attachmentLoadError;
            showToast(targetCompose.attachmentLoadError);
            if (state.mode === 'composer') renderCenterTop();
            return;
          }
        }
        if (state.composeSeq === seq && state.compose === targetCompose && state.mode === 'composer') {
          renderCenterTop();
        }
      })();
    }
  }

  function renderComposer(container) {
    const c = state.compose;
    const form = document.createElement('div');
    form.className = 'composer';

    const makeField = (label, key, placeholder = '') => {
      const row = document.createElement('div');
      row.className = 'compose-row';
      const lbl = document.createElement('label');
      lbl.textContent = label;
      const inp = document.createElement('input');
      inp.type = 'text';
      inp.value = c[key] || '';
      inp.placeholder = placeholder;
      inp.addEventListener('input', () => {
        c[key] = inp.value;
        markDraftDirty();
      });
      row.append(lbl, inp);
      form.appendChild(row);
    };

    makeField('To', 'to', 'alice@example.com, Bob <bob@example.com>');
    makeField('Cc', 'cc', 'Optional Cc');
    makeField('Bcc', 'bcc', 'Optional Bcc');
    makeField('Subject', 'subject', 'Subject');

    const bodyTa = document.createElement('textarea');
    bodyTa.className = 'compose-body';
    bodyTa.value = c.body || '';
    bodyTa.placeholder = 'Write your message...';
    bodyTa.addEventListener('input', () => {
      c.body = bodyTa.value;
      markDraftDirty();
    });
    form.appendChild(bodyTa);

    const attRow = document.createElement('div');
    attRow.className = 'attachments-bar';
    const fileInp = document.createElement('input');
    fileInp.type = 'file';
    fileInp.multiple = true;
    fileInp.addEventListener('change', async () => {
      const seq = state.composeSeq;
      let added = false;
      for (const file of fileInp.files || []) {
        const b64 = await fileToBase64(file);
        if (state.composeSeq !== seq || state.compose !== c) return;
        c.attachments.push({ name: file.name, data_base64: b64 });
        added = true;
      }
      if (added && state.composeSeq === seq && state.compose === c) {
        markDraftDirty();
        renderCenterTop();
      }
    });
    attRow.appendChild(fileInp);
    c.attachments.forEach((a, i) => {
      const chip = document.createElement('span');
      chip.className = 'att-chip';
      chip.textContent = '\uD83D\uDCCE ' + a.name + ' ';
      const rm = document.createElement('button');
      rm.textContent = '\u00D7';
      rm.style.padding = '0 4px';
      rm.addEventListener('click', () => {
        if (state.compose !== c) return;
        c.attachments.splice(i, 1);
        markDraftDirty();
        renderCenterTop();
      });
      chip.appendChild(rm);
      attRow.appendChild(chip);
    });
    form.appendChild(attRow);

    const footer = document.createElement('div');
    footer.className = 'compose-footer';
    const leftBtns = document.createElement('div');
    leftBtns.style.display = 'flex';
    leftBtns.style.gap = '8px';
    const sendBtn = document.createElement('button');
    sendBtn.className = 'primary';
    sendBtn.textContent = 'Send';
    sendBtn.addEventListener('click', sendComposed);
    const saveBtn = document.createElement('button');
    saveBtn.textContent = 'Save Draft';
    saveBtn.addEventListener('click', () => saveComposedDraft(false));
    const discardBtn = document.createElement('button');
    discardBtn.className = 'danger';
    discardBtn.textContent = 'Discard';
    discardBtn.addEventListener('click', () => {
      clearTimeout(state.autoSaveTimer);
      state.composeSeq += 1;
      state.compose = null;
      state.mode = 'reader';
      renderCenterTop();
    });
    leftBtns.append(sendBtn, saveBtn, discardBtn);

    const status = document.createElement('span');
    status.id = 'draftStatusLabel';
    status.style.fontSize = '12px';
    status.style.color = 'var(--muted)';
    status.textContent = state.draftStatus;
    footer.append(leftBtns, status);
    form.appendChild(footer);
    container.appendChild(form);
  }

  function fileToBase64(file) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => {
        const str = String(reader.result || '');
        const idx = str.indexOf(',');
        resolve(idx >= 0 ? str.slice(idx + 1) : str);
      };
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(file);
    });
  }

  function markDraftDirty() {
    if (state.compose) {
      state.compose.editVersion = (state.compose.editVersion || 0) + 1;
    }
    state.draftDirty = true;
    state.draftStatus = 'Unsaved changes';
    const lbl = $('draftStatusLabel');
    if (lbl) lbl.textContent = state.draftStatus;
    clearTimeout(state.autoSaveTimer);
    state.autoSaveTimer = setTimeout(() => {
      if (state.mode === 'composer' && state.compose && state.draftDirty) {
        saveComposedDraft(true);
      }
    }, 5000);
  }

  async function saveComposedDraft(isAuto) {
    if (!state.compose) return;
    if (state.draftSaving) {
      state.draftSaveQueued = true;
      state.draftSaveQueuedAuto = state.draftSaveQueuedAuto && isAuto;
      return;
    }
    const seq = state.composeSeq;
    const targetCompose = state.compose;
    state.draftSaving = true;
    state.draftStatus = 'Saving draft...';
    const lbl = $('draftStatusLabel');
    if (lbl) lbl.textContent = state.draftStatus;
    try {
      if (targetCompose.attachmentsReady) {
        await targetCompose.attachmentsReady;
      }
      if (state.composeSeq !== seq || state.compose !== targetCompose) return;
      if (targetCompose.attachmentLoadError) {
        state.draftStatus = targetCompose.attachmentLoadError;
        const lErr = $('draftStatusLabel');
        if (lErr) lErr.textContent = state.draftStatus;
        if (!isAuto) showToast(targetCompose.attachmentLoadError);
        return;
      }
      const savedVersion = targetCompose.editVersion || 0;
      const draftsFolder = targetCompose.folder
        || (state.folders.find((f) => f.role === 'drafts') || {}).name
        || 'Drafts';
      const payload = {
        account: targetCompose.account,
        folder: draftsFolder,
        to: targetCompose.to,
        cc: targetCompose.cc,
        bcc: targetCompose.bcc,
        subject: targetCompose.subject,
        body: targetCompose.body,
        in_reply_to: targetCompose.in_reply_to,
        references: targetCompose.references,
        replace_uid: targetCompose.replace_uid,
        uid_validity: targetCompose.uid_validity,
        attachments: targetCompose.attachments,
      };
      const res = await api('POST', '/api/draft/save', payload);
      if (state.composeSeq === seq && state.compose === targetCompose) {
        if (res.uid) targetCompose.replace_uid = res.uid;
        if (res.uid_validity) targetCompose.uid_validity = res.uid_validity;
        if (res.folder) targetCompose.folder = res.folder;
        if ((targetCompose.editVersion || 0) === savedVersion) {
          state.draftDirty = false;
          state.draftStatus = isAuto ? 'Draft auto-saved' : 'Draft saved';
        } else {
          state.draftDirty = true;
          state.draftSaveQueued = true;
          state.draftStatus = 'Unsaved changes';
        }
        const l2 = $('draftStatusLabel');
        if (l2) l2.textContent = state.draftStatus;
        if (!isAuto) showToast(res.message || 'Draft saved');
      }
    } catch (e) {
      if (state.composeSeq === seq && state.compose === targetCompose) {
        state.draftStatus = 'Save failed: ' + e.message;
        const l2 = $('draftStatusLabel');
        if (l2) l2.textContent = state.draftStatus;
      }
    } finally {
      state.draftSaving = false;
      if (state.draftSaveQueued && state.compose && state.mode === 'composer') {
        const nextAuto = state.draftSaveQueuedAuto;
        state.draftSaveQueued = false;
        state.draftSaveQueuedAuto = true;
        saveComposedDraft(nextAuto);
      } else {
        state.draftSaveQueued = false;
        state.draftSaveQueuedAuto = true;
      }
    }
  }

  async function sendComposed() {
    if (!state.compose) return;
    const seq = state.composeSeq;
    const targetCompose = state.compose;
    try {
      if (targetCompose.attachmentsReady) {
        await targetCompose.attachmentsReady;
      }
      if (state.composeSeq !== seq || state.compose !== targetCompose) return;
      if (targetCompose.attachmentLoadError) {
        showToast(targetCompose.attachmentLoadError);
        return;
      }
      const payload = {
        account: targetCompose.account,
        to: targetCompose.to,
        cc: targetCompose.cc,
        bcc: targetCompose.bcc,
        subject: targetCompose.subject,
        body: targetCompose.body,
        in_reply_to: targetCompose.in_reply_to,
        references: targetCompose.references,
        attachments: targetCompose.attachments,
      };
      const res = await api('POST', '/api/send', payload);
      showToast(res.message || 'Email sent');
      if (state.composeSeq === seq && state.compose === targetCompose) {
        clearTimeout(state.autoSaveTimer);
        state.composeSeq += 1;
        state.compose = null;
        state.mode = 'reader';
        renderCenterTop();
      }
      loadMessages();
    } catch (e) {
      showToast('Send failed: ' + e.message);
    }
  }

  async function setFlags(uids, read, starred, target) {
    if (!uids || uids.length === 0) return;
    const account = (target && target.account) || state.activeAccount;
    const folder = (target && target.folder) || state.activeFolder;
    try {
      await api('POST', '/api/message/flags', {
        account,
        folder,
        uids,
        read,
        starred,
      });
      await loadMessages();
    } catch (e) {
      showToast('Update flags failed: ' + e.message);
    }
  }

  async function promptMove(uids, target) {
    if (!uids || uids.length === 0) return;
    const account = (target && target.account) || state.activeAccount;
    const fromFolder = (target && target.folder) || state.activeFolder;
    const dest = window.prompt('Move ' + uids.length + ' message(s) to folder:', 'Archive');
    if (!dest || !dest.trim()) return;
    try {
      const res = await api('POST', '/api/message/move', {
        account,
        from_folder: fromFolder,
        to_folder: dest.trim(),
        uids,
      });
      state.selectedUids.clear();
      if (state.activeMessage
        && state.activeMessage.account === account
        && state.activeMessage.folder === fromFolder
        && uids.includes(state.activeMessage.uid)) {
        state.activeMessage = null;
        renderCenterTop();
      }
      showToast(res.message || 'Moved');
      await loadMessages();
    } catch (e) {
      showToast('Move failed: ' + e.message);
    }
  }

  async function deleteMessages(uids, permanent, target) {
    if (!uids || uids.length === 0) return;
    const account = (target && target.account) || state.activeAccount;
    const folder = (target && target.folder) || state.activeFolder;
    let isPermanent = !!permanent;
    if (!isPermanent && isTrashFolder(folder)) {
      if (!window.confirm('Permanently delete ' + uids.length + ' message(s) from "' + folder + '"? This cannot be undone.')) {
        return;
      }
      isPermanent = true;
    }
    try {
      const res = await api('POST', '/api/message/delete', {
        account,
        folder,
        uids,
        permanent: isPermanent,
      });
      state.selectedUids.clear();
      if (state.activeMessage
        && state.activeMessage.account === account
        && state.activeMessage.folder === folder
        && uids.includes(state.activeMessage.uid)) {
        state.activeMessage = null;
        renderCenterTop();
      }
      showToast(res.message || 'Deleted');
      await loadMessages();
    } catch (e) {
      showToast('Delete failed: ' + e.message);
    }
  }

  // ---- Mail Agent UI ----
  function renderAgent() {
    const modelPill = $('agentModelPill');
    const statusPill = $('agentStatusPill');
    const draftBtn = $('openAgentDraftBtn');
    const stopBtn = $('agentStopBtn');
    const timeline = $('agentTimeline');
    timeline.textContent = '';

    if (!state.agentAvailable || !state.agent) {
      modelPill.textContent = 'unavailable';
      statusPill.textContent = 'Offline';
      statusPill.className = 'status-pill warn';
      draftBtn.style.display = 'none';
      stopBtn.style.display = 'none';
      const err = document.createElement('div');
      err.className = 'notice-item';
      err.textContent = state.agentError || 'Configure [agent] in robotou config.toml to enable Mail Agent.';
      timeline.appendChild(err);
      return;
    }

    const snap = state.agent;
    modelPill.textContent = snap.provider + ' / ' + snap.model;
    const st = snap.status || { state: 'idle' };
    const busy = st.state !== 'idle' && st.state !== 'error';
    stopBtn.style.display = busy ? '' : 'none';
    draftBtn.style.display = snap.last_draft ? '' : 'none';

    if (st.state === 'streaming') {
      statusPill.textContent = snap.thinking ? 'Thinking...' : 'Streaming...';
      statusPill.className = 'status-pill busy';
    } else if (st.state === 'running_tool') {
      statusPill.textContent = 'Running ' + (st.tool_name || 'tool') + '...';
      statusPill.className = 'status-pill busy';
    } else if (st.state === 'waiting_confirmation') {
      statusPill.textContent = 'Awaiting confirmation';
      statusPill.className = 'status-pill warn';
    } else if (st.state === 'error') {
      statusPill.textContent = 'Error';
      statusPill.className = 'status-pill warn';
    } else {
      statusPill.textContent = 'Idle';
      statusPill.className = 'status-pill';
    }

    const items = snap.items || [];
    if (items.length === 0) {
      const hint = document.createElement('div');
      hint.className = 'notice-item';
      hint.textContent = 'Ask Mail Agent anything about your inbox. Mutating actions always show a confirmation card first.';
      timeline.appendChild(hint);
    }

    for (const item of items) {
      if (item.kind === 'user') {
        const b = document.createElement('div');
        b.className = 'chat-bubble chat-user';
        b.textContent = item.text;
        timeline.appendChild(b);
      } else if (item.kind === 'assistant') {
        const b = document.createElement('div');
        b.className = 'chat-bubble chat-assistant';
        b.textContent = item.text + (item.streaming ? ' \u258C' : '');
        timeline.appendChild(b);
      } else if (item.kind === 'tool_activity') {
        const p = document.createElement('div');
        const cls = item.status === 'succeeded' ? ' ok' : (item.status === 'failed' ? ' fail' : '');
        p.className = 'tool-pill' + cls;
        p.textContent = '[' + item.tool_name + '] ' + item.summary + (item.detail ? (' \u2014 ' + item.detail) : '');
        timeline.appendChild(p);
      } else if (item.kind === 'confirmation') {
        timeline.appendChild(buildConfirmationCard(item));
      } else if (item.kind === 'notice') {
        const n = document.createElement('div');
        n.className = 'notice-item';
        n.textContent = item.text;
        timeline.appendChild(n);
      } else if (item.kind === 'error') {
        const e = document.createElement('div');
        e.className = 'error-item';
        e.textContent = item.message;
        timeline.appendChild(e);
      }
    }
    timeline.scrollTop = timeline.scrollHeight;
  }

  function buildConfirmationCard(item) {
    const act = item.action;
    const isHigh = act.risk === 'high';
    const card = document.createElement('div');
    card.className = 'confirm-card' + (isHigh ? ' high' : '');

    const head = document.createElement('div');
    head.className = 'confirm-head';
    const title = document.createElement('strong');
    title.textContent = act.title || act.tool_name;
    const badge = document.createElement('span');
    badge.className = 'risk-badge' + (isHigh ? ' high' : '');
    badge.textContent = isHigh ? 'HIGH RISK' : 'MEDIUM RISK';
    head.append(title, badge);
    card.appendChild(head);

    const pre = document.createElement('pre');
    pre.className = 'confirm-lines';
    pre.textContent = (act.preview_lines || []).join('\n');
    card.appendChild(pre);

    const actions = document.createElement('div');
    actions.className = 'confirm-actions';
    if (item.decision === 'pending') {
      const approveBtn = document.createElement('button');
      approveBtn.className = 'ok';
      approveBtn.textContent = 'Approve';
      approveBtn.addEventListener('click', () => approveAction(act.id));

      const rejectBtn = document.createElement('button');
      rejectBtn.className = 'danger';
      rejectBtn.textContent = 'Reject';
      rejectBtn.addEventListener('click', () => rejectAction(act.id));
      actions.append(approveBtn, rejectBtn);
    } else {
      const st = document.createElement('span');
      st.className = 'status-pill';
      st.textContent = item.decision === 'approved' ? 'Approved' : 'Rejected';
      actions.appendChild(st);
      if (item.outcome && item.outcome.message) {
        const out = document.createElement('span');
        out.style.fontSize = '12px';
        out.style.color = item.outcome.ok ? 'var(--ok)' : 'var(--danger)';
        out.textContent = item.outcome.message;
        actions.appendChild(out);
      }
    }
    card.appendChild(actions);
    return card;
  }

  async function sendAgentMessage() {
    const inp = $('agentInput');
    const text = inp.value.trim();
    if (!text) return;
    inp.value = '';
    try {
      const res = await api('POST', '/api/agent/send', {
        text,
        account: (state.activeMessage && state.activeMessage.account) || state.activeAccount,
        folder: (state.activeMessage && state.activeMessage.folder) || state.activeFolder,
        uid: state.activeMessage ? state.activeMessage.uid : null,
        subject: state.activeMessage ? state.activeMessage.subject : null,
      });
      if (res.snapshot) state.agent = res.snapshot;
      renderAgent();
    } catch (e) {
      showToast('Agent error: ' + e.message);
    }
  }

  async function approveAction(actionId) {
    try {
      const res = await api('POST', '/api/agent/approve', { action_id: actionId });
      if (res.snapshot) state.agent = res.snapshot;
      renderAgent();
      setTimeout(() => { refreshState().then(() => loadMessages(true)); }, 400);
    } catch (e) {
      showToast('Approve failed: ' + e.message);
    }
  }

  async function rejectAction(actionId) {
    try {
      const res = await api('POST', '/api/agent/reject', { action_id: actionId });
      if (res.snapshot) state.agent = res.snapshot;
      renderAgent();
    } catch (e) {
      showToast('Reject failed: ' + e.message);
    }
  }

  function connectAgentStream() {
    if (state.sse) { state.sse.close(); state.sse = null; }
    if (typeof EventSource === 'undefined') return;
    const url = buildUrl('/api/agent/events', { after: String(state.eventSeq) });
    const es = new EventSource(url);
    state.sse = es;
    es.addEventListener('snapshot', (ev) => {
      try {
        const data = JSON.parse(ev.data);
        if (data.locked) {
          state.locked = true;
          $('lockedOverlay').classList.add('show');
          return;
        }
        if (data.snapshot) state.agent = data.snapshot;
        if (data.event_seq) state.eventSeq = data.event_seq;
        renderAgent();
      } catch {}
    });
    es.addEventListener('agent', (ev) => {
      try {
        const parsed = JSON.parse(ev.data);
        if (parsed.type === 'tool_finished' || parsed.type === 'turn_finished') {
          loadMessages(true);
        }
      } catch {}
    });
    es.onerror = () => {
      es.close();
      state.sse = null;
      setTimeout(() => { if (!state.locked) connectAgentStream(); }, 3000);
    };
  }

  // ---- Wire controls ----
  $('themeBtn').addEventListener('click', () => {
    const cur = document.documentElement.getAttribute('data-theme');
    document.documentElement.setAttribute('data-theme', cur === 'light' ? 'dark' : 'light');
  });
  $('lockBtn').addEventListener('click', async () => {
    await api('POST', '/api/lock', {});
    state.locked = true;
    $('lockedOverlay').classList.add('show');
    if (state.sse) state.sse.close();
  });
  $('accountSelect').addEventListener('change', async (e) => {
    try {
      await api('POST', '/api/account/select', { account: e.target.value });
      state.activeAccount = e.target.value;
      state.activeFolder = 'INBOX';
      state.listSeq += 1;
      state.msgSeq += 1;
      state.listAccount = null;
      state.listFolder = null;
      state.messages = [];
      state.threads = null;
      state.activeMessage = null;
      state.currentThread = null;
      state.selectedUids.clear();
      renderMessages();
      await refreshState();
      await loadMessages();
      renderCenterTop();
    } catch (err) {
      showToast('Switch account failed: ' + err.message);
    }
  });
  $('composeBtn').addEventListener('click', () => startCompose({}));
  $('newFolderBtn').addEventListener('click', async () => {
    const name = window.prompt('New folder name:');
    if (!name || !name.trim()) return;
    try {
      await api('POST', '/api/folder/create', { account: state.activeAccount, name: name.trim() });
      await refreshState();
    } catch (e) { showToast(e.message); }
  });
  $('renameFolderBtn').addEventListener('click', async () => {
    const to = window.prompt('Rename "' + state.activeFolder + '" to:', state.activeFolder);
    if (!to || !to.trim() || to.trim() === state.activeFolder) return;
    try {
      await api('POST', '/api/folder/rename', { account: state.activeAccount, from: state.activeFolder, to: to.trim() });
      state.activeFolder = to.trim();
      await refreshState();
      await loadMessages();
    } catch (e) { showToast(e.message); }
  });
  $('deleteFolderBtn').addEventListener('click', async () => {
    if (!window.confirm('Delete folder "' + state.activeFolder + '"?')) return;
    try {
      await api('POST', '/api/folder/delete', { account: state.activeAccount, name: state.activeFolder });
      state.activeFolder = 'INBOX';
      await refreshState();
      await loadMessages();
    } catch (e) { showToast(e.message); }
  });
  $('emptyFolderBtn').addEventListener('click', async () => {
    if (!window.confirm('Permanently delete EVERY message in "' + state.activeFolder + '"?')) return;
    try {
      const res = await api('POST', '/api/folder/empty', { account: state.activeAccount, folder: state.activeFolder });
      showToast(res.message || 'Folder emptied');
      await loadMessages();
    } catch (e) { showToast(e.message); }
  });

  $('searchBtn').addEventListener('click', () => {
    state.filters.query = $('searchInput').value;
    loadMessages();
  });
  $('searchInput').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      state.filters.query = $('searchInput').value;
      loadMessages();
    }
  });
  $('refreshBtn').addEventListener('click', () => refreshState().then(() => loadMessages()));

  const wirePill = (id, key) => {
    $(id).addEventListener('click', () => {
      state.filters[key] = !state.filters[key];
      $(id).classList.toggle('active', state.filters[key]);
      loadMessages();
    });
  };
  wirePill('pillUnread', 'unread');
  wirePill('pillStarred', 'starred');
  wirePill('pillAttach', 'attach');
  wirePill('pillThreaded', 'threaded');

  $('selectAllBox').addEventListener('change', (e) => {
    state.selectedUids.clear();
    if (e.target.checked) {
      for (const m of state.messages) state.selectedUids.add(m.uid);
    }
    renderMessages();
  });
  const bulkTarget = () => (state.listAccount && state.listFolder
    ? { account: state.listAccount, folder: state.listFolder }
    : null);
  $('bulkReadBtn').addEventListener('click', () => {
    const t = bulkTarget();
    if (t) setFlags([...state.selectedUids], true, null, t);
  });
  $('bulkUnreadBtn').addEventListener('click', () => {
    const t = bulkTarget();
    if (t) setFlags([...state.selectedUids], false, null, t);
  });
  $('bulkStarBtn').addEventListener('click', () => {
    const t = bulkTarget();
    if (t) setFlags([...state.selectedUids], null, true, t);
  });
  $('bulkMoveBtn').addEventListener('click', () => {
    const t = bulkTarget();
    if (t) promptMove([...state.selectedUids], t);
  });
  $('bulkDeleteBtn').addEventListener('click', () => {
    const t = bulkTarget();
    if (t) deleteMessages([...state.selectedUids], false, t);
  });

  $('agentSendBtn').addEventListener('click', sendAgentMessage);
  $('agentInput').addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      sendAgentMessage();
    }
  });
  $('agentStopBtn').addEventListener('click', async () => {
    const res = await api('POST', '/api/agent/cancel', {});
    if (res.snapshot) state.agent = res.snapshot;
    renderAgent();
  });
  $('agentClearBtn').addEventListener('click', async () => {
    const res = await api('POST', '/api/agent/clear', {});
    if (res.snapshot) state.agent = res.snapshot;
    renderAgent();
  });
  $('openAgentDraftBtn').addEventListener('click', () => {
    if (state.agent && state.agent.last_draft) {
      startCompose(state.agent.last_draft);
      showToast('Loaded draft prepared by Mail Agent');
    }
  });

  // Resizable split between Center Top (reader/composer) and Center Bottom (Mail Agent).
  (() => {
    const handle = $('splitHandle');
    const bottom = $('centerBottom');
    let dragging = false;
    handle.addEventListener('mousedown', (e) => { dragging = true; e.preventDefault(); });
    window.addEventListener('mousemove', (e) => {
      if (!dragging) return;
      const total = window.innerHeight;
      const newH = Math.max(180, Math.min(total - 200, total - e.clientY));
      bottom.style.height = newH + 'px';
    });
    window.addEventListener('mouseup', () => { dragging = false; });
  })();

  // Initial load + 60s background refresh + agent SSE stream.
  refreshState()
    .then(() => loadMessages())
    .then(() => connectAgentStream())
    .catch((e) => showToast('Startup error: ' + e.message));

  setInterval(() => {
    if (!state.locked) loadMessages(true);
  }, 60000);
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use robotou_agent::provider::{Provider, ProviderConfig, ProviderKind};
    use robotou_agent::testing::{turn as make_turn, Reply as FakeReply};
    use robotou_agent::types::{Block, ChatRequest, StopReason, StreamEvent, Turn};
    use robotou_mail::message::{matches_summary, Summary};

    use crate::mail_agent::{
        MailAccountInfo, MailAgentConfig, MailAttachmentInfo, MailListPage, MailMessageDetail,
        SavedDraftResult,
    };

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
                        role: Some("inbox".into()),
                        unread: Some(1),
                        total: Some(2),
                    },
                    MailFolderInfo {
                        name: "Drafts".into(),
                        shown: "Drafts".into(),
                        role: Some("drafts".into()),
                        unread: Some(0),
                        total: Some(0),
                    },
                    MailFolderInfo {
                        name: "Trash".into(),
                        shown: "Trash".into(),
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
                    },
                ],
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
            }
        }
    }

    impl MailBackend for MockBackend {
        fn list_accounts(&mut self) -> Result<Vec<MailAccountInfo>, String> {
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
            })
        }

        fn search_messages(
            &mut self,
            account: &str,
            folder: &str,
            filter: &SearchFilter,
            limit: u32,
        ) -> Result<MailListPage, String> {
            let msgs: Vec<Summary> = self
                .messages
                .get(&(account.to_string(), folder.to_string()))
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| matches_summary(m, filter))
                .take(limit as usize)
                .collect();
            let total = msgs.len() as u32;
            Ok(MailListPage {
                account: account.to_string(),
                folder: folder.to_string(),
                total,
                uid_validity: 1,
                messages: msgs,
            })
        }

        fn read_message(
            &mut self,
            account: &str,
            folder: &str,
            uid: u32,
        ) -> Result<MailMessageDetail, String> {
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

        fn execute_mutation(&mut self, action: &MailMutation) -> Result<String, String> {
            self.mutations.push(action.clone());
            match action {
                MailMutation::CreateFolder { account, name } => {
                    self.folders
                        .entry(account.clone())
                        .or_default()
                        .push(MailFolderInfo {
                            name: name.clone(),
                            shown: name.clone(),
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
                MailMutation::RenameFolder { from, to, .. } => {
                    Ok(format!("Renamed folder '{from}' to '{to}'."))
                }
                MailMutation::DeleteFolder { name, .. } => Ok(format!("Deleted folder '{name}'.")),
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
    fn app_page_serves_full_spa_with_security_headers_and_sandboxed_iframe() {
        let (server, _) = start_test_server(vec![]);

        // /app without token -> 401
        let unauth = raw_request(server.addr(), "GET", "/app", &[], None);
        assert_eq!(unauth.status, 401);

        // /app?token=... -> 200 with full Left + Center Top/Bottom SPA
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
        // Must not embed external CDN script/style links.
        assert!(!html.contains("https://cdn."));
        assert!(!html.contains("http://cdn."));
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
        assert_eq!(st_json["folders"].as_array().unwrap().len(), 3);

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
    fn api_agent_send_approve_and_reject_end_to_end() {
        let (server, mock) = start_test_server(vec![
            // Turn 1: propose creating a folder (mutating -> requires confirmation)
            tool_turn(vec![(
                "call-1",
                "mail_create_folder",
                json!({ "name": "AgentFolder" }),
            )]),
            // After approval -> assistant confirms
            FakeReply::text(&["Created AgentFolder as requested."]),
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
            "text": "Create a folder called AgentFolder",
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

        // POST /api/lock locks vault, clears Agent state, and stops the web server cleanly.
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
        assert!(!server.is_running());
        assert!(server.state().lock().unwrap().is_locked());

        // Any subsequent request is either rejected with 423/503 or refused once accept loop exits.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match TcpStream::connect_timeout(&server.addr(), Duration::from_millis(50)) {
                Err(_) => break,
                Ok(mut s) => {
                    let req = format!(
                        "GET /api/messages?folder=INBOX HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Robotou-Token: {tok}\r\nConnection: close\r\n\r\n",
                        server.port()
                    );
                    let _ = s.write_all(req.as_bytes());
                    let mut buf = Vec::new();
                    let _ = s.read_to_end(&mut buf);
                    if !buf.is_empty() {
                        let text = String::from_utf8_lossy(&buf);
                        assert!(
                            text.contains("423 Locked") || text.contains("503 Service Unavailable"),
                            "locked server must never serve 200: {text}"
                        );
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        assert!(
            TcpStream::connect_timeout(&server.addr(), Duration::from_millis(100)).is_err(),
            "locked server should stop listening"
        );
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
        // After drop, accepting thread has joined and port is no longer listening.
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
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
        assert!(
            SPA_HTML.contains("const msgTarget = { account: msg.account, folder: msg.folder };")
        );
        assert!(SPA_HTML.contains("isDraftsFolder(msg.folder)"));
        assert!(SPA_HTML.contains("setFlags([msg.uid], false, null, msgTarget)"));
        assert!(SPA_HTML.contains("setFlags([msg.uid], null, true, msgTarget)"));
        assert!(SPA_HTML.contains("promptMove([msg.uid], msgTarget)"));
        assert!(SPA_HTML.contains("deleteMessages([msg.uid], false, msgTarget)"));
        assert!(SPA_HTML.contains("openMessage(m.uid, msg.account, msg.folder)"));

        // Editing drafts preserves Bcc and attachments, and repeated saves update replace_uid.
        assert!(SPA_HTML.contains("bcc: (msg.bcc || []).join(', ')"));
        assert!(SPA_HTML.contains("if (res.uid) targetCompose.replace_uid = res.uid;"));
        assert!(SPA_HTML.contains("if (state.draftSaving)"));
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
