//! Language-server support for robotou: JSON-RPC framing, one client per server process, the
//! manager that owns the servers and the open documents, position conversion between the editor's
//! char columns and the protocol's UTF-16 or UTF-8 offsets, and project-root detection.
//!
//! The editor never sees this crate: it sends `robotou_core::LspCall` and `DocSync` values and gets
//! `LspReply` values back through the app.

pub mod client;
pub mod config;
pub mod convert;
pub mod framing;
pub mod install;
pub mod manager;
pub mod process;
pub mod remote;
pub mod translate;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(any(test, feature = "testing"))]
mod testpipe;
#[cfg(test)]
mod tests;

pub use client::{Client, ClientId, Incoming, PendingKind, RpcError};
pub use config::{
    find_root, language_for_document, language_for_path, language_id, language_id_for_path,
    root_markers, InstallPolicy, LspConfig, ServerConfig,
};
pub use convert::Encoding;
pub use manager::{
    CatalogState, InstallAnswer, LspManager, RemoteInstaller, ServerState, ServerStatus, Spawner,
    STOP_GRACE,
};
pub use remote::UriMap;
