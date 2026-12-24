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

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use robotou_core::i18n::tr;
use robotou_core::scoped_fs::EndpointPlatform;
use robotou_core::t;
use robotou_core::workspace_fs::RelPath;
use robotou_core::{PaneEvent, PaneKind, WorkspaceFileOperation};
use robotou_remote::{Base, StoreError, Version};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::remote::RemoteWorkspace;
use crate::remote_file_ops::{
    AgentSave, AgentWait, FetchError, FetchPurpose as Purpose, FetchResult, FileWebPreviewPermit,
    Finished, OpError, RemoteTransferCompletion, RemoteTransferRef, RemoteTransferRequest,
    TreeUploadOptions,
};
use crate::workspaces::strip_verbatim;

/// The largest remote file opened.
pub const FETCH_LIMIT: u64 = 16 * 1024 * 1024;

/// The largest SQLite database fetched for the DB box.
pub const DATABASE_FETCH_LIMIT: u64 = 512 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct RemoteFileBatches {
    next: u64,
    batches: HashMap<u64, RemoteFileBatch>,
    transfer_completions: VecDeque<RemoteTransferCompletion>,
}

struct RemoteFileBatch {
    paths: Vec<PathBuf>,
    results: Vec<Option<bool>>,
    /// The file to activate once all are placed, when it opened.
    active: Option<usize>,
}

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

const JOURNAL_SUFFIX: &str = ".robotou-journal.json";

/// Whether a failure means the connection to the host is gone (rather than the host refusing).
pub(crate) fn connection_lost(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        kind,
        ConnectionAborted
            | ConnectionReset
            | UnexpectedEof
            | ConnectionRefused
            | NotConnected
            | BrokenPipe
            | TimedOut
    )
}

/// The local copies of one remote workspace.
pub struct Copies {
    cache_root: PathBuf,
    /// The same root with links (on Windows short names too) resolved once, without `\\?\`.
    resolved_root: PathBuf,
    journal: PathBuf,
    /// By workspace-relative path, so the journal does not depend on where the cache is.
    pub entries: HashMap<String, CopyEntry>,
}

impl CopyEntry {
    /// Whether the host has this text, so that nothing is lost with the copy.
    pub(crate) fn is_the_hosts(&self) -> bool {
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
}

struct MoveContext<'a> {
    databases: &'a HashSet<PathBuf>,
    open: &'a HashSet<PathBuf>,
    unavailable: &'a mut dyn FnMut(&RelPath) -> bool,
}

impl Copies {
    /// The copies under `cache_root`, with the journal read back. A journal that cannot be read
    /// is reported, and kept aside rather than overwritten.
    pub fn load(cache_root: &Path) -> (Copies, Option<String>) {
        let journal = Self::journal_path(cache_root);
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
        let cache_root = normalize_local_path(cache_root);
        let resolved_root = cache_root
            .canonicalize()
            .map(|path| without_verbatim(normalize_local_path(&path)))
            .unwrap_or_else(|_| cache_root.clone());
        (
            Copies {
                cache_root,
                resolved_root,
                journal,
                entries,
            },
            problem,
        )
    }

    fn journal_path(cache_root: &Path) -> PathBuf {
        let name = cache_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        cache_root.with_file_name(format!("{name}{JOURNAL_SUFFIX}"))
    }

