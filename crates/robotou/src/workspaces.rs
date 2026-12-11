//! Workspaces, as in a desktop editor: a local folder (each with a session of its own) or a root
//! on a host. `workspace open <folder>` switches to a folder; Alt+O (`workspaces`) opens the
//! picker: open a folder, connect to a host, a recent workspace or a saved session. Recent
//! workspaces are kept in `<data>/recent.json`, and `<data>/last-session` names the session a
//! plain `robotou` starts with.

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use robotou_core::i18n::tr;
use robotou_core::t;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::confirm::{ConfirmState, Then};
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

/// A file of ours in the data folder; none in tests, which never touch the real one.
pub(crate) fn data_file(name: &str) -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    robotou_core::config::data_dir().map(|d| d.join(name))
}

/// The recent workspaces, newest first.
pub fn recent() -> Vec<Place> {
    read_recent().into_iter().map(|r| r.place).collect()
}

fn read_recent() -> Vec<Recent> {
    data_file("recent.json")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_recent(list: &[Recent]) {
    let Some(path) = data_file("recent.json") else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(path, text);
    }
}

/// Puts `place` first in the recent workspaces.
pub fn remember(place: Place) {
    let used = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut list = read_recent();
    list.retain(|r| r.place != place);
    list.insert(0, Recent { place, used });
    list.truncate(MAX_RECENT);
    write_recent(&list);
}

/// Takes `place` off the recent workspaces.
pub fn forget(place: &Place) {
    let mut list = read_recent();
    list.retain(|r| r.place != *place);
    write_recent(&list);
}

/// The session a plain `robotou` starts with: the last one used, else `default`.
pub fn last_session() -> String {
    data_file("last-session")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| text.trim().to_string())
        .filter(|name| robotou_core::session::session_path(name).is_some())
        .unwrap_or_else(|| "default".to_string())
}

/// Notes `name` as the session to start with next time.
pub fn set_last_session(name: &str) {
    if let Some(path) = data_file("last-session") {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, name);
    }
}

/// The session of a local folder: `folder-<name>-<hash of its path>`, a valid session name for
/// any path.
pub fn session_for_folder(folder: &Path) -> String {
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

/// Whether a session is a folder's own (rather than one saved under a name).
fn is_folder_session(name: &str) -> bool {
    name.starts_with("folder-")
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

/// Folders to complete `typed` with on the command line: the folders in its parent whose name
/// starts with what follows the last slash, written as typed (`~/pro` → `~/projects/`).
pub fn folder_completions(typed: &str, limit: usize) -> Vec<String> {
    let typed = typed.trim_matches('"');
    let (dir_text, prefix) = match typed.rfind(['/', '\\']) {
        Some(i) => (&typed[..=i], &typed[i + 1..]),
        None if typed == "~" => return vec!["~/".into()],
        None => ("", typed),
    };
    let dir = if dir_text.is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        expand(dir_text)
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let show_hidden = prefix.starts_with('.');
    let names = bounded_folder_names(
        entries.flatten().map(|entry| {
            (entry.file_type().is_ok_and(|kind| kind.is_dir()) || entry.path().is_dir())
                .then(|| entry.file_name().to_string_lossy().into_owned())
        }),
        prefix,
        show_hidden,
        limit,
    );
    names
        .into_iter()
        .map(|name| {
            let safe_prefix = if dir_text.is_empty() && name.starts_with('-') {
                "./"
            } else {
                dir_text
            };
            format!("{safe_prefix}{name}/")
        })
        .collect()
}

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
    let Some(dir) =
        robotou_core::session::session_path("x").and_then(|p| p.parent().map(Path::to_path_buf))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sessions: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e
                .file_name()
                .to_string_lossy()
                .strip_suffix(".json")?
                .to_string();
            (!is_folder_session(&name) && robotou_core::session::session_path(&name).is_some())
                .then_some(name)
        })
        .collect();
    sessions.sort();
    sessions
}

/// The named sessions and the folder each shows.
fn named_sessions() -> Vec<(String, Option<PathBuf>)> {
    named_session_names()
        .into_iter()
        .map(|name| {
            let root = session_root(&name);
            (name, root)
        })
        .collect()
}

/// The folder a saved session shows in its files tree.
fn session_root(name: &str) -> Option<PathBuf> {
    let path = robotou_core::session::session_path(name)?;
    let file = robotou_core::session::load_session(&path).ok()?;
    file.panes
        .iter()
        .find(|r| r.kind == robotou_core::PaneKind::Files)
        .and_then(|r| r.state.get("root")?.as_str().map(PathBuf::from))
}

