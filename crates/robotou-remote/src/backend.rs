//! [`RemoteBackend`]: the workspace file listing of a root on a remote host, over SFTP.
//!
//! It follows the same rules as `robotou_core::workspace_fs::LocalBackend`, so a remote project
//! lists like a local one: `.git` is always hidden, other dotfiles are shown, `.gitignore` files at
//! the root and in subdirectories apply (even outside a git repository), and symbolic links are
//! not followed. Unlike the local walk, the global git excludes and `.git/info/exclude` are not
//! read; and a parent directory's `.gitignore` is read again only when that directory is listed.
//!
//! One SFTP session is opened when first needed and kept. When it breaks (the connection dropped,
//! say), the request is tried once more on a new session.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;
use robotou_core::t;
use robotou_core::workspace_fs::{DirEntry, FileSystemBackend, RelPath};

use crate::sftp::{status, Entry, Sftp, SftpError};
use crate::ssh::OpenSsh;

/// The largest `.gitignore` read; a bigger one is not applied.
const MAX_IGNORE_FILE: u64 = 1024 * 1024;

type Opener = Box<dyn Fn() -> Result<Sftp, SftpError> + Send + Sync>;
type Client = crate::sftp::SftpClient<
    std::io::BufReader<std::process::ChildStdout>,
    std::io::BufWriter<std::process::ChildStdin>,
>;

/// `.gitignore` rules by workspace-relative directory (`""` for the root); `None` when the
/// directory has none.
type Rules = HashMap<String, Option<Arc<Gitignore>>>;

/// Which version of a remote file a local copy was made from: enough to tell, before saving
/// over it, whether the host's file changed since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Version {
    pub size: u64,
    /// Seconds since the epoch, as SFTP v3 reports it; `None` when the server sends none.
    pub mtime: Option<u32>,
    /// FNV-1a of the contents, which catches a change within the same second and size.
    pub hash: u64,
}

impl Version {
    /// The version of `data` with modification time `mtime`.
    pub fn of(data: &[u8], mtime: Option<u32>) -> Version {
        Version {
            size: data.len() as u64,
            mtime,
            hash: fnv1a(data),
        }
    }
}

fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// A remote file as fetched: its contents and the version of it that was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub data: Vec<u8>,
    pub version: Version,
}

/// What a save expects to replace on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// The file must not exist yet.
    New,
    /// The file must still be this version.
    Version(Version),
    /// Whatever is there is replaced (the user chose to overwrite it).
    Any,
}

/// Why a save did not replace the host's file. In every case the host's file is as it was.
#[derive(Debug)]
pub enum StoreError {
    /// The host's file is not the version the copy was made from.
    Conflict(String),
    /// The save could not be done (the connection, permissions, a symlink, …).
    Failed(io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Conflict(why) => write!(f, "{why}"),
            StoreError::Failed(err) => write!(f, "{err}"),
        }
    }
}

/// The files of a remote workspace: listings, plus fetching a file to edit a local copy and
/// saving it back.
pub trait RemoteFiles: FileSystemBackend {
    /// The contents of the regular file `path`; an error past `limit` bytes.
    fn fetch(&self, path: &RelPath, limit: u64) -> io::Result<Fetched>;

    /// Replaces `path` on the host with `data`, if the host's file is still `base`. The data is
    /// written to a temporary file in the same directory, which is then renamed over the file in
    /// one step, so the host's file is never left half written. Returns the new version.
    fn store(&self, path: &RelPath, data: &[u8], base: Base) -> Result<Version, StoreError>;

    /// The agent's `search_text` in `dir`, run on the host when this backend can (through
    /// the host's robotou server); `None` when it cannot, and the caller searches another way.
    fn search(&self, _dir: &RelPath, _pattern: &str, _max: usize) -> Option<io::Result<String>> {
        None
    }

    /// The connection to the host's robotou server behind these files, for running programs
    /// there too (git, the agent's commands, language servers); `None` over SFTP.
    fn host_link(&self) -> Option<std::sync::Arc<crate::HostLink>> {
        None
    }
}

/// The file listing of one root directory on a remote host.
pub struct RemoteBackend {
    root: String,
    open: Opener,
    session: Mutex<Option<Sftp>>,
    rules: Mutex<Rules>,
}

