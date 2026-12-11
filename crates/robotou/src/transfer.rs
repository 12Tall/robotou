//! Backend-neutral recursive transfer engine.
//!
//! Remote support implements [`runner::TransferEndpoint`]; the engine never receives a raw SSH
//! client or an unrestricted host filesystem handle.

#![allow(dead_code)]

pub(crate) mod app;
pub(crate) mod conflict;
pub(crate) mod destination;
pub(crate) mod inventory;
pub(crate) mod local;
pub(crate) mod progress;
pub(crate) mod runner;

use robotou_core::scoped_fs::ScopedPath;
use robotou_core::TransferTargetVersion;

/// Metadata frozen while scanning and checked again immediately before a source is read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EntrySnapshot {
    pub kind: EntryType,
    pub len: u64,
    pub version: Option<TransferTargetVersion>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntryType {
    Directory,
    RegularFile,
    Link,
    Junction,
    Special,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InventoryEntry {
    pub root: usize,
    pub source: ScopedPath,
    pub relative: ScopedPath,
    pub snapshot: EntrySnapshot,
    pub disposition: EntryDisposition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntryDisposition {
    Copy,
    GitExcluded,
    LinkSkipped,
    SpecialSkipped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RootSpec {
    pub path: ScopedPath,
    pub basename: String,
}

#[derive(Debug)]
pub(crate) enum TransferError {
    UnsafePath(String),
    SourceChanged(String),
    FileTooLarge {
        limit: u64,
    },
    DestinationChanged,
    ProtectedDestination,
    TypeMismatch,
    ConnectionLost,
    UnknownWriteResult,
    NotFound,
    Io(String),
    BeforeWrites {
        message: String,
        known_files: u64,
        unknown_remainder: u64,
        skipped_git: u64,
        skipped_links: u64,
        skipped_special: u64,
        scan_errors: Vec<String>,
    },
}

impl std::fmt::Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsafePath(path) => {
                f.write_str(&robotou_core::t!("unsafe path: {path}", path = path))
            }
            Self::SourceChanged(path) => f.write_str(&robotou_core::t!(
                "source changed while copying: {path}",
                path = path
            )),
            Self::FileTooLarge { limit } => f.write_str(&robotou_core::t!(
                "file exceeded the {limit}-byte limit",
                limit = limit
            )),
            Self::DestinationChanged => {
                f.write_str(&robotou_core::t!("destination changed after approval"))
            }
            Self::ProtectedDestination => f.write_str(&robotou_core::t!(
                "the file has unsaved changes in the editor"
            )),
            Self::TypeMismatch => {
                f.write_str(&robotou_core::t!("destination has an incompatible type"))
            }
            Self::ConnectionLost => f.write_str(&robotou_core::t!("connection was lost")),
            Self::UnknownWriteResult => f.write_str(&robotou_core::t!("write result is unknown")),
            Self::NotFound => f.write_str(&robotou_core::t!("filesystem entry was not found")),
            Self::Io(error) => f.write_str(&robotou_core::t!(
                "filesystem operation failed: {error}",
                error = error
            )),
            Self::BeforeWrites { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for TransferError {}

impl From<std::io::Error> for TransferError {
    fn from(value: std::io::Error) -> Self {
        if value.kind() == std::io::ErrorKind::NotFound {
            Self::NotFound
        } else {
            Self::Io(value.to_string())
        }
    }
}
