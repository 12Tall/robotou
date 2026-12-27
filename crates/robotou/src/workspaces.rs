//! Workspaces, as in a desktop editor: a local folder (each with a session of its own) or a root
//! on a host. `workspace open <folder>` switches to a folder; Alt+O (`workspaces`) opens the
//! picker: open a folder, connect to a host, a recent workspace or a saved session. Recent
//! workspaces are kept in `<data>/recent.json`, and `<data>/last-session` names the session a
//! plain `robotou` starts with.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use robotou_core::i18n::tr;
use robotou_core::session::{
    atomic_write, load_session, session_path, AtomicWrite, SessionFile, SessionId,
};
use robotou_core::t;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::confirm::Then;
use crate::modes::Mode;

/// How many recent workspaces are kept.
const MAX_RECENT: usize = 15;

/// A workspace that was open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// A local folder.
    Local(PathBuf),
    /// A root on a host: a profile id or SSH destination, and the root there.
    Remote { target: String, root: String },
}

impl Place {
    /// What the picker shows: `~/project`, or `dev:/home/deb/p`.
    pub fn label(&self) -> String {
        match self {
            Place::Local(path) => tilde(path),
            Place::Remote { target, root } => format!("{target}:{root}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Recent {
    place: Place,
    /// Seconds since the epoch.
    used: u64,
}

#[cfg(test)]
thread_local! {
    static TEST_DATA_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_DATA_DIR.with(|data| data.borrow().clone()) {
        return Some(path);
    }
    if cfg!(test) {
        None
    } else {
        robotou_core::config::data_dir()
    }
}

/// Chat history is independent of workspace layout and the current project.
pub(crate) fn agent_sessions_dir() -> Option<PathBuf> {
    #[cfg(test)]
    let base = data_dir()?.join(".robotou");
    #[cfg(not(test))]
    let base = std::env::var_os(robotou_core::config::HOME_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".robotou")))?;
    Some(base.join("sessions"))
}

/// Restores the previous persisted registry location when a test ends.
#[cfg(test)]
pub(crate) struct TestDataDir(Option<PathBuf>);

#[cfg(test)]
impl Drop for TestDataDir {
    fn drop(&mut self) {
        TEST_DATA_DIR.with(|data| *data.borrow_mut() = self.0.take());
    }
}

/// Overrides the persisted registry location for one test thread.
#[cfg(test)]
pub(crate) fn test_data_dir(path: &Path) -> TestDataDir {
    let previous = TEST_DATA_DIR.with(|data| data.borrow_mut().replace(path.to_path_buf()));
    TestDataDir(previous)
}

/// A file of ours in the data folder; tests use only an explicitly injected directory.
pub(crate) fn data_file(name: &str) -> Option<PathBuf> {
    data_dir().map(|d| d.join(name))
}

/// The recent workspaces, newest first.
pub fn recent() -> Vec<Place> {
    read_recent().into_iter().map(|r| r.place).collect()
}

/// A bounded recent-workspace reader for latency-sensitive command completion.
pub(crate) fn completion_recent(limit: usize, deadline: Instant) -> Vec<Place> {
    use std::io::Read as _;

    const MAX_BYTES: u64 = 256 * 1024;
    let Some(path) = data_file("recent.json") else {
        return Vec::new();
    };
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() as u64 > MAX_BYTES
        || Instant::now() >= deadline
    {
        return Vec::new();
    }
    serde_json::from_slice::<Vec<Recent>>(&bytes)
        .unwrap_or_default()
        .into_iter()
        .take(limit)
        .map(|recent| recent.place)
        .collect()
}

fn read_recent() -> Vec<Recent> {
    data_file("recent.json")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_recent(list: &[Recent]) -> anyhow::Result<()> {
    let Some(path) = data_file("recent.json") else {
        return Ok(());
    };
    write_recent_at(&path, list)
}

fn write_recent_at(path: &Path, list: &[Recent]) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(list)?;
    atomic_write(path, text.as_bytes(), AtomicWrite::Replace)
        .with_context(|| t!("cannot update recent workspaces"))?;
    Ok(())
}

#[derive(Debug)]
struct RegistryLock {
    file: File,
}

impl Drop for RegistryLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl RegistryLock {
    fn acquire(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data_dir.join("registry.lock"))?;
        file.lock()?;
        Ok(Self { file })
    }

    fn acquire_current() -> anyhow::Result<Option<Self>> {
        let Some(data_dir) = data_dir() else {
            return Ok(None);
        };
        Self::acquire(&data_dir).map(Some)
    }
}

fn read_recent_for_write() -> anyhow::Result<Vec<Recent>> {
    let Some(path) = data_file("recent.json") else {
        return Ok(Vec::new());
    };
    read_recent_at(&path)
}

/// Puts `place` first in the recent workspaces.
pub fn remember(place: Place) {
    let used = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _registry = match RegistryLock::acquire_current() {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!("recent workspaces not locked: {error:#}");
            return;
        }
    };
    let mut list = match read_recent_for_write() {
        Ok(list) => list,
        Err(error) => {
            tracing::warn!("recent workspaces not updated: {error:#}");
            return;
        }
    };
    list.retain(|r| r.place != place);
    list.insert(0, Recent { place, used });
    list.truncate(MAX_RECENT);
    if let Err(error) = write_recent(&list) {
        tracing::warn!("recent workspaces not saved: {error:#}");
    }
}

/// Forget the automatic reopen as well as the row, without deleting the layout
/// or changing a named session that happens to use this same directory.
pub fn forget(place: &Place) -> anyhow::Result<()> {
    let _registry = RegistryLock::acquire_current()?;
    let mut list = read_recent_for_write()?;
    if let Some(marker) = data_file("last-session") {
        clear_last_session_if_at(&marker, &folder_session(place))?;
    }
    list.retain(|r| r.place != *place);
    write_recent(&list)
}

/// The session a plain `robotou` starts with: the last one used, else `default`.
pub fn last_session() -> String {
    let Some(dir) = data_dir() else {
        return "default".to_string();
    };
    let Ok(text) = std::fs::read_to_string(dir.join("last-session")) else {
        return "default".to_string();
    };
    let name = text.trim();
    // Only explicit --session may create a missing name. A stale startup marker
    // must not recreate a session after a rename or deletion.
    if !robotou_core::session::valid_session_name(name)
        || matches!(resolve_session_name_at(&dir, name), Ok(None))
    {
        return "default".to_string();
    }
    name.to_owned()
}

/// Notes `name` as the session to start with next time.
pub fn set_last_session(name: &str) -> anyhow::Result<()> {
    let _registry = RegistryLock::acquire_current()?;
    if let Some(path) = data_file("last-session") {
        set_last_session_at(&path, name)?;
    }
    Ok(())
}

fn set_last_session_at(path: &Path, name: &str) -> anyhow::Result<()> {
    atomic_write(path, name.as_bytes(), AtomicWrite::Replace)
        .with_context(|| t!("cannot update last-session"))?;
    Ok(())
}

// Opening or switching sets the startup marker. Exit only supplies the tabs
// for that marker. A fallback window or a forgotten workspace must not take
// ownership of another instance's next launch.
pub(crate) fn save_open_sessions(active: &str, state: &[u8]) -> anyhow::Result<()> {
    let Some(dir) = data_dir() else {
        return Ok(());
    };
    let _registry = RegistryLock::acquire(&dir)?;
    if last_session_matches_at(&dir.join("last-session"), active)? {
        atomic_write(&dir.join("open-sessions.json"), state, AtomicWrite::Replace)?;
    }
    Ok(())
}

fn last_session_matches_at(path: &Path, name: &str) -> anyhow::Result<bool> {
    Ok(match std::fs::read_to_string(path) {
        Ok(current) => current.trim().eq_ignore_ascii_case(name),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).with_context(|| t!("cannot read last-session")),
    })
}

fn clear_last_session_if_at(path: &Path, name: &str) -> anyhow::Result<()> {
    if last_session_matches_at(path, name)? {
        std::fs::remove_file(path).with_context(|| t!("cannot clear last-session"))?;
    }
    Ok(())
}

