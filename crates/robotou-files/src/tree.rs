//! The directory tree behind the files pane. A directory is read the first time it is
//! expanded, with the `ignore` crate, so `.gitignore` rules apply even outside a git repository
//! and `.git` is always hidden. Dotfiles other than `.git` are shown.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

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
}

impl Node {
    fn new(path: PathBuf, name: String, is_dir: bool) -> Node {
        Node {
            path,
            name,
            is_dir,
            expanded: false,
            children: None,
        }
    }

    /// Reads the children of a directory that has not been read yet.
    fn load(&mut self) {
        if self.is_dir && self.children.is_none() {
            self.children = Some(read_dir(&self.path));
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

/// Lists the entries directly inside `dir`: directories first, then files, both sorted
/// case-insensitively. Git-ignored entries and `.git` are left out.
pub fn read_dir(dir: &Path) -> Vec<Node> {
    let walker = WalkBuilder::new(dir)
        .max_depth(Some(1))
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != OsStr::new(".git"))
        .build();
    let mut nodes: Vec<Node> = walker
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() == 1)
        .map(|entry| {
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            Node::new(
                entry.path().to_path_buf(),
                entry.file_name().to_string_lossy().into_owned(),
                is_dir,
            )
        })
        .collect();
    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    nodes
}

/// The whole tree under one root directory. The root is always expanded.
#[derive(Debug, Clone)]
pub struct Tree {
    root: Node,
}

impl Tree {
    /// A tree rooted at `root`, with the root's entries read.
    pub fn new(root: &Path) -> Tree {
        let mut node = Node::new(root.to_path_buf(), display_name(root), true);
        node.expanded = true;
        node.load();
        Tree { root: node }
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
    /// inside the root, so the entry becomes visible.
    pub fn set_expanded(&mut self, path: &Path, expanded: bool) {
        if expanded {
            for ancestor in path.ancestors().skip(1) {
                if let Some(node) = find_mut(&mut self.root, ancestor) {
                    node.expanded = true;
                }
            }
        }
        if let Some(node) = find_mut(&mut self.root, path) {
            node.expanded = expanded;
            if expanded {
                node.load();
            }
        }
    }

    /// Re-reads every directory that has been read, keeping which ones are expanded.
    pub fn refresh(&mut self) {
        refresh_node(&mut self.root);
    }

    /// Paths of all expanded directories below the root.
    pub fn expanded_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        collect_expanded(&self.root, &mut out);
        out
    }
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

/// Finds the node at `path`, reading directories on the way down.
fn find_mut<'a>(node: &'a mut Node, path: &Path) -> Option<&'a mut Node> {
    if node.path.as_path() == path {
        return Some(node);
    }
    if !path.starts_with(&node.path) {
        return None;
    }
    node.load();
    node.children
        .as_mut()?
        .iter_mut()
        .find(|child| path.starts_with(&child.path))
        .and_then(|child| find_mut(child, path))
}

/// Re-reads a directory that was read before. Expansion state and the loaded children of
/// entries that still exist are carried over.
fn refresh_node(node: &mut Node) {
    let Some(old) = node.children.take() else {
        return;
    };
    let mut old: HashMap<PathBuf, Node> = old.into_iter().map(|n| (n.path.clone(), n)).collect();
    let mut fresh = read_dir(&node.path);
    for child in &mut fresh {
        if let Some(prev) = old.remove(&child.path) {
            child.expanded = prev.expanded;
            child.children = prev.children;
        }
        refresh_node(child);
    }
    node.children = Some(fresh);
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

        let tree = Tree::new(root);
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
        let src = root.join("src");
        let node = find_mut(&mut tree.root, &src).expect("src is known");
        assert!(node.children.is_none(), "not read before it is expanded");
        assert_eq!(
            tree.rows().len(),
            2,
            "collapsed directory hides its children"
        );

        tree.set_expanded(&src, true);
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
        std::fs::write(root.join("src").join("b.rs"), "").unwrap();
        tree.refresh();
        let rows = tree.rows();
        assert_eq!(names(&rows)[2..], ["a.rs", "b.rs"]);
        assert_eq!(tree.expanded_paths(), vec![root.join("src")]);
    }
}
