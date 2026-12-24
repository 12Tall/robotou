//! What a remote workspace's files offer ([`RemoteFiles`]) and the versions a save checks
//! against. [`crate::ServerFiles`] provides them through the host's robotou server.

use std::io;

use robotou_core::scoped_fs::ScopedPath;
use robotou_core::workspace_fs::{DirEntry, FileSystemBackend, RelPath};

use crate::scoped_files::{
    ScopedCapabilities, ScopedError, ScopedListing, ScopedMetadata, ScopedMkdir,
};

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

    /// This host version in the transfer engine's display/conflict shape.
    pub fn transfer_target(self) -> robotou_core::TransferTargetVersion {
        robotou_core::TransferTargetVersion {
            size: self.size,
            modified_ns: self
                .mtime
                .map(|seconds| i128::from(seconds) * 1_000_000_000),
            content_hash: Some(self.hash),
        }
    }

    /// Recovers a host checked-write version from the transfer engine's conflict shape.
    /// Versions made by another backend, or with finer timestamps, are not silently weakened.
    pub fn from_transfer_target(target: robotou_core::TransferTargetVersion) -> Option<Self> {
        let hash = target.content_hash?;
        let mtime = match target.modified_ns {
            Some(nanos) => {
                let seconds = nanos.checked_div(1_000_000_000)?;
                if seconds * 1_000_000_000 != nanos {
                    return None;
                }
                Some(u32::try_from(seconds).ok()?)
            }
            None => None,
        };
        Some(Self {
            size: target.size,
            mtime,
            hash,
        })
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

fn scoped_host_too_old() -> ScopedError {
    ScopedError::HostTooOld(
        "host robotou is too old for scoped file previews or folder transfers; on a host, remote server install upgrades it"
            .into(),
    )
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

    /// Whether this backend has confined no-follow operations, and which host path rules apply.
    fn scoped_capabilities(&self) -> Result<ScopedCapabilities, ScopedError> {
        Err(scoped_host_too_old())
    }

    /// Unfiltered, no-follow entries below the workspace root. This is intentionally not the
    /// ordinary tree listing, which remains filtered and read-only.
    fn scoped_list(&self, _dir: &ScopedPath, _cap: usize) -> Result<ScopedListing, ScopedError> {
        Err(scoped_host_too_old())
    }

    /// No-follow metadata below the workspace root.
    fn scoped_stat(&self, _path: &ScopedPath) -> Result<Option<ScopedMetadata>, ScopedError> {
        Err(scoped_host_too_old())
    }

    /// A stable bounded confined read, with the version of exactly the returned bytes.
    fn scoped_fetch(&self, _path: &ScopedPath, _limit: u64) -> Result<Fetched, ScopedError> {
        Err(scoped_host_too_old())
    }

    /// Only absent capability allows a bounded whole-file fallback.
    fn scoped_block(
        &self,
        _path: &ScopedPath,
        _offset: u64,
    ) -> Result<Option<(Vec<u8>, robotou_server::proto::BlockStamp)>, ScopedError> {
        Ok(None)
    }

    /// None requests the legacy bounded file path. Never fall back on access errors.
    fn scoped_image(
        &self,
        _path: &ScopedPath,
        _view: robotou_server::pixels::View,
        _previous: Option<&robotou_server::pixels::Previous>,
        _cancel: &dyn Fn() -> bool,
    ) -> Result<Option<(robotou_server::pixels::Frame, Version)>, ScopedError> {
        Ok(None)
    }

    /// Makes one confined directory, distinguishing an existing directory from a new one.
    fn scoped_create_dir(&self, _path: &ScopedPath) -> Result<ScopedMkdir, ScopedError> {
        Err(scoped_host_too_old())
    }

    /// Performs one checked confined write. It must not be replayed after a lost answer.
    fn scoped_store(
        &self,
        _path: &ScopedPath,
        _data: &[u8],
        _base: Base,
    ) -> Result<Version, ScopedError> {
        Err(scoped_host_too_old())
    }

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
