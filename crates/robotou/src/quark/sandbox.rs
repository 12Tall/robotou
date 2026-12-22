//! Isolated picker for synthetic files. No native client, mount or workspace target.
use super::*;
use robotou_quark_addon::sandbox::{Access, Error as Failure, Flow, Sandbox, Summary};
use std::{io::Write, path::Path};

#[derive(Clone, Copy)]
enum Action {
    Login(Flow),
    Verify,
    Upload,
    LoseReply,
    Sync,
    ToggleNetwork,
    Revoke,
}

#[derive(Default)]
struct Model {
    db: Option<Sandbox>,
    files: Vec<Entry>,
    summary: Summary,
    notice: Option<&'static str>,
}

fn describe(error: Failure) -> &'static str {
    match error {
        Failure::Authorization => tr("Simulation failed. Try the device flow."),
        Failure::Limit => Error::Limit.text(),
        Failure::Conflict => Error::Changed.text(),
        _ => Error::Local.text(),
    }
}

impl Drive for Sandbox {
    fn browse(&self, folder: &str, _: &AtomicBool, _: Instant) -> Result<Vec<Entry>> {
        if folder != "0" {
            return Err(Error::Folder);
        }
        self.list()
            .map_err(|_| Error::Local)?
            .into_iter()
            .map(|(name, version, size)| {
                if !drive::normal_name(&name) {
                    return Err(Error::Changed);
                }
                Ok(Entry {
                    id: name.replace('.', "_"),
                    name,
                    version,
                    dir: false,
                    size: size.try_into().map_err(|_| Error::Changed)?,
                })
            })
            .collect()
    }

    fn download(&self, item: &Entry, dir: &Path, _: &AtomicBool, _: Instant) -> Result<()> {
        if !drive::normal_name(&item.name) {
            return Err(Error::Changed);
        }
        let body =
            Sandbox::download(self, &item.name, &item.version).map_err(|_| Error::Changed)?;
        std::fs::File::create_new(dir.join(&item.name))
            .and_then(|mut file| file.write_all(&body))
            .map_err(|_| Error::Local)
    }
}

impl Model {
    fn actions(&self) -> Vec<(Action, &'static str)> {
        use Action::*;
        let connect = (ToggleNetwork, tr("Reconnect and reconcile"));
        let disconnect = (Revoke, tr("Revoke simulated access"));
        let upload = (Upload, tr("Upload a sample"));
        match self.db.as_ref().map(Sandbox::access) {
            None | Some(Access::SignedOut) => vec![
                (Login(Flow::Device), tr("Simulate device authorization")),
                (
                    Login(Flow::Browser),
                    tr("Simulate browser authorization (PKCE)"),
                ),
            ],
            Some(Access::PendingRevocation) => {
                vec![(ToggleNetwork, tr("Reconnect to finish revocation"))]
            }
            Some(Access::Authorized) if self.db.as_ref().is_some_and(Sandbox::online) => vec![
                (Verify, tr("Download and verify welcome.txt")),
                upload,
                (LoseReply, tr("Upload and lose the reply")),
                (Sync, tr("Reconcile pending uploads")),
                (ToggleNetwork, tr("Simulate going offline")),
                disconnect,
            ],
            Some(Access::Authorized) => {
                vec![(Upload, tr("Queue a sample offline")), connect, disconnect]
            }
        }
    }

