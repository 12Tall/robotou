//! Quark Drive browser and recovery. The backend runs only on the client. Local and SSH
//! copies use the Files pane's existing transfer and collision handling.
mod drive;
mod history;
#[cfg(feature = "quark-sandbox")]
mod sandbox;
mod setup;
mod web_qr;
use history::History;
use mount::recovery;
pub(crate) mod mount;

use crate::{app::App, modes::Mode};
use drive::{Drive, Staged};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use robotou_core::{i18n::tr, workspace_fs::RelPath};
use robotou_files::FilesPane;
use std::any::Any;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
    Arc,
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Error {
    Backend,
    Missing,
    Credentials,
    InvalidEnv,
    SignIn,
    Browser,
    Denied,
    QrExpired,
    QrUnavailable,
    Protocol,
    Command,
    Limit,
    Local,
    Changed,
    Interrupted,
    Destination,
    Mount,
    Folder,
    Write,
    RecoveryFolder,
    Mounted,
    DeleteMounted,
}

impl Error {
    fn text(self) -> &'static str {
        match self {
            Self::Backend => tr("Quark backend unavailable. Check config.toml and build features."),
            Self::Missing => tr("An approved Quark app is required."),
            Self::InvalidEnv => tr("Fix ROBOTOU_QUARK_CLIENT_ID and restart robotou."),
            Self::Credentials => tr("Check your Quark application ID and system keyring."),
            Self::SignIn => tr("Press Ctrl+L to authorize Quark Drive in your browser."),
            Self::QrExpired => tr("Code expired. Press R for a new code."),
            Self::QrUnavailable => tr("No approved QR app is configured on this device."),
            Self::Denied => tr("Quark authorization declined. Press Ctrl+L to try again."),
            Self::Browser => tr("No browser available. Retry Ctrl+L on a desktop."),
            Self::Command => {
                tr("Quark command failed. Check the connection or sign in with Ctrl+L.")
            }
            Self::Protocol => tr("Incomplete Quark response. Refresh with F5."),
            Self::Limit => tr("Quark limit exceeded. Select a smaller folder or file."),
            Self::Local => tr("Cannot prepare local files. Check permissions and free space."),
            Self::Changed => {
                tr("File name, size or folder contents changed. Refresh and try again.")
            }
            Self::Interrupted => tr("Quark operation cancelled or timed out."),
            Self::RecoveryFolder => tr("Open a destination folder outside Robotou-Recovery first."),
            Self::DeleteMounted => tr("Unmount Quark Drive before deleting items."),
            Self::Mounted => tr("Unmount Quark Drive before restoring items."),
            Self::Write => tr("Quark write failed. Check cloud and recovery copies."),
            Self::Folder => tr("Select a folder to mount."),
            Self::Mount => tr("Mount failed. Check Linux FUSE, SSH and the helper version."),
            Self::Destination => {
                tr("Workspace or destination changed. Select a folder and try again.")
            }
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    version: String,
    id: String,
    name: String,
    dir: bool,
    size: u64,
}

#[derive(PartialEq, Eq)]
struct Target {
    generation: u64,
    root: PathBuf,
    folder: RelPath,
    remote: Option<Box<crate::transfer::app::relay::Host>>,
    link_generation: Option<u64>,
}

impl Target {
    fn current(app: &App) -> Result<Self> {
        if app.remote.opening_outstanding() || app.transfer_running() {
            return Err(Error::Destination);
        }
        let pane = app.panes.get(&app.docks.files).ok_or(Error::Destination)?;
        let dir = (pane.as_ref() as &dyn Any)
            .downcast_ref::<FilesPane>()
            .and_then(FilesPane::upload_dir)
            .ok_or(Error::Destination)?;
        let root = app.files_root();
        let folder = RelPath::from_local(&root, &dir).map_err(|_| Error::Destination)?;
        let link_generation = app
            .remote
            .workspace
            .as_ref()
            .and_then(|w| w.host_link())
            .map(|link| link.generation());
        Ok(Self {
            generation: app.workspace_generation,
            root,
            folder,
            remote: app.transfer_host().map(Box::new),
            link_generation,
        })
    }

    fn same_workspace(&self, app: &App) -> bool {
        !app.remote.opening_outstanding()
            && self.generation == app.workspace_generation
            && self.remote.as_deref() == app.transfer_host().as_ref()
            && self.link_generation
                == app
                    .remote
                    .workspace
                    .as_ref()
                    .and_then(|w| w.host_link())
                    .map(|link| link.generation())
    }

    fn mount_label(&self) -> String {
        let host = self.remote.as_ref().map_or_else(
            || tr("Local").to_owned(),
            |h| format!("SSH · {}", h.destination),
        );
        format!("{host} · {}", mount::LOCATION)
    }

