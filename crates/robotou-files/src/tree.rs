//! The directory tree behind the files pane. A directory is read the first time it is
//! expanded, through a [`FileSystemBackend`] on a worker thread, so a slow disk (or, later, a
//! remote root) never blocks the UI. Results arrive through [`Tree::poll`], which the pane calls on
//! every tick. With the local backend, `.gitignore` rules apply even outside a git repository and
//! `.git` is always hidden; dotfiles other than `.git` are shown.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::watch::{Changed, Watch};
#[cfg(test)]
use robotou_core::workspace_fs::LocalBackend;
use robotou_core::workspace_fs::{DirEntry, FileSystemBackend, RelPath};

/// Whether trees made from now on follow changes under their root (`[files] watch`). Off until
/// the app sets it, so trees made in tests read only when asked.
static WATCH_NEW_TREES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets whether trees made from now on follow changes under their root (see
/// [`Tree::set_watching`]).
pub fn set_watch_new_trees(on: bool) {
    WATCH_NEW_TREES.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// How long after a watch ended, or could not start, it is tried again; doubled after each
/// failure in a row (a tree past the system's limit on watches fails every time), up to
/// [`WATCH_RETRY_MOST`].
const WATCH_RETRY: Duration = Duration::from_secs(10);
const WATCH_RETRY_MOST: Duration = Duration::from_secs(300);

/// One directory or file in the tree. Children exist only once the directory was read.
#[derive(Debug, Clone)]
pub struct Node {
    /// Full path.
    pub path: PathBuf,
    /// Name shown in the tree.
    pub name: String,
    /// Whether this is a directory.
    pub is_dir: bool,
    /// Whether a directory is expanded.
    pub expanded: bool,
    children: Option<Vec<Node>>,
    /// A listing of this directory was requested and has not arrived yet.
    loading: bool,
}

impl Node {
    fn new(path: PathBuf, name: String, is_dir: bool) -> Node {
        Node {
            path,
            name,
            is_dir,
            expanded: false,
            children: None,
            loading: false,
        }
    }
}

/// One visible line of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Full path of the entry.
    pub path: PathBuf,
    /// Name shown in the tree.
    pub name: String,
    /// Nesting level; the root is 0.
    pub depth: usize,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Whether the entry is an expanded directory.
    pub expanded: bool,
}

/// Directory listings answered by a worker thread, in the order they were asked for.
struct Loader {
    /// A directory to list, whether with ignored entries, and one ignored name to include.
    requests: Sender<(RelPath, bool, Option<String>)>,
    replies: Receiver<(RelPath, io::Result<Vec<DirEntry>>)>,
    /// Requests sent and not answered yet.
    in_flight: usize,
}

impl Loader {
    fn spawn(backend: Arc<dyn FileSystemBackend>) -> Loader {
        let (requests, jobs) = channel::<(RelPath, bool, Option<String>)>();
        let (done, replies) = channel();
        // The thread ends when the tree, and with it `requests`, is dropped.
        thread::spawn(move || {
            for (dir, all, include) in jobs {
                let result = if all {
                    backend.list_dir_all(&dir)
                } else {
                    backend.list_dir(&dir).and_then(|mut entries| {
                        if let Some(name) =
                            include.filter(|name| entries.iter().all(|entry| entry.name != *name))
                        {
                            if let Some(entry) = backend
                                .list_dir_all(&dir)?
                                .into_iter()
                                .find(|entry| entry.name == name)
                            {
                                entries.push(entry);
                            }
                        }
                        Ok(entries)
                    })
                };
                if done.send((dir, result)).is_err() {
                    break;
                }
            }
        });
        Loader {
            requests,
            replies,
            in_flight: 0,
        }
    }

    fn request(&mut self, dir: RelPath, all: bool, include: Option<String>) {
        if self.requests.send((dir, all, include)).is_ok() {
            self.in_flight += 1;
        }
    }
}

/// The whole tree under one root directory. The root is always expanded.
pub struct Tree {
    root: Node,
    loader: Loader,
    /// Directories to expand once their parents' listings arrive (restored sessions, or
    /// expanding a path whose ancestors were not read yet).
    pending_expand: HashSet<PathBuf>,
    /// Whether files the ignore rules exclude are listed too.
    show_ignored: bool,
    hide_dotfiles: bool,
    pub(super) workspace_drive_mounted: bool,
    /// One requested path included even when an ignore rule hides it; not part of saved state.
    included_path: Option<PathBuf>,
    backend: Arc<dyn FileSystemBackend>,
    watching: Watching,
    visible_rows: RefCell<Option<Arc<Vec<Row>>>>,
    content: robotou_core::scrollbar::ScrollContent,
}

/// Following changes under the root (M8-3b).
#[derive(Default)]
struct Watching {
    /// Whether the tree should follow changes.
    on: bool,
    /// The watch, once started.
    watch: Option<Watch<RelPath>>,
    /// A watch being started on a worker thread.
    starting: Option<Receiver<io::Result<Option<Watch<RelPath>>>>>,
    /// When to try again after a watch ended or could not start.
    retry_at: Option<Instant>,
    /// A watch ran before: changes may have been missed until the next one started.
    ran: bool,
    /// Why the last watch could not start or ended.
    error: Option<String>,
    /// Failures in a row since a watch last started.
    failures: u32,
    /// What the watch saw since [`Tree::take_seen`] was last asked, for the rest of the app.
    seen: Option<Seen>,
}

/// What changed under the root, as the watch saw it: for the editor's open files and the git
/// panel to follow too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    /// The paths that changed, each once (local paths under the root).
    pub paths: Vec<PathBuf>,
    /// Anything may have changed (too much to name, the system lost track, or a watch started
    /// again after a gap).
    pub all: bool,
}

