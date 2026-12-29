//! Quark Drive browser and recovery. The backend runs only on the client. Local and SSH
//! copies use the Files pane's existing transfer and collision handling.
mod drive;
mod editor;
pub(crate) mod files;
mod history;
mod local;
mod organize;
mod web_qr;
pub(crate) mod workspace;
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
    Busy,
    Text,
    Name,
    WebSetup,
    WebLogin,
    WebRequest,
    QrExpired,
    Protocol,
    Command,
    Limit,
    Local,
    Changed,
    Interrupted,
    Destination,
    Mount,
    MountHelper,
    MountVersion,
    MountLegacyPath,
    MountLegacyPython,
    MountDevice,
    MountRoot,
    MountPath,
    MountData,
    MountBusy,
    MountSession,
    MountDisconnected,
    MountInvisible,
    Folder,
    Write,
    RecoveryFolder,
    Mounted,
    DeleteMounted,
    Exists,
    MoveTarget,
    WorkspaceMounted,
}

impl Error {
    fn text(self) -> &'static str {
        match self {
            Self::Busy => tr("The other host is still writing this file."),
            Self::Text => tr("Not UTF-8 text. Use Ctrl+S in the list to copy the file."),
            Self::Name => tr("Choose a valid Quark file or folder name."),
            Self::WebSetup => tr("Quark requires Python 3 and python3-requests."),
            Self::WebLogin => tr("Open Quark Drive to scan a new sign-in code."),
            Self::WebRequest => tr("Quark WebAPI failed. Check the connection and press F5."),
            Self::QrExpired => tr("Code expired. Reopen Quark Drive to try again."),
            Self::Command => tr("Quark plugin stopped. Reopen Quark Drive."),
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
            Self::Exists => tr("The destination already has an item with this name."),
            Self::WorkspaceMounted => {
                tr("Turn off the .drive mount before changing its root folder.")
            }
            Self::MoveTarget => tr("Choose a different folder outside the item being moved."),
            Self::Mount => tr("Mount failed. Check Linux FUSE, SSH and the helper version."),
            Self::MountHelper => tr("No workspace helper response. Check the connection and Robotou version on the mount host."),
            Self::MountVersion => tr("Install a matching Robotou with .drive support on the SSH host (linux.13 or later)."),
            Self::MountLegacyPath => tr("The older SSH helper needs an unused .drive name. Existing paths were left untouched."),
            Self::MountLegacyPython => tr("The older SSH helper needs /usr/bin/python3. Alternatively, update Robotou on the host."),
            Self::MountDevice => tr("Cannot open /dev/fuse. Check FUSE access on the mount host."),
            Self::MountRoot => tr("Open the real workspace path. Its root must be a directory without write access for everyone."),
            Self::MountPath => tr("Check workspace write access. Use an empty .drive owned by you, mode 0700, without symlinks."),
            Self::MountData => tr(".drive is not empty. Your files were left untouched."),
            Self::MountBusy => tr(".drive is already mounted or in use. Close the other mount first."),
            Self::MountSession => tr("FUSE did not start. Check fusermount3 and mount permissions on the host."),
            Self::MountDisconnected => tr("The workspace mount disconnected."),
            Self::MountInvisible => tr("The workspace cannot access .drive. Check the workspace path and permissions."),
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

    fn can_share(&self) -> bool {
        cfg!(target_os = "linux") && self.remote.as_ref().is_some_and(|h| !h.windows)
    }

    fn mount_label(&self, shared: bool) -> String {
        let host = self.remote.as_ref().map_or_else(
            || tr("Local").to_owned(),
            |h| format!("SSH · {}", h.destination),
        );
        let both = if shared {
            format!("{} + ", tr("Local"))
        } else {
            String::new()
        };
        format!("{both}{host} · {}", mount::LOCATION)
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
    LocalList(PathBuf, bool),
    Upload(Folder, PathBuf),
    Download(Entry, PathBuf),
    Qr(Option<String>),
    Path(String),
    Edit(Entry),
    Save(Folder, String, Option<Entry>, String),
    Organize(Folder, Option<Entry>, String),
    List(Folder),
    Delete(Folder, Entry),
    History(Folder, String),
    More(recovery::Cursor, String),
    Preview(Folder, Box<recovery::Backup>),
    Restore(Folder, Vec<recovery::Backup>),
    Copy(Entry, Target),
    Move(organize::Clip, Folder),
}
enum Response {
    LocalList(PathBuf, Option<Vec<String>>),
    Progress(u64, u64),
    Downloaded(PathBuf),
    Moved(organize::Clip, Folder, Entry),
    QrPage(web_qr::Page),
    QrApproved(mpsc::Sender<()>),
    NeedsLogin(Option<String>),
    Listed(Folder, Vec<Entry>),
    Deleted(Entry),
    Document(Option<(Folder, Vec<Entry>)>, Entry, String),
    Saved(Option<Entry>, Entry),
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
    qr: Option<web_qr::Login>,
    folder: Folder,
    entries: Vec<Entry>,
    matches: Vec<usize>,
    query: String,
    selected: usize,
    error: Option<Error>,
    confirm: Option<(Entry, Target)>,
    mounting: bool,
    local: Option<local::Local>,
    progress: Option<(u64, u64)>,
    workspace: Option<workspace::Prompt>,
    filtering: bool,
    document: Option<Box<editor::Document>>,
    naming: Option<editor::Naming>,
    deleting: Option<(Entry, usize)>,
    history: Option<History>,
    attached: Option<(String, bool, mount::Mode)>,
    worker: Option<Worker>,
    actions: Option<usize>,
    clip: Option<organize::Clip>,
    move_to: Option<(Folder, usize)>,
}

impl std::fmt::Debug for Picker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Quark")
            .field("count", &self.entries.len())
            .field("busy", &self.worker.is_some())
            .finish()
    }
}

