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

    /// Parses a `/`-separated relative path. `""` is the root; empty, `.` and `..` components
    /// and NUL are refused. Backslashes are names on Unix and separators on Windows.
    pub fn parse(text: &str) -> Result<RelPath, RelPathError> {
        if text.is_empty() {
            return Ok(RelPath::root());
        }
        if text.starts_with('/') {
            return Err(RelPathError::Absolute(text.to_string()));
        }
        if !valid_components(text) {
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
        // The usual case, quickly: a large tree has many. Anything else is taken apart below.
        #[cfg(unix)]
        if let (Some(root), Some(path)) = (root.to_str(), path.to_str()) {
            let rest = path.strip_prefix(root).and_then(|r| r.strip_prefix('/'));
            if let Some(rest) = rest.filter(|rest| valid_components(rest)) {
                return Ok(RelPath(rest.to_string()));
            }
        }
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

/// Whether every part of `text` between `/` is a [`valid_component`], in one pass.
fn valid_components(text: &str) -> bool {
    let bytes = text.as_bytes();
    let valid = |part: &[u8]| !matches!(part, [] | [b'.'] | [b'.', b'.'] | [_, b':']);
    let mut start = 0;
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'/' if valid(&bytes[start..at]) => start = at + 1,
            b'/' | 0 => return false,
            b'\\' if cfg!(windows) => return false,
            _ => {}
        }
    }
    valid(&bytes[start..])
}

fn valid_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains(['/', '\0'])
        && (!cfg!(windows) || !part.contains('\\'))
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

    /// The entries directly inside `dir` with those the ignore rules exclude (`.git` is still
    /// left out), for showing hidden files. A backend without ignore rules lists as
    /// [`FileSystemBackend::list_dir`] does.
    fn list_dir_all(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        self.list_dir(dir)
    }

    /// Every regular file under the root, in no particular order, with the same rules as
    /// [`FileSystemBackend::list_dir`]. Stops after `cap` entries (files and directories) have
    /// been visited, so a huge tree costs a bounded amount. Names that are not valid UTF-8 are
    /// left out.
    fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>>;

    /// The contents of the regular file `path`; an error past `limit` bytes. For copying a file
    /// out of the workspace (a download).
    fn read_file(&self, path: &RelPath, _limit: u64) -> io::Result<Vec<u8>> {
        Err(unsupported(path))
    }

    /// Writes `data` as the file `path`: a new file, unless `overwrite`, when one already there
    /// is replaced ([`io::ErrorKind::AlreadyExists`] otherwise). For copying a file into the
    /// workspace (an upload).
    fn write_file(&self, path: &RelPath, _data: &[u8], _overwrite: bool) -> io::Result<()> {
        Err(unsupported(path))
    }

    /// Makes the folder `path`, whose parent exists; [`io::ErrorKind::AlreadyExists`] when
    /// something is there.
    fn create_dir(&self, path: &RelPath) -> io::Result<()> {
        Err(unsupported(path))
    }

    /// Moves or renames `from` to `to`, a file or a folder. Never replaces: something at `to`
    /// is [`io::ErrorKind::AlreadyExists`].
    fn rename(&self, from: &RelPath, _to: &RelPath) -> io::Result<()> {
        Err(unsupported(from))
    }

    /// Deletes `path` for good, a folder with everything in it. A link is deleted, not what it leads
    /// to. The root, `.git` and what is outside the root where links lead are refused.
    fn remove(&self, path: &RelPath) -> io::Result<()> {
        Err(unsupported(path))
    }

    /// Changes under the root as they happen, for the files tree to follow (M8-3b); `None` when
    /// this backend cannot watch.
    fn watch(&self) -> io::Result<Option<crate::watch::Watch<RelPath>>> {
        Ok(None)
    }
}

fn unsupported(path: &RelPath) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("cannot copy files here: {path}"),
    )
}

/// The contents of the regular file at `path` on this machine; an error past `limit` bytes,
/// so a huge file is refused before it is read into memory.
pub fn read_local(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "{} is {} MiB, over the {} MiB limit",
                path.display(),
                meta.len().div_ceil(1 << 20),
                limit >> 20
            ),
        ));
    }
    std::fs::read(path)
}

/// Writes `data` as the file at `path` on this machine: a new file, unless `overwrite`. A file
/// replaced is replaced in one step (written beside it, then renamed over it), so it is never
/// left half written.
pub fn write_local(path: &Path, data: &[u8], overwrite: bool) -> io::Result<()> {
    use std::io::Write as _;
    if !overwrite {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        return file.write_all(data).inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        });
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(io::Error::other(format!("{} is a folder", path.display())));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.robotou-{}", std::process::id()));
    let written = std::fs::write(&temp, data).and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Deletes `path` under `root` on this machine; see [`FileSystemBackend::remove`].
