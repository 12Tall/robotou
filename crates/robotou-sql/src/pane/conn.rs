//! One database connection of the pane: its worker thread, what the worker last told us, the
//! schema, the open transaction and the history. The pane owns a list of these.

use std::collections::HashMap;
use std::time::Instant;

use crate::connections::{DatabaseEntry, Location};
use crate::db::{Db, Dialect, OpenOptions, SqliteDb, TxState};
use crate::schema::Schema;
use crate::worker::{DbWorker, QueryHandle};

/// Where a connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// No worker yet; the first use starts one.
    Idle,
    /// The worker is opening the database.
    Opening,
    /// Open and answering.
    Ready { dialect: Dialect, read_only: bool },
    /// Opening failed; the message says why. The next use tries again.
    Failed(String),
}

/// What a job sent to the worker was for, so its answer can be routed.
#[derive(Debug)]
pub enum Pending {
    /// The schema read.
    Schema,
    /// One statement that opens a result (or runs as a write).
    Run {
        console: u64,
        sql: String,
        started: Instant,
    },
    /// A batch of statements.
    Batch { console: u64, started: Instant },
    /// The next page of a result of a console.
    Fetch { console: u64, result: u64 },
    /// Closing a query; nothing to show.
    Close,
    /// Commit (true) or rollback (false) of the open transaction.
    Tx { commit: bool },
    /// A save of grid edits: the batch that writes them, for `table`, shown in `tab` of `console`.
    Save {
        console: u64,
        tab: u64,
        table: String,
        started: Instant,
    },
    /// An answer nobody shows (a BEGIN, the rollback after a failed save).
    Silent,
    /// A `sql_query` call of the agent, with its state in the pane.
    Agent { query: u64 },
}

/// One connection.
pub struct Conn {
    /// The entry from `connections.toml` (or the one `/connect` made).
    pub entry: DatabaseEntry,
    /// Where it points; `None` when the URL does not parse.
    pub location: Option<Location>,
    /// The worker thread, once started.
    pub worker: Option<DbWorker>,
    /// Its state.
    pub state: State,
    /// The schema, once read.
    pub schema: Option<Schema>,
    /// A schema read is on its way.
    pub schema_busy: bool,
    /// The query the worker holds open for this connection, if any.
    pub open_query: Option<QueryHandle>,
    /// Transaction state from the last answer.
    pub tx: TxState,
    /// Statements executed here, oldest first.
    pub history: Vec<String>,
    /// Jobs waiting for an answer, by job id.
    pub pending: HashMap<u64, Pending>,
    /// Written to `connections.toml` (false for a connection opened with `/connect` only).
    pub saved: bool,
}

impl Conn {
    /// A connection that has not been used yet.
    pub fn new(entry: DatabaseEntry, history: Vec<String>, saved: bool) -> Conn {
        let location = crate::connections::parse_url(&entry.url).ok();
        Conn {
            entry,
            location,
            worker: None,
            state: State::Idle,
            schema: None,
            schema_busy: false,
            open_query: None,
            tx: TxState::default(),
            history,
            pending: HashMap::new(),
            saved,
        }
    }

    /// Writes are refused: by the entry, or by the engine once open.
    pub fn read_only(&self) -> bool {
        self.entry.read_only
            || matches!(
                self.state,
                State::Ready {
                    read_only: true,
                    ..
                }
            )
    }

    /// The engine, once open.
    pub fn dialect(&self) -> Dialect {
        match self.state {
            State::Ready { dialect, .. } => dialect,
            _ => Dialect::Sqlite,
        }
    }

    /// Starts the worker if it is not running. Returns false when the URL is invalid.
    pub fn ensure_worker(&mut self) -> bool {
        if self.worker.is_some() {
            return true;
        }
        let Some(location) = self.location.clone() else {
            return false;
        };
        let read_only = self.entry.read_only;
        let open = Box::new(move || {
            let db: Box<dyn Db> = match location {
                Location::File(path) => Box::new(SqliteDb::open(
                    &path,
                    OpenOptions {
                        read_only,
                        create_if_missing: false,
                    },
                )?),
                Location::Memory => Box::new(SqliteDb::open(
                    ":memory:",
                    OpenOptions {
                        read_only,
                        create_if_missing: true,
                    },
                )?),
            };
            Ok(db)
        });
        self.worker = Some(DbWorker::spawn(open));
        self.state = State::Opening;
        true
    }
}
