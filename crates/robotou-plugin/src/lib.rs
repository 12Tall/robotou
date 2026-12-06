//! Plugins (M9): programs robotou starts and talks to with JSON-RPC 2.0 on their standard input
//! and output, one JSON object per line (as MCP servers do over stdio).
//!
//! A plugin is a folder under `<config>/plugins/` with a `plugin.toml` ([`Manifest`]). It runs
//! only once enabled, which grants it the permissions it asks for ([`Grants`]); asking for
//! others later disables it until it is enabled again. Permissions gate what robotou does for a
//! plugin; the program itself runs as the user and is not sandboxed.

pub mod grants;
pub mod host;
pub mod http;
pub mod manifest;

pub use grants::{Grants, Standing};
pub use host::{Backoff, Incoming, Plugin};
pub use manifest::{discover, CommandDecl, Found, Manifest, Permission, ToolDecl};
