//! Poll locally at a low rate. Send one initial read, then only changed, stable
//! layouts. A different host revision requires an explicit choice in Remote.
use super::*;
use std::time::Duration;

type Revision = [u8; 32];
const SAMPLE: Duration = Duration::from_secs(2);

struct Pending {
    sent: Option<Revision>,
    result: Receiver<std::io::Result<Option<Snapshot>>>,
}

pub(crate) struct Auto {
    baseline: Option<Revision>,
    candidate: Option<Revision>,
    next: Instant,
    paused: bool,
    pending: Option<Pending>,
}

impl Auto {
    pub(crate) fn new() -> Option<Self> {
        std::env::var_os("ROBOTOU_NO_AUTO_LAYOUT")
            .is_none()
            .then(|| Self {
                baseline: None,
                candidate: None,
                next: Instant::now() + SAMPLE,
                paused: false,
                pending: None,
            })
    }

    pub(super) fn pause(&mut self) {
        self.pending = None;
        self.paused = true;
        self.candidate = None;
    }

    fn accept(&mut self, revision: Revision) {
        self.pending = None;
        self.candidate = None;
        self.baseline = Some(revision);
        self.paused = false;
        self.next = Instant::now() + SAMPLE;
    }

    fn poll(&mut self, app: &App) -> bool {
        if self.paused {
            return false;
        }
        if let Some(job) = &self.pending {
            let result = match job.result.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Err(_) => Err(std::io::ErrorKind::Interrupted.into()),
                Ok(result) => result,
            };
            let sent = job.sent;
            self.pending = None;
            match result {
                Ok(None) => self.accept(sent.unwrap_or_default()),
                Ok(Some(host)) => {
                    let revision = host.revision();
                    if app.current_layout().is_some_and(|local| local == host) {
                        self.accept(revision);
                    } else {
                        self.paused = true;
                        return true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Unsupported => self.paused = true,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotConnected | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.next = Instant::now() + SAMPLE
                }
                Err(_) => self.next = Instant::now() + Duration::from_secs(15),
            }
            return false;
        }
        if Instant::now() < self.next {
            return false;
        }
        self.next = Instant::now() + SAMPLE;
        let ws = app.remote.workspace.as_ref().unwrap();
        // A background layout check must never start an SSH login or re-open
        // a link that the user has just disconnected.
        let Some(client) = ws.host_link().and_then(|link| link.connected()) else {
            return false;
        };
        let expected = self.baseline;
        let mut save = None;
        let mut sent = None;
        if let Some(revision) = expected {
            let Some(local) = app.current_layout().filter(|s| s.paths().is_ok()) else {
                self.candidate = None;
                return false;
            };
            let current = local.revision();
            if revision == current || self.candidate != Some(current) {
                self.candidate = Some(current);
                return false;
            }
            save = Some(local);
            sent = Some(current);
        }
        let root = robotou_remote::server_files::host_root(&ws.root);
        let (tx, result) = mpsc::channel();
        if std::thread::Builder::new()
            .name("auto-layout".into())
            .spawn(move || {
                let reply = client.workspace_layout_checked(&root, save.as_ref(), expected);
                let _ = tx.send(reply);
            })
            .is_ok()
        {
            self.pending = Some(Pending { sent, result });
        }
        false
    }

    #[cfg(all(test, unix))]
    pub(crate) fn inspect(&mut self) -> (bool, bool, bool) {
        self.next = Instant::now();
        (self.paused, self.baseline.is_some(), self.pending.is_some())
    }
}

impl App {
    pub(super) fn resume_auto_layout(&mut self, revision: Revision) {
        if let Some(auto) = self
            .remote
            .workspace
            .as_mut()
            .and_then(|ws| ws.auto_layout.as_mut())
        {
            auto.accept(revision);
        }
    }
    pub(crate) fn poll_auto_layout(&mut self) -> bool {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return false;
        };
        if ws.layout_job.is_some() {
            return false;
        }
        let Some(mut auto) = ws.auto_layout.take() else {
            return false;
        };
        let notice = auto.poll(self);
        self.remote.workspace.as_mut().unwrap().auto_layout = Some(auto);
        if notice {
            self.suggest_in_background(t!("Host layout differs. Open File → Editor layout history to restore a version or keep this layout."));
        }
        notice
    }
}