pub fn remove_local(root: &Path, path: &RelPath) -> io::Result<()> {
    let refused = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    let text = path.as_str();
    if text.is_empty() {
        return refused("the project's own folder is not deleted".into());
    }
    // `.GIT` is the same folder on some systems.
    if text
        .split('/')
        .any(|part| part.eq_ignore_ascii_case(".git"))
    {
        return refused(format!("{text} belongs to git"));
    }
    let root = std::fs::canonicalize(root)?;
    let target = path.to_local(&root);
    // Where the folder it is in really is: the entry itself may be a link, which is what goes.
    let parent = std::fs::canonicalize(target.parent().unwrap_or(&root))?;
    let in_git = parent.strip_prefix(&root).map(|rest| {
        rest.components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    });
    match in_git {
        Err(_) => return refused(format!("{text} is outside the project")),
        Ok(true) => return refused(format!("{text} belongs to git")),
        Ok(false) => {}
    }
    let kind = std::fs::symlink_metadata(&target)?.file_type();
    if kind.is_dir() {
        // Does not follow links inside it.
        return std::fs::remove_dir_all(&target);
    }
    match std::fs::remove_file(&target) {
        // A link to a folder is deleted as a folder on Windows.
        Err(_) if cfg!(windows) && kind.is_symlink() => std::fs::remove_dir(&target),
        other => other,
    }
}