/// The session of a local folder: `folder-<name>-<hash of its path>`, a valid session name for
/// any path.
pub fn session_for_folder(folder: &Path) -> String {
    // The picker strips the Windows verbatim prefix while CLI canonicalization keeps it.
    #[cfg(windows)]
    {
        let folder = strip_verbatim(folder.to_owned());
        let normalized = folder_key(&folder);
        // Older CLI versions hashed canonical drive paths including the prefix.
        // Reuse their file and lock without moving any session data.
        if matches!(folder.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
            && folder.is_absolute()
        {
            if let Some(data) = data_dir() {
                let mut verbatim = std::ffi::OsString::from(r"\\?\");
                verbatim.push(&folder);
                return existing_folder_key(&data, normalized, folder_key(Path::new(&verbatim)));
            }
        }
        normalized
    }
    #[cfg(not(windows))]
    folder_key(folder)
}

/// A resolved automatic session. When an existing candidate could not prove what folder it owns,
/// its exact identity is retained and validated only after its lock is acquired. That ordering
/// reports a competing owner before a damaged saved file and never tries another spelling.
pub(crate) struct FolderSession {
    name: String,
    validate_root: Option<PathBuf>,
}

pub(crate) enum OpenLocalFolder {
    Opened,
    Focused,
    AlreadyOpen(PathBuf),
    Refused { error: anyhow::Error, notify: bool },
}

impl FolderSession {
    pub(crate) fn ready(name: String) -> Self {
        Self {
            name,
            validate_root: None,
        }
    }

    fn unresolved(name: String, physical: PathBuf) -> Self {
        Self {
            name,
            validate_root: Some(physical),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn into_name(self) -> String {
        self.name
    }

    fn acquire(self) -> anyhow::Result<(String, SessionLock)> {
        SessionLock::acquire_resolved(&self.name)
    }

    pub(crate) fn acquire_bound(self) -> anyhow::Result<(String, SessionLock)> {
        let (name, lock) = SessionLock::acquire_bound(&self.name)?;
        if let Some(physical) = self.validate_root {
            validate_folder_session(&name, &physical)?;
        }
        Ok((name, lock))
    }
}

fn validate_folder_session(name: &str, physical: &Path) -> anyhow::Result<()> {
    let path = session_path(name).context(t!("invalid session name"))?;
    if !path.try_exists()? {
        return Ok(());
    }
    validate_folder_file(&load_session(&path)?, name, physical)
}

pub(crate) fn validate_folder_file(
    file: &SessionFile,
    name: &str,
    physical: &Path,
) -> anyhow::Result<()> {
    let root =
        root_from_file(file).with_context(|| t!("session {name} has no local folder", name))?;
    anyhow::ensure!(
        same_folder(&root, physical),
        t!("session {name} opens a different folder", name)
    );
    Ok(())
}

/// Finds the one automatic session that already owns a physical folder. `folder` is the caller's
/// spelling and `alternate` is another spelling known to name that same folder (for example the
/// app's symlink root or a Windows short name). `fallback` is the identity for a new session: the
/// local root when returning from SSH, or the canonical path for an explicit open. A held, parked
/// or live name wins, followed by a saved session under any spelling. Session files are only
/// selected, never renamed.
fn session_owning_folder<'a>(
    folder: &Path,
    alternate: Option<&Path>,
    fallback: &Path,
    preferred: impl IntoIterator<Item = (&'a str, Option<&'a Path>)>,
) -> anyhow::Result<FolderSession> {
    let canonical = |path: &Path| {
        std::fs::canonicalize(path)
            .map(strip_verbatim)
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let physical = canonical(folder);
    let alternate = alternate.filter(|path| same_folder(path, folder));
    let mut candidates = Vec::new();
    for path in std::iter::once(folder)
        .chain(alternate)
        .chain(std::iter::once(physical.as_path()))
    {
        let name = session_for_folder(path);
        if !candidates
            .iter()
            .any(|known: &String| known.eq_ignore_ascii_case(&name))
        {
            candidates.push(name);
        }
    }

    for (name, root) in preferred {
        let matches = match root {
            Some(root) => is_folder_session(name) && same_folder(root, &physical),
            None => candidates
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(name)),
        };
        if matches {
            return Ok(FolderSession::ready(name.to_string()));
        }
    }
    for candidate in &candidates {
        let Some(name) = resolve_session_name(candidate)? else {
            continue;
        };
        let Some(path) = session_path(&name) else {
            continue;
        };
        match load_session(&path)
            .ok()
            .and_then(|file| root_from_file(&file))
        {
            Some(root) if same_folder(&root, &physical) => {
                return Ok(FolderSession::ready(name));
            }
            _ => return Ok(FolderSession::unresolved(name, physical)),
        }
    }
    Ok(FolderSession::ready(session_for_folder(fallback)))
}

/// Resolves an explicitly opened folder before an app exists. The requested absolute spelling is
/// kept for saved-session ownership while a new automatic session still uses the physical path.
pub(crate) fn opening_folder_session(
    requested: &Path,
    physical: &Path,
) -> anyhow::Result<FolderSession> {
    session_owning_folder(requested, None, physical, std::iter::empty())
}

#[cfg(any(windows, test))]
fn existing_folder_key(data: &Path, normalized: String, legacy: String) -> String {
    let exists = |name: &str| data.join("sessions").join(format!("{name}.json")).is_file();
    if !exists(&normalized) && exists(&legacy) {
        legacy
    } else {
        normalized
    }
}

fn folder_key(folder: &Path) -> String {
    let name: String = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".into())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let hash = Sha256::digest(folder.to_string_lossy().as_bytes());
    let hex: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("folder-{name}-{hex}")
}

/// The own session of folder `root` on host `key`, as [`session_for_folder`] is a local
/// folder's: opening a host folder never changes what another session reopens.
pub fn session_for_host_folder(key: &str, root: &str) -> String {
    let base = root
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("root");
    let name: String = format!("{key}-{base}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let hash = Sha256::digest(format!("{key}\n{root}").as_bytes());
    let hex: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("folder-{name}-{hex}")
}

/// Whether a session is a folder's own (rather than one saved under a name). The comparison is
/// case-insensitive so a named session cannot collide with these files on Windows.
pub(crate) fn is_folder_session(name: &str) -> bool {
    name.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("folder-"))
}

/// Checks a user-chosen session name. Folder session names belong to workspace management.
pub(crate) fn validate_named_session(name: &str) -> anyhow::Result<()> {
    if !robotou_core::session::valid_session_name(name) {
        anyhow::bail!(t!("invalid session name: {name}", name));
    }
    if is_folder_session(name) {
        anyhow::bail!(t!("session names cannot start with folder-"));
    }
    Ok(())
}

fn sessions_dir() -> anyhow::Result<PathBuf> {
    session_path("x")
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .context(t!("no home directory for sessions"))
}

fn all_session_names() -> anyhow::Result<Vec<String>> {
    let dir = sessions_dir()?;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| t!("cannot list sessions")),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| t!("cannot list sessions"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if robotou_core::session::valid_session_name(name) {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// Resolves a portable, case-insensitive session identity to its one on-disk spelling.
pub(crate) fn resolve_session_name(name: &str) -> anyhow::Result<Option<String>> {
    if !robotou_core::session::valid_session_name(name) {
        anyhow::bail!(t!("invalid session name: {name}", name));
    }
    let matches: Vec<String> = all_session_names()?
        .into_iter()
        .filter(|existing| existing.eq_ignore_ascii_case(name))
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [resolved] => Ok(Some(resolved.clone())),
        _ => anyhow::bail!(t!(
            "session name {name} is ambiguous because files differ only by letter case",
            name
        )),
    }
}

fn ownership_key(name: &str) -> anyhow::Result<String> {
    if !robotou_core::session::valid_session_name(name) {
        anyhow::bail!(t!("invalid session name: {name}", name));
    }
    Ok(name.to_ascii_lowercase())
}

fn lock_path(name: &str) -> anyhow::Result<PathBuf> {
    let key = ownership_key(name)?;
    let path = session_path(&key).context(t!("invalid session name"))?;
    Ok(path.with_extension("lock"))
}

fn lock_path_at(data_dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    Ok(data_dir
        .join("sessions")
        .join(format!("{}.lock", ownership_key(name)?)))
}

/// Another running robotou owns the session's lock.
#[derive(Debug)]
pub(crate) struct SessionBusy {
    name: String,
}

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&t!(
            "session {name} is open in a running robotou",
            name = self.name
        ))
    }
}

impl std::error::Error for SessionBusy {}

/// Whether `error` is a session lock held by another running robotou.
pub(crate) fn is_session_busy(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SessionBusy>().is_some()
}

/// The hint shown when the session robotou would start with is open elsewhere.
pub(crate) fn busy_session_hint() -> String {
    t!("hint: use robotou --session NAME to open another session")
}

/// `error` followed by [`busy_session_hint`] on its own line.
pub(crate) fn with_busy_hint(error: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{error}\n{}", busy_session_hint())
}

/// How robotou was asked to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartRequest {
    /// No folder and no `--session`: the last session.
    Plain,
    /// A local folder operand or `--session`.
    Named,
    /// Preserve typed contention so a plain named launch can try a live peer.
    #[cfg(target_os = "linux")]
    Join,
    /// A `host:path` operand without `--session`: the current folder's session, then the host.
    RemoteOperand,
}

/// The session the first workspace opens, already owned.
#[derive(Debug)]
pub(crate) struct Start {
    pub(crate) session: String,
    pub(crate) lock: SessionLock,
    /// The folder to start in, when a plain start opens the current folder because another
    /// running robotou has the last session open.
    pub(crate) folder: Option<PathBuf>,
    /// Said once the first workspace is open.
    pub(crate) notice: Option<String>,
}

/// Owns the session robotou starts with. `name` is the requested session (the last one for a
/// plain start); `cwd` is the canonical current folder. A plain start whose last session is open
/// in another running robotou (for example parked behind that robotou's remote workspace) opens
/// the current folder's session instead; with `--fresh`, that folder session is the one reset.
pub(crate) fn acquire_start(
    request: StartRequest,
    name: &str,
    cwd: Option<PathBuf>,
) -> anyhow::Result<Start> {
    let data_dir =
        robotou_core::config::data_dir().context(t!("no home directory for sessions"))?;
    acquire_start_at(&data_dir, request, name, cwd)
}

fn acquire_start_at(
    data_dir: &Path,
    request: StartRequest,
    name: &str,
    cwd: Option<PathBuf>,
) -> anyhow::Result<Start> {
    let owned = |name: &str, lock: SessionLock| -> anyhow::Result<Start> {
        let session = resolve_session_name_at(data_dir, name)?.unwrap_or_else(|| name.to_string());
        Ok(Start {
            session,
            lock,
            folder: None,
            notice: None,
        })
    };
    let busy = match request {
        StartRequest::RemoteOperand => {
            let lock =
                SessionLock::acquire_path_with_busy_hint(name, lock_path_at(data_dir, name)?)?;
            return owned(name, lock);
        }
        #[cfg(target_os = "linux")]
        StartRequest::Join => return owned(name, SessionLock::acquire_at(data_dir, name)?),
        StartRequest::Named => {
            return match SessionLock::acquire_at(data_dir, name) {
                Ok(lock) => owned(name, lock),
                Err(error) if is_session_busy(&error) => Err(with_busy_hint(error)),
                Err(error) => Err(error),
            };
        }
        StartRequest::Plain => match SessionLock::acquire_at(data_dir, name) {
            Ok(lock) => return owned(name, lock),
            Err(error) if is_session_busy(&error) => error,
            Err(error) => return Err(error),
        },
    };
    let Some(folder) = cwd.filter(|folder| folder.is_dir()) else {
        return Err(with_busy_hint(busy));
    };
    let fallback = session_for_folder(&folder);
    if fallback.eq_ignore_ascii_case(name) {
        return Err(with_busy_hint(busy));
    }
    let lock = match SessionLock::acquire_at(data_dir, &fallback) {
        Ok(lock) => lock,
        Err(error) if is_session_busy(&error) => return Err(with_busy_hint(busy)),
        Err(error) => return Err(error),
    };
    let mut start = owned(&fallback, lock)?;
    start.notice = Some(t!(
        "session {name} is open in another robotou, so this one opened the folder {folder}",
        name,
        folder = folder.display()
    ));
    start.folder = Some(folder);
    Ok(start)
}

/// Writes `last-session` each time a workspace opens, except once after a plain start opened the
/// current folder in place of a busy last session: that session stays the one to start with.
pub(crate) struct LastSessionMarker {
    skip_next: bool,
}

impl LastSessionMarker {
    pub(crate) fn new(start: &Start) -> Self {
        Self {
            skip_next: start.folder.is_some(),
        }
    }

    pub(crate) fn opened(&mut self, name: &str) -> anyhow::Result<()> {
        match data_dir() {
            Some(data_dir) => self.opened_at(&data_dir, name),
            None => Ok(()),
        }
    }

    fn opened_at(&mut self, data_dir: &Path, name: &str) -> anyhow::Result<()> {
        if std::mem::take(&mut self.skip_next) {
            return Ok(());
        }
        let _registry = RegistryLock::acquire(data_dir)?;
        set_last_session_at(&data_dir.join("last-session"), name)
    }
}

/// The OS-backed ownership of one open session.
#[derive(Debug)]
pub(crate) struct SessionLock {
    key: String,
    // The lock travels with its session, including when parked behind a host. The
    // filename only arbitrates ownership; it is never the durable checkpoint key.
    pub(crate) id: SessionId,
    pub(crate) legacy_draft_name: Option<String>,
    _file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

impl SessionLock {
    pub(crate) fn acquire(name: &str) -> anyhow::Result<Self> {
        let path = lock_path(name)?;
        Self::acquire_path(name, path)
    }

    /// Owns the portable identity before selecting its current on-disk spelling.
    pub(crate) fn acquire_resolved(name: &str) -> anyhow::Result<(String, Self)> {
        let lock = Self::acquire(name)?;
        let resolved = resolve_session_name(name)?.unwrap_or_else(|| name.to_string());
        Ok((resolved, lock))
    }

    fn acquire_at(data_dir: &Path, name: &str) -> anyhow::Result<Self> {
        let path = lock_path_at(data_dir, name)?;
        Self::acquire_path(name, path)
    }

    fn acquire_path(name: &str, path: PathBuf) -> anyhow::Result<Self> {
        Self::acquire_path_inner(name, path, false)
    }

    fn acquire_path_with_busy_hint(name: &str, path: PathBuf) -> anyhow::Result<Self> {
        Self::acquire_path_inner(name, path, true)
    }

    fn acquire_path_inner(name: &str, path: PathBuf, remote_start: bool) -> anyhow::Result<Self> {
        let key = ownership_key(name)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                key,
                id: SessionId::generate(),
                legacy_draft_name: None,
                _file: file,
            }),
            Err(TryLockError::WouldBlock) if remote_start => anyhow::bail!(
                "{}\n{}",
                t!("session {name} is open in a running robotou", name),
                t!("hint: use robotou --session NAME host:path")
            ),
            Err(TryLockError::WouldBlock) => Err(SessionBusy {
                name: name.to_string(),
            }
            .into()),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    #[cfg(test)]
    fn acquire_resolved_at(data_dir: &Path, name: &str) -> anyhow::Result<(String, Self)> {
        let lock = Self::acquire_at(data_dir, name)?;
        let resolved = resolve_session_name_at(data_dir, name)?.unwrap_or_else(|| name.to_string());
        Ok((resolved, lock))
    }

    pub(crate) fn owns(&self, name: &str) -> bool {
        self.key == name.to_ascii_lowercase()
    }

    pub(crate) fn stamp(&self, file: &mut SessionFile) {
        file.session_id = Some(self.id.clone());
        file.legacy_draft_name.clone_from(&self.legacy_draft_name);
    }