/// One row of the workspace picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    OpenFolder,
    ConnectHost,
    /// A recent workspace; `current` when it is the one open.
    Recent {
        place: Place,
        current: bool,
    },
    /// A saved session under a name of its own, and its folder.
    Session {
        name: String,
        root: Option<PathBuf>,
    },
}

impl Choice {
    pub fn label(&self) -> String {
        match self {
            Choice::OpenFolder => format!("🗀 {}", tr("Open folder…")),
            Choice::ConnectHost => format!("⇄ {}", tr("Connect to host…")),
            Choice::Recent { place, current } => {
                // The name first: a long path is cut at the popup's edge.
                let (icon, name) = match place {
                    Place::Local(path) => (
                        "🗀",
                        path.file_name()
                            .map_or_else(|| tilde(path), |n| n.to_string_lossy().into_owned()),
                    ),
                    Place::Remote { target, root } => (
                        "⇄",
                        root.rsplit('/')
                            .find(|n| !n.is_empty())
                            .map_or_else(|| target.clone(), str::to_string),
                    ),
                };
                let now = if *current { " (open)" } else { "" };
                format!("{icon} {name}{now}  {}", place.label())
            }
            Choice::Session { name, root } => match root {
                Some(root) => format!("◆ session {name}  · {}", tilde(root)),
                None => format!("◆ session {name}"),
            },
        }
    }
}

/// State of the workspace picker.
#[derive(Debug, Default)]
pub struct PickerState {
    pub query: String,
    pub selected: usize,
    pub choices: Vec<Choice>,
    /// The row Delete was pressed on once: a second Delete removes it.
    pub deleting: Option<usize>,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub session: String,
    pub folder: Option<PathBuf>,
    /// A folder to select in the new workspace's files panel.
    pub select: Option<PathBuf>,
}

