//! Debugging for robotou over the Debug Adapter Protocol (DAP).
//!
//! [`DapClient`] runs a debug adapter (such as `gdb -i dap`) and exchanges framed JSON messages
//! with it over stdio, on its own threads; the app polls it from its tick. [`Session`] drives one
//! debug run on top of it: start, breakpoints, stops, the stack, variables and stepping. For a
//! remote workspace the adapter runs on the host behind `ssh`, and a [`robotou_lsp::UriMap`]
//! rewrites source paths between the local cache and the host, both ways.

pub mod client;
pub mod session;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

pub use client::{DapClient, Incoming};
pub use session::{Breakpoint, Frame, Scope, Session, SessionState, VarRow};
