//! File access for a workspace, behind a backend so the same callers can later work on a remote
//! root (see ADR 0001). Paths given to a backend are workspace-relative POSIX paths
//! ([`RelPath`]), so they mean the same on every client OS; each backend maps them onto its own
//! root. Backend calls may block (a remote one waits on the network), so callers run them off
//! the UI thread.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use ignore::WalkBuilder;
use thiserror::Error;

/// A path inside a workspace, relative to its root: `""` is the root, and components are joined
/// by `/`. It can never be absolute or climb out of the root.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct RelPath(String);

/// Why a string or path is not a valid [`RelPath`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RelPathError {
    /// The path is absolute or has a drive or root prefix.
    #[error("path is not relative: {0}")]
    Absolute(String),
    /// A component is `..`, `.`, empty, or contains a separator or NUL.
    #[error("invalid path component in {0}")]
    BadComponent(String),
    /// A local path is not inside the workspace root.
    #[error("path is outside the workspace: {0}")]
    Outside(String),
}

impl RelPath {
    /// The workspace root.
    pub fn root() -> RelPath {
        RelPath(String::new())
    }

    /// Parses a `/`-separated relative path. `""` is the root; empty, `.` and `..` components,
    /// backslashes and NUL are refused, so a parsed path never leaves the root.
    pub fn parse(text: &str) -> Result<RelPath, RelPathError> {
        if text.is_empty() {
            return Ok(RelPath::root());
        }
        if text.starts_with('/') {
            return Err(RelPathError::Absolute(text.to_string()));
        }
        if text.split('/').any(|part| !valid_component(part)) {
            return Err(RelPathError::BadComponent(text.to_string()));
        }
        Ok(RelPath(text.to_string()))
    }

    /// The path of `name` inside this directory. `name` must be a single valid component.
    pub fn join(&self, name: &str) -> Result<RelPath, RelPathError> {
        if !valid_component(name) {
            return Err(RelPathError::BadComponent(name.to_string()));
        }
        Ok(if self.0.is_empty() {
            RelPath(name.to_string())
        } else {
            RelPath(format!("{}/{name}", self.0))
        })
    }

    /// The path as `/`-separated text; `""` for the root.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the workspace root.
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The local path of this entry under `root`.
    pub fn to_local(&self, root: &Path) -> PathBuf {
        let mut path = root.to_path_buf();
        if !self.0.is_empty() {
            path.extend(self.0.split('/'));
        }
        path
    }

    /// The workspace path of a local `path` under `root`. Only plain components are accepted,
    /// so `..` or a path outside `root` gives an error rather than a path that escapes.
    pub fn from_local(root: &Path, path: &Path) -> Result<RelPath, RelPathError> {
        let shown = || path.display().to_string();
        let rest = path
            .strip_prefix(root)
            .map_err(|_| RelPathError::Outside(shown()))?;
        let mut out = RelPath::root();
        for component in rest.components() {
            match component {
                Component::Normal(name) => {
                    let name = name
                        .to_str()
                        .ok_or_else(|| RelPathError::BadComponent(shown()))?;
                    out = out.join(name)?;
                }
                Component::CurDir => {}
                _ => return Err(RelPathError::BadComponent(shown())),
            }
        }
        Ok(out)
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() { "." } else { &self.0 })
    }
}

fn valid_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains(['/', '\\', '\0'])
        // `C:` and similar would turn into a drive prefix on Windows.
        && !(part.len() == 2 && part.ends_with(':'))
}

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The entry's name, a single path component.
    pub name: String,
    /// Whether the entry is a directory. A symbolic link is not followed, so a link to a
    /// directory is not one.
    pub is_dir: bool,
}

