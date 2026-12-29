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
use std::sync::{mpsc, Arc};
use std::time::Instant;

use robotou_core::t;
use robotou_core::Pane;
use robotou_remote::{Connection, ConnectionState, HostProfile, RemoteFiles, Transport};
use serde_json::Value;

use crate::app::App;
use crate::modes::{HostChoice, HostPickerState, Mode};
use crate::remote_file_ops::RemoteFileOps;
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

/// A workspace to open once the connection is up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingOpen {
    /// The SSH destination this request is bound to.
    pub(crate) destination: String,
    /// Names the cache directory: a profile id, or the destination.
    key: String,
    /// The root on the host; the home directory when `None`.
    root: Option<String>,
    /// Host terminals restored with a resumed session, consumed only by this opening.
    terminals: Vec<String>,
}

#[cfg(target_os = "linux")]
impl PendingOpen {
    fn route(&self) -> robotou_remote::route::Workspace {
        let typed = self.root.as_deref().unwrap_or_default();
        let path = host_folder(typed, "~");
        let mut scope = robotou_remote::route::Workspace::new(&self.destination, &self.key, &path);
        if typed.as_bytes().get(1) == Some(&b':') {
            scope.add_path(&self.key, &host_folder(&windows_typed(typed), "~"));
        }
        scope
    }
}

#[cfg(target_os = "linux")]
fn add_home_alias(scope: &mut robotou_remote::route::Workspace, key: &str, root: &str, home: &str) {
    let home = home.trim_end_matches('/');
    if let Some(rest) = root
        .strip_prefix(home)
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        scope.add_path(key, &format!("~{rest}"));
    }
}

/// A root listing in progress. The current workspace is left alone until it succeeds.
struct OpeningWorkspace {
    request: u64,
    pending: PendingOpen,
    destination: String,
    server: Option<String>,
    root: String,
    windows: bool,
    connection_generation: u64,
    files: Arc<dyn RemoteFiles>,
    listed: mpsc::Receiver<Result<(), String>>,
}

struct HostSessionChange {
    name: String,
    lock: Option<crate::workspaces::SessionLock>,
    key: String,
    root: String,
    park_current: bool,
}

struct LocalSessionReturn {
    name: String,
    lock: Option<crate::workspaces::SessionLock>,
    parked: bool,
    named: bool,
    preserve_place: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteCloseIntent {
    FocusLocal,
    ReplaceHost,
    Disconnect,
}

/// How long quitting waits for work on the host to stop.
pub(crate) const QUIT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The remote workspace that is open.
pub struct RemoteWorkspace {
    #[cfg(target_os = "linux")]
    route: robotou_remote::route::Workspace,
    pub destination: String,
    /// The server executable this workspace was opened through.
    server: Option<String>,
    /// The shared server connection last handled by the app.
    pub(crate) generation: u64,
    /// Retry unsent copies once saves using the ended connection have all reported.
    retry_unsent: bool,
    /// The profile id, or the destination: names the cache and the session.
    pub key: String,
    /// The terminal sub-tabs opened on the host, the first by `remote terminal`.
    pub terminals: Vec<String>,
    /// The root on the host (SFTP form: `/C:/proj` on Windows).
    pub root: String,
    /// A Windows host: terminals and files only (see `robotou_remote::windows`).
    pub windows: bool,
    /// The gate for every operation that copies or changes a host file.
    pub(crate) file_ops: RemoteFileOps,
    /// The local files and git panes, put aside while the remote ones are shown.
    local_panes: Vec<(robotou_core::PaneId, Box<dyn Pane>)>,
    /// The local copies of the workspace's files and where each stands with the host.
    pub copies: Copies,
    pub(crate) layout_history: Vec<robotou_server::workspace_layout::Revision>,
    pub(crate) auto_layout: Option<crate::remote_layout::Auto>,
    pub(crate) layout_job: Option<crate::remote_layout::Job>,
}

impl RemoteWorkspace {
    pub(crate) fn host_link(&self) -> Option<Arc<robotou_remote::HostLink>> {
        self.file_ops.host_link()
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
    /// How the ports popup asks the host for its listening ports; a fake in tests.
    pub list_ports: crate::ports::ListPorts,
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
    /// Calls of the agent and plugins that wait for an earlier one about the same file.
    pub(crate) waiting_calls: std::collections::VecDeque<(
        robotou_core::workspace_fs::RelPath,
        crate::remote_file_ops::CheckedTool,
    )>,
    pub(crate) pending_open: Option<PendingOpen>,
    /// The root listing that must finish before the workspace changes.
    opening: Option<OpeningWorkspace>,
    /// Invalidates results from an older opening.
    open_request: u64,
    /// Port forwards of the current connection.
    pub forwards: Vec<robotou_remote::forward::Forward>,
    /// Listening ports from the last ports popup listing.
    pub known_ports: Vec<crate::ports::Listening>,
    /// The `ssh` a workspace's files, terminals, language servers and forwards run (the
    /// connection's checks and git go through `transport`); a stand-in or a test's own config in
    /// tests.
    pub ssh: robotou_remote::OpenSsh,
    /// The hosts' passwords and the trusted new keys, which both of these ask for; none in tests that do not set it.
    pub askpass: Option<Arc<robotou_remote::Askpass>>,
    /// `remote server install` / `remove`.
    pub deploy: crate::remote_server::ServerDeploy,
    /// The status text drawn last, so a redraw happens only when it changes.
    shown: Option<String>,
    #[cfg(test)]
    pub(crate) fail_session_marker: bool,
}

impl RemoteState {
    /// No profiles, the user's SSH config, and the system `ssh`.
    pub fn new() -> RemoteState {
        let askpass = crate::ssh_password::shared();
        let ssh = robotou_remote::OpenSsh::new(robotou_remote::SshOptions {
            askpass: askpass.clone(),
            ..robotou_remote::SshOptions::default()
        })
        .for_workspaces();
        RemoteState {
            hosts: Vec::new(),
            ssh_aliases: robotou_remote::hosts::user_ssh_config_hosts,
            transport: Arc::new(ssh.clone()),
            open_files: if cfg!(test) {
                // A test never reaches a real host or the real data directory by accident.
                |_, _| Err("this test did not set RemoteState::open_files".into())
            } else {
                open_on_server
            },
            list_ports: if cfg!(test) {
                |_| {
                    Err(std::io::Error::other(
                        "this test did not set RemoteState::list_ports",
                    ))
                }
            } else {
                crate::ports::list_ports_on_server
            },
            linker: if cfg!(test) {
                // Tests' hosts have no server: a link that is never dialled unless a test
                // uses it; their files come from `open_files`.
                Some(Arc::new(|_, _, _| {
                    Ok(Some(Arc::new(robotou_remote::HostLink::new(|| {
                        Err(std::io::Error::other("no server in this test"))
                    }))))
                }))
            } else {
                None
            },
            reopen_terminals: Vec::new(),
            open_dir_lister: if cfg!(test) {
                |_, _| Box::new(|_| Err("this test did not set open_dir_lister".into()))
            } else {
                crate::remote_dirs::open_on_server
            },
            cache_base: cfg!(test).then(|| {
                std::env::temp_dir().join(format!("robotou-test-cache-{}", std::process::id()))
            }),
            connection: None,
            workspace: None,
            waiting_calls: Default::default(),
            pending_open: None,
            opening: None,
            open_request: 0,
            forwards: Vec::new(),
            known_ports: Vec::new(),
            ssh,
            askpass,
            deploy: crate::remote_server::ServerDeploy::default(),
            shown: None,
            #[cfg(test)]
            fail_session_marker: false,
        }
    }

