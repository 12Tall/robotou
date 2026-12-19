//! A clipboard entry is a weak route to the App owning the source, not a
//! connection. Only that App can issue a scoped reader, after checking its
//! current identity, unsent changes and file-operation holds on paste.
use super::{
    protected_workspace_paths, scoped_rel, App, Cancellation, TransferCoordinator, TransferError,
};
use crate::remote_file_ops::{RelayReader, RemoteTransferRequest};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use robotou_core::workspace_fs::RelPath;
use robotou_core::{t, TransferRequest};
use std::sync::{mpsc, Arc, Weak};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Host {
    slot: u64,
    generation: u64,
    key: String,
    pub destination: String,
    pub root: String,
    pub windows: bool,
}

impl Host {
    pub(super) fn platform(&self) -> EndpointPlatform {
        if self.windows {
            EndpointPlatform::Windows
        } else {
            EndpointPlatform::Unix
        }
    }

    pub(crate) fn label(&self, relative: &str) -> String {
        let path = format!("{}/{}", self.root.trim_end_matches('/'), relative);
        let path = if self.windows {
            robotou_remote::windows::native_path(&path)
        } else {
            path
        };
        let label = format!("{}:{path}", self.destination);
        if label.chars().any(char::is_control) {
            label.escape_debug().to_string()
        } else {
            label
        }
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    pub host: Host,
    pub paths: Vec<RelPath>,
    route: Weak<mpsc::Sender<Open>>,
}

struct Open {
    paths: Vec<RelPath>,
    reply: mpsc::Sender<Result<RelayReader, String>>,
}

pub(super) struct Inbox {
    host: Host,
    sender: Arc<mpsc::Sender<Open>>,
    receiver: mpsc::Receiver<Open>,
}

impl Source {
    pub(crate) fn accepts(&self, target: &Host) -> bool {
        if self.route.strong_count() == 0 || self.host.slot == target.slot {
            return false;
        }
        if self.host.key != target.key
            && !self
                .host
                .destination
                .eq_ignore_ascii_case(&target.destination)
        {
            return true;
        }
        // Profiles can alias the same endpoint. Never recurse into the source
        // or allow a conflict decision to replace the source through an alias.
        let normalize = |root: &str| {
            if self.host.windows || target.windows {
                root.replace('\\', "/").to_uppercase()
            } else {
                root.to_owned()
            }
        };
        !crate::remote::roots_overlap(&normalize(&self.host.root), &normalize(&target.root))
    }

    pub(super) fn open(&self, cancellation: &Cancellation) -> Result<RelayReader, TransferError> {
        let (reply, answers) = mpsc::channel();
        self.route
            .upgrade()
            .ok_or(TransferError::ConnectionLost)?
            .send(Open {
                paths: self.paths.clone(),
                reply,
            })
            .map_err(|_| TransferError::ConnectionLost)?;
        loop {
            if cancellation.requested() {
                return Err(TransferError::Io(t!("the transfer was cancelled")));
            }
            match answers.recv_timeout(Duration::from_millis(50)) {
                Ok(answer) => return answer.map_err(TransferError::Io),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(TransferError::ConnectionLost)
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct Relay {
    pub source: Source,
    pub target: Host,
}

impl Relay {
    pub(super) fn current(&self, app: &App) -> bool {
        !app.remote.opening_outstanding()
            && self.source.accepts(&self.target)
            && app.transfer_host().as_ref() == Some(&self.target)
    }

    /// The destination can become dirty while the worker scans or waits for a
    /// conflict decision. Check again on the UI thread at write admission.
    pub(super) fn admit(&self, app: &App, request: &RemoteTransferRequest) -> Result<(), String> {
        if let RemoteTransferRequest::Write { path, .. } | RemoteTransferRequest::Mkdir { path } =
            request
        {
            let platform = self.target.platform();
            if protected_workspace_paths(app)
                .map_err(|e| e.to_string())?
                .iter()
                .any(|p| p.collision_key(platform) == path.collision_key(platform))
            {
                return Err(t!("Overwrite is unavailable for this destination."));
            }
        }
        Ok(())
    }
}

impl TransferCoordinator {
    pub(crate) fn revoke_source(&mut self) {
        self.inbox = None;
    }

    pub(super) fn poll_source(&mut self, app: &mut App) -> bool {
        let Some(inbox) = &self.inbox else {
            return false;
        };
        if app.transfer_host().as_ref() != Some(&inbox.host) {
            self.revoke_source();
            return true;
        }
        let Ok(open) = inbox.receiver.try_recv() else {
            return false;
        };
        let result = app.admit_source(&open.paths, inbox.host.platform());
        let _ = open.reply.send(result);
        true
    }
}

impl App {
    pub(crate) fn transfer_host(&self) -> Option<Host> {
        self.remote.workspace.as_ref().map(|ws| Host {
            slot: self.desk.id,
            generation: self.workspace_generation,
            key: ws.key.clone(),
            destination: ws.destination.clone(),
            root: ws.root.clone(),
            windows: ws.windows,
        })
    }

    pub(crate) fn remote_source(&mut self, host: Host, paths: Vec<RelPath>) -> Source {
        let inbox = &mut self.transfers.inbox;
        if inbox.as_ref().is_some_and(|old| old.host != host) {
            *inbox = None;
        }
        let inbox = inbox.get_or_insert_with(|| {
            let (sender, receiver) = mpsc::channel();
            Inbox {
                host: host.clone(),
                sender: Arc::new(sender),
                receiver,
            }
        });
        Source {
            host,
            paths,
            route: Arc::downgrade(&inbox.sender),
        }
    }

    fn admit_source(
        &mut self,
        paths: &[RelPath],
        platform: EndpointPlatform,
    ) -> Result<RelayReader, String> {
        if self.remote.opening_outstanding() {
            return Err(t!("the remote workspace changed during the transfer"));
        }
        let protected = protected_workspace_paths(self).map_err(|e| e.to_string())?;
        for path in paths {
            let root: ScopedPath = scoped_rel(path, platform).map_err(|e| e.to_string())?;
            if protected.iter().any(|p| {
                root.collision_key(platform) == p.collision_key(platform)
                    || root.is_ancestor_of(p, platform)
            }) {
                return Err(t!(
                    "Save and sync the selected source files before copying."
                ));
            }
        }
        self.remote
            .workspace
            .as_mut()
            .ok_or_else(|| t!("the remote workspace is closed"))?
            .file_ops
            .relay_reader(paths)
    }

    pub(crate) fn start_relay(&mut self, request: TransferRequest, source: Source, target: Host) {
        let mut coordinator = std::mem::take(&mut self.transfers);
        coordinator.start(request, self, Some(Relay { source, target }));
        self.transfers = coordinator;
    }
}
