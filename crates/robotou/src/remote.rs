//! The app's side of remote hosts (M7): the host picker, connecting and disconnecting, the
//! connection on the status line, and the remote workspace.
//!
//! A remote workspace (`remote open`) shows a root on the host in the files tree and go-to-file,
//! listed over SFTP as folders are expanded. Files are edited as local copies in a cache
//! (`<data>/remote/<host>/<root>/…`) and saved back with a conflict check: see
//! [`crate::remote_files`]. The session keeps the local project: the local files tree is put
//! aside and restored by `remote close`, and it is what a session saves. The agent is refused
//! while a remote workspace is open, since its tools work on local files.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use robotou_core::t;
use robotou_core::Pane;
use robotou_remote::{Connection, ConnectionState, HostProfile, RemoteFiles, Transport};
use serde_json::Value;

use crate::app::App;
use crate::modes::{HostChoice, HostPickerState, Mode};
use crate::remote_files::Copies;

/// Opens the files of `root` through the host's robotou server (`link`, the connection's);
/// replaced in tests, whose connections have no link.
pub type OpenFiles = fn(
    link: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn RemoteFiles>, String>;

/// The files of `root` through the host's server: the only way a workspace opens (M8-6).
pub(crate) fn open_on_server(
    link: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn RemoteFiles>, String> {
    let link = link.ok_or_else(|| t!("no connection to the host's robotou server"))?;
    Ok(Arc::new(robotou_remote::ServerFiles::on(link, root)))
}

/// Connects to the robotou server the probe found on a host, over `ssh` (`server stdio`).
fn ssh_linker(ssh: robotou_remote::OpenSsh) -> robotou_remote::connection::Linker {
    Arc::new(move |destination, caps| {
        let server = caps
            .server
            .as_deref()
            .ok_or_else(|| std::io::Error::other("no robotou server on the host"))?;
        let link = Arc::new(robotou_remote::HostLink::over_ssh(
            ssh.clone(),
            destination,
            server,
            caps.is_windows(),
        ));
        link.client()?;
        Ok(Some(link))
    })
}

/// A workspace to open once the connection is up.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingOpen {
    /// Names the cache directory: a profile id, or the destination.
    key: String,
    /// The root on the host; the home directory when `None`.
    root: Option<String>,
}

/// The remote workspace that is open.
pub struct RemoteWorkspace {
    pub destination: String,
    /// The profile id, or the destination: names the cache and the tmux session.
    pub key: String,
    /// The terminal sub-tabs opened on the host, the first by `remote terminal`.
    pub terminals: Vec<String>,
    /// The root on the host (SFTP form: `/C:/proj` on Windows).
    pub root: String,
    /// A Windows host: terminals and files only (see `robotou_remote::windows`).
    pub windows: bool,
    files: Arc<dyn RemoteFiles>,
    /// The local files and git panes, put aside while the remote ones are shown.
    local_panes: Vec<(robotou_core::PaneId, Box<dyn Pane>)>,
    /// The local copies of the workspace's files and where each stands with the host.
    pub copies: Copies,
}

impl RemoteWorkspace {
    /// The workspace's files, for listings off the UI thread.
    pub fn files(&self) -> Arc<dyn RemoteFiles> {
        Arc::clone(&self.files)
    }
}

/// Remote-host state the app keeps.
pub struct RemoteState {
    /// Profiles from `config.toml`'s `[[remote.hosts]]`.
    pub hosts: Vec<HostProfile>,
    /// Lists the SSH config's host aliases; replaced in tests.
    pub ssh_aliases: fn() -> Vec<String>,
    /// How `ssh` is run; a fake in tests.
    pub transport: Arc<dyn Transport>,
    /// How a workspace's files are reached; a fake in tests.
    pub open_files: OpenFiles,
    /// How a connection reaches the host's robotou server once the probe found it; `None`:
    /// `server stdio` over [`RemoteState::ssh`].
    pub linker: Option<robotou_remote::connection::Linker>,
    /// How a host's folders are listed for completion; a fake in tests.
    pub open_dir_lister: crate::remote_dirs::OpenDirLister,
    /// Terminals on the host to reattach once the workspace opens (by the extra part of their
    /// names), when a session that was left with them is resumed.
    pub reopen_terminals: Vec<String>,
    /// Where remote files are cached; `<data>/remote` unless a test sets it.
    pub cache_base: Option<PathBuf>,
    /// The connection, once one was asked for.
    pub connection: Option<Connection>,
    /// The open remote workspace.
    pub workspace: Option<RemoteWorkspace>,
    pending_open: Option<PendingOpen>,
    /// Port forwards of the current connection.
    pub forwards: Vec<robotou_remote::forward::Forward>,
    /// The `ssh` a workspace's files, terminals, language servers and forwards run (the
    /// connection's checks and git go through `transport`); a stand-in or a test's own config in
    /// tests.
    pub ssh: robotou_remote::OpenSsh,
    /// `remote server install` / `remove`.
    pub deploy: crate::remote_server::ServerDeploy,
    /// The connection was found down (unreachable) since it was last up: when it is up again,
    /// files whose save did not reach the host are sent.
    was_down: bool,
    /// The status text drawn last, so a redraw happens only when it changes.
    shown: Option<String>,
}

impl RemoteState {
    /// No profiles, the user's SSH config, and the system `ssh`.
    pub fn new() -> RemoteState {
        RemoteState {
            hosts: Vec::new(),
            ssh_aliases: robotou_remote::hosts::user_ssh_config_hosts,
            transport: Arc::new(robotou_remote::OpenSsh::default()),
            open_files: if cfg!(test) {
                // A test never reaches a real host or the real data directory by accident.
                |_, _| Err("this test did not set RemoteState::open_files".into())
            } else {
                open_on_server
            },
            linker: if cfg!(test) {
                // Tests' hosts have no server to link to; their files come from `open_files`.
                Some(Arc::new(|_, _| Ok(None)))
            } else {
                None
            },
            reopen_terminals: Vec::new(),
            open_dir_lister: if cfg!(test) {
                |_, _| Box::new(|_| Err("this test did not set open_dir_lister".into()))
            } else {
                crate::remote_dirs::open_over_sftp
            },
            cache_base: cfg!(test).then(|| {
                std::env::temp_dir().join(format!("robotou-test-cache-{}", std::process::id()))
            }),
            connection: None,
            workspace: None,
            pending_open: None,
            forwards: Vec::new(),
            ssh: robotou_remote::OpenSsh::default(),
            deploy: crate::remote_server::ServerDeploy::default(),
            was_down: false,
            shown: None,
        }
    }

    /// The picker's entries: profiles first, then SSH config aliases no profile uses.
    pub fn choices(&self) -> Vec<HostChoice> {
        let mut out: Vec<HostChoice> = self
            .hosts
            .iter()
            .map(|host| HostChoice {
                label: format!("{}  ({}:{})", host.label(), host.destination, host.root),
                destination: host.destination.clone(),
                profile: Some(host.id.clone()),
            })
            .collect();
        for alias in (self.ssh_aliases)() {
            if !self.hosts.iter().any(|h| h.destination == alias) {
                out.push(HostChoice {
                    label: format!("{alias}  (~/.ssh/config)"),
                    destination: alias,
                    profile: None,
                });
            }
        }
        out
    }

    /// The status-line text for the connection, e.g. `SSH dev: connected · Linux x86_64 · …`.
    pub fn status(&self, now: Instant) -> Option<String> {
        let conn = self.connection.as_ref()?;
        if conn.state() == &ConnectionState::Disconnected {
            return None;
        }
        let mut text = format!("SSH {}: {}", conn.destination(), conn.state().label());
        if let Some(wait) = conn.retry_in(now) {
            text.push_str(&format!(
                " · {}",
                t!("retry in {n}s", n = wait.as_secs() + 1)
            ));
        } else if conn.gave_up() {
            text.push_str(&format!(
                " · {}",
                t!(
                    "gave up after {tries} tries: ssh connect {destination} tries again",
                    tries = robotou_core::RECONNECT_TRIES,
                    destination = conn.destination()
                )
            ));
        }
        if !self.forwards.is_empty() {
            let up = self
                .forwards
                .iter()
                .filter(|f| *f.state() == robotou_remote::forward::ForwardState::Up)
                .count();
            text.push_str(&format!(
                " · {}",
                t!("forwards {up}/{all}", up, all = self.forwards.len())
            ));
        }
        Some(text)
    }

    /// The status-line text for the remote workspace's files, e.g. `1 not on host · saving 1
    /// file…`, or `None` when there is nothing to say. Short, and drawn first, so a narrow terminal
    /// never hides that a file is not on the host.
    pub fn files_status(&self) -> Option<String> {
        let ws = self.workspace.as_ref()?;
        let (fetching, uploading) = ws.copies.busy();
        let mut parts = Vec::new();
        let kept = ws.copies.not_on_host();
        if kept > 0 {
            parts.push(t!("{kept} not on host", kept));
        }
        if uploading > 0 {
            parts.push(t!("saving {uploading}…", uploading));
        }
        if fetching > 0 {
            parts.push(t!("opening {fetching}…", fetching));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// The saved state of the local pane `id` (files or git) while a remote workspace shows its
    /// own in its place, so a session keeps the local project.
    pub fn local_state(&self, id: robotou_core::PaneId) -> Option<Value> {
        let ws = self.workspace.as_ref()?;
        ws.local_panes
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, pane)| pane.save_state())
    }

    pub(crate) fn cache_base(&self) -> Option<PathBuf> {
        self.cache_base
            .clone()
            .or_else(|| robotou_core::config::data_dir().map(|d| d.join("remote")))
    }
}

impl Default for RemoteState {
    fn default() -> RemoteState {
        RemoteState::new()
    }
}

/// The tmux session on the host of a workspace's terminal: `robotou-<key>-<folder>-<hash>`, or
/// with the extra part of its name (`…-<hash>-<extra>`). The folder and a hash of the whole root
/// are in it, so two workspaces on one host (in one robotou or two) never share a shell.
pub(crate) fn host_tmux_name(key: &str, root: &str, extra: Option<&str>) -> String {
    // FNV-1a: stable across builds, unlike the standard hasher, so a session is found again.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in root.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let folder = match root.trim_end_matches('/').rsplit('/').next() {
        Some(folder) if !folder.is_empty() => safe_name(folder),
        _ => "root".into(),
    };
    let base = format!("robotou-{}-{folder}-{hash:08x}", safe_name(key));
    let name = match extra {
        None => base,
        Some(extra) => format!("{base}-{}", safe_name(extra)),
    };
    // As tmux stores it: it turns `.` and `:` into `_` (they separate window and pane in a
    // target), so a host such as `100.96.0.2` is found again by this name.
    name.replace(['.', ':'], "_")
}