    fn run(
        &mut self,
        root: &Path,
        action: Action,
        stop: &AtomicBool,
    ) -> std::result::Result<(), &'static str> {
        if self.db.is_none() {
            self.db = Some(Sandbox::open(root).map_err(describe)?);
        }
        let db = self.db.as_mut().unwrap();
        if stop.load(Ordering::Acquire) {
            return Err(Error::Interrupted.text());
        }
        let message = match action {
            Action::Login(flow) => {
                db.authorize(flow, stop).map_err(describe)?;
                tr("Simulated access granted")
            }
            Action::Verify => {
                let item = self
                    .files
                    .iter()
                    .find(|e| e.name == "welcome.txt")
                    .ok_or(Error::Changed.text())?;
                drive::stage(db, item.clone(), stop).map_err(Error::text)?;
                tr("Verified welcome.txt and removed the temporary copy")
            }
            Action::Upload | Action::LoseReply => {
                let lose = matches!(action, Action::LoseReply);
                db.upload_sample(lose).map_err(describe)?;
                if lose {
                    tr("Reply lost. Reconcile before retrying.")
                } else if db.online() {
                    tr("Sample uploaded")
                } else {
                    tr("Sample queued offline")
                }
            }
            Action::Sync => {
                db.sync().map_err(describe)?;
                tr("Reconciliation complete")
            }
            Action::ToggleNetwork => {
                db.set_online(!db.online()).map_err(describe)?;
                if db.access() == Access::SignedOut {
                    tr("Simulated access revoked")
                } else if db.online() {
                    tr("Reconciliation complete")
                } else {
                    tr("Offline · showing cached samples")
                }
            }
            Action::Revoke => {
                self.files.clear();
                db.revoke();
                if db.online() {
                    tr("Simulated access revoked")
                } else {
                    tr("Offline · revocation pending")
                }
            }
        };
        self.summary = db.summary().map_err(describe)?;
        if db.online() && db.access() == Access::Authorized {
            self.files = db
                .browse("0", stop, Instant::now() + Duration::from_secs(5))
                .map_err(Error::text)?;
        }
        self.notice = Some(message);
        Ok(())
    }
}

pub(super) struct Screen {
    root: PathBuf,
    model: Model,
    worker: Option<Receiver<Model>>,
    cancel: Arc<AtomicBool>,
    pub(super) focus: usize,
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Screen {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            model: Model::default(),
            worker: None,
            cancel: Arc::default(),
            focus: 0,
        }
    }

    pub(super) fn rows(&self) -> Vec<String> {
        if self.worker.is_some() {
            return vec![tr("Running local simulation…").into()];
        }
        let mut rows: Vec<String> = self
            .model
            .actions()
            .iter()
            .map(|(_, name)| name.to_string())
            .collect();
        if let Some(msg) = self.model.notice {
            rows.push(msg.into());
        }
        let summary = &self.model.summary;
        rows.push(format!(
            "{} {}   {} {}   {} {}",
            tr("Queued uploads"),
            summary.queued,
            tr("Unconfirmed"),
            summary.uncertain,
            tr("Conflicts"),
            summary.conflicts
        ));
        if !self.model.files.is_empty() {
            rows.push(format!(
                "{} ({})",
                tr("Local samples"),
                self.model.files.len()
            ));
            rows.extend(
                self.model
                    .files
                    .iter()
                    .take(3)
                    .map(|e| format!("{}   {} B", e.name, e.size)),
            );
        }
        rows
    }

    pub(super) fn choose(&mut self, row: usize) {
        if self.worker.is_none() {
            self.focus = row.min(self.model.actions().len().saturating_sub(1));
        }
    }

    pub(super) fn click(&mut self, row: usize, clicks: u8) -> bool {
        if self.worker.is_none() && clicks == 1 && row < self.model.actions().len() {
            self.focus = row;
            return true;
        }
        false
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Esc && key.kind == KeyEventKind::Press {
            return true;
        }
        if self.worker.is_some() || !key.modifiers.is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Up => self.choose(self.focus.saturating_sub(1)),
            KeyCode::Down | KeyCode::Tab => self.choose(self.focus + 1),
            KeyCode::Home => self.choose(0),
            KeyCode::End => self.choose(usize::MAX),
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                let action = self.model.actions()[self.focus].0;
                let mut model = std::mem::take(&mut self.model);
                let (tx, rx) = mpsc::channel();
                let stop = self.cancel.clone();
                let root = self.root.clone();
                self.focus = 0;
                if std::thread::Builder::new()
                    .name("quark-sandbox".into())
                    .spawn(move || {
                        if let Err(msg) = model.run(&root, action, &stop) {
                            model.notice = Some(msg);
                        }
                        let _ = tx.send(model);
                    })
                    .is_ok()
                {
                    self.worker = Some(rx);
                } else {
                    self.model.notice = Some(Error::Local.text());
                }
            }
            _ => (),
        }
        false
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        match worker.try_recv() {
            Ok(model) => self.model = model,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => self.model.notice = Some(Error::Local.text()),
        }
        self.worker = None;
        true
    }
}