impl Seen {
    fn add(&mut self, path: PathBuf) {
        if !self.all && !self.paths.contains(&path) {
            self.paths.push(path);
        }
    }

    fn everything(&mut self) {
        self.all = true;
        self.paths.clear();
    }
}

impl Watching {
    /// Tries again later, the later the more it failed in a row.
    fn retry_later(&mut self, why: String) {
        let wait = WATCH_RETRY
            .saturating_mul(1 << self.failures.min(8))
            .min(WATCH_RETRY_MOST);
        self.failures += 1;
        self.error = Some(why);
        self.retry_at = Some(Instant::now() + wait);
    }
}

impl Tree {
    pub fn dotfiles_hidden(&self) -> bool {
        self.hide_dotfiles
    }

    pub fn set_dotfiles_hidden(&mut self, hidden: bool) {
        if hidden != self.hide_dotfiles {
            self.hide_dotfiles = hidden;
            self.included_path = None;
            self.refresh();
        }
    }

    /// A tree of the directory `root`, read by this process, for tests. Its entries are requested
    /// at once and show up after [`Tree::poll`].
    #[cfg(test)]
    pub fn new(root: &Path) -> Tree {
        Tree::with_backend(root, Arc::new(LocalBackend::new(root)))
    }

    /// A tree whose listings come from `backend`. `root` is the local path the rows are named
    /// by; backend paths are relative to it.
    pub fn with_backend(root: &Path, backend: Arc<dyn FileSystemBackend>) -> Tree {
        let mut node = Node::new(root.to_path_buf(), display_name(root), true);
        node.expanded = true;
        let mut tree = Tree {
            root: node,
            loader: Loader::spawn(Arc::clone(&backend)),
            pending_expand: HashSet::new(),
            show_ignored: false,
            hide_dotfiles: false,
            workspace_drive_mounted: false,
            included_path: None,
            backend,
            watching: Watching::default(),
            visible_rows: RefCell::new(None),
            content: robotou_core::scrollbar::ScrollContent::new(),
        };
        let root_path = tree.root.path.clone();
        tree.load(&root_path);
        if WATCH_NEW_TREES.load(std::sync::atomic::Ordering::Relaxed) {
            tree.set_watching(true);
        }
        tree
    }

    /// The root directory.
    pub fn root_path(&self) -> &Path {
        &self.root.path
    }

    /// Every visible line, top to bottom. The materialisation is kept until the tree changes,
    /// because drawing and hit testing ask for the same rows.
    pub fn rows(&self) -> Arc<Vec<Row>> {
        if let Some(rows) = self.visible_rows.borrow().as_ref() {
            return Arc::clone(rows);
        }
        let mut out = Vec::new();
        push_rows(&self.root, 0, &mut out);
        let rows = Arc::new(out);
        *self.visible_rows.borrow_mut() = Some(Arc::clone(&rows));
        rows
    }

    fn invalidate_rows(&self) {
        *self.visible_rows.borrow_mut() = None;
        self.content.changed();
    }

