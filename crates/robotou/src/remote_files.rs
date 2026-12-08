//! Files of a remote workspace (M7.2): fetching a file into the local cache to edit it, saving it
//! back to the host after checking that the host's file did not change meanwhile, and the journal
//! of changes not yet on the host.
//!
//! Saving in the editor writes the local copy first, so the text is safe on this machine whatever
//! happens next; then the copy is uploaded on a worker. When the upload cannot be done (the host is
//! unreachable, say) the copy is marked *unsent*; when the host's file changed since it was
//! fetched it is marked *in conflict* and the host's file is left alone. Both are kept in a journal
//! next to the cache, so they survive closing the workspace or quitting, and a kept copy is never
//! replaced by a fetch. `remote push` retries unsent copies, `remote overwrite` replaces the
//! host's file with the open copy, and `remote revert` takes the host's file instead.
//!
//! SFTP has no compare-and-swap: between the last check and the rename a change on the host can
//! still be overwritten. The window is a few milliseconds and is documented.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;

use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::workspace_fs::RelPath;
use robotou_core::{PaneEvent, PaneKind};
use robotou_remote::{Base, RemoteFiles, StoreError, Version};
use serde::{Deserialize, Serialize};

use crate::app::App;

/// The largest remote file opened.
pub const FETCH_LIMIT: u64 = 16 * 1024 * 1024;

/// The largest SQLite database fetched for the SQL tab.
pub const DATABASE_FETCH_LIMIT: u64 = 512 * 1024 * 1024;

/// Where a local copy stands with the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CopyState {
    /// The copy is the host's file.
    OnHost,
    /// The copy has changes the host does not have yet, and uploading them failed.
    Unsent { why: String },
    /// The host's file changed since the copy was fetched; neither was replaced.
    Conflict { why: String },
}

/// One local copy: the host version it was made from, and where it stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyEntry {
    pub base: Version,
    /// Made here (by the agent) and not on the host yet: saving must not replace anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_file: bool,
    #[serde(flatten)]
    pub state: CopyState,
}

#[derive(Serialize, Deserialize, Default)]
struct JournalFile {
    version: u32,
    files: HashMap<String, CopyEntry>,
}

/// What a fetch is for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Purpose {
    Open,
    /// Open, then put the cursor here (a language server's jump).
    OpenAt {
        line: u32,
        col: u32,
    },
    /// Take the host's file, replacing the copy (`remote revert`).
    Revert,
    /// The host's watch saw the open copy change (M8-3b): take the host's file when it is not
    /// `base` any more and the open text is still `text` (nothing typed meanwhile).
    Follow {
        base: Version,
        text: String,
    },
    /// A SQLite database: opened in the SQL tab once it is here (`sql connect`).
    Database,
    /// An agent tool call that needs the file first; it is run again once the copy is here (or
    /// with `missing` set when the host has no such file).
    Agent {
        chat_id: u64,
        call_id: String,
        tool: String,
        input: serde_json::Value,
    },
}

/// An agent tool call waiting for its file's upload; answered with the upload's outcome.
#[derive(Debug, Clone)]
pub(crate) struct AgentWait {
    pub chat_id: u64,
    pub call_id: String,
    /// The answer when the upload works, e.g. `edited src/main.rs …`.
    pub done: String,
}

/// Why a fetch failed: the message, and what kind of failure it was (a missing file is not a
/// lost connection).
#[derive(Debug, Clone)]
pub(crate) struct FetchError {
    pub message: String,
    pub kind: std::io::ErrorKind,
}

type FetchResult = Result<Version, FetchError>;

/// Whether a failure means the connection to the host is gone (rather than the host refusing).
pub(crate) fn connection_lost(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        kind,
        ConnectionAborted
            | ConnectionReset
            | ConnectionRefused
            | NotConnected
            | BrokenPipe
            | TimedOut
    )
}

/// The local copies of one remote workspace.
pub struct Copies {
    cache_root: PathBuf,
    journal: PathBuf,
    /// By workspace-relative path, so the journal does not depend on where the cache is.
    pub entries: HashMap<String, CopyEntry>,
    fetching: HashMap<PathBuf, (Purpose, Receiver<FetchResult>)>,
    uploading: HashMap<PathBuf, Receiver<Result<Version, StoreError>>>,
    /// Agent calls answered when their file's upload ends.
    pub(crate) agent_waits: HashMap<PathBuf, AgentWait>,
    /// `remote diff`: the host's text being read, without touching the copy.
    pub(crate) diffs: HashMap<PathBuf, Receiver<Result<Vec<u8>, String>>>,
    /// Copies saved again while their upload was running: uploaded once more after it.
    again: HashSet<PathBuf>,
    /// Databases fetched for the SQL tab this session: connecting again uses the copy, which
    /// may be open (fetching would replace the file under the open connection).
    pub(crate) databases: HashSet<PathBuf>,
    /// Fetches, saves and diffs still running when their file moved, with the file's new path. The
    /// worker uses the place the file left: its result is not recorded there.
    left_behind: HashMap<PathBuf, PathBuf>,
}

impl CopyEntry {
    /// Whether the host has this text, so that nothing is lost with the copy.
    fn is_the_hosts(&self) -> bool {
        self.state == CopyState::OnHost && !self.new_file
    }
}

/// What moving the copies under a moved path did.
#[derive(Default)]
struct MoveOutcome {
    /// Cache paths (old, new) of the copies that moved: the editors follow these.
    moved: Vec<(PathBuf, PathBuf)>,
    /// Workspace paths of copies that could not move and stay at the old place.
    stayed: Vec<String>,
    /// The first reason a copy stayed.
    why: String,
    /// Of those, the databases that are in use.
    databases: Vec<String>,
    /// Workspace paths where an older copy with unsent changes was put aside.
    kept: Vec<String>,
    /// Agent calls that were waiting for a save of a file that moved.
    waiting: Vec<(u64, String)>,
}

