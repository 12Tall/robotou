//! The directory tree behind the files pane. A directory is read the first time it is
//! expanded, through a [`FileSystemBackend`] on a worker thread, so a slow disk (or, later, a
//! remote root) never blocks the UI. Results arrive through [`Tree::poll`], which the pane calls on
//! every tick. With the local backend, `.gitignore` rules apply even outside a git repository and
//! `.git` is always hidden; dotfiles other than `.git` are shown.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::workspace_fs::{DirEntry, FileSystemBackend, LocalBackend, RelPath};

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
    /// A directory to list, and whether with the entries the ignore rules exclude.
    requests: Sender<(RelPath, bool)>,
    replies: Receiver<(RelPath, io::Result<Vec<DirEntry>>)>,
    /// Requests sent and not answered yet.
    in_flight: usize,
}

impl Loader {
    fn spawn(backend: Arc<dyn FileSystemBackend>) -> Loader {
        let (requests, jobs) = channel::<(RelPath, bool)>();
        let (done, replies) = channel();
        // The thread ends when the tree, and with it `requests`, is dropped.
        thread::spawn(move || {
            for (dir, all) in jobs {
                let result = if all {
                    backend.list_dir_all(&dir)
                } else {
                    backend.list_dir(&dir)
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

    fn request(&mut self, dir: RelPath, all: bool) {
        if self.requests.send((dir, all)).is_ok() {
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
}

impl Tree {
    /// A tree rooted at the local directory `root`. Its entries are requested at once and show up
    /// after [`Tree::poll`].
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
            loader: Loader::spawn(backend),
            pending_expand: HashSet::new(),
            show_ignored: false,
        };
        let root_path = tree.root.path.clone();
        tree.load(&root_path);
        tree
    }

    /// The root directory.
    pub fn root_path(&self) -> &Path {
        &self.root.path
    }

    /// Every visible line, top to bottom.
    pub fn rows(&self) -> Vec<Row> {
        let mut out = Vec::new();
        push_rows(&self.root, 0, &mut out);
        out
    }

    /// Expands or collapses the directory at `path`. Expanding also expands its ancestors
    /// inside the root, so the entry becomes visible; a path whose ancestors were not read yet is
    /// expanded when their listings arrive.
    pub fn set_expanded(&mut self, path: &Path, expanded: bool) {
        if !path.starts_with(&self.root.path) {
            return;
        }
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
                self.loader.request(rel, self.show_ignored);
            }
        }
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
                self.loader.request(RelPath::root(), on);
            }
        }
    }

    /// Paths of all expanded directories below the root.
    pub fn expanded_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        collect_expanded(&self.root, &mut out);
        out
    }

    /// Applies the listings that have arrived. Returns true when the tree changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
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
        self.loader.request(rel, self.show_ignored);
    }

    /// Puts a listing into the tree. A directory that was read before keeps the expansion and
    /// loaded children of entries that still exist. A failed listing shows as empty.
    fn apply(&mut self, dir: &RelPath, result: io::Result<Vec<DirEntry>>) {
        let path = dir.to_local(&self.root.path);
        let Some(node) = find_mut(&mut self.root, &path) else {
            return;
        };
        node.loading = false;
        let mut fresh: Vec<Node> = result
            .unwrap_or_default()
            .into_iter()
            .map(|entry| Node::new(node.path.join(&entry.name), entry.name, entry.is_dir))
            .collect();
        sort_nodes(&mut fresh);
        if let Some(old) = node.children.take() {
            let mut old: HashMap<PathBuf, Node> =
                old.into_iter().map(|n| (n.path.clone(), n)).collect();
            for child in &mut fresh {
                if let Some(prev) = old.remove(&child.path) {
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

fn push_rows(node: &Node, depth: usize, out: &mut Vec<Row>) {
    out.push(Row {
        path: node.path.clone(),
        name: node.name.clone(),
        depth,
        is_dir: node.is_dir,
        expanded: node.expanded,
    });
    if node.expanded {
        if let Some(children) = &node.children {
            for child in children {
                push_rows(child, depth + 1, out);
            }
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