    /// The cache root named by a journal file.
    pub(crate) fn journal_cache_root(path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?.strip_suffix(JOURNAL_SUFFIX)?;
        Some(path.with_file_name(name))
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

    /// Whether this workspace's journal keeps a changed file inside `opened_root`, or under the
    /// same files in `opened_cache` when cache names cannot recover the roots.
    pub(crate) fn changes_overlap(
        cache_root: &Path,
        workspace_root: &str,
        opened_root: &str,
        opened_cache: Option<&Path>,
    ) -> Result<bool, String> {
        let file = Self::read_journal(cache_root)?;
        Ok(file.is_some_and(|file| {
            file.files.into_iter().any(|(path, entry)| {
                if entry.state == CopyState::OnHost {
                    return false;
                }
                let on_host = host_file(workspace_root, &path)
                    .is_some_and(|path| host_path_under(&path, opened_root));
                let in_cache = opened_cache.is_some_and(|opened_cache| {
                    RelPath::parse(&path)
                        .is_ok_and(|path| path.to_local(cache_root).starts_with(opened_cache))
                });
                on_host || in_cache
            })
        }))
    }

    fn read_journal(cache_root: &Path) -> Result<Option<JournalFile>, String> {
        let journal = Self::journal_path(cache_root);
        let text = match std::fs::read_to_string(&journal) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn root(&self) -> &Path {
        &self.cache_root
    }

    /// The workspace path of the cache path `path`, when it is one, whichever of the root's two
    /// names it has. Text alone is compared: this is asked often, and for files not there yet.
    pub fn rel(&self, path: &Path) -> Option<RelPath> {
        let path = normalize_local_path(path);
        if path.starts_with(&self.cache_root) {
            return RelPath::from_local(&self.cache_root, &path).ok();
        }
        // On Windows with and without `\\?\`: a URI has none.
        RelPath::from_local(&self.resolved_root, &without_verbatim(path)).ok()
    }

    /// Every name a file or folder has here: under the cache as it was given and resolved.
    pub(crate) fn local_names(&self, path: &RelPath) -> [PathBuf; 2] {
        [&self.cache_root, &self.resolved_root].map(|root| path.to_local(root))
    }

    /// The workspace's own name for a cache path, whichever root name it used.
    pub(crate) fn local_path(&self, path: &Path) -> Option<PathBuf> {
        self.rel(path)
            .map(|relative| relative.to_local(&self.cache_root))
    }

    /// A cache path and its workspace path, both under the workspace's own root name.
    pub(crate) fn target(&self, path: &Path) -> Option<(PathBuf, RelPath)> {
        let relative = self.rel(path)?;
        let local = relative.to_local(&self.cache_root);
        Some((local, relative))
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

    /// The workspace path `from` (a file or a folder) moved to `to` on the host: its copies move
    /// to the new place in the cache, one by one, so one that cannot move does not hold the
    /// others back. A copy that cannot move stays at the old place and is marked in conflict,
    /// which keeps its text and stops a save from writing the old name on the host again.
    fn follow_move(
        &mut self,
        from: &RelPath,
        to: &RelPath,
        databases: &HashSet<PathBuf>,
        open: &HashSet<PathBuf>,
        unavailable: &mut dyn FnMut(&RelPath) -> bool,
    ) -> MoveOutcome {
        let mut out = MoveOutcome::default();
        let mut context = MoveContext {
            databases,
            open,
            unavailable,
        };
        let old_dir = self.local(from.as_str());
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
            if let Err(why) = self.move_copy(&key, &new_key, (&old, &new), &mut context, &mut out) {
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
        context: &mut MoveContext<'_>,
        out: &mut MoveOutcome,
    ) -> Result<(), String> {
        let entry = self.entries.get(key).cloned();
        if context.databases.contains(old) {
            // It may be open in the DB box, and a file moved under a connection is lost to it.
            if !entry.as_ref().is_some_and(CopyEntry::is_the_hosts) {
                return Err(t!("the database is in use in the DB box"));
            }
            if let Some(entry) = self.entries.get_mut(key) {
                entry.state = CopyState::Conflict {
                    why: t!("moved on the host to {to}", to = new_key),
                };
            }
            out.databases.push(key.to_string());
            return Ok(());
        }
        let on_disk = std::fs::symlink_metadata(old).is_ok();
        if !on_disk && !context.open.contains(old) {
            // Nothing is cached any more: there is nothing to move.
            self.entries.remove(key);
            return Ok(());
        }
        // On a disk that ignores case `a.rs` renamed to `A.rs` finds itself at the new place.
        let itself = old
            .canonicalize()
            .ok()
            .is_some_and(|old| new.canonicalize().ok() == Some(old));
        if !itself && context.databases.iter().any(|path| path.starts_with(new)) {
            // A retained folder can hold a database whose connection still uses this path.
            return Err(t!("the database is in use in the DB box"));
        }
        let open_at_new = context.open.contains(new);
        if !itself
            && context
                .open
                .iter()
                .any(|path| path != new && path.starts_with(new))
        {
            return Err(t!("a file open at the new place is in the way"));
        }
        if !itself && open_at_new && std::fs::symlink_metadata(new).is_err() {
            return Err(t!("a file open at the new place is in the way"));
        }
        // An empty folder left by an earlier move is not in the way.
        let _ = std::fs::remove_dir(new);
        if !itself && std::fs::symlink_metadata(new).is_ok() {
            // The host had nothing at the new place (a rename never replaces), so this is left over
            // from an earlier file of that name.
            if open_at_new {
                let kept = self
                    .set_aside(new_key, new, context)
                    .map_err(|e| e.to_string())?;
                out.moved.push((new.to_path_buf(), self.local(&kept)));
                out.kept.push(kept);
            } else {
                // Without an entry it was saved here only: this is all there is of it.
                let the_hosts = self
                    .entries
                    .get(new_key)
                    .is_some_and(CopyEntry::is_the_hosts);
                if the_hosts {
                    std::fs::remove_file(new).map_err(|e| e.to_string())?;
                } else {
                    let kept = self
                        .set_aside(new_key, new, context)
                        .map_err(|e| e.to_string())?;
                    out.kept.push(kept);
                }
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
    fn set_aside(
        &mut self,
        key: &str,
        path: &Path,
        context: &mut MoveContext<'_>,
    ) -> std::io::Result<String> {
        for n in 1.. {
            let suffix = if n == 1 {
                ".robotou-kept".to_string()
            } else {
                format!(".robotou-kept{n}")
            };
            let aside_key = format!("{key}{suffix}");
            let aside = self.local(&aside_key);
            let aside_under = format!("{aside_key}/");
            let aside_rel = RelPath::parse(&aside_key).expect("a kept relative path");
            if std::fs::symlink_metadata(&aside).is_ok()
                || self
                    .entries
                    .keys()
                    .any(|entry| entry == &aside_key || entry.starts_with(&aside_under))
                || context
                    .open
                    .iter()
                    .any(|path| path == &aside || path.starts_with(&aside))
                || (context.unavailable)(&aside_rel)
            {
                continue;
            }
            std::fs::rename(path, &aside)?;
            let under = format!("{key}/");
            let entries: Vec<(String, CopyEntry)> = self
                .entries
                .iter()
                .filter(|(entry, _)| entry.as_str() == key || entry.starts_with(&under))
                .map(|(entry, value)| (entry.clone(), value.clone()))
                .collect();
            for (entry_key, mut entry) in entries.iter().cloned() {
                self.entries.remove(&entry_key);
                entry.new_file = false;
                entry.state = CopyState::Conflict {
                    why: t!("kept from an earlier {name}", name = key),
                };
                let kept_key = format!("{aside_key}{}", &entry_key[key.len()..]);
                self.entries.insert(kept_key, entry);
            }
            if entries.is_empty() {
                self.entries.insert(
                    aside_key.clone(),
                    CopyEntry {
                        base: Version::of(&[], None),
                        new_file: false,
                        state: CopyState::Conflict {
                            why: t!("kept from an earlier {name}", name = key),
                        },
                    },
                );
            }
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

    /// The cache path of the workspace path `rel`.
    /// Where a database path typed in a remote workspace is: its copy here and its path in the
    /// workspace. `None` for a path outside the workspace (or a local file that exists), which
    /// is opened here as typed.
    fn database_target(&self, typed: &str, root: &str) -> Option<(PathBuf, RelPath)> {
        let typed = typed.trim();
        let path = Path::new(typed);
        let rel = if let Some((_, rel)) = self.target(path) {
            rel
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

pub(crate) struct OpenCopiesTakeover {
    remove: Vec<PathBuf>,
    reopen: Vec<PathBuf>,
}

impl App {
    fn copies(&mut self) -> Option<&mut Copies> {
        self.remote.workspace.as_mut().map(|ws| &mut ws.copies)
    }

    /// The workspace's own name for a remote copy path, whichever root name it used.
    pub(crate) fn remote_copy_path(&self, path: &Path) -> Option<PathBuf> {
        self.remote
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.copies.local_path(path))
    }

    /// Prepares files already open here by another name of these copies, as when the data folder
    /// is behind a link. Saved text the host may not have is journaled first. Refused while one has
    /// unsaved changes, or is not an editor's. The aliases remain open until the prepared takeover
    /// is committed after every other fallible opening step.
    pub(crate) fn prepare_open_copies_takeover(
        &self,
        copies: &mut Copies,
    ) -> Result<OpenCopiesTakeover, String> {
        let unsaved: HashSet<PathBuf> = self
            .panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .map(|(path, _)| path)
            .collect();
        let (mut open, mut blocked) = (Vec::new(), Vec::new());
        for pane in self.panes.values() {
            for path in pane.open_copy_paths() {
                let Some((local, rel)) = copies.target(&path).filter(|(own, _)| *own != path)
                else {
                    continue;
                };
                let sql = pane.kind() == PaneKind::Sql;
                // A buffer whose file is gone has the only text.
                if sql || !path.is_file() || unsaved.contains(&path) {
                    blocked.push(match sql {
                        true => t!("{file} (DB box)", file = rel.as_str()),
                        false => rel.as_str().to_string(),
                    });
                } else {
                    open.push((path, local, rel));
                }
            }
        }
        if !blocked.is_empty() {
            blocked.sort();
            blocked.dedup();
            return Err(t!(
                "save or close {files} first",
                files = blocked.join(", ")
            ));
        }
        let mut changed = false;
        for (path, _, rel) in &open {
            let data = std::fs::read(path).map_err(|e| format!("{}: {e}", rel.as_str()))?;
            let now = Version::of(&data, None);
            let why = t!("saved while the remote workspace was closed");
            match copies.entries.get_mut(rel.as_str()) {
                Some(entry) if entry.state != CopyState::OnHost => continue,
                Some(entry) if (entry.base.size, entry.base.hash) == (now.size, now.hash) => {
                    continue
                }
                Some(entry) => entry.state = CopyState::Unsent { why },
                // Not known to be the host's: sending it must not replace anything there.
                None => {
                    copies.entries.insert(
                        rel.as_str().to_string(),
                        CopyEntry {
                            base: now,
                            new_file: true,
                            state: CopyState::Unsent { why },
                        },
                    );
                }
            }
            changed = true;
        }
        if changed {
            copies.save()?;
        }
        let mut remove = Vec::new();
        let mut reopen = Vec::new();
        for (path, local, _) in open {
            remove.push(path);
            if !reopen.contains(&local) {
                reopen.push(local);
            }
        }
        Ok(OpenCopiesTakeover { remove, reopen })
    }

    /// Closes prepared aliases only after every fallible workspace-opening step succeeded.
    pub(crate) fn commit_open_copies_takeover(
        &mut self,
        takeover: OpenCopiesTakeover,
    ) -> Vec<PathBuf> {
        for path in takeover.remove {
            self.broadcast(&PaneEvent::Removed(path));
        }
        takeover.reopen
    }

    /// Registers pane workers that are still using copies, including completed results not yet
    /// applied by the next tick.
    pub(crate) fn sync_remote_copy_operations(&mut self) {
        let paths: Vec<PathBuf> = self
            .panes
            .values()
            .flat_map(|pane| pane.active_file_operations())
            .collect();
        if let Some(ws) = self.remote.workspace.as_mut() {
            let operations = paths
                .iter()
                .filter_map(|path| ws.copies.target(path))
                .collect::<Vec<_>>();
            ws.file_ops.sync_copy_operations(operations);
        }
    }

    /// One guard used before anything can replace or drop the remote workspace's operation owner.
    pub(crate) fn remote_file_ops_ready_to_leave(&mut self) -> Result<(), String> {
        self.sync_remote_copy_operations();
        let blocked = self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.file_ops.blocks_leave());
        if blocked {
            Err(t!("wait for the operation to finish first"))
        } else {
            Ok(())
        }
    }

    /// The path of a move whose answer was lost, when nothing else keeps robotou from leaving.
    pub(crate) fn unanswered_move(&mut self) -> Option<String> {
        self.sync_remote_copy_operations();
        let path = self
            .remote
            .workspace
            .as_ref()?
            .file_ops
            .only_unanswered_moves()?;
        Some(path.as_str().to_string())
    }

    /// Before a remote workspace is replaced, every pane must let go of its copies too.
    pub(crate) fn remote_workspace_ready_to_replace(&mut self) -> Result<(), String> {
        self.prepare_previews_to_close_before(std::time::Instant::now() + crate::remote::QUIT_WAIT);
        self.remote_file_ops_ready_to_leave()?;
        let Some(ws) = self.remote.workspace.as_ref() else {
            return Ok(());
        };
        let mut open = Vec::new();
        for pane in self.panes.values() {
            for path in pane.open_copy_paths() {
                let Some(rel) = ws.copies.rel(&path) else {
                    continue;
                };
                let name = match pane.kind() {
                    PaneKind::Sql => t!("{file} (DB box)", file = rel.as_str()),
                    PaneKind::Editor => rel.as_str().to_string(),
                    _ => format!("{} ({})", rel.as_str(), pane.title()),
                };
                open.push(name);
            }
        }
        open.sort();
        open.dedup();
        if !open.is_empty() {
            return Err(t!(
                "close {files} before leaving the remote workspace",
                files = open.join(", ")
            ));
        }
        if ws.file_ops.has_running() {
            Err(t!("wait for the operation to finish first"))
        } else {
            Ok(())
        }
    }

    /// Whether `path` is held by a remote file operation.
    pub(crate) fn remote_path_held(&self, path: &Path) -> bool {
        self.remote.workspace.as_ref().is_some_and(|ws| {
            ws.copies
                .rel(path)
                .is_some_and(|rel| ws.file_ops.held(&rel))
        })
    }

    /// What an operation refused while its path is held says.
    pub(crate) fn remote_move_message(&self, path: &Path) -> Option<String> {
        if !self.remote_path_held(path) {
            return None;
        }
        let ws = self.remote.workspace.as_ref()?;
        let shown = ws
            .copies
            .rel(path)
            .map(|rel| rel.as_str().to_string())
            .unwrap_or_else(|| path.display().to_string());
        Some(format!(
            "{shown}: {}",
            tr("wait for the operation to finish first")
        ))
    }

    /// Host paths that are open or whose local copy or SQL use means another spelling of the same file must not be
    /// written directly.
    pub(crate) fn remote_replace_protected_paths(&self) -> BTreeSet<RelPath> {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return BTreeSet::new();
        };
        let mut paths: BTreeSet<RelPath> = ws
            .copies
            .entries
            .iter()
            .filter(|(_, entry)| entry.new_file || entry.state != CopyState::OnHost)
            .filter_map(|(path, _)| RelPath::parse(path).ok())
            .collect();
        paths.extend(
            ws.file_ops
                .database_paths()
                .iter()
                .filter_map(|path| ws.copies.rel(path)),
        );
        paths.extend(
            ws.file_ops
                .pending_paths()
                .iter()
                .filter_map(|path| ws.copies.rel(path)),
        );
        paths.extend(
            self.panes
                .values()
                .flat_map(|pane| pane.open_file_paths())
                .filter_map(|path| ws.copies.rel(&path)),
        );
        paths
    }

    /// Why a host file cannot take part in a replacement now.
    pub(crate) fn remote_replace_issue(&self, path: &Path, held: bool) -> Option<String> {
        let ws = self.remote.workspace.as_ref()?;
        let (path, rel) = ws.copies.target(path)?;
        if ws.file_ops.has_database(&path) {
            return Some(t!("the database is open in the DB box"));
        }
        if let Some(entry) = ws.copies.entries.get(rel.as_str()) {
            if entry.new_file || matches!(entry.state, CopyState::Unsent { .. }) {
                return Some(t!("the local copy has changes not on the host"));
            }
            if matches!(entry.state, CopyState::Conflict { .. }) {
                return Some(t!("the local copy is in conflict"));
            }
        }
        if ws.file_ops.pending_generation(&path).is_some() {
            return Some(t!("the local copy has changes not on the host"));
        }
        if held && ws.file_ops.held(&rel) {
            return Some(t!("another host file operation is using this file"));
        }
        None
    }

    /// A direct replace on the host succeeded. A clean copy follows it; a save made while the
    /// write ran keeps its bytes and is sent afterwards against this new base.
    pub(crate) fn remote_replace_written(&mut self, path: &Path, data: &[u8], version: Version) {
        let open = self
            .panes
            .values()
            .any(|pane| pane.open_file_text(path).is_some());
        let clean_open = open && !self.has_unsaved_text(path);
        let mut reload = false;
        let save_error = {
            let Some(ws) = self.remote.workspace.as_mut() else {
                return;
            };
            let Some((local, rel)) = ws.copies.target(path) else {
                return;
            };
            let key = rel.as_str().to_string();
            let has_copy = local.is_file() || open || ws.copies.entries.contains_key(&key);
            if !has_copy {
                return;
            }
            let pending = ws.file_ops.pending_generation(&local).is_some();
            let entry = ws.copies.entries.entry(key).or_insert_with(|| CopyEntry {
                base: version,
                new_file: false,
                state: CopyState::OnHost,
            });
            entry.base = version;
            entry.new_file = false;
            if pending || entry.state != CopyState::OnHost {
                if pending && entry.state == CopyState::OnHost {
                    entry.state = CopyState::Unsent {
                        why: tr("wait for the operation to finish first").into(),
                    };
                }
            } else {
                match write_atomically(&local, data) {
                    Ok(()) => reload = clean_open,
                    Err(error) => {
                        entry.state = CopyState::Conflict {
                            why: t!(
                                "the host was replaced but the local copy could not be updated: {error}",
                                error
                            ),
                        };
                    }
                }
            }
            ws.copies.save().err()
        };
        if reload {
            self.reload_in_editors(path);
        }
        if let Some(message) = save_error {
            self.notify(message);
        }
    }

    /// An answer to a direct host write was lost. A known copy is no longer called the host's
    /// text; an already queued save stays unsent and will prove its old base or become a conflict.
    pub(crate) fn remote_replace_unconfirmed(&mut self, path: &Path, base: Version, why: String) {
        let open = self
            .panes
            .values()
            .any(|pane| pane.open_file_text(path).is_some());
        let save_error = {
            let Some(ws) = self.remote.workspace.as_mut() else {
                return;
            };
            let Some((local, rel)) = ws.copies.target(path) else {
                return;
            };
            let key = rel.as_str().to_string();
            if !local.is_file() && !open && !ws.copies.entries.contains_key(&key) {
                return;
            }
            let pending = ws.file_ops.pending_generation(&local).is_some();
            let entry = ws.copies.entries.entry(key).or_insert_with(|| CopyEntry {
                base,
                new_file: false,
                state: CopyState::OnHost,
            });
            if entry.state == CopyState::OnHost {
                entry.state = if pending {
                    CopyState::Unsent { why }
                } else {
                    CopyState::Conflict { why }
                };
            }
            ws.copies.save().err()
        };
        if let Some(message) = save_error {
            self.notify(message);
        }
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn fetch_markdown_for_edit(&mut self, path: &Path) -> Result<(), String> {
        let copies = &self
            .remote
            .workspace
            .as_ref()
            .ok_or_else(|| t!("the remote workspace is closed"))?
            .copies;
        let (path, rel) = copies
            .target(path)
            .ok_or_else(|| t!("Link outside the workspace or unavailable"))?;
        // Never refetch over an open draft or a copy awaiting upload.
        let keep = copies
            .entries
            .get(rel.as_str())
            .is_some_and(|e| e.new_file || (e.state != CopyState::OnHost && path.is_file()))
            || self
                .panes
                .values()
                .any(|p| p.open_file_text(&path).is_some());
        if keep {
            self.edit_cached_markdown(path).map_err(|e| e.to_string())?;
        } else {
            self.start_fetch(&path, rel, Purpose::EditMarkdown);
        }
        Ok(())
    }

    /// Opens a cached copy of a remote file, fetching it first unless a copy with changes the
    /// host does not have is kept, or it is already open. Returns false for files that are not
    /// in the remote workspace.
    pub(crate) fn fetch_remote_file(&mut self, path: &Path) -> bool {
        self.fetch_for_view(path, false)
    }

    pub(crate) fn fetch_for_view(&mut self, path: &Path, preview: bool) -> bool {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return false;
        };
        let Some((path, rel)) = ws.copies.target(path) else {
            return false;
        };
        let kept = ws
            .copies
            .entries
            .get(rel.as_str())
            .filter(|e| e.state != CopyState::OnHost && path.is_file())
            .cloned();
        let open = self
            .panes
            .values()
            .any(|p| p.open_file_text(&path).is_some());
        if let Some(entry) = kept {
            self.view_remote_copy(&path, preview);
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
            self.view_remote_copy(&path, preview);
            return true;
        }
        self.start_fetch(
            &path,
            rel,
            if preview {
                Purpose::Preview
            } else {
                Purpose::Open
            },
        );
        true
    }

    fn view_remote_copy(&mut self, path: &Path, preview: bool) {
        if preview && !crate::app::is_sqlite(path) {
            if let Err(message) = self.preview_cached_file(path) {
                self.notify(message);
            }
        } else {
            self.show_remote_copy(path);
        }
    }

    fn show_remote_copy(&mut self, path: &Path) {
        let path = normalize_local_path(path);
        let arg = path.to_string_lossy().into_owned();
        if crate::app::is_sqlite(&path) {
            if let Some(ws) = self.remote.workspace.as_mut() {
                ws.file_ops.record_database(path.clone());
            }
            self.open_database_copy("sql.connect", vec![arg]);
        } else if crate::preview::previews_on_open(&path) {
            if let Err(message) = self.preview_file_command(std::slice::from_ref(&arg)) {
                self.notify(message);
            }
        } else {
            self.show_in_editor("editor.open_remote_copy", vec![arg]);
        }
    }

    /// Opens marked remote files after only the fetches started for this batch have answered:
    /// they are placed in the order of `paths`, then `active` (or the last that opened) is
    /// activated.
    pub(crate) fn open_remote_file_batch(
        &mut self,
        paths: &[PathBuf],
        active: Option<&Path>,
    ) -> bool {
        let root = self.files_root();
        let Some(ws) = self.remote.workspace.as_ref() else {
            return false;
        };
        let targets: Vec<(PathBuf, RelPath)> = paths
            .iter()
            .filter_map(|path| {
                let path = if path.is_absolute() {
                    path.clone()
                } else {
                    root.join(path)
                };
                ws.copies.target(&path)
            })
            .map(|(path, rel)| (normalize_local_path(&path), rel))
            .collect();
        if targets.len() != paths.len() {
            return false;
        }

        let batch = self.remote_file_batches.next;
        self.remote_file_batches.next = batch.wrapping_add(1);
        let active = active.and_then(|active| paths.iter().position(|path| path == active));
        let mut state = RemoteFileBatch {
            paths: targets.iter().map(|(path, _)| path.clone()).collect(),
            results: vec![None; targets.len()],
            active,
        };
        for (index, (path, rel)) in targets.into_iter().enumerate() {
            let (kept, open) = {
                let ws = self.remote.workspace.as_ref().expect("checked above");
                let kept = ws
                    .copies
                    .entries
                    .get(rel.as_str())
                    .filter(|entry| entry.state != CopyState::OnHost && path.is_file())
                    .cloned();
                let open = self.panes.values().any(|pane| {
                    pane.open_copy_paths()
                        .iter()
                        .any(|open| robotou_core::same_file(open, &path))
                });
                (kept, open)
            };
            if let Some(entry) = kept {
                state.results[index] = Some(true);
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
            } else if open {
                state.results[index] = Some(true);
            } else if !self.start_fetch(&path, rel, Purpose::OpenBatch { batch, index }) {
                state.results[index] = Some(false);
            }
        }
        self.remote_file_batches.batches.insert(batch, state);
        self.finish_remote_file_batch(batch);
        true
    }

    fn remote_file_batch_finished(&mut self, batch: u64, index: usize, success: bool) {
        if let Some(state) = self.remote_file_batches.batches.get_mut(&batch) {
            if let Some(result) = state.results.get_mut(index) {
                *result = Some(success);
            }
        }
        self.finish_remote_file_batch(batch);
    }

    fn finish_remote_file_batch(&mut self, batch: u64) {
        let finished = self
            .remote_file_batches
            .batches
            .get(&batch)
            .is_some_and(|state| state.results.iter().all(Option::is_some));
        if !finished {
            return;
        }
        let state = self
            .remote_file_batches
            .batches
            .remove(&batch)
            .expect("finished batch exists");
        let done = state
            .results
            .iter()
            .filter(|result| **result == Some(true))
            .count();
        let opened: Vec<(usize, PathBuf)> = state
            .paths
            .into_iter()
            .zip(&state.results)
            .enumerate()
            .filter_map(|(index, (path, result))| (*result == Some(true)).then_some((index, path)))
            .collect();
        let mut editor_paths = Vec::new();
        for (_, path) in &opened {
            if crate::app::is_sqlite(path) {
                if let Some(ws) = self.remote.workspace.as_mut() {
                    ws.file_ops.record_database(path.clone());
                }
                self.open_database_copy("sql.connect", vec![path.to_string_lossy().into_owned()]);
            } else if crate::preview::previews_on_open(path) {
                if let Err(message) = self.preview_cached_file(path) {
                    self.notify(message);
                }
            } else {
                editor_paths.push(path.clone());
                self.show_remote_copy(path);
            }
        }
        if !editor_paths.is_empty() {
            let args = editor_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            self.show_in_editor("editor.open_remote_batch", args);
        }
        // Only a file that a pane really shows can be activated: the editor may still refuse
        // one (too large), and the last one that did open then stays in front.
        let shown = |app: &App, path: &Path| {
            app.panes.iter().find_map(|(id, pane)| {
                pane.open_copy_paths()
                    .iter()
                    .any(|open| robotou_core::same_file(open, path))
                    .then_some(*id)
            })
        };
        let placed: Vec<(usize, &PathBuf, robotou_core::PaneId)> = opened
            .iter()
            .filter_map(|(index, path)| shown(self, path).map(|pane| (*index, path, pane)))
            .collect();
        let front = placed
            .iter()
            .find(|(index, _, _)| Some(*index) == state.active)
            .or(placed.last());
        if let Some(&(_, path, pane)) = front {
            if self.panes[&pane].kind() == robotou_core::PaneKind::Editor
                && !self
                    .preview_editor_mut(pane)
                    .is_ok_and(|e| e.select_preview(path))
            {
                // Brings its buffer to the front of the editor as well.
                self.show_in_editor(
                    "editor.open_remote_copy",
                    vec![path.to_string_lossy().into_owned()],
                );
            }
            if let Some(tab) = self
                .ws
                .tabs
                .iter()
                .position(|tab| tab.layout.contains(pane))
            {
                if tab != self.ws.active {
                    self.ws.active = tab;
                    self.after_tab_change();
                }
            }
            self.focus_pane(pane);
        }
        let not_done = state.results.len() - done;
        if not_done > 0 {
            self.notify(t!(
                "file operation finished: {done} done, {not_done} not done",
                done,
                not_done
            ));
        }
    }

    fn show_remote_copy_at(&mut self, path: &Path, line: u32, col: u32) {
        let path = normalize_local_path(path);
        self.show_remote_copy(&path);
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
        let (path, rel) = ws.copies.target(path)?;
        if self
            .panes
            .values()
            .any(|p| p.open_file_text(&path).is_some())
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
        let Some((path, rel)) = self
            .remote
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.copies.target(path))
        else {
            return false;
        };
        match self.remote_copy_ready(&path) {
            Some(true) => self.show_remote_copy_at(&path, line, col),
            Some(false) => {
                self.start_fetch(&path, rel, Purpose::OpenAt { line, col });
            }
            None => return false,
        }
        true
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
        let uploading = self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.file_ops.uploading(&local));
        if !uploading {
            if let Some(message) = self.remote_move_message(&local) {
                self.notify(message);
                return true;
            }
        }
        let arg = vec![local.to_string_lossy().into_owned()];
        if let Some(parent) = local.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if id == "sql.create" {
            self.record_new_copy(&local);
            if let Some(ws) = self.remote.workspace.as_mut() {
                ws.file_ops.record_database(local.clone());
            }
            return self.open_database_copy("sql.create", arg);
        }
        let (database, unsent) = self
            .remote
            .workspace
            .as_ref()
            .map(|ws| {
                let unsent = ws
                    .copies
                    .entries
                    .get(rel.as_str())
                    .is_some_and(|entry| entry.state != CopyState::OnHost)
                    && local.is_file();
                (ws.file_ops.has_database(&local), unsent)
            })
            .expect("remote workspace");
        if database || unsent {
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

    /// Opens the database copy in the DB box, reporting what goes wrong.
    fn open_database_copy(&mut self, id: &str, args: Vec<String>) -> bool {
        if let Err(err) = self.run_sql_command(id, args) {
            self.notify(format!("{err:#}"));
        }
        true
    }

    pub(crate) fn start_fetch(&mut self, path: &Path, rel: RelPath, purpose: Purpose) -> bool {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return false;
        };
        let refused = ws.file_ops.start_fetch(rel, purpose.clone()).err();
        if refused.is_none() {
            return true;
        }
        let message = self
            .remote_move_message(path)
            .unwrap_or_else(|| t!("wait for the operation to finish first"));
        match purpose {
            Purpose::Agent {
                chat_id, call_id, ..
            } => self.answer_agent(chat_id, call_id, false, message),
            Purpose::Follow { .. } => {}
            _ => self.notify(message),
        }
        false
    }

    pub(crate) fn issue_file_web_preview_permit(
        &mut self,
        session_generation: u64,
        path: &Path,
    ) -> Result<(FileWebPreviewPermit, RelPath, EndpointPlatform), String> {
        let workspace = self
            .remote
            .workspace
            .as_mut()
            .ok_or_else(|| t!("the remote workspace is closed"))?;
        let rel = workspace
            .copies
            .rel(path)
            .ok_or_else(|| "the preview source is outside the host workspace".to_string())?;
        let permit = workspace.file_ops.issue_file_web_preview(
            self.workspace_generation,
            session_generation,
            &rel,
        )?;
        let platform = if workspace.windows {
            EndpointPlatform::Windows
        } else {
            EndpointPlatform::Unix
        };
        Ok((permit, rel, platform))
    }

    /// Starts one generation-qualified confined host operation for the app-owned transfer
    /// coordinator. The completion remains reserved until [`App::finish_remote_transfer`].
    #[allow(dead_code)]
    pub(crate) fn start_remote_transfer(
        &mut self,
        operation: RemoteTransferRef,
        request: RemoteTransferRequest,
    ) -> Result<(), String> {
        if operation.workspace_generation != self.workspace_generation {
            return Err(t!("the remote workspace changed during the transfer"));
        }
        let Some(workspace) = self.remote.workspace.as_mut() else {
            return Err(t!("the remote workspace is closed"));
        };
        workspace.file_ops.start_transfer(operation, request)
    }

    /// Takes typed transfer answers without releasing their lifecycle permits.
    #[allow(dead_code)]
    pub(crate) fn take_remote_transfer_completions(&mut self) -> Vec<RemoteTransferCompletion> {
        self.remote_file_batches
            .transfer_completions
            .drain(..)
            .collect()
    }

    /// Releases a transfer permit only after the coordinator has reconciled the exact answer.
    #[allow(dead_code)]
    pub(crate) fn finish_remote_transfer(&mut self, completion: &RemoteTransferCompletion) -> bool {
        self.remote
            .workspace
            .as_mut()
            .is_some_and(|workspace| workspace.file_ops.finish_transfer(completion))
    }

    /// `files.rename` and `files.move`: the files pane parses the paths; the workspace owner
    /// starts the host operation after checking every held path.
    pub(crate) fn relocate_entry(&mut self, id: &str, args: &[String]) {
        self.offer_to_panes(id, args);
    }

    /// Starts a content operation parsed by the remote files pane.
    pub(crate) fn remote_workspace_file_operation(&mut self, operation: WorkspaceFileOperation) {
        let (queued, mut operation) = match operation {
            WorkspaceFileOperation::Queued {
                queue,
                operation_id,
                operation,
            } => (Some((queue, operation_id)), *operation),
            operation => (None, operation),
        };
        let queue_path = match &operation {
            WorkspaceFileOperation::Move { from, .. } => Some(from.clone()),
            WorkspaceFileOperation::Delete(path) => Some(path.clone()),
            WorkspaceFileOperation::Upload { source, .. }
            | WorkspaceFileOperation::Download { source, .. } => Some(source.clone()),
            _ => None,
        };
        if let WorkspaceFileOperation::Download { target, .. } = &mut operation {
            let typed = target.clone();
            let resolved = real_local_path(&typed).and_then(|target| {
                let base = self
                    .remote
                    .cache_base()
                    .ok_or_else(|| std::io::Error::other("no data directory"))?;
                let mut own = vec![real_local_path(&base)?];
                if let Some(data) = robotou_core::config::data_dir() {
                    own.push(real_local_path(&data)?);
                }
                Ok((target, own))
            });
            match resolved {
                Ok((resolved, own)) if own.iter().any(|dir| resolved.starts_with(dir)) => {
                    let message = t!("not downloaded: choose a path outside robotou's data folder");
                    if let (Some((queue, operation_id)), Some(path)) = (queued, queue_path.clone())
                    {
                        self.broadcast(&PaneEvent::WorkspaceFileOperationFinished {
                            queue,
                            operation_id,
                            path,
                            error: Some(message),
                        });
                    } else {
                        self.notify(message);
                    }
                    return;
                }
                Ok((resolved, _)) => *target = resolved,
                Err(error) => {
                    let message = t!(
                        "not downloaded: cannot resolve {path}: {error}",
                        path = typed.display(),
                        error
                    );
                    if let (Some((queue, operation_id)), Some(path)) = (queued, queue_path.clone())
                    {
                        self.broadcast(&PaneEvent::WorkspaceFileOperationFinished {
                            queue,
                            operation_id,
                            path,
                            error: Some(message),
                        });
                    } else {
                        self.notify(message);
                    }
                    return;
                }
            }
        }
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        let result = match operation {
            WorkspaceFileOperation::Move { from, to } => {
                let (Some((from, from_rel)), Some((to, to_rel))) =
                    (ws.copies.target(&from), ws.copies.target(&to))
                else {
                    return;
                };
                ws.file_ops
                    .start_move(from, to, from_rel, to_rel, queued)
                    .map_err(|busy| ("move", busy.path))
            }
            WorkspaceFileOperation::Delete(path) => {
                let Some((path, rel)) = ws.copies.target(&path) else {
                    return;
                };
                let shown = rel.clone();
                let result = ws.file_ops.start_delete(path, rel, queued);
                if result.is_ok() {
                    if queued.is_none() {
                        self.notify(t!("deleting {path}…", path = shown));
                    }
                    self.tell_sql_deletes();
                }
                result.map_err(|busy| ("delete", busy.path))
            }
            WorkspaceFileOperation::Create { path, folder } => {
                let Some((path, rel)) = ws.copies.target(&path) else {
                    return;
                };
                ws.file_ops
                    .start_create(path, rel, folder)
                    .map_err(|busy| ("create", busy.path))
            }
            WorkspaceFileOperation::Upload {
                source,
                target,
                overwrite,
            } => {
                let Some((target, rel)) = ws.copies.target(&target) else {
                    return;
                };
                // `link/../file` is not `file`. A source that cannot be resolved fails when read.
                let held = real_local_path(&source).unwrap_or_else(|_| source.clone());
                let source_copy = ws.copies.rel(&held).or_else(|| ws.copies.rel(&source));
                let name = source
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let result = ws.file_ops.start_tree_upload(
                    source,
                    held,
                    target,
                    rel,
                    source_copy,
                    TreeUploadOptions { overwrite, queued },
                );
                if result.is_ok() && queued.is_none() {
                    self.notify(t!("uploading {name}…", name));
                }
                result.map_err(|busy| ("upload", busy.path))
            }
            WorkspaceFileOperation::Download {
                source,
                target,
                overwrite,
            } => {
                let Some((source, rel)) = ws.copies.target(&source) else {
                    return;
                };
                let name = source
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let result = ws
                    .file_ops
                    .start_download(source, rel, target, overwrite, queued);
                if result.is_ok() && queued.is_none() {
                    self.notify(t!("downloading {name}…", name));
                }
                result.map_err(|busy| ("download", busy.path))
            }
            WorkspaceFileOperation::Queued { .. } => unreachable!("unwrapped above"),
        };
        match result {
            Ok(()) => {}
            Err((kind, busy)) => {
                let shown = busy.as_str();
                let message = if kind == "move" {
                    t!(
                        "not moved: files of {path} are being fetched or saved; try again in a moment",
                        path = shown
                    )
                } else {
                    format!("{shown}: {}", tr("wait for the operation to finish first"))
                };
                if let (Some((queue, operation_id)), Some(path)) = (queued, queue_path) {
                    self.broadcast(&PaneEvent::WorkspaceFileOperationFinished {
                        queue,
                        operation_id,
                        path,
                        error: Some(message),
                    });
                } else {
                    self.notify(message);
                }
            }
        }
    }

    /// The files panel moved or renamed `from` to `to`. Locally, editors follow it. On a host the
    /// rename is done; the local copies follow it, and then the editors.
    pub(crate) fn moved(&mut self, from: PathBuf, to: PathBuf) {
        if self.remote.workspace.is_none() {
            self.replace_path_moved(&from, &to);
            // A file can be open by the resolved name of its folder, as the agent opens it; on
            // Windows that always differs.
            let mut places = vec![(from.clone(), to.clone())];
            if let (Some(real_from), Some(real_to)) = (resolved_name(&from), resolved_name(&to)) {
                if real_from != from {
                    places.push((real_from, real_to));
                }
            }
            for (from, to) in &places {
                self.broadcast(&PaneEvent::Moved {
                    from: from.clone(),
                    to: to.clone(),
                });
            }
            let moved: Vec<String> = self
                .panes
                .values()
                .flat_map(|pane| pane.open_file_paths())
                .filter(|path| {
                    places.iter().any(|(_, to)| path.starts_with(to))
                        || robotou_core::same_file(path, &to)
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
        let mut open: HashSet<PathBuf> = self
            .panes
            .values()
            .flat_map(|pane| pane.open_file_paths())
            .map(|path| normalize_local_path(&path))
            .collect();
        let (outcome, abandoned, save_error) = {
            let Some(ws) = self.remote.workspace.as_mut() else {
                return;
            };
            open.extend(
                ws.file_ops
                    .pending_paths()
                    .into_iter()
                    .filter(|pending| !pending.starts_with(&from)),
            );
            let databases = ws.file_ops.database_paths();
            let (copies, file_ops) = (&mut ws.copies, &mut ws.file_ops);
            let outcome = copies.follow_move(&from_rel, &to_rel, &databases, &open, &mut |path| {
                file_ops.claim_generated(path)
            });
            file_ops.remap_saves(&outcome.moved);
            file_ops.release_generated();
            let affected: HashSet<String> = outcome
                .stayed
                .iter()
                .chain(&outcome.databases)
                .chain(&outcome.kept)
                .cloned()
                .collect();
            let mut abandoned = Vec::new();
            for key in affected {
                let path = ws.copies.local(&key);
                if ws.file_ops.pending_generation(&path).is_none() {
                    continue;
                }
                let waits = ws.file_ops.take_save_waits(&path);
                abandoned.push((key, waits));
            }
            let save_error = ws.copies.save().err();
            (outcome, abandoned, save_error)
        };
        if let Some(message) = save_error {
            self.notify(message);
        }
        for (rel, waits) in abandoned {
            let message = t!(
                "{rel}: moved on the host while it was being saved; your text is kept here and is not on the host",
                rel
            );
            for wait in waits {
                self.finish_agent_save(wait, AgentSave::Failed(message.clone()));
            }
        }
        // Only what moved: a copy that stayed keeps its buffers on the old path, with their text.
        for (from, to) in &outcome.moved {
            self.broadcast(&PaneEvent::Moved {
                from: from.clone(),
                to: to.clone(),
            });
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
                "{files}: moved on the host; the database copy is in use in the DB box and stays \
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
        self.flush_remote_uploads();
    }

    fn delete_refusal(&self, paths: &[PathBuf]) -> Option<String> {
        let name = |path: &Path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let targets: Vec<PathBuf> = paths
            .iter()
            .map(|path| {
                self.remote
                    .workspace
                    .as_ref()
                    .and_then(|workspace| workspace.copies.target(path).map(|(local, _)| local))
                    .unwrap_or_else(|| normalize_local_path(path))
            })
            .collect();
        let mut unsaved: Vec<String> = targets
            .iter()
            .flat_map(|path| self.unsaved_under(path))
            .map(|path| name(&path))
            .collect();
        unsaved.sort();
        unsaved.dedup();
        if !unsaved.is_empty() {
            return Some(t!(
                "not deleted: unsaved changes in {files}; save or close first",
                files = unsaved.join(", ")
            ));
        }
        let mut unsent: Vec<String> = self.remote.workspace.as_ref().map_or_else(Vec::new, |ws| {
            ws.copies
                .entries
                .iter()
                .filter(|(key, entry)| {
                    let local = ws.copies.cache_root.join(key);
                    targets.iter().any(|target| local.starts_with(target))
                        && (entry.state != CopyState::OnHost || ws.file_ops.uploading(&local))
                })
                .map(|(key, _)| key.clone())
                .collect()
        });
        unsent.sort();
        unsent.dedup();
        (!unsent.is_empty()).then(|| {
            t!(
                "not deleted: your changes to {files} are not on the host; remote push or remote revert first",
                files = unsent.join(", ")
            )
        })
    }

    /// Checks every marked delete before the first one starts.
    pub(crate) fn check_delete_group(&mut self, id: u64, paths: &[PathBuf]) {
        let refused = self.delete_refusal(paths);
        self.broadcast(&PaneEvent::DeleteGroupChecked { id, refused });
    }

    /// Repeats the single-delete check immediately before one queued entry starts.
    pub(crate) fn check_delete_entry(&mut self, queue: u64, operation_id: u64, path: PathBuf) {
        let refused = self.delete_refusal(std::slice::from_ref(&path));
        self.broadcast(&PaneEvent::DeleteEntryChecked {
            queue,
            operation_id,
            path,
            refused,
        });
    }

    /// `files.delete_now <path>`, the second Delete in the files panel: deletes it, unless text that
    /// is nowhere else would be lost.
    pub(crate) fn delete_entry(&mut self, args: &[String]) {
        let [path] = args else { return };
        let remote = self.remote.workspace.as_ref().and_then(|workspace| {
            workspace
                .copies
                .target(Path::new(path))
                .map(|(local, _)| local)
        });
        let target = remote.unwrap_or_else(|| PathBuf::from(path));
        if let Some(message) = self.delete_refusal(std::slice::from_ref(&target)) {
            self.notify(message);
            return;
        }
        self.offer_to_panes("files.delete_now", &[target.to_string_lossy().into_owned()]);
    }

    /// Files at or under `path` with unsaved changes in an editor.
    fn unsaved_under(&self, path: &Path) -> Vec<PathBuf> {
        let path = normalize_local_path(path);
        self.panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .map(|(file, _)| file)
            .filter(|file| normalize_local_path(file).starts_with(&path))
            .collect()
    }

    /// The files panel deleted `path`: its open files close, and a host's local copies go.
    pub(crate) fn removed(&mut self, path: &Path) {
        self.broadcast(&PaneEvent::Removed(path.to_path_buf()));
        // Typed while it was being deleted: that copy is all there is.
        if !self.unsaved_under(path).is_empty() {
            return;
        }
        let database_open = self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.file_ops.database_under(path));
        let Some(copies) = self.copies() else { return };
        let Some(rel) = copies.rel(path) else { return };
        let root = copies.cache_root.clone();
        copies
            .entries
            .retain(|key, _| !root.join(key).starts_with(path));
        // A database may still be open in the DB box.
        if !database_open {
            let _ = robotou_core::workspace_fs::remove_local(&root, &rel);
        }
        if let Err(message) = copies.save() {
            self.notify(message);
        }
    }

    /// The editor or a SQL console saved `path`: journal it first, then send the latest text alone.
    pub(crate) fn remote_file_saved(&mut self, path: &Path) {
        self.queue_remote_save(path, None);
    }

    /// An agent or plugin edit is the same save. It waits for the host unless another operation
    /// already holds the path; then the local, journaled save is reported at once.
    pub(crate) fn remote_agent_file_saved(&mut self, path: &Path, wait: AgentWait) {
        self.queue_remote_save(path, Some(wait));
    }

    fn queue_remote_save(&mut self, path: &Path, mut wait: Option<AgentWait>) {
        let web_saved_epoch = self.file_web_saved_epoch(path);
        let mut agent_answer = None;
        let mut notice = None;
        let save_error;
        let web_save_state;
        let web_upload_generation;
        {
            let Some(ws) = self.remote.workspace.as_mut() else {
                return;
            };
            let Some((path, rel)) = ws.copies.target(path) else {
                return;
            };
            let held = ws.file_ops.held(&rel) && !ws.file_ops.uploading(&path);
            let Some(entry) = ws.copies.entries.get_mut(rel.as_str()) else {
                let message = t!(
                    "{rel}: saved here only; it was not opened from the host",
                    rel = rel.as_str()
                );
                if let Some(wait) = wait {
                    self.finish_agent_save(wait, AgentSave::Failed(message));
                } else {
                    self.alert(message);
                }
                return;
            };
            if let CopyState::Conflict { why } = &entry.state {
                web_save_state = "conflict";
                let message = t!(
                    "{rel}: saved here, not on the host ({why}); remote overwrite or remote revert",
                    rel = rel.as_str(),
                    why
                );
                ws.file_ops.note_save(&path, None);
                if let Some(wait) = wait.take() {
                    agent_answer = Some((wait, AgentSave::Failed(message)));
                } else {
                    notice = Some(message);
                }
            } else {
                web_save_state = "sending";
                entry.state = CopyState::Unsent {
                    why: tr("wait for the operation to finish first").into(),
                };
                if held {
                    if let Some(wait) = wait.take() {
                        agent_answer = Some((wait, AgentSave::Queued));
                    }
                    ws.file_ops.note_save(&path, None);
                } else {
                    ws.file_ops.note_save(&path, wait.take());
                }
            }
            web_upload_generation = ws.file_ops.pending_generation(&path);
            save_error = ws.copies.save().err();
        }
        if let Some((wait, result)) = agent_answer {
            self.finish_agent_save(wait, result);
        }
        if let Some(message) = notice {
            self.alert(message);
        }
        if let Some(message) = save_error {
            self.alert(message);
        }
        self.file_web.update_remote_save_state(
            path,
            web_save_state,
            false,
            web_upload_generation,
            web_saved_epoch,
        );
        self.flush_remote_uploads();
    }

    pub(crate) fn flush_remote_uploads(&mut self) {
        if let Some(ws) = self.remote.workspace.as_mut() {
            flush_workspace_uploads(ws);
        }
    }

    /// `remote push`: queues every unsent copy; held ones go when their operation finishes.
    pub(crate) fn remote_push(&mut self) {
        let Some(ws) = self.remote.workspace.as_ref() else {
            self.notify(t!("no remote workspace is open"));
            return;
        };
        let unsent: Vec<PathBuf> = ws
            .copies
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.state, CopyState::Unsent { .. }))
            .map(|(rel, _)| ws.copies.local(rel))
            .collect();
        let held = unsent.iter().find_map(|path| {
            let rel = ws.copies.rel(path)?;
            ws.file_ops.held(&rel).then(|| rel.as_str().to_string())
        });
        let conflicts = ws
            .copies
            .entries
            .values()
            .filter(|entry| matches!(entry.state, CopyState::Conflict { .. }))
            .count();
        let saved_epochs = unsent
            .iter()
            .map(|path| {
                let epoch = self
                    .file_web_saved_epoch(path)
                    .or_else(|| self.file_web.saved_epoch_for_preview_path(path));
                (path.clone(), epoch)
            })
            .collect::<Vec<_>>();
        let admissions = {
            let ws = self
                .remote
                .workspace
                .as_mut()
                .expect("workspace was checked");
            saved_epochs
                .into_iter()
                .map(|(path, epoch)| {
                    let generation = ws.file_ops.ensure_save(&path);
                    (path, generation, epoch)
                })
                .collect::<Vec<_>>()
        };
        for (path, generation, epoch) in admissions {
            self.file_web.update_remote_save_state(
                &path,
                "sending",
                false,
                Some(generation),
                epoch,
            );
        }
        let started = unsent.len();
        self.flush_remote_uploads();
        if let Some(path) = held {
            self.notify(format!(
                "{path}: {}",
                tr("wait for the operation to finish first")
            ));
            return;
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
        match self.copies().and_then(|copies| copies.target(&path)) {
            Some((path, rel)) => Some((path, rel)),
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

    fn file_web_saved_epoch(&self, path: &Path) -> Option<robotou_core::web_edit::EditEpoch> {
        let document = self.file_web.document_for_preview_path(path)?;
        self.panes
            .values()
            .find_map(|pane| pane.web_document_snapshot(document))
            .filter(|snapshot| !snapshot.dirty)
            .map(|snapshot| snapshot.epoch)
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
        let web_saved_epoch = self.file_web_saved_epoch(&path);
        let upload_generation = self.remote.workspace.as_mut().and_then(|ws| {
            ws.file_ops
                .start_overwrite(path.clone(), rel.clone())
                .ok()
                .and_then(|()| ws.file_ops.pending_generation(&path))
        });
        if upload_generation.is_none() {
            self.notify(format!(
                "{}: {}",
                rel.as_str(),
                tr("wait for the operation to finish first")
            ));
            return;
        }
        self.file_web.update_remote_save_state(
            &path,
            "sending",
            false,
            upload_generation,
            web_saved_epoch,
        );
        self.notify(t!("{rel}: replacing the host's file", rel = rel.as_str()));
    }

    /// `remote diff`: the host's current text against the open copy, in a read-only tab, to
    /// decide a conflict (or see what a save would change). The copy is not touched.
    pub(crate) fn remote_diff(&mut self) {
        let Some((path, rel)) = self.active_remote_copy() else {
            return;
        };
        let started = self
            .remote
            .workspace
            .as_mut()
            .is_some_and(|ws| ws.file_ops.start_diff(path.clone(), rel).is_ok());
        if !started {
            self.notify(format!(
                "{}: {}",
                path.display(),
                tr("wait for the operation to finish first")
            ));
        }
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
        let Some(ws) = self.remote.workspace.as_ref() else {
            return;
        };
        let Some(rel) = ws.copies.rel(path) else {
            return;
        };
        if ws.file_ops.held(&rel) {
            return;
        }
        let base = match ws.copies.entries.get(rel.as_str()) {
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

    fn update_file_web_remote_save_state(
        &mut self,
        path: &Path,
        upload_generation: u64,
        upload_confirmed: bool,
    ) {
        let connected = self.remote.connection.as_ref().is_some_and(|connection| {
            matches!(
                connection.state(),
                robotou_remote::connection::ConnectionState::Connected(_)
            )
        });
        let state = self.remote.workspace.as_ref().and_then(|workspace| {
            let rel = workspace.copies.rel(path)?;
            let entry = workspace.copies.entries.get(rel.as_str())?;
            Some(match &entry.state {
                CopyState::OnHost => "saved_host",
                CopyState::Unsent { .. }
                    if workspace.file_ops.pending_generation(path).is_some()
                        || workspace.file_ops.uploading(path) =>
                {
                    "sending"
                }
                CopyState::Unsent { .. } if connected => "failed",
                CopyState::Unsent { .. } => "offline",
                CopyState::Conflict { .. } => "conflict",
            })
        });
        if let Some(state) = state {
            self.file_web.update_remote_save_state(
                path,
                state,
                upload_confirmed,
                Some(upload_generation),
                None,
            );
        }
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
            self.process_pane_requests(id, ctx.take_requests());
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
        if let Some(message) = self.remote_move_message(&path) {
            self.notify(message);
            return;
        }
        self.start_fetch(&path, rel, Purpose::Revert);
    }

    /// Applies results owned by the workspace's file-operation gate.
    pub(crate) fn poll_remote_files(&mut self) -> bool {
        let (finished, lost_connection) = self
            .remote
            .workspace
            .as_mut()
            .map_or_else(|| (Vec::new(), false), |ws| ws.file_ops.poll());
        let jobs = self
            .remote
            .workspace
            .as_mut()
            .map(|ws| ws.file_ops.take_jobs())
            .unwrap_or_default();
        for job in jobs {
            self.add_job(job);
        }
        let changed = !finished.is_empty();
        for result in finished {
            match result {
                Finished::Fetch {
                    path,
                    purpose,
                    generation,
                    result,
                } => {
                    let batch = match &purpose {
                        Purpose::OpenBatch { batch, index } => Some((*batch, *index)),
                        _ => None,
                    };
                    let restoring = matches!(purpose, Purpose::Layout);
                    let opened = matches!(purpose, Purpose::Open);
                    let success = self.fetch_done(&path, purpose, generation, result);
                    if restoring {
                        self.layout_file_ready(&path, success);
                    }
                    if let Some((batch, index)) = batch {
                        self.remote_file_batch_finished(batch, index, success);
                    }
                    if opened {
                        let pending = self.pending_web_previews.iter().find_map(
                            |(pending, workspace_generation)| {
                                (*workspace_generation == self.workspace_generation
                                    && robotou_core::same_file(pending, &path))
                                .then(|| pending.clone())
                            },
                        );
                        if let Some(pending) = pending {
                            self.pending_web_previews.remove(&pending);
                            if success {
                                if let Err(message) = self
                                    .preview_web_command(&[pending.to_string_lossy().into_owned()])
                                {
                                    self.notify(message);
                                }
                            }
                        }
                    }
                }
                Finished::Upload {
                    path,
                    generation,
                    result,
                } => {
                    let confirmed = result.is_ok();
                    self.upload_done(&path, Some(generation), result);
                    self.update_file_web_remote_save_state(&path, generation, confirmed);
                }
                Finished::Overwrite {
                    path,
                    generation,
                    result,
                } => {
                    let confirmed = result.is_ok();
                    self.upload_done(&path, Some(generation), result);
                    self.update_file_web_remote_save_state(&path, generation, confirmed);
                }
                Finished::Diff { path, result } => self.diff_done(&path, result),
                Finished::MoveUncertain {
                    from,
                    to,
                    queued,
                    connection_lost,
                } => {
                    if let Some((queue, operation_id)) = queued.filter(|_| connection_lost) {
                        self.broadcast(&PaneEvent::WorkspaceFileOperationInterrupted {
                            queue,
                            operation_id,
                        });
                    }
                    self.notify(t!(
                        "checking whether {from} moved to {to} on the host…",
                        from = from.as_str(),
                        to = to.as_str()
                    ));
                }
                Finished::Move {
                    from,
                    to,
                    from_rel,
                    to_rel,
                    queued,
                    result,
                } => {
                    let path = from.clone();
                    let error = result.as_ref().err().cloned();
                    self.move_done(from, to, from_rel, to_rel, result, queued.is_some());
                    self.finish_queued_file_operation(queued, path, error);
                }
                Finished::Delete {
                    path,
                    rel,
                    queued,
                    result,
                } => {
                    let source = path.clone();
                    let error = result.as_ref().err().cloned();
                    self.delete_done(path, rel, result, queued.is_some());
                    self.finish_queued_file_operation(queued, source, error);
                }
                Finished::Create {
                    path,
                    rel,
                    folder,
                    result,
                } => self.create_done(path, rel, folder, result),
                Finished::TreeUpload {
                    source,
                    target,
                    rel,
                    queued,
                    result,
                } => self.tree_upload_done(source, target, rel, queued, result),
                Finished::Download {
                    source,
                    rel,
                    target,
                    queued,
                    result,
                } => {
                    let path = source.clone();
                    let error = result.as_ref().err().cloned();
                    self.download_done(source, rel, target, result, queued.is_some());
                    self.finish_queued_file_operation(queued, path, error);
                }
                Finished::Checked { tool, result } => self.remote_checked_tool_done(tool, result),
                Finished::ReplaceFetch { operation, result } => {
                    self.remote_replace_fetch_result(operation, result)
                }
                Finished::ReplaceFetchDone { operation, batch } => {
                    self.remote_replace_fetch_done(operation);
                    if let Some(ws) = self.remote.workspace.as_mut() {
                        ws.file_ops.finish_replace_batch(batch);
                    }
                }
                Finished::ReplaceWrite {
                    operation,
                    index,
                    data,
                    result,
                } => self.remote_replace_write_result(operation, index, data, result),
                Finished::ReplaceWriteDone { operation, batch } => {
                    self.remote_replace_write_done(operation);
                    if let Some(ws) = self.remote.workspace.as_mut() {
                        ws.file_ops.finish_replace_batch(batch);
                    }
                }
                Finished::Transfer(completion) => {
                    self.remote_file_batches
                        .transfer_completions
                        .push_back(completion);
                }
            }
        }
        if changed {
            if let Some(error) = self
                .remote
                .workspace
                .as_ref()
                .and_then(|ws| ws.copies.save().err())
            {
                self.notify(error);
            }
        }
        self.run_waiting_calls();
        self.flush_remote_uploads();
        if lost_connection {
            self.remote_check_connection();
        }
        changed
    }

    fn finish_queued_file_operation(
        &mut self,
        queued: Option<(u64, u64)>,
        path: PathBuf,
        error: Option<OpError>,
    ) {
        let Some((queue, operation_id)) = queued else {
            return;
        };
        if error
            .as_ref()
            .is_some_and(|error| connection_lost(error.kind))
        {
            self.broadcast(&PaneEvent::WorkspaceFileOperationInterrupted {
                queue,
                operation_id,
            });
        }
        self.broadcast(&PaneEvent::WorkspaceFileOperationFinished {
            queue,
            operation_id,
            path,
            error: error.map(|error| error.message),
        });
    }

    fn fetch_done(
        &mut self,
        path: &Path,
        purpose: Purpose,
        generation: u64,
        result: FetchResult,
    ) -> bool {
        let saved_after_start = self
            .remote
            .workspace
            .as_ref()
            .and_then(|ws| ws.file_ops.pending_generation(path))
            .is_some_and(|saved| saved > generation);
        if matches!(purpose, Purpose::Layout)
            && (saved_after_start || !self.layout_path_available(path))
        {
            return false;
        }
        if let Purpose::Restore(chat_id, change) = purpose {
            self.finish_remote_restore(chat_id, change, path, result, saved_after_start);
            return false;
        }
        if let Purpose::Review(read) = purpose {
            self.finish_remote_review(path, *read, result, saved_after_start);
            return false;
        }
        if let Purpose::Agent {
            chat_id,
            call_id,
            tool,
            input,
        } = purpose
        {
            if self.denied_remote_tool(chat_id, &call_id, &tool) {
                self.answer_agent(
                    chat_id,
                    call_id,
                    false,
                    t!("Remote access revoked. Request the task again."),
                );
                return false;
            }
            let missing = result
                .as_ref()
                .is_err_and(|error| error.kind == std::io::ErrorKind::NotFound);
            let result = match result {
                Ok(fetched) if saved_after_start => Ok(fetched.version),
                Ok(fetched) => self.cache_fetched(path, fetched),
                Err(error) => {
                    if connection_lost(error.kind) {
                        self.remote_check_connection();
                    }
                    Err(error)
                }
            };
            if let Ok(version) = &result {
                if !saved_after_start {
                    self.record_copy(path, *version);
                }
            }
            let result = result.map_err(|error| error.message);
            self.remote_agent_after_fetch(chat_id, call_id, &tool, &input, result, missing);
            return false;
        }
        if let Purpose::Follow { base, text } = &purpose {
            // Gone from the host, or not reachable: nothing to show; the next change says more.
            let Ok(fetched) = result else { return false };
            let unchanged = fetched.version == *base;
            let typed = self
                .panes
                .values()
                .find_map(|pane| pane.open_file_text(path))
                .as_ref()
                != Some(text);
            // Typed or saved meanwhile: never replace that newer local text.
            if !unchanged && !typed && !saved_after_start {
                match self.cache_fetched(path, fetched) {
                    Ok(version) => {
                        self.record_copy(path, version);
                        self.reload_in_editors(path);
                    }
                    Err(error) => self.notify(error.message),
                }
            }
            return false;
        }
        let fetched = match result {
            Ok(fetched) => fetched,
            Err(error) => return self.fetch_failed(path, &purpose, error),
        };
        if saved_after_start {
            if matches!(&purpose, Purpose::Revert) {
                let Some(ws) = self.remote.workspace.as_mut() else {
                    return false;
                };
                let Some(rel) = ws.copies.rel(path) else {
                    return false;
                };
                if let Some(entry) = ws.copies.entries.get_mut(rel.as_str()) {
                    entry.base = fetched.version;
                    entry.new_file = false;
                    entry.state = CopyState::Unsent {
                        why: tr("wait for the operation to finish first").into(),
                    };
                }
            }
            return matches!(purpose, Purpose::OpenBatch { .. })
                && self.remote_copy_ready(path) == Some(true);
        }
        let version = match self.cache_fetched(path, fetched) {
            Ok(version) => version,
            Err(error) => return self.fetch_failed(path, &purpose, error),
        };
        self.record_copy(path, version);
        let Some(rel) = self.copies().and_then(|copies| copies.rel(path)) else {
            return false;
        };
        match purpose {
            #[cfg(feature = "desktop")]
            Purpose::EditMarkdown => match self.edit_cached_markdown(path.to_owned()) {
                Ok(()) => true,
                Err(error) => {
                    self.notify(error.to_string());
                    false
                }
            },
            Purpose::Open | Purpose::Preview => {
                self.view_remote_copy(path, purpose == Purpose::Preview);
                true
            }
            Purpose::Layout | Purpose::OpenBatch { .. } => true,
            Purpose::Database => {
                if let Some(ws) = self.remote.workspace.as_mut() {
                    ws.file_ops.record_database(path.to_path_buf());
                }
                self.open_database_copy("sql.connect", vec![path.to_string_lossy().into_owned()]);
                false
            }
            Purpose::OpenAt { line, col } => {
                self.show_remote_copy_at(path, line, col);
                false
            }
            Purpose::Revert => {
                let waits = self
                    .remote
                    .workspace
                    .as_mut()
                    .map_or_else(Vec::new, |ws| ws.file_ops.cancel_save(path));
                let message = t!("{rel}: took the host's file", rel = rel.as_str());
                for wait in waits {
                    self.finish_agent_save(wait, AgentSave::Failed(message.clone()));
                }
                self.reload_in_editors(path);
                let epoch = self.file_web_saved_epoch(path);
                self.file_web
                    .update_remote_save_state(path, "saved_host", true, None, epoch);
                self.notify(message);
                false
            }
            Purpose::Restore(..)
            | Purpose::Review(_)
            | Purpose::Agent { .. }
            | Purpose::Follow { .. } => {
                unreachable!("handled above")
            }
        }
    }

    /// Installs fetched bytes only on the app thread, after newer local saves have been checked.
    pub(crate) fn cache_fetched(
        &self,
        path: &Path,
        fetched: robotou_remote::Fetched,
    ) -> Result<Version, FetchError> {
        write_atomically(path, &fetched.data).map_err(|error| FetchError {
            message: t!(
                "cannot cache {local}: {e}",
                local = path.display(),
                e = error
            ),
            kind: error.kind(),
        })?;
        Ok(fetched.version)
    }

    /// A fetch failed. When the host cannot be reached and a copy of the file is in the cache,
    /// the copy opens, so work goes on offline; saving keeps it here until the host is back.
    fn fetch_failed(&mut self, path: &Path, purpose: &Purpose, e: FetchError) -> bool {
        let lost = connection_lost(e.kind);
        if lost {
            self.remote_check_connection();
        }
        let has_copy = path.is_file()
            && self
                .copies()
                .and_then(|c| c.rel(path).map(|rel| c.entries.contains_key(rel.as_str())))
                .unwrap_or(false);
        if matches!(
            purpose,
            Purpose::Open | Purpose::Preview | Purpose::OpenBatch { .. }
        ) && e.kind != std::io::ErrorKind::NotFound
            && has_copy
        {
            if matches!(purpose, Purpose::Open | Purpose::Preview) {
                self.view_remote_copy(path, *purpose == Purpose::Preview);
            }
            let rel = self
                .copies()
                .and_then(|c| c.rel(path))
                .map(|r| r.as_str().to_string())
                .unwrap_or_default();
            self.notify(format!(
                "offline: {rel} could not be read from the host, so the copy from the last visit \
                 is open; saving keeps it here and sends it once the host is back"
            ));
            return true;
        }
        self.notify(e.message);
        false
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

    fn move_done(
        &mut self,
        from: PathBuf,
        to: PathBuf,
        from_rel: RelPath,
        to_rel: RelPath,
        result: Result<(), OpError>,
        queued: bool,
    ) {
        match result {
            Ok(()) => {
                if !queued {
                    self.notify(t!(
                        "moved {from} to {to}",
                        from = from_rel.as_str(),
                        to = to_rel.as_str()
                    ));
                }
                self.moved(from, to.clone());
                self.broadcast(&PaneEvent::FilesChanged(Some(to)));
            }
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => {
                if !queued {
                    self.notify(t!("{path} already exists", path = to_rel.as_str()));
                }
                self.flush_remote_uploads();
            }
            Err(error) => {
                if !queued {
                    self.notify(t!("not moved: {e}", e = error.message));
                }
                self.flush_remote_uploads();
            }
        }
    }

    fn delete_done(
        &mut self,
        path: PathBuf,
        rel: RelPath,
        result: Result<(), OpError>,
        queued: bool,
    ) {
        self.tell_sql_deletes();
        match result {
            Ok(()) => {
                let pending = self
                    .remote
                    .workspace
                    .as_mut()
                    .map_or_else(Vec::new, |ws| ws.file_ops.cancel_saves_under(&path));
                if pending.is_empty() {
                    if !queued {
                        self.notify(t!("deleted {path}", path = rel.as_str()));
                    }
                    self.removed(&path);
                } else {
                    let mut files = Vec::new();
                    let mut waits = Vec::new();
                    let save_error = {
                        let Some(ws) = self.remote.workspace.as_mut() else {
                            return;
                        };
                        for (saved, pending_waits) in pending {
                            waits.extend(pending_waits);
                            if let Some(saved_rel) = ws.copies.rel(&saved) {
                                files.push(saved_rel.as_str().to_string());
                                if let Some(entry) = ws.copies.entries.get_mut(saved_rel.as_str()) {
                                    entry.state = CopyState::Conflict {
                                        why: t!("deleted on the host while it was being saved"),
                                    };
                                }
                            }
                        }
                        ws.copies.save().err()
                    };
                    let message = t!(
                        "{files}: deleted on the host while saved here; your text is kept here and is not on the host",
                        files = files.join(", ")
                    );
                    for wait in waits {
                        self.finish_agent_save(wait, AgentSave::Failed(message.clone()));
                    }
                    if !queued {
                        self.notify(message);
                        if let Some(message) = save_error {
                            self.notify(message);
                        }
                    }
                }
                self.broadcast(&PaneEvent::FilesChanged(
                    path.parent().map(Path::to_path_buf),
                ));
            }
            Err(error) => {
                if !queued {
                    self.notify(t!("not deleted: {e}", e = error.message));
                }
                self.flush_remote_uploads();
            }
        }
    }

    fn create_done(
        &mut self,
        path: PathBuf,
        rel: RelPath,
        folder: bool,
        result: Result<(), OpError>,
    ) {
        match result {
            Ok(()) => {
                self.notify(t!("created {path}", path = rel.as_str()));
                self.broadcast(&PaneEvent::FilesChanged(Some(path.clone())));
                if !folder {
                    self.open_file(path);
                }
            }
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => {
                self.notify(t!("{path} already exists", path = rel.as_str()));
            }
            Err(error) => self.notify(t!("not created: {e}", e = error.message)),
        }
    }

    fn tree_upload_done(
        &mut self,
        source: PathBuf,
        target: PathBuf,
        rel: RelPath,
        queued: Option<(u64, u64)>,
        result: Result<Version, StoreError>,
    ) {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let dir = rel.as_str().rsplit_once('/').map_or(".", |(dir, _)| dir);
        let error = match result {
            Ok(_) => {
                if queued.is_none() {
                    self.notify(t!("uploaded {name} to {dir}", name, dir));
                }
                self.broadcast(&PaneEvent::FilesChanged(Some(target)));
                None
            }
            Err(StoreError::Conflict(why)) => Some(OpError {
                kind: std::io::ErrorKind::AlreadyExists,
                message: if queued.is_some() {
                    why
                } else {
                    t!(
                        "{name} is already in {dir}: files upload --overwrite replaces it",
                        name,
                        dir
                    )
                },
            }),
            Err(StoreError::Failed(error)) => Some(error.into()),
        };
        if queued.is_none() {
            if let Some(error) = &error {
                self.notify(if error.kind == std::io::ErrorKind::AlreadyExists {
                    error.message.clone()
                } else {
                    t!("not uploaded: {e}", e = error.message)
                });
            }
        }
        self.finish_queued_file_operation(queued, source, error);
    }

    fn download_done(
        &mut self,
        source: PathBuf,
        _rel: RelPath,
        target: PathBuf,
        result: Result<(), OpError>,
        queued: bool,
    ) {
        let name = source.file_name().unwrap_or_default().to_string_lossy();
        if queued {
            return;
        }
        match result {
            Ok(()) => self.notify(t!(
                "downloaded {name} to {path}",
                name,
                path = target.display()
            )),
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => self.notify(t!(
                "{path} exists: files download --overwrite replaces it",
                path = target.display()
            )),
            Err(error) => self.notify(t!("not downloaded: {e}", e = error.message)),
        }
    }

    fn upload_done(
        &mut self,
        path: &Path,
        generation: Option<u64>,
        result: Result<Version, StoreError>,
    ) {
        let outcome = self
            .remote
            .workspace
            .as_mut()
            .and_then(|ws| apply_upload_result(ws, path, generation, result));
        if let Some(outcome) = outcome {
            let lost_connection = outcome.lost_connection;
            self.report_upload_outcome(outcome);
            if lost_connection {
                self.remote_check_connection();
            }
        }
    }

    fn report_upload_outcome(&mut self, outcome: UploadOutcome) {
        for wait in outcome.waits {
            let result = if outcome.on_host {
                AgentSave::Uploaded
            } else {
                AgentSave::Failed(outcome.message.clone())
            };
            self.finish_agent_save(wait, result);
        }
        if outcome.on_host {
            self.notify(outcome.message);
        } else {
            self.alert(outcome.message);
        }
        if let Some(message) = outcome.save_error {
            self.alert(message);
        }
    }
}

fn flush_workspace_uploads(ws: &mut RemoteWorkspace) {
    for path in ws.file_ops.pending_paths() {
        if ws.file_ops.uploading(&path) {
            continue;
        }
        let Some(rel) = ws.copies.rel(&path) else {
            continue;
        };
        let Some(entry) = ws.copies.entries.get(rel.as_str()).cloned() else {
            continue;
        };
        if matches!(entry.state, CopyState::Conflict { .. }) {
            continue;
        }
        let base = if entry.new_file {
            Base::New
        } else {
            Base::Version(entry.base)
        };
        let generation = ws
            .file_ops
            .pending_generation(&path)
            .expect("a pending path has a generation");
        let _ = ws.file_ops.start_upload(path, rel, base, generation);
    }
}

struct UploadOutcome {
    waits: Vec<AgentWait>,
    message: String,
    on_host: bool,
    save_error: Option<String>,
    lost_connection: bool,
}

fn apply_upload_result(
    ws: &mut RemoteWorkspace,
    path: &Path,
    generation: Option<u64>,
    result: Result<Version, StoreError>,
) -> Option<UploadOutcome> {
    let rel = ws.copies.rel(path)?;
    let key = rel.as_str().to_string();
    let base = ws.copies.entries.get(&key).map(|entry| entry.base);
    let new_file = ws
        .copies
        .entries
        .get(&key)
        .is_some_and(|entry| entry.new_file);
    let success = result.is_ok();
    let completion =
        generation.map(|generation| ws.file_ops.finish_save(path, generation, success));
    let again = completion.as_ref().is_some_and(|done| done.again);
    let waits = completion.map_or_else(Vec::new, |done| done.waits);
    let mut lost_connection = false;
    let (entry, message) = match result {
        Ok(version) if again => (
            CopyEntry {
                base: version,
                new_file: false,
                state: CopyState::Unsent {
                    why: tr("wait for the operation to finish first").into(),
                },
            },
            t!("saved to the host: {key}", key),
        ),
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
        Err(StoreError::Failed(error)) if connection_lost(error.kind()) => {
            lost_connection = true;
            (
                CopyEntry {
                    base: base.unwrap_or(Version::of(&[], None)),
                    new_file,
                    state: CopyState::Unsent {
                        why: error.to_string(),
                    },
                },
                t!(
                    "NOT saved to the host: {key}: the connection is lost ({err}). Your text \
                     is kept here and is sent once the host is back",
                    key,
                    err = error
                ),
            )
        }
        Err(StoreError::Failed(error)) => (
            CopyEntry {
                base: base.unwrap_or(Version::of(&[], None)),
                new_file,
                state: CopyState::Unsent {
                    why: error.to_string(),
                },
            },
            t!(
                "NOT saved to the host: {key}: {err}. Your text is kept here; \
                 remote push tries again",
                key,
                err = error
            ),
        ),
    };
    let on_host = entry.state == CopyState::OnHost || again;
    ws.copies.entries.insert(key, entry);
    Some(UploadOutcome {
        waits,
        message,
        on_host,
        save_error: ws.copies.save().err(),
        lost_connection,
    })
}

fn host_file(root: &str, rel: &str) -> Option<String> {
    let rel = RelPath::parse(rel).ok()?;
    Some(format!(
        "{}/{}",
        root.trim_end_matches('/'),
        rel.as_str().trim_start_matches('/')
    ))
}

fn host_path_under(path: &str, root: &str) -> bool {
    let path: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let root: Vec<&str> = root.split('/').filter(|part| !part.is_empty()).collect();
    path.starts_with(&root)
}

/// The one local identity used by the gate and copies: `.` and `..` resolved by components.
pub(crate) fn normalize_local_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            Component::ParentDir if !path.is_absolute() => out.push(component.as_os_str()),
            Component::ParentDir | Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A path as a URI gives it: without Windows' `\\?\`, also on a network share.
pub(crate) fn without_verbatim(path: PathBuf) -> PathBuf {
    let share = path
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\UNC\"));
    match share {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None => strip_verbatim(path),
    }
}

/// `path` with its folder's links resolved; the file itself need not exist any more.
fn resolved_name(path: &Path) -> Option<PathBuf> {
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}

/// Resolves existing components through links before applying later `..` components, then keeps
/// the missing suffix without `..`.
fn real_local_path(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    // Windows drops `name\..` before it looks at links.
    let absolute = if cfg!(windows) {
        normalize_local_path(&absolute)
    } else {
        absolute
    };
    let mut real = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => real.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                real.pop();
            }
            Component::Normal(name) => {
                let next = real.join(name);
                match std::fs::canonicalize(&next) {
                    Ok(path) => real = path,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if std::fs::symlink_metadata(&next).is_ok() {
                            return Err(error);
                        }
                        real = next;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(real)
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

/// Writes and synchronizes next to `path`, then renames into place, so a reader never sees half a
/// file and a successful journal publication has reached the local filesystem's durable boundary.
pub(crate) fn write_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent();
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.robotou-write"));
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)?;
    #[cfg(unix)]
    if let Some(parent) = parent {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}