impl RemoteBackend {
    /// A backend for the absolute POSIX directory `root`, whose SFTP sessions `open` starts.
    pub fn new(
        root: &str,
        open: impl Fn() -> Result<Sftp, SftpError> + Send + Sync + 'static,
    ) -> Result<RemoteBackend, String> {
        if !root.starts_with('/') || root.contains(['\0', '\n']) {
            return Err(t!(
                "remote root must be an absolute path: {root}",
                root = format!("{root:?}")
            ));
        }
        Ok(RemoteBackend {
            root: root.to_string(),
            open: Box::new(open),
            session: Mutex::new(None),
            rules: Mutex::new(HashMap::new()),
        })
    }

    /// A backend for `root` on `destination`, reached with `ssh`.
    pub fn over_ssh(ssh: OpenSsh, destination: &str, root: &str) -> Result<RemoteBackend, String> {
        crate::ssh::check_destination(destination).map_err(|e| e.to_string())?;
        let destination = destination.to_string();
        RemoteBackend::new(root, move || Sftp::spawn(ssh.sftp_command(&destination)?))
    }

    /// The root directory on the host.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// The host path of a workspace path.
    fn remote_path(&self, rel: &str) -> String {
        if rel.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{rel}", self.root.trim_end_matches('/'))
        }
    }

    fn rules(&self) -> MutexGuard<'_, Rules> {
        self.rules.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `op` on the session, opening one when there is none. A session that turns out to be
    /// broken is replaced and `op` tried once more; a new session that fails is not retried.
    fn with_session<T>(
        &self,
        mut op: impl FnMut(&mut Client) -> Result<T, SftpError>,
    ) -> Result<T, SftpError> {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let mut fresh = false;
        loop {
            if session.is_none() {
                *session = Some((self.open)()?);
                fresh = true;
            }
            let result = op(session.as_mut().expect("opened above").client());
            match result {
                Err(err) if err.is_fatal() => {
                    *session = None;
                    if fresh {
                        return Err(err);
                    }
                }
                other => return other,
            }
        }
    }

    /// Lists `dir` with the client, applying the ignore rules and refreshing `dir`'s own.
    fn list(&self, client: &mut Client, dir: &str) -> Result<Vec<Entry>, SftpError> {
        self.list_with(client, dir, false)
    }

    /// The entries of `dir`; with `all`, those the ignore rules exclude too.
    fn list_with(
        &self,
        client: &mut Client,
        dir: &str,
        all: bool,
    ) -> Result<Vec<Entry>, SftpError> {
        let entries = client.read_dir(&self.remote_path(dir))?;
        let own = match entries
            .iter()
            .find(|e| e.name == ".gitignore" && e.attrs.is_file())
        {
            Some(_) => self.read_rules(client, dir),
            None => None,
        };
        self.rules().insert(dir.to_string(), own);
        self.load_parent_rules(client, dir);
        let rules = self.rules();
        Ok(entries
            .into_iter()
            .filter(|e| e.name != ".git")
            .filter(|e| all || !ignored(&rules, &join(dir, &e.name), e.attrs.is_dir()))
            .collect())
    }

    /// Reads the rules of the parents of `dir` that were never listed (a deep directory restored
    /// from a session, say).
    fn load_parent_rules(&self, client: &mut Client, dir: &str) {
        let mut parent = dir;
        while let Some(at) = parent.rfind('/').or((!parent.is_empty()).then_some(0)) {
            parent = &parent[..at];
            if !self.rules().contains_key(parent) {
                let rules = self.read_rules(client, parent);
                self.rules().insert(parent.to_string(), rules);
            }
        }
    }

    fn read_rules(&self, client: &mut Client, dir: &str) -> Option<Arc<Gitignore>> {
        let path = self.remote_path(&join(dir, ".gitignore"));
        let text = client.read_file(&path, MAX_IGNORE_FILE).ok()?;
        parse_rules(&String::from_utf8_lossy(&text))
    }

    fn walk(&self, client: &mut Client, cap: usize) -> Result<Vec<RelPath>, SftpError> {
        let mut files = Vec::new();
        // The root counts as visited, as in the local walk.
        let mut visited = 1;
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            let entries = match self.list(client, &dir) {
                Ok(entries) => entries,
                // A subdirectory that cannot be read is skipped, as locally.
                Err(err) if !dir.is_empty() && !err.is_fatal() => continue,
                Err(err) => return Err(err),
            };
            for entry in entries {
                if visited >= cap {
                    return Ok(files);
                }
                visited += 1;
                let path = join(&dir, &entry.name);
                if entry.attrs.is_dir() {
                    dirs.push(path);
                } else if !entry.attrs.is_file() {
                    // Symlinks and special files are not listed, as locally.
                } else if let Ok(rel) = RelPath::parse(&path) {
                    files.push(rel);
                }
            }
        }
        Ok(files)
    }
}