    pub fn content_id(&self) -> u64 {
        self.content.get()
    }

    /// Every entry read so far, including children hidden by folded folders.
    pub fn entries(&self) -> Vec<Row> {
        let mut out = Vec::new();
        push_entries(&self.root, 0, &mut out);
        out
    }

    /// Expands or collapses the directory at `path`. Expanding also expands its ancestors
    /// inside the root, so the entry becomes visible; a path whose ancestors were not read yet is
    /// expanded when their listings arrive.
    pub fn set_expanded(&mut self, path: &Path, expanded: bool) {
        if !path.starts_with(&self.root.path) {
            return;
        }
        self.invalidate_rows();
        if !expanded {
            self.pending_expand.retain(|p| !p.starts_with(path));
            if let Some(node) = find_mut(&mut self.root, path) {
                node.expanded = false;
            }
            return;
        }
        if find_mut(&mut self.root, path).is_none() {
            self.pending_expand.insert(path.to_path_buf());
        }
        // Expand and read every known directory from the root down to `path`; the listings
        // reveal the rest, and `apply` expands what is still pending.
        let chain: Vec<PathBuf> = path
            .ancestors()
            .take_while(|a| a.starts_with(&self.root.path))
            .map(Path::to_path_buf)
            .collect();
        for dir in chain.iter().rev() {
            match find_mut(&mut self.root, dir) {
                Some(node) if node.is_dir => node.expanded = true,
                _ => break,
            }
            self.load(dir);
        }
    }

    /// Re-reads every directory that has been read, keeping which ones are expanded. The new
    /// listings show up after [`Tree::poll`].
    pub fn refresh(&mut self) {
        let mut dirs = Vec::new();
        collect_read(&self.root, &mut dirs);
        for dir in dirs {
            if let Ok(rel) = RelPath::from_local(&self.root.path, &dir) {
                if let Some(node) = find_mut(&mut self.root, &dir) {
                    node.loading = true;
                }
                self.request(rel);
            }
        }
    }

    /// Includes one requested path even when an ignore rule hides it. Other ignored entries stay
    /// hidden, and this exception is not saved with the panel.
    pub fn include_path(&mut self, path: &Path) {
        if path == self.root.path || !path.starts_with(&self.root.path) {
            return;
        }
        self.included_path = Some(path.to_path_buf());
        self.root.loading = true;
        self.request(RelPath::root());
    }

    /// Whether files the ignore rules exclude (`.gitignore`) are listed.
    pub fn show_ignored(&self) -> bool {
        self.show_ignored
    }

    /// Lists, or stops listing, the files the ignore rules exclude; what was read is read again.
    pub fn set_show_ignored(&mut self, on: bool) {
        if self.show_ignored != on {
            self.show_ignored = on;
            self.refresh();
            // The root may not have been read yet (a pane being restored): ask again with the
            // flag; this listing comes after the first and replaces it.
            if self.root.children.is_none() {
                self.request(RelPath::root());
            }
        }
    }