    /// Adopt the saved owner's ID, or upgrade an existing legacy file while its
    /// name is exclusively held. Do not capture the new layout here: even a fresh
    /// start must preserve the previous target until its normal save point.
    pub(crate) fn bind_saved(&mut self, name: &str, file: &SessionFile) -> anyhow::Result<()> {
        anyhow::ensure!(self.owns(name), t!("invalid session name"));
        if let Some(id) = &file.session_id {
            self.id = id.clone();
            self.legacy_draft_name.clone_from(&file.legacy_draft_name);
            return Ok(());
        }
        let path = session_path(name).context(t!("invalid session name"))?;
        #[cfg(any(target_os = "linux", windows))]
        if let (Some(data), Some(root)) = (robotou_core::config::data_dir(), root_from_file(file)) {
            if crate::drafts::has_legacy_checkpoint(&data, name, root)? {
                self.legacy_draft_name = Some(name.to_owned());
            }
        }
        // Retain all original values, including unknown future fields and opaque
        // add-on records, instead of serializing a restored / normalized App.
        let bytes = std::fs::read(&path)?;
        let mut fields: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_slice(&bytes)?;
        let id = serde_json::value::to_raw_value(&self.id)?;
        fields.insert("session_id".into(), &id);
        let origin = serde_json::value::to_raw_value(&self.legacy_draft_name)?;
        if self.legacy_draft_name.is_some() {
            fields.insert("legacy_draft_name".into(), &origin);
        } else {
            fields.remove("legacy_draft_name");
        }
        atomic_write(
            &path,
            &serde_json::to_vec_pretty(&fields)?,
            AtomicWrite::Replace,
        )?;
        Ok(())
    }

    /// Manually copied session JSON may have a duplicated ID. Refuse both
    /// recovery and publication until the ambiguity is resolved. This scan runs
    /// only when an opt-in draft store first attaches, not on editor ticks.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn check_draft_owner(&self, name: &str) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Header {
            session_id: Option<SessionId>,
        }
        let mut found = false;
        let dir = sessions_dir()?;
        for other in all_session_names()? {
            let path = dir.join(format!("{other}.json"));
            if !path.is_file() {
                continue;
            }
            let bytes = match std::fs::read(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                result => result?,
            };
            let Ok(Header {
                session_id: Some(id),
            }) = serde_json::from_slice(&bytes)
            else {
                continue;
            };
            if self.id == id {
                anyhow::ensure!(name == other, t!("Duplicate session ID. Draft recovery paused; use session save with a new name."));
                found = true;
            }
        }
        anyhow::ensure!(found, t!("Session ID not saved. Draft recovery paused."));
        Ok(())
    }

    /// A host-folder transition swaps locks without constructing another App.
    pub(crate) fn acquire_bound(name: &str) -> anyhow::Result<(String, Self)> {
        let (resolved, mut lock) = Self::acquire_resolved(name)?;
        let path = session_path(&resolved).context(t!("invalid session name"))?;
        if path.try_exists()? {
            lock.bind_saved(&resolved, &load_session(&path)?)?;
        }
        Ok((resolved, lock))
    }
}

pub(crate) fn create_session(name: &str, lock: &SessionLock, bytes: &[u8]) -> anyhow::Result<()> {
    if !lock.owns(name) {
        anyhow::bail!(t!("session {name} is open in a running robotou", name));
    }
    let _registry = RegistryLock::acquire_current()?;
    if resolve_session_name(name)?.is_some() {
        anyhow::bail!(t!("session {name} already exists", name));
    }
    let path = session_path(name).context(t!("invalid session name"))?;
    atomic_write(&path, bytes, AtomicWrite::Replace)?;
    Ok(())
}

pub(crate) fn save_owned_session(
    name: &str,
    lock: &SessionLock,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let data_dir =
        robotou_core::config::data_dir().context(t!("no home directory for sessions"))?;
    save_owned_session_at(&data_dir, name, lock, bytes)
}

fn save_owned_session_at(
    data_dir: &Path,
    name: &str,
    lock: &SessionLock,
    bytes: &[u8],
) -> anyhow::Result<()> {
    if !lock.owns(name) {
        anyhow::bail!(t!("session {name} is open in a running robotou", name));
    }
    let path = data_dir.join("sessions").join(format!("{name}.json"));
    if path.exists() {
        atomic_write(&path, bytes, AtomicWrite::Replace)?;
        return Ok(());
    }
    let _registry = RegistryLock::acquire(data_dir)?;
    if resolve_session_name_at(data_dir, name)?.is_some() {
        anyhow::bail!(t!("session {name} already exists", name));
    }
    atomic_write(&path, bytes, AtomicWrite::Replace)?;
    Ok(())
}

/// Metadata shared by the CLI and the next pass's session picker/status UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SessionMetadata {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    pub saved_unix_secs: u64,
    pub pane_count: usize,
    pub file_count: usize,
    pub local_root: Option<PathBuf>,
    pub missing_local_root: bool,
    pub remote_target: Option<String>,
    pub remote_root: Option<String>,
}

impl SessionMetadata {
    pub(crate) fn saved_age(&self) -> Duration {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| age.as_secs());
        Duration::from_secs(now.saturating_sub(self.saved_unix_secs))
    }
}

fn root_from_file(file: &SessionFile) -> Option<PathBuf> {
    file.panes
        .iter()
        .find(|record| record.kind == robotou_core::PaneKind::Files)
        .and_then(|record| record.state.get("root")?.as_str().map(PathBuf::from))
}

fn metadata_for_path(name: String, path: &Path) -> anyhow::Result<SessionMetadata> {
    let file = load_session(path).with_context(|| t!("cannot load session {name}", name))?;
    let saved_unix_secs = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    let remote_backed = file.reopen.is_some() || !file.target.is_local();
    let local_root = file
        .target
        .is_local()
        .then(|| root_from_file(&file))
        .flatten();
    let missing_local_root = !remote_backed
        && local_root
            .as_ref()
            .is_some_and(|root| confirmed_absent(root));
    let (remote_target, remote_root) = if let Some(remote) = &file.reopen {
        (Some(remote.target.clone()), Some(remote.root.clone()))
    } else if let robotou_core::WorkspaceTarget::Ssh { host, root } = &file.target {
        (Some(host.clone()), Some(root.clone()))
    } else {
        (None, None)
    };
    let file_count = file
        .panes
        .iter()
        .filter(|record| record.kind == robotou_core::PaneKind::Editor)
        .filter_map(|record| record.state.get("files")?.as_array())
        .map(Vec::len)
        .sum();
    Ok(SessionMetadata {
        name,
        session_id: file.session_id,
        saved_unix_secs,
        pane_count: file.panes.len(),
        file_count,
        local_root,
        missing_local_root,
        remote_target,
        remote_root,
    })
}

/// Metadata for every named session, sorted by name. An unreadable or invalid session is returned
/// as an error so CLI callers never silently present an incomplete list.
pub(crate) fn session_metadata() -> Vec<anyhow::Result<SessionMetadata>> {
    let names = named_session_names();
    for (index, name) in names.iter().enumerate() {
        if names[index + 1..]
            .iter()
            .any(|other| other.eq_ignore_ascii_case(name))
        {
            return vec![Err(anyhow::anyhow!(t!(
                "session name {name} is ambiguous because files differ only by letter case",
                name
            )))];
        }
    }
    names
        .into_iter()
        .map(|name| {
            let path = session_path(&name).context(t!("invalid session name"))?;
            metadata_for_path(name, &path)
        })
        .collect()
}

pub(crate) fn metadata_named(name: &str) -> anyhow::Result<SessionMetadata> {
    validate_named_session(name)?;
    let resolved = resolve_session_name(name)?
        .ok_or_else(|| anyhow::anyhow!(t!("session {name} does not exist", name)))?;
    let path = session_path(&resolved).context(t!("invalid session name"))?;
    metadata_for_path(resolved, &path)
}

/// The user's home folder.
fn home() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf())
}

/// `path` with the home folder written `~`.
pub fn tilde(path: &Path) -> String {
    match home().and_then(|h| path.strip_prefix(&h).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.to_string_lossy().replace('\\', "/")),
        None => path.to_string_lossy().into_owned(),
    }
}

/// `text` with a leading `~` read as the home folder.
pub fn expand(text: &str) -> PathBuf {
    let text = text.trim().trim_matches('"');
    match (text.strip_prefix('~'), home()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(text),
    }
}

/// Paths to complete `typed` with on the command line. Directories end in a slash; files are
/// returned separately so callers only offer them to file-valued arguments.
pub fn path_completions(
    typed: &str,
    limit: usize,
    include_files: bool,
) -> (Vec<String>, Vec<String>) {
    let typed = typed.trim_matches('"');
    let (dir_text, prefix) = match typed.rfind(['/', '\\']) {
        Some(i) => (&typed[..=i], &typed[i + 1..]),
        None if typed == "~" => return (vec!["~/".into()], Vec::new()),
        None => ("", typed),
    };
    let dir = if dir_text.is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        expand(dir_text)
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (Vec::new(), Vec::new());
    };
    let show_hidden = prefix.starts_with('.');
    let started = Instant::now();
    let scan_limit = limit.saturating_mul(10).max(100);
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten().take(scan_limit) {
        if started.elapsed() >= std::time::Duration::from_millis(15) {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(prefix) || (!show_hidden && name.starts_with('.')) {
            continue;
        }
        let safe_prefix = if dir_text.is_empty() && name.starts_with('-') {
            "./"
        } else {
            dir_text
        };
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir()) || entry.path().is_dir();
        if is_dir {
            folders.push(format!("{safe_prefix}{name}/"));
        } else if include_files {
            files.push(format!("{safe_prefix}{name}"));
        }
        if folders.len() + files.len() >= limit {
            break;
        }
    }
    folders.sort_by_key(|name| name.to_lowercase());
    files.sort_by_key(|name| name.to_lowercase());
    (folders, files)
}

/// Directories and executable files for a program-valued command-line argument.
pub(crate) fn program_path_completions(
    typed: &str,
    limit: usize,
    extensions: &[String],
) -> (Vec<String>, Vec<String>) {
    let typed = typed.trim_matches('"');
    let (dir_text, prefix) = match typed.rfind(['/', '\\']) {
        Some(index) => (&typed[..=index], &typed[index + 1..]),
        None if typed == "~" => return (vec!["~/".into()], Vec::new()),
        None => ("", typed),
    };
    let dir = if dir_text.is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        expand(dir_text)
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let show_hidden = prefix.starts_with('.');
    let started = Instant::now();
    let scan_limit = limit.saturating_mul(10).max(100);
    let mut folders = Vec::new();
    let mut programs = Vec::new();
    for entry in entries.flatten().take(scan_limit) {
        if started.elapsed() >= Duration::from_millis(15) {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(prefix) || (!show_hidden && name.starts_with('.')) {
            continue;
        }
        let safe_prefix = if dir_text.is_empty() && name.starts_with('-') {
            "./"
        } else {
            dir_text
        };
        let path = entry.path();
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            folders.push(format!("{safe_prefix}{name}/"));
        } else if metadata.is_file() && completion_executable(&path, &metadata, extensions) {
            programs.push(format!("{safe_prefix}{name}"));
        }
        if folders.len() + programs.len() >= limit {
            break;
        }
    }
    folders.sort_by_key(|name| name.to_lowercase());
    programs.sort_by_key(|name| name.to_lowercase());
    (folders, programs)
}

fn completion_executable(path: &Path, metadata: &std::fs::Metadata, extensions: &[String]) -> bool {
    if !extensions.is_empty() {
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            return false;
        };
        let extension = format!(".{extension}").to_ascii_lowercase();
        return extensions.iter().any(|candidate| candidate == &extension);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        // Windows has no executable bit: the extension list above decides.
        let _ = metadata;
        true
    }
}

/// Folders to complete `typed` with on the command line.
#[cfg(test)]
pub fn folder_completions(typed: &str, limit: usize) -> Vec<String> {
    path_completions(typed, limit, false).0
}