impl FileSystemBackend for RemoteBackend {
    fn list_dir(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        let dir = if dir.is_root() { "" } else { dir.as_str() };
        let entries = self
            .with_session(|client| self.list(client, dir))
            .map_err(to_io)?;
        Ok(entries
            .into_iter()
            .map(|Entry { name, attrs }| DirEntry {
                name,
                is_dir: attrs.is_dir(),
            })
            .collect())
    }

    fn list_dir_all(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        let dir = if dir.is_root() { "" } else { dir.as_str() };
        let entries = self
            .with_session(|client| self.list_with(client, dir, true))
            .map_err(to_io)?;
        Ok(entries
            .into_iter()
            .map(|Entry { name, attrs }| DirEntry {
                name,
                is_dir: attrs.is_dir(),
            })
            .collect())
    }

    fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>> {
        self.with_session(|client| self.walk(client, cap))
            .map_err(to_io)
    }

    fn read_file(&self, path: &RelPath, limit: u64) -> io::Result<Vec<u8>> {
        self.fetch(path, limit).map(|fetched| fetched.data)
    }

    fn write_file(&self, path: &RelPath, data: &[u8], overwrite: bool) -> io::Result<()> {
        let base = if overwrite { Base::Any } else { Base::New };
        match self.store(path, data, base) {
            Ok(_) => Ok(()),
            Err(StoreError::Conflict(_)) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                t!("{path} already exists on the host", path = path.as_str()),
            )),
            Err(StoreError::Failed(err)) => Err(err),
        }
    }

    fn create_dir(&self, path: &RelPath) -> io::Result<()> {
        let remote = self.remote_path(path.as_str());
        self.with_session(|client| {
            if client.lstat(&remote).is_ok() {
                return Ok(false);
            }
            client.mkdir(&remote, 0o755).map(|()| true)
        })
        .map_err(to_io)?
        .then_some(())
        .ok_or_else(|| exists(path))
    }

    fn rename(&self, from: &RelPath, to: &RelPath) -> io::Result<()> {
        let (source, target) = (
            self.remote_path(from.as_str()),
            self.remote_path(to.as_str()),
        );
        // `posix-rename` would replace what is there: check first.
        self.with_session(|client| {
            if client.lstat(&target).is_ok() {
                return Ok(false);
            }
            client.rename(&source, &target).map(|()| true)
        })
        .map_err(to_io)?
        .then_some(())
        .ok_or_else(|| exists(to))
    }
}

fn exists(path: &RelPath) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        t!("{path} already exists on the host", path = path.as_str()),
    )
}

impl RemoteFiles for RemoteBackend {
    fn fetch(&self, path: &RelPath, limit: u64) -> io::Result<Fetched> {
        let remote = self.remote_path(path.as_str());
        self.with_session(|client| {
            let attrs = client.stat(&remote)?;
            if !attrs.is_file() {
                return Err(SftpError::Status {
                    code: status::FAILURE,
                    message: t!("not a regular file: {path}", path = path.as_str()),
                });
            }
            let data = client.read_file(&remote, limit)?;
            Ok(Fetched {
                version: Version::of(&data, attrs.mtime),
                data,
            })
        })
        .map_err(to_io)
    }