    fn label(&self) -> String {
        match &self.remote {
            Some(host) => format!("SSH · {}", host.label(self.folder.as_str())),
            None => format!(
                "{} · {}",
                tr("Local"),
                self.folder.to_local(&self.root).display()
            ),
        }
        .replace(char::is_control, "�")
    }
}

type Folder = Vec<(String, String)>;

fn append_query(query: &mut String, text: &str) {
    query.extend(
        text.chars()
            .filter(|c| !c.is_control())
            .take(128usize.saturating_sub(query.chars().count())),
    );
}

fn folder_path(folder: &Folder) -> String {
    folder
        .iter()
        .map(|(_, name)| name.as_str())
        .collect::<Vec<_>>()
        .join("/")
}

enum Task {
    Qr(Option<Arc<robotou_quark_addon::QrApp>>),
    Open,
    Enroll(setup::Setup),
    List(Folder),
    Delete(Folder, Entry),
    History(Folder, String),
    More(recovery::Cursor, String),
    Preview(Folder, Box<recovery::Backup>),
    Restore(Folder, Vec<recovery::Backup>),
    Login,
    Copy(Entry, Target),
}
enum Response {
    UseQr,
    QrPage(web_qr::Page),
    QrApproved(mpsc::Sender<()>),
    LoginLink(Option<setup::LoginLink>),
    NeedsLogin,
    Setup(Error),
    Listed(Folder, Vec<Entry>),
    Deleted(Entry),
    History(recovery::Page),
    More(recovery::Page),
    Preview(Option<Box<recovery::Original>>),
    Restored(Folder, recovery::Outcome),
    Ready(Staged, Target),
}

struct Worker {
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<Response>>,
    title: &'static str,
    restore_count: usize,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct Picker {
    #[cfg(feature = "quark-sandbox")]
    demo: Option<Box<sandbox::Screen>>,
    qr: Option<web_qr::Login>,
    link: Option<setup::LoginLink>,
    welcome: Option<setup::Welcome>,
    setup: Option<setup::Setup>,
    folder: Folder,
    entries: Vec<Entry>,
    matches: Vec<usize>,
    query: String,
    selected: usize,
    error: Option<Error>,
    confirm: Option<(Entry, Target)>,
    mounting: bool,
    deleting: Option<(Entry, usize)>,
    history: Option<History>,
    attached: Option<(String, bool, bool)>,
    worker: Option<Worker>,
}

impl std::fmt::Debug for Picker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Quark")
            .field("count", &self.entries.len())
            .field("busy", &self.worker.is_some())
            .finish()
    }
}

fn sandbox_selected(text: &str) -> Result<bool> {
    let table = text.parse::<toml::Table>().map_err(|_| Error::Backend)?;
    let Some(addons) = table.get("addons") else {
        return Ok(false);
    };
    let Some(quark) = addons.as_table().ok_or(Error::Backend)?.get("quark") else {
        return Ok(false);
    };
    let Some(value) = quark.as_table().ok_or(Error::Backend)?.get("backend") else {
        return Ok(false);
    };
    match value.as_str() {
        Some("native") => Ok(false),
        Some("sandbox") => Ok(true),
        _ => Err(Error::Backend),
    }
}

impl Picker {
    pub fn open(active: Option<&mount::Mount>) -> Self {
        if let Some(active) = active {
            return Self {
                attached: Some((active.label.clone(), active.ready, active.writable)),
                ..Self::default()
            };
        }
        Self::configured(&crate::persist::user_config_text())
    }

    fn configured(text: &str) -> Self {
        let mut picker = Self::default();
        match sandbox_selected(text) {
            Ok(false) => picker.start(Task::Open),
            #[cfg(feature = "quark-sandbox")]
            Ok(true) => match robotou_core::config::data_dir() {
                Some(dir) => {
                    picker.demo = Some(Box::new(sandbox::Screen::new(dir.join("quark-sandbox"))))
                }
                None => picker.error = Some(Error::Backend),
            },
            #[cfg(not(feature = "quark-sandbox"))]
            Ok(true) => picker.error = Some(Error::Backend),
            Err(error) => picker.error = Some(error),
        }
        picker
    }