    #[cfg(target_os = "linux")]
    fn set_route(&mut self, scope: Option<robotou_remote::route::Workspace>) {
        self.ssh.workspace_route = scope.clone();
        if let Some(mut ssh) = self.transport.open_ssh().cloned() {
            ssh.workspace_route = scope;
            self.transport = Arc::new(ssh);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn workspace_route(&self) -> Option<robotou_remote::route::Workspace> {
        self.workspace
            .as_ref()
            .map(|ws| ws.route.clone())
            .or_else(|| self.pending_open.as_ref().map(PendingOpen::route))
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

    pub(crate) fn connected_host(&self) -> Option<(&str, &robotou_remote::Capabilities)> {
        let conn = self.connection.as_ref()?;
        let ConnectionState::Connected(caps) = conn.state() else {
            return None;
        };
        Some((conn.destination(), caps))
    }

    pub(crate) fn connection_details(&self, now: Instant) -> Option<Vec<String>> {
        use robotou_remote::probe::SshRoute;
        let mut lines = vec![self.status(now)?];
        if let Some((_, caps)) = self.connected_host() {
            if let Some(name) = &caps.network.interface {
                lines.push(t!("Local interface · {name}", name));
            }
            let note = match caps.network.ssh_route {
                SshRoute::Configured => None,
                SshRoute::Measured => Some(t!("Used the faster SSH address")),
                SshRoute::Preferred => Some(t!("Used the remembered IPv6 address")),
                SshRoute::Learned => Some(t!("Saved IPv6 for the next connection")),
                SshRoute::Fallback => Some(t!("IPv6 failed. Used the original SSH destination.")),
                SshRoute::Cooling => Some(t!("Skipped a recently unreachable IPv6 address")),
            };
            lines.extend(note);
        }
        Some(lines)
    }

    /// The status-line text for the connection, e.g. `SSH dev: connected · Linux x86_64 · …`.
    pub fn status(&self, now: Instant) -> Option<String> {
        let conn = self.connection.as_ref()?;
        if conn.state() == &ConnectionState::Disconnected {
            return None;
        }
        let mut text = format!("SSH {}: {}", conn.destination(), conn.state().label());
        if let Some(wait) = conn.retry_in(now) {
            let retry = if conn.retrying_slowly() {
                t!(
                    "still trying; next try in {n}s; ssh connect {destination} tries now",
                    n = wait.as_secs() + 1,
                    destination = conn.destination()
                )
            } else {
                t!("retry in {n}s", n = wait.as_secs() + 1)
            };
            text.push_str(&format!(" · {retry}"));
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
        if let Some(opening) = &self.opening {
            text.push_str(&format!(
                " · {}",
                t!(
                    "opening {folder}…",
                    folder = format!("{}:{}", opening.destination, opening.root)
                )
            ));
        }
        Some(text)
    }

    /// The status-line text for the remote workspace's files, e.g. `1 not on host · saving 1
    /// file…`, or `None` when there is nothing to say. Short, and drawn first, so a narrow terminal
    /// never hides that a file is not on the host.
    pub fn files_status(&self) -> Option<String> {
        let ws = self.workspace.as_ref()?;
        let (fetching, uploading) = ws.file_ops.busy();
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

    /// Cancels every stage of an opening; workers may finish, but their answers are then dropped.
    pub(crate) fn cancel_opening(&mut self) {
        self.open_request = self.open_request.wrapping_add(1);
        self.pending_open = None;
        self.opening = None;
        self.deploy.open_after = None;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn listing_workspace(&self) -> bool {
        self.opening.is_some() || self.deploy.open_after.is_some()
    }

    pub(crate) fn opening_outstanding(&self) -> bool {
        self.pending_open.is_some() || self.opening.is_some() || self.deploy.open_after.is_some()
    }

    #[cfg(test)]
    pub(crate) fn opening_workspace(&self) -> bool {
        self.opening.is_some()
    }

    /// Lists an opening again when its connection was replaced. The old worker may never answer.
    fn retry_opening_on_successor(&mut self) -> bool {
        let retry = self.opening.as_ref().is_some_and(|opening| {
            self.connection.as_ref().is_some_and(|connection| {
                connection.destination() == opening.destination
                    && matches!(connection.state(), ConnectionState::Connected(_))
                    && connection.generation() != opening.connection_generation
            })
        });
        if !retry {
            return false;
        }
        let mut opening = self.opening.take().expect("opening workspace");
        opening.pending.root = Some(opening.root);
        self.pending_open = Some(opening.pending);
        true
    }

    /// Gives a same-host reconnection to the link all of the workspace already shares.
    fn share_workspace_link(&mut self) {
        let Some(workspace) = self.workspace.as_ref() else {
            return;
        };
        // Another folder on this host may use a different route. Never
        // adopt its socket, including when its directory listing failed.
        #[cfg(target_os = "linux")]
        if self
            .ssh
            .workspace_route
            .as_ref()
            .is_some_and(|s| !s.same_folder(&workspace.route))
        {
            return;
        }
        let Some(link) = workspace.host_link() else {
            return;
        };
        let destination = workspace.destination.clone();
        let server = workspace.server.clone();
        let Some(conn) = self.connection.as_mut() else {
            return;
        };
        let same_server = match conn.state() {
            ConnectionState::Connected(caps) => {
                conn.destination() == destination.as_str()
                    && server.is_some()
                    && caps.server.as_deref() == server.as_deref()
            }
            _ => false,
        };
        if same_server {
            conn.use_shared_link(link);
        }
    }

    /// Whether the workspace's server connection has a successor the app has not handled yet.
    fn workspace_generation_changed(&mut self) -> bool {
        let connection_generation = self.connection.as_ref().and_then(|connection| {
            matches!(connection.state(), ConnectionState::Connected(_))
                .then(|| connection.generation())
        });
        let Some(workspace) = self.workspace.as_mut() else {
            return false;
        };
        let generation = match workspace.host_link() {
            Some(link) => link.generation(),
            None => match connection_generation {
                Some(generation) => generation,
                None => return false,
            },
        };
        if generation == workspace.generation {
            return false;
        }
        workspace.generation = generation;
        true
    }
}

impl Default for RemoteState {
    fn default() -> RemoteState {
        RemoteState::new()
    }
}

/// The session on the host of a workspace's terminal: `robotou-<key>-<folder>-<hash>`, or
/// with the extra part of its name (`…-<hash>-<extra>`). The folder and a hash of the whole root
/// are in it, so two workspaces on one host (in one robotou or two) never share a shell.
pub(crate) fn host_session_name(key: &str, root: &str, extra: Option<&str>) -> String {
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
    // As tmux, which kept these before, stored it, so that names stay the same.
    name.replace(['.', ':'], "_")
}

/// Whether `name` is one of the workspace's terminals on the host (`key`, `root`): the first or
/// another one (see [`host_session_name`]). Its extra part, `""` for the first.
pub(crate) fn host_session_extra<'a>(key: &str, root: &str, name: &'a str) -> Option<&'a str> {
    let base = host_session_name(key, root, None);
    let rest = name.strip_prefix(&base)?;
    match rest {
        "" => Some(""),
        _ => rest.strip_prefix('-'),
    }
}

/// Whether `name` is a terminal of `key`'s host under the names robotou gave before each folder
/// had its own (`robotou-<key>`, `robotou-<key>-<extra>`): one for no folder, which nothing
/// reattaches now. Another folder's session (`…-<folder>-<8 hex>`) is not one.
pub(crate) fn old_host_session_name(key: &str, name: &str) -> bool {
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

/// A remote terminal shown through the host's robotou server, on the connection the files use
/// (M8-5): `[name, robotou:host, <session>, <folder>, <workspace identity>]`. `extra` names any but the first
/// terminal (`2`, `3`, or a name of the user's): its sub-tab and its own session.
fn host_terminal(ws: &RemoteWorkspace, extra: Option<&str>) -> Vec<String> {
    let session = host_session_name(&ws.key, &ws.root, extra);
    let dir = if ws.windows {
        robotou_remote::windows::native_path(&ws.root)
    } else {
        ws.root.clone()
    };
    let name = match extra {
        None => format!("{} (remote)", ws.key),
        Some(extra) => format!("{} (remote) {extra}", ws.key),
    };
    vec![
        name,
        robotou_term::session::HOST_PROGRAM.to_string(),
        session,
        dir,
        ws.key.clone(),
    ]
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

fn server_lsp_installer(
    link: Arc<robotou_remote::HostLink>,
    root: &str,
) -> Option<robotou_lsp::RemoteInstaller> {
    let info = link
        .try_with(|client| Ok(client.welcome().info.clone()))
        .ok()
        .flatten()?;
    Some(robotou_lsp::RemoteInstaller {
        platform: robotou_lsp::install::Platform::new(info.os, info.arch),
        install: {
            let link = Arc::clone(&link);
            Arc::new(move |language, cancel| {
                robotou_remote::lsp_install::install_on_host(&link, language, cancel)
            })
        },
        resolve: {
            let link = Arc::clone(&link);
            let root = root.to_string();
            Arc::new(move |language, command, private| {
                if private && language == "jx" {
                    return Ok(info.tools.get("robotou-jx-lsp").cloned());
                }
                robotou_remote::lsp_install::resolve_on_host(
                    &link, &root, language, command, private,
                )
            })
        },
        uninstall: Arc::new(move |language| {
            robotou_remote::lsp_install::uninstall_on_host(&link, language)
        }),
    })
}

/// Language servers on this machine, through its robotou server.
pub(crate) fn local_lsp_spawner(
    link: Option<Arc<robotou_remote::HostLink>>,
) -> robotou_lsp::Spawner {
    Box::new(move |id, argv, cwd, events| {
        // The built-in transport must also work before the local daemon connects
        // and after an update has replaced the running executable on disk.
        if matches!(argv, [exe, cmd, stdio, ..] if cmd == "jx-lsp" && stdio == "--stdio"
            && std::env::current_exe().is_ok_and(|path| path == Path::new(exe)))
        {
            let buffer_only = argv.last().is_some_and(|flag| flag == "--buffer-only");
            let (requests, writer) = std::io::pipe()?;
            let (reader, replies) = std::io::pipe()?;
            std::thread::Builder::new()
                .name("jx-lsp".into())
                .stack_size(8 << 20)
                .spawn(move || {
                    let _ = jx_lsp::serve(std::io::BufReader::new(requests), replies, buffer_only);
                })?;
            return Ok(robotou_lsp::Client::from_io(
                id,
                Box::new(reader),
                Box::new(writer),
                events,
            ));
        }
        let link = link
            .as_ref()
            .ok_or_else(|| std::io::Error::other(t!("no connection to the robotou server")))?;
        let started = robotou_remote::server_process::start_here(link, argv, cwd)?;
        Ok(robotou_lsp::Client::over(
            id, started, &argv[0], events, None,
        ))
    })
}

/// Language servers for a workspace without a server link: each start fails with the reason.
fn no_lsp_spawner() -> robotou_lsp::Spawner {
    Box::new(|_, _, _, _| {
        Err(std::io::Error::other(t!(
            "no connection to the host's robotou server"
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
/// `home`; `.` parts and a trailing `/` are dropped, so one folder is remembered once.
pub(crate) fn host_folder(typed: &str, home: &str) -> String {
    let typed = typed.trim().trim_matches('"');
    let home = home.trim_end_matches('/');
    let full = match typed {
        "" | "~" => home.to_string(),
        _ if typed.starts_with('/') => typed.to_string(),
        _ => format!("{home}/{}", typed.strip_prefix("~/").unwrap_or(typed)),
    };
    let parts: Vec<&str> = full.split('/').filter(|part| *part != ".").collect();
    match parts.join("/").trim_end_matches('/') {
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

#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
struct CachedWorkspace {
    destination: String,
    key: String,
    root: String,
    /// This root was opened by its real name, not made from a cache folder name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    root_known: bool,
}

pub(crate) fn roots_overlap(left: &str, right: &str) -> bool {
    let left: Vec<&str> = left.split('/').filter(|part| !part.is_empty()).collect();
    let right: Vec<&str> = right.split('/').filter(|part| !part.is_empty()).collect();
    left.starts_with(&right) || right.starts_with(&left)
}

fn cache_paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn root_from_cache(host_cache: &Path, cache: &Path) -> Option<String> {
    let identity = cache.strip_prefix(host_cache).ok()?;
    if identity == Path::new("_root") {
        return Some("/".into());
    }
    let parts: Vec<_> = identity.iter().map(|part| part.to_string_lossy()).collect();
    Some(format!("/{}", parts.join("/")))
}

fn overlap_error(first_key: &str, first_root: &str, key: &str, root: &str) -> String {
    t!(
        "{first} and {second} overlap and have files not on the host; send or revert them first",
        first = format!("{first_key}:{first_root}"),
        second = format!("{key}:{root}")
    )
}

fn journal_cache_roots(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs = vec![dir.to_path_buf()];
    let mut roots = Vec::new();
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let kind = entry.file_type().map_err(|error| error.to_string())?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if let Some(root) = kind
                .is_file()
                .then(|| entry.path())
                .and_then(|path| Copies::journal_cache_root(&path).filter(|root| root.is_dir()))
            {
                roots.push(root);
            }
        }
    }
    roots.sort();
    Ok(roots)
}

fn cached_workspaces(base: &Path) -> Result<Vec<CachedWorkspace>, String> {
    match std::fs::read_to_string(base.join(".robotou-workspaces.json")) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

fn check_and_remember_workspace(
    base: &Path,
    destination: &str,
    key: &str,
    root: &str,
    same_host_keys: &[String],
) -> Result<(), String> {
    let mut index = cached_workspaces(base)?;
    let wanted = CachedWorkspace {
        destination: destination.to_string(),
        key: key.to_string(),
        root: root.to_string(),
        root_known: true,
    };
    let wanted_cache = cache_dir(base, key, root);
    // The index is the only place a removed profile's cache key remains.
    let mut journal_keys = same_host_keys.to_vec();
    journal_keys.extend(
        index
            .iter()
            .filter(|other| other.destination == destination)
            .map(|other| other.key.clone()),
    );
    journal_keys.sort();
    journal_keys.dedup();
    // Only the other workspaces' changes count: the wanted one knows its own, and must open again
    // to send or revert them.
    // Older versions made journals but no index. Their cache names may not be reversible, so
    // compare the cache paths as well as the best root name available for old safe names.
    let in_index = |cache: &Path, this_host: bool| {
        index.iter().any(|other| {
            (other.destination == destination) == this_host
                && cache_dir(base, &other.key, &other.root) == cache
        })
    };
    for other_key in &journal_keys {
        let removed = !same_host_keys.contains(other_key);
        let host_cache = base.join(safe_name(other_key));
        for other_cache in journal_cache_roots(&host_cache)? {
            // A removed profile's name may have been given to another host since.
            let of_another_host =
                removed && in_index(&other_cache, false) && !in_index(&other_cache, true);
            if other_cache == wanted_cache || of_another_host {
                continue;
            }
            let Some(other_root) = root_from_cache(&host_cache, &other_cache) else {
                continue;
            };
            let host_overlap = roots_overlap(&other_root, root);
            let wanted_for_other = cache_dir(base, other_key, root);
            let cache_overlap = cache_paths_overlap(&other_cache, &wanted_for_other);
            if !host_overlap && !cache_overlap {
                continue;
            }
            let changed = Copies::changes_overlap(
                &other_cache,
                &other_root,
                root,
                cache_overlap.then_some(wanted_for_other.as_path()),
            )?;
            if changed {
                return Err(overlap_error(other_key, &other_root, key, root));
            }
        }
    }
    for other in &index {
        let other_cache = cache_dir(base, &other.key, &other.root);
        // Two keys can have one cache name.
        let same_workspace = other.root == root && other_cache == wanted_cache;
        if other.destination != destination || same_workspace {
            continue;
        }
        // An old index cannot say whether an equal cache name was the real root or a made-up one.
        // The journal itself lets that workspace open and acquire an exact index entry.
        if other_cache == wanted_cache && !other.root_known {
            continue;
        }
        let host_overlap = roots_overlap(&other.root, root);
        let cache_overlap = cache_paths_overlap(&other_cache, &wanted_cache);
        if !host_overlap && !cache_overlap {
            continue;
        }
        let changed = Copies::changes_overlap(
            &other_cache,
            &other.root,
            root,
            cache_overlap.then_some(wanted_cache.as_path()),
        )?;
        if changed {
            return Err(overlap_error(&other.key, &other.root, key, root));
        }
    }

    let mut owners = index.iter().filter(|other| {
        other.destination == destination && cache_dir(base, &other.key, &other.root) == wanted_cache
    });
    let changed = match (owners.next(), owners.next()) {
        (Some(owner), None) => owner != &wanted,
        _ => true,
    };
    if changed {
        index.retain(|other| {
            other.destination != destination
                || cache_dir(base, &other.key, &other.root) != wanted_cache
        });
        index.push(wanted);
        let data = serde_json::to_vec_pretty(&index).map_err(|error| error.to_string())?;
        crate::remote_files::write_atomically(&base.join(".robotou-workspaces.json"), &data)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl App {
    /// Opens the host picker: the configured hosts, and any `user@host` typed into it. With
    /// `open_workspace`, the chosen host's folder is asked for next and opens as the workspace
    /// once connected.
    pub(crate) fn open_host_picker(&mut self, open_workspace: bool) {
        let mut picker = HostPickerState::new(self.remote.choices());
        picker.open_workspace = open_workspace;
        self.overlay_scrollbar_content.changed();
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
    pub(crate) fn remote_open_at(&mut self, target: &str, root: Option<String>) -> bool {
        if self.replace_is_applying() {
            self.notify(t!("replacements are still being applied"));
            return false;
        }
        if let Err(message) = self.remote_workspace_ready_to_replace() {
            self.notify(message);
            return false;
        }
        self.remote.cancel_opening();
        let terminals = std::mem::take(&mut self.remote.reopen_terminals);
        let (destination, mut pending) = match self.remote.hosts.iter().find(|h| h.id == target) {
            Some(profile) => (
                profile.destination.clone(),
                PendingOpen {
                    destination: profile.destination.clone(),
                    key: profile.id.clone(),
                    root: Some(profile.root.clone()),
                    terminals,
                },
            ),
            None => (
                target.to_string(),
                PendingOpen {
                    destination: target.to_string(),
                    key: target.to_string(),
                    root: None,
                    terminals,
                },
            ),
        };
        if let Some(root) = root.filter(|r| !r.trim().is_empty()) {
            pending.root = Some(root);
        }
        let connected = self.remote.connection.as_ref().is_some_and(|c| {
            c.destination() == destination && matches!(c.state(), ConnectionState::Connected(_))
        });
        // Never reuse a live socket from another workspace on the same host.
        #[cfg(target_os = "linux")]
        let connected = connected
            && (self.remote.transport.open_ssh().is_none()
                || self
                    .remote
                    .ssh
                    .workspace_route
                    .as_ref()
                    .is_some_and(|s| s.same_folder(&pending.route())));
        if connected {
            if let Some(connection) = self.remote.connection.as_mut() {
                connection.set_auto_reconnect(true);
            }
        } else if !self.connect_for_folder(&destination, Some(&pending)) {
            return false;
        }
        self.remote.pending_open = Some(pending);
        self.open_pending_workspace();
        true
    }

    fn new_connection(&self, destination: &str) -> Connection {
        let conn = Connection::new(destination, Arc::clone(&self.remote.transport));
        // The real `ssh` probes and links in one login; a fake transport, or a test's own linker,
        // keeps the two steps.
        match (self.remote.linker.clone(), self.remote.transport.open_ssh()) {
            (Some(linker), _) => conn.with_linker(linker),
            (None, Some(ssh)) => conn.with_ssh(ssh.clone()),
            (None, None) => conn.with_linker(robotou_remote::connection::ssh_linker(
                self.remote.ssh.clone(),
            )),
        }
    }

    /// Connects to `destination`, replacing (and cancelling) any earlier connection. A remote
    /// workspace on another host is closed. Returns false when that workspace refused to close.
    pub(crate) fn ssh_connect(&mut self, destination: &str) -> bool {
        self.connect_for_folder(destination, None)
    }

    fn connect_for_folder(&mut self, destination: &str, _pending: Option<&PendingOpen>) -> bool {
        self.remote.cancel_opening();
        let workspace_stays = self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.destination == destination);
        if self.remote.workspace.is_some() && !workspace_stays {
            self.remote_close_inner(RemoteCloseIntent::ReplaceHost);
            if self.remote.workspace.is_some() {
                return false;
            }
        }
        if !workspace_stays {
            self.stop_forwards();
        }
        #[cfg(target_os = "linux")]
        {
            let scope = _pending.map(PendingOpen::route).or_else(|| {
                workspace_stays
                    .then(|| self.remote.workspace_route())
                    .flatten()
            });
            self.remote.set_route(scope);
        }
        #[cfg(target_os = "linux")]
        {
            self.route_monitor = Default::default();
        }
        let mut conn = self.new_connection(destination);
        conn.connect();
        // The status line shows the connection from now on, so no separate message.
        self.remote.connection = Some(conn);
        true
    }

    /// Disconnects, cancelling an attempt or retry in progress, and closes the remote workspace.
    pub(crate) fn ssh_disconnect(&mut self) {
        self.remote.cancel_opening();
        let focus_after = match self.live_local_session() {
            Ok(local) => local,
            Err(error) => {
                self.notify(t!(
                    "cannot close the remote workspace because the local session could not be prepared: {err}",
                    err = error
                ));
                return;
            }
        };
        if self.remote.workspace.is_some() {
            self.remote_close_inner(RemoteCloseIntent::Disconnect);
            if self.remote.workspace.is_some() {
                return;
            }
        }
        self.stop_forwards();
        match self.remote.connection.take() {
            Some(mut conn) => {
                conn.disconnect();
                if let Some(askpass) = &self.remote.askpass {
                    askpass.forget(conn.destination());
                }
                self.alert(t!(
                    "SSH {destination}: disconnected",
                    destination = conn.destination()
                ));
            }
            None => self.notify(t!("SSH: not connected")),
        }
        if let Some(local) = focus_after {
            self.desk.focus_named(&local);
        }
    }

    /// Opens the pending workspace if its connection is up.
    fn open_pending_workspace(&mut self) {
        // An older server on the host is updated first (see `server_check_holds_open`).
        if self.server_check_holds_open() {
            return;
        }
        let Some(destination) = self
            .remote
            .pending_open
            .as_ref()
            .map(|pending| pending.destination.as_str())
        else {
            return;
        };
        let Some(conn) = self
            .remote
            .connection
            .as_ref()
            .filter(|connection| connection.destination() == destination)
        else {
            return;
        };
        let caps = match conn.state() {
            ConnectionState::Connected(caps) => caps,
            // The workspace needs the host's server: say how to get it there.
            ConnectionState::NoServer(_) | ConnectionState::OldServer { .. } => {
                let why = conn.state().label();
                if let Some(pending) = self.remote.pending_open.take() {
                    self.notify(t!("remote workspace not opened: {why}", why));
                    self.offer_server(pending);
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
        let server = caps.server.clone();
        let typed = pending.root.as_deref().unwrap_or("");
        let windows = caps.is_windows();
        let root = if windows {
            host_folder(&windows_typed(typed), &caps.home)
        } else {
            host_folder(typed, &caps.home)
        };
        if root.split('/').any(|part| part == "..") {
            self.notify(t!("write the folder {root} without ..", root));
            return;
        }
        let files = match (self.remote.open_files)(link, &root) {
            Ok(files) => files,
            Err(err) => {
                self.notify(t!("remote workspace not opened: {err}", err));
                return;
            }
        };
        let (listed, result) = mpsc::channel();
        let listing = Arc::clone(&files);
        let shown_destination = destination.clone();
        let shown_root = root.clone();
        std::thread::spawn(move || {
            let answer = listing
                .list_dir_now(&robotou_core::workspace_fs::RelPath::root())
                .map(drop)
                .map_err(|e| {
                    t!(
                        "cannot open {destination}:{root}: {e}",
                        destination = shown_destination,
                        root = shown_root,
                        e
                    )
                });
            let _ = listed.send(answer);
        });
        let folder = format!("{destination}:{root}");
        self.remote.opening = Some(OpeningWorkspace {
            request: self.remote.open_request,
            pending,
            destination,
            server,
            root,
            windows,
            connection_generation: conn.generation(),
            files,
            listed: result,
        });
        self.notify(t!("opening {folder}…", folder));
    }

    fn open_workspace(&mut self, opening: OpeningWorkspace) -> Result<(), String> {
        let OpeningWorkspace {
            pending,
            destination,
            server,
            root,
            windows,
            connection_generation,
            files,
            ..
        } = opening;
        let PendingOpen { key, terminals, .. } = pending;
        if self.replace_is_applying() {
            return Err(t!("replacements are still being applied"));
        }
        self.remote_workspace_ready_to_replace()?;
        let connection_matches = self.remote.connection.as_ref().is_some_and(|connection| {
            connection.destination() == destination
                && connection.generation() == connection_generation
                && matches!(connection.state(), ConnectionState::Connected(_))
        });
        if !connection_matches {
            return Err(t!("not connected to the host; ssh status says why"));
        }
        // Only the host knows where `..` leads (links), and its copies would be kept in the
        // cache of another folder.
        if root.split('/').any(|part| part == "..") {
            return Err(t!("write the folder {root} without ..", root));
        }
        let session_change = self
            .prepare_host_folder_session(&key, &root)
            .map_err(|error| error.to_string())?;
        let base = self
            .remote
            .cache_base()
            .ok_or_else(|| t!("no data directory for the remote cache"))?;
        private_dir(&base)
            .map_err(|e| t!("cannot create {base}: {e}", base = base.display(), e))?;
        let generation = files
            .host_link()
            .map_or(connection_generation, |link| link.generation());
        let cache_root = cache_dir(&base, &key, &root);
        let cache_owner = self.desk.claim_cache(&cache_root)?;
        let mut same_host_keys: Vec<String> = self
            .remote
            .hosts
            .iter()
            .filter(|host| host.destination == destination)
            .map(|host| host.id.clone())
            .collect();
        same_host_keys.push(key.to_string());
        same_host_keys.sort();
        same_host_keys.dedup();
        check_and_remember_workspace(&base, &destination, &key, &root, &same_host_keys)?;
        std::fs::create_dir_all(&cache_root).map_err(|e| {
            t!(
                "cannot create {cache_root}: {e}",
                cache_root = cache_root.display(),
                e
            )
        })?;
        let (mut copies, problem) = Copies::load(&cache_root);
        let takeover =
            self.prepare_open_copies_takeover(&mut copies)
                .map_err(|why| match &problem {
                    Some(problem) => format!("{why}; {problem}"),
                    None => why,
                })?;
        if let Some(change) = session_change {
            self.commit_host_folder_session(change)
                .map_err(|error| error.to_string())?;
        }
        #[cfg(target_os = "linux")]
        let route = {
            let mut scope = robotou_remote::route::Workspace::new(&destination, &key, &root);
            if let Some((_, caps)) = self.remote.connected_host() {
                add_home_alias(&mut scope, &key, &root, &caps.home);
            }
            self.remote.set_route(Some(scope.clone()));
            scope
        };
        let renamed = self.commit_open_copies_takeover(takeover);
        let previous = match self.remote.workspace.take() {
            Some(mut ws) => {
                self.close_remote_terminals(&ws.terminals);
                self.stop_host_debugging();
                self.stop_forwards();
                std::mem::take(&mut ws.local_panes)
            }
            None => [self.docks.files, self.docks.git]
                .into_iter()
                .filter_map(|id| self.panes.remove(&id).map(|pane| (id, pane)))
                .collect(),
        };
        let file_ops = RemoteFileOps::new(files, cache_root.clone());
        let tree =
            robotou_files::FilesPane::with_remote_backend(&cache_root, file_ops.read_files());
        // Git through the host's server, on the files' connection.
        let git = match file_ops.host_link() {
            Some(link) => {
                let git_host = Arc::new(robotou_remote::git::HostGit::through_server(
                    link,
                    &cache_root,
                    &root,
                ));
                // The editor's change marks for the workspace's files, from git on the host.
                robotou_git::register_marks_host(cache_root.clone(), git_host.clone());
                robotou_git::GitPane::with_host(&cache_root, git_host)
            }
            None => {
                robotou_git::GitPane::unavailable(t!("no connection to the host's robotou server"))
            }
        };
        self.panes.insert(self.docks.files, Box::new(tree));
        self.panes.insert(self.docks.git, Box::new(git));
        // Language servers for the workspace's files run on the host, through its server.
        let (spawner, installer) = match file_ops.host_link() {
            Some(link) => (
                server_lsp_spawner(Arc::clone(&link), &root, windows, &cache_root),
                server_lsp_installer(link, &root),
            ),
            None => (no_lsp_spawner(), None),
        };
        self.lsp
            .set_remote_with_installer(cache_root.clone(), spawner, installer);
        let kept = copies.not_on_host();
        crate::workspaces::remember(crate::workspaces::Place::Remote {
            target: key.to_string(),
            root: root.to_string(),
        });
        // Terminals on the host are shown through its server when the files go through it.
        self.bind_terminal_host(file_ops.host_link().map(|link| {
            let dialer: robotou_term::session::HostDialer =
                Arc::new(move || link.try_client().map(|(client, _)| client));
            dialer
        }));
        // New terminals are on the host from now on.
        self.run_on_terminal("term.remote_mode", &["on".into()]);
        self.tell_sql_panes(true);
        // The agent is told where its tools work, and in which shell its commands run.
        let os = if windows { "windows" } else { "unix" };
        let _ = self.run_agent_command(
            "agent.remote_mode",
            vec![format!("{destination}:{root}"), os.to_string()],
        );
        self.file_web.retire_workspace();
        self.workspace_changed();
        self.desk.cache = Some(cache_owner);
        self.remote.workspace = Some(RemoteWorkspace {
            #[cfg(target_os = "linux")]
            route,
            destination: destination.to_string(),
            server,
            generation,
            retry_unsent: false,
            key: key.to_string(),
            terminals: Vec::new(),
            root: root.to_string(),
            windows,
            file_ops,
            local_panes: previous,
            layout_history: Vec::new(),
            auto_layout: crate::remote_layout::Auto::new(),
            layout_job: None,
            copies,
        });
        self.session_reopen = None;
        if !crate::workspaces::is_folder_session(&self.session_name) {
            self.session_place = Some((key.to_string(), root.to_string()));
        }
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
        #[cfg(any(target_os = "linux", windows))]
        if self.desk.drafts.is_some() && crate::drafts::remote_enabled() {
            // An automatic host session can be brand new. Publish the committed
            // target and ID before any encrypted snapshot can refer to it.
            if let Err(err) = self.save_now() {
                self.alert(t!("save failed: {err}", err));
            }
        }
        self.name_breakpoints_as_copies();
        for path in renamed {
            self.fetch_remote_file(&path);
        }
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
        // A visible panel needs a default terminal only when there is nothing to restore.
        // The saved list can omit the first tab if it was explicitly closed.
        if terminals.is_empty() && crate::app::DockKind::Terminal.visible(self.ws.active_tab()) {
            if let Err(why) = self.open_remote_terminal_named(None, false) {
                self.notify(why);
            }
        }
        // Resumed: the terminals that were left running on the host come back.
        for extra in terminals {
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

    /// `remote terminal`: a terminal on the host in the workspace's root, kept by the host's
    /// robotou server as the workspace's own session (see [`host_session_name`]), made or shown
    /// again: what runs in it keeps running when the connection drops, and the terminal shows it
    /// again by itself once the host is back.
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
        self.process_pane_requests(self.docks.terminal, ctx.take_requests());
    }

    /// Opens a terminal on the host (see [`host_terminal`] for `extra`), or switches to it when
    /// it is open; with `focus`, shows and focuses the terminal panel.
    pub(crate) fn open_remote_terminal_named(
        &mut self,
        extra: Option<&str>,
        focus: bool,
    ) -> Result<String, String> {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return Err(t!("open a remote workspace first: remote open"));
        };
        if !matches!(
            self.remote.connection.as_ref().map(|c| c.state()),
            Some(ConnectionState::Connected(_))
        ) {
            return Err(t!("not connected to the host; ssh status says why"));
        }
        if ws.file_ops.host_link().is_none() {
            return Err(t!("no connection to the host's robotou server"));
        }
        let args = host_terminal(ws, extra);
        let name = args[0].clone();
        self.sync_terminal_size();
        self.run_on_terminal("term.open_relaunch", &args);
        if let Some(ws) = self.remote.workspace.as_mut() {
            if !ws.terminals.contains(&name) {
                ws.terminals.push(name.clone());
            }
        }
        if focus && self.focus != crate::app::Focus::Dock(crate::app::DockKind::Terminal) {
            self.toggle_dock(crate::app::DockKind::Terminal);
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

    pub(crate) fn terminal_pane_mut(&mut self) -> Option<&mut robotou_term::TerminalPane> {
        let pane = self.panes.get_mut(&self.docks.terminal)?;
        (pane.as_mut() as &mut dyn std::any::Any).downcast_mut()
    }

    fn bind_terminal_host(&mut self, dialer: Option<robotou_term::session::HostDialer>) {
        if let Some(terminal) = self.terminal_pane_mut() {
            terminal.bind_host(dialer);
        }
    }

    /// Closes a workspace's terminal sub-tabs on the host, and makes new terminals local again.
    /// The host's server keeps the sessions, so `remote terminal` reattaches to them later.
    fn close_remote_terminals(&mut self, terminals: &[String]) {
        for name in terminals {
            self.run_on_terminal("term.close_named", std::slice::from_ref(name));
        }
        self.run_on_terminal("term.remote_mode", &["off".into()]);
        self.bind_terminal_host(None);
    }

    /// `remote forward <rule>`: forwards a local port (on 127.0.0.1 only) to the connected host,
    /// e.g. `8080`, `8080:3000` or `15432:db:5432`. Refused when the port is taken here.
    pub(crate) fn remote_forward(&mut self, spec: &str) {
        let rule = match robotou_remote::forward::ForwardRule::parse(spec) {
            Ok(rule) => rule,
            Err(e) => return self.notify(e),
        };
        self.forward_rule(rule, None)
    }

    /// Starts the forward `rule`, on `listener` when its local port is held already.
    pub(crate) fn forward_rule(
        &mut self,
        rule: robotou_remote::forward::ForwardRule,
        listener: Option<std::net::TcpListener>,
    ) {
        let (destination, conn_link) = match self.remote.connection.as_ref() {
            Some(conn) if matches!(conn.state(), ConnectionState::Connected(_)) => {
                (conn.destination().to_string(), conn.link())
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
        // Through the host's server: the workspace's link, or the connection's own.
        let link = self
            .remote
            .workspace
            .as_ref()
            .filter(|ws| ws.destination == destination)
            .and_then(|ws| ws.file_ops.host_link())
            .or(conn_link);
        let started = match link {
            Some(link) => match listener {
                Some(listener) => robotou_remote::forward::Forward::on(listener, link, rule),
                None => robotou_remote::forward::Forward::through_server(link, rule),
            },
            None => Err(t!("no connection to the host's robotou server")),
        };
        match started {
            Ok(forward) => {
                self.remote.forwards.push(forward);
                // Off after a workspace was closed; the forward needs the connection again.
                if let Some(connection) = self.remote.connection.as_mut() {
                    connection.set_auto_reconnect(true);
                }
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
        let list: Vec<String> = self
            .remote
            .forwards
            .iter()
            .map(|f| match f.last_error() {
                Some(why) => format!(
                    "{} {} ({})",
                    f.rule.label(),
                    f.state().label(),
                    t!("last connection: {why}", why)
                ),
                None => format!("{} {}", f.rule.label(), f.state().label()),
            })
            .collect();
        self.notify(list.join(" · "));
    }

    fn stop_forwards(&mut self) {
        // Dropping a forward stops its listener.
        self.remote.forwards.clear();
        self.remote.known_ports.clear();
    }

    /// Something that needs the host failed as if the connection were gone: check it now, so the
    /// status line tells the truth and the connection is retried (with backoff) when it is.
    pub(crate) fn remote_check_connection(&mut self) {
        if let Some(conn) = self.remote.connection.as_mut() {
            if matches!(conn.state(), ConnectionState::Connected(_)) {
                conn.reconnect();
            }
        }
    }

    /// The remote workspace to open again at the next start, with its terminals.
    pub(crate) fn remote_reopen(&self) -> Option<robotou_core::session::RemoteReopen> {
        if let Some(ws) = self.remote.workspace.as_ref() {
            return Some(robotou_core::session::RemoteReopen {
                target: ws.key.clone(),
                root: ws.root.clone(),
                terminals: ws
                    .terminals
                    .iter()
                    .filter(|name| self.terminal_has(name))
                    .filter_map(|name| terminal_extra(&ws.key, name))
                    .collect(),
            });
        }
        self.session_reopen.clone()
    }

    /// `quit` in a remote workspace: its terminals on the host end too (best effort, through
    /// the host's server), and are not reopened at the next start.
    pub(crate) fn end_remote_terminals(&mut self, deadline: std::time::Instant) {
        let (mut names, link) = self.remote.workspace.as_mut().map_or_else(
            || (Vec::new(), None),
            |ws| {
                let names = ws
                    .terminals
                    .drain(..)
                    .filter_map(|name| terminal_extra(&ws.key, &name))
                    .map(|extra| {
                        host_session_name(
                            &ws.key,
                            &ws.root,
                            (!extra.is_empty()).then_some(extra.as_str()),
                        )
                    })
                    .collect();
                (names, ws.file_ops.host_link())
            },
        );
        let worker_names = if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
            names.extend(pane.host_terminal_sessions());
            pane.end_host_terminals(deadline)
        } else {
            Vec::new()
        };
        let worker_names: std::collections::HashSet<String> = worker_names.into_iter().collect();
        let names: std::collections::HashSet<String> = names
            .into_iter()
            .filter(|name| !worker_names.contains(name))
            .collect();

        // Hidden sessions are all asked before anything is waited for. Live tabs own their names
        // until their queued input has gone; every other name gets its own kill worker.
        let ended = link.filter(|_| !names.is_empty()).map(|link| {
            let count = names.len();
            let (done, ended) = std::sync::mpsc::channel::<()>();
            for name in names {
                let (link, done) = (link.clone(), done.clone());
                std::thread::spawn(move || {
                    if let Err(e) = link.try_with_once(|c| c.kill(&name)) {
                        tracing::warn!("ending {name} on the host: {e}");
                    }
                    let _ = done.send(());
                });
            }
            (ended, count)
        });

        if let Some(pane) = self.panes.get(&self.docks.terminal) {
            pane.wait_host_terminals(deadline);
        }
        if let Some((ended, count)) = ended {
            for _ in 0..count {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() || ended.recv_timeout(left).is_err() {
                    break;
                }
            }
        }
    }

    /// Tells the SQL panes whether a remote workspace is open: then a database their form names
    /// that is not a file here is opened from the host.
    pub(crate) fn tell_sql_panes(&mut self, remote: bool) {
        let arg = [
            if remote { "on" } else { "off" }.to_string(),
            self.local_root().to_string_lossy().into_owned(),
        ];
        for pane in self.panes.values_mut().filter(|p| {
            matches!(
                p.kind(),
                robotou_core::PaneKind::Sql | robotou_core::PaneKind::SqlPanel
            )
        }) {
            pane.run_command("sql.remote_mode", &arg, &mut robotou_core::Ctx::new());
        }
        self.tell_sql_deletes();
    }

    /// Tells the SQL panes which files and folders are being deleted on the host: they start no
    /// SQL on a database there, whose change could not be sent any more.
    pub(crate) fn tell_sql_deletes(&mut self) {
        let deletes: Vec<String> = self.remote.workspace.as_ref().map_or_else(Vec::new, |ws| {
            ws.file_ops
                .deletes()
                .flat_map(|path| ws.copies.local_names(path))
                .map(|path| path.to_string_lossy().into_owned())
                .collect()
        });
        for pane in self.panes.values_mut().filter(|p| {
            use robotou_core::PaneKind::{Sql, SqlPanel};
            matches!(p.kind(), Sql | SqlPanel)
        }) {
            pane.run_command(
                "sql.remote_deletes",
                &deletes,
                &mut robotou_core::Ctx::new(),
            );
        }
    }

    /// `remote close`: back to the local files tree. The connection stays.
    /// Opening a host folder other than the one this session reopens: the session is saved as
    /// it was, and the work goes on under the folder's own session, so `--session NAME` keeps
    /// opening what NAME was saved with.
    fn prepare_host_folder_session(
        &self,
        key: &str,
        root: &str,
    ) -> anyhow::Result<Option<HostSessionChange>> {
        if !crate::workspaces::is_folder_session(&self.session_name) {
            self.save_now()?;
            if self.persist && !self.desk.parked {
                crate::workspaces::set_last_session(&self.session_name)?;
            }
            return Ok(None);
        }
        if self
            .session_place
            .as_ref()
            .is_some_and(|(k, r)| k == key && r == root)
        {
            return Ok(None);
        }
        let requested = crate::workspaces::session_for_host_folder(key, root);
        let (name, lock) = if self.persist {
            let (name, lock) = crate::workspaces::SessionLock::acquire_bound(&requested)?;
            (name, Some(lock))
        } else {
            (requested, None)
        };
        self.save_now()?;
        Ok(Some(HostSessionChange {
            name,
            lock,
            key: key.to_string(),
            root: root.to_string(),
            park_current: self.session_place.is_none(),
        }))
    }

    fn commit_host_folder_session(&mut self, change: HostSessionChange) -> anyhow::Result<()> {
        #[cfg(test)]
        if self.remote.fail_session_marker {
            anyhow::bail!("injected last-session failure");
        }
        if self.persist && !self.desk.parked {
            crate::workspaces::set_last_session(&change.name)?;
        }
        if change.park_current {
            self.session_before_host = Some(self.session_name.clone());
            self.session_before_host_lock = self.session_lock.take();
        }
        self.session_name = change.name;
        self.session_lock = change.lock;
        self.session_place = Some((change.key, change.root));
        Ok(())
    }

    /// Prepares the local session before any part of the remote workspace is dismantled.
    fn prepare_local_session_return(&self) -> anyhow::Result<LocalSessionReturn> {
        let parked = self.session_before_host.is_some();
        let requested = self
            .session_before_host
            .clone()
            .map(crate::workspaces::FolderSession::ready)
            .map(Ok)
            .unwrap_or_else(|| self.local_folder_session(&self.local_root()))?;
        let (name, lock) = if !self.persist || parked {
            (requested.into_name(), None)
        } else {
            let (name, lock) = requested.acquire_bound()?;
            (name, Some(lock))
        };
        self.save_now()?;
        if self.persist && !self.desk.parked {
            crate::workspaces::set_last_session(&name)?;
        }
        Ok(LocalSessionReturn {
            name,
            lock,
            parked,
            named: false,
            preserve_place: false,
        })
    }

    fn commit_local_session_return(&mut self, prepared: LocalSessionReturn) {
        if !prepared.preserve_place {
            self.session_place = None;
        }
        if prepared.named {
            return;
        }
        self.session_name = prepared.name;
        self.session_lock = if prepared.parked {
            self.session_before_host_lock.take()
        } else {
            prepared.lock
        };
        self.session_before_host = None;
    }

    pub(crate) fn remote_close(&mut self) {
        self.remote_close_inner(RemoteCloseIntent::FocusLocal);
    }

    fn live_local_session(&self) -> anyhow::Result<Option<String>> {
        if !crate::workspaces::is_folder_session(&self.session_name)
            || (self.remote.workspace.is_none() && self.session_reopen.is_none())
            || self.session_before_host_lock.is_some()
        {
            return Ok(None);
        }
        let local = self
            .session_before_host
            .clone()
            .map(crate::workspaces::FolderSession::ready)
            .map(Ok)
            .unwrap_or_else(|| self.local_folder_session(&self.local_root()))?
            .into_name();
        Ok(self
            .desk
            .tabs
            .iter()
            .any(|tab| tab.id != self.desk.id && tab.name.eq_ignore_ascii_case(&local))
            .then_some(local))
    }

    fn remote_close_inner(&mut self, intent: RemoteCloseIntent) {
        if self.replace_is_applying() {
            self.notify(t!("replacements are still being applied"));
            return;
        }
        if let Err(message) = self.remote_workspace_ready_to_replace() {
            self.notify(message);
            return;
        }
        let named = !crate::workspaces::is_folder_session(&self.session_name);
        let live_local = match self.live_local_session() {
            Ok(local) => local,
            Err(error) => {
                self.notify(t!(
                    "cannot close the remote workspace because the local session could not be prepared: {err}",
                    err = error
                ));
                return;
            }
        };
        if intent == RemoteCloseIntent::FocusLocal
            && live_local
                .as_deref()
                .is_some_and(|local| self.desk.focus_named(local))
        {
            // The local lock was transferred into its own live desk slot. `remote.close` means
            // returning to that workspace, not dismantling the host or cloning the local slot.
            return;
        }
        let preserve_ssh_slot = live_local.is_some();
        let explicit = intent == RemoteCloseIntent::FocusLocal;
        if self.remote.workspace.is_none() {
            if explicit && self.session_reopen.is_some() {
                if crate::workspaces::is_folder_session(&self.session_name) {
                    let prepared = match self.prepare_local_session_return() {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            self.notify(t!(
                                "cannot close the remote workspace because the local session could not be prepared: {err}",
                                err = error
                            ));
                            return;
                        }
                    };
                    self.remote.cancel_opening();
                    self.commit_local_session_return(prepared);
                    self.session_reopen = None;
                    self.notify(t!("no remote workspace is open"));
                    return;
                }
                let reopen = self.session_reopen.take();
                let place = self.session_place.take();
                if let Err(error) = self.save_now() {
                    self.session_reopen = reopen;
                    self.session_place = place;
                    self.notify(error.to_string());
                    return;
                }
                self.remote.cancel_opening();
                self.notify(t!("no remote workspace is open"));
                return;
            }
            self.remote.cancel_opening();
            self.notify(t!("no remote workspace is open"));
            return;
        }
        let reopen_after_close = ((named && !explicit) || preserve_ssh_slot)
            .then(|| self.remote_reopen())
            .flatten();
        let prepared = match if named || preserve_ssh_slot {
            self.save_now().and_then(|()| {
                if self.persist && !self.desk.parked {
                    crate::workspaces::set_last_session(&self.session_name)?;
                }
                Ok(LocalSessionReturn {
                    name: self.session_name.clone(),
                    lock: None,
                    parked: false,
                    named: true,
                    preserve_place: preserve_ssh_slot,
                })
            })
        } else {
            self.prepare_local_session_return()
        } {
            Ok(prepared) => prepared,
            Err(error) => {
                self.notify(t!(
                    "cannot close the remote workspace because the local session could not be prepared: {err}",
                    err = error
                ));
                return;
            }
        };
        if let Some(reopen) = reopen_after_close {
            self.session_reopen = Some(reopen);
        }
        self.remote.cancel_opening();
        match self.remote.workspace.take() {
            Some(mut ws) => {
                self.desk.cache = None;
                self.file_web.retire_workspace();
                self.workspace_changed();
                self.tell_sql_panes(false);
                let _ = self.run_agent_command("agent.remote_mode", Vec::new());
                self.close_remote_terminals(&ws.terminals);
                self.lsp.clear_remote();
                self.stop_host_debugging();
                self.stop_forwards();
                for (id, pane) in std::mem::take(&mut ws.local_panes) {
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
                if let Some(connection) = self.remote.connection.as_mut() {
                    connection.set_auto_reconnect(false);
                }
                self.notify(message);
                self.commit_local_session_return(prepared);
                if named && explicit {
                    self.session_reopen = None;
                }
            }
            None => unreachable!("remote workspace was checked above"),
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

    /// Takes a completed root listing and, if it still belongs to the current request and
    /// connection, switches workspaces now.
    fn poll_opening_workspace(&mut self) -> bool {
        let answer = match self.remote.opening.as_ref() {
            Some(opening) => match opening.listed.try_recv() {
                Ok(answer) => Some(answer),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(t!("the folder listing stopped")))
                }
            },
            None => None,
        };
        let Some(answer) = answer else {
            return false;
        };
        let Some(mut opening) = self.remote.opening.take() else {
            return false;
        };
        if opening.request != self.remote.open_request {
            return true;
        }
        let current_generation = self.remote.connection.as_ref().and_then(|connection| {
            (connection.destination() == opening.destination
                && matches!(connection.state(), ConnectionState::Connected(_)))
            .then(|| connection.generation())
        });
        let Some(current_generation) = current_generation else {
            opening.pending.root = Some(opening.root);
            self.remote.pending_open = Some(opening.pending);
            return true;
        };
        if current_generation != opening.connection_generation {
            // The answer may belong to the stream that ended. List once on its successor.
            opening.pending.root = Some(opening.root);
            self.remote.pending_open = Some(opening.pending);
            return true;
        }
        match answer {
            Err(err) => self.alert(t!("remote workspace not opened: {err}", err)),
            Ok(()) => {
                if let Err(err) = self.open_workspace(opening) {
                    self.notify(t!("remote workspace not opened: {err}", err));
                }
            }
        }
        true
    }

    /// Applies connection results and finished fetches, and reports whether the screen must be
    /// redrawn.
    pub(crate) fn poll_remote(&mut self) -> bool {
        let mut dirty = false;
        if let Some(conn) = self.remote.connection.as_mut() {
            conn.poll();
        }
        self.remote.share_workspace_link();
        dirty |= self.remote.retry_opening_on_successor();
        if self.remote.workspace_generation_changed() {
            dirty = true;
            let queued = self
                .remote
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.file_ops.queued_operation());
            if let Some((queue, operation_id)) = queued {
                self.broadcast(
                    &robotou_core::PaneEvent::WorkspaceFileOperationInterrupted {
                        queue,
                        operation_id,
                    },
                );
            }
            if let Some(workspace) = self.remote.workspace.as_mut() {
                workspace.retry_unsent = true;
            }
            // Take an ended stream's notice first; healthy language servers stay alone.
            dirty |= self.poll_lsp();
            self.lsp.recover_remote();
            self.run_on_terminal("term.connection_ready", &[]);
            let mut ctx = robotou_core::Ctx::new();
            if let Some(files) = self.panes.get_mut(&self.docks.files) {
                files.run_command("files.connection_ready", &[], &mut ctx);
            }
            self.process_pane_requests(self.docks.files, ctx.take_requests());
            for forward in &mut self.remote.forwards {
                forward.connection_ready();
            }
        }
        dirty |= self.ask_for_login();
        if self.remote.pending_open.is_some() {
            self.open_pending_workspace();
        }
        dirty |= self.poll_opening_workspace();
        dirty |= self.poll_remote_files();
        dirty |= self.poll_remote_layout();
        dirty |= self.poll_auto_layout();
        let saves_reported =
            self.remote.workspace.as_ref().is_some_and(|workspace| {
                workspace.retry_unsent && workspace.file_ops.busy().1 == 0
            });
        if saves_reported {
            let unsent = self.remote.workspace.as_mut().is_some_and(|workspace| {
                workspace.retry_unsent = false;
                workspace.copies.unsent() > 0
            });
            if unsent {
                self.remote_push();
                dirty = true;
            }
        }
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
            fn check_inside(
                &self,
                _: &robotou_core::workspace_fs::RelPath,
                _: bool,
            ) -> std::io::Result<()> {
                Ok(())
            }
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
        let cache = crate::test_temp::dir("terminal-command");
        RemoteWorkspace {
            #[cfg(target_os = "linux")]
            route: robotou_remote::route::Workspace::new("deb@dev", key, root),
            destination: "deb@dev".into(),
            server: None,
            generation: 0,
            retry_unsent: false,
            key: key.into(),
            terminals: Vec::new(),
            root: root.into(),
            windows: false,
            file_ops: RemoteFileOps::new(Arc::new(NoFiles), cache.clone()),
            local_panes: Vec::new(),
            copies: Copies::load(&cache).0,
            layout_history: Vec::new(),
            auto_layout: None,
            layout_job: None,
        }
    }

    /// A Windows host keeps terminals with its robotou server alone, through `cmd` lines.

    #[test]
    fn a_host_terminal_is_the_servers_session_in_the_root() {
        let ws = workspace("dev", "/srv/p");
        let args = host_terminal(&ws, None);
        assert_eq!(args[0], "dev (remote)");
        assert_eq!(args[1], robotou_term::session::HOST_PROGRAM);
        assert_eq!(args[2], host_session_name("dev", "/srv/p", None));
        assert_eq!(args[3], "/srv/p");
        let mut ws = workspace("dev", "/C:/Users/me/my proj");
        ws.windows = true;
        let args = host_terminal(&ws, Some("2"));
        assert_eq!(args[0], "dev (remote) 2");
        assert_eq!(
            args[3], r"C:\Users\me\my proj",
            "a Windows folder as Windows writes it"
        );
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

    /// The line a host with the server runs, run by a local `sh` as the host's would, reaches
    /// the server with its words intact (here a stand-in that prints what it was asked).
    #[cfg(unix)]
    #[test]
    #[cfg(unix)]
    fn the_cache_is_private_to_the_user_even_when_it_was_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_temp::dir("private");
        std::fs::remove_dir(&dir).unwrap();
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

    fn overlap_test_base(name: &str) -> PathBuf {
        crate::test_temp::dir(name)
    }

    fn write_test_journal(
        base: &Path,
        key: &str,
        root: &str,
        path: &str,
        state: crate::remote_files::CopyState,
    ) {
        #[derive(serde::Serialize)]
        struct Journal {
            version: u32,
            files: std::collections::HashMap<String, crate::remote_files::CopyEntry>,
        }

        let cache = cache_dir(base, key, root);
        std::fs::create_dir_all(&cache).unwrap();
        let name = cache.file_name().unwrap().to_string_lossy();
        let journal = cache.with_file_name(format!("{name}.robotou-journal.json"));
        let files = std::collections::HashMap::from([(
            path.to_string(),
            crate::remote_files::CopyEntry {
                base: robotou_remote::Version::of(b"host text", Some(7)),
                new_file: false,
                state,
            },
        )]);
        std::fs::write(
            journal,
            serde_json::to_vec_pretty(&Journal { version: 1, files }).unwrap(),
        )
        .unwrap();
    }

    fn write_test_index(base: &Path, destination: &str, key: &str, root: &str) {
        let index = [CachedWorkspace {
            destination: destination.into(),
            key: key.into(),
            root: root.into(),
            root_known: false,
        }];
        std::fs::write(
            base.join(".robotou-workspaces.json"),
            serde_json::to_vec_pretty(&index).unwrap(),
        )
        .unwrap();
    }

    fn assert_overlap_refused(base: &Path, key: &str, root: &str, keys: &[String]) {
        let error = check_and_remember_workspace(base, "host", key, root, keys).unwrap_err();
        assert!(
            error.contains("overlap and have files not on the host"),
            "{error}"
        );
    }

    #[test]
    fn old_journals_with_changed_names_block_both_overlap_directions() {
        for (name, old_root, changed, wanted_root) in [
            (
                "space-parent",
                "/srv/my project",
                "src/main.rs",
                "/srv/my project/src",
            ),
            (
                "space-child",
                "/srv/my project/src",
                "main.rs",
                "/srv/my project",
            ),
            (
                "windows-parent",
                "/C:/Users/me",
                "project/main.rs",
                "/C:/Users/me/project",
            ),
            (
                "windows-child",
                "/C:/Users/me/project",
                "main.rs",
                "/C:/Users/me",
            ),
            (
                "two-cache-collisions",
                "/p/a b",
                "c_d/main.rs",
                "/p/a_b/c d",
            ),
        ] {
            let base = overlap_test_base(name);
            write_test_journal(
                &base,
                "dev",
                old_root,
                changed,
                crate::remote_files::CopyState::Unsent {
                    why: "offline".into(),
                },
            );
            assert_overlap_refused(&base, "dev", wanted_root, &["dev".into()]);
        }
    }

    #[test]
    fn a_wrong_index_entry_does_not_hide_an_old_journal() {
        let base = overlap_test_base("wrong-index");
        write_test_journal(
            &base,
            "dev",
            "/srv/my project",
            "src/main.rs",
            crate::remote_files::CopyState::Unsent {
                why: "offline".into(),
            },
        );
        write_test_index(&base, "host", "dev", "/srv/my_project");

        assert_overlap_refused(&base, "dev", "/srv/my project/src", &["dev".into()]);
    }

    #[test]
    fn a_removed_profile_with_unsent_files_blocks_an_overlapping_workspace() {
        let base = overlap_test_base("removed-profile-unsent");
        write_test_journal(
            &base,
            "removed",
            "/srv/my project",
            "src/main.rs",
            crate::remote_files::CopyState::Unsent {
                why: "offline".into(),
            },
        );
        write_test_index(&base, "host", "removed", "/srv/my_project");

        assert_overlap_refused(&base, "current", "/srv/my project/src", &["current".into()]);
    }

    #[test]
    fn a_removed_profile_without_changes_does_not_block_an_overlapping_workspace() {
        let base = overlap_test_base("removed-profile-clean");
        write_test_journal(
            &base,
            "removed",
            "/srv/my project",
            "src/main.rs",
            crate::remote_files::CopyState::OnHost,
        );
        write_test_index(&base, "host", "removed", "/srv/my_project");

        check_and_remember_workspace(
            &base,
            "host",
            "current",
            "/srv/my project/src",
            &["current".into()],
        )
        .unwrap();
    }

    #[test]
    fn a_removed_profile_of_another_destination_does_not_count() {
        let base = overlap_test_base("removed-profile-other-host");
        write_test_journal(
            &base,
            "removed",
            "/srv/my project",
            "src/main.rs",
            crate::remote_files::CopyState::Unsent {
                why: "offline".into(),
            },
        );
        write_test_index(&base, "other-host", "removed", "/srv/my_project");

        check_and_remember_workspace(
            &base,
            "host",
            "current",
            "/srv/my project/src",
            &["current".into()],
        )
        .unwrap();
    }

    #[test]
    fn a_profile_name_given_to_another_host_does_not_count_for_the_first() {
        let base = overlap_test_base("profile-other-host-now");
        let dev = ["dev".to_string()];
        check_and_remember_workspace(&base, "host", "dev", "/srv/old", &dev).unwrap();
        check_and_remember_workspace(&base, "other-host", "dev", "/srv/project", &dev).unwrap();
        let unsent = crate::remote_files::CopyState::Unsent {
            why: "offline".into(),
        };
        write_test_journal(&base, "dev", "/srv/project", "main.rs", unsent);

        let current = ["current".to_string()];
        check_and_remember_workspace(&base, "host", "current", "/srv/project", &current).unwrap();
    }

    #[test]
    fn adding_the_removed_profile_again_allows_its_changes_to_be_cleared() {
        let base = overlap_test_base("way-out");
        let old_root = "/srv/my project";
        let child = "/srv/my project/src";
        write_test_journal(
            &base,
            "dev",
            old_root,
            "src/main.rs",
            crate::remote_files::CopyState::Unsent {
                why: "offline".into(),
            },
        );
        write_test_index(&base, "host", "dev", "/srv/my_project");
        assert_overlap_refused(&base, "host", old_root, &["host".into()]);
        assert_overlap_refused(&base, "current", child, &["current".into()]);

        check_and_remember_workspace(&base, "host", "dev", old_root, &["dev".into()]).unwrap();
        let index = cached_workspaces(&base).unwrap();
        let roots: Vec<&str> = index
            .iter()
            .map(|workspace| workspace.root.as_str())
            .collect();
        assert_eq!(roots, [old_root], "no made-up root was remembered");

        write_test_journal(
            &base,
            "dev",
            old_root,
            "src/main.rs",
            crate::remote_files::CopyState::OnHost,
        );
        check_and_remember_workspace(&base, "host", "dev", child, &["dev".into()]).unwrap();
    }

    #[test]
    fn cache_name_collisions_are_refused_only_while_changes_are_kept() {
        let base = overlap_test_base("same-cache-name");
        let spaced = "/p/a b";
        let underscored = "/p/a_b";
        check_and_remember_workspace(&base, "host", "dev", spaced, &["dev".into()]).unwrap();
        write_test_journal(
            &base,
            "dev",
            spaced,
            "main.rs",
            crate::remote_files::CopyState::Unsent {
                why: "offline".into(),
            },
        );

        assert_overlap_refused(&base, "dev", underscored, &["dev".into()]);
        write_test_journal(
            &base,
            "dev",
            spaced,
            "main.rs",
            crate::remote_files::CopyState::OnHost,
        );
        check_and_remember_workspace(&base, "host", "dev", underscored, &["dev".into()]).unwrap();

        write_test_journal(
            &base,
            "dev",
            underscored,
            "main.rs",
            crate::remote_files::CopyState::Unsent {
                why: "offline again".into(),
            },
        );
        check_and_remember_workspace(&base, "host", "dev", underscored, &["dev".into()]).unwrap();
        assert_overlap_refused(&base, "dev", spaced, &["dev".into()]);
    }

    #[test]
    fn old_journals_are_checked_across_profiles_of_the_same_host() {
        let base = overlap_test_base("profile-keys");
        write_test_journal(
            &base,
            "first",
            "/srv/my project",
            "src/main.rs",
            crate::remote_files::CopyState::Conflict {
                why: "host changed".into(),
            },
        );

        assert_overlap_refused(
            &base,
            "second",
            "/srv/my project/src",
            &["first".into(), "second".into()],
        );
    }
}