    fn store(&self, path: &RelPath, data: &[u8], base: Base) -> Result<Version, StoreError> {
        let remote = self.remote_path(path.as_str());
        let outcome = self
            .with_session(|client| store_with(client, &remote, data, base))
            .map_err(|e| StoreError::Failed(to_io(e)))?;
        outcome.map_err(StoreError::Conflict)
    }
}

/// [`RemoteFiles::store`] on one session: `Ok(Err(why))` is a conflict.
fn store_with(
    client: &mut Client,
    remote: &str,
    data: &[u8],
    base: Base,
) -> Result<Result<Version, String>, SftpError> {
    if !client.rename_replaces() {
        return Err(SftpError::Status {
            code: status::OP_UNSUPPORTED,
            message: "the server cannot replace a file in one step (no posix-rename), so \
                      saving is refused rather than risk losing the file"
                .into(),
        });
    }
    let current = match client.lstat(remote) {
        Ok(attrs) => Some(attrs),
        Err(err) if err.is_not_found() => None,
        Err(err) => return Err(err),
    };
    if let Some(attrs) = &current {
        if attrs.is_symlink() {
            return Err(failure(&t!(
                "it is a symbolic link on the host; saving through links is not supported yet"
            )));
        }
        if !attrs.is_file() {
            return Err(failure(&t!("it is not a regular file on the host")));
        }
    }
    if let Some(why) = conflict(client, remote, current.as_ref(), base)? {
        // A save whose answer was lost (the connection dropped just after it) finds its own text
        // there when tried again: that is not a conflict.
        if !already_there(client, remote, current.as_ref(), data)? {
            return Ok(Err(why));
        }
    }
    let mode = current
        .as_ref()
        .and_then(|a| a.permissions)
        .map_or(0o644, |p| p & 0o7777);
    let temp = temp_name(remote);
    let written = client
        .write_file(&temp, data, mode, true)
        .and_then(|()| client.set_permissions(&temp, mode));
    if let Err(err) = written {
        let _ = client.remove(&temp);
        return Err(err);
    }
    // Look once more right before replacing, to keep the window for a change small.
    let again = match client.lstat(remote) {
        Ok(attrs) => Some(attrs),
        Err(err) if err.is_not_found() => None,
        Err(err) => {
            let _ = client.remove(&temp);
            return Err(err);
        }
    };
    let moved = |a: &Option<crate::sftp::Attrs>| a.as_ref().map(|a| (a.size, a.mtime));
    if moved(&again) != moved(&current) {
        let _ = client.remove(&temp);
        return Ok(Err(t!("it changed on the host while saving")));
    }
    if let Err(err) = client.rename(&temp, remote) {
        let _ = client.remove(&temp);
        return Err(err);
    }
    let mtime = client.stat(remote).ok().and_then(|a| a.mtime);
    Ok(Ok(Version::of(data, mtime)))
}

/// Why the host's file is not `base`, or `None` when it is.
fn conflict(
    client: &mut Client,
    remote: &str,
    current: Option<&crate::sftp::Attrs>,
    base: Base,
) -> Result<Option<String>, SftpError> {
    let expected = match (base, current) {
        (Base::Any, _) | (Base::New, None) => return Ok(None),
        (Base::New, Some(_)) => return Ok(Some(t!("a file of that name was made on the host"))),
        (Base::Version(_), None) => return Ok(Some(t!("it was deleted on the host"))),
        (Base::Version(v), Some(_)) => v,
    };
    let attrs = current.expect("matched Some above");
    if attrs.size != Some(expected.size)
        || (expected.mtime.is_some() && attrs.mtime != expected.mtime)
    {
        return Ok(Some(t!("it changed on the host since it was opened")));
    }
    // Same size and time: compare the contents too, since a change within the same second keeps
    // the time.
    let now = client.read_file(remote, expected.size)?;
    if fnv1a(&now) != expected.hash {
        return Ok(Some(t!("it changed on the host since it was opened")));
    }
    Ok(None)
}

/// Whether the host's file already holds exactly `data`.
fn already_there(
    client: &mut Client,
    remote: &str,
    current: Option<&crate::sftp::Attrs>,
    data: &[u8],
) -> Result<bool, SftpError> {
    match current {
        Some(attrs) if attrs.size == Some(data.len() as u64) => {
            Ok(client.read_file(remote, data.len() as u64)? == data)
        }
        _ => Ok(false),
    }
}