impl Copies {
    /// The copies under `cache_root`, with the journal read back. A journal that cannot be read
    /// is reported, and kept aside rather than overwritten.
    pub fn load(cache_root: &Path) -> (Copies, Option<String>) {
        let name = cache_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let journal = cache_root.with_file_name(format!("{name}.robotou-journal.json"));
        let mut problem = None;
        let entries = match std::fs::read_to_string(&journal) {
            Ok(text) => match serde_json::from_str::<JournalFile>(&text) {
                Ok(file) => file.files,
                Err(err) => {
                    let aside = journal.with_extension("json.unreadable");
                    let _ = std::fs::rename(&journal, &aside);
                    problem = Some(t!(
                        "the remote journal was unreadable ({err}); kept as {aside}",
                        err,
                        aside = aside.display()
                    ));
                    HashMap::new()
                }
            },
            Err(_) => HashMap::new(),
        };
        (
            Copies {
                cache_root: cache_root.to_path_buf(),
                journal,
                entries,
                fetching: HashMap::new(),
                uploading: HashMap::new(),
                agent_waits: HashMap::new(),
                diffs: HashMap::new(),
                again: HashSet::new(),
                databases: HashSet::new(),
                left_behind: HashMap::new(),
            },
            problem,
        )
    }

    fn save(&self) -> Result<(), String> {
        let file = JournalFile {
            version: 1,
            files: self.entries.clone(),
        };
        let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        write_atomically(&self.journal, text.as_bytes()).map_err(|e| {
            t!(
                "cannot write {journal}: {e}",
                journal = self.journal.display(),
                e
            )
        })
    }

    /// The workspace path of the cache path `path`, when it is one.
    pub fn rel(&self, path: &Path) -> Option<RelPath> {
        if !path.starts_with(&self.cache_root) {
            return None;
        }
        RelPath::from_local(&self.cache_root, path).ok()
    }

