//! What a remote workspace's files offer ([`RemoteFiles`]) and the versions a save checks
//! against. [`crate::ServerFiles`] provides them through the host's robotou server.

use std::io;

use robotou_core::workspace_fs::{DirEntry, FileSystemBackend, RelPath};

/// Which version of a remote file a local copy was made from: enough to tell, before saving
/// over it, whether the host's file changed since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Version {
    pub size: u64,
    /// Seconds since the epoch; `None` when the host reports none.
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
    /// Lists a folder without waiting for a server connection; used while the UI opens a
    /// workspace. Backends without a shared connection list normally.
    fn list_dir_now(&self, dir: &RelPath) -> io::Result<Vec<DirEntry>> {
        self.list_dir(dir)
    }

    /// The contents of the regular file `path`; an error past `limit` bytes.
    fn fetch(&self, path: &RelPath, limit: u64) -> io::Result<Fetched>;

    /// Replaces `path` on the host with `data`, if the host's file is still `base`. The data is
    /// written to a temporary file in the same directory, which is then renamed over the file in
    /// one step, so the host's file is never left half written. Returns the new version.
    fn store(&self, path: &RelPath, data: &[u8], base: Base) -> Result<Version, StoreError>;

    /// Whether the agent or a plugin may use `path`: it stays in the workspace where the host's
    /// links lead and, with `writing`, outside `.git`. `PermissionDenied` when not.
    fn check_inside(&self, path: &RelPath, writing: bool) -> io::Result<()>;

    /// The agent's `search_text` in `dir`, run on the host by its robotou server; `None` when
    /// these files have no server behind them (tests' fakes).
    fn search(&self, _dir: &RelPath, _pattern: &str, _max: usize) -> Option<io::Result<String>> {
        None
    }

    /// The connection to the host's robotou server behind these files, for running programs
    /// there too (git, the agent's commands, language servers); `None` for tests' fakes.
    fn host_link(&self) -> Option<std::sync::Arc<crate::HostLink>> {
        None
    }
}