impl App {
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
        let mut choices = vec![Choice::OpenFolder, Choice::ConnectHost];
        let mut places = recent();
        if !places.contains(&current) {
            places.insert(0, current.clone());
        }
        choices.extend(places.into_iter().map(|place| Choice::Recent {
            current: place == current,
            place,
        }));
        choices.extend(
            named_sessions()
                .into_iter()
                .map(|(name, root)| Choice::Session { name, root }),
        );
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::Workspaces(PickerState {
            choices,
            ..PickerState::default()
        });
    }

    /// Runs a picker row.
    pub(crate) fn pick_workspace(&mut self, choice: Choice) {
        self.mode = Mode::Normal;
        match choice {
            Choice::OpenFolder => self.prompt_open_folder(),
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
                self.remote_open_at(&target, Some(root));
            }
            Choice::Session { name, root } => {
                if name == self.session_name {
                    return self.notify(t!("session {name} is open", name));
                }
                self.switch_workspace(Switch {
                    session: name,
                    folder: root.filter(|r| r.is_dir()),
                    select: None,
                });
            }
        }
    }

    /// Delete in the picker: a recent workspace is forgotten; a session, once Delete is
    /// pressed again on it, is deleted. Returns whether the row went.
    pub(crate) fn delete_workspace_choice(&mut self, state: &mut PickerState, index: usize) {
        let Some(choice) = state.choices.get(index).cloned() else {
            return;
        };
        match choice {
            Choice::Recent { current: true, .. } => self.notify(t!("that workspace is open")),
            Choice::Recent { place, .. } => {
                forget(&place);
                state.choices.remove(index);
                self.notify(t!(
                    "{place} taken off the recent list",
                    place = place.label()
                ));
            }
            Choice::Session { name, .. } if name == self.session_name => {
                self.notify(t!("session {name} is open; it cannot be deleted", name));
            }
            Choice::Session { name, .. } if state.deleting != Some(index) => {
                state.deleting = Some(index);
                self.notify(t!("press Delete again to delete session {name}", name));
                return;
            }
            Choice::Session { name, .. } => {
                match robotou_core::session::session_path(&name).map(std::fs::remove_file) {
                    Some(Ok(())) => {
                        state.choices.remove(index);
                        self.notify(t!("session {name} deleted", name));
                    }
                    Some(Err(e)) => self.notify(t!("session {name} not deleted: {e}", name, e)),
                    None => {}
                }
            }
            Choice::OpenFolder | Choice::ConnectHost => {}
        }
        state.deleting = None;
        state.selected = state.selected.min(state.matches().len().saturating_sub(1));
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

    pub(crate) fn keep_workspace_parent_confirmation(&mut self) {
        if self.repeating_workspace_parent {
            self.workspace_parent_armed = true;
        }
    }

    /// `workspace parent`: opens the parent as the workspace and selects this folder there.
    pub(crate) fn workspace_parent(&mut self) {
        let confirming = std::mem::take(&mut self.repeating_workspace_parent);
        self.workspace_parent_armed = false;
        self.quit_armed = false;
        self.workspace_switch_armed = false;
        let current = self.workspace_place();
        let parent = match self.parent_place() {
            Err(()) => return self.notify(t!("the parent folder is not known")),
            Ok(None) => return self.notify(t!("there is no parent folder")),
            Ok(Some(parent)) => parent,
        };
        match (current, parent) {
            (Place::Local(child), Place::Local(parent)) => {
                let child = match std::fs::canonicalize(child).map(strip_verbatim) {
                    Ok(child) => child,
                    Err(_) => return self.notify(t!("the parent folder is not known")),
                };
                self.workspace_switch_armed = confirming;
                self.workspace_open(&parent);
                if let Mode::Confirm(ConfirmState {
                    then: Then::Switch(switch),
                    ..
                }) = &mut self.mode
                {
                    // Asked first: agreeing opens the parent with this folder selected.
                    switch.select = Some(child.clone());
                }
                if let Some(switch) = &mut self.switch_to {
                    switch.select = Some(child);
                } else if self.workspace_switch_armed {
                    self.workspace_switch_armed = false;
                    self.workspace_parent_armed = true;
                }
            }
            (
                Place::Remote {
                    root: child_root, ..
                },
                Place::Remote { target, root },
            ) => {
                let windows = self.remote.workspace.as_ref().is_some_and(|ws| ws.windows);
                let Some(child) = remote_leaf(&child_root, windows) else {
                    return self.notify(t!("the parent folder is not known"));
                };
                self.remote_open_parent_at(&target, root, child);
            }
            _ => unreachable!("a workspace and its parent have the same kind"),
        }
    }

    /// `workspace open <folder>`: switches to the folder, with its own session (made fresh the
    /// first time).
    pub(crate) fn workspace_open(&mut self, folder: &Path) {
        let folder = match std::fs::canonicalize(folder) {
            Ok(path) if path.is_dir() => path,
            Ok(path) => return self.notify(t!("{path} is not a folder", path = path.display())),
            Err(e) => {
                return self.notify(t!(
                    "cannot open {folder}: {e}",
                    folder = folder.display(),
                    e
                ))
            }
        };
        let folder = strip_verbatim(folder);
        if self.remote.workspace.is_none() && same_folder(&self.files_root(), &folder) {
            return self.notify(t!("{folder} is open", folder = tilde(&folder)));
        }
        self.switch_workspace(Switch {
            session: session_for_folder(&folder),
            folder: Some(folder),
            select: None,
        });
    }

    /// Leaves this workspace for `to`: like quitting (unsaved files are asked about first, and
    /// the session is saved), after which the main loop starts `to`.
    pub(crate) fn switch_workspace(&mut self, to: Switch) {
        self.quit_armed = false;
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
                yes: t!("Leave without saving"),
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
        let deadline = Instant::now() + crate::remote::QUIT_WAIT;
        self.remote.cancel_opening();
        self.cancel_debug_start_before(deadline);
        // Only now: this stops running SQL.
        self.prepare_panes_to_close();
        if let Some(connection) = self.remote.connection.as_mut() {
            connection.set_auto_reconnect(false);
        }
        if let Err(err) = self.save_now() {
            self.notify(t!("session not saved: {err}", err));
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

fn remote_leaf(root: &str, windows: bool) -> Option<String> {
    let root = root.trim_end_matches(if windows {
        &['/', '\\'][..]
    } else {
        &['/'][..]
    });
    root.rsplit(if windows {
        &['/', '\\'][..]
    } else {
        &['/'][..]
    })
    .next()
    .filter(|part| !part.is_empty())
    .map(str::to_string)
}

/// Windows' `\\?\C:\…` from canonicalize, as people write it.
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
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
        assert_eq!(
            remote_leaf(r"/srv/team\project", false).as_deref(),
            Some(r"team\project")
        );
        assert_eq!(remote_leaf(r"C:\work\app", true).as_deref(), Some("app"));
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
    fn the_picker_filters_its_rows() {
        let state = PickerState {
            choices: vec![
                Choice::OpenFolder,
                Choice::ConnectHost,
                Choice::Recent {
                    place: Place::Remote {
                        target: "dev".into(),
                        root: "/srv/app".into(),
                    },
                    current: false,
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