    fn start(&mut self, task: Task) {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let restore_count = match &task {
            Task::Restore(_, backups) => backups.len(),
            Task::Delete(..) => 1,
            _ => 0,
        };
        let title = match &task {
            Task::Qr(_) => tr("Requesting Quark login code…"),
            Task::History(..) | Task::More(..) => tr("Finding Quark backups…"),
            Task::Preview(..) => tr("Finding the original Quark folder…"),
            Task::Restore(..) => tr("Restoring in Quark Drive…"),
            Task::Delete(..) => tr("Moving to Robotou-Recovery…"),
            Task::Login | Task::Enroll(_) => tr("Complete Quark sign-in in your browser"),
            Task::List(_) | Task::Open => tr("Loading Quark Drive…"),
            Task::Copy(..) => tr("Downloading from Quark Drive…"),
        };
        self.confirm = None;
        self.mounting = false;
        self.error = None;
        if std::thread::Builder::new()
            .name("quark-drive".into())
            .spawn(move || {
                let interactive = matches!(task, Task::Login | Task::Open | Task::Enroll(_));
                let open = |url: &str| {
                    if stop.load(Ordering::Acquire) {
                        return false;
                    }
                    let launched = !matches!(
                        crate::web_local::launch_app_window(url),
                        crate::web_local::LaunchMode::Unavailable(_)
                    );
                    tx.send(Ok(Response::LoginLink(Some(setup::LoginLink::new(
                        url, launched,
                    )))))
                    .is_ok()
                };
                let work = || {
                    let (mut client, task) = match task {
                        Task::Login if drive::uses_qr() => return Ok(Response::UseQr),
                        Task::Qr(app) => {
                            let client = drive::login_qr(
                                app.as_deref(),
                                &stop,
                                |url, end| {
                                    tx.send(Ok(Response::QrPage(web_qr::Page::new(url, end))))
                                        .is_ok()
                                },
                                || {
                                    // Only the current picker can accept the grant. Dropping
                                    // its worker on refresh also drops any queued acknowledgment.
                                    let (ack, wait) = mpsc::channel();
                                    tx.send(Ok(Response::QrApproved(ack))).is_ok()
                                        && wait.recv_timeout(Duration::from_secs(10)).is_ok()
                                },
                            )?;
                            (client, Task::List(Vec::new()))
                        }
                        Task::Enroll(form) => {
                            let client = drive::enroll(form, &stop, &open)?;
                            let _ = tx.send(Ok(Response::LoginLink(None)));
                            (client, Task::List(Vec::new()))
                        }
                        other => (drive::connect()?, other),
                    };
                    let cli = client.as_mut();
                    let folder = match task {
                        Task::Open => return open_drive(cli, &stop),
                        Task::Qr(_) | Task::Enroll(_) => unreachable!(),
                        Task::Login => {
                            cli.login(&stop, &open)?;
                            let _ = tx.send(Ok(Response::LoginLink(None)));
                            Vec::new()
                        }
                        Task::List(folder) => folder,
                        Task::Delete(folder, item) => {
                            recovery::remove(cli, &stop, &folder, &item)?;
                            return Ok(Response::Deleted(item));
                        }
                        Task::More(cursor, query) => {
                            return cursor
                                .read(cli, &stop, &query, Instant::now() + Duration::from_secs(90))
                                .map(Response::More);
                        }
                        Task::History(folder, query) => {
                            return recovery::history(cli, &stop, &folder, &query)
                                .map(Response::History)
                        }
                        Task::Preview(folder, backup) => {
                            return recovery::original(cli, &stop, &folder, *backup)
                                .map(Response::Preview)
                        }
                        Task::Restore(folder, backups) => {
                            return recovery::restore_selection(cli, &stop, &folder, &backups)
                                .map(|outcome| Response::Restored(folder, outcome))
                        }
                        Task::Copy(entry, target) => {
                            return Ok(Response::Ready(drive::stage(cli, entry, &stop)?, target))
                        }
                    };
                    let id = folder.last().map_or("0", |v| v.0.as_str());
                    let entries =
                        cli.browse(id, &stop, Instant::now() + Duration::from_secs(90))?;
                    Ok(Response::Listed(folder, entries))
                };
                let result = match work() {
                    Err(e @ (Error::Missing | Error::Credentials | Error::InvalidEnv))
                        if interactive =>
                    {
                        Ok(Response::Setup(e))
                    }
                    result => result,
                };
                let _ = tx.send(result);
            })
            .is_err()
        {
            self.error = Some(Error::Local);
        } else {
            self.worker = Some(Worker {
                cancel,
                rx,
                title,
                restore_count,
            });
        }
    }