    /// How many copies the host does not have: unsent or in conflict.
    pub fn not_on_host(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.state != CopyState::OnHost)
            .count()
    }

    /// How many copies have changes that did not reach the host (not counting conflicts).
    pub fn unsent(&self) -> usize {
        self.entries
            .values()
            .filter(|e| matches!(e.state, CopyState::Unsent { .. }))
            .count()
    }

    /// Whether `path` is being saved to the host right now.
    pub(crate) fn uploading_now(&self, path: &Path) -> bool {
        self.uploading.contains_key(path)
    }

    /// Saves `path` again once its save in progress ends (it changed meanwhile).
    pub(crate) fn again_after(&mut self, path: &Path) {
        self.again.insert(path.to_path_buf());
    }

    /// Whether a file at or under `path` is being fetched or saved, also from where it was before it
    /// moved.
    fn in_flight_under(&self, path: &Path) -> bool {
        let under = |key: &PathBuf| key.starts_with(path);
        self.fetching.keys().any(under)
            || self.uploading.keys().any(under)
            || self.agent_waits.keys().any(under)
            || self.left_behind.values().any(under)
    }

    /// The workspace path `from` (a file or a folder) moved to `to` on the host: its copies move
    /// to the new place in the cache, one by one, so one that cannot move does not hold the
    /// others back. A copy that cannot move stays at the old place and is marked in conflict,
    /// which keeps its text and stops a save from writing the old name on the host again.
    fn follow_move(
        &mut self,
        from: &RelPath,
        to: &RelPath,
        open: &HashSet<PathBuf>,
    ) -> MoveOutcome {
        let mut out = MoveOutcome::default();
        let (old_dir, new_dir) = (self.local(from.as_str()), self.local(to.as_str()));
        self.leave_behind(&old_dir, &new_dir, &mut out);
        let under = format!("{}/", from.as_str());
        // An open file without an entry (a new one, or saved here only) follows too.
        let opened = open.iter().filter_map(|path| self.rel(path));
        let keys: std::collections::BTreeSet<String> = self
            .entries
            .keys()
            .cloned()
            .chain(opened.map(|rel| rel.as_str().to_string()))
            .filter(|key| key.as_str() == from.as_str() || key.starts_with(&under))
            .collect();
        for key in keys {
            let new_key = format!("{}{}", to.as_str(), &key[from.as_str().len()..]);
            let (old, new) = (self.local(&key), self.local(&new_key));
            if let Err(why) = self.move_copy(&key, &new_key, (&old, &new), open, &mut out) {
                self.stay(&key, &new_key, why, &mut out);
            }
        }
        remove_empty_dirs(&old_dir);
        out
    }

    /// Moves one copy; the error says why it stays.
    fn move_copy(
        &mut self,
        key: &str,
        new_key: &str,
        (old, new): (&Path, &Path),
        open: &HashSet<PathBuf>,
        out: &mut MoveOutcome,
    ) -> Result<(), String> {
        let entry = self.entries.get(key).cloned();
        if self.databases.contains(old) {
            // It may be open in the SQL tab, and a file moved under a connection is lost to it.
            if !entry.as_ref().is_some_and(CopyEntry::is_the_hosts) {
                return Err(t!("the database is in use in the SQL tab"));
            }
            out.databases.push(key.to_string());
            return Ok(());
        }
        let on_disk = std::fs::symlink_metadata(old).is_ok();
        if !on_disk && !open.contains(old) {
            // Nothing is cached any more: there is nothing to move.
            self.entries.remove(key);
            return Ok(());
        }
        if self.databases.contains(new) {
            // Left here by an earlier move and maybe still open: what is written to it would be lost.
            return Err(t!("the database is in use in the SQL tab"));
        }
        // An empty folder left by an earlier move is not in the way.
        let _ = std::fs::remove_dir(new);
        // On a disk that ignores case `a.rs` renamed to `A.rs` finds itself at the new place.
        let itself = old
            .canonicalize()
            .ok()
            .is_some_and(|old| new.canonicalize().ok() == Some(old));
        if !itself && std::fs::symlink_metadata(new).is_ok() {
            // The host had nothing at the new place (a rename never replaces), so this is left over
            // from an earlier file of that name.
            if open.contains(new) {
                return Err(t!("a file open at the new place is in the way"));
            }
            // Without an entry it was saved here only: this is all there is of it.
            let the_hosts = self
                .entries
                .get(new_key)
                .is_some_and(CopyEntry::is_the_hosts);
            if the_hosts {
                std::fs::remove_file(new).map_err(|e| e.to_string())?;
            } else {
                let kept = self.set_aside(new_key, new).map_err(|e| e.to_string())?;
                out.kept.push(kept);
            }
        }
        if let Some(dir) = new.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        if on_disk {
            std::fs::rename(old, new).map_err(|e| e.to_string())?;
        }
        self.entries.remove(key);
        // Whatever was known of an earlier file of that name is not about this one.
        self.entries.remove(new_key);
        if let Some(entry) = entry {
            self.entries.insert(new_key.to_string(), entry);
        }
        out.moved.push((old.to_path_buf(), new.to_path_buf()));
        Ok(())
    }

    /// Renames the copy at `key` (`path`) to a free name next to it. Its entry says that it is here
    /// only, so that nothing sends it to the host or fetches over it. Returns the workspace path it has
    /// now.
    fn set_aside(&mut self, key: &str, path: &Path) -> std::io::Result<String> {
        for n in 1.. {
            let suffix = if n == 1 {
                ".robotou-kept".to_string()
            } else {
                format!(".robotou-kept{n}")
            };
            let aside_key = format!("{key}{suffix}");
            let aside = self.local(&aside_key);
            if std::fs::symlink_metadata(&aside).is_ok() || self.entries.contains_key(&aside_key) {
                continue;
            }
            std::fs::rename(path, &aside)?;
            let base = self.entries.remove(key).map(|entry| entry.base);
            self.entries.insert(
                aside_key.clone(),
                CopyEntry {
                    base: base.unwrap_or(Version::of(&[], None)),
                    new_file: false,
                    state: CopyState::Conflict {
                        why: t!("kept from an earlier {name}", name = key),
                    },
                },
            );
            return Ok(aside_key);
        }
        unreachable!("an endless range")
    }

    /// The copy `key` stays where it is: its text is kept, and it is in conflict, so that a save
    /// does not put the old name on the host again.
    fn stay(&mut self, key: &str, new_key: &str, why: String, out: &mut MoveOutcome) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.new_file = false;
            entry.state = CopyState::Conflict {
                why: t!("moved on the host to {to}", to = new_key),
            };
        }
        if out.why.is_empty() {
            out.why = why;
        }
        out.stayed.push(key.to_string());
    }

    /// Marks what is running for files at or under `old_dir`: its result belongs to a place that
    /// is gone. An agent call waiting for a save there is taken out to be answered.
    fn leave_behind(&mut self, old_dir: &Path, new_dir: &Path, out: &mut MoveOutcome) {
        let moved: Vec<(PathBuf, PathBuf)> = self
            .uploading
            .keys()
            .chain(self.fetching.keys())
            .chain(self.diffs.keys())
            .filter_map(|path| {
                let rest = path.strip_prefix(old_dir).ok()?;
                Some((path.clone(), new_dir.join(rest)))
            })
            .collect();
        self.left_behind.extend(moved);
        self.again.retain(|path| !path.starts_with(old_dir));
        let waits: Vec<PathBuf> = self
            .agent_waits
            .keys()
            .filter(|path| path.starts_with(old_dir))
            .cloned()
            .collect();
        for path in waits {
            if let Some(wait) = self.agent_waits.remove(&path) {
                out.waiting.push((wait.chat_id, wait.call_id));
            }
        }
    }

    /// Files being fetched or saved.
    pub fn busy(&self) -> (usize, usize) {
        (self.fetching.len(), self.uploading.len())
    }

    /// The cache path of the workspace path `rel`.
    /// Where a database path typed in a remote workspace is: its copy here and its path in the
    /// workspace. `None` for a path outside the workspace (or a local file that exists), which
    /// is opened here as typed.
    fn database_target(&self, typed: &str, root: &str) -> Option<(PathBuf, RelPath)> {
        let typed = typed.trim();
        let path = Path::new(typed);
        let rel = if path.starts_with(&self.cache_root) {
            self.rel(path)?
        } else if typed.starts_with('/') {
            if path.exists() {
                return None;
            }
            let inside = typed.strip_prefix(root.trim_end_matches('/'))?;
            RelPath::parse(inside.trim_start_matches('/')).ok()?
        } else {
            RelPath::parse(typed.trim_start_matches("./")).ok()?
        };
        Some((rel.to_local(&self.cache_root), rel))
    }

    fn local(&self, rel: &str) -> PathBuf {
        RelPath::parse(rel)
            .map(|r| r.to_local(&self.cache_root))
            .unwrap_or_else(|_| self.cache_root.join(rel))
    }
}

impl App {
    pub(crate) fn copies(&mut self) -> Option<&mut Copies> {
        self.remote.workspace.as_mut().map(|ws| &mut ws.copies)
    }

    /// Opens a cached copy of a remote file, fetching it first unless a copy with changes the
    /// host does not have is kept, or it is already open. Returns false for files that are not
    /// in the remote workspace.
    pub(crate) fn fetch_remote_file(&mut self, path: &Path) -> bool {
        let Some(copies) = self.copies() else {
            return false;
        };
        let Some(rel) = copies.rel(path) else {
            return false;
        };
        let kept = copies
            .entries
            .get(rel.as_str())
            .filter(|e| e.state != CopyState::OnHost && path.is_file())
            .cloned();
        let open = self
            .panes
            .values()
            .any(|p| p.open_file_text(path).is_some());
        if let Some(entry) = kept {
            self.show_remote_copy(path);
            self.notify(match entry.state {
                CopyState::Conflict { why } => t!(
                    "{rel}: not on the host ({why}); remote overwrite or remote revert",
                    rel = rel.as_str(),
                    why
                ),
                _ => t!(
                    "{rel}: your changes are not on the host yet; remote push sends them",
                    rel = rel.as_str()
                ),
            });
            return true;
        }
        if open {
            // Fetching again would change the version a save is checked against.
            self.show_remote_copy(path);
            return true;
        }
        self.start_fetch(path, rel, Purpose::Open);
        true
    }