impl Picker {
    pub fn open(active: Option<&mount::Mount>) -> Self {
        if let Some(active) = active {
            return Self {
                attached: Some((active.label.clone(), active.ready, active.mode)),
                ..Default::default()
            };
        }
        let mut picker = Self::default();
        picker.start(Task::List(Vec::new()));
        picker
    }

    pub(crate) fn path(path: String) -> Self {
        let mut picker = Self::default();
        picker.start(Task::Path(path));
        picker
    }

    fn start(&mut self, task: Task) {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let restore_count = match &task {
            Task::Restore(_, backups) => backups.len(),
            Task::Delete(..) | Task::Save(..) | Task::Organize(..) | Task::Move(..) => 1,
            _ => 0,
        };
        self.progress = None;
        let title = match &task {
            Task::LocalList(..) => tr("Reading local files…"),
            Task::Upload(..) => tr("Uploading to Quark Drive…"),
            Task::Download(..) => tr("Downloading from Quark Drive…"),
            Task::Qr(_) => tr("Requesting Quark login code…"),
            Task::History(..) | Task::More(..) => tr("Finding Quark backups…"),
            Task::Preview(..) => tr("Finding the original Quark folder…"),
            Task::Restore(..) => tr("Restoring in Quark Drive…"),
            Task::Delete(..) => tr("Moving to Robotou-Recovery…"),
            Task::Move(..) => tr("Moving in Quark Drive…"),
            Task::List(_) => tr("Loading Quark Drive…"),
            Task::Save(..) | Task::Organize(..) => tr("Saving to Quark Drive…"),
            Task::Path(..) | Task::Edit(..) | Task::Copy(..) => tr("Downloading from Quark Drive…"),
        };
        self.confirm = None;
        self.mounting = false;
        self.error = None;
        if std::thread::Builder::new()
            .name("quark-drive".into())
            .spawn(move || {
                // Only replay a path lookup or a listing after sign-in. A cloud
                // mutation is never retried implicitly, even on session expiry.
                let resume = match &task {
                    Task::Path(path) => Some(Some(path.clone())),
                    Task::List(_) => Some(None),
                    _ => None,
                };
                let work = || {
                    let task = if let Task::Qr(path) = task {
                        let pages = tx.clone();
                        let approval = tx.clone();
                        robotou_quark_addon::Client::local()?.login(
                            &stop,
                            move |url| {
                                pages
                                    .send(Ok(Response::QrPage(web_qr::Page::new(
                                        url,
                                        Instant::now() + Duration::from_secs(300),
                                    ))))
                                    .is_ok()
                            },
                            move || {
                                let (ack, wait) = mpsc::channel();
                                approval.send(Ok(Response::QrApproved(ack))).is_ok()
                                    && wait.recv_timeout(Duration::from_secs(10)).is_ok()
                            },
                        )?;
                        path.map_or_else(|| Task::List(Vec::new()), Task::Path)
                    } else {
                        task
                    };
                    if let Task::LocalList(path, folders) = task {
                        return local::list(path, folders, &stop);
                    }
                    let progress = tx.clone();
                    let client = robotou_quark_addon::Client::local()?.with_upload_progress(
                        move |done, total| {
                            let _ = progress.send(Ok(Response::Progress(done, total)));
                        },
                    );
                    let cli = &client;
                    let folder = match task {
                        Task::Qr(_) | Task::LocalList(..) => unreachable!(),
                        Task::Upload(folder, path) => {
                            let item = recovery::upload(cli, &stop, &folder, &path)?;
                            return Ok(Response::Saved(None, item));
                        }
                        Task::Download(entry, path) => {
                            local::download(cli, entry, &path, &stop)?;
                            return Ok(Response::Downloaded(path));
                        }
                        Task::List(folder) => folder,
                        Task::Path(path) => {
                            let (folder, item) = files::resolve(cli, &path, &stop)?;
                            if let Some(item) = item {
                                let text = files::text(cli, &item, &stop)?;
                                let id = folder.last().map_or("0", |v| v.0.as_str());
                                let entries = cli.browse(
                                    id,
                                    &stop,
                                    Instant::now() + Duration::from_secs(90),
                                )?;
                                return Ok(Response::Document(Some((folder, entries)), item, text));
                            }
                            folder
                        }
                        Task::Edit(item) => {
                            let text = files::text(cli, &item, &stop)?;
                            return Ok(Response::Document(None, item, text));
                        }
                        Task::Save(folder, name, old, text) => {
                            let item = recovery::save(
                                cli,
                                &stop,
                                &folder,
                                &name,
                                old.as_ref(),
                                text.as_bytes(),
                            )?;
                            return Ok(Response::Saved(old, item));
                        }
                        Task::Organize(folder, old, name) => {
                            let item =
                                recovery::organize(cli, &stop, &folder, old.as_ref(), &name)?;
                            return Ok(Response::Saved(old, item));
                        }
                        Task::Move(clip, to) => {
                            let item =
                                recovery::relocate(cli, &stop, &clip.from, &clip.entry, &to)?;
                            return Ok(Response::Moved(clip, to, item));
                        }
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
                let result = match (work(), resume) {
                    (Err(Error::WebLogin), Some(path)) => Ok(Response::NeedsLogin(path)),
                    (result, _) => result,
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
        if self.worker.is_some() || self.error.is_some() || self.actions.is_some() {
            return;
        }
        if let Some(local) = &mut self.local {
            return local.paste(text);
        }
        if self.workspace.is_some() {
            return;
        }
        if let Some(doc) = &mut self.document {
            return doc.paste(text);
        }
        if let Some(form) = &mut self.naming {
            return append_query(&mut form.value, text);
        }
        if self.qr_active()
            || self.attached.is_some()
            || self.worker.is_some()
            || self.deleting.is_some()
            || self.move_to.is_some()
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
        if let Some(local) = &self.local {
            return local.header();
        }
        if let Some(prompt) = &self.workspace {
            return prompt.header();
        }
        if let Some(previous) = self.actions {
            return self
                .matches
                .get(previous)
                .map(|i| self.entries[*i].name.clone())
                .unwrap_or_else(|| tr("Quark Drive").to_owned());
        }
        if self.qr_active() {
            return tr("Sign in with a Quark QR code").into();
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
        if let (Some(_), Some(clip)) = (&self.move_to, &self.clip) {
            return format!("{}  {}", tr("Move"), clip.entry.name);
        }
        if let Some(form) = &self.naming {
            return format!("{}  {}", tr("Name"), form.value);
        }
        let folder = folder_path(&self.folder);
        if let Some(history) = &self.history {
            return history.header(&folder);
        }
        if self.filtering {
            return format!("{}  /{folder}  {}", tr("filter"), self.query);
        }
        match &self.clip {
            Some(clip) => format!(
                "/{folder}  {}  [{}: {}]",
                self.query,
                tr("Cut"),
                clip.entry.name
            ),
            None => format!("/{folder}  {}", self.query),
        }
    }

    pub fn rows(&self) -> Vec<String> {
        if self.actions.is_some() {
            return self.action_rows();
        }
        if let Some(qr) = &self.qr {
            return qr.rows();
        }
        if let Some((_, ready, mode)) = &self.attached {
            let status = match (*ready, mode) {
                (false, _) => tr("Mounting… F6 to cancel"),
                (true, mount::Mode::Read) => tr("Mounted read-only · F6 to unmount"),
                (true, mount::Mode::Write) => tr("Mounted read-write · F6 to unmount"),
                (true, mount::Mode::SharedWrite) => tr("Shared read-write · F6 to unmount both"),
                (true, mount::Mode::Shared) => tr("Shared read-only · F6 to unmount both"),
            };
            return vec![status.into()];
        }
        if let Some(worker) = &self.worker {
            if worker.restore_count > 1 && worker.cancel.load(Ordering::Acquire) {
                return vec![tr("Stopping after the current restore…").into()];
            }
            let mut rows = vec![worker.title.to_owned()];
            if let Some((done, total)) = self.progress {
                rows.push(format!("{done} / {total} B"));
            }
            if self.document.is_some() && worker.cancel.load(Ordering::Acquire) {
                rows.push(tr("Stopping upload…").into());
            }
            return rows;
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
        if let Some(local) = &self.local {
            return local.rows(&self.folder);
        }
        if let Some(prompt) = &self.workspace {
            return prompt.rows();
        }
        if let Some(rows) = self.move_rows() {
            return rows;
        }
        if let Some(form) = &self.naming {
            return if form.old.is_some() {
                vec![tr("Rename").into(), tr("Cancel").into()]
            } else {
                vec![
                    tr("New file…").into(),
                    tr("New folder…").into(),
                    tr("Cancel").into(),
                ]
            };
        }
        if let Some(history) = &self.history {
            return history.rows(&self.folder);
        }
        if let Some((_, target)) = &self.confirm {
            if self.mounting {
                let mut rows = mount::Mode::choices(target.can_share())
                    .iter()
                    .map(|&mode| {
                        let title = match mode {
                            mount::Mode::Read => tr("Mount read-only"),
                            mount::Mode::Write => tr("Mount read-write"),
                            mount::Mode::Shared => tr("Share read-only"),
                            mount::Mode::SharedWrite => tr("Share read-write"),
                        };
                        format!("{title}  {}", target.mount_label(mode.shared()))
                    })
                    .collect::<Vec<_>>();
                rows.push(tr("Cancel").into());
                {
                    rows.push(
                        tr("Writes change Quark. Deletes move items to Robotou-Recovery.").into(),
                    );
                }
                return rows;
            }
            return vec![
                format!("{}  {}", tr("Copy to"), target.label()),
                tr("Cancel").into(),
            ];
        }
        if self.matches.is_empty() {
            if self.query.is_empty() {
                return vec![tr("Empty folder · u to upload · n to create").into()];
            }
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

    /// Draw and hit-test the same buttons along the popup's bottom border.
    pub(crate) fn toolbar(
        &self,
        area: ratatui::layout::Rect,
    ) -> Vec<(ratatui::layout::Rect, String, KeyEvent)> {
        use unicode_width::UnicodeWidthStr;
        let mut buttons = Vec::new();
        if area.height < 4 {
            return buttons;
        }
        let mut x = area.x + 1;
        let mut add = |label: &str, key: KeyEvent| {
            let text = format!(" {} ", tr(label));
            let width = text.width() as u16;
            if x.saturating_add(width) < area.right() {
                buttons.push((
                    ratatui::layout::Rect::new(x, area.bottom() - 1, width, 1),
                    text,
                    key,
                ));
                x += width + 1;
            }
        };
        if self.browsing() {
            if !self.filtering && self.query.is_empty() {
                add("Upload", KeyCode::Char('u').into());
                if !self.matches.is_empty() {
                    add("Download", KeyCode::Char('d').into());
                }
            }
            add(
                "Actions",
                KeyEvent::new(KeyCode::F(10), KeyModifiers::SHIFT),
            );
            add("Workspace mount", KeyCode::F(8).into());
        } else if self.error.is_some() || (self.local.is_some() && self.worker.is_none()) {
            add("Back", KeyCode::Esc.into());
        } else if self.local.is_some() || self.document.is_some() && self.worker.is_some() {
            add("Cancel", KeyCode::Esc.into());
        }
        buttons
    }

    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.actions.is_some() {
            return vec![("Enter", "confirm"), ("Esc", "cancel")];
        }
        if self.qr_active() {
            return vec![("Esc", "cancel")];
        }
        if self.attached.is_some() {
            return vec![("F6", "unmount"), ("Enter", "browse"), ("Esc", "close")];
        }
        if self.worker.is_some() && self.document.is_some() {
            return vec![("Esc", "cancel")];
        }
        if let Some(worker) = &self.worker {
            return match worker.restore_count {
                0 => vec![("Esc", "cancel")],
                1 => vec![],
                _ => vec![("Esc", "stop after current")],
            };
        }
        if self.confirm.is_some() || self.deleting.is_some() || self.move_to.is_some() {
            return vec![("Enter", "confirm"), ("Esc", "cancel")];
        }
        if self.error.is_some() {
            if self.document.is_some() || self.naming.is_some() || self.local.is_some() {
                return vec![("Esc", "back")];
            }
            return vec![("F5", "refresh"), ("Esc", "back")];
        }
        if self.workspace.is_some() || self.local.as_ref().is_some_and(local::Local::confirming) {
            return vec![("Enter", "confirm"), ("Esc", "cancel")];
        }
        if self.local.is_some() {
            return vec![
                ("Enter", "open"),
                ("Backspace", "parent"),
                ("F5", "refresh"),
                ("Esc", "back"),
            ];
        }
        if let Some(history) = &self.history {
            return history.keys();
        }
        if let Some(doc) = &self.document {
            return doc.keys();
        }
        if self.naming.is_some() {
            return vec![("Tab", "choose"), ("Enter", "confirm"), ("Esc", "cancel")];
        }
        if self.filtering || !self.query.is_empty() {
            return vec![
                ("Enter", "open"),
                ("Shift+F10", "Folder actions"),
                ("Esc", "clear"),
            ];
        }
        let mut keys = vec![
            ("u", "upload"),
            ("d", "download"),
            ("F8", "Workspace mount"),
            ("Enter", "open"),
            ("Ctrl+F", "filter"),
            ("n", "New file…"),
            ("F7", "New folder…"),
            ("Shift+F10", "Folder actions"),
            ("F2", "Rename"),
            ("Ctrl+X", "Cut for move"),
        ];
        if self.clip.is_some() {
            keys.push(("Ctrl+V", "Move here"));
        }
        keys.extend([
            ("Ctrl+S", "copy selection"),
            ("F6", "mount folder"),
            ("Delete", "Move to Robotou-Recovery"),
            ("Ctrl+R", "Quark recovery"),
            ("Backspace", "parent"),
            ("F5", "refresh"),
            ("type", "filter"),
            (
                "Esc",
                if self.clip.is_some() && self.query.is_empty() {
                    "cancel move"
                } else {
                    "close"
                },
            ),
        ]);
        keys
    }

    pub fn restoring(&self) -> bool {
        self.document.is_some() || self.worker.as_ref().is_some_and(|w| w.restore_count > 0)
    }

    pub fn cursor(&self) -> usize {
        if self.actions.is_some() || self.move_to.is_some() {
            return self.selected;
        }
        if self.worker.is_some() || self.error.is_some() {
            0
        } else if let Some(local) = &self.local {
            local.selected
        } else if let Some(prompt) = &self.workspace {
            prompt.selected
        } else if let Some(history) = &self.history {
            history.cursor()
        } else if let Some(form) = &self.naming {
            usize::from(form.folder)
        } else {
            self.selected
        }
    }

    pub fn choose(&mut self, at: usize) {
        if self.actions.is_some() {
            self.selected = at.min(self.actions().len().saturating_sub(1));
            return;
        }
        if self.worker.is_none() && self.error.is_none() {
            if let Some(local) = &mut self.local {
                return local.choose(at);
            }
            if let Some(prompt) = &mut self.workspace {
                prompt.selected = at.min(1);
                return;
            }
            if let Some(history) = &mut self.history {
                return history.choose(at);
            }
            let len = if self.deleting.is_some() || self.move_to.is_some() {
                2
            } else if let Some((_, target)) = &self.confirm {
                if self.mounting {
                    mount::Mode::choices(target.can_share()).len() + 1
                } else {
                    2
                }
            } else {
                self.matches.len()
            };
            self.selected = at.min(len.saturating_sub(1));
        }
    }

    fn can_delete(&self, index: usize) -> bool {
        self.browsing() && index < self.matches.len()
    }

    pub(crate) fn confirming_delete(&self) -> bool {
        self.deleting.is_some()
    }

    // Some(true) activates a button; labels and help text never submit a form.
    pub(crate) fn setup_click(&mut self, row: usize, clicks: u8) -> Option<bool> {
        if self.actions.is_some() {
            if clicks != 1 || row >= self.actions().len() {
                return Some(false);
            }
            self.choose(row);
            return Some(true);
        }
        if self.local.is_some() || self.workspace.is_some() {
            if clicks != 1
                || self.worker.is_some()
                || self.error.is_some()
                || (self.workspace.is_some()
                    || self.local.as_ref().is_some_and(local::Local::confirming))
                    && row > 1
            {
                return Some(false);
            }
            self.choose(row);
            return Some(true);
        }
        if self.move_to.is_some() && self.error.is_none() && self.worker.is_none() {
            if clicks != 1 || row > 1 {
                return Some(false);
            }
            self.choose(row);
            return Some(true);
        }
        if let Some((_, target)) = &self.confirm {
            let cancel = if self.mounting {
                mount::Mode::choices(target.can_share()).len()
            } else {
                1
            };
            if clicks != 1 || row > cancel {
                return Some(false);
            }
            self.choose(row);
            return Some(true);
        }
        if let Some(form) = &mut self.naming {
            if clicks != 1 || self.worker.is_some() || self.error.is_some() {
                return Some(false);
            }
            let cancel = if form.old.is_some() { 1 } else { 2 };
            if row == cancel {
                self.naming = None;
                return Some(false);
            }
            form.folder = row == 1;
            return Some(true);
        }
        None
    }

    fn key(&mut self, key: KeyEvent, app: &mut App) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        let once = key.kind == KeyEventKind::Press;
        if self.actions.is_some() {
            if let Some(action) = self.action_key(key) {
                if let KeyCode::Char(c @ ('u' | 'd')) = action.code {
                    self.local_action(c);
                    return false;
                }
                return self.key(action, app);
            }
            return false;
        }
        if self.local.is_some() {
            self.local_key(key);
            return false;
        }
        if self.workspace.is_some() {
            self.workspace_key(key, app);
            return false;
        }
        if self.qr_active() {
            return self.qr_key(key);
        }
        if (self.document.is_some() || self.naming.is_some()) && self.worker.is_none() {
            if self.error.is_some() {
                if once && key.code == KeyCode::Esc {
                    self.error = None;
                }
            } else if self.document.is_some() {
                self.document_key(key);
            } else if self
                .naming
                .as_ref()
                .and_then(|f| f.old.as_ref())
                .is_some_and(|e| app.quark_workspace.protects(&self.folder, e))
                && (key.code == KeyCode::Enter || robotou_core::keymap::control(&key, 's'))
            {
                self.error = Some(Error::WorkspaceMounted);
            } else {
                self.name_key(key);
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
                        if let Some(error) = organize::mount_blocks(app, &self.folder, &entry, true)
                        {
                            self.error = Some(error);
                        } else {
                            self.start(Task::Delete(self.folder.clone(), entry));
                        }
                    }
                }
                _ => (),
            }
            return false;
        }
        if self.move_to.is_some() && self.worker.is_none() && self.error.is_none() {
            self.move_key(key, app);
            return false;
        }
        if key.code == KeyCode::Esc && once {
            if let Some(worker) = self.worker.as_ref().filter(|w| w.restore_count > 0) {
                if worker.restore_count > 1 || self.document.is_some() {
                    worker.cancel.store(true, Ordering::Release);
                }
                return false;
            }
            if self.worker.take().is_some() {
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
            if self.filtering {
                self.filtering = false;
                self.query.clear();
                self.filter();
                return false;
            }
            if self.query.is_empty() {
                // First Esc drops a pending cut, the next one closes.
                return self.clip.take().is_none();
            }
            self.query.clear();
            self.filter();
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
            return false;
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
            app.quark_workspace.refresh_mount();
            self.start(Task::List(self.folder.clone()));
        } else if self.error.is_none() {
            match key.code {
                KeyCode::Up => self.choose(self.selected.saturating_sub(1)),
                KeyCode::Down => self.choose(self.selected.saturating_add(1)),
                KeyCode::Home => self.choose(0),
                KeyCode::End => self.choose(usize::MAX),
                KeyCode::Enter if once && self.confirm.is_some() => {
                    let (entry, target) = self.confirm.take().unwrap();
                    let mounting = std::mem::take(&mut self.mounting);
                    let mode = mount::Mode::choices(target.can_share())
                        .get(self.selected)
                        .copied();
                    if (mounting && mode.is_some()) || (!mounting && self.selected == 0) {
                        if Target::current(app).as_ref() != Ok(&target) {
                            self.error = Some(Error::Destination);
                        } else if !mounting {
                            self.start(Task::Copy(entry, target));
                        } else if let Some(mode) = mode {
                            match mount::Mount::start(app, entry, target, mode) {
                                Ok(active) => {
                                    app.quark_mount = Some(active);
                                    *self = Self::open(app.quark_mount.as_ref());
                                }
                                Err(err) => self.error = Some(err),
                            }
                        }
                    }
                    self.selected = 0;
                }
                _ if self.confirm.is_some() => (),
                _ if once && robotou_core::keymap::control(&key, 'f') => self.filtering = true,
                KeyCode::Char(c @ ('u' | 'd'))
                    if once
                        && key.modifiers.is_empty()
                        && !self.filtering
                        && self.query.is_empty() =>
                {
                    self.local_action(c)
                }
                KeyCode::F(8) if once && key.modifiers.is_empty() => self.workspace_prompt(app),
                KeyCode::F(10) if once && key.modifiers == KeyModifiers::SHIFT => {
                    self.open_actions(self.selected)
                }
                KeyCode::F(7) if once && key.modifiers.is_empty() => self.new_folder(),
                _ if once && robotou_core::keymap::control(&key, 'x') => self.cut(app),
                _ if once && robotou_core::keymap::control(&key, 'v') => self.paste_move(),
                KeyCode::Char('n') | KeyCode::F(2)
                    if once
                        && key.modifiers.is_empty()
                        && ((!self.filtering && self.query.is_empty())
                            || key.code == KeyCode::F(2)) =>
                {
                    let old = if key.code == KeyCode::F(2) {
                        let Some(i) = self.matches.get(self.selected) else {
                            return false;
                        };
                        let entry = &self.entries[*i];
                        if let Some(error) = organize::mount_blocks(app, &self.folder, entry, false)
                        {
                            self.error = Some(error);
                            return false;
                        }
                        Some(entry.clone())
                    } else {
                        None
                    };
                    self.naming = Some(editor::Naming {
                        value: old.as_ref().map_or_else(String::new, |e| e.name.clone()),
                        old,
                        folder: false,
                    });
                }
                KeyCode::Delete
                    if once && key.modifiers.is_empty() && self.can_delete(self.selected) =>
                {
                    let entry = &self.entries[self.matches[self.selected]];
                    if let Some(error) = organize::mount_blocks(app, &self.folder, entry, true) {
                        self.error = Some(error);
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
                        } else if !item.dir && key.code == KeyCode::Enter {
                            self.start(Task::Edit(item));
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
        let location = matches!(event, Ok(Some(mount::Event::Ready)))
            .then(|| active.target.mount_label(active.mode.shared()));
        if event.is_ok() {
            self.quark_mount = Some(active);
        }
        if let Ok(Some(mount::Event::Failed(warning))) = &event {
            self.alert(warning.clone());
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
        match event {
            Err(error) => self.notify(error.text().to_owned()),
            Ok(_) => self.notify(format!(
                "{} · {}",
                tr("Quark Drive mounted"),
                location.unwrap_or_default().replace(char::is_control, "�")
            )),
        }
        true
    }

    pub(crate) fn poll_quark(&mut self) -> bool {
        let Mode::Quark(state) = &mut self.mode else {
            return false;
        };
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
        if let Ok(Response::Progress(done, total)) = result {
            state.progress = Some((done, total));
            return true;
        }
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
        state.worker = None;
        match result {
            Ok(Response::QrPage(_) | Response::QrApproved(_) | Response::Progress(..)) => {
                unreachable!()
            }
            Ok(Response::LocalList(path, entries)) => {
                if let Some(local) = &mut state.local {
                    local.listed(path, entries);
                }
            }
            Ok(Response::Downloaded(path)) => {
                state.local = None;
                self.notify(format!("{} · {}", tr("Downloaded"), path.display()));
            }
            Ok(Response::NeedsLogin(path)) if self.quark_mount.is_none() => state.start_qr(path),
            Ok(Response::NeedsLogin(_)) => state.error = Some(Error::WebLogin),
            Err(e) if state.qr_active() => {
                let qr = state.qr.as_mut().unwrap();
                qr.page = None;
                qr.error = Some(e);
            }
            Err(err) => state.error = Some(err),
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
            Ok(Response::Document(folder, item, text)) => {
                if let Some((folder, entries)) = folder {
                    state.folder = folder;
                    state.entries = entries;
                    state.filter();
                }
                state.document = Some(editor::Document::new(item.name.clone(), Some(item), &text));
            }
            Ok(Response::Saved(old, item)) => {
                state.local = None;
                state
                    .entries
                    .retain(|v| !old.as_ref().is_some_and(|e| e.id == v.id) && v.id != item.id);
                // Keep a pending cut valid across a rename of the cut item.
                if let Some(clip) = state.clip.as_mut().filter(|c| c.entry.id == item.id) {
                    clip.entry = item.clone();
                }
                state.entries.insert(0, item);
                state.document = None;
                state.naming = None;
                state.filtering = false;
                state.query.clear();
                state.filter();
                self.notify(tr("Saved to Quark Drive"));
            }
            Ok(Response::Moved(clip, to, item)) => {
                if state
                    .clip
                    .as_ref()
                    .is_some_and(|c| c.entry.id == clip.entry.id)
                {
                    state.clip = None;
                }
                state.entries.retain(|v| v.id != item.id);
                if state.folder == to {
                    state.entries.insert(0, item);
                }
                state.filtering = false;
                state.query.clear();
                state.filter();
                let path = folder_path(&to);
                self.notify(format!("{}  /{path}", tr("Moved in Quark Drive")));
            }
            Ok(Response::Deleted(item)) => {
                let cursor = state.selected;
                state.entries.retain(|v| v.id != item.id);
                if state.clip.as_ref().is_some_and(|c| c.entry.id == item.id) {
                    state.clip = None;
                }
                state.filter();
                state.choose(cursor);
                self.notify(tr("Moved to Robotou-Recovery. Press Ctrl+R to restore."));
            }
            Ok(Response::Listed(folder, entries)) => {
                state.folder = folder;
                state.entries = entries;
                state.filtering = false;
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