    /// Paths of all expanded directories below the root.
    pub fn expanded_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        collect_expanded(&self.root, &mut out);
        out
    }

    /// Follows changes under the root as they happen (`on`), so they show without a refresh, or
    /// stops. A backend that cannot watch leaves the tree as it was.
    pub fn set_watching(&mut self, on: bool) {
        if self.watching.on == on {
            return;
        }
        self.watching = Watching {
            on,
            ..Watching::default()
        };
        if on {
            self.start_watch();
        }
    }

    /// The backend's connection came back: read the known folders and start its ended watch now,
    /// instead of waiting through the watch backoff.
    pub fn connection_ready(&mut self) {
        if !self.watching.on {
            return;
        }
        self.refresh();
        self.watching.error = None;
        self.watching.retry_at = None;
        if self.watching.starting.is_none() {
            self.watching.watch = None;
            self.start_watch();
        }
    }

    /// Whether changes are being followed: asked for, and the watch runs.
    pub fn is_watching(&self) -> bool {
        self.watching.watch.is_some()
    }

    /// What the watch saw change since this was last asked; `None` when nothing.
    pub fn take_seen(&mut self) -> Option<Seen> {
        self.watching.seen.take()
    }

    /// Why following changes is not working, when it was asked for and is not.
    pub fn watch_error(&self) -> Option<&str> {
        self.watching.error.as_deref()
    }

    fn start_watch(&mut self) {
        let (tx, rx) = channel();
        let backend = Arc::clone(&self.backend);
        thread::spawn(move || {
            let _ = tx.send(backend.watch());
        });
        self.watching.starting = Some(rx);
        self.watching.retry_at = None;
    }

    /// Takes the changes the watch saw and re-reads the folders they touch. Returns whether a
    /// listing was asked for.
    fn follow(&mut self) -> bool {
        let w = &mut self.watching;
        if !w.on {
            return false;
        }
        if let Some(rx) = &w.starting {
            match rx.try_recv() {
                Ok(Ok(Some(watch))) => {
                    w.watch = Some(watch);
                    w.starting = None;
                    w.error = None;
                    w.failures = 0;
                    if std::mem::replace(&mut w.ran, true) {
                        // What changed while no watch ran.
                        w.seen.get_or_insert_with(Seen::default).everything();
                        self.refresh();
                        return true;
                    }
                }
                // This backend cannot watch: nothing to follow.
                Ok(Ok(None)) => w.starting = None,
                Ok(Err(e)) => {
                    w.starting = None;
                    w.retry_later(e.to_string());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => w.starting = None,
            }
        }
        if w.watch.is_none() && w.starting.is_none() {
            if w.retry_at.is_some_and(|at| Instant::now() >= at) {
                self.start_watch();
            }
            return false;
        }
        let Some(batches) = w.watch.as_ref().map(Watch::take) else {
            return false;
        };
        let Some(batches) = batches else {
            // It ended (the root went away, or the connection to the host did).
            w.watch = None;
            w.retry_later("the watch ended".into());
            return false;
        };
        let mut dirs: Vec<PathBuf> = Vec::new();
        for batch in batches {
            match batch {
                Changed::All => {
                    w.seen.get_or_insert_with(Seen::default).everything();
                    self.refresh();
                    return true;
                }
                Changed::Paths(paths) => {
                    for rel in paths {
                        let path = rel.to_local(&self.root.path);
                        w.seen.get_or_insert_with(Seen::default).add(path.clone());
                        // The folder it is in, and the folder itself when it is one: each only
                        // when the tree has read it.
                        dirs.extend(path.parent().map(Path::to_path_buf));
                        dirs.push(path);
                    }
                }
            }
        }
        dirs.sort();
        dirs.dedup();
        let mut asked = false;
        for dir in dirs {
            if !dir.starts_with(&self.root.path) {
                continue;
            }
            let Ok(rel) = RelPath::from_local(&self.root.path, &dir) else {
                continue;
            };
            let Some(node) = find_mut(&mut self.root, &dir) else {
                continue;
            };
            if !node.is_dir || node.children.is_none() || node.loading {
                continue;
            }
            node.loading = true;
            self.request(rel);
            asked = true;
        }
        asked
    }

    /// Applies the listings that have arrived, and follows what the watch saw. Returns true when
    /// the tree changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        self.follow();
        while let Ok((dir, result)) = self.loader.replies.try_recv() {
            self.loader.in_flight = self.loader.in_flight.saturating_sub(1);
            self.apply(&dir, result);
            changed = true;
        }
        changed
    }

    /// True while listings are still on their way.
    pub fn is_loading(&self) -> bool {
        self.loader.in_flight > 0
    }

    /// Polls until nothing is loading or `timeout` passes. For callers that need a settled
    /// tree, such as tests; the UI polls on its tick instead.
    pub fn wait_idle(&mut self, timeout: Duration) -> bool {
        let start = Instant::now();
        loop {
            self.poll();
            if !self.is_loading() {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Requests the listing of the directory at `path` unless it was read or is on its way.
    fn load(&mut self, path: &Path) {
        let Ok(rel) = RelPath::from_local(&self.root.path, path) else {
            return;
        };
        let Some(node) = find_mut(&mut self.root, path) else {
            return;
        };
        if !node.is_dir || node.children.is_some() || node.loading {
            return;
        }
        node.loading = true;
        self.request(rel);
    }

    fn request(&mut self, dir: RelPath) {
        let path = dir.to_local(&self.root.path);
        let include = self.included_path.as_ref().and_then(|included| {
            included
                .strip_prefix(path)
                .ok()?
                .components()
                .next()?
                .as_os_str()
                .to_str()
                .map(str::to_string)
        });
        self.loader.request(dir, self.show_ignored, include);
    }

    /// Puts a listing into the tree. A directory that was read before keeps the expansion and
    /// loaded children of entries that still exist. A failed listing shows as empty.
    fn apply(&mut self, dir: &RelPath, result: io::Result<Vec<DirEntry>>) {
        self.invalidate_rows();
        let path = dir.to_local(&self.root.path);
        let Some(node) = find_mut(&mut self.root, &path) else {
            return;
        };
        node.loading = false;
        let mut fresh: Vec<Node> = result
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| {
                !self.hide_dotfiles
                    || !entry.name.starts_with('.')
                    || self
                        .included_path
                        .as_ref()
                        .is_some_and(|target| target.starts_with(path.join(&entry.name)))
            })
            .map(|entry| {
                // Legacy hosts report the verified mount as a symlink. Never
                // infer a directory from a name alone, or follow other links.
                let mounted = self.workspace_drive_mounted
                    && dir.as_str().is_empty()
                    && entry.name == ".drive";
                Node::new(
                    node.path.join(&entry.name),
                    entry.name,
                    entry.is_dir || mounted,
                )
            })
            .collect();
        sort_nodes(&mut fresh);
        if let Some(old) = node.children.take() {
            let mut old: HashMap<PathBuf, Node> =
                old.into_iter().map(|n| (n.path.clone(), n)).collect();
            for child in &mut fresh {
                if let Some(prev) = old
                    .remove(&child.path)
                    .filter(|prev| prev.is_dir && child.is_dir)
                {
                    child.expanded = prev.expanded;
                    child.children = prev.children;
                    child.loading = prev.loading;
                }
            }
        }
        let to_expand: Vec<PathBuf> = fresh
            .iter()
            .filter(|child| {
                child.is_dir
                    && self
                        .pending_expand
                        .iter()
                        .any(|pending| pending.starts_with(&child.path))
            })
            .map(|child| child.path.clone())
            .collect();
        node.children = Some(fresh);
        for child in to_expand {
            self.pending_expand.remove(&child);
            if let Some(node) = find_mut(&mut self.root, &child) {
                node.expanded = true;
            }
            self.load(&child);
        }
    }
}

/// Directories first, then files, both sorted case-insensitively.
fn sort_nodes(nodes: &mut [Node]) {
    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn row(node: &Node, depth: usize) -> Row {
    Row {
        path: node.path.clone(),
        name: node.name.clone(),
        depth,
        is_dir: node.is_dir,
        expanded: node.expanded,
    }
}

fn push_rows(node: &Node, depth: usize, out: &mut Vec<Row>) {
    out.push(row(node, depth));
    if node.expanded {
        if let Some(children) = &node.children {
            for child in children {
                push_rows(child, depth + 1, out);
            }
        }
    }
}

fn push_entries(node: &Node, depth: usize, out: &mut Vec<Row>) {
    out.push(row(node, depth));
    if let Some(children) = &node.children {
        for child in children {
            push_entries(child, depth + 1, out);
        }
    }
}

/// Finds the node at `path` among the entries read so far.
fn find_mut<'a>(node: &'a mut Node, path: &Path) -> Option<&'a mut Node> {
    if node.path.as_path() == path {
        return Some(node);
    }
    if !path.starts_with(&node.path) {
        return None;
    }
    node.children
        .as_mut()?
        .iter_mut()
        .find(|child| path.starts_with(&child.path))
        .and_then(|child| find_mut(child, path))
}