    fn show_remote_copy(&mut self, path: &Path) {
        let arg = path.to_string_lossy().into_owned();
        self.show_in_editor("editor.open_remote_copy", vec![arg]);
    }

    fn show_remote_copy_at(&mut self, path: &Path, line: u32, col: u32) {
        self.show_remote_copy(path);
        let arg = path.to_string_lossy().into_owned();
        self.show_in_editor(
            "editor.open_at",
            vec![arg, line.to_string(), col.to_string()],
        );
    }

    /// For a path in the remote workspace: whether a copy is here to work on (open in the
    /// editor, or recorded and on disk, or made here and not on the host yet). `None` for any
    /// other path.
    pub(crate) fn remote_copy_ready(&self, path: &Path) -> Option<bool> {
        let ws = self.remote.workspace.as_ref()?;
        let rel = ws.copies.rel(path)?;
        if self
            .panes
            .values()
            .any(|p| p.open_file_text(path).is_some())
        {
            return Some(true);
        }
        Some(
            ws.copies
                .entries
                .get(rel.as_str())
                .is_some_and(|e| e.new_file || path.is_file()),
        )
    }

    /// Opens a remote file at a position (a language server's jump), fetching it first when it
    /// is not here. Returns false for paths outside the remote workspace.
    pub(crate) fn open_remote_at(&mut self, path: &Path, line: u32, col: u32) -> bool {
        match self.remote_copy_ready(path) {
            None => false,
            Some(true) => {
                self.show_remote_copy_at(path, line, col);
                true
            }
            Some(false) => {
                if let Some(rel) = self.copies().and_then(|c| c.rel(path)) {
                    self.start_fetch(path, rel, Purpose::OpenAt { line, col });
                }
                true
            }
        }
    }

    /// `sql connect` / `sql create` in a remote workspace, for a database in it: the file is on
    /// the host, so its copy is fetched first and opened when it is here; writes to it are sent
    /// back like a saved file. Returns false (nothing done) for paths to open as typed.
    pub(crate) fn remote_sql_open(&mut self, id: &str, args: &[String]) -> bool {
        if args.is_empty() {
            return false;
        }
        let Some(ws) = self.remote.workspace.as_ref() else {
            return false;
        };
        let Some((local, rel)) = ws.copies.database_target(&args.join(" "), &ws.root) else {
            return false;
        };
        let arg = vec![local.to_string_lossy().into_owned()];
        if let Some(parent) = local.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if id == "sql.create" {
            self.record_new_copy(&local);
            if let Some(copies) = self.copies() {
                copies.databases.insert(local.clone());
            }
            return self.open_database_copy("sql.create", arg);
        }
        let copies = self.copies().expect("remote workspace");
        let unsent = copies
            .entries
            .get(rel.as_str())
            .is_some_and(|e| e.state != CopyState::OnHost)
            && local.is_file();
        if copies.databases.contains(&local) || unsent {
            if unsent {
                self.notify(t!(
                    "{rel}: your changes are not on the host yet; remote push sends them",
                    rel = rel.as_str()
                ));
            }
            return self.open_database_copy("sql.connect", arg);
        }
        self.notify(t!("{rel}: fetching from the host…", rel = rel.as_str()));
        self.start_fetch(&local, rel, Purpose::Database);
        true
    }

    /// Opens the database copy in the SQL tab, reporting what goes wrong.
    fn open_database_copy(&mut self, id: &str, args: Vec<String>) -> bool {
        if let Err(err) = self.run_sql_command(id, args) {
            self.notify(format!("{err:#}"));
        }
        true
    }

    pub(crate) fn start_fetch(&mut self, path: &Path, rel: RelPath, purpose: Purpose) {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        if ws.copies.fetching.contains_key(path) {
            return;
        }
        let (tx, rx) = channel();
        let files = ws.files();
        let local = path.to_path_buf();
        let limit = if purpose == Purpose::Database {
            DATABASE_FETCH_LIMIT
        } else {
            FETCH_LIMIT
        };
        std::thread::spawn(move || {
            let result = files
                .fetch(&rel, limit)
                .map_err(|e| FetchError {
                    message: t!("cannot open {rel}: {e}", rel = rel.as_str(), e),
                    kind: e.kind(),
                })
                .and_then(|fetched| {
                    write_atomically(&local, &fetched.data).map_err(|e| FetchError {
                        message: t!("cannot cache {local}: {e}", local = local.display(), e),
                        kind: e.kind(),
                    })?;
                    Ok(fetched.version)
                });
            let _ = tx.send(result);
        });
        ws.copies.fetching.insert(path.to_path_buf(), (purpose, rx));
    }

    /// `files.rename` and `files.move`: in a host's workspace they wait while a file under the entry
    /// is being fetched or saved, since the worker would then use the place the file is leaving (a
    /// save would write the old name on the host again). The pane does the move.
    pub(crate) fn relocate_entry(&mut self, id: &str, args: &[String]) {
        let at = args.iter().position(|w| w == "--to" || w == "--into");
        let source = at.map(|at| args[..at].join(" "));
        if let (Some(copies), Some(source)) = (self.copies(), source) {
            let source = source.trim().trim_end_matches('/');
            if let Ok(rel) = RelPath::parse(source).map(|rel| rel.to_local(&copies.cache_root)) {
                if !source.is_empty() && copies.in_flight_under(&rel) {
                    self.notify(t!(
                        "not moved: files of {path} are being fetched or saved; try again in a moment",
                        path = source
                    ));
                    return;
                }
            }
        }
        self.offer_to_panes(id, args);
    }

