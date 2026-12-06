//! The file operations of a host's server (M8-3): listings with the workspace's rules (the same
//! `LocalBackend` a local workspace uses), reading, conflict-checked writing, folders, renames
//! and the agent's search, on the machine the server runs on.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use robotou_core::t;
use robotou_core::workspace_fs::{FileSystemBackend, LocalBackend, RelPath};

use crate::proto::{fnv1a, FileEntry, FileStat, FileVersion, WriteBase};

fn rel(dir: &str) -> io::Result<RelPath> {
    RelPath::parse(dir).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))
}

/// The entries of `dir` under `root`.
pub fn list(root: &str, dir: &str, all: bool) -> io::Result<Vec<FileEntry>> {
    let backend = LocalBackend::new(Path::new(root));
    let dir = rel(dir)?;
    let entries = if all {
        backend.list_dir_all(&dir)?
    } else {
        backend.list_dir(&dir)?
    };
    Ok(entries
        .into_iter()
        .map(|e| FileEntry {
            name: e.name,
            is_dir: e.is_dir,
        })
        .collect())
}

/// Every file under `root`.
pub fn walk(root: &str, cap: usize) -> io::Result<Vec<String>> {
    let files = LocalBackend::new(Path::new(root)).list_files(cap)?;
    Ok(files.into_iter().map(|f| f.as_str().to_string()).collect())
}

fn mtime(meta: &fs::Metadata) -> Option<u32> {
    let secs = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    u32::try_from(secs).ok()
}

/// What is at `path`, not following a link.
pub fn stat(path: &str) -> io::Result<Option<FileStat>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(FileStat {
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            is_symlink: meta.file_type().is_symlink(),
            size: meta.len(),
            mtime: mtime(&meta),
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The regular file `path` (a link is followed) and its modification time; an error past
/// `limit` bytes.
pub fn read(path: &str, limit: u64) -> io::Result<(Vec<u8>, Option<u32>)> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::other(t!("not a regular file: {path}", path)));
    }
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            t!(
                "{path} is {size} bytes, over the limit of {limit}",
                path,
                size = meta.len(),
                limit
            ),
        ));
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    fs::File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            t!("{path} grew past the limit of {limit} bytes", path, limit),
        ));
    }
    Ok((data, mtime(&meta)))
}

fn exists(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        t!("{path} already exists on the host", path),
    )
}

/// Makes the folder `path`.
pub fn mkdir(path: &str) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(exists(path));
    }
    fs::create_dir(path)
}

/// Moves `from` to `to`, never over something.
pub fn rename(from: &str, to: &str) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(exists(to));
    }
    fs::rename(from, to)
}

/// Whether `path` under `root` stays there where links lead, for the agent and plugins; with
/// `writing`, also outside `.git`. A `denied` error when not.
pub fn inside(root: &str, path: &str, writing: bool) -> io::Result<()> {
    let root = fs::canonicalize(root)?;
    let target = rel(path)?.to_local(&root);
    robotou_core::workspace_fs::check_inside(&root, &target, path, writing)
}

/// The agent's search in `dir` under `root`.
pub fn search(root: &str, dir: &str, pattern: &str, max: usize) -> Result<String, String> {
    let root = Path::new(root);
    let dir = rel(dir).map_err(|e| e.to_string())?.to_local(root);
    robotou_core::text_search::search(root, pattern, &dir, max)
}

/// A file being written: the temporary file beside its target, removed unless committed.
pub struct Upload {
    target: PathBuf,
    temp: PathBuf,
    file: Option<fs::File>,
    base: WriteBase,
}

/// How a write ended without replacing the file.
#[derive(Debug)]
pub enum NotWritten {
    /// The file is not the version the write expected.
    Conflict(String),
    Failed(io::Error),
}

