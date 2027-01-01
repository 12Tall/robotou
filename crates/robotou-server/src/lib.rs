//! robotou server: a per-user daemon that keeps terminal sessions running while robotou is
//! closed or its connection to a host is down, on Linux and Windows. robotou shows a
//! session by running `robotou server attach <name>` where it ran `tmux attach` before. Protocol
//! version 2 carries many channels on one connection, also over SSH (`robotou server stdio`).
//! See `docs/milestones/m7.6-server.md` and `docs/milestones/m8-host-server.md`.

pub mod agent_screen;
pub mod attach;
pub mod cli;
pub mod client;
pub mod collab;
#[cfg(test)]
mod collab_tests;
pub mod daemon;
pub mod files;
pub mod host;
pub mod jobs;
pub(crate) mod kept_process;
mod labels;
pub mod legacy;
pub mod local;
pub mod metrics;
pub mod pixels;
pub mod place;
pub mod process;
pub mod proto;
pub mod resource_guard;
mod resource_guard_host;
pub mod scoped_files;
pub mod shell_launch;
pub mod stdio;
pub mod terminal_completion;
pub mod window;
pub mod workspace_layout;

pub use client::{
    AttachOptions, Attached, Channel, ChannelEvent, Client, Incoming, KeptProcess, Process, Ran,
    RequestTicket,
};
pub use daemon::{default_shell, take_queries};
pub use place::Place;
pub use proto::{
    DiskSpace, HostInfo, HostMetrics, ScopedFileKind, ScopedIssueCode, ScopedListItem,
    ScopedListReply, ScopedMetadata, ScopedMkdirReply, SessionInfo, CAN_METRICS,
    CAN_RESOURCE_GUARD, CAN_SCOPED_FILES,
};
pub use resource_guard::{GuardPolicy, ResourceGuardStatus};

#[cfg(test)]
mod tests;