/// Whether `name` is one of the workspace's terminals on the host (`key`, `root`): the first or
/// another one (see [`host_tmux_name`]). Its extra part, `""` for the first.
pub(crate) fn host_tmux_extra<'a>(key: &str, root: &str, name: &'a str) -> Option<&'a str> {
    let base = host_tmux_name(key, root, None);
    let rest = name.strip_prefix(&base)?;
    match rest {
        "" => Some(""),
        _ => rest.strip_prefix('-'),
    }
}

/// Whether `name` is a terminal of `key`'s host under the names robotou gave before each folder
/// had its own (`robotou-<key>`, `robotou-<key>-<extra>`): one for no folder, which nothing
/// reattaches now. Another folder's session (`…-<folder>-<8 hex>`) is not one.
pub(crate) fn old_host_tmux_name(key: &str, name: &str) -> bool {
    let base = format!("robotou-{}", safe_name(key)).replace(['.', ':'], "_");
    let Some(rest) = name.strip_prefix(&base) else {
        return false;
    };
    let hex8 = |part: &str| part.len() == 8 && part.bytes().all(|b| b.is_ascii_hexdigit());
    match rest.strip_prefix('-') {
        _ if rest.is_empty() => true,
        Some(extra) => !extra.split('-').any(hex8),
        None => false,
    }
}

/// The extra part of a terminal sub-tab's name (`dev (remote) 2` → `2`; empty for the first).
pub(crate) fn terminal_extra(key: &str, name: &str) -> Option<String> {
    let rest = name.strip_prefix(&format!("{key} (remote)"))?;
    Some(rest.trim().to_string())
}

/// The remote command that shows the host terminal `name` (made in `root` when missing) and
/// keeps it running when the connection drops, so running it again reattaches: through the
/// host's robotou server (see `robotou_server`), or tmux. A session tmux keeps already stays
/// with it. `None` when the host can keep neither.
pub(crate) fn host_attach_line(
    caps: &robotou_remote::Capabilities,
    name: &str,
    root: &str,
) -> Option<String> {
    use robotou_remote::quote::{sh_command, sh_quote};
    if caps.is_windows() {
        // No tmux there: the server or nothing.
        use robotou_remote::windows::{cmd_call, cmd_quote, native_path};
        let dir = native_path(root);
        return caps.server.as_ref().map(|server| {
            format!(
                "cd /d {} && {}",
                cmd_quote(&dir),
                cmd_call(server, &["server", "attach", name, "--cwd", &dir])
            )
        });
    }
    let tmux = sh_command(&["tmux", "new-session", "-A", "-s", name, "-c", root]);
    match (&caps.server, &caps.tmux) {
        (Some(server), tmux_version) => {
            let server = sh_command(&[server, "server", "attach", name, "--cwd", root]);
            let script = match tmux_version {
                Some(_) => format!(
                    "if tmux has-session -t {} 2>/dev/null; then exec {tmux}; fi; exec {server}",
                    sh_quote(&format!("={name}"))
                ),
                None => format!("exec {server}"),
            };
            // `sh`, whatever the login shell is (fish, csh, …).
            Some(format!("sh -c {}", sh_quote(&script)))
        }
        (None, Some(_)) => Some(tmux),
        (None, None) => None,
    }
}