    fn filter(&mut self) {
        let query = self.query.to_lowercase();
        self.matches = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, item)| item.name.to_lowercase().contains(&query).then_some(index))
            .collect();
        self.selected = 0;
    }

    pub fn paste(&mut self, text: &str) {
        #[cfg(feature = "quark-sandbox")]
        if self.demo.is_some() {
            return;
        }
        if let Some(form) = &mut self.setup {
            form.insert(text.trim_end_matches(['\r', '\n']));
            return;
        }
        if self.welcome.is_some()
            || self.attached.is_some()
            || self.worker.is_some()
            || self.deleting.is_some()
            || self.confirm.is_some()
            || self.error.is_some()
        {
            return;
        }
        if let Some(history) = &mut self.history {
            return history.paste(text);
        }
        append_query(&mut self.query, text);
        self.filter();
    }

    pub fn header(&self) -> String {
        if self.qr_active() {
            return tr("Sign in with a Quark QR code").into();
        }
        #[cfg(feature = "quark-sandbox")]
        if self.demo.is_some() {
            return tr("Local simulation · no real account").into();
        }
        if let Some(form) = &self.setup {
            if form.qr && form.problem.is_none() {
                return tr("Register a QR app").into();
            }
            return form
                .problem
                .unwrap_or_else(|| tr("Set up Quark Drive"))
                .into();
        }
        if let Some(page) = &self.welcome {
            return page
                .notice
                .unwrap_or_else(|| tr("Sign in to Quark Drive"))
                .into();
        }
        if let Some((label, _, _)) = &self.attached {
            return label.clone();
        }
        if let Some((item, _)) = &self.deleting {
            return item.name.clone();
        }
        if let Some((item, _)) = &self.confirm {
            return item.name.clone();
        }
        let folder = folder_path(&self.folder);
        if let Some(history) = &self.history {
            return history.header(&folder);
        }
        format!("/{folder}  {}", self.query)
    }

    pub fn rows(&self) -> Vec<String> {
        if let Some(qr) = &self.qr {
            return qr.rows();
        }
        #[cfg(feature = "quark-sandbox")]
        if let Some(screen) = &self.demo {
            return screen.rows();
        }
        if let Some(form) = &self.setup {
            return form.rows();
        }
        if let Some(page) = &self.welcome {
            return page.rows();
        }
        if let Some((_, ready, writable)) = &self.attached {
            return vec![if *ready && *writable {
                tr("Mounted read-write · F6 to unmount")
            } else if *ready {
                tr("Mounted read-only · F6 to unmount")
            } else {
                tr("Mounting… F6 to cancel")
            }
            .into()];
        }
        if let Some(link) = &self.link {
            return link.rows();
        }
        if let Some(worker) = &self.worker {
            if worker.restore_count > 1 && worker.cancel.load(Ordering::Acquire) {
                return vec![tr("Stopping after the current restore…").into()];
            }
            return vec![worker.title.to_owned()];
        }
        if let Some((entry, _)) = &self.deleting {
            return vec![
                tr("Cancel").into(),
                if entry.dir {
                    tr("Delete folder and all contents")
                } else {
                    tr("Delete file")
                }
                .into(),
                tr("Move to Robotou-Recovery").into(),
            ];
        }
        if let Some(err) = self.error {
            return vec![err.text().into()];
        }
        if let Some(history) = &self.history {
            return history.rows(&self.folder);
        }
        if let Some((_, target)) = &self.confirm {
            if self.mounting {
                return vec![
                    format!("{}  {}", tr("Mount read-only"), target.mount_label()),
                    format!("{}  {}", tr("Mount read-write"), target.mount_label()),
                    tr("Cancel").into(),
                    tr("Writes change Quark. Deletes move items to Robotou-Recovery.").into(),
                ];
            }
            return vec![
                format!("{}  {}", tr("Copy to"), target.label()),
                tr("Cancel").into(),
            ];
        }
        if self.matches.is_empty() {
            return vec![tr("No matching files").into()];
        }
        self.matches
            .iter()
            .map(|i| {
                let e = &self.entries[*i];
                if e.dir {
                    format!("{}/", e.name)
                } else {
                    format!("{}   {} B", e.name, e.size)
                }
            })
            .collect()
    }

    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        #[cfg(feature = "quark-sandbox")]
        if self.demo.is_some() {
            return vec![("Enter", "choose"), ("Esc", "close")];
        }
        if self.error == Some(Error::Backend) {
            return vec![("Esc", "close")];
        }
        if self.setup.is_some() {
            return vec![
                ("Tab", "next field"),
                ("Ctrl+S", "Save and sign in"),
                ("Esc", "back"),
            ];
        }
        if self.qr_active() {
            return vec![("R", "refresh"), ("Ctrl+C", "copy URL"), ("Esc", "cancel")];
        }
        if self.welcome.is_some() {
            return vec![
                ("Enter", "choose"),
                ("Ctrl+L", "Quark sign-in"),
                ("Esc", "close"),
            ];
        }
        if self.attached.is_some() {
            return vec![("F6", "unmount"), ("Enter", "browse"), ("Esc", "close")];
        }
        if self.link.is_some() {
            return vec![("Ctrl+C", "copy URL"), ("Esc", "cancel")];
        }
        if let Some(worker) = &self.worker {
            return match worker.restore_count {
                0 => vec![("Esc", "cancel")],
                1 => vec![],
                _ => vec![("Esc", "stop after current")],
            };
        }
        if self.confirm.is_some() || self.deleting.is_some() {
            return vec![("Enter", "confirm"), ("Esc", "cancel")];
        }
        if self.error.is_some() {
            return vec![
                ("F5", "refresh"),
                ("Ctrl+L", "Quark sign-in"),
                ("Esc", "back"),
            ];
        }
        if let Some(history) = &self.history {
            return history.keys();
        }
        vec![
            ("Enter", "open / copy"),
            ("Ctrl+L", "Quark sign-in"),
            ("Delete", "Move to Robotou-Recovery"),
            ("Ctrl+R", "Quark recovery"),
            ("Ctrl+S", "copy selection"),
            ("F6", "mount folder"),
            ("Backspace", "parent"),
            ("F5", "refresh"),
            ("type", "filter"),
            ("Esc", "close"),
        ]
    }

    pub fn restoring(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.restore_count > 0)
    }

    pub fn cursor(&self) -> usize {
        #[cfg(feature = "quark-sandbox")]
        if let Some(screen) = &self.demo {
            return screen.focus;
        }
        if let Some(form) = &self.setup {
            form.focus
        } else if let Some(page) = &self.welcome {
            page.focus
        } else if self.worker.is_some() || self.error.is_some() {
            0
        } else if let Some(history) = &self.history {
            history.cursor()
        } else {
            self.selected
        }
    }

    pub fn choose(&mut self, at: usize) {
        #[cfg(feature = "quark-sandbox")]
        if let Some(screen) = &mut self.demo {
            return screen.choose(at);
        }
        if let Some(form) = &mut self.setup {
            return form.choose(at);
        }
        if let Some(page) = &mut self.welcome {
            return page.choose(at);
        }
        if self.worker.is_none() && self.error.is_none() {
            if let Some(history) = &mut self.history {
                return history.choose(at);
            }
            let len = if self.deleting.is_some() {
                2
            } else if self.confirm.is_some() {
                if self.mounting {
                    3
                } else {
                    2
                }
            } else {
                self.matches.len()
            };
            self.selected = at.min(len.saturating_sub(1));
        }
    }

    pub(crate) fn can_delete(&self, index: usize) -> bool {
        self.setup.is_none()
            && self.welcome.is_none()
            && self.worker.is_none()
            && self.attached.is_none()
            && self.history.is_none()
            && self.confirm.is_none()
            && self.deleting.is_none()
            && self.error.is_none()
            && index < self.matches.len()
    }

    pub(crate) fn confirming_delete(&self) -> bool {
        self.deleting.is_some()
    }

    // Some(true) activates a button; labels and help text never submit a form.
    pub(crate) fn setup_click(&mut self, row: usize, clicks: u8) -> Option<bool> {
        #[cfg(feature = "quark-sandbox")]
        if let Some(screen) = &mut self.demo {
            return Some(screen.click(row, clicks));
        }
        if let Some(form) = &mut self.setup {
            if clicks == 1 && row <= 3 {
                form.choose(row);
                return Some(row == 3);
            }
            return Some(false);
        }
        let page = self.welcome.as_mut()?;
        if clicks == 1 && row < 3 {
            page.choose(row);
            return Some(true);
        }
        Some(false)
    }

    fn key(&mut self, key: KeyEvent, app: &mut App) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        let once = key.kind == KeyEventKind::Press;
        if self.qr_active() {
            return self.qr_key(key);
        }
        #[cfg(feature = "quark-sandbox")]
        if let Some(screen) = &mut self.demo {
            return screen.key(key);
        }
        if self.error == Some(Error::Backend) {
            return once && key.code == KeyCode::Esc;
        }
        if let Some(form) = &mut self.setup {
            if key.code == KeyCode::Esc {
                if once {
                    self.setup = None;
                }
                return self.welcome.is_none();
            }
            if form.key(key) && app.quark_mount.is_none() {
                self.start_setup();
            }
            return false;
        }
        if let Some(page) = &mut self.welcome {
            use setup::Action;
            match page.key(key) {
                Some(Action::Close) => return true,
                Some(_) if app.quark_mount.is_some() => {
                    app.alert(tr("Unmount Quark Drive before changing accounts."))
                }
                Some(Action::Login) => {
                    self.welcome = None;
                    self.start(Task::Login);
                }
                Some(action @ (Action::Advanced | Action::RegisterQr)) => {
                    if page.problem == Some(Error::InvalidEnv) {
                        page.notice = Some(Error::InvalidEnv.text());
                    } else {
                        let mut form = setup::Setup::new(matches!(action, Action::RegisterQr));
                        form.problem = page
                            .problem
                            .filter(|e| !matches!(e, Error::QrUnavailable | Error::Missing))
                            .map(Error::text);
                        self.setup = Some(form);
                    }
                }
                None => (),
            }
            return false;
        }
        if self.attached.is_some() {
            if !once {
                return false;
            }
            match key.code {
                KeyCode::F(6) => {
                    app.quark_mount = None;
                    app.notify(tr("Quark unmount requested"));
                    return true;
                }
                KeyCode::Enter => {
                    self.attached = None;
                    self.start(Task::List(Vec::new()));
                }
                KeyCode::Esc => return true,
                _ => (),
            }
            return false;
        }
        if self.deleting.is_some() {
            match key.code {
                KeyCode::Up | KeyCode::Home => self.choose(0),
                KeyCode::Down | KeyCode::End => self.choose(1),
                KeyCode::Enter | KeyCode::Esc if once => {
                    let (entry, previous) = self.deleting.take().unwrap();
                    let confirm = key.code == KeyCode::Enter && self.selected == 1;
                    self.selected = previous;
                    if confirm {
                        if app.quark_mount.is_some() {
                            self.error = Some(Error::DeleteMounted);
                        } else {
                            self.start(Task::Delete(self.folder.clone(), entry));
                        }
                    }
                }
                _ => (),
            }
            return false;
        }
        if key.code == KeyCode::Esc && once {
            if let Some(worker) = self.worker.as_ref().filter(|w| w.restore_count > 0) {
                if worker.restore_count > 1 {
                    worker.cancel.store(true, Ordering::Release);
                }
                return false;
            }
            if self.worker.take().is_some() {
                self.link = None;
                return self.entries.is_empty() && self.folder.is_empty();
            }
            if self.confirm.take().is_some() {
                self.mounting = false;
                self.selected = 0;
                return false;
            }
            if self.error.take().is_some() {
                return self.entries.is_empty() && self.folder.is_empty();
            }
            if let Some(history) = &mut self.history {
                if !history.dismiss_preview() && !history.clear_marks() && !history.clear_filter() {
                    self.history = None;
                }
                return false;
            }
            if self.query.is_empty() {
                return true;
            }
            self.query.clear();
            self.filter();
            return false;
        }
        if let Some(link) = &mut self.link {
            if once && robotou_core::keymap::control(&key, 'c') {
                link.copy(&mut robotou_core::clipboard::Clipboard::new());
            }
            return false;
        }
        if self.worker.is_some() {
            return false;
        }
        if self.error.is_some() && self.history.is_some() {
            if key.code == KeyCode::F(5) && once {
                self.load_history(app);
                return false;
            }
            if !robotou_core::keymap::control(&key, 'l') || !once {
                return false;
            }
            self.history = None;
        }
        if self.history.is_some() {
            self.history_key(key, app);
            return false;
        }
        if self.error.is_none()
            && self.confirm.is_none()
            && once
            && robotou_core::keymap::control(&key, 'r')
        {
            self.load_history(app);
        } else if key.code == KeyCode::F(6)
            && once
            && self.confirm.is_none()
            && app.quark_mount.is_some()
        {
            *self = Self::open(app.quark_mount.as_ref());
        } else if key.code == KeyCode::F(5) && once && self.confirm.is_none() {
            self.start(Task::List(self.folder.clone()));
        } else if robotou_core::keymap::control(&key, 'l') && once && self.confirm.is_none() {
            if app.quark_mount.is_some() {
                app.alert(tr("Unmount Quark Drive before changing accounts."));
                return false;
            }
            self.entries.clear();
            self.matches.clear();
            self.folder.clear();
            self.query.clear();
            self.start(Task::Login);
        } else if self.error.is_none() {
            match key.code {
                KeyCode::Up => self.choose(self.selected.saturating_sub(1)),
                KeyCode::Down => self.choose(self.selected.saturating_add(1)),
                KeyCode::Home => self.choose(0),
                KeyCode::End => self.choose(usize::MAX),
                KeyCode::Enter if once && self.confirm.is_some() => {
                    let (entry, target) = self.confirm.take().unwrap();
                    if self.selected == 0 || (self.mounting && self.selected == 1) {
                        if Target::current(app).as_ref() == Ok(&target) {
                            if self.mounting {
                                match mount::Mount::start(app, entry, target, self.selected == 1) {
                                    Ok(active) => {
                                        app.quark_mount = Some(active);
                                        *self = Self::open(app.quark_mount.as_ref());
                                    }
                                    Err(err) => self.error = Some(err),
                                }
                            } else {
                                self.start(Task::Copy(entry, target))
                            }
                        } else {
                            self.error = Some(Error::Destination)
                        }
                    }
                    self.selected = 0;
                }
                _ if self.confirm.is_some() => (),
                KeyCode::Delete
                    if once && key.modifiers.is_empty() && self.can_delete(self.selected) =>
                {
                    let entry = &self.entries[self.matches[self.selected]];
                    if app.quark_mount.is_some() {
                        self.error = Some(Error::DeleteMounted);
                    } else if !recovery::deletable(&self.folder, entry) {
                        self.error = Some(Error::RecoveryFolder);
                    } else {
                        self.deleting = Some((entry.clone(), self.selected));
                        self.selected = 0;
                    }
                }
                KeyCode::Backspace if !self.query.is_empty() => {
                    self.query.pop();
                    self.filter()
                }
                KeyCode::Backspace if once && !self.folder.is_empty() => {
                    let mut parent = self.folder.clone();
                    parent.pop();
                    self.start(Task::List(parent));
                }
                _ if once
                    && (matches!(key.code, KeyCode::Enter | KeyCode::F(6))
                        || robotou_core::keymap::control(&key, 's')) =>
                {
                    if let Some(index) = self.matches.get(self.selected) {
                        let item = self.entries[*index].clone();
                        if !item.dir && key.code == KeyCode::F(6) {
                            self.error = Some(Error::Folder);
                        } else if item.dir && key.code == KeyCode::Enter {
                            let mut folder = self.folder.clone();
                            folder.push((item.id, item.name));
                            self.start(Task::List(folder));
                        } else {
                            match Target::current(app) {
                                Ok(target) => {
                                    self.mounting = key.code == KeyCode::F(6);
                                    self.confirm = Some((item, target));
                                    self.selected = 0
                                }
                                Err(err) => self.error = Some(err),
                            }
                        }
                    }
                }
                _ if robotou_core::keymap::control(&key, 'u') => {
                    self.query.clear();
                    self.filter()
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
                {
                    self.paste(&ch.to_string())
                }
                _ => (),
            }
        }
        false
    }
}