#[cfg(test)]
fn bounded_folder_names(
    entries: impl Iterator<Item = Option<String>>,
    prefix: &str,
    show_hidden: bool,
    limit: usize,
) -> Vec<String> {
    let started = Instant::now();
    let scan_limit = limit.saturating_mul(10).max(100);
    let mut names = Vec::new();
    for name in entries.take(scan_limit).flatten() {
        if started.elapsed() >= std::time::Duration::from_millis(15) {
            break;
        }
        if name.starts_with(prefix) && (show_hidden || !name.starts_with('.')) {
            names.push(name);
        }
    }
    names.sort_by_key(|name| name.to_lowercase());
    names.truncate(limit);
    names
}

/// The saved sessions with a name of their own (not a folder's).
pub(crate) fn named_session_names() -> Vec<String> {
    all_session_names()
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !is_folder_session(name))
        .collect()
}

/// Bounded session-name enumeration for latency-sensitive command completion.
pub(crate) fn completion_session_names(limit: usize, deadline: Instant) -> Vec<String> {
    let Ok(dir) = sessions_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.take(limit.saturating_mul(8).max(128)).flatten() {
        if Instant::now() >= deadline {
            break;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if robotou_core::session::valid_session_name(name) && !is_folder_session(name) {
            names.push(name.to_string());
            if names.len() >= limit {
                break;
            }
        }
    }
    names.sort();
    names
}

fn folder_session(place: &Place) -> String {
    match place {
        Place::Local(root) => session_for_folder(root),
        Place::Remote { target, root } => session_for_host_folder(target, root),
    }
}

fn metadata_for_place(place: &Place) -> Option<SessionMetadata> {
    let name = folder_session(place);
    let path = session_path(&name)?;
    path.is_file()
        .then(|| metadata_for_path(name, &path).ok())
        .flatten()
}

fn rename_session_locked(
    old: &str,
    new: &str,
    owned: Option<&SessionLock>,
) -> anyhow::Result<Option<SessionLock>> {
    validate_named_session(old)?;
    validate_named_session(new)?;
    let same_identity = ownership_key(old)? == ownership_key(new)?;
    let mut source_lock = match owned {
        Some(lock) if lock.owns(old) => None,
        Some(_) => anyhow::bail!(t!(
            "session {name} is open in a running robotou",
            name = old
        )),
        None => Some(SessionLock::acquire(old)?),
    };
    let destination_lock = if same_identity {
        None
    } else {
        Some(SessionLock::acquire(new)?)
    };
    let _registry = RegistryLock::acquire_current()?;
    let resolved = resolve_session_name(old)?
        .ok_or_else(|| anyhow::anyhow!(t!("session {name} does not exist", name = old)))?;
    if resolved == new {
        return Ok(None);
    }
    if let Some(existing) = resolve_session_name(new)? {
        if !existing.eq_ignore_ascii_case(&resolved) {
            anyhow::bail!(t!("session {name} already exists", name = new));
        }
    }
    let old_path = session_path(&resolved).context(t!("invalid session name"))?;
    let new_path = session_path(new).context(t!("invalid session name"))?;
    // Inactive legacy sessions can be renamed by the CLI before their first
    // interactive upgrade. Remember any existing checkpoint under the old name.
    if let Some(lock) = source_lock.as_mut() {
        if let Ok(file) = load_session(&old_path) {
            if file.session_id.is_none() {
                lock.bind_saved(&resolved, &file)?;
            }
        }
    }
    std::fs::rename(&old_path, &new_path)
        .with_context(|| t!("cannot rename session {old} to {new}", old, new))?;
    let marker_result = (|| -> anyhow::Result<()> {
        if let Some(last) = data_file("last-session") {
            let was_last = match std::fs::read_to_string(&last) {
                Ok(name) => name.trim().eq_ignore_ascii_case(&resolved),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error).with_context(|| t!("cannot read last-session")),
            };
            if was_last {
                set_last_session_at(&last, new)?;
            }
        }
        Ok(())
    })();
    if let Err(marker_error) = marker_result {
        if let Err(rollback_error) = std::fs::rename(&new_path, &old_path) {
            return Err(marker_error).context(format!(
                "{}; {}: {rollback_error}",
                t!("cannot update last-session"),
                t!("cannot restore the original session name")
            ));
        }
        return Err(marker_error);
    }
    drop(source_lock);
    Ok(destination_lock)
}

/// Renames an inactive named session without replacing another one.
pub(crate) fn rename_session(old: &str, new: &str) -> anyhow::Result<()> {
    drop(rename_session_locked(old, new, None)?);
    Ok(())
}

pub(crate) fn rename_owned_session(
    old: &str,
    new: &str,
    lock: &mut SessionLock,
) -> anyhow::Result<()> {
    if let Some(mut new_lock) = rename_session_locked(old, new, Some(lock))? {
        new_lock.id = lock.id.clone();
        new_lock.legacy_draft_name = lock.legacy_draft_name.take();
        *lock = new_lock;
    }
    Ok(())
}

/// Deletes an inactive named session and clears `last-session` when it named that session.
pub(crate) fn delete_session(name: &str) -> anyhow::Result<()> {
    validate_named_session(name)?;
    let _lock = SessionLock::acquire(name)?;
    let _registry = RegistryLock::acquire_current()?;
    let resolved = resolve_session_name(name)?
        .ok_or_else(|| anyhow::anyhow!(t!("session {name} does not exist", name)))?;
    let path = session_path(&resolved).context(t!("invalid session name"))?;
    if let Some(marker) = data_file("last-session") {
        clear_last_session_if_at(&marker, &resolved)?;
    }
    std::fs::remove_file(&path).with_context(|| t!("cannot delete session {name}", name))?;
    Ok(())
}