    /// The files panel moved or renamed `from` to `to`. Locally, editors follow it. On a host the
    /// rename is done; the local copies follow it, and then the editors.
    pub(crate) fn moved(&mut self, from: PathBuf, to: PathBuf) {
        if self.remote.workspace.is_none() {
            self.replace_path_moved(&from, &to);
            let destination = to.clone();
            self.broadcast(&PaneEvent::Moved { from, to });
            let moved: Vec<String> = self
                .panes
                .values()
                .flat_map(|pane| pane.open_file_paths())
                .filter(|path| {
                    path.starts_with(&destination) || robotou_core::same_file(path, &destination)
                })
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if !moved.is_empty() {
                self.files_changed(&moved);
            }
            return;
        }
        let root = self.files_root();
        let (Ok(from_rel), Ok(to_rel)) = (
            RelPath::from_local(&root, &from),
            RelPath::from_local(&root, &to),
        ) else {
            return;
        };
        // A copy cannot replace an open file of the new place: it would be two buffers of one path.
        let open: HashSet<PathBuf> = self
            .panes
            .values()
            .flat_map(|pane| pane.open_file_paths())
            .collect();
        let Some(copies) = self.copies() else { return };
        let outcome = copies.follow_move(&from_rel, &to_rel, &open);
        let waiting = outcome.waiting;
        if let Err(message) = copies.save() {
            self.notify(message);
        }
        // Only what moved: a copy that stayed keeps its buffers on the old path, with their text.
        for (from, to) in outcome.moved {
            self.broadcast(&PaneEvent::Moved { from, to });
        }
        for (chat_id, call_id) in waiting {
            let said = t!("the file moved on the host while it was being saved");
            self.answer_agent(chat_id, call_id, false, said);
        }
        // One message: a later one would replace the earlier.
        let mut said = Vec::new();
        if !outcome.stayed.is_empty() {
            said.push(t!(
                "{files}: moved on the host, but the local copy stays at the old place ({why}); \
                 your text is kept here and is not on the host: copy it into the file at the new place",
                files = outcome.stayed.join(", "),
                why = outcome.why
            ));
        }
        if !outcome.databases.is_empty() {
            said.push(t!(
                "{files}: moved on the host; the database copy is in use in the SQL tab and stays \
                 where it is: connect to the new path to fetch it again",
                files = outcome.databases.join(", ")
            ));
        }
        if !outcome.kept.is_empty() {
            said.push(t!(
                "an older copy with changes not on the host was in the way of the move; kept as {files}",
                files = outcome.kept.join(", ")
            ));
        }
        if !said.is_empty() {
            self.notify(said.join(" | "));
        }
    }

    /// `files.delete_now <path>`, the second Delete in the files panel: deletes it, unless text that
    /// is nowhere else would be lost.
    pub(crate) fn delete_entry(&mut self, args: &[String]) {
        let [path] = args else { return };
        let gone = Path::new(path);
        let name = |path: &Path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let unsaved: Vec<String> = self
            .unsaved_under(gone)
            .iter()
            .map(|path| name(path))
            .collect();
        if !unsaved.is_empty() {
            self.notify(t!(
                "not deleted: unsaved changes in {files}; save or close first",
                files = unsaved.join(", ")
            ));
            return;
        }
        let unsent: Vec<String> = self.copies().map_or_else(Vec::new, |copies| {
            let mut unsent: Vec<String> = copies
                .entries
                .iter()
                .filter(|(key, entry)| {
                    let local = copies.cache_root.join(key);
                    local.starts_with(gone)
                        && (entry.state != CopyState::OnHost || copies.uploading_now(&local))
                })
                .map(|(key, _)| key.clone())
                .collect();
            unsent.sort();
            unsent
        });
        if !unsent.is_empty() {
            self.notify(t!(
                "not deleted: your changes to {files} are not on the host; remote push or remote revert first",
                files = unsent.join(", ")
            ));
            return;
        }
        self.offer_to_panes("files.delete_now", args);
    }

    /// Files at or under `path` with unsaved changes in an editor.
    fn unsaved_under(&self, path: &Path) -> Vec<PathBuf> {
        self.panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .map(|(file, _)| file)
            .filter(|file| file.starts_with(path))
            .collect()
    }

    /// The files panel deleted `path`: its open files close, and a host's local copies go.
    pub(crate) fn removed(&mut self, path: &Path) {
        self.broadcast(&PaneEvent::Removed(path.to_path_buf()));
        // Typed while it was being deleted: that copy is all there is.
        if !self.unsaved_under(path).is_empty() {
            return;
        }
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        let root = copies.cache_root.clone();
        copies
            .entries
            .retain(|key, _| !root.join(key).starts_with(path));
        // A database may still be open in the SQL tab.
        if !copies.databases.iter().any(|db| db.starts_with(path)) {
            let _ = robotou_core::workspace_fs::remove_local(&root, &rel);
        }
        if let Err(message) = copies.save() {
            self.notify(message);
        }
    }

    /// The editor saved `path`: when it is a remote copy, send it to the host.
    pub(crate) fn remote_file_saved(&mut self, path: &Path) {
        let Some(copies) = self.copies() else {
            return;
        };
        let Some(rel) = copies.rel(path) else {
            return;
        };
        let Some(entry) = copies.entries.get(rel.as_str()).cloned() else {
            self.notify(t!(
                "{rel}: saved here only; it was not opened from the host",
                rel = rel.as_str()
            ));
            return;
        };
        if copies.uploading.contains_key(path) {
            copies.again.insert(path.to_path_buf());
            return;
        }
        let base = match entry.state {
            _ if entry.new_file => Base::New,
            CopyState::Conflict { why } => {
                self.notify(t!(
                    "{rel}: saved here, not on the host ({why}); remote overwrite or remote revert",
                    rel = rel.as_str(),
                    why
                ));
                return;
            }
            _ => Base::Version(entry.base),
        };
        self.start_upload(path, rel, base);
    }

    pub(crate) fn start_upload(&mut self, path: &Path, rel: RelPath, base: Base) {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        let (tx, rx) = channel();
        let files: Arc<dyn RemoteFiles> = ws.files();
        let local = path.to_path_buf();
        std::thread::spawn(move || {
            let result = std::fs::read(&local)
                .map_err(StoreError::Failed)
                .and_then(|data| files.store(&rel, &data, base));
            let _ = tx.send(result);
        });
        ws.copies.uploading.insert(path.to_path_buf(), rx);
    }

