//! Typed adapter contracts for confined host files used by previews and recursive transfers.
//!
//! These operations are deliberately separate from [`crate::RemoteFiles`]' ordinary workspace
//! listing surface. In particular, adding scoped reads here does not grant `read_file` authority
//! to a listing-only wrapper in the application.

use std::io;

use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};

/// Capabilities of one confined remote endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopedCapabilities {
    /// Name and collision rules are those of the host, not of the machine running robotou.
    pub platform: EndpointPlatform,
    /// The host advertises the confined list/stat/read/mkdir/checked-write protocol.
    pub available: bool,
}

/// Kind of a no-follow host entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedEntryKind {
    File,
    Directory,
    Link,
    Other,
}

/// Metadata returned by a confined stat or listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedMetadata {
    pub kind: ScopedEntryKind,
    pub size: u64,
    /// Seconds since the Unix epoch when the host can report it.
    pub mtime: Option<u32>,
    /// Leaf spelling stored by the host filesystem for stat results.
    pub actual_name: Option<String>,
}

/// Stable category for an entry that could not be inventoried or is intentionally excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedIssueKind {
    InvalidName,
    PermissionDenied,
    Io,
    Excluded,
    LimitExceeded,
}

/// One item in an unfiltered, no-follow host directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedListItem {
    Entry {
        name: String,
        metadata: ScopedMetadata,
    },
    Issue {
        name: Option<String>,
        kind: ScopedIssueKind,
        message: String,
    },
}

/// A bounded listing. A partial listing must not be used as a complete transfer inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedListing {
    pub items: Vec<ScopedListItem>,
    pub complete: bool,
}

/// Result of making one directory under a confined root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopedMkdir {
    pub created: bool,
}

/// Typed failures from confined host operations.
#[derive(Debug)]
pub enum ScopedError {
    /// The checked destination no longer has the observed version.
    Conflict(String),
    NotFound(String),
    PermissionDenied(String),
    /// A read-only operation lost its host connection.
    ConnectionLost(String),
    /// A checked file write may have committed before its acknowledgement was lost.
    UnknownCommit(String),
    /// The connected host does not advertise the confined operations.
    HostTooOld(String),
    Io(io::Error),
}

impl ScopedError {
    pub(crate) fn from_io(error: io::Error, write_may_have_committed: bool) -> Self {
        let message = error.to_string();
        match error.kind() {
            io::ErrorKind::Unsupported => Self::HostTooOld(format!(
                "host robotou is too old for scoped file previews or folder transfers; \
                 on a host, remote server install upgrades it: {message}"
            )),
            io::ErrorKind::NotFound => Self::NotFound(message),
            io::ErrorKind::PermissionDenied => Self::PermissionDenied(message),
            io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected => {
                if write_may_have_committed {
                    Self::UnknownCommit(message)
                } else {
                    Self::ConnectionLost(message)
                }
            }
            _ => Self::Io(error),
        }
    }
}

impl std::fmt::Display for ScopedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(message)
            | Self::NotFound(message)
            | Self::PermissionDenied(message)
            | Self::ConnectionLost(message)
            | Self::UnknownCommit(message)
            | Self::HostTooOld(message) => f.write_str(message),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ScopedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

pub(crate) fn wire_path(path: &ScopedPath) -> String {
    path.components().collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_versions_map_to_transfer_conflict_versions() {
        let version = crate::Version {
            size: 7,
            mtime: Some(3),
            hash: 11,
        };
        let target = version.transfer_target();
        assert_eq!(
            target,
            robotou_core::TransferTargetVersion {
                size: 7,
                modified_ns: Some(3_000_000_000),
                content_hash: Some(11),
            }
        );
        assert_eq!(crate::Version::from_transfer_target(target), Some(version));
        assert_eq!(
            crate::Version::from_transfer_target(robotou_core::TransferTargetVersion {
                modified_ns: Some(3_000_000_001),
                ..target
            }),
            None
        );
    }

    #[test]
    fn scoped_errors_keep_actionable_categories() {
        assert!(matches!(
            ScopedError::from_io(io::Error::from(io::ErrorKind::NotFound), false),
            ScopedError::NotFound(_)
        ));
        assert!(matches!(
            ScopedError::from_io(io::Error::from(io::ErrorKind::PermissionDenied), false),
            ScopedError::PermissionDenied(_)
        ));
        assert!(matches!(
            ScopedError::from_io(io::Error::from(io::ErrorKind::ConnectionAborted), false),
            ScopedError::ConnectionLost(_)
        ));
        assert!(matches!(
            ScopedError::from_io(io::Error::from(io::ErrorKind::ConnectionAborted), true),
            ScopedError::UnknownCommit(_)
        ));
        assert!(matches!(
            ScopedError::from_io(io::Error::from(io::ErrorKind::InvalidData), false),
            ScopedError::Io(error) if error.kind() == io::ErrorKind::InvalidData
        ));
    }

    #[test]
    fn scoped_paths_are_wire_relative_on_unix_and_windows() {
        let unix = ScopedPath::from_names(
            ["docs", "a\\b.md"],
            EndpointPlatform::Unix,
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .unwrap();
        let windows = ScopedPath::from_names(
            ["Docs", "a.md"],
            EndpointPlatform::Windows,
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .unwrap();

        assert_eq!(wire_path(&unix), "docs/a\\b.md");
        assert_eq!(wire_path(&windows), "Docs/a.md");
        assert_eq!(wire_path(&ScopedPath::root()), "");
    }
}
