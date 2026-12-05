//! robotou server: a per-user daemon that keeps terminal sessions running while robotou is
//! closed or its connection to a host is down, on Linux, macOS and Windows. robotou shows a
//! session by running `robotou server attach <name>` where it ran `tmux attach` before. See
//! `docs/milestones/m7.6-server.md`.

pub mod attach;
pub mod cli;
pub mod client;
pub mod daemon;
pub mod place;
pub mod proto;

pub use client::{Attached, Client, Incoming};
pub use daemon::{default_shell, take_queries};
pub use place::Place;
pub use proto::SessionInfo;

#[cfg(test)]
mod tests;