    /// `remote push`: tries again to send every unsent copy.
    pub(crate) fn remote_push(&mut self) {
        let Some(copies) = self.copies() else {
            self.notify(t!("no remote workspace is open"));
            return;
        };
        let unsent: Vec<(PathBuf, RelPath, Base)> = copies
            .entries
            .iter()
            .filter(|(_, e)| matches!(e.state, CopyState::Unsent { .. }))
            .filter_map(|(rel, e)| {
                let path = copies.local(rel);
                let rel = RelPath::parse(rel).ok()?;
                let base = if e.new_file {
                    Base::New
                } else {
                    Base::Version(e.base)
                };
                (!copies.uploading.contains_key(&path)).then_some((path, rel, base))
            })
            .collect();
        let conflicts = copies
            .entries
            .values()
            .filter(|e| matches!(e.state, CopyState::Conflict { .. }))
            .count();
        let started = unsent.len();
        for (path, rel, base) in unsent {
            self.start_upload(&path, rel, base);
        }
        let mut message = t!("sending {started} file(s) to the host", started);
        if conflicts > 0 {
            message.push_str(&t!(
                "; {conflicts} in conflict need remote overwrite or remote revert",
                conflicts
            ));
        }
        self.notify(message);
    }

    /// The remote copy in the editor that has (or last had) focus, with its workspace path.
    fn active_remote_copy(&mut self) -> Option<(PathBuf, RelPath)> {
        let path = self
            .location_pane()
            .and_then(|id| self.panes.get(&id))
            .and_then(|pane| pane.location())
            .map(|(path, _)| path);
        let Some(path) = path else {
            self.notify(t!("open a file of the remote workspace first"));
            return None;
        };
        match self.copies().and_then(|c| c.rel(&path)) {
            Some(rel) => Some((path, rel)),
            None => {
                self.notify(t!("{path} is not a remote file", path = path.display()));
                None
            }
        }
    }

    /// Whether the editor holds unsaved text for `path`.
    fn has_unsaved_text(&self, path: &Path) -> bool {
        let on_disk = std::fs::read_to_string(path).ok();
        self.panes
            .values()
            .filter_map(|p| p.open_file_text(path))
            .any(|text| Some(&text) != on_disk.as_ref())
    }

    /// `remote overwrite`: replaces the host's file with the open copy, whatever it is now.
    pub(crate) fn remote_overwrite(&mut self) {
        let Some((path, rel)) = self.active_remote_copy() else {
            return;
        };
        if self.has_unsaved_text(&path) {
            self.notify(t!("{rel}: save it first", rel = rel.as_str()));
            return;
        }
        self.notify(t!("{rel}: replacing the host's file", rel = rel.as_str()));
        self.start_upload(&path, rel, Base::Any);
    }

    /// `remote diff`: the host's current text against the open copy, in a read-only tab, to
    /// decide a conflict (or see what a save would change). The copy is not touched.
    pub(crate) fn remote_diff(&mut self) {
        let Some((path, rel)) = self.active_remote_copy() else {
            return;
        };
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        let (tx, rx) = channel();
        let files = ws.files();
        std::thread::spawn(move || {
            let result = match files.fetch(&rel, FETCH_LIMIT) {
                Ok(fetched) => Ok(fetched.data),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(t!(
                    "cannot read {rel} from the host: {e}",
                    rel = rel.as_str(),
                    e
                )),
            };
            let _ = tx.send(result);
        });
        ws.copies.diffs.insert(path, rx);
    }

    fn diff_done(&mut self, path: &Path, result: Result<Vec<u8>, String>) {
        let host = match result {
            Ok(data) => String::from_utf8_lossy(&data).into_owned(),
            Err(message) => return self.notify(message),
        };
        let rel = self
            .copies()
            .and_then(|c| c.rel(path))
            .map(|r| r.as_str().to_string())
            .unwrap_or_default();
        let mine = self.current_text(path).unwrap_or_default();
        let lines = robotou_agent::diff::preview(&host, &mine);
        if lines.is_empty() {
            return self.notify(t!("{rel}: the same on the host and here", rel));
        }
        let text = format!(
            "{rel}: - on the host, + yours\n/remote overwrite keeps yours, remote revert takes \
             the host's\n\n{}\n",
            lines.join("\n")
        );
        self.show_in_editor(
            "editor.open_scratch",
            vec![format!("host ↔ yours: {rel}"), "diff".into(), text],
        );
    }

    /// The host's watch saw the open copy `path` change: when the copy is the host's file and
    /// nothing is unsaved here, the host's file is fetched and shown. With unsaved changes it is
    /// left alone: saving finds the host's change and asks.
    pub(crate) fn remote_follow_host(&mut self, path: &Path) {
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        if copies.fetching.contains_key(path) || copies.uploading.contains_key(path) {
            return;
        }
        let base = match copies.entries.get(rel.as_str()) {
            Some(entry) if entry.state == CopyState::OnHost && !entry.new_file => entry.base,
            _ => return,
        };
        if self.has_unsaved_text(path) {
            return;
        }
        let Some(text) = self.panes.values().find_map(|p| p.open_file_text(path)) else {
            return;
        };
        self.start_fetch(path, rel, Purpose::Follow { base, text });
    }

    /// Reads the copy at `path` again in every editor that has it open.
    fn reload_in_editors(&mut self, path: &Path) {
        let arg = path.to_string_lossy().into_owned();
        let editors: Vec<_> = self
            .panes
            .iter()
            .filter(|(_, p)| p.kind() == PaneKind::Editor)
            .map(|(id, _)| *id)
            .collect();
        for id in editors {
            let mut ctx = robotou_core::Ctx::new();
            if let Some(pane) = self.panes.get_mut(&id) {
                pane.run_command("editor.reload_path", std::slice::from_ref(&arg), &mut ctx);
            }
            self.process_requests(ctx.take_requests());
        }
    }

    /// `remote revert`: takes the host's file, replacing the open copy.
    pub(crate) fn remote_revert(&mut self) {
        let Some((path, rel)) = self.active_remote_copy() else {
            return;
        };
        if self.has_unsaved_text(&path) {
            self.notify(t!(
                "{rel}: has unsaved changes; save or undo them first",
                rel = rel.as_str()
            ));
            return;
        }
        self.start_fetch(&path, rel, Purpose::Revert);
    }

