//! Bounded SQLite execution on a dedicated worker, used by the app's SQL workspace.
//! UI and session persistence stay in the app; this crate has no terminal dependencies.

pub mod complete;
pub mod connections;
mod database;
pub mod dataview;
pub mod demo;
pub mod edits;
pub mod errors;
pub mod export;
pub mod history;
pub mod split;
pub mod structure;
mod worker;

pub use database::{
    Cell, Database, NeedsParameters, OpenMode, Param, QueryResult, MAX_CELL_BYTES,
    MAX_RESULT_BYTES, MAX_ROWS, REFUSED_WRITE,
};
pub use worker::{Event, Worker};

#[cfg(test)]
mod tests;