/// Moves or renames `from` to `to` on this machine, never over something else.
pub fn rename_local(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", windows))]
    if from.parent() != to.parent() {
        return crate::scoped_fs::move_new(from, to);
    }
    // Preserve case-only renames within a directory on case-insensitive disks.
    let same = || {
        from.canonicalize()
            .ok()
            .is_some_and(|from| to.canonicalize().ok() == Some(from))
    };
    if std::fs::symlink_metadata(to).is_ok() && !same() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    std::fs::rename(from, to)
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

    fn list_dir_all(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        let path = dir.to_local(&self.root);
        Ok(std::fs::read_dir(&path)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name() != OsStr::new(".git"))
            .map(|entry| DirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                // As in the walk: a link is not followed.
                is_dir: entry.file_type().is_ok_and(|t| t.is_dir()),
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

    fn read_file(&self, path: &RelPath, limit: u64) -> io::Result<Vec<u8>> {
        read_local(&path.to_local(&self.root), limit)
    }

    fn write_file(&self, path: &RelPath, data: &[u8], overwrite: bool) -> io::Result<()> {
        write_local(&path.to_local(&self.root), data, overwrite)
    }

    fn create_dir(&self, path: &RelPath) -> io::Result<()> {
        std::fs::create_dir(path.to_local(&self.root))
    }

    fn rename(&self, from: &RelPath, to: &RelPath) -> io::Result<()> {
        rename_local(&from.to_local(&self.root), &to.to_local(&self.root))
    }

    fn remove(&self, path: &RelPath) -> io::Result<()> {
        remove_local(&self.root, path)
    }

    fn watch(&self) -> io::Result<Option<crate::watch::Watch<RelPath>>> {
        let root = self.root.clone();
        let watch = crate::watch::watch_dir(&self.root)?;
        Ok(Some(
            watch.map(move |path| RelPath::from_local(&root, &path).ok()),
        ))
    }
}

/// Whether `path` (under `root` by its text, which is canonical) stays in `root` where links lead;
/// with `writing`, also outside `.git`. `shown` names it in the error, which is of the kind
/// `PermissionDenied` when the path is refused.
pub fn check_inside(root: &Path, path: &Path, shown: &str, writing: bool) -> io::Result<()> {
    let refused = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    let outside = || refused(format!("{shown} is outside the project"));
    if !path.starts_with(root) {
        return outside();
    }
    // The part that is there. A link is there even when its target is not: writing to it would
    // make the target, wherever that is.
    let mut existing = path;
    while std::fs::symlink_metadata(existing).is_err() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let real = match std::fs::canonicalize(existing) {
        Ok(real) if real.starts_with(root) => real,
        Ok(_) => return outside(),
        // The root itself may not be there.
        Err(_) if !existing.starts_with(root) || existing == root => existing.to_path_buf(),
        Err(e) => return refused(format!("{shown}: {e}")),
    };
    if writing {
        // By the name given and by where links lead; `.GIT` is the same folder on some systems.
        let in_git = |p: &Path| {
            p.strip_prefix(root)
                .unwrap_or(Path::new(""))
                .components()
                .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
        };
        if in_git(path) || in_git(&real) {
            return refused(format!(
                "{shown}: the .git directory is not written by the agent"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_redirected_parent_cannot_change_either_end_of_a_move() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = dir.path().join("target");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let from = dir.path().join("file");
        std::fs::write(&from, "mine").unwrap();
        assert!(rename_local(&from, &link.join("file")).is_err());
        assert!(from.is_file());
        assert!(!outside.path().join("file").exists());
        std::fs::write(outside.path().join("other"), "unrelated").unwrap();
        assert!(rename_local(&link.join("other"), &dir.path().join("other")).is_err());
        assert!(outside.path().join("other").is_file());
    }

    #[test]
    fn cross_directory_moves_never_replace_a_destination() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("file");
        let to = dir.path().join("target/file");
        std::fs::create_dir(to.parent().unwrap()).unwrap();
        std::fs::write(&from, "mine").unwrap();
        std::fs::write(&to, "theirs").unwrap();
        assert_eq!(
            rename_local(&from, &to).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "theirs");
        std::fs::remove_file(&to).unwrap();
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink(&from, &to).unwrap();
            assert!(rename_local(&from, &to).is_err());
            assert!(to.is_symlink());
            std::fs::remove_file(&to).unwrap();
        }
        rename_local(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "mine");
    }

    #[test]
    fn deleting_takes_the_entry_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["a/b", ".git", "sub/.git"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in ["a/b/x", "two  spaces", "two spaces", ".git/config"] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        std::fs::write(outside.path().join("keep"), "x").unwrap();
        let backend = LocalBackend::new(root);
        let remove = |path: &str| {
            backend
                .remove(&RelPath::parse(path).unwrap())
                .map_err(|e| e.kind())
        };
        let denied = Err(io::ErrorKind::PermissionDenied);
        for path in ["", ".git", ".GIT", ".git/config", "sub/.git"] {
            assert_eq!(remove(path), denied, "{path:?}");
        }
        assert_eq!(remove("nothing"), Err(io::ErrorKind::NotFound));
        assert_eq!(remove("two  spaces"), Ok(()));
        assert!(root.join("two spaces").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(outside.path(), root.join("out")).unwrap();
            symlink(outside.path(), root.join("a/out")).unwrap();
            symlink(".git", root.join("g")).unwrap();
            assert_eq!(remove("out/keep"), denied);
            assert_eq!(remove("g/config"), denied);
            assert_eq!(remove("out"), Ok(()), "the link");
            assert!(std::fs::symlink_metadata(root.join("out")).is_err());
        }
        assert_eq!(remove("a"), Ok(()), "with everything in it");
        assert!(!root.join("a").exists());
        assert!(outside.path().join("keep").exists());
        assert!(root.join(".git/config").exists());
    }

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
            "C:",
            "a\0b",
        ] {
            assert!(RelPath::parse(bad).is_err(), "{bad:?} was accepted");
        }
        if cfg!(windows) {
            assert!(RelPath::parse("a\\b").is_err());
        } else {
            assert_eq!(RelPath::parse("a\\b").unwrap().as_str(), "a\\b");
        }
    }

    #[test]
    fn the_check_in_one_pass_agrees_with_the_one_by_part() {
        let parts = [
            "", ".", "..", "...", "a", "ab", "C:", "é:", "a:b", ":", ".git", "a\\b", "\0", "é",
        ];
        for a in parts {
            assert_eq!(valid_components(a), valid_component(a), "{a:?}");
            for b in parts {
                let text = format!("{a}/{b}");
                let by_part = valid_component(a) && valid_component(b);
                assert_eq!(valid_components(&text), by_part, "{text:?}");
            }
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
        assert!(RelPath::from_local(root, Path::new("/work/project2/a")).is_err());
        let odd = RelPath::from_local(root, Path::new("/work/project/./src//main.rs"));
        assert_eq!(odd.unwrap(), rel);
        assert!(RelPath::from_local(root, &root.join("..").join("other")).is_err());
    }

    #[test]
    fn local_listing_hides_git_and_ignored_entries_and_reports_errors() {
        let owner = tempfile::tempdir().unwrap();
        let dir = owner.path();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("README.md"), "").unwrap();
        let backend = LocalBackend::new(dir);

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
        // With the hidden ones: what .gitignore excludes shows, .git still not.
        let mut all: Vec<String> = backend
            .list_dir_all(&RelPath::root())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        all.sort();
        assert!(all.contains(&"target".to_string()), "{all:?}");
        assert!(!all.contains(&".git".to_string()), "{all:?}");
        assert!(
            backend.list_files(1).unwrap().is_empty(),
            "the root alone uses the cap"
        );
        assert!(LocalBackend::new(&dir.join("missing"))
            .list_files(10)
            .is_err());
    }

    #[test]
    fn local_files_are_read_within_a_limit_and_written_new_unless_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(dir.path());
        let file = RelPath::parse("a.txt").unwrap();
        backend.write_file(&file, b"one", false).unwrap();
        assert_eq!(backend.read_file(&file, 3).unwrap(), b"one");
        assert_eq!(
            backend.read_file(&file, 2).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(
            backend.write_file(&file, b"two", false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(backend.read_file(&file, 10).unwrap(), b"one", "kept");
        backend.write_file(&file, b"two", true).unwrap();
        assert_eq!(backend.read_file(&file, 10).unwrap(), b"two");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no temporary file left"
        );
        assert!(backend.read_file(&RelPath::root(), 10).is_err(), "a folder");
        std::fs::create_dir(dir.path().join("d")).unwrap();
        assert!(backend
            .write_file(&RelPath::parse("d").unwrap(), b"x", true)
            .is_err());
    }
}
