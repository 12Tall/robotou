//! Default same-user, per-profile desktop routing. Only typed open and update notices cross
//! this endpoint. Never forward keys, commands, credentials or an instruction to reset data.
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::live_ipc as ipc;
use crate::modes::Mode;
#[cfg(any(target_os = "linux", windows))]
use crate::resident::Attachment;
use crate::workspaces::{self, SessionLock, Switch};

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests;

// Reserved folder names cannot be named live peers.
const ENDPOINT: &str = "folder-workspace-owner-v1";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Intent {
    Current,
    Installed,
    Named { name: String, cwd: PathBuf },
    Folder(PathBuf),
    Remote { target: String, root: String },
}

type Reply = Result<(), String>;

// Never accept an executable path from IPC. Compare the launch binary to
// the one now installed at that same, process-owned path.
static RUNNING: std::sync::OnceLock<(PathBuf, std::time::SystemTime, u64)> =
    std::sync::OnceLock::new();

pub(crate) fn remember_executable(path: &Path) {
    if let Ok(meta) = path.metadata() {
        if let Ok(time) = meta.modified() {
            let _ = RUNNING.set((path.to_owned(), time, meta.len()));
        }
    }
}

pub(crate) fn notify_install() -> bool {
    let Some(dir) = robotou_core::config::data_dir() else {
        return false;
    };
    let Ok(mut stream) = ipc::connect(&dir, ENDPOINT) else {
        return false;
    };
    ipc::send(&mut stream, &Intent::Installed).is_ok()
        && matches!(ipc::recv::<Reply>(&mut stream), Ok(Ok(())))
}

pub(crate) struct Instance {
    socket: ipc::Listener,
    pending: Option<Pending>,
}

struct Pending {
    request: Receiver<(Intent, SyncSender<Reply>)>,
    slot: u64,
    generation: u64,
    accepted: Availability,
}

enum Availability {
    Ready,
    Busy,
    #[cfg(any(target_os = "linux", windows))]
    Detached,
}

fn availability(app: &App) -> Availability {
    #[cfg(any(target_os = "linux", windows))]
    if matches!(
        app.desk.display,
        Attachment::Detached | Attachment::Detaching
    ) {
        return Availability::Detached;
    }
    if app.quit
        || app.switch_to.is_some()
        || app.desk.request.is_some()
        || app.modal.is_some()
        || !matches!(app.mode, Mode::Normal)
    {
        return Availability::Busy;
    }
    Availability::Ready
}

pub(crate) fn enabled() -> bool {
    if let Ok(value) = std::env::var("ROBOTOU_SINGLE_INSTANCE") {
        return value == "1";
    }
    crate::persist::user_config_text()
        .parse::<toml::Table>()
        .ok()
        .and_then(|config| config.get("workspace")?.get("single_instance")?.as_bool())
        .unwrap_or(true)
}

impl Instance {
    /// Bind before session acquisition. A losing launcher never starts workers or writes a marker.
    pub fn claim(
        next: &Switch,
        named: bool,
        remote: Option<&(String, String)>,
        require_owner: bool,
    ) -> Result<Option<Self>> {
        let dir = robotou_core::config::data_dir().context("profile unavailable")?;
        std::fs::create_dir_all(&dir)?;
        match ipc::listen(&dir, ENDPOINT) {
            Ok(socket) => {
                return Ok(Some(Self {
                    socket,
                    pending: None,
                }))
            }
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {}
            Err(error) => return Err(error.into()),
        }
        if require_owner {
            bail!("another workspace owner is running; cannot start a resident workspace");
        }
        if next.fresh || (named && remote.is_some()) {
            bail!("another workspace owner is running; cannot reset or retarget a session");
        }
        let request = match (remote, named, next.folder.as_ref()) {
            (Some((target, root)), _, _) => Intent::Remote {
                target: target.clone(),
                root: root.clone(),
            },
            (_, true, _) => Intent::Named {
                name: next.session.clone(),
                cwd: std::env::current_dir()?,
            },
            (_, _, Some(folder)) => Intent::Folder(folder.clone()),
            _ => Intent::Current,
        };
        let mut stream = ipc::connect(&dir, ENDPOINT)?;
        ipc::send(&mut stream, &request)?;
        ipc::recv::<Reply>(&mut stream)?.map_err(anyhow::Error::msg)?;
        println!("robotou: request accepted by the running workspace");
        Ok(None)
    }