/// The remote line that ends the host terminals `names` (exact names), wherever the host keeps
/// them; nothing when it keeps none.
pub(crate) fn host_end_line(caps: &robotou_remote::Capabilities, names: &[String]) -> String {
    use robotou_remote::quote::sh_quote;
    if caps.is_windows() {
        let Some(server) = &caps.server else {
            return String::new();
        };
        return names
            .iter()
            .map(|name| {
                format!(
                    "{} 2>nul",
                    robotou_remote::windows::cmd_call(server, &["server", "kill", name])
                )
            })
            .collect::<Vec<_>>()
            .join(" & ");
    }
    let mut line = String::new();
    for name in names {
        if caps.tmux.is_some() {
            let target = sh_quote(&format!("={name}"));
            line.push_str(&format!("tmux kill-session -t {target} 2>/dev/null; "));
        }
        if let Some(server) = &caps.server {
            let (server, name) = (sh_quote(server), sh_quote(name));
            line.push_str(&format!("{server} server kill {name} 2>/dev/null; "));
        }
    }
    line
}

/// The remote line that lists the host's kept terminals in the columns of
/// [`robotou_core::tmux::LIST_FORMAT`]: tmux's and the robotou server's.
pub(crate) fn host_list_line(caps: &robotou_remote::Capabilities) -> String {
    use robotou_remote::quote::sh_quote;
    if caps.is_windows() {
        return match &caps.server {
            Some(server) => format!(
                "{} 2>nul",
                robotou_remote::windows::cmd_call(server, &["server", "list"])
            ),
            None => "rem nothing kept".into(),
        };
    }
    let mut line = format!(
        "tmux list-sessions -F {} 2>/dev/null; ",
        sh_quote(robotou_core::tmux::LIST_FORMAT)
    );
    if let Some(server) = &caps.server {
        line.push_str(&format!("{} server list 2>/dev/null; ", sh_quote(server)));
    }
    line
}

/// The terminal pane command that opens one of `ws`'s remote terminals, and its arguments
/// (`[sub-tab name, program, args…]`): tmux's `new-session -A` when the host has tmux, so the
/// same command reattaches; a login shell otherwise. `extra` names any but the first terminal
/// (`2`, `3`, or a name of the user's): its sub-tab and its own tmux session.
fn terminal_command(
    ws: &RemoteWorkspace,
    caps: &robotou_remote::Capabilities,
    ssh: &robotou_remote::OpenSsh,
    extra: Option<&str>,
) -> (&'static str, Vec<String>) {
    use robotou_remote::quote::sh_quote;
    let name = match extra {
        None => format!("{} (remote)", ws.key),
        Some(extra) => format!("{} (remote) {extra}", ws.key),
    };
    let session = host_tmux_name(&ws.key, &ws.root, extra);
    let (command, remote_command) = match host_attach_line(caps, &session, &ws.root) {
        Some(line) => ("term.open_relaunch", line),
        None if caps.is_windows() => (
            "term.open_command",
            format!(
                "cd /d {} && cmd",
                robotou_remote::windows::cmd_quote(&robotou_remote::windows::native_path(&ws.root))
            ),
        ),
        None => (
            "term.open_command",
            format!("cd {} && exec \"${{SHELL:-sh}}\" -l", sh_quote(&ws.root)),
        ),
    };
    let mut args = vec![name, ssh.options.program.to_string_lossy().into_owned()];
    args.extend(ssh.terminal_args(&ws.destination, &remote_command));
    (command, args)
}

/// A remote terminal shown through the host's robotou server, on the connection the files use
/// (M8-5): `[name, robotou:host, <session>, <folder>]`. `None` when the workspace's files do
/// not go through the server, or when tmux on the host keeps that session already (it stays
/// with tmux, shown over `ssh` as before).
fn host_terminal(
    ws: &RemoteWorkspace,
    caps: &robotou_remote::Capabilities,
    extra: Option<&str>,
) -> Option<Vec<String>> {
    let link = ws.files().host_link()?;
    let session = host_tmux_name(&ws.key, &ws.root, extra);
    if caps.tmux.is_some() && !caps.is_windows() {
        let argv = ["tmux", "has-session", "-t", &format!("={session}")].map(String::from);
        let kept_by_tmux = link
            .with(|c| {
                c.run(
                    &argv,
                    "",
                    &Default::default(),
                    b"",
                    std::time::Duration::from_secs(10),
                )
            })
            .map(|ran| ran.code == Some(0));
        match kept_by_tmux {
            Ok(false) => {}
            // In tmux, or the host could not say: shown as before.
            _ => return None,
        }
    }
    let dir = if caps.is_windows() {
        robotou_remote::windows::native_path(&ws.root)
    } else {
        ws.root.clone()
    };
    let name = match extra {
        None => format!("{} (remote)", ws.key),
        Some(extra) => format!("{} (remote) {extra}", ws.key),
    };
    Some(vec![
        name,
        robotou_term::session::HOST_PROGRAM.to_string(),
        session,
        dir,
    ])
}

/// Starts a workspace's language servers on the host: `ssh <host> -- cd <root> && exec
/// "$SHELL" -lc '<server>'` (the login shell, so the user's PATH finds the server), with every
/// message's paths mapped between the cache and the host.
fn remote_lsp_spawner(
    ssh: robotou_remote::OpenSsh,
    destination: &str,
    root: &str,
    cache_root: &Path,
) -> robotou_lsp::Spawner {
    let destination = destination.to_string();
    let root = root.to_string();
    let map = robotou_lsp::UriMap::new(cache_root, &root).map(Arc::new);
    Box::new(move |id, argv, cwd, events| {
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        let full = host_command(&ssh, &destination, &root, &words);
        robotou_lsp::Client::spawn_mapped(id, &full, cwd, events, map.clone())
    })
}

/// Language servers for a workspace whose host has robotou's server: started there, on the
/// connection the files use (Windows hosts too).
fn server_lsp_spawner(
    link: Arc<robotou_remote::HostLink>,
    root: &str,
    windows: bool,
    cache_root: &Path,
) -> robotou_lsp::Spawner {
    let root = root.to_string();
    let map = robotou_lsp::UriMap::new(cache_root, &root).map(Arc::new);
    Box::new(move |id, argv, _cwd, events| {
        let started = robotou_remote::server_process::start_on_host(&link, argv, &root, windows)?;
        Ok(robotou_lsp::Client::over(
            id,
            started,
            &argv[0],
            events,
            map.clone(),
        ))
    })
}