fn confirmed_absent(path: &Path) -> bool {
    matches!(std::fs::metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        && path
            .parent()
            .is_some_and(|parent| std::fs::read_dir(parent).is_ok())
}

pub(crate) fn check_local_root(file: &SessionFile, name: &str) -> anyhow::Result<()> {
    if file.reopen.is_none() {
        let Some(root) = root_from_file(file) else {
            anyhow::bail!(t!("session {name} has no local folder", name));
        };
        if !root.is_dir() || std::fs::read_dir(&root).is_err() {
            anyhow::bail!(t!(
                "session {name} cannot open because its folder is missing: {root}",
                name,
                root = root.display()
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrunePlan {
    pub recent: Vec<Place>,
    pub sessions: Vec<String>,
}

impl PrunePlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.recent.is_empty() && self.sessions.is_empty()
    }

    pub(crate) fn labels(&self) -> Vec<String> {
        self.recent
            .iter()
            .map(Place::label)
            .chain(self.sessions.iter().cloned())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct PruneResult {
    pub recent_removed: usize,
    pub sessions_removed: usize,
}

fn read_recent_at(path: &Path) -> anyhow::Result<Vec<Recent>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| t!("cannot read recent workspaces"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| t!("cannot read recent workspaces")),
    }
}

fn prune_plan_at(data_dir: &Path) -> anyhow::Result<PrunePlan> {
    let recent_path = data_dir.join("recent.json");
    let recent = read_recent_at(&recent_path)?;
    let recent = recent
        .into_iter()
        .filter_map(|entry| match entry.place {
            Place::Local(root) if confirmed_absent(&root) => Some(Place::Local(root)),
            _ => None,
        })
        .collect();
    let mut sessions = Vec::new();
    let mut all_names = Vec::new();
    let sessions_dir = data_dir.join("sessions");
    match std::fs::read_dir(&sessions_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let Some(name) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".json"))
                else {
                    continue;
                };
                all_names.push(name.to_string());
                if !is_folder_session(name) {
                    continue;
                }
                let missing = load_session(&path).ok().is_some_and(|file| {
                    file.target.is_local()
                        && file.reopen.is_none()
                        && root_from_file(&file).is_some_and(|root| confirmed_absent(&root))
                });
                if missing {
                    sessions.push(name.to_string());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    for (index, name) in all_names.iter().enumerate() {
        if all_names[index + 1..]
            .iter()
            .any(|other| other.eq_ignore_ascii_case(name))
        {
            anyhow::bail!(t!(
                "session name {name} is ambiguous because files differ only by letter case",
                name
            ));
        }
    }
    sessions.sort();
    Ok(PrunePlan { recent, sessions })
}

pub(crate) fn prune_plan() -> anyhow::Result<PrunePlan> {
    let data = robotou_core::config::data_dir().context(t!("no home directory for sessions"))?;
    prune_plan_at(&data)
}

fn resolve_session_name_at(data_dir: &Path, name: &str) -> anyhow::Result<Option<String>> {
    let sessions = data_dir.join("sessions");
    let entries = match std::fs::read_dir(sessions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut matches = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(existing) = entry
            .file_name()
            .to_str()
            .and_then(|file| file.strip_suffix(".json"))
            .filter(|existing| existing.eq_ignore_ascii_case(name))
            .map(str::to_string)
        else {
            continue;
        };
        matches.push(existing);
    }
    match matches.as_slice() {
        [] => Ok(None),
        [resolved] => Ok(Some(resolved.clone())),
        _ => anyhow::bail!(t!(
            "session name {name} is ambiguous because files differ only by letter case",
            name
        )),
    }
}

fn folder_session_is_prunable(path: &Path) -> bool {
    load_session(path).ok().is_some_and(|file| {
        file.target.is_local()
            && file.reopen.is_none()
            && root_from_file(&file).is_some_and(|root| confirmed_absent(&root))
    })
}

fn prune_approved_at(data_dir: &Path, plan: &PrunePlan) -> anyhow::Result<PruneResult> {
    let mut owned_names = plan.sessions.clone();
    owned_names.extend(plan.recent.iter().filter_map(|place| match place {
        Place::Local(root) => Some(session_for_folder(root)),
        Place::Remote { .. } => None,
    }));
    owned_names.sort_by_key(|name| name.to_ascii_lowercase());
    owned_names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let _locks: Vec<SessionLock> = owned_names
        .iter()
        .map(|name| SessionLock::acquire_at(data_dir, name))
        .collect::<anyhow::Result<_>>()?;
    let _registry = RegistryLock::acquire(data_dir)?;

    let recent_path = data_dir.join("recent.json");
    let mut recent = read_recent_at(&recent_path)?;
    let before = recent.len();
    recent.retain(|entry| {
        !plan.recent.contains(&entry.place)
            || !matches!(&entry.place, Place::Local(root) if confirmed_absent(root))
    });
    if recent.len() != before {
        write_recent_at(&recent_path, &recent)?;
    }

    let mut sessions_removed = 0;
    for approved in &plan.sessions {
        let Some(name) = resolve_session_name_at(data_dir, approved)? else {
            continue;
        };
        if !is_folder_session(&name) {
            continue;
        }
        let path = data_dir.join("sessions").join(format!("{name}.json"));
        if !folder_session_is_prunable(&path) {
            continue;
        }
        clear_last_session_if_at(&data_dir.join("last-session"), &name)?;
        std::fs::remove_file(&path)?;
        sessions_removed += 1;
    }
    Ok(PruneResult {
        recent_removed: before - recent.len(),
        sessions_removed,
    })
}

fn prune_at(data_dir: &Path) -> anyhow::Result<PruneResult> {
    let plan = prune_plan_at(data_dir)?;
    prune_approved_at(data_dir, &plan)
}

pub(crate) fn prune_workspaces(plan: &PrunePlan) -> anyhow::Result<PruneResult> {
    let data = robotou_core::config::data_dir().context(t!("no home directory for sessions"))?;
    prune_approved_at(&data, plan)
}

pub(crate) fn prune_current_workspaces() -> anyhow::Result<PruneResult> {
    let data = robotou_core::config::data_dir().context(t!("no home directory for sessions"))?;
    prune_at(&data)
}

fn saved_age_text(age: Duration) -> String {
    match age.as_secs() {
        0..60 => t!("saved just now"),
        60..3600 => t!("saved {n} min ago", n = age.as_secs() / 60),
        3600..86400 => t!("saved {n} h ago", n = age.as_secs() / 3600),
        seconds => t!("saved {n} d ago", n = seconds / 86400),
    }
}

fn metadata_text(metadata: &SessionMetadata) -> String {
    let mut parts = Vec::new();
    if let (Some(target), Some(root)) = (&metadata.remote_target, &metadata.remote_root) {
        parts.push(format!("⇄ {target}:{root}"));
    } else if let Some(root) = &metadata.local_root {
        let missing = if metadata.missing_local_root {
            format!("{} ", tr("[missing]"))
        } else {
            String::new()
        };
        parts.push(format!("{missing}{}", tilde(root)));
    }
    parts.extend([
        saved_age_text(metadata.saved_age()),
        t!("{n} panes", n = metadata.pane_count),
        t!("{n} files", n = metadata.file_count),
    ]);
    parts.join(" · ")
}

/// One row of the workspace picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Running {
        id: u64,
        label: String,
    },
    SaveSessionAs,
    NewSession,
    OpenLocalFolder,
    OpenHostFolder {
        host: String,
    },
    ConnectHost,
    /// A recent workspace; `current` when it is the one open.
    Recent {
        place: Place,
        current: bool,
        metadata: Option<SessionMetadata>,
    },
    /// A saved session under a name of its own.
    Session {
        name: String,
        open: bool,
        metadata: Option<SessionMetadata>,
    },
}

impl Choice {
    pub fn label(&self) -> String {
        match self {
            Choice::Running { label, .. } => format!("● {label}"),
            Choice::SaveSessionAs => format!("◆ {}", tr("Save session as…")),
            Choice::NewSession => format!("＋ {}", tr("New session…")),
            Choice::OpenLocalFolder => format!("🗀 {}", tr("Open local folder…")),
            Choice::OpenHostFolder { host } => {
                format!("⇄ {}", t!("Open folder on {host}…", host))
            }
            Choice::ConnectHost => format!("⇄ {}", tr("Connect to host…")),
            Choice::Recent {
                place,
                current,
                metadata,
            } => {
                // The name first: a long path is cut at the popup's edge.
                let (icon, name) = match place {
                    Place::Local(path) => (
                        "🗀",
                        path.file_name()
                            .map_or_else(|| tilde(path), |n| n.to_string_lossy().into_owned()),
                    ),
                    Place::Remote { target, root } => (
                        "⇄",
                        root.rsplit(['/', '\\'])
                            .find(|n| !n.is_empty())
                            .map_or_else(|| target.clone(), str::to_string),
                    ),
                };
                let now = if *current {
                    format!(" {}", tr("(open)"))
                } else {
                    String::new()
                };
                let details = metadata
                    .as_ref()
                    .map_or_else(|| place.label(), metadata_text);
                format!("{icon} {} · {name}{now}  · {details}", tr("Folder"))
            }
            Choice::Session {
                name,
                open,
                metadata,
            } => {
                let now = if *open {
                    format!(" {}", tr("(open)"))
                } else {
                    String::new()
                };
                metadata.as_ref().map_or_else(
                    || format!("◆ {name}{now}"),
                    |metadata| format!("◆ {name}{now}  · {}", metadata_text(metadata)),
                )
            }
        }
    }
}

/// State of the workspace picker.
#[derive(Debug, Default)]
pub struct PickerState {
    pub deleting_sessions: bool,
    pub query: String,
    pub selected: usize,
    pub choices: Vec<Choice>,
}

impl PickerState {
    /// Indexes into `choices` whose label contains the query, ignoring case.
    pub fn matches(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        (0..self.choices.len())
            .filter(|&i| self.choices[i].label().to_lowercase().contains(&query))
            .collect()
    }
}

/// Where the app goes next when the main loop ends without quitting: the session to start, and
/// the folder to start it in.
#[derive(Debug)]
pub struct Switch {
    pub session: String,
    pub(crate) lock: Option<SessionLock>,
    pub folder: Option<PathBuf>,
    /// Start a new workspace even if a session file exists.
    pub fresh: bool,
    /// A picker destination, including recent hosts with no automatic session file yet.
    pub(crate) recent_remote: Option<(String, String)>,
}

fn switch_for_session(name: &str, path: &Path) -> anyhow::Result<Switch> {
    let file = load_session(path).with_context(|| t!("cannot load session {name}", name))?;
    crate::persist::check_openable(&file, name)?;
    check_local_root(&file, name)?;
    let folder = if file.reopen.is_some() {
        std::env::current_dir().ok().filter(|root| root.is_dir())
    } else {
        root_from_file(&file)
    };
    Ok(Switch {
        session: name.to_string(),
        lock: None,
        folder,
        fresh: false,
        recent_remote: None,
    })
}

impl App {
    /// Validates and switches to a saved named session through the normal workspace lifecycle.
    pub(crate) fn session_load(&mut self, name: &str) -> anyhow::Result<()> {
        validate_named_session(name)?;
        if name.eq_ignore_ascii_case(&self.session_name) {
            let resolved = resolve_session_name(name)?
                .ok_or_else(|| anyhow::anyhow!(t!("session {name} does not exist", name)))?;
            self.notify(t!("session {name} is open", name = resolved));
            return Ok(());
        }
        if self.desk.focus_named(name) {
            return Ok(());
        }
        let (resolved, lock) = SessionLock::acquire_resolved(name)?;
        if resolved == name && !session_path(&resolved).is_some_and(|path| path.exists()) {
            anyhow::bail!(t!("session {name} does not exist", name));
        }
        // Read, validate and own the target before asking whether to leave this workspace.
        let path = session_path(&resolved).context(t!("invalid session name"))?;
        let mut switch = switch_for_session(&resolved, &path)?;
        switch.lock = Some(lock);
        self.switch_workspace(switch);
        Ok(())
    }

    /// Starts a fresh named session, refusing to overwrite an existing name.
    pub(crate) fn session_new(&mut self, name: &str) -> anyhow::Result<()> {
        validate_named_session(name)?;
        let lock = SessionLock::acquire(name)?;
        if resolve_session_name(name)?.is_some() {
            anyhow::bail!(t!("session {name} already exists", name));
        }
        let folder = if self.remote.workspace.is_none() {
            Some(self.files_root())
        } else {
            std::env::current_dir().ok()
        }
        .filter(|root| root.is_dir());
        self.switch_workspace(Switch {
            session: name.to_string(),
            lock: Some(lock),
            folder,
            fresh: true,
            recent_remote: None,
        });
        Ok(())
    }

    /// The workspace open now, for the picker and the recent list.
    pub(crate) fn workspace_place(&self) -> Place {
        match &self.remote.workspace {
            Some(ws) => Place::Remote {
                target: ws.key.clone(),
                root: ws.root.clone(),
            },
            None => Place::Local(self.files_root()),
        }
    }

    /// `workspaces` (Alt+O): the picker.
    pub(crate) fn open_workspace_picker(&mut self) {
        let current = self.workspace_place();
        let mut choices = Vec::new();
        choices.extend(
            self.desk
                .tabs
                .iter()
                .filter(|tab| tab.id != self.desk.id)
                .map(|tab| Choice::Running {
                    id: tab.id,
                    label: format!("{} · {}", tab.label, tab.place),
                }),
        );
        choices.push(Choice::OpenLocalFolder);
        if let Some(workspace) = &self.remote.workspace {
            choices.push(Choice::OpenHostFolder {
                host: workspace.key.clone(),
            });
        }
        choices.extend([
            Choice::ConnectHost,
            Choice::SaveSessionAs,
            Choice::NewSession,
        ]);
        // A named session and its root are different resources. Never
        // synthesize a non-removable recent entry for a named session.
        let mut places = Vec::new();
        for place in recent() {
            if !places.contains(&place)
                && !self
                    .desk
                    .tabs
                    .iter()
                    .any(|t| t.id != self.desk.id && t.name == folder_session(&place))
            {
                places.push(place);
            }
        }

        choices.extend(places.into_iter().map(|place| Choice::Recent {
            current: place == current && is_folder_session(&self.session_name),
            metadata: metadata_for_place(&place),
            place,
        }));
        choices.extend(
            named_session_names()
                .into_iter()
                .filter(|name| {
                    !self
                        .desk
                        .tabs
                        .iter()
                        .any(|tab| tab.id != self.desk.id && tab.name == *name)
                })
                .map(|name| Choice::Session {
                    open: name == self.session_name,
                    metadata: metadata_named(&name).ok(),
                    name,
                }),
        );
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::Workspaces(PickerState {
            choices,
            ..PickerState::default()
        });
    }

    pub(crate) fn restore_workspace_picker(
        &mut self,
        deleting: bool,
        query: String,
        selected: usize,
    ) {
        self.open_workspace_picker();
        if let Mode::Workspaces(state) = &mut self.mode {
            state.deleting_sessions = deleting;
            if deleting {
                state.choices.retain(|row| {
                    matches!(row,Choice::Session{name,open:false,..}
                    if self.session_before_host.as_deref()!=Some(name.as_str()))
                });
            }
            state.query = query;
            state.selected = selected.min(state.matches().len().saturating_sub(1));
        }
    }

    /// Runs a picker row.
    pub(crate) fn pick_workspace(&mut self, choice: Choice) {
        self.mode = Mode::Normal;
        match choice {
            Choice::Running { id, .. } => self.request_slot(id, None),
            Choice::SaveSessionAs => {
                self.run_command("cmdline.prefill", vec!["session save ".into()]);
            }
            Choice::NewSession => {
                self.run_command("cmdline.prefill", vec!["session new ".into()]);
            }
            Choice::OpenLocalFolder => self.prompt_open_local_folder(),
            Choice::OpenHostFolder { .. } => self.prompt_open_folder(),
            Choice::ConnectHost => self.open_host_picker(true),
            Choice::Recent { current: true, .. } => self.notify(t!("that workspace is open")),
            Choice::Recent {
                place: Place::Local(folder),
                ..
            } => self.workspace_open(&folder),
            Choice::Recent {
                place: Place::Remote { target, root },
                ..
            } => {
                // A recent row identifies a workspace, not a request to retarget the
                // named session that happened to be restored on startup.
                let requested = session_for_host_folder(&target, &root);
                if self.desk.focus_named(&requested) {
                    return;
                }
                if !self.desk.attached() && is_folder_session(&self.session_name) {
                    self.remote_open_at(&target, Some(root));
                    return;
                }
                let (session, lock) = match SessionLock::acquire_resolved(&requested) {
                    Ok(owned) => owned,
                    Err(error) => return self.notify(error.to_string()),
                };
                self.switch_workspace(Switch {
                    session,
                    lock: Some(lock),
                    folder: None,
                    fresh: false,
                    recent_remote: Some((target, root)),
                });
            }
            Choice::Session { name, .. } => {
                if name == self.session_name {
                    return self.notify(t!("session {name} is open", name));
                }
                if let Err(error) = self.session_load(&name) {
                    self.notify(error.to_string());
                }
            }
        }
    }

    /// Delete in the picker: a recent workspace is forgotten; a session uses the same
    /// confirmation dialog as `session delete`.
    pub(crate) fn delete_workspace_choice(&mut self, state: &mut PickerState, index: usize) {
        let Some(choice) = state.choices.get(index).cloned() else {
            return;
        };
        match choice {
            Choice::Recent { place, .. } => {
                if let Err(error) = forget(&place) {
                    self.notify(error.to_string());
                    return;
                }
                state.choices.remove(index);
                self.notify(t!(
                    "{place} taken off the recent list",
                    place = place.label()
                ));
            }
            Choice::Session { name, .. }
                if name == self.session_name
                    || self.session_before_host.as_deref() == Some(name.as_str()) =>
            {
                self.notify(t!("session {name} is open; it cannot be deleted", name));
            }
            Choice::Session { name, .. } => {
                self.mode = Mode::Normal;
                self.run_command("session.delete", vec![name]);
                if let Mode::Confirm(confirm) = &mut self.mode {
                    confirm.then =
                        crate::confirm::Then::PickerDelete(Box::new(std::mem::take(state)));
                }
                return;
            }
            Choice::Running { .. }
            | Choice::SaveSessionAs
            | Choice::NewSession
            | Choice::OpenLocalFolder
            | Choice::OpenHostFolder { .. }
            | Choice::ConnectHost => {}
        }
        state.selected = state.selected.min(state.matches().len().saturating_sub(1));
    }

    pub(crate) fn rename_workspace_choice(&mut self, choice: &Choice) {
        if let Choice::Session { name, .. } = choice {
            self.mode = Mode::Normal;
            self.run_command(
                "cmdline.prefill",
                vec![format!(
                    "session rename {} ",
                    robotou_core::cmdline::quote_arg(name)
                )],
            );
        }
    }

    /// The parent folder of the current workspace. A relative local root is not enough to know
    /// where its parent really is.
    fn parent_place(&self) -> Result<Option<Place>, ()> {
        match self.workspace_place() {
            Place::Local(root) => std::fs::canonicalize(root)
                .map(strip_verbatim)
                .map_err(|_| ())
                .map(|root| root.parent().map(|path| Place::Local(path.to_path_buf()))),
            Place::Remote { target, root } => remote_parent_root(
                &root,
                self.remote.workspace.as_ref().is_some_and(|ws| ws.windows),
            )
            .map(|parent| parent.map(|root| Place::Remote { target, root })),
        }
    }

    fn prefill_open_place(&mut self, place: Place) {
        match place {
            Place::Local(start) => {
                let mut text = tilde(&start);
                if !text.ends_with('/') {
                    text.push('/');
                }
                self.run_command("cmdline.prefill", vec![format!("workspace open {text}")]);
            }
            Place::Remote { target, root } => {
                let end = if root.ends_with('/') { "" } else { "/" };
                self.run_command(
                    "cmdline.prefill",
                    vec![format!("remote open {target} {root}{end}")],
                );
            }
        }
    }

    /// Open folder…: the command line, ready for a folder, with folders completed as typed. In
    /// a remote workspace, a folder on the same host.
    pub(crate) fn prompt_open_folder(&mut self) {
        let start = self
            .parent_place()
            .ok()
            .flatten()
            .unwrap_or_else(|| self.workspace_place());
        self.prefill_open_place(start);
    }

    /// Open local folder…: always starts beside the local root, even while a host workspace is
    /// displayed. A missing local root cannot leak a host path into this prompt.
    pub(crate) fn prompt_open_local_folder(&mut self) {
        let start = std::fs::canonicalize(self.local_root())
            .map(strip_verbatim)
            .ok()
            .filter(|root| root.is_dir())
            .and_then(|root| root.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| expand("~"));
        self.prefill_open_place(Place::Local(start));
    }

    /// `workspace open <folder>`: switches to the folder, with its own session (made fresh the
    /// first time).
    pub(crate) fn workspace_open(&mut self, folder: &Path) {
        let folder = self.local_root().join(folder);
        match self.open_local_folder(&folder) {
            OpenLocalFolder::AlreadyOpen(folder) => {
                self.notify(t!("{folder} is open", folder = tilde(&folder)))
            }
            OpenLocalFolder::Refused {
                error,
                notify: true,
            } => self.notify(error.to_string()),
            OpenLocalFolder::Refused { notify: false, .. } => {}
            OpenLocalFolder::Opened | OpenLocalFolder::Focused => {}
        }
    }

    pub(crate) fn open_local_folder(&mut self, folder: &Path) -> OpenLocalFolder {
        let requested_folder = if folder.is_absolute() {
            folder.to_path_buf()
        } else {
            self.local_root().join(folder)
        };
        let folder = match std::fs::canonicalize(&requested_folder) {
            Ok(path) if path.is_dir() => path,
            Ok(path) => {
                return OpenLocalFolder::Refused {
                    error: anyhow::anyhow!(t!("{path} is not a folder", path = path.display())),
                    notify: true,
                }
            }
            Err(e) => {
                return OpenLocalFolder::Refused {
                    error: anyhow::anyhow!(t!(
                        "cannot open {folder}: {e}",
                        folder = requested_folder.display(),
                        e
                    )),
                    notify: true,
                }
            }
        };
        let folder = strip_verbatim(folder);
        let requested = match self.resolve_local_folder_session(&requested_folder, &folder) {
            Ok(session) => session,
            Err(error) => {
                return OpenLocalFolder::Refused {
                    error,
                    notify: true,
                }
            }
        };
        // The current session can be keyed by the original path (e.g. a
        // Windows short name). Only reuse it for the same physical folder.
        let root = self.files_root();
        if self.remote.workspace.is_none()
            && self.session_reopen.is_none()
            && same_folder(&root, &folder)
            && self.session_name.eq_ignore_ascii_case(requested.name())
        {
            if self.remote.opening_outstanding() {
                self.remote.cancel_opening();
            }
            return OpenLocalFolder::AlreadyOpen(folder);
        }
        if self.desk.focus_named(requested.name()) {
            return OpenLocalFolder::Focused;
        }
        if self.session_before_host.as_deref() == Some(requested.name())
            && self.session_before_host_lock.is_some()
        {
            let to = Switch {
                session: requested.name,
                lock: None,
                folder: Some(folder),
                fresh: false,
                recent_remote: None,
            };
            if self.desk.attached() {
                self.switch_to_local_session_held_behind_host(to);
                return if self.switch_to.is_some() {
                    OpenLocalFolder::Opened
                } else {
                    OpenLocalFolder::Refused {
                        error: anyhow::anyhow!(t!("workspace switch refused")),
                        notify: false,
                    }
                };
            } else {
                // Without a desk there is nowhere to keep the host workspace live. Use the
                // guarded close path, which returns this same lock to the local session.
                self.remote_close();
            }
            return OpenLocalFolder::Opened;
        }
        let (session, lock) = match requested.acquire() {
            Ok((session, lock)) => (session, Some(lock)),
            Err(error) => {
                return OpenLocalFolder::Refused {
                    error,
                    notify: true,
                }
            }
        };
        self.switch_workspace(Switch {
            session,
            lock,
            folder: Some(folder),
            fresh: false,
            recent_remote: None,
        });
        if self.switch_to.is_some() {
            OpenLocalFolder::Opened
        } else {
            OpenLocalFolder::Refused {
                error: anyhow::anyhow!(t!("workspace switch refused")),
                notify: false,
            }
        }
    }

    /// The automatic session for a local folder, preserving an identity already owned by this
    /// process even when the app root and the requested path spell the folder differently.
    fn resolve_local_folder_session(
        &self,
        folder: &Path,
        fallback: &Path,
    ) -> anyhow::Result<FolderSession> {
        let local_root = self.local_root();
        let current_root = (self.remote.workspace.is_none() && self.session_reopen.is_none())
            .then(|| self.files_root());
        let preferred = std::iter::once((self.session_name.as_str(), current_root.as_deref()))
            .chain(
                self.session_before_host
                    .as_deref()
                    .map(|name| (name, Some(local_root.as_path()))),
            )
            .chain(
                self.desk
                    .tabs
                    .iter()
                    .map(|tab| (tab.name.as_str(), tab.root.as_deref())),
            );
        session_owning_folder(folder, Some(&local_root), fallback, preferred)
    }

    /// Resolves the app's own local-root spelling when returning from SSH.
    pub(crate) fn local_folder_session(&self, folder: &Path) -> anyhow::Result<FolderSession> {
        self.resolve_local_folder_session(folder, folder)
    }

    /// Parks the host workspace and transfers its saved local lock only after leaving is known to
    /// be safe. Until that point no other process can acquire the destination session.
    fn switch_to_local_session_held_behind_host(&mut self, mut to: Switch) {
        if self.desk.secondary && !self.desk.away() {
            self.notify(t!("Switch workspaces in the main window"));
            return;
        }
        self.quit_armed = false;
        if !self.allow_leave_focused() {
            return;
        }
        if let Err(err) = self.save_now() {
            self.alert(t!(
                "cannot switch workspaces because the current session could not be saved: {err}",
                err
            ));
            return;
        }
        let Some(lock) = self.session_before_host_lock.take() else {
            self.notify(t!("session {name} is open", name = to.session));
            return;
        };
        to.lock = Some(lock);
        self.session_before_host = None;
        self.switch_to = Some(to);
    }

    /// Leaves this workspace for `to`: like quitting (unsaved files are asked about first, and
    /// the session is saved), after which the main loop starts `to`.
    pub(crate) fn switch_workspace(&mut self, to: Switch) {
        if self.desk.secondary && !self.desk.away() {
            self.notify(t!("Switch workspaces in the main window"));
            return;
        }
        self.quit_armed = false;
        if self.desk.attached() {
            // Parking is not quitting: unsaved buffers, jobs and connections stay owned.
            if !self.allow_leave_focused() {
                return;
            }
            if let Err(err) = self.save_now() {
                self.alert(t!("cannot switch workspaces because the current session could not be saved: {err}", err));
                return;
            }
            self.switch_to = Some(to);
            return;
        }
        if self.replace_is_applying() {
            self.notify(t!("replacements are still being applied"));
            return;
        }
        let unsaved = self.unsaved_files();
        let transfer_running = self.transfer_running();
        let ask = (!unsaved.is_empty() || transfer_running) && !self.workspace_switch_armed;
        if let Err(message) = self.remote_workspace_ready_to_replace() {
            self.notify(message);
            return;
        }
        if ask {
            self.workspace_switch_armed = true;
            let confirm = robotou_core::Confirm {
                title: t!("Leave this workspace?"),
                message: if transfer_running {
                    t!("A file transfer is running. It will stop before the next file; completed copies will remain.")
                } else {
                    t!("These files have unsaved changes; opening another workspace loses them.")
                },
                items: unsaved,
                yes: t!("Discard and leave"),
                command: "workspace.pick".into(),
                args: Vec::new(),
            };
            return self.ask_then(confirm, Then::Switch(to));
        }
        self.close_confirm();
        if self.transfer_running() {
            self.stop_active_transfer();
            self.notify(t!(
                "stopping transfer before switching workspaces; choose the workspace again when it finishes"
            ));
            return;
        }
        if let Err(err) = self.save_now() {
            self.workspace_switch_armed = false;
            self.notify(t!(
                "cannot switch workspaces because the current session could not be saved: {err}",
                err
            ));
            return;
        }
        let deadline = Instant::now() + crate::remote::QUIT_WAIT;
        self.remote.cancel_opening();
        self.cancel_debug_start_before(deadline);
        // Only now: this stops running SQL.
        self.prepare_panes_to_close();
        if let Some(connection) = self.remote.connection.as_mut() {
            connection.set_auto_reconnect(false);
        }
        if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
            pane.detach_host_terminals(deadline);
            pane.wait_host_terminals(deadline);
        }
        self.lsp.shutdown_all();
        // Revoke FileWeb publication before the App retires this workspace generation. Any
        // already-dispatched worker keeps its durable resources and retires asynchronously.
        self.file_web.retire_workspace();
        self.workspace_changed();
        self.switch_to = Some(to);
        self.quit = true;
    }
}

/// The parent of an absolute path on a host. Windows roots are in SFTP form (`/C:/…`), but the
/// forms users type are accepted too for old sessions and tests.
pub(crate) fn remote_parent_root(root: &str, windows: bool) -> Result<Option<String>, ()> {
    let path = if windows {
        root.trim().replace('\\', "/")
    } else {
        root.trim().to_string()
    };
    if windows {
        let without_slash = path.strip_prefix('/').unwrap_or(&path);
        let drive = without_slash.as_bytes().get(1) == Some(&b':')
            && without_slash
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic);
        if drive {
            let drive = &without_slash[..2];
            let rest = without_slash[2..].trim_matches('/');
            if rest.is_empty() {
                return Ok(None);
            }
            let parent = rest.rsplit_once('/').map_or("", |(parent, _)| parent);
            return Ok(Some(if parent.is_empty() {
                format!("/{drive}")
            } else {
                format!("/{drive}/{parent}")
            }));
        }
        if path.starts_with("//") {
            let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
            if parts.len() < 2 {
                return Err(());
            }
            if parts.len() == 2 {
                return Ok(None);
            }
            return Ok(Some(format!("//{}", parts[..parts.len() - 1].join("/"))));
        }
    }
    if !path.starts_with('/') {
        return Err(());
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Ok(None);
    }
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    Ok(Some(if parent.is_empty() {
        "/".into()
    } else {
        parent.into()
    }))
}

