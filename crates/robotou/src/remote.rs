//! The app's side of remote hosts (M7): the host picker, connecting and disconnecting, the
//! connection on the status line, and the remote workspace.
//!
//! A remote workspace (`/remote open`) shows a root on the host in the files tree and go-to-file,
//! listed over SFTP as folders are expanded. Opening a file fetches it into a local cache
//! (`<data>/remote/<host>/<root>/…`) and opens that copy read-only: saving back to the host comes
//! with conflict checks in a later step, and until then nothing may look saved that is not. The
//! session keeps the local project: the local files tree is put aside and restored by
//! `/remote close`, and it is what a session saves. The agent is refused while a remote workspace
//! is open, since its tools work on local files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Instant;

use robotou_core::workspace_fs::RelPath;
use robotou_core::Pane;
use robotou_remote::{Connection, ConnectionState, HostProfile, RemoteFiles, Transport};
use serde_json::Value;

use crate::app::App;
use crate::modes::{HostChoice, HostPickerState, Mode};

/// The largest remote file opened.
pub const FETCH_LIMIT: u64 = 16 * 1024 * 1024;

/// Opens the files of `root` on `destination`; replaced in tests.
pub type OpenFiles = fn(destination: &str, root: &str) -> Result<Arc<dyn RemoteFiles>, String>;

fn open_over_ssh(destination: &str, root: &str) -> Result<Arc<dyn RemoteFiles>, String> {
    let backend = robotou_remote::RemoteBackend::over_ssh(
        robotou_remote::OpenSsh::default(),
        destination,
        root,
    )?;
    Ok(Arc::new(backend))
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
    /// The root on the host.
    pub root: String,
    /// The local directory that mirrors `root`; the files tree is named by paths under it.
    pub cache_root: PathBuf,
    files: Arc<dyn RemoteFiles>,
    /// The local files pane, put aside while the remote one is shown.
    local_files: Box<dyn Pane>,
    /// Fetches in progress, by cache path.
    fetching: HashMap<PathBuf, Receiver<Result<Version, String>>>,
    /// The remote version of each fetched file, for the conflict check when saving.
    pub versions: HashMap<PathBuf, Version>,
}

impl RemoteWorkspace {
    /// The workspace's files, for listings off the UI thread.
    pub fn files(&self) -> Arc<dyn RemoteFiles> {
        Arc::clone(&self.files)
    }
}

