//! SQL engine for robotou: a backend-neutral [`db::Db`] trait with a SQLite implementation, a
//! background worker that pages results and keeps transactions, a statement splitter and
//! classifier, schema introspection, grid edits as SQL, exports, the demo database and the
//! connections file. No UI code lives here.

pub mod connections;
pub mod db;
pub mod demo;
pub mod edits;
pub mod export;
pub mod pane;
pub mod schema;
pub mod sqlsplit;
pub mod value;
pub mod worker;

#[cfg(test)]
mod testutil;
