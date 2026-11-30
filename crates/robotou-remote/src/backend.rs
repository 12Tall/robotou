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

/// A remote file as fetched: its contents and the version of it that was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub data: Vec<u8>,
    /// Size and modification time when it was read, to tell later whether it changed.
    pub size: Option<u64>,
    pub mtime: Option<u32>,
}

/// The files of a remote workspace: listings, plus fetching a file to edit a local copy.
pub trait RemoteFiles: FileSystemBackend {
    /// The contents of the regular file `path`; an error past `limit` bytes.
    fn fetch(&self, path: &RelPath, limit: u64) -> io::Result<Fetched>;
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
            return Err(format!("remote root must be an absolute path: {root:?}"));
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
            .filter(|e| !ignored(&rules, &join(dir, &e.name), e.attrs.is_dir()))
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

    fn list_files(&self, cap: usize) -> io::Result<Vec<RelPath>> {
        self.with_session(|client| self.walk(client, cap))
            .map_err(to_io)
    }
}

impl RemoteFiles for RemoteBackend {
    fn fetch(&self, path: &RelPath, limit: u64) -> io::Result<Fetched> {
        let remote = self.remote_path(path.as_str());
        self.with_session(|client| {
            let attrs = client.stat(&remote)?;
            if !attrs.is_file() {
                return Err(SftpError::Status {
                    code: status::FAILURE,
                    message: format!("not a regular file: {}", path.as_str()),
                });
            }
            let data = client.read_file(&remote, limit)?;
            Ok(Fetched {
                size: Some(data.len() as u64),
                mtime: attrs.mtime,
                data,
            })
        })
        .map_err(to_io)
    }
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