/// File access for one workspace root. Implementations may block and must be usable from a
/// worker thread.
pub trait FileSystemBackend: Send + Sync {
    /// The entries directly inside `dir`, in no particular order. `.git` and entries the
    /// workspace's ignore rules exclude are left out.
    fn list_dir(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>>;

    /// Every regular file under the root, in no particular order, with the same rules as
    /// [`FileSystemBackend::list_dir`]. Stops after `cap` entries (files and directories) have
    /// been visited, so a huge tree costs a bounded amount. Names that are not valid UTF-8 are
    /// left out.
    fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>>;
}

/// The backend for a root on this machine. Listings apply `.gitignore` rules, even outside a
/// git repository, and always hide `.git`; other dotfiles are shown.
#[derive(Debug, Clone)]
pub struct LocalBackend {
    root: PathBuf,
}

impl LocalBackend {
    /// A backend for the directory `root`.
    pub fn new(root: &Path) -> LocalBackend {
        LocalBackend {
            root: root.to_path_buf(),
        }
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl FileSystemBackend for LocalBackend {
    fn list_dir(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        let path = dir.to_local(&self.root);
        // The walker reports an unreadable or missing directory as an entry error; check first
        // so the caller gets the real error instead of an empty listing.
        if !std::fs::metadata(&path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("not a directory: {}", path.display()),
            ));
        }
        let walker = WalkBuilder::new(&path)
            .max_depth(Some(1))
            .hidden(false)
            .require_git(false)
            .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != OsStr::new(".git"))
            .build();
        Ok(walker
            .filter_map(Result::ok)
            .filter(|entry| entry.depth() == 1)
            .map(|entry| DirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir: entry.file_type().is_some_and(|t| t.is_dir()),
            })
            .collect())
    }

    fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>> {
        if !std::fs::metadata(&self.root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("not a directory: {}", self.root.display()),
            ));
        }
        let walker = WalkBuilder::new(&self.root)
            .hidden(false)
            .require_git(false)
            .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != OsStr::new(".git"))
            .build();
        Ok(walker
            .filter_map(Result::ok)
            .take(cap)
            .filter(|entry| entry.depth() > 0 && entry.file_type().is_some_and(|t| t.is_file()))
            .filter_map(|entry| RelPath::from_local(&self.root, entry.path()).ok())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_plain_relative_paths() {
        assert_eq!(RelPath::parse("").unwrap(), RelPath::root());
        assert_eq!(
            RelPath::parse("src/main.rs").unwrap().as_str(),
            "src/main.rs"
        );
        assert_eq!(RelPath::parse(".github").unwrap().as_str(), ".github");
    }

    #[test]
    fn parse_refuses_paths_that_could_leave_the_root() {
        for bad in [
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "a/./b",
            "a/",
            "a\\b",
            "C:",
            "a\0b",
        ] {
            assert!(RelPath::parse(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn join_takes_one_component() {
        let src = RelPath::root().join("src").unwrap();
        assert_eq!(src.join("lib.rs").unwrap().as_str(), "src/lib.rs");
        assert!(src.join("a/b").is_err());
        assert!(src.join("..").is_err());
    }

    #[test]
    fn local_paths_round_trip_and_stay_inside() {
        let root = Path::new("/work/project");
        let rel = RelPath::parse("src/main.rs").unwrap();
        let local = rel.to_local(root);
        assert_eq!(local, root.join("src").join("main.rs"));
        assert_eq!(RelPath::from_local(root, &local).unwrap(), rel);
        assert_eq!(RelPath::from_local(root, root).unwrap(), RelPath::root());
        assert!(RelPath::from_local(root, Path::new("/work/other")).is_err());
        assert!(RelPath::from_local(root, &root.join("..").join("other")).is_err());
    }

    #[test]
    fn local_listing_hides_git_and_ignored_entries_and_reports_errors() {
        let dir = std::env::temp_dir().join(format!("robotou-core-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("README.md"), "").unwrap();
        let backend = LocalBackend::new(&dir);

        let mut entries = backend.list_dir(&RelPath::root()).unwrap();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let shown: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.is_dir))
            .collect();
        assert_eq!(
            shown,
            [(".gitignore", false), ("README.md", false), ("src", true)]
        );
        assert!(backend
            .list_dir(&RelPath::parse("missing").unwrap())
            .is_err());
        assert!(backend
            .list_dir(&RelPath::parse("README.md").unwrap())
            .is_err());

        std::fs::write(dir.join("src").join("main.rs"), "").unwrap();
        std::fs::write(dir.join("target").join("out.bin"), "").unwrap();
        let mut files: Vec<String> = backend
            .list_files(20_000)
            .unwrap()
            .iter()
            .map(|f| f.as_str().to_string())
            .collect();
        files.sort();
        assert_eq!(files, [".gitignore", "README.md", "src/main.rs"]);
        assert!(
            backend.list_files(1).unwrap().is_empty(),
            "the root alone uses the cap"
        );
        assert!(LocalBackend::new(&dir.join("missing"))
            .list_files(10)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