/// Every directory that has been read, parents before children.
fn collect_read(node: &Node, out: &mut Vec<PathBuf>) {
    if let Some(children) = &node.children {
        out.push(node.path.clone());
        for child in children {
            collect_read(child, out);
        }
    }
}

fn collect_expanded(node: &Node, out: &mut Vec<PathBuf>) {
    if let Some(children) = &node.children {
        for child in children {
            if child.is_dir && child.expanded {
                out.push(child.path.clone());
                collect_expanded(child, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique temp directory, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("robotou-files-tree-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn names(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.name.clone()).collect()
    }

    fn settle(tree: &mut Tree) {
        assert!(
            tree.wait_idle(Duration::from_secs(10)),
            "listings did not arrive"
        );
    }

    /// A backend that answers each listing only when the test allows it.
    struct GatedBackend {
        inner: LocalBackend,
        gate: std::sync::Mutex<Receiver<()>>,
    }

    impl FileSystemBackend for GatedBackend {
        fn list_dir(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
            let _ = self.gate.lock().unwrap().recv();
            self.inner.list_dir(dir)
        }

        fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>> {
            self.inner.list_files(cap)
        }
    }

    #[test]
    fn visible_rows_are_materialized_once_until_the_tree_changes() {
        let tmp = TempDir::new("rows-cache");
        std::fs::write(tmp.0.join("a.txt"), "a").unwrap();
        let mut tree = Tree::new(&tmp.0);
        settle(&mut tree);
        let first = tree.rows();
        let second = tree.rows();
        assert!(Arc::ptr_eq(&first, &second));
        tree.set_expanded(&tmp.0, false);
        let changed = tree.rows();
        assert!(!Arc::ptr_eq(&first, &changed));
    }

    #[test]
    fn lists_dirs_first_and_hides_ignored_and_git() {
        let tmp = TempDir::new("list");
        let root = &tmp.0;
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(root.join("b.txt"), "").unwrap();
        std::fs::write(root.join("A.txt"), "").unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target").join("out.bin"), "").unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();

        let mut tree = Tree::new(root);
        settle(&mut tree);
        let rows = tree.rows();
        assert_eq!(
            names(&rows),
            vec![
                tree.root_path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                "src".to_string(),
                ".gitignore".to_string(),
                "A.txt".to_string(),
                "b.txt".to_string(),
            ]
        );
        assert_eq!(rows[0].depth, 0);
        assert!(rows[0].expanded);
        assert!(rows[1].is_dir);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_verified_root_drive_link_is_expandable() {
        let tmp = TempDir::new("mounted");
        let root = &tmp.0;
        let target = root.join("private");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("note"), "test").unwrap();
        let point = root.join(".drive");
        std::os::unix::fs::symlink("private", &point).unwrap();
        std::os::unix::fs::symlink("private", root.join("other")).unwrap();
        let mut tree = Tree::new(root);
        settle(&mut tree);
        assert!(!find_mut(&mut tree.root, &point).unwrap().is_dir);
        tree.workspace_drive_mounted = true;
        tree.refresh();
        settle(&mut tree);
        assert!(find_mut(&mut tree.root, &point).unwrap().is_dir);
        assert!(
            !find_mut(&mut tree.root, &root.join("other"))
                .unwrap()
                .is_dir
        );
        tree.set_expanded(&point, true);
        settle(&mut tree);
        assert!(names(&tree.rows()).contains(&"note".to_owned()));
        tree.workspace_drive_mounted = false;
        tree.refresh();
        settle(&mut tree);
        assert!(!find_mut(&mut tree.root, &point).unwrap().is_dir);
        assert!(!names(&tree.rows()).contains(&"note".to_owned()));
    }

    #[test]
    fn directories_are_read_lazily_on_expand() {
        let tmp = TempDir::new("lazy");
        let root = &tmp.0;
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("src").join("deep")).unwrap();
        std::fs::write(root.join("src").join("main.rs"), "").unwrap();

        let mut tree = Tree::new(root);
        settle(&mut tree);
        let src = root.join("src");
        let node = find_mut(&mut tree.root, &src).expect("src is known");
        assert!(node.children.is_none(), "not read before it is expanded");
        assert_eq!(
            tree.rows().len(),
            2,
            "collapsed directory hides its children"
        );

        tree.set_expanded(&src, true);
        settle(&mut tree);
        let rows = tree.rows();
        assert_eq!(names(&rows)[2..], ["deep", "main.rs"]);
        assert_eq!(rows[2].depth, 2);

        tree.set_expanded(&src, false);
        assert_eq!(tree.rows().len(), 2);
    }

    #[test]
    fn refresh_keeps_expansion_and_sees_new_files() {
        let tmp = TempDir::new("refresh");
        let root = &tmp.0;
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("a.rs"), "").unwrap();
        let mut tree = Tree::new(root);
        tree.set_expanded(&root.join("src"), true);
        settle(&mut tree);
        std::fs::write(root.join("src").join("b.rs"), "").unwrap();
        tree.refresh();
        settle(&mut tree);
        let rows = tree.rows();
        assert_eq!(names(&rows)[2..], ["a.rs", "b.rs"]);
        assert_eq!(tree.expanded_paths(), vec![root.join("src")]);
    }

    /// Polls until `done` holds, or fails after a few seconds.
    fn poll_until(tree: &mut Tree, what: &str, done: impl Fn(&Tree) -> bool) {
        let start = Instant::now();
        while !done(tree) {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            tree.poll();
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_watch_that_keeps_failing_is_tried_less_and_less_often() {
        let mut w = Watching::default();
        let mut waits = Vec::new();
        for _ in 0..8 {
            let before = Instant::now();
            w.retry_later("no".into());
            waits.push((w.retry_at.unwrap() - before).as_secs());
        }
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300, 300]);
    }

    #[test]
    fn a_watched_tree_follows_changes_in_the_folders_it_read() {
        let tmp = TempDir::new("watch");
        let root = &tmp.0;
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("unread")).unwrap();
        std::fs::write(root.join("src").join("a.rs"), "").unwrap();
        let mut tree = Tree::new(root);
        tree.set_expanded(&root.join("src"), true);
        settle(&mut tree);
        tree.set_watching(true);
        poll_until(&mut tree, "the watch never started", Tree::is_watching);
        std::fs::write(root.join("src").join("b.rs"), "").unwrap();
        std::fs::write(root.join("unread").join("c.rs"), "").unwrap();
        poll_until(&mut tree, "b.rs never showed", |t| {
            names(&t.rows()).contains(&"b.rs".to_string())
        });
        // What it saw is kept for the rest of the app (the editor, the git panel), once.
        let seen = tree.take_seen().expect("the watch saw something");
        assert!(
            seen.all || seen.paths.contains(&root.join("src").join("b.rs")),
            "{seen:?}"
        );
        std::fs::remove_file(root.join("src").join("a.rs")).unwrap();
        poll_until(&mut tree, "a.rs never went", |t| {
            !names(&t.rows()).contains(&"a.rs".to_string())
        });
        // A folder never read stays unread: its change asked for nothing.
        let unread = find_mut(&mut tree.root, &root.join("unread")).unwrap();
        assert!(unread.children.is_none() && !unread.loading);
        assert_eq!(tree.expanded_paths(), vec![root.join("src")]);
        // Off: nothing more is followed.
        tree.set_watching(false);
        assert!(!tree.is_watching());
        std::fs::write(root.join("src").join("d.rs"), "").unwrap();
        thread::sleep(Duration::from_millis(500));
        settle(&mut tree);
        assert!(!names(&tree.rows()).contains(&"d.rs".to_string()));
    }

    #[test]
    fn listing_waits_on_the_backend_without_blocking_the_caller() {
        let tmp = TempDir::new("gated");
        let root = &tmp.0;
        std::fs::write(root.join("a.txt"), "").unwrap();
        let (open, gate) = channel();
        let backend = GatedBackend {
            inner: LocalBackend::new(root),
            gate: std::sync::Mutex::new(gate),
        };
        let mut tree = Tree::with_backend(root, Arc::new(backend));
        // The backend has not answered: the tree is usable and shows only the root.
        assert!(!tree.poll());
        assert!(tree.is_loading());
        assert_eq!(tree.rows().len(), 1);

        open.send(()).unwrap();
        settle(&mut tree);
        assert_eq!(names(&tree.rows())[1..], ["a.txt"]);
    }

    #[test]
    fn a_deep_path_expands_once_its_parents_are_read() {
        let tmp = TempDir::new("deep");
        let root = &tmp.0;
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(deep.join("c")).unwrap();
        std::fs::write(deep.join("file.rs"), "").unwrap();

        // Asked for before anything was read, as a restored session does.
        let mut tree = Tree::new(root);
        tree.set_expanded(&deep, true);
        settle(&mut tree);
        let rows = tree.rows();
        assert_eq!(names(&rows)[1..], ["a", "b", "c", "file.rs"]);
        assert_eq!(tree.expanded_paths(), vec![root.join("a"), deep.clone()]);
    }

    #[test]
    fn collapsing_drops_a_pending_expansion() {
        let tmp = TempDir::new("cancel");
        let root = &tmp.0;
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        let mut tree = Tree::new(root);
        tree.set_expanded(&root.join("a").join("b"), true);
        tree.set_expanded(&root.join("a"), false);
        settle(&mut tree);
        assert!(tree.expanded_paths().is_empty());
        assert_eq!(names(&tree.rows())[1..], ["a"]);
    }
}