/// The command line that runs `argv` on `destination` in `root`, through the login shell so the
/// user's PATH finds the program: `ssh <host> -- cd <root> && exec "$SHELL" -lc '<argv>'`, with
/// the usual non-interactive options and no terminal. Language servers and the debugger use it.
pub(crate) fn host_command(
    ssh: &robotou_remote::OpenSsh,
    destination: &str,
    root: &str,
    argv: &[&str],
) -> Vec<String> {
    use robotou_remote::quote::{sh_command, sh_quote};
    let command = format!(
        "cd {} && exec \"${{SHELL:-sh}}\" -lc {}",
        sh_quote(root),
        sh_quote(&sh_command(argv))
    );
    let mut full = vec![ssh.options.program.to_string_lossy().into_owned()];
    full.extend(ssh.args(destination, &command));
    full
}

/// Language servers for a Windows host's workspace: none yet; each start fails with the reason.
fn no_lsp_spawner() -> robotou_lsp::Spawner {
    Box::new(|_, _, _, _| {
        Err(std::io::Error::other(t!(
            "language servers do not run on Windows hosts yet"
        )))
    })
}

/// A folder typed for a Windows host, in the form [`host_folder`] takes: `C:\proj` is
/// `/C:/proj`, `~\proj` is `~/proj`.
pub(crate) fn windows_typed(typed: &str) -> String {
    let typed = typed.trim().trim_matches('"').replace('\\', "/");
    let drive = typed.len() >= 2
        && typed.as_bytes()[1] == b':'
        && typed.as_bytes()[0].is_ascii_alphabetic();
    if drive {
        robotou_remote::windows::sftp_path(&typed)
    } else {
        typed
    }
}

/// A cache directory name for `key`: letters, digits, `-`, `_` and `.` kept, others `_`.
fn safe_name(key: &str) -> String {
    let name: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.chars().all(|c| c == '.') {
        format!("_{name}")
    } else {
        name
    }
}

/// The local directory that mirrors `root` (an absolute POSIX path) for `key`. Components that
/// could leave the directory (`..`, empty) are dropped.
/// Makes `dir` (the remote cache) and leaves it readable by this user only: it holds copies of
/// the hosts' files, secrets included, and the umask may well let the group or others in
/// (`0775` here). A directory already there is tightened too. Everything below is then out of
/// other users' reach, whatever its own mode. On Windows the per-user data directory is
/// private already.
pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir)?.permissions().mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// The absolute folder on the host that `typed` names: `~`, `~/…` and relative folders are in
/// `home`; a trailing `/` is dropped, so one folder is remembered once.
pub(crate) fn host_folder(typed: &str, home: &str) -> String {
    let typed = typed.trim().trim_matches('"');
    let home = home.trim_end_matches('/');
    let full = match typed {
        "" | "~" => home.to_string(),
        _ if typed.starts_with('/') => typed.to_string(),
        _ => format!("{home}/{}", typed.strip_prefix("~/").unwrap_or(typed)),
    };
    match full.trim_end_matches('/') {
        "" => "/".into(),
        folder => folder.into(),
    }
}

fn cache_dir(base: &Path, key: &str, root: &str) -> PathBuf {
    let mut dir = base.join(safe_name(key));
    let parts: Vec<&str> = root
        .split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    if parts.is_empty() {
        dir.push("_root");
    }
    for part in parts {
        dir.push(safe_name(part));
    }
    dir
}

impl App {
    /// Opens the host picker: the configured hosts, and any `user@host` typed into it. With
    /// `open_workspace`, the chosen host's folder is asked for next and opens as the workspace
    /// once connected.
    pub(crate) fn open_host_picker(&mut self, open_workspace: bool) {
        let mut picker = HostPickerState::new(self.remote.choices());
        picker.open_workspace = open_workspace;
        self.mode = Mode::HostPicker(picker);
    }

    /// What choosing `host` in the picker does.
    pub(crate) fn pick_host(&mut self, host: &HostChoice, open_workspace: bool) {
        if open_workspace {
            let (target, root) = match &host.profile {
                Some(id) => {
                    let root = self.remote.hosts.iter().find(|h| &h.id == id);
                    (id.clone(), root.map_or("~/".into(), |h| h.root.clone()))
                }
                None => (host.destination.clone(), "~/".into()),
            };
            // The folder on the host next: the profile's root or the home folder, to keep or
            // change before Enter.
            self.run_command(
                "cmdline.prefill",
                vec![format!("remote open {target} {root}")],
            );
        } else {
            self.ssh_connect(&host.destination);
        }
    }

    /// `remote open <profile id or destination> [root]`: connects and opens `root` (`~/…` and
    /// relative folders are in the home folder), else the profile's root, or the home folder of
    /// a destination that no profile names.
    pub(crate) fn remote_open_at(&mut self, target: &str, root: Option<String>) {
        let (destination, mut pending) = match self.remote.hosts.iter().find(|h| h.id == target) {
            Some(profile) => (
                profile.destination.clone(),
                PendingOpen {
                    key: profile.id.clone(),
                    root: Some(profile.root.clone()),
                },
            ),
            None => (
                target.to_string(),
                PendingOpen {
                    key: target.to_string(),
                    root: None,
                },
            ),
        };
        if let Some(root) = root.filter(|r| !r.trim().is_empty()) {
            pending.root = Some(root);
        }
        let connected = self.remote.connection.as_ref().is_some_and(|c| {
            c.destination() == destination && matches!(c.state(), ConnectionState::Connected(_))
        });
        if !connected {
            self.ssh_connect(&destination);
        }
        self.remote.pending_open = Some(pending);
        self.open_pending_workspace();
    }

