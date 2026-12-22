//! Remote workspaces over SSH (M7, ADR 0001). robotou runs the system `ssh` and never
//! re-implements SSH, so the user's config, `known_hosts`, agent and jump hosts apply unchanged.
//! Work that waits on the network runs on worker threads and reports through [`Connection::poll`].

mod address;
pub mod askpass;
pub mod backend;
pub mod connection;
pub mod deploy;
pub mod forward;
pub mod git;
pub mod hosts;
pub mod login;
pub mod lsp_install;
pub mod probe;
pub mod quote;
#[cfg(target_os = "linux")]
pub mod route;
pub mod scoped_files;
pub mod server_files;
pub mod server_process;
pub mod sftp;
pub mod ssh;
pub mod usb;
pub mod windows;

pub use askpass::{Askpass, CodeAsked, NewKey, Wanted};
pub use backend::{Base, Fetched, RemoteFiles, StoreError, Version};
pub use connection::{Connection, ConnectionState};
pub use hosts::HostProfile;
pub use probe::Capabilities;
pub use scoped_files::{
    ScopedCapabilities, ScopedEntryKind, ScopedError, ScopedIssueKind, ScopedListItem,
    ScopedListing, ScopedMetadata, ScopedMkdir,
};
pub use server_files::{HostLink, ServerFiles};
pub use sftp::{Sftp, SftpClient, SftpError};
pub use ssh::{OpenSsh, RunOutput, SshError, SshOptions, Transport};