fn failure(message: &str) -> SftpError {
    SftpError::Status {
        code: status::FAILURE,
        message: message.into(),
    }
}

/// A name for the temporary copy next to `remote`, unique to this process and save.
fn temp_name(remote: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let (dir, name) = remote.rsplit_once('/').unwrap_or(("", remote));
    format!("{dir}/.{name}.robotou-{}-{n}.tmp", std::process::id())
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The rules of one `.gitignore` text, relative to its directory; `None` when it has none.
fn parse_rules(text: &str) -> Option<Arc<Gitignore>> {
    let mut builder = GitignoreBuilder::new("");
    for line in text.lines() {
        // A bad pattern is skipped, as git does.
        let _ = builder.add_line(None, line);
    }
    builder
        .build()
        .ok()
        .filter(|rules| !rules.is_empty())
        .map(Arc::new)
}

/// Whether the workspace path `rel` is ignored: the deepest `.gitignore` with an opinion wins,
/// and within one file the last matching line (so `!keep` re-includes).
fn ignored(rules: &Rules, rel: &str, is_dir: bool) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    for depth in (0..parts.len()).rev() {
        let dir = parts[..depth].join("/");
        let Some(Some(gitignore)) = rules.get(&dir) else {
            continue;
        };
        match gitignore.matched(parts[depth..].join("/"), is_dir) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => {}
        }
    }
    false
}

fn to_io(err: SftpError) -> io::Error {
    let kind = match &err {
        SftpError::Status { code, .. } if *code == status::NO_SUCH_FILE => io::ErrorKind::NotFound,
        SftpError::Status { code, .. } if *code == status::PERMISSION_DENIED => {
            io::ErrorKind::PermissionDenied
        }
        SftpError::Ssh(_) | SftpError::Io(_) => io::ErrorKind::ConnectionAborted,
        SftpError::TooLarge(_) => io::ErrorKind::FileTooLarge,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(files: &[(&str, &str)]) -> Rules {
        files
            .iter()
            .map(|(dir, text)| (dir.to_string(), parse_rules(text)))
            .collect()
    }

    #[test]
    fn nested_gitignore_rules_apply_deepest_first() {
        let r = rules(&[
            ("", "target/\n*.log\n"),
            ("web", "dist\n!keep.log\n"),
            ("empty", "# only a comment\n"),
        ]);
        assert!(ignored(&r, "target", true));
        assert!(
            !ignored(&r, "target", false),
            "target/ matches directories only"
        );
        assert!(
            ignored(&r, "a/b/target", true),
            "unanchored patterns match at any depth"
        );
        assert!(ignored(&r, "x.log", false));
        assert!(ignored(&r, "web/dist", true));
        assert!(!ignored(&r, "dist", true), "web's rules stay in web");
        assert!(
            !ignored(&r, "web/keep.log", false),
            "a deeper ! re-includes"
        );
        assert!(ignored(&r, "web/other.log", false));
        assert!(!ignored(&r, "src/main.rs", false));
        assert!(r["empty"].is_none(), "no rules, no matcher");
    }

    #[test]
    fn remote_paths_join_the_root() {
        let b = RemoteBackend::new("/srv/app/", || Err(SftpError::Io("unused".into()))).unwrap();
        assert_eq!(b.remote_path(""), "/srv/app/");
        assert_eq!(b.remote_path("src/a.rs"), "/srv/app/src/a.rs");
        let b = RemoteBackend::new("/", || Err(SftpError::Io("unused".into()))).unwrap();
        assert_eq!(b.remote_path("etc"), "/etc");
        assert!(RemoteBackend::new("relative", || Err(SftpError::Io("x".into()))).is_err());
    }

    #[test]
    fn a_session_that_cannot_open_is_an_error_not_a_loop() {
        let b = RemoteBackend::new("/p", || {
            Err(SftpError::Ssh(crate::SshError::AuthRequired(
                "denied".into(),
            )))
        })
        .unwrap();
        let err = b.list_dir(&RelPath::root()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(err.to_string().contains("denied"), "{err}");
    }
}
