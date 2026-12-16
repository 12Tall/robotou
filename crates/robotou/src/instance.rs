//! Optional same-user, per-profile Linux instance routing. Only typed open requests cross
//! this endpoint. Never forward keys, commands, credentials or an instruction to reset data.
use std::io;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::live_ipc as ipc;
use crate::modes::Mode;
use crate::workspaces::{self, SessionLock, Switch};

// Reserved folder names cannot be named live peers.
const ENDPOINT: &str = "folder-workspace-owner-v1";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Intent {
    Current,
    Named { name: String, cwd: PathBuf },
    Folder(PathBuf),
    Remote { target: String, root: String },
}

type Reply = Result<(), String>;

pub(crate) struct Instance {
    socket: UnixListener,
    pending: Option<Receiver<(Intent, SyncSender<Reply>)>>,
}

pub(crate) fn enabled() -> bool {
    if let Ok(value) = std::env::var("ROBOTOU_SINGLE_INSTANCE") {
        return value == "1";
    }
    crate::persist::user_config_text()
        .parse::<toml::Table>()
        .ok()
        .and_then(|config| config.get("workspace")?.get("single_instance")?.as_bool())
        == Some(true)
}

impl Instance {
    /// Bind before session acquisition. A losing launcher never starts workers or writes a marker.
    pub fn claim(
        next: &Switch,
        named: bool,
        remote: Option<&(String, String)>,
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

    pub fn poll(&mut self, app: &mut App) -> bool {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok((intent, reply)) => {
                    self.pending = None;
                    let result = intent.apply(app).map_err(|error| error.to_string());
                    let _ = reply.try_send(result);
                    return true;
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
            }
        }
        if let Ok(mut stream) = ipc::accept(&self.socket) {
            let (tx, rx) = mpsc::sync_channel(1);
            self.pending = Some(rx);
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
    fn apply(self, app: &mut App) -> Result<()> {
        if matches!(self, Self::Current) {
            return Ok(());
        }
        if app.quit
            || app.switch_to.is_some()
            || app.desk.request.is_some()
            || app.modal.is_some()
            || !matches!(app.mode, Mode::Normal)
        {
            bail!("workspace busy; finish the active interaction first");
        }
        let (name, folder, recent_remote) = match self {
            Self::Current => unreachable!(),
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
                let folder = checked_folder(&folder)?;
                (workspaces::session_for_folder(&folder), Some(folder), None)
            }
            Self::Remote { target, root } => {
                if target.is_empty()
                    || target.starts_with('-')
                    || target.chars().any(char::is_whitespace)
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
            follow_named: false,
            recent_remote,
            select: None,
        });
        if app.switch_to.is_none() {
            bail!("workspace switch refused");
        }
        Ok(())
    }
}