// Only a user opening the picker can start OAuth. Never retry a mutation,
// refresh, mount or failed login by launching a browser.
fn open_drive(client: &dyn Drive, stop: &AtomicBool) -> Result<Response> {
    match client.browse("0", stop, Instant::now() + Duration::from_secs(90)) {
        Err(Error::SignIn) if !stop.load(Ordering::Acquire) => Ok(Response::NeedsLogin),
        listed => Ok(Response::Listed(Vec::new(), listed?)),
    }
}

impl Picker {
    fn start_setup(&mut self) {
        if let Some(form) = self.setup.take() {
            self.welcome = None;
            if form.qr {
                match robotou_quark_addon::QrApp::new(
                    form.id,
                    form.secret.to_string(),
                    form.signing,
                ) {
                    Ok(app) => self.start_qr(Some(Arc::new(app))),
                    Err(_) => self.error = Some(Error::Credentials),
                }
            } else {
                self.start(Task::Enroll(form));
            }
        }
    }
}

impl App {
    pub(crate) fn handle_quark_key(&mut self, key: KeyEvent) {
        if !matches!(self.mode, Mode::Quark(_)) {
            return;
        }
        let Mode::Quark(mut state) = std::mem::take(&mut self.mode) else {
            unreachable!()
        };
        if !state.key(key, self) {
            self.mode = Mode::Quark(state)
        }
        self.overlay_scrollbar_content.changed();
    }