    /// Applies finished fetches and uploads; true when something changed.
    pub(crate) fn poll_remote_files(&mut self) -> bool {
        let Some(copies) = self.copies() else {
            return false;
        };
        let fetched = finished_fetches(&mut copies.fetching);
        let uploaded = finished_uploads(&mut copies.uploading);
        let mut diffed = Vec::new();
        copies.diffs.retain(|path, rx| match rx.try_recv() {
            Ok(result) => {
                diffed.push((path.clone(), result));
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        });
        if fetched.is_empty() && uploaded.is_empty() && diffed.is_empty() {
            return false;
        }
        for (path, result) in diffed {
            if self.left_behind(&path).is_none() {
                self.diff_done(&path, result);
            }
        }
        for (path, purpose, result) in fetched {
            match self.left_behind(&path) {
                Some(_) => self.fetch_left_behind(&path, purpose),
                None => self.fetch_done(&path, purpose, result),
            }
        }
        for (path, result) in uploaded {
            match self.left_behind(&path) {
                Some(new) => self.upload_left_behind(&path, &new, result),
                None => self.upload_done(&path, result),
            }
        }
        if let Some(copies) = self.copies() {
            // A note serves every job that was running for the file, so it goes with the last.
            let Copies {
                left_behind,
                fetching,
                uploading,
                diffs,
                ..
            } = copies;
            left_behind.retain(|path, _| {
                fetching.contains_key(path)
                    || uploading.contains_key(path)
                    || diffs.contains_key(path)
            });
        }
        if let Some(Err(err)) = self.copies().map(|c| c.save()) {
            self.notify(err);
        }
        true
    }

    /// Where `path` went when its file moved while a job for it was running.
    fn left_behind(&mut self, path: &Path) -> Option<PathBuf> {
        self.copies()?.left_behind.get(path).cloned()
    }

    /// A fetch ended for a file that moved on the host meanwhile. What it wrote at the old place
    /// is removed, unless a copy lives there (it stayed), and nothing is recorded.
    fn fetch_left_behind(&mut self, path: &Path, purpose: Purpose) {
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        if !copies.entries.contains_key(rel.as_str()) {
            let _ = std::fs::remove_file(path);
        }
        let said = t!(
            "{rel}: it moved on the host while it was being read; open it again from the new place",
            rel = rel.as_str()
        );
        if let Purpose::Agent {
            chat_id, call_id, ..
        } = purpose
        {
            return self.answer_agent(chat_id, call_id, false, said);
        }
        self.notify(said);
    }

    /// A save ended for a file that moved on the host meanwhile. It may have written the old name
    /// on the host again, so what the host has under the new name is not known: the copy at the
    /// new place is marked unsent, which `remote push` or a save sends, and checked then.
    fn upload_left_behind(&mut self, path: &Path, new: &Path, result: Result<Version, StoreError>) {
        let Some(copies) = self.copies() else { return };
        let (Some(old_rel), Some(new_rel)) = (copies.rel(path), copies.rel(new)) else {
            return;
        };
        let why = t!("it moved on the host while it was being saved");
        if let Some(entry) = copies.entries.get_mut(new_rel.as_str()) {
            // What the host stored is the base for the next save: it moved along with the file,
            // unless the save made the old name again, which that save finds out.
            if let Ok(version) = &result {
                entry.base = *version;
                entry.new_file = false;
            }
            if !matches!(entry.state, CopyState::Conflict { .. }) {
                entry.state = CopyState::Unsent { why };
            }
        }
        self.notify(t!(
            "{new}: it moved while it was being saved; save it again or remote push, and check \
             that {old} is not on the host",
            new = new_rel.as_str(),
            old = old_rel.as_str()
        ));
    }

    fn fetch_done(&mut self, path: &Path, purpose: Purpose, result: FetchResult) {
        if let Purpose::Agent {
            chat_id,
            call_id,
            tool,
            input,
        } = purpose
        {
            let missing = match &result {
                Ok(version) => {
                    self.record_copy(path, *version);
                    false
                }
                Err(e) => e.kind == std::io::ErrorKind::NotFound,
            };
            if let Err(e) = &result {
                if connection_lost(e.kind) {
                    self.remote_check_connection();
                }
            }
            let result = result.map_err(|e| e.message);
            return self.remote_agent_after_fetch(chat_id, call_id, &tool, &input, result, missing);
        }
        if let Purpose::Follow { base, text } = &purpose {
            // Gone from the host, or not reachable: nothing to show; the next change says more.
            let Ok(version) = result else { return };
            let unchanged = version == *base;
            let typed = self
                .panes
                .values()
                .find_map(|p| p.open_file_text(path))
                .as_ref()
                != Some(text);
            // Typed meanwhile: the old version stays the base, so saving finds the host's change.
            if !unchanged && !typed {
                self.record_copy(path, version);
                self.reload_in_editors(path);
            }
            return;
        }
        let version = match result {
            Ok(version) => version,
            Err(e) => return self.fetch_failed(path, &purpose, e),
        };
        self.record_copy(path, version);
        let Some(rel) = self.copies().and_then(|c| c.rel(path)) else {
            return;
        };
        match purpose {
            Purpose::Open => self.show_remote_copy(path),
            Purpose::Database => {
                if let Some(copies) = self.copies() {
                    copies.databases.insert(path.to_path_buf());
                }
                self.open_database_copy("sql.connect", vec![path.to_string_lossy().into_owned()]);
            }
            Purpose::OpenAt { line, col } => self.show_remote_copy_at(path, line, col),
            Purpose::Revert => {
                self.reload_in_editors(path);
                self.notify(t!("{rel}: took the host's file", rel = rel.as_str()));
            }
            Purpose::Agent { .. } | Purpose::Follow { .. } => unreachable!("handled above"),
        }
    }

    /// A fetch failed. When the host cannot be reached and a copy of the file is in the cache,
    /// the copy opens, so work goes on offline; saving keeps it here until the host is back.
    fn fetch_failed(&mut self, path: &Path, purpose: &Purpose, e: FetchError) {
        let lost = connection_lost(e.kind);
        if lost {
            self.remote_check_connection();
        }
        let has_copy = path.is_file()
            && self
                .copies()
                .and_then(|c| c.rel(path).map(|rel| c.entries.contains_key(rel.as_str())))
                .unwrap_or(false);
        if *purpose == Purpose::Open && e.kind != std::io::ErrorKind::NotFound && has_copy {
            self.show_remote_copy(path);
            let rel = self
                .copies()
                .and_then(|c| c.rel(path))
                .map(|r| r.as_str().to_string())
                .unwrap_or_default();
            return self.notify(format!(
                "offline: {rel} could not be read from the host, so the copy from the last visit \
                 is open; saving keeps it here and sends it once the host is back"
            ));
        }
        self.notify(e.message);
    }

    /// Records that the copy at `path` is the host's file at `version`.
    pub(crate) fn record_copy(&mut self, path: &Path, version: Version) {
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        copies.entries.insert(
            rel.as_str().to_string(),
            CopyEntry {
                base: version,
                new_file: false,
                state: CopyState::OnHost,
            },
        );
    }

    /// Records a copy the agent made that the host does not have yet.
    pub(crate) fn record_new_copy(&mut self, path: &Path) {
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        copies.entries.insert(
            rel.as_str().to_string(),
            CopyEntry {
                base: Version::of(&[], None),
                new_file: true,
                state: CopyState::OnHost,
            },
        );
    }

    fn upload_done(&mut self, path: &Path, result: Result<Version, StoreError>) {
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        let key = rel.as_str().to_string();
        let again = copies.again.remove(path);
        let waiting = copies.agent_waits.remove(path);
        let mut lost_connection = false;
        let base = copies.entries.get(&key).map(|e| e.base);
        let new_file = copies.entries.get(&key).is_some_and(|e| e.new_file);
        let (entry, message) = match result {
            Ok(version) => (
                CopyEntry {
                    base: version,
                    new_file: false,
                    state: CopyState::OnHost,
                },
                t!("saved to the host: {key}", key),
            ),
            Err(StoreError::Conflict(why)) => (
                CopyEntry {
                    base: base.unwrap_or(Version::of(&[], None)),
                    new_file,
                    state: CopyState::Conflict { why: why.clone() },
                },
                t!(
                    "NOT saved to the host: {key}: {why}. Your text is kept here; \
                     remote overwrite replaces the host's file, remote revert takes it",
                    key,
                    why
                ),
            ),
            Err(StoreError::Failed(err)) if connection_lost(err.kind()) => {
                lost_connection = true;
                (
                    CopyEntry {
                        base: base.unwrap_or(Version::of(&[], None)),
                        new_file,
                        state: CopyState::Unsent {
                            why: err.to_string(),
                        },
                    },
                    t!(
                        "NOT saved to the host: {key}: the connection is lost ({err}). Your text \
                         is kept here and is sent once the host is back",
                        key,
                        err
                    ),
                )
            }
            Err(StoreError::Failed(err)) => (
                CopyEntry {
                    base: base.unwrap_or(Version::of(&[], None)),
                    new_file,
                    state: CopyState::Unsent {
                        why: err.to_string(),
                    },
                },
                t!(
                    "NOT saved to the host: {key}: {err}. Your text is kept here; \
                     remote push tries again",
                    key,
                    err
                ),
            ),
        };
        let on_host = entry.state == CopyState::OnHost;
        copies.entries.insert(key, entry.clone());
        if let Some(wait) = waiting {
            // The agent hears what happened on the host, not just that the copy was written.
            let answer = if on_host {
                format!("{} ({})", wait.done, tr("saved on the host"))
            } else {
                message.clone()
            };
            self.answer_agent(wait.chat_id, wait.call_id, on_host, answer);
        }
        self.notify(message);
        if again && on_host {
            self.start_upload(path, rel, Base::Version(entry.base));
        }
        if lost_connection {
            self.remote_check_connection();
        }
    }
}

/// The fetches that finished, taken out of `jobs`; a worker that vanished counts as failed.
fn finished_fetches(
    jobs: &mut HashMap<PathBuf, (Purpose, Receiver<FetchResult>)>,
) -> Vec<(PathBuf, Purpose, FetchResult)> {
    let mut done = Vec::new();
    jobs.retain(|path, (purpose, rx)| match rx.try_recv() {
        Ok(result) => {
            done.push((path.clone(), purpose.clone(), result));
            false
        }
        Err(TryRecvError::Empty) => true,
        Err(TryRecvError::Disconnected) => {
            done.push((
                path.clone(),
                purpose.clone(),
                Err(FetchError {
                    message: t!("the fetch stopped"),
                    kind: std::io::ErrorKind::Other,
                }),
            ));
            false
        }
    });
    done
}

/// The uploads that finished, taken out of `jobs`; a worker that vanished counts as failed.
fn finished_uploads(
    jobs: &mut HashMap<PathBuf, Receiver<Result<Version, StoreError>>>,
) -> Vec<(PathBuf, Result<Version, StoreError>)> {
    let mut done = Vec::new();
    jobs.retain(|path, rx| match rx.try_recv() {
        Ok(result) => {
            done.push((path.clone(), result));
            false
        }
        Err(TryRecvError::Empty) => true,
        Err(TryRecvError::Disconnected) => {
            let stopped = std::io::Error::other(t!("the upload stopped"));
            done.push((path.clone(), Err(StoreError::Failed(stopped))));
            false
        }
    });
    done
}

/// Removes the empty folders under `dir` and `dir` itself; a folder with anything in it stays, and on
/// Windows one that may still be in use. That does no harm: the files tree shows the host's folders.
fn remove_empty_dirs(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_empty_dirs(&entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// Writes next to `path`, then renames into place, so a reader never sees half a file.
pub(crate) fn write_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.robotou-write"));
    std::fs::write(&temp, data)?;
    std::fs::rename(&temp, path)
}