/// Windows' `\\?\C:\…` from canonicalize, as people write it.
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

pub(crate) fn same_folder(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| {
        std::fs::canonicalize(p)
            .map(strip_verbatim)
            .unwrap_or(p.to_path_buf())
    };
    canon(a) == canon(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data folder with `sessions/`, and a project folder to start in.
    fn start_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sessions")).unwrap();
        let folder = dir.path().join("project");
        std::fs::create_dir(&folder).unwrap();
        (dir, folder)
    }

    fn busy_with_hint(name: &str) -> String {
        format!(
            "{}\n{}",
            SessionBusy {
                name: name.to_string()
            },
            busy_session_hint()
        )
    }

    fn assert_free(data_dir: &Path, name: &str) {
        drop(SessionLock::acquire_at(data_dir, name).unwrap());
    }

    fn assert_busy(data_dir: &Path, name: &str) {
        assert!(is_session_busy(
            &SessionLock::acquire_at(data_dir, name).unwrap_err()
        ));
    }

    #[test]
    fn a_plain_start_owns_the_last_session_when_it_is_free() {
        let (dir, folder) = start_fixture();
        std::fs::write(dir.path().join("sessions/LastWork.json"), "{}").unwrap();

        let start =
            acquire_start_at(dir.path(), StartRequest::Plain, "lastwork", Some(folder)).unwrap();
        assert_eq!(start.session, "LastWork");
        assert!(start.folder.is_none() && start.notice.is_none());
        assert_busy(dir.path(), "LASTWORK");

        // Opening it notes it at once.
        let mut marker = LastSessionMarker::new(&start);
        marker.opened_at(dir.path(), &start.session).unwrap();
        let last = dir.path().join("last-session");
        assert_eq!(std::fs::read_to_string(&last).unwrap(), "LastWork");
    }

    #[test]
    fn a_plain_start_opens_the_current_folder_and_keeps_the_busy_last_session_for_later() {
        let (dir, folder) = start_fixture();
        let last = dir.path().join("last-session");
        std::fs::write(&last, "lastwork").unwrap();
        // Another robotou keeps it parked behind its remote workspace, in another case spelling.
        let other = SessionLock::acquire_at(dir.path(), "LastWork").unwrap();

        let start = acquire_start_at(
            dir.path(),
            StartRequest::Plain,
            "lastwork",
            Some(folder.clone()),
        )
        .unwrap();
        let fallback = session_for_folder(&folder);
        assert_eq!(start.session, fallback);
        assert_eq!(start.folder.as_deref(), Some(folder.as_path()));
        assert_eq!(
            start.notice.as_deref(),
            Some(
                t!(
                    "session {name} is open in another robotou, so this one opened the folder {folder}",
                    name = "lastwork",
                    folder = folder.display()
                )
                .as_str()
            )
        );
        assert_busy(dir.path(), &fallback);
        drop(other);
        assert_busy(dir.path(), &fallback);

        // The first workspace leaves the marker; the next workspace opened updates it.
        let mut marker = LastSessionMarker::new(&start);
        marker.opened_at(dir.path(), &start.session).unwrap();
        assert_eq!(std::fs::read_to_string(&last).unwrap(), "lastwork");
        marker.opened_at(dir.path(), "next").unwrap();
        assert_eq!(std::fs::read_to_string(&last).unwrap(), "next");
    }

    #[test]
    fn a_plain_start_refuses_with_the_last_sessions_message_when_it_cannot_fall_back() {
        let (dir, folder) = start_fixture();
        let _last = SessionLock::acquire_at(dir.path(), "LastWork").unwrap();
        let expected = busy_with_hint("lastwork");
        let refuse = |cwd: Option<PathBuf>| {
            acquire_start_at(dir.path(), StartRequest::Plain, "lastwork", cwd)
                .err()
                .unwrap()
                .to_string()
        };

        assert_eq!(refuse(None), expected);
        assert_eq!(refuse(Some(dir.path().join("gone"))), expected);

        // The folder's session is open elsewhere too.
        let _folder = SessionLock::acquire_at(dir.path(), &session_for_folder(&folder)).unwrap();
        assert_eq!(refuse(Some(folder.clone())), expected);

        // The last session is this folder's own session, in another case spelling.
        let own = session_for_folder(&folder).to_ascii_uppercase();
        let error = acquire_start_at(dir.path(), StartRequest::Plain, &own, Some(folder))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), busy_with_hint(&own));
    }

    #[test]
    fn named_and_remote_starts_refuse_a_busy_session_without_falling_back() {
        let (dir, folder) = start_fixture();
        let _work = SessionLock::acquire_at(dir.path(), "work").unwrap();
        let fallback = session_for_folder(&folder);

        let named = acquire_start_at(
            dir.path(),
            StartRequest::Named,
            "Work",
            Some(folder.clone()),
        )
        .err()
        .unwrap();
        assert_eq!(named.to_string(), busy_with_hint("Work"));
        assert_free(dir.path(), &fallback);

        let remote = acquire_start_at(
            dir.path(),
            StartRequest::RemoteOperand,
            "Work",
            Some(folder),
        )
        .err()
        .unwrap();
        assert_eq!(
            remote.to_string(),
            format!(
                "{}\n{}",
                SessionBusy {
                    name: "Work".into()
                },
                t!("hint: use robotou --session NAME host:path")
            )
        );
        assert_free(dir.path(), &fallback);

        let named = acquire_start_at(dir.path(), StartRequest::Named, "free", None).unwrap();
        assert!(named.folder.is_none() && named.notice.is_none());
        assert_busy(dir.path(), "free");
    }

    #[test]
    fn only_a_held_lock_counts_as_a_busy_session() {
        let (dir, folder) = start_fixture();
        assert!(!is_session_busy(
            &SessionLock::acquire_at(dir.path(), "bad/name").unwrap_err()
        ));
        let error = acquire_start_at(dir.path(), StartRequest::Plain, "bad/name", Some(folder))
            .err()
            .unwrap();
        assert!(!error.to_string().contains(&busy_session_hint()), "{error}");
    }

    #[test]
    fn old_windows_folder_key_is_reused_only_until_a_normalized_session_exists() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let resolve = || existing_folder_key(dir.path(), "current".into(), "legacy".into());
        assert_eq!(resolve(), "current");
        std::fs::write(sessions.join("legacy.json"), b"{}").unwrap();
        assert_eq!(resolve(), "legacy");
        std::fs::write(sessions.join("current.json"), b"{}").unwrap();
        assert_eq!(resolve(), "current");
    }

    #[test]
    fn a_folders_session_is_named_after_it_and_its_path() {
        let one = session_for_folder(Path::new("/home/me/my project"));
        assert!(one.starts_with("folder-my_project-"), "{one}");
        assert!(
            robotou_core::session::session_path(&one).is_some(),
            "a valid name"
        );
        assert_ne!(one, session_for_folder(Path::new("/srv/my project")));
        assert_eq!(one, session_for_folder(Path::new("/home/me/my project")));
        assert!(is_folder_session(&one));
    }

    #[cfg(unix)]
    #[test]
    fn physical_folder_session_prefers_its_owned_spelling_only_for_that_folder() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        let other = dir.path().join("other");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let owned = session_for_folder(&link);

        assert_eq!(
            session_owning_folder(&real, Some(&link), &real, [(owned.as_str(), None)])
                .unwrap()
                .into_name(),
            owned
        );
        assert_ne!(
            session_owning_folder(&other, Some(&link), &other, [(owned.as_str(), None)])
                .unwrap()
                .into_name(),
            owned,
            "an alternate spelling must be physically the same folder"
        );
        assert_ne!(
            session_owning_folder(
                &real,
                None,
                &other,
                [(owned.as_str(), Some(other.as_path()))]
            )
            .unwrap()
            .into_name(),
            owned,
            "a live name cannot match when its available root is a different folder"
        );
    }

    #[test]
    fn home_is_written_as_a_tilde_and_read_back() {
        let Some(home) = home() else { return };
        assert_eq!(tilde(&home.join("src").join("app")), "~/src/app");
        assert_eq!(tilde(&home), "~");
        assert_eq!(expand("~/src"), home.join("src"));
        assert_eq!(expand("/etc"), PathBuf::from("/etc"));
    }

    #[test]
    fn host_parents_stop_at_roots_drives_and_shares() {
        assert_eq!(
            remote_parent_root("/home/deb/p", false),
            Ok(Some("/home/deb".into()))
        );
        assert_eq!(remote_parent_root("/", false), Ok(None));
        assert_eq!(
            remote_parent_root(r"C:\work\app", true),
            Ok(Some("/C:/work".into()))
        );
        assert_eq!(remote_parent_root("/C:/", true), Ok(None));
        assert_eq!(remote_parent_root(r"\\server\share", true), Ok(None));
        assert_eq!(remote_parent_root("relative", false), Err(()));
        assert_eq!(
            remote_parent_root(r"/srv/team\project", false),
            Ok(Some("/srv".into()))
        );
    }

    #[test]
    fn folders_complete_from_what_is_typed() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["alpha", "alps", "beta", ".hidden"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("almanac.txt"), "").unwrap();
        let base = dir.path().to_string_lossy().replace('\\', "/");
        assert_eq!(
            folder_completions(&format!("{base}/al"), 10),
            [format!("{base}/alpha/"), format!("{base}/alps/")],
            "folders only, in order"
        );
        assert_eq!(
            folder_completions(&format!("{base}/"), 10).len(),
            3,
            "no hidden ones"
        );
        assert_eq!(
            folder_completions(&format!("{base}/.h"), 10),
            [format!("{base}/.hidden/")]
        );
    }

    #[test]
    fn folder_completion_stops_scanning_after_a_bounded_number_of_entries() {
        let scanned = std::cell::Cell::new(0);
        let entries = (0..1000).map(|index| {
            scanned.set(scanned.get() + 1);
            Some(format!("folder-{index}"))
        });
        let names = bounded_folder_names(entries, "never", false, 10);
        assert!(names.is_empty());
        assert_eq!(scanned.get(), 100);
    }

    #[test]
    fn named_sessions_reject_reserved_and_nonportable_names() {
        assert!(validate_named_session("work-1").is_ok());
        assert!(validate_named_session("folder-project-1234").is_err());
        assert!(validate_named_session("FOLDER-project-1234").is_err());
        assert!(validate_named_session("../work").is_err());
        assert!(validate_named_session("NUL").is_err());
    }

    #[test]
    fn a_session_switch_is_planned_only_after_the_file_and_root_are_valid() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let path = dir.path().join("work.json");
        robotou_core::session::save_session(&path, &App::new_with_root(&root).capture()).unwrap();
        let switch = switch_for_session("work", &path).unwrap();
        assert_eq!(switch.session, "work");
        assert_eq!(switch.folder.as_deref(), Some(root.as_path()));
        assert!(!switch.fresh);

        std::fs::remove_dir(&root).unwrap();
        assert!(switch_for_session("work", &path)
            .unwrap_err()
            .to_string()
            .contains("folder is missing"));

        let unavailable_parent = dir.path().join("gone");
        let unavailable = unavailable_parent.join("project");
        std::fs::create_dir_all(&unavailable).unwrap();
        robotou_core::session::save_session(&path, &App::new_with_root(&unavailable).capture())
            .unwrap();
        std::fs::remove_dir(&unavailable).unwrap();
        std::fs::remove_dir(&unavailable_parent).unwrap();
        assert!(switch_for_session("work", &path).is_err());

        let file_root = dir.path().join("not-a-folder");
        std::fs::create_dir(&file_root).unwrap();
        robotou_core::session::save_session(&path, &App::new_with_root(&file_root).capture())
            .unwrap();
        std::fs::remove_dir(&file_root).unwrap();
        std::fs::write(&file_root, "file").unwrap();
        assert!(switch_for_session("work", &path).is_err());

        let mut remote = App::new_with_root(&root).capture();
        remote.reopen = Some(robotou_core::session::RemoteReopen {
            target: "dev".into(),
            root: "/srv/project".into(),
            terminals: Vec::new(),
        });
        robotou_core::session::save_session(&path, &remote).unwrap();
        let remote_switch = switch_for_session("work", &path).unwrap();
        assert_ne!(remote_switch.folder.as_deref(), Some(root.as_path()));

        std::fs::write(&path, "not json").unwrap();
        assert!(switch_for_session("work", &path).is_err());
    }

    #[test]
    fn startup_after_a_case_rename_loads_and_keeps_the_one_existing_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let original = App::new_with_root(&root).capture();
        let bytes = serde_json::to_vec_pretty(&original).unwrap();
        robotou_core::session::save_session(&sessions.join("Work.json"), &original).unwrap();

        // Startup selected `Work`, then lost its timeslice before ownership acquisition. A CLI
        // case-only rename completed meanwhile.
        let rename_lock = SessionLock::acquire_at(dir.path(), "work").unwrap();
        let registry = RegistryLock::acquire(dir.path()).unwrap();
        std::fs::rename(sessions.join("Work.json"), sessions.join("work.json")).unwrap();
        drop(registry);
        drop(rename_lock);

        let (resolved, lock) = SessionLock::acquire_resolved_at(dir.path(), "Work").unwrap();
        assert_eq!(resolved, "work");
        let loaded = load_session(&sessions.join(format!("{resolved}.json"))).unwrap();
        assert_eq!(root_from_file(&loaded).as_deref(), Some(root.as_path()));

        if !sessions.join("Work.json").exists() {
            let stale_save = save_owned_session_at(dir.path(), "Work", &lock, &bytes).unwrap_err();
            assert!(stale_save.to_string().contains("already exists"));
        }
        save_owned_session_at(dir.path(), &resolved, &lock, &bytes).unwrap();
        drop(lock);

        let (restarted, _lock) = SessionLock::acquire_resolved_at(dir.path(), "Work").unwrap();
        assert_eq!(restarted, "work");
        let reloaded = load_session(&sessions.join(format!("{restarted}.json"))).unwrap();
        assert_eq!(root_from_file(&reloaded).as_deref(), Some(root.as_path()));
        let json_names: Vec<_> = std::fs::read_dir(&sessions)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().ends_with(".json"))
            .collect();
        assert_eq!(json_names, [std::ffi::OsString::from("work.json")]);
    }

    #[test]
    fn metadata_exposes_age_counts_roots_and_remote_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let mut file = App::new_with_root(&root).capture();
        if let Some(editor) = file
            .panes
            .iter_mut()
            .find(|record| record.kind == robotou_core::PaneKind::Editor)
        {
            editor.state = serde_json::json!({ "files": [
                { "path": root.join("one.rs") },
                { "path": root.join("two.rs") }
            ] });
        }
        file.reopen = Some(robotou_core::session::RemoteReopen {
            target: "dev".into(),
            root: "/srv/app".into(),
            terminals: vec![],
        });
        let path = dir.path().join("work.json");
        robotou_core::session::save_session(&path, &file).unwrap();
        let metadata = metadata_for_path("work".into(), &path).unwrap();
        assert_eq!(metadata.local_root.as_deref(), Some(root.as_path()));
        assert!(!metadata.missing_local_root);
        assert_eq!(metadata.file_count, 2);
        assert!(metadata.pane_count > 0);
        assert_eq!(metadata.remote_target.as_deref(), Some("dev"));
        assert_eq!(metadata.remote_root.as_deref(), Some("/srv/app"));
        assert!(metadata.saved_age() < Duration::from_secs(10));
    }

    #[test]
    fn prune_removes_missing_local_recents_and_orphan_folder_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        let missing = dir.path().join("missing");
        std::fs::create_dir(&missing).unwrap();
        let orphan_file = App::new_with_root(&missing).capture();
        std::fs::remove_dir(&missing).unwrap();
        let recent = vec![
            Recent {
                place: Place::Local(existing.clone()),
                used: 2,
            },
            Recent {
                place: Place::Local(missing.clone()),
                used: 1,
            },
            Recent {
                place: Place::Remote {
                    target: "dev".into(),
                    root: "/srv/app".into(),
                },
                used: 0,
            },
        ];
        std::fs::write(
            dir.path().join("recent.json"),
            serde_json::to_string(&recent).unwrap(),
        )
        .unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let orphan = sessions.join("folder-gone-1234.json");
        robotou_core::session::save_session(&orphan, &orphan_file).unwrap();
        let named = sessions.join("named.json");
        robotou_core::session::save_session(&named, &orphan_file).unwrap();
        let mut remote_file = orphan_file.clone();
        remote_file.reopen = Some(robotou_core::session::RemoteReopen {
            target: "dev".into(),
            root: "/srv/app".into(),
            terminals: Vec::new(),
        });
        let remote = sessions.join("folder-remote-1234.json");
        robotou_core::session::save_session(&remote, &remote_file).unwrap();
        let unavailable_parent = dir.path().join("unmounted");
        std::fs::create_dir(&unavailable_parent).unwrap();
        let unavailable_root = unavailable_parent.join("project");
        std::fs::create_dir(&unavailable_root).unwrap();
        let unavailable_file = App::new_with_root(&unavailable_root).capture();
        let unavailable = sessions.join("folder-unavailable-1234.json");
        robotou_core::session::save_session(&unavailable, &unavailable_file).unwrap();
        std::fs::remove_dir(&unavailable_root).unwrap();
        std::fs::remove_dir(&unavailable_parent).unwrap();

        let result = prune_at(dir.path()).unwrap();
        assert_eq!(
            result,
            PruneResult {
                recent_removed: 1,
                sessions_removed: 1
            }
        );
        assert!(!orphan.exists());
        assert!(named.exists(), "named sessions are never pruned");
        assert!(remote.exists(), "remote-backed sessions are never pruned");
        assert!(
            unavailable.exists(),
            "a missing or unreadable parent is not confirmed absence"
        );
        let left: Vec<Recent> =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("recent.json")).unwrap())
                .unwrap();
        assert_eq!(left.len(), 2);
        assert!(left
            .iter()
            .any(|entry| entry.place == Place::Local(existing.clone())));
        assert!(left
            .iter()
            .any(|entry| matches!(entry.place, Place::Remote { .. })));
    }

    #[test]
    fn prune_deletes_only_approved_candidates_that_are_still_eligible() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();

        let first_root = dir.path().join("first");
        std::fs::create_dir(&first_root).unwrap();
        let first_file = App::new_with_root(&first_root).capture();
        let first = sessions.join("folder-first-1234.json");
        robotou_core::session::save_session(&first, &first_file).unwrap();
        std::fs::remove_dir(&first_root).unwrap();
        let approved = prune_plan_at(dir.path()).unwrap();
        assert_eq!(approved.sessions, ["folder-first-1234"]);

        std::fs::create_dir(&first_root).unwrap();
        let second_root = dir.path().join("second");
        std::fs::create_dir(&second_root).unwrap();
        let second_file = App::new_with_root(&second_root).capture();
        let second = sessions.join("folder-second-1234.json");
        robotou_core::session::save_session(&second, &second_file).unwrap();
        std::fs::remove_dir(&second_root).unwrap();

        let result = prune_approved_at(dir.path(), &approved).unwrap();
        assert_eq!(result.sessions_removed, 0);
        assert!(
            first.exists(),
            "a repaired approved candidate is revalidated"
        );
        assert!(
            second.exists(),
            "a newly missing session was never approved"
        );
    }

    #[test]
    fn prune_never_replaces_an_invalid_recent_registry_with_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recent.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(prune_at(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "not json");
    }

    #[test]
    fn deleting_the_last_session_clears_the_marker_portably() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-session");
        set_last_session_at(&path, "Work").unwrap();
        clear_last_session_if_at(&path, "work").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn registry_lock_serializes_marker_compare_and_recent_updates() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("last-session");
        set_last_session_at(&marker, "A").unwrap();
        let held = RegistryLock::acquire(dir.path()).unwrap();
        let data = dir.path().to_path_buf();
        let marker_worker = marker.clone();
        let (started, waiting) = mpsc::channel();
        let marker_thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            let _registry = RegistryLock::acquire(&data).unwrap();
            clear_last_session_if_at(&marker_worker, "A").unwrap();
        });
        waiting.recv().unwrap();
        set_last_session_at(&marker, "B").unwrap();
        drop(held);
        marker_thread.join().unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "B");

        let recent_path = dir.path().join("recent.json");
        let first = Recent {
            place: Place::Local(PathBuf::from("first")),
            used: 1,
        };
        write_recent_at(&recent_path, std::slice::from_ref(&first)).unwrap();
        let held = RegistryLock::acquire(dir.path()).unwrap();
        let data = dir.path().to_path_buf();
        let recent_worker = recent_path.clone();
        let second = Recent {
            place: Place::Local(PathBuf::from("second")),
            used: 2,
        };
        let thread = std::thread::spawn(move || {
            let _registry = RegistryLock::acquire(&data).unwrap();
            let mut list = read_recent_at(&recent_worker).unwrap();
            list.push(second);
            write_recent_at(&recent_worker, &list).unwrap();
        });
        let mut current = read_recent_at(&recent_path).unwrap();
        current.push(Recent {
            place: Place::Local(PathBuf::from("third")),
            used: 3,
        });
        write_recent_at(&recent_path, &current).unwrap();
        drop(held);
        thread.join().unwrap();
        let final_list = read_recent_at(&recent_path).unwrap();
        assert_eq!(final_list.len(), 3);
        assert!(final_list.iter().any(|entry| entry.place == first.place));
    }

    #[test]
    fn forgetting_only_clears_the_matching_automatic_session() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_data_dir(dir.path());
        let place = Place::Local(dir.path().to_owned());
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let automatic = folder_session(&place);
        let layout = sessions.join(format!("{automatic}.json"));
        std::fs::write(&layout, "{}").unwrap();
        std::fs::write(sessions.join("Named.json"), "{}").unwrap();
        remember(place.clone());
        set_last_session("Named").unwrap();
        forget(&place).unwrap();
        assert_eq!(last_session(), "Named");
        set_last_session("Deleted").unwrap();
        assert_eq!(last_session(), "default");
        remember(place.clone());
        set_last_session(&automatic).unwrap();
        assert_eq!(last_session(), automatic);
        forget(&place).unwrap();
        assert_eq!(last_session(), "default");
        assert!(layout.exists());
    }

    #[test]
    fn current_folder_recent_can_be_removed_without_recreating_it() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = test_data_dir(dir.path());
        let mut app = App::new_with_root(dir.path());
        let place = app.workspace_place();
        remember(place.clone());
        remember(place.clone());
        app.open_workspace_picker();
        let Mode::Workspaces(mut list) = std::mem::replace(&mut app.mode, Mode::Normal) else {
            panic!()
        };
        let matches: Vec<_> = list
            .choices
            .iter()
            .enumerate()
            .filter_map(|(i, c)| matches!(c,Choice::Recent{place:p,..} if p==&place).then_some(i))
            .collect();
        assert_eq!(matches.len(), 1);
        app.delete_workspace_choice(&mut list, matches[0]);
        app.open_workspace_picker();
        let Mode::Workspaces(list) = &app.mode else {
            panic!()
        };
        assert!(!list
            .choices
            .iter()
            .any(|c| matches!(c,Choice::Recent{place:p,..} if p==&place)));
        assert_eq!(app.workspace_place(), place);
    }

    #[test]
    fn the_picker_filters_its_rows() {
        let state = PickerState {
            choices: vec![
                Choice::OpenLocalFolder,
                Choice::ConnectHost,
                Choice::Recent {
                    place: Place::Remote {
                        target: "dev".into(),
                        root: "/srv/app".into(),
                    },
                    current: false,
                    metadata: None,
                },
            ],
            ..PickerState::default()
        };
        assert_eq!(state.matches(), [0, 1, 2]);
        let state = PickerState {
            query: "dev:".into(),
            ..state
        };
        assert_eq!(state.matches(), [2]);
    }
}