/// Which version of a remote file a cached copy is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub size: Option<u64>,
    pub mtime: Option<u32>,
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
    /// Where remote files are cached; `<data>/remote` unless a test sets it.
    pub cache_base: Option<PathBuf>,
    /// The connection, once one was asked for.
    pub connection: Option<Connection>,
    /// The open remote workspace.
    pub workspace: Option<RemoteWorkspace>,
    pending_open: Option<PendingOpen>,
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
                open_over_ssh
            },
            cache_base: cfg!(test).then(|| {
                std::env::temp_dir().join(format!("robotou-test-cache-{}", std::process::id()))
            }),
            connection: None,
            workspace: None,
            pending_open: None,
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
            text.push_str(&format!(" · retry in {}s", wait.as_secs() + 1));
        }
        if let Some(ws) = &self.workspace {
            if !ws.fetching.is_empty() {
                text.push_str(&format!(" · opening {} file(s)…", ws.fetching.len()));
            }
        }
        Some(text)
    }

    /// The local files pane's saved state while a remote workspace is open, so a session keeps
    /// the local project.
    pub fn local_files_state(&self) -> Option<Value> {
        self.workspace
            .as_ref()
            .map(|ws| ws.local_files.save_state())
    }

    fn cache_base(&self) -> Option<PathBuf> {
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
    /// Opens the host picker, or explains how to add hosts when there are none. With
    /// `open_workspace`, the chosen host's root opens as the workspace once connected.
    pub(crate) fn open_host_picker(&mut self, open_workspace: bool) {
        let hosts = self.remote.choices();
        if hosts.is_empty() {
            self.notify(
                "no remote hosts: add [[remote.hosts]] to config.toml or a Host to ~/.ssh/config, \
                 or use /ssh connect <user@host>",
            );
            return;
        }
        let mut picker = HostPickerState::new(hosts);
        picker.open_workspace = open_workspace;
        self.mode = Mode::HostPicker(picker);
    }

    /// What choosing `host` in the picker does.
    pub(crate) fn pick_host(&mut self, host: &HostChoice, open_workspace: bool) {
        if open_workspace {
            let target = host
                .profile
                .clone()
                .unwrap_or_else(|| host.destination.clone());
            self.remote_open(&target);
        } else {
            self.ssh_connect(&host.destination);
        }
    }

    /// `/remote open <profile id or destination>`: connects and opens the profile's root, or the
    /// home directory of a destination that no profile names.
    pub(crate) fn remote_open(&mut self, target: &str) {
        let (destination, pending) = match self.remote.hosts.iter().find(|h| h.id == target) {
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
        let mut conn = Connection::new(destination, Arc::clone(&self.remote.transport));
        conn.connect();
        // The status line shows the connection from now on, so no separate message.
        self.remote.connection = Some(conn);
    }

    /// Disconnects, cancelling an attempt or retry in progress, and closes the remote workspace.
    pub(crate) fn ssh_disconnect(&mut self) {
        self.remote.pending_open = None;
        if self.remote.workspace.is_some() {
            self.remote_close();
        }
        match self.remote.connection.take() {
            Some(mut conn) => {
                conn.disconnect();
                self.notify(format!("SSH {}: disconnected", conn.destination()));
            }
            None => self.notify("SSH: not connected"),
        }
    }

    /// Opens the pending workspace if its connection is up.
    fn open_pending_workspace(&mut self) {
        let Some(conn) = self.remote.connection.as_ref() else {
            return;
        };
        let ConnectionState::Connected(caps) = conn.state() else {
            return;
        };
        let Some(pending) = self.remote.pending_open.take() else {
            return;
        };
        let destination = conn.destination().to_string();
        let root = pending.root.unwrap_or_else(|| caps.home.clone());
        if let Err(err) = self.open_workspace(&destination, &pending.key, &root) {
            self.notify(format!("remote workspace not opened: {err}"));
        }
    }

    fn open_workspace(&mut self, destination: &str, key: &str, root: &str) -> Result<(), String> {
        let base = self
            .remote
            .cache_base()
            .ok_or("no data directory for the remote cache")?;
        let cache_root = cache_dir(&base, key, root);
        std::fs::create_dir_all(&cache_root)
            .map_err(|e| format!("cannot create {}: {e}", cache_root.display()))?;
        let files = (self.remote.open_files)(destination, root)?;
        let pane = robotou_files::FilesPane::with_backend(&cache_root, files.clone());
        let previous = match self.remote.workspace.take() {
            // Switching between remote workspaces keeps the local pane put aside first.
            Some(ws) => ws.local_files,
            None => self
                .panes
                .remove(&self.docks.files)
                .ok_or("there is no files panel")?,
        };
        self.panes.insert(self.docks.files, Box::new(pane));
        self.remote.workspace = Some(RemoteWorkspace {
            destination: destination.to_string(),
            root: root.to_string(),
            cache_root,
            files,
            local_files: previous,
            fetching: HashMap::new(),
            versions: HashMap::new(),
        });
        self.notify(format!(
            "remote workspace {destination}:{root} · files open read-only until saving to the host \
             arrives · /remote close returns to the local project"
        ));
        Ok(())
    }

    /// `/remote close`: back to the local files tree. The connection stays.
    pub(crate) fn remote_close(&mut self) {
        match self.remote.workspace.take() {
            Some(ws) => {
                self.panes.insert(self.docks.files, ws.local_files);
                self.notify(format!(
                    "remote workspace {}:{} closed",
                    ws.destination, ws.root
                ));
            }
            None => self.notify("no remote workspace is open"),
        }
    }

    /// The root of the local project, also while a remote workspace is shown: where new
    /// terminals start and what the agent works on.
    pub(crate) fn local_root(&self) -> PathBuf {
        self.remote
            .local_files_state()
            .and_then(|state| state.get("root").and_then(Value::as_str).map(PathBuf::from))
            .unwrap_or_else(|| self.files_root())
    }

    /// Starts fetching `path` when it is a cached copy of a remote file, and returns true; the
    /// file opens once it has arrived. Returns false for local files.
    pub(crate) fn fetch_remote_file(&mut self, path: &Path) -> bool {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return false;
        };
        if !path.starts_with(&ws.cache_root) {
            return false;
        }
        let rel = match RelPath::from_local(&ws.cache_root, path) {
            Ok(rel) => rel,
            Err(err) => {
                self.notify(format!("cannot open {}: {err}", path.display()));
                return true;
            }
        };
        if ws.fetching.contains_key(path) {
            return true;
        }
        let (tx, rx) = channel();
        let files = Arc::clone(&ws.files);
        let local = path.to_path_buf();
        std::thread::spawn(move || {
            let result = files
                .fetch(&rel, FETCH_LIMIT)
                .map_err(|e| format!("cannot open {}: {e}", rel.as_str()))
                .and_then(|fetched| {
                    write_copy(&local, &fetched.data)
                        .map_err(|e| format!("cannot cache {}: {e}", local.display()))?;
                    Ok(Version {
                        size: fetched.size,
                        mtime: fetched.mtime,
                    })
                });
            let _ = tx.send(result);
        });
        ws.fetching.insert(path.to_path_buf(), rx);
        true
    }

    /// Applies connection results and finished fetches, and reports whether the screen must be
    /// redrawn.
    pub(crate) fn poll_remote(&mut self) -> bool {
        let mut dirty = false;
        if let Some(conn) = self.remote.connection.as_mut() {
            conn.poll();
        }
        if self.remote.pending_open.is_some() {
            let before = self.remote.workspace.is_some();
            self.open_pending_workspace();
            dirty |= before != self.remote.workspace.is_some();
        }
        for (path, result) in self.finished_fetches() {
            dirty = true;
            match result {
                Ok(version) => {
                    if let Some(ws) = self.remote.workspace.as_mut() {
                        ws.versions.insert(path.clone(), version);
                    }
                    let arg = path.to_string_lossy().into_owned();
                    self.show_in_editor("editor.open_read_only", vec![arg]);
                }
                Err(message) => self.notify(message),
            }
        }
        let text = self.remote.status(Instant::now());
        if text != self.remote.shown {
            self.remote.shown = text;
            dirty = true;
        }
        dirty
    }

    fn finished_fetches(&mut self) -> Vec<(PathBuf, Result<Version, String>)> {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return Vec::new();
        };
        let mut done = Vec::new();
        ws.fetching.retain(|path, rx| match rx.try_recv() {
            Ok(result) => {
                done.push((path.clone(), result));
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => {
                done.push((path.clone(), Err("the fetch stopped".into())));
                false
            }
        });
        done
    }
}

/// Writes a fetched copy next to its final name, then renames it into place, so a reader never
/// sees half a file.
fn write_copy(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.robotou-fetch"));
    std::fs::write(&temp, data)?;
    std::fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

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
