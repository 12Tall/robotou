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
pub fn walk(root: &str, cap: usize) -> io::Result<Vec<RelPath>> {
    LocalBackend::new(Path::new(root)).list_files(cap)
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
    let (file, _, modified) = open_read(path, limit)?;
    let mut data = Vec::new();
    stream_read(file, path, limit, |chunk| {
        data.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok((data, modified))
}

pub(crate) fn open_read(path: &str, limit: u64) -> io::Result<(fs::File, u64, Option<u32>)> {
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
    Ok((fs::File::open(path)?, meta.len(), mtime(&meta)))
}

/// Read at most one frame ahead of the consumer, including when the client
/// supplies an unlimited budget. Check growth before forwarding each chunk.
pub(crate) fn stream_read(
    mut file: fs::File,
    path: &str,
    limit: u64,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut remaining = limit;
    let mut buf = vec![0; crate::proto::CHUNK];
    loop {
        let len = remaining.saturating_add(1).min(buf.len() as u64) as usize;
        let n = match file.read(&mut buf[..len]) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        remaining = remaining.checked_sub(n as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::FileTooLarge,
                t!("{path} grew past the limit of {limit} bytes", path, limit),
            )
        })?;
        send(&buf[..n])?;
    }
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
    let _commit = commit_guard();
    robotou_core::workspace_fs::rename_local(Path::new(from), Path::new(to))
}