    pub(crate) fn poll_quark_mount(&mut self) -> bool {
        let Some(mut active) = self.quark_mount.take() else {
            return false;
        };
        let event = active.poll(self);
        if event.is_ok() {
            self.quark_mount = Some(active);
        }
        if let Ok(Some(mount::Event::Failed(path))) = &event {
            let mut warning = Error::Write.text().to_owned();
            if let Some(path) = path {
                warning.push_str(&format!("  {}  {}", tr("Local draft"), path.display()));
            }
            self.alert(warning);
            return true;
        }
        if matches!(event, Ok(None)) {
            return false;
        }
        self.overlay_scrollbar_content.changed();
        if let Mode::Quark(state) = &mut self.mode {
            if state.attached.is_some() {
                match event {
                    Err(error) => {
                        state.attached = None;
                        state.error = Some(error);
                    }
                    Ok(_) => **state = Picker::open(self.quark_mount.as_ref()),
                }
                return true;
            }
        }
        self.notify(
            event
                .err()
                .map_or_else(|| tr("Quark Drive mounted"), Error::text)
                .to_owned(),
        );
        true
    }

    pub(crate) fn poll_quark(&mut self) -> bool {
        let Mode::Quark(state) = &mut self.mode else {
            return false;
        };
        #[cfg(feature = "quark-sandbox")]
        if let Some(screen) = &mut state.demo {
            let changed = screen.poll();
            if changed {
                self.overlay_scrollbar_content.changed();
            }
            return changed;
        }
        if state
            .qr
            .as_ref()
            .and_then(|q| q.page.as_ref())
            .is_some_and(web_qr::Page::expired)
        {
            let qr = state.qr.as_mut().unwrap();
            qr.page = None;
            qr.error = Some(Error::QrExpired);
            state.worker = None;
            return true;
        }
        let Some(worker) = &mut state.worker else {
            return false;
        };
        let result = match worker.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(Error::Command),
        };
        self.overlay_scrollbar_content.changed();
        if let Ok(Response::QrPage(page)) = result {
            if let Some(qr) = state.qr.as_mut() {
                qr.page = Some(page);
            }
            return true;
        }
        if let Ok(Response::QrApproved(ack)) = result {
            if state.qr.is_none() {
                return false;
            }
            let _ = ack.send(());
            state.qr = None;
            worker.title = tr("Loading Quark Drive…");
            return true;
        }
        if let Ok(Response::LoginLink(link)) = result {
            if link.is_none() {
                worker.title = tr("Loading Quark Drive…");
            }
            state.link = link;
            return true;
        }
        state.link = None;
        state.worker = None;
        match result {
            Ok(Response::QrPage(_) | Response::QrApproved(_) | Response::LoginLink(_)) => {
                unreachable!()
            }
            Ok(Response::UseQr) => state.start_qr(None),
            Err(Error::Missing) if state.qr_active() => {
                state.qr = None;
                state.welcome = Some(setup::Welcome {
                    problem: Some(Error::QrUnavailable),
                    ..Default::default()
                });
            }
            Err(e) if state.qr_active() => {
                let qr = state.qr.as_mut().unwrap();
                qr.page = None;
                qr.error = Some(e);
            }
            Ok(Response::NeedsLogin) if self.quark_mount.is_none() => state.start(Task::Login),
            Ok(Response::NeedsLogin) => state.error = Some(Error::SignIn),
            Ok(Response::Setup(error)) if self.quark_mount.is_none() => {
                state.welcome = Some(setup::Welcome {
                    problem: Some(error),
                    ..Default::default()
                });
            }
            Ok(Response::Setup(err)) | Err(err) => state.error = Some(err),
            Ok(Response::History(page)) => match &mut state.history {
                Some(history) => history.refresh(page),
                None => state.history = Some(History::new(page)),
            },
            Ok(Response::More(page)) => {
                if let Some(history) = &mut state.history {
                    history.append(page);
                }
            }
            Ok(Response::Preview(original)) => {
                if let Some(history) = &mut state.history {
                    history.preview(original);
                }
            }
            Ok(Response::Restored(folder, outcome)) => {
                let here = state.folder == folder;
                let count = outcome.restored.len();
                state.error = outcome.error;
                if count == 0 {
                    return true;
                }
                if state
                    .history
                    .as_mut()
                    .is_some_and(|history| history.completed(&outcome.restored, here))
                {
                    state.history = None;
                }
                let path = folder_path(&folder);
                let message = if count == 1 {
                    format!(
                        "{}  /{path}/{}",
                        tr("Restored in Quark Drive"),
                        outcome.restored[0].name
                    )
                } else {
                    format!("{} ({count})  /{path}", tr("Restored in Quark Drive"))
                };
                if here {
                    state.entries.retain(|e| {
                        !outcome
                            .restored
                            .iter()
                            .any(|item| e.id == item.id || e.name == item.name)
                    });
                    state.entries.splice(..0, outcome.restored);
                    state.filter();
                }
                self.notify(message);
            }
            Ok(Response::Deleted(item)) => {
                let cursor = state.selected;
                state.entries.retain(|v| v.id != item.id);
                state.filter();
                state.choose(cursor);
                self.notify(tr("Moved to Robotou-Recovery. Press Ctrl+R to restore."));
            }
            Ok(Response::Listed(folder, entries)) => {
                state.folder = folder;
                state.entries = entries;
                state.query.clear();
                state.filter();
            }
            Ok(Response::Ready(staged, target)) => {
                self.mode = Mode::Normal;
                if Target::current(self).as_ref() != Ok(&target) {
                    self.notify(Error::Destination.text().to_owned());
                } else {
                    self.import_staged(staged.temp, staged.source, target.folder);
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests;