    #[cfg(any(target_os = "linux", windows))]
    pub fn cancel_pending(&mut self) {
        // Dropping the receiver also releases a worker waiting for its reply.
        self.pending = None;
    }

    pub fn poll(&mut self, app: &mut App) -> bool {
        if let Some(pending) = self.pending.take() {
            match pending.request.try_recv() {
                Ok((intent, reply)) => {
                    // Validate at accept AND dispatch: a slow reader cannot defer a
                    // hidden switch until a modal closes or a display reconnects.
                    let result = intent
                        .apply(app, pending)
                        .map_err(|error| error.to_string());
                    let _ = reply.try_send(result);
                    return true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending = Some(pending);
                    return false;
                }
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
        }
        if let Ok(mut stream) = ipc::accept(&self.socket) {
            let (tx, rx) = mpsc::sync_channel(1);
            self.pending = Some(Pending {
                request: rx,
                slot: app.desk.id,
                generation: app.workspace_generation,
                accepted: availability(app),
            });
            std::thread::spawn(move || {
                let Ok(intent) = ipc::recv::<Intent>(&mut stream) else {
                    return;
                };
                let (reply, result) = mpsc::sync_channel(1);
                if tx.send((intent, reply)).is_ok() {
                    if let Ok(result) = result.recv() {
                        let _ = ipc::send(&mut stream, &result);
                    }
                }
            });
        }
        false
    }
}

fn checked_folder(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        bail!("invalid workspace folder");
    }
    Ok(std::fs::canonicalize(path)?)
}

impl Intent {
    fn apply(self, app: &mut App, pending: Pending) -> Result<()> {
        for state in [pending.accepted, availability(app)] {
            match state {
                #[cfg(any(target_os = "linux", windows))]
                Availability::Detached => {
                    bail!("resident workspace is detached; use robotou --resume")
                }
                Availability::Busy if !matches!(self, Self::Current | Self::Installed) => {
                    bail!("workspace busy; finish the active interaction first")
                }
                _ => {}
            }
        }
        if pending.slot != app.desk.id || pending.generation != app.workspace_generation {
            bail!("workspace changed; retry the open request");
        }
        let (name, folder, recent_remote) = match self {
            Self::Current => return Ok(()),
            Self::Installed => {
                let (path, time, len) = RUNNING.get().context("no running installation")?;
                let meta = path.metadata()?;
                if meta.modified()? == *time && meta.len() == *len {
                    bail!("running executable is unchanged");
                }
                app.updates.restart = true;
                return Ok(());
            }
            Self::Named { name, cwd } => {
                workspaces::validate_named_session(&name)?;
                if app.desk.focus_named(&name) {
                    return Ok(());
                }
                if workspaces::resolve_session_name(&name)?.is_some() {
                    app.session_load(&name)?;
                    if app.switch_to.is_none() {
                        bail!("session switch refused");
                    }
                    return Ok(());
                }
                (name, Some(checked_folder(&cwd)?), None)
            }
            Self::Folder(folder) => {
                if !folder.is_absolute() || !folder.is_dir() {
                    bail!("invalid workspace folder");
                }
                match app.open_local_folder(&folder) {
                    workspaces::OpenLocalFolder::Opened
                    | workspaces::OpenLocalFolder::Focused
                    | workspaces::OpenLocalFolder::AlreadyOpen(_) => return Ok(()),
                    workspaces::OpenLocalFolder::Refused { error, .. } => return Err(error),
                }
            }
            Self::Remote { target, root } => {
                if target.is_empty()
                    || target.starts_with('-')
                    || target.chars().any(|c| c.is_control() || c.is_whitespace())
                    || root.chars().any(char::is_control)
                {
                    bail!("invalid remote workspace");
                }
                (
                    workspaces::session_for_host_folder(&target, &root),
                    None,
                    Some((target, root)),
                )
            }
        };
        if app.desk.focus_named(&name) {
            return Ok(());
        }
        let (session, lock) = SessionLock::acquire_resolved(&name)?;
        app.switch_workspace(Switch {
            session,
            lock: Some(lock),
            folder,
            fresh: false,
            recent_remote,
        });
        if app.switch_to.is_none() {
            bail!("workspace switch refused");
        }
        Ok(())
    }
}