/// Deletes `path` under `root`.
pub fn remove(root: &str, path: &str) -> io::Result<()> {
    let path = rel(path)?;
    let _commit = commit_guard();
    robotou_core::workspace_fs::remove_local(Path::new(root), &path)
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

/// How an editor reads and writes the files of this machine, by their full paths.
pub trait TextFiles: Send + Sync {
    /// The regular file `path`, where links lead; `FileTooLarge` past `limit` bytes.
    fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>>;

    /// Writes `data` into `path` if it is still `base`: the new version, or `Ok(Err(why))` when it
    /// is not (nothing changed then).
    fn write(
        &self,
        path: &Path,
        base: WriteBase,
        data: Vec<u8>,
    ) -> io::Result<Result<FileVersion, String>>;

    /// Makes the folder `path` and those above it that are not there.
    fn make_folders(&self, path: &Path) -> io::Result<()>;
}

/// [`TextFiles`] read and written by this process with the code the server uses, for tests.
pub struct Direct;

impl TextFiles for Direct {
    fn read(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        read(&path.to_string_lossy(), limit).map(|(data, _)| data)
    }

    fn write(
        &self,
        path: &Path,
        base: WriteBase,
        data: Vec<u8>,
    ) -> io::Result<Result<FileVersion, String>> {
        let mut upload = Upload::in_place(&path.to_string_lossy(), base);
        upload.write(&data)?;
        match upload.commit() {
            Ok(version) => Ok(Ok(version)),
            Err(NotWritten::Conflict(why)) => Ok(Err(why)),
            Err(NotWritten::Failed(e)) => Err(e),
        }
    }

    fn make_folders(&self, path: &Path) -> io::Result<()> {
        make_folders(path, &|path| mkdir(&path.to_string_lossy()))
    }
}

/// Makes the folder `path` with `mkdir`, after those above it that are not there.
pub fn make_folders(path: &Path, mkdir: &dyn Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let made = match (mkdir(path), path.parent()) {
        (Err(e), Some(parent)) if e.kind() == io::ErrorKind::NotFound => {
            make_folders(parent, mkdir)?;
            mkdir(path)
        }
        (made, _) => made,
    };
    match made {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

/// The most an [`Upload::in_place`] holds in memory.
const MAX_IN_PLACE: usize = 256 * 1024 * 1024;

pub(crate) fn commit_guard() -> std::sync::MutexGuard<'static, ()> {
    static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    COMMIT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A file being written.
pub struct Upload {
    target: PathBuf,
    base: WriteBase,
    to: To,
}

/// Where the bytes of an [`Upload`] are until it is committed.
enum To {
    /// In a temporary file beside the target, removed unless committed.
    Beside {
        temp: PathBuf,
        file: Option<fs::File>,
    },
    /// In memory, to be written into the target itself.
    Memory(Vec<u8>),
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
            base,
            to: To::Beside {
                temp,
                file: Some(file),
            },
        })
    }

    /// Starts writing into the file `path` itself, which must still be `base` when the write ends.
    pub fn in_place(path: &str, base: WriteBase) -> Upload {
        Upload {
            target: PathBuf::from(path),
            base,
            to: To::Memory(Vec::new()),
        }
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.to {
            To::Beside {
                file: Some(file), ..
            } => file.write_all(bytes),
            To::Beside { file: None, .. } => Err(io::Error::other("written already")),
            To::Memory(held) if held.len() + bytes.len() > MAX_IN_PLACE => Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("over the limit of {MAX_IN_PLACE} bytes"),
            )),
            To::Memory(held) => {
                held.extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    /// Replaces the target with what was written, if it is still the expected version. A write
    /// whose answer was lost (the connection dropped just after it) finds its own bytes there
    /// when sent again: that is not a conflict.
    pub fn commit(mut self) -> Result<FileVersion, NotWritten> {
        let failed = NotWritten::Failed;
        let (temp, data) = match &mut self.to {
            To::Beside { temp, file } => {
                let file = file.take().expect("not committed twice");
                file.sync_all().map_err(failed)?;
                drop(file);
                (Some(temp.clone()), fs::read(temp).map_err(failed)?)
            }
            To::Memory(held) => (None, std::mem::take(held)),
        };
        // Another request must not validate the same old version before this one replaces it.
        let _commit = commit_guard();
        // In place, links are followed.
        let current = match &temp {
            Some(_) => fs::symlink_metadata(&self.target),
            None => fs::metadata(&self.target),
        };
        let current = match current {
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
                return Err(failed(io::Error::other(match &temp {
                    Some(_) => t!("it is not a regular file on the host"),
                    None => t!("it is not a regular file"),
                })));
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
        match &temp {
            Some(temp) => {
                #[cfg(unix)]
                if let Some(meta) = &current {
                    let _ = fs::set_permissions(temp, meta.permissions());
                }
                fs::rename(temp, &self.target).map_err(failed)?;
            }
            None => fs::write(&self.target, &data).map_err(failed)?,
        }
        let mtime = fs::metadata(&self.target).ok().as_ref().and_then(mtime);
        Ok(FileVersion {
            size: data.len() as u64,
            mtime,
            hash: fnv1a(&data),
        })
    }

    /// Why the target is not the expected version, or `None` when it is.
    fn conflict(&self, current: Option<&fs::Metadata>) -> Result<Option<String>, NotWritten> {
        let here = matches!(self.to, To::Memory(_));
        let expected = match (self.base, current) {
            (WriteBase::Any, _) | (WriteBase::New, None) => return Ok(None),
            (WriteBase::New, Some(_)) => {
                return Ok(Some(if here {
                    t!("a file of that name was made meanwhile")
                } else {
                    t!("a file of that name was made on the host")
                }))
            }
            (WriteBase::Version(_), None) => {
                return Ok(Some(if here {
                    t!("it was deleted on disk")
                } else {
                    t!("it was deleted on the host")
                }))
            }
            (WriteBase::Version(v), Some(_)) => v,
        };
        let meta = current.expect("matched Some above");
        let changed = || {
            Ok(Some(if here {
                t!("it changed on disk since it was opened")
            } else {
                t!("it changed on the host since it was opened")
            }))
        };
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
        if let To::Beside { temp, .. } = &self.to {
            let _ = fs::remove_file(temp);
        }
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
        let files: Vec<&str> = files.iter().map(RelPath::as_str).collect();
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
    fn simultaneous_versioned_writes_do_not_both_commit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let original = format!("needle\n{}\nkeep\n", "x".repeat(1024 * 1024 - 14));
        let base = WriteBase::Version(FileVersion {
            size: original.len() as u64,
            mtime: None,
            hash: fnv1a(original.as_bytes()),
        });

        for attempt in 0..50 {
            fs::write(&file, &original).unwrap();
            let mut replacement = Upload::start(&s(&file), base).unwrap();
            replacement
                .write(original.replacen("needle", "pin", 1).as_bytes())
                .unwrap();
            let mut agent = Upload::in_place(&s(&file), base);
            agent
                .write(original.replacen("keep", "agent", 1).as_bytes())
                .unwrap();
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let other_start = std::sync::Arc::clone(&start);
            let other = std::thread::spawn(move || {
                other_start.wait();
                replacement.commit()
            });
            start.wait();
            let agent = agent.commit();
            let replacement = other.join().unwrap();

            assert!(
                !(agent.is_ok() && replacement.is_ok()),
                "both writes accepted the same base on attempt {attempt}"
            );
        }
    }

    #[test]
    fn moves_and_removals_wait_for_a_version_checked_write() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.txt");
        let to = dir.path().join("to.txt");
        let removed = dir.path().join("removed.txt");
        fs::write(&from, "move").unwrap();
        fs::write(&removed, "remove").unwrap();

        let commit = commit_guard();
        let (started_tx, started_rx) = mpsc::channel();
        let rename_done = Arc::new(AtomicBool::new(false));
        let rename_finished = Arc::clone(&rename_done);
        let rename_started = started_tx.clone();
        let rename_from = s(&from);
        let rename_to = s(&to);
        let rename_thread = std::thread::spawn(move || {
            rename_started.send(()).unwrap();
            let result = rename(&rename_from, &rename_to);
            rename_finished.store(true, Ordering::SeqCst);
            result
        });
        let remove_done = Arc::new(AtomicBool::new(false));
        let remove_finished = Arc::clone(&remove_done);
        let remove_root = s(dir.path());
        let remove_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = remove(&remove_root, "removed.txt");
            remove_finished.store(true, Ordering::SeqCst);
            result
        });

        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let rename_ran_during_commit = rename_done.load(Ordering::SeqCst);
        let remove_ran_during_commit = remove_done.load(Ordering::SeqCst);
        drop(commit);
        rename_thread.join().unwrap().unwrap();
        remove_thread.join().unwrap().unwrap();

        assert!(!rename_ran_during_commit);
        assert!(!remove_ran_during_commit);
        assert!(!from.exists());
        assert!(to.exists());
        assert!(!removed.exists());
    }

    fn write_in_place(
        path: &Path,
        base: WriteBase,
        data: &[u8],
    ) -> Result<FileVersion, NotWritten> {
        let mut upload = Upload::in_place(&s(path), base);
        upload.write(data).unwrap();
        upload.commit()
    }

    /// What `save` makes of every kind of file an editor meets: whether it worked, and the folder
    /// after it.
    fn saved_by(save: impl Fn(&Path, &[u8]) -> bool) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let mut seen = Vec::new();
        for name in ["plain", "run.sh", "read-only", "linked"] {
            fs::write(at(name), "old and longer than the new text").unwrap();
        }
        fs::hard_link(at("linked"), at("linked too")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt as _};
            let mode = |name: &str, mode| {
                fs::set_permissions(at(name), fs::Permissions::from_mode(mode)).unwrap();
            };
            mode("plain", 0o640);
            mode("run.sh", 0o755);
            fs::write(at("target"), "old").unwrap();
            symlink("target", at("link")).unwrap();
            symlink("not there yet", at("dangling")).unwrap();
            // A file that may be written in a folder that may not.
            fs::create_dir(at("closed")).unwrap();
            fs::write(at("closed/file"), "old").unwrap();
            mode("closed", 0o555);
        }
        let mut read_only = fs::metadata(at("read-only")).unwrap().permissions();
        read_only.set_readonly(true);
        fs::set_permissions(at("read-only"), read_only).unwrap();
        let mut names = vec!["plain", "run.sh", "read-only", "linked", "new", "no/folder"];
        if cfg!(unix) {
            names.extend(["link", "dangling", "closed/file", "closed/new"]);
        }
        for name in names {
            // Windows and Unix line endings, and none at the end.
            let worked = save(&at(name), format!("{name}\r\ntwo\nthree").as_bytes());
            seen.push(format!("{name}: {worked}"));
        }
        for folder in ["", "closed"] {
            let Ok(entries) = fs::read_dir(at(folder)) else {
                continue;
            };
            let mut entries: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
            entries.sort();
            for path in entries {
                let name = path.strip_prefix(dir.path()).unwrap().display();
                let meta = fs::symlink_metadata(&path).unwrap();
                #[cfg(unix)]
                let more = {
                    use std::os::unix::fs::MetadataExt as _;
                    format!("{:o}, {} names", meta.mode(), meta.nlink())
                };
                #[cfg(not(unix))]
                let more = format!("read-only {}", meta.permissions().readonly());
                seen.push(format!("{name}: {more}, {:?}", fs::read(&path).ok()));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(at("closed"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        seen
    }

    #[test]
    fn a_write_in_place_does_what_writing_the_file_directly_does() {
        let directly = saved_by(|path, data| fs::write(path, data).is_ok());
        let in_place = saved_by(|path, data| write_in_place(path, WriteBase::Any, data).is_ok());
        assert_eq!(in_place, directly);
    }

    #[test]
    fn a_write_in_place_is_checked_against_the_version_where_links_lead() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        #[cfg(unix)]
        let path = {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let path = file.clone();
        let conflict = |base, data: &[u8]| {
            matches!(
                write_in_place(&path, base, data),
                Err(NotWritten::Conflict(_))
            )
        };
        let v1 = write_in_place(&path, WriteBase::New, b"one").unwrap();
        assert!(conflict(WriteBase::New, b"other"));
        // Changed by another program, also when its size and time stay the same.
        fs::write(&file, "two").unwrap();
        assert!(conflict(WriteBase::Version(v1), b"mine"));
        assert_eq!(fs::read(&file).unwrap(), b"two");
        // The same bytes are there already: not a conflict.
        let v2 = write_in_place(&path, WriteBase::Version(v1), b"two").unwrap();
        let v3 = write_in_place(&path, WriteBase::Version(v2), b"three").unwrap();
        fs::remove_file(&file).unwrap();
        assert!(conflict(WriteBase::Version(v3), b"mine"));
        assert!(!file.exists());
        // Dropped before its end: nothing is written.
        let mut upload = Upload::in_place(&s(&path), WriteBase::Any);
        upload.write(b"half").unwrap();
        drop(upload);
        assert!(!file.exists());
    }

    #[test]
    fn folders_are_made_with_those_above_them() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c");
        Direct.make_folders(&deep).unwrap();
        assert!(deep.is_dir());
        Direct.make_folders(&deep).unwrap();
        fs::write(dir.path().join("file"), "").unwrap();
        assert!(Direct.make_folders(&dir.path().join("file/b")).is_err());
    }

    #[test]
    fn streaming_reads_bound_chunks_honor_cancellation_and_check_growth() {
        use crate::proto::CHUNK;
        let dir = tempfile::tempdir().unwrap();
        let path = s(&dir.path().join("stream"));
        let size = (CHUNK * 3 + 1) as u64;
        fs::File::create(&path).unwrap().set_len(size).unwrap();
        let (file, reported, _) = open_read(&path, u64::MAX).unwrap();
        assert_eq!(reported, size);
        let mut sent = 0;
        let result = stream_read(file, &path, u64::MAX, |bytes| {
            sent += bytes.len();
            Err(io::ErrorKind::BrokenPipe.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(sent, CHUNK);

        let (file, _, _) = open_read(&path, size).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(size + 1)
            .unwrap();
        let mut sent = 0;
        let result = stream_read(file, &path, size, |bytes| {
            assert!(bytes.len() <= CHUNK);
            sent += bytes.len() as u64;
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::FileTooLarge);
        assert!(sent <= size);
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