impl Upload {
    /// Starts writing `path`, which must still be `base` when the write ends.
    pub fn start(path: &str, base: WriteBase) -> io::Result<Upload> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let target = PathBuf::from(path);
        let name = target
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?
            .to_string_lossy()
            .into_owned();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = target.with_file_name(format!(".{name}.robotou-{}-{n}.tmp", std::process::id()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        Ok(Upload {
            target,
            temp,
            file: Some(file),
            base,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.file {
            Some(file) => file.write_all(bytes),
            None => Err(io::Error::other("written already")),
        }
    }

    /// Replaces the target with what was written, if it is still the expected version. A write
    /// whose answer was lost (the connection dropped just after it) finds its own bytes there
    /// when sent again: that is not a conflict.
    pub fn commit(mut self) -> Result<FileVersion, NotWritten> {
        let failed = NotWritten::Failed;
        let file = self.file.take().expect("not committed twice");
        file.sync_all().map_err(failed)?;
        drop(file);
        let data = fs::read(&self.temp).map_err(failed)?;
        let current = match fs::symlink_metadata(&self.target) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(failed(e)),
        };
        if let Some(meta) = &current {
            if meta.file_type().is_symlink() {
                return Err(failed(io::Error::other(t!(
                    "it is a symbolic link on the host; saving through links is not supported yet"
                ))));
            }
            if !meta.is_file() {
                return Err(failed(io::Error::other(t!(
                    "it is not a regular file on the host"
                ))));
            }
        }
        if let Some(why) = self.conflict(current.as_ref())? {
            let same = current
                .as_ref()
                .is_some_and(|m| m.len() == data.len() as u64)
                && fs::read(&self.target).is_ok_and(|now| now == data);
            if !same {
                return Err(NotWritten::Conflict(why));
            }
            // Sent again after a lost answer: its bytes are there already. The file is left as
            // it is (a new copy would change its time, and so the version the first answer
            // would have given), and its version is the answer.
            let mtime = current.as_ref().and_then(mtime);
            return Ok(FileVersion {
                size: data.len() as u64,
                mtime,
                hash: fnv1a(&data),
            });
        }
        #[cfg(unix)]
        if let Some(meta) = &current {
            let _ = fs::set_permissions(&self.temp, meta.permissions());
        }
        fs::rename(&self.temp, &self.target).map_err(failed)?;
        let mtime = fs::metadata(&self.target).ok().as_ref().and_then(mtime);
        Ok(FileVersion {
            size: data.len() as u64,
            mtime,
            hash: fnv1a(&data),
        })
    }

    /// Why the target is not the expected version, or `None` when it is.
    fn conflict(&self, current: Option<&fs::Metadata>) -> Result<Option<String>, NotWritten> {
        let expected = match (self.base, current) {
            (WriteBase::Any, _) | (WriteBase::New, None) => return Ok(None),
            (WriteBase::New, Some(_)) => {
                return Ok(Some(t!("a file of that name was made on the host")))
            }
            (WriteBase::Version(_), None) => return Ok(Some(t!("it was deleted on the host"))),
            (WriteBase::Version(v), Some(_)) => v,
        };
        let meta = current.expect("matched Some above");
        let changed = || Ok(Some(t!("it changed on the host since it was opened")));
        if meta.len() != expected.size
            || (expected.mtime.is_some() && mtime(meta) != expected.mtime)
        {
            return changed();
        }
        // Same size and time: compare the contents too, since a change within the same second
        // keeps the time.
        let now = fs::read(&self.target).map_err(NotWritten::Failed)?;
        if fnv1a(&now) != expected.hash {
            return changed();
        }
        Ok(None)
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // Not committed (or the rename failed): the temporary file goes.
        let _ = fs::remove_file(&self.temp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn listings_follow_the_workspace_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("target/x"), "").unwrap();
        let mut names: Vec<_> = list(&s(root), "", false)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        assert_eq!(names, [".gitignore", "src"]);
        let all: Vec<_> = list(&s(root), "", true)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(all.contains(&"target".to_string()) && !all.contains(&".git".to_string()));
        let mut files = walk(&s(root), 100).unwrap();
        files.sort();
        assert_eq!(files, [".gitignore", "src/main.rs"]);
        let found = search(&s(root), "src", "fn main", 10).unwrap();
        assert!(found.contains("src/main.rs:1:"), "{found}");
    }

    #[test]
    fn a_write_replaces_only_the_version_it_expects() {
        let dir = tempfile::tempdir().unwrap();
        let path = s(&dir.path().join("a.txt"));
        let write = |base: WriteBase, data: &[u8]| {
            let mut upload = Upload::start(&path, base).unwrap();
            upload.write(data).unwrap();
            upload.commit()
        };
        let v1 = write(WriteBase::New, b"one").unwrap();
        assert_eq!(v1.hash, fnv1a(b"one"));
        assert!(matches!(
            write(WriteBase::New, b"other"),
            Err(NotWritten::Conflict(_))
        ));
        // Sent again after a lost answer: its own bytes are there, and the file is left alone,
        // so the version the first answer gave still holds.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(write(WriteBase::New, b"one").unwrap(), v1);
        let v2 = write(WriteBase::Version(v1), b"two").unwrap();
        // Someone else changed it since v1.
        assert!(matches!(
            write(WriteBase::Version(v1), b"three"),
            Err(NotWritten::Conflict(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(write(WriteBase::Version(v2), b"four").is_ok());
        assert!(write(WriteBase::Any, b"five").is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"five");
        // No temporary files left behind, also when a write is dropped.
        drop(Upload::start(&path, WriteBase::Any).unwrap());
        let left: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn reads_folders_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        let file = s(&dir.path().join("f"));
        fs::write(&file, b"12345").unwrap();
        assert_eq!(read(&file, 5).unwrap().0, b"12345");
        assert_eq!(
            read(&file, 4).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        let sub = s(&dir.path().join("d"));
        mkdir(&sub).unwrap();
        assert_eq!(
            mkdir(&sub).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            rename(&file, &sub).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let moved = s(&dir.path().join("g"));
        rename(&file, &moved).unwrap();
        assert!(stat(&file).unwrap().is_none());
        let st = stat(&moved).unwrap().unwrap();
        assert!(st.is_file && st.size == 5 && st.mtime.is_some());
    }
}