    /// Connects to `destination`, replacing (and cancelling) any earlier connection. A remote
    /// workspace on another host is closed.
    pub(crate) fn ssh_connect(&mut self, destination: &str) {
        if self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.destination != destination)
        {
            self.remote_close();
        }
        self.remote.pending_open = None;
        self.stop_forwards();
        let mut conn = Connection::new(destination, Arc::clone(&self.remote.transport))
            .with_linker(
                self.remote
                    .linker
                    .clone()
                    .unwrap_or_else(|| ssh_linker(self.remote.ssh.clone())),
            );
        conn.connect();
        // The status line shows the connection from now on, so no separate message.
        self.remote.connection = Some(conn);
    }

    /// Disconnects, cancelling an attempt or retry in progress, and closes the remote workspace.
    pub(crate) fn ssh_disconnect(&mut self) {
        self.remote.pending_open = None;
        self.stop_forwards();
        if self.remote.workspace.is_some() {
            self.remote_close();
        }
        match self.remote.connection.take() {
            Some(mut conn) => {
                conn.disconnect();
                self.notify(format!("SSH {}: disconnected", conn.destination()));
            }
            None => self.notify(t!("SSH: not connected")),
        }
    }

    /// Opens the pending workspace if its connection is up.
    fn open_pending_workspace(&mut self) {
        let Some(conn) = self.remote.connection.as_ref() else {
            return;
        };
        let caps = match conn.state() {
            ConnectionState::Connected(caps) => caps,
            // The workspace needs the host's server: say how to get it there.
            ConnectionState::NoServer(_) | ConnectionState::OldServer { .. } => {
                if self.remote.pending_open.take().is_some() {
                    let why = conn.state().label();
                    self.notify(t!("remote workspace not opened: {why}", why));
                }
                return;
            }
            _ => return,
        };
        let Some(pending) = self.remote.pending_open.take() else {
            return;
        };
        let link = conn.link();
        let destination = conn.destination().to_string();
        let typed = pending.root.as_deref().unwrap_or("");
        let windows = caps.is_windows();
        let root = if windows {
            host_folder(&windows_typed(typed), &caps.home)
        } else {
            host_folder(typed, &caps.home)
        };
        if let Err(err) = self.open_workspace(&destination, &pending.key, &root, windows, link) {
            self.notify(t!("remote workspace not opened: {err}", err));
        }
    }

    fn open_workspace(
        &mut self,
        destination: &str,
        key: &str,
        root: &str,
        windows: bool,
        link: Option<Arc<robotou_remote::HostLink>>,
    ) -> Result<(), String> {
        let base = self
            .remote
            .cache_base()
            .ok_or_else(|| t!("no data directory for the remote cache"))?;
        private_dir(&base)
            .map_err(|e| t!("cannot create {base}: {e}", base = base.display(), e))?;
        let files = (self.remote.open_files)(link, root)?;
        // A mistyped folder is said so, not opened as an empty tree.
        files
            .list_dir(&robotou_core::workspace_fs::RelPath::root())
            .map_err(|e| {
                t!(
                    "cannot open {destination}:{root}: {e}",
                    destination,
                    root,
                    e
                )
            })?;
        let cache_root = cache_dir(&base, key, root);
        std::fs::create_dir_all(&cache_root).map_err(|e| {
            t!(
                "cannot create {cache_root}: {e}",
                cache_root = cache_root.display(),
                e
            )
        })?;
        let tree = robotou_files::FilesPane::with_backend(&cache_root, files.clone());
        let git = if let Some(link) = files.host_link() {
            // Through the host's server: on the files' connection, Windows hosts too.
            let git_host = Arc::new(robotou_remote::git::SshGit::through_server(
                link,
                &cache_root,
                root,
            ));
            robotou_git::GitPane::with_host(&cache_root, git_host)
        } else if windows {
            robotou_git::GitPane::unavailable(t!(
                "git does not run on Windows hosts yet: use it in the remote terminal"
            ))
        } else {
            let git_host = Arc::new(robotou_remote::git::SshGit::new(
                Arc::clone(&self.remote.transport),
                destination,
                &cache_root,
                root,
            ));
            robotou_git::GitPane::with_host(&cache_root, git_host)
        };
        let previous = match self.remote.workspace.take() {
            // Switching between remote workspaces keeps the local panes put aside first.
            Some(ws) => {
                self.close_remote_terminals(&ws.terminals);
                ws.local_panes
            }
            None => [self.docks.files, self.docks.git]
                .into_iter()
                .filter_map(|id| self.panes.remove(&id).map(|pane| (id, pane)))
                .collect(),
        };
        self.panes.insert(self.docks.files, Box::new(tree));
        self.panes.insert(self.docks.git, Box::new(git));
        // Language servers for the workspace's files run on the host, behind ssh.
        let spawner = if let Some(link) = files.host_link() {
            server_lsp_spawner(link, root, windows, &cache_root)
        } else if windows {
            no_lsp_spawner()
        } else {
            remote_lsp_spawner(self.remote.ssh.clone(), destination, root, &cache_root)
        };
        self.lsp.set_remote(cache_root.clone(), spawner);
        let (copies, problem) = Copies::load(&cache_root);
        let kept = copies.not_on_host();
        crate::workspaces::remember(crate::workspaces::Place::Remote {
            target: key.to_string(),
            root: root.to_string(),
        });
        // Terminals on the host are shown through its server when the files go through it.
        robotou_term::session::use_host(files.host_link().map(|link| {
            let dialer: robotou_term::session::HostDialer =
                Arc::new(move || link.client().map(|(client, _)| client));
            dialer
        }));
        // New terminals are on the host from now on.
        self.run_on_terminal("term.remote_mode", &["on".into()]);
        self.tell_sql_panes(true);
        self.remote.workspace = Some(RemoteWorkspace {
            destination: destination.to_string(),
            key: key.to_string(),
            terminals: Vec::new(),
            root: root.to_string(),
            windows,
            files,
            local_panes: previous,
            copies,
        });
        let message = if kept > 0 {
            t!(
                "remote workspace {destination}:{root} · {kept} not on host: remote push",
                destination,
                root,
                kept
            )
        } else {
            t!(
                "remote workspace {destination}:{root} · remote close returns to the local project",
                destination,
                root
            )
        };
        self.notify(problem.unwrap_or(message));
        // The profile's approved forwards start with its workspace.
        let approved = self
            .remote
            .hosts
            .iter()
            .find(|h| h.id == key)
            .map(|h| h.forwards.clone())
            .unwrap_or_default();
        for rule in approved {
            self.remote_forward(&rule);
        }
        // A terminal panel on screen follows the workspace to the host at once; a hidden one
        // does when it is shown.
        if crate::app::DockKind::Terminal.visible(self.ws.active_tab()) {
            if let Err(why) = self.open_remote_terminal_named(None, false) {
                self.notify(why);
            }
        }
        // Resumed: the terminals that were left running on the host come back.
        for extra in std::mem::take(&mut self.remote.reopen_terminals) {
            let extra = (!extra.is_empty()).then_some(extra.as_str());
            if let Err(why) = self.open_remote_terminal_named(extra, false) {
                self.notify(why);
            }
        }
        // Saves that did not reach the host last time go now (still checked for conflicts).
        if self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.copies.unsent() > 0)
        {
            self.remote_push();
        }
        Ok(())
    }

    /// `remote terminal`: a terminal on the host in the workspace's root. With tmux there it is
    /// the workspace's own tmux session (see [`host_tmux_name`]), made or reattached
    /// (`new-session -A`): what runs in it keeps running when the connection drops, and the
    /// terminal reattaches by itself once the host is back. Without tmux it is a plain login shell, which ends with the connection.
    pub(crate) fn remote_terminal(&mut self) {
        if let Err(why) = self.open_remote_terminal() {
            self.notify(why);
        }
    }

    /// Opens the remote terminal, or switches to it when it is open, and shows the terminal
    /// panel. Returns its sub-tab name, or why there is none.
    pub(crate) fn open_remote_terminal(&mut self) -> Result<String, String> {
        self.open_remote_terminal_named(None, true)
    }

    /// `remote.terminal_new [name]`, which the terminal panel asks for in a remote workspace
    /// (Alt+T, `term new`, or shown with no terminal): the first terminal on the host when it is
    /// not open, else another one, called `name` or numbered.
    pub(crate) fn remote_terminal_new(&mut self, name: Option<&str>) {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return self.notify(t!("no remote workspace is open"));
        };
        let first = format!("{} (remote)", ws.key);
        let extra = match name {
            Some(name) if !name.trim().is_empty() => Some(name.trim().to_string()),
            _ if !self.terminal_has(&first) => None,
            _ => (2..)
                .map(|n| n.to_string())
                .find(|n| !self.terminal_has(&format!("{first} {n}"))),
        };
        let focus = self.focus == crate::app::Focus::Dock(crate::app::DockKind::Terminal);
        if let Err(why) = self.open_remote_terminal_named(extra.as_deref(), focus) {
            self.notify(why);
        }
    }

    /// Whether the terminal panel has a session called `name`.
    pub(crate) fn terminal_has(&self, name: &str) -> bool {
        self.panes
            .get(&self.docks.terminal)
            .is_some_and(|pane| pane.recent_output_in(name, 0).is_some())
    }

    /// Runs a command on the terminal panel.
    pub(crate) fn run_on_terminal(&mut self, command: &str, args: &[String]) {
        let mut ctx = robotou_core::Ctx::new();
        if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
            pane.run_command(command, args, &mut ctx);
        }
        self.process_requests(ctx.take_requests());
    }

    /// Opens a terminal on the host (see [`terminal_command`] for `extra`), or switches to it
    /// when it is open; with `focus`, shows and focuses the terminal panel.
    pub(crate) fn open_remote_terminal_named(
        &mut self,
        extra: Option<&str>,
        focus: bool,
    ) -> Result<String, String> {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return Err(t!("open a remote workspace first: remote open"));
        };
        let caps = match self.remote.connection.as_ref().map(|c| c.state()) {
            Some(ConnectionState::Connected(caps)) => caps.clone(),
            _ => return Err(t!("not connected to the host; ssh status says why")),
        };
        let (command, args) = match host_terminal(ws, &caps, extra) {
            Some(through_server) => ("term.open_relaunch", through_server),
            None => terminal_command(ws, &caps, &self.remote.ssh, extra),
        };
        let name = args[0].clone();
        self.run_on_terminal(command, &args);
        if let Some(ws) = self.remote.workspace.as_mut() {
            if !ws.terminals.contains(&name) {
                ws.terminals.push(name.clone());
            }
        }
        if focus && self.focus != crate::app::Focus::Dock(crate::app::DockKind::Terminal) {
            self.toggle_dock(crate::app::DockKind::Terminal);
        }
        if caps.tmux.is_none() && caps.server.is_none() {
            self.notify(
                "no tmux or robotou server on the host: this shell ends if the connection drops \
                 (remote server install keeps it running)",
            );
        }
        Ok(name)
    }

    /// `term run <command>` in a remote workspace: typed into the remote terminal (opened when
    /// needed), so builds and tests run on the host in the project root, under the login shell.
    /// Never falls back to a local shell.
    pub(crate) fn remote_run(&mut self, line: &str) -> anyhow::Result<()> {
        let name = self
            .open_remote_terminal()
            .map_err(|why| anyhow::anyhow!(t!("not run on the host: {why}", why)))?;
        let result = self
            .panes
            .get_mut(&self.docks.terminal)
            .and_then(|pane| pane.run_in_named_session(&name, line));
        match result {
            Some(Ok(())) | None => Ok(()),
            Some(Err(why)) => Err(anyhow::anyhow!(t!("not run on the host: {why}", why))),
        }
    }

    /// Closes a workspace's terminal sub-tabs on the host, and makes new terminals local again.
    /// tmux keeps the sessions on the host, so `remote terminal` reattaches to them later.
    fn close_remote_terminals(&mut self, terminals: &[String]) {
        for name in terminals {
            self.run_on_terminal("term.close_named", std::slice::from_ref(name));
        }
        self.run_on_terminal("term.remote_mode", &["off".into()]);
        robotou_term::session::use_host(None);
    }

    /// `remote forward <rule>`: forwards a local port (on 127.0.0.1 only) to the connected host,
    /// e.g. `8080`, `8080:3000` or `15432:db:5432`. Refused when the port is taken here.
    pub(crate) fn remote_forward(&mut self, spec: &str) {
        let rule = match robotou_remote::forward::ForwardRule::parse(spec) {
            Ok(rule) => rule,
            Err(e) => return self.notify(e),
        };
        let destination = match self.remote.connection.as_ref() {
            Some(conn) if matches!(conn.state(), ConnectionState::Connected(_)) => {
                conn.destination().to_string()
            }
            _ => {
                return self.notify(t!(
                    "not connected to a host; ssh connect or remote open first"
                ))
            }
        };
        if self
            .remote
            .forwards
            .iter()
            .any(|f| f.rule.local == rule.local)
        {
            return self.notify(t!("port {local} is already forwarded", local = rule.local));
        }
        let label = rule.label();
        // Through the host's server when the workspace there uses it: no `ssh` of its own.
        let link = self
            .remote
            .workspace
            .as_ref()
            .filter(|ws| ws.destination == destination)
            .and_then(|ws| ws.files().host_link());
        let started = match link {
            Some(link) => robotou_remote::forward::Forward::through_server(link, rule),
            None => {
                robotou_remote::forward::Forward::start(self.remote.ssh.clone(), &destination, rule)
            }
        };
        match started {
            Ok(forward) => {
                self.remote.forwards.push(forward);
                self.notify(t!("forwarding {label}", label));
            }
            Err(why) => self.notify(t!("not forwarded: {why}", why)),
        }
    }

    /// `remote unforward <local port>`.
    pub(crate) fn remote_unforward(&mut self, port: &str) {
        let Ok(port) = port.trim().parse::<u16>() else {
            return self.notify(t!("usage: remote unforward <local port>"));
        };
        let before = self.remote.forwards.len();
        self.remote.forwards.retain(|f| f.rule.local != port);
        if self.remote.forwards.len() == before {
            self.notify(t!("port {port} is not forwarded", port));
        } else {
            self.notify(t!("stopped forwarding port {port}", port));
        }
    }

    /// `remote forwards`: each forward and its state.
    pub(crate) fn remote_list_forwards(&mut self) {
        if self.remote.forwards.is_empty() {
            return self.notify(t!("no port forwards; remote forward <port> adds one"));
        }
        let now = Instant::now();
        let list: Vec<String> = self
            .remote
            .forwards
            .iter()
            .map(|f| match f.last_error() {
                Some(why) => format!(
                    "{} {} ({})",
                    f.rule.label(),
                    f.state().label(now),
                    t!("last connection: {why}", why)
                ),
                None => format!("{} {}", f.rule.label(), f.state().label(now)),
            })
            .collect();
        self.notify(list.join(" · "));
    }

    fn stop_forwards(&mut self) {
        // Dropping a forward stops its ssh.
        self.remote.forwards.clear();
    }

    /// Something that needs the host failed as if the connection were gone: check it now, so the
    /// status line tells the truth and the connection is retried (with backoff) when it is.
    pub(crate) fn remote_check_connection(&mut self) {
        if let Some(conn) = self.remote.connection.as_mut() {
            if matches!(conn.state(), ConnectionState::Connected(_)) {
                conn.connect();
            }
        }
    }

    /// The remote workspace to open again at the next start, with its terminals.
    pub(crate) fn remote_reopen(&self) -> Option<robotou_core::session::RemoteReopen> {
        let ws = self.remote.workspace.as_ref()?;
        Some(robotou_core::session::RemoteReopen {
            target: ws.key.clone(),
            root: ws.root.clone(),
            terminals: ws
                .terminals
                .iter()
                .filter_map(|name| terminal_extra(&ws.key, name))
                .collect(),
        })
    }

    /// `quit` in a remote workspace: its tmux sessions on the host end too (best effort, for a
    /// few seconds at most), and are not reopened at the next start.
    pub(crate) fn end_remote_terminals(&mut self) {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        let names: Vec<String> = ws
            .terminals
            .drain(..)
            .filter_map(|name| terminal_extra(&ws.key, &name))
            .map(|extra| {
                host_tmux_name(
                    &ws.key,
                    &ws.root,
                    (!extra.is_empty()).then_some(extra.as_str()),
                )
            })
            .collect();
        let caps = match self.remote.connection.as_ref().map(|c| c.state()) {
            Some(ConnectionState::Connected(caps)) => caps.clone(),
            _ => return,
        };
        let line = host_end_line(&caps, &names);
        if line.is_empty() {
            return;
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let result = self.remote.transport.run(
            &ws.destination,
            &line,
            std::time::Duration::from_secs(5),
            &cancel,
        );
        match result {
            Ok(out) if out.status == Some(0) => {}
            Ok(out) => tracing::warn!("ending terminals on the host: {}", out.stderr.trim()),
            Err(e) => tracing::warn!("ending terminals on the host: {e}"),
        }
    }

    /// Tells the SQL panes whether a remote workspace is open: then a database their form names
    /// that is not a file here is opened from the host.
    pub(crate) fn tell_sql_panes(&mut self, remote: bool) {
        let arg = [if remote { "on" } else { "off" }.to_string()];
        for pane in self
            .panes
            .values_mut()
            .filter(|p| p.kind() == robotou_core::PaneKind::Sql)
        {
            pane.run_command("sql.remote_mode", &arg, &mut robotou_core::Ctx::new());
        }
    }

    /// `remote close`: back to the local files tree. The connection stays.
    pub(crate) fn remote_close(&mut self) {
        match self.remote.workspace.take() {
            Some(ws) => {
                self.tell_sql_panes(false);
                self.close_remote_terminals(&ws.terminals);
                self.lsp.clear_remote();
                self.stop_host_debugging();
                self.stop_forwards();
                for (id, pane) in ws.local_panes {
                    self.panes.insert(id, pane);
                }
                let kept = ws.copies.not_on_host();
                let mut message = t!(
                    "remote workspace {destination}:{root} closed",
                    destination = ws.destination,
                    root = ws.root
                );
                if kept > 0 {
                    message.push_str(&t!(
                        "; {kept} file(s) not on the host are kept for when it opens again",
                        kept
                    ));
                }
                self.notify(message);
            }
            None => self.notify(t!("no remote workspace is open")),
        }
    }

    /// The root of the local project, also while a remote workspace is shown: where new
    /// terminals start and what the agent works on.
    pub(crate) fn local_root(&self) -> PathBuf {
        self.remote
            .local_state(self.docks.files)
            .and_then(|state| state.get("root").and_then(Value::as_str).map(PathBuf::from))
            .unwrap_or_else(|| self.files_root())
    }

    /// Applies connection results and finished fetches, and reports whether the screen must be
    /// redrawn.
    pub(crate) fn poll_remote(&mut self) -> bool {
        let mut dirty = false;
        let now = Instant::now();
        for forward in &mut self.remote.forwards {
            dirty |= forward.poll(now);
        }
        if let Some(conn) = self.remote.connection.as_mut() {
            conn.poll();
            match conn.state() {
                ConnectionState::Unreachable(_) => self.remote.was_down = true,
                ConnectionState::Connected(_) if self.remote.was_down => {
                    self.remote.was_down = false;
                    let unsent = self
                        .remote
                        .workspace
                        .as_ref()
                        .is_some_and(|ws| ws.copies.unsent() > 0);
                    if unsent {
                        self.remote_push();
                        dirty = true;
                    }
                    // Servers behind the lost connection are gone; start them again.
                    if self.remote.workspace.is_some() {
                        self.lsp.restart_remote();
                    }
                }
                _ => {}
            }
        }
        if self.remote.pending_open.is_some() {
            let before = self.remote.workspace.is_some();
            self.open_pending_workspace();
            dirty |= before != self.remote.workspace.is_some();
        }
        dirty |= self.poll_remote_files();
        dirty |= self.poll_server_deploy();
        let text = [
            self.remote.files_status(),
            self.remote.status(Instant::now()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let text = (!text.is_empty()).then_some(text);
        if text != self.remote.shown {
            self.remote.shown = text;
            dirty = true;
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(key: &str, root: &str) -> RemoteWorkspace {
        struct NoFiles;
        impl robotou_core::workspace_fs::FileSystemBackend for NoFiles {
            fn list_dir(
                &self,
                _: &robotou_core::workspace_fs::RelPath,
            ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
                Ok(Vec::new())
            }
            fn list_files(
                &self,
                _: usize,
            ) -> std::io::Result<Vec<robotou_core::workspace_fs::RelPath>> {
                Ok(Vec::new())
            }
        }
        impl RemoteFiles for NoFiles {
            fn fetch(
                &self,
                _: &robotou_core::workspace_fs::RelPath,
                _: u64,
            ) -> std::io::Result<robotou_remote::Fetched> {
                Err(std::io::Error::other("none"))
            }
            fn store(
                &self,
                _: &robotou_core::workspace_fs::RelPath,
                _: &[u8],
                _: robotou_remote::Base,
            ) -> Result<robotou_remote::Version, robotou_remote::StoreError> {
                Err(robotou_remote::StoreError::Failed(std::io::Error::other(
                    "none",
                )))
            }
        }
        let cache = std::env::temp_dir().join("robotou-terminal-command-test");
        RemoteWorkspace {
            destination: "deb@dev".into(),
            key: key.into(),
            terminals: Vec::new(),
            root: root.into(),
            windows: false,
            files: Arc::new(NoFiles),
            local_panes: Vec::new(),
            copies: Copies::load(&cache).0,
        }
    }

    /// A Windows host keeps terminals with its robotou server alone, through `cmd` lines.
    #[test]
    fn windows_hosts_get_cmd_lines() {
        let mut caps = robotou_remote::Capabilities {
            os: "Windows".into(),
            server: Some(r"C:\Users\me\.robotou\bin\robotou.exe".into()),
            ..robotou_remote::Capabilities::default()
        };
        assert_eq!(
            host_attach_line(&caps, "robotou-dev-p-1", "/C:/Users/me/my proj").as_deref(),
            Some(
                r#"cd /d "C:\Users\me\my proj" && call C:\Users\me\.robotou\bin\robotou.exe server attach robotou-dev-p-1 --cwd "C:\Users\me\my proj""#
            )
        );
        assert_eq!(
            host_end_line(&caps, &["a".into(), "b c".into()]),
            r#"call C:\Users\me\.robotou\bin\robotou.exe server kill a 2>nul & call C:\Users\me\.robotou\bin\robotou.exe server kill "b c" 2>nul"#
        );
        assert_eq!(
            host_list_line(&caps),
            r"call C:\Users\me\.robotou\bin\robotou.exe server list 2>nul"
        );
        caps.server = None;
        assert_eq!(host_attach_line(&caps, "s", "/C:/p"), None, "no tmux there");
        assert_eq!(host_end_line(&caps, &["a".into()]), "");

        let mut ws = workspace("dev", "/C:/Users/me/p");
        ws.windows = true;
        let ssh = robotou_remote::OpenSsh::new(robotou_remote::SshOptions::default());
        let (command, args) = terminal_command(&ws, &caps, &ssh, None);
        assert_eq!(command, "term.open_command");
        assert_eq!(args.last().unwrap(), r"cd /d C:\Users\me\p && cmd");
    }

    #[test]
    fn folders_typed_for_windows_hosts() {
        let home = "/C:/Users/me";
        let folder = |typed: &str| host_folder(&windows_typed(typed), home);
        assert_eq!(folder(r"D:\work\app\"), "/D:/work/app");
        assert_eq!(folder(r"~\src"), "/C:/Users/me/src");
        assert_eq!(folder("src"), "/C:/Users/me/src");
        assert_eq!(folder(""), "/C:/Users/me");
        assert_eq!(folder("/C:/x"), "/C:/x");
    }

    #[test]
    fn the_remote_terminal_is_a_reattachable_tmux_session_in_the_root() {
        let ws = workspace("dev", "/home/deb/my project");
        let caps = robotou_remote::Capabilities {
            tmux: Some("tmux 3.5a".into()),
            ..Default::default()
        };
        let (command, args) =
            terminal_command(&ws, &caps, &robotou_remote::OpenSsh::default(), None);
        assert_eq!(command, "term.open_relaunch");
        assert_eq!(args[0], "dev (remote)");
        assert_eq!(args[1], "ssh");
        assert!(args.contains(&"-tt".to_string()) && args.contains(&"BatchMode=yes".to_string()));
        assert_eq!(
            args[args.len() - 3..],
            [
                "--",
                "deb@dev",
                &format!(
                    "tmux new-session -A -s {} -c '/home/deb/my project'",
                    host_tmux_name("dev", "/home/deb/my project", None)
                )
            ]
        );
    }

    #[test]
    fn with_the_host_server_the_remote_terminal_is_kept_by_it_unless_tmux_has_it() {
        let server = "/home/deb/.robotou/bin/robotou";
        let only_server = robotou_remote::Capabilities {
            server: Some(server.into()),
            ..Default::default()
        };
        let line = host_attach_line(&only_server, "robotou-dev-p-1", "/srv").unwrap();
        assert_eq!(
            line,
            "sh -c 'exec /home/deb/.robotou/bin/robotou server attach robotou-dev-p-1 --cwd /srv'"
        );
        let both = robotou_remote::Capabilities {
            tmux: Some("tmux 3.5a".into()),
            ..only_server
        };
        let line = host_attach_line(&both, "robotou-dev-p-1", "/srv").unwrap();
        assert!(
            line.starts_with(
                "sh -c 'if tmux has-session -t =robotou-dev-p-1 2>/dev/null; then exec tmux \
                 new-session -A -s robotou-dev-p-1 -c /srv; fi; exec /home/deb/.robotou/bin/\
                 robotou server attach"
            ),
            "{line}"
        );
        let ws = workspace("dev", "/srv");
        let (command, _) = terminal_command(&ws, &both, &robotou_remote::OpenSsh::default(), None);
        assert_eq!(command, "term.open_relaunch", "the same command reattaches");
        let none = robotou_remote::Capabilities::default();
        assert_eq!(host_attach_line(&none, "x", "/"), None);
    }

    /// The line a host with the server runs, run by a local `sh` as the host's would, reaches
    /// the server with its words intact (here a stand-in that prints what it was asked).
    #[cfg(unix)]
    #[test]
    fn the_host_attach_line_runs_under_a_posix_shell() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("robotou");
        std::fs::write(&fake, "#!/bin/sh\nfor a; do echo \"[$a]\"; done\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let caps = robotou_remote::Capabilities {
            server: Some(fake.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let line = host_attach_line(&caps, "s 1", "/a b'c").unwrap();
        let out = std::process::Command::new("sh")
            .args(["-c", &line])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "[server]\n[attach]\n[s 1]\n[--cwd]\n[/a b'c]\n"
        );
    }

    #[test]
    fn without_tmux_the_remote_terminal_is_a_login_shell_that_is_not_relaunched() {
        let ws = workspace("deb@dev", "/srv/app");
        let caps = robotou_remote::Capabilities::default();
        let (command, args) =
            terminal_command(&ws, &caps, &robotou_remote::OpenSsh::default(), None);
        assert_eq!(
            command, "term.open_command",
            "a new shell would not be the same session"
        );
        assert_eq!(args[0], "deb@dev (remote)");
        assert_eq!(
            args.last().unwrap(),
            "cd /srv/app && exec \"${SHELL:-sh}\" -l"
        );
    }

    #[test]
    #[cfg(unix)]
    fn the_cache_is_private_to_the_user_even_when_it_was_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("robotou-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        private_dir(&dir).unwrap();
        let mode = |d: &Path| std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700, "an existing open one is tightened");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cache_directories_stay_inside_the_base() {
        let base = Path::new("/data/remote");
        assert_eq!(
            cache_dir(base, "dev", "/home/deb/project"),
            base.join("dev").join("home").join("deb").join("project")
        );
        assert_eq!(
            cache_dir(base, "deb@dev", "/"),
            base.join("deb_dev").join("_root")
        );
        assert_eq!(
            cache_dir(base, "..", "/a/../b/./c"),
            base.join("_..").join("a").join("b").join("c")
        );
        assert_eq!(
            cache_dir(base, "x", "/we:ird\\name"),
            base.join("x").join("we_ird_name")
        );
    }
}
