use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
    Arc,
};

use anyhow::{bail, Result};

use crate::{Database, NeedsParameters, OpenMode, Param, QueryResult};

#[derive(Debug)]
pub enum Event {
    Opened(std::result::Result<(), String>),
    /// The tables and columns ([`crate::complete::SCHEMA_QUERY`]), read by the worker itself
    /// after opening and, before the statement's own [`Event::Finished`], after a statement
    /// that may have changed them. Not a request of the caller: the worker is not busy for it.
    Schema(std::result::Result<QueryResult, String>),
    Finished(std::result::Result<QueryResult, String>),
    /// The statement was not run: it has parameters, named here in order, and no values were
    /// given ([`Worker::execute_with`] runs it with them). The worker is free again.
    Parameters(Vec<String>),
}

struct Query {
    sql: String,
    cancelled: Arc<AtomicBool>,
    /// `Some(rows)`: run only if it cannot change anything, keeping that many rows.
    read_only_rows: Option<usize>,
    /// Read the schema again after the statement ([`Event::Schema`]).
    refresh_schema: bool,
    /// Values for the statement's parameters; `None` asks for them ([`Event::Parameters`]).
    params: Option<Vec<Param>>,
}

const NO_OFFSET: usize = usize::MAX;

/// An error as the caller sees it, and where in the statement SQLite found it. SQLite's own
/// message is kept: rusqlite's text adds the whole statement (`… in <sql> at offset N`) or the
/// result code (`…: Error code 1: SQL logic error`).
fn describe(error: &anyhow::Error) -> (String, Option<usize>) {
    match error.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqlInputError { msg, offset, .. }) => {
            (msg.clone(), usize::try_from(*offset).ok())
        }
        Some(rusqlite::Error::SqliteFailure(_, Some(msg))) => (msg.clone(), None),
        _ => (format!("{error:#}"), None),
    }
}

/// The schema, read on `db` with the request's cancellation token.
fn read_schema(db: &Database, cancelled: Arc<AtomicBool>) -> Event {
    Event::Schema(
        db.execute_read_only(crate::complete::SCHEMA_QUERY, crate::MAX_ROWS, cancelled)
            .map_err(|e| format!("{e:#}")),
    )
}

/// Opening and all SQL work happen off the UI thread. Only one request can be active.
/// Dropping the worker requests cancellation and disconnects the queue without joining/blocking.
pub struct Worker {
    requests: SyncSender<Query>,
    events: Receiver<Event>,
    active: Option<Arc<AtomicBool>>,
    ready: bool,
    /// Whether a transaction is open, set by the worker thread before each answer.
    in_transaction: Arc<AtomicBool>,
    /// Byte offset in the statement where SQLite found the last failing statement's error
    /// ([`NO_OFFSET`] for none), set before each answer.
    error_offset: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    pub fn open(path: PathBuf, mode: OpenMode) -> Result<Self> {
        Self::start(path, mode, false)
    }

    /// Explicitly creates a new file on the worker, then opens it read-only.
    pub fn create(path: PathBuf) -> Result<Self> {
        Self::start(path, OpenMode::ReadOnly, true)
    }

    fn start(path: PathBuf, mode: OpenMode, create: bool) -> Result<Self> {
        let (requests, incoming) = mpsc::sync_channel::<Query>(1);
        let (outgoing, events) = mpsc::channel();
        let in_transaction = Arc::new(AtomicBool::new(false));
        let transaction = in_transaction.clone();
        let error_offset = Arc::new(AtomicUsize::new(NO_OFFSET));
        let offset = error_offset.clone();
        let thread = std::thread::Builder::new()
            .name("robotou-sql".into())
            .spawn(move || {
                let opened = if create {
                    Database::create(&path).and_then(|()| Database::open(&path, mode))
                } else {
                    Database::open(&path, mode)
                };
                let db = match opened {
                    Ok(db) => db,
                    Err(err) => {
                        let _ = outgoing.send(Event::Opened(Err(format!("{err:#}"))));
                        return;
                    }
                };
                if outgoing.send(Event::Opened(Ok(()))).is_err()
                    || outgoing
                        .send(read_schema(&db, Arc::new(AtomicBool::new(false))))
                        .is_err()
                {
                    return;
                }
                while let Ok(query) = incoming.recv() {
                    let result = match query.read_only_rows {
                        Some(rows) => {
                            db.execute_read_only(&query.sql, rows, query.cancelled.clone())
                        }
                        None => db.execute_with(
                            &query.sql,
                            query.params.as_deref(),
                            query.cancelled.clone(),
                        ),
                    };
                    if let Some(NeedsParameters(names)) = result
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<NeedsParameters>())
                    {
                        if outgoing.send(Event::Parameters(names.clone())).is_err() {
                            break;
                        }
                        continue;
                    }
                    let result = result.map_err(|e| {
                        let (message, at) = describe(&e);
                        offset.store(at.unwrap_or(NO_OFFSET), Ordering::Release);
                        message
                    });
                    if result.is_ok() {
                        offset.store(NO_OFFSET, Ordering::Release);
                    }
                    if query.refresh_schema
                        && result.is_ok()
                        && outgoing.send(read_schema(&db, query.cancelled)).is_err()
                    {
                        break;
                    }
                    // Stored before the answer is sent, so whoever receives it reads the state
                    // after this statement.
                    transaction.store(db.in_transaction(), Ordering::Release);
                    if outgoing.send(Event::Finished(result)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            events,
            active: None,
            ready: false,
            in_transaction,
            error_offset,
            thread: Some(thread),
        })
    }

    /// Runs `sql`; a statement that may change the schema (CREATE, ALTER, DROP, ROLLBACK) also
    /// reads it again ([`Event::Schema`]).
    pub fn execute(&mut self, sql: String) -> Result<()> {
        let refresh = crate::complete::changes_schema(&sql);
        self.send(sql, None, refresh, None)
    }

    /// Like [`Worker::execute`], with values for the statement's parameters, in order.
    pub fn execute_with(&mut self, sql: String, params: Vec<Param>) -> Result<()> {
        let refresh = crate::complete::changes_schema(&sql);
        self.send(sql, None, refresh, Some(params))
    }

    /// Like [`Worker::execute`], and reads the schema again whatever the statement is (another
    /// connection may have changed it).
    pub fn execute_and_read_schema(&mut self, sql: String) -> Result<()> {
        self.send(sql, None, true, None)
    }

    /// Like [`Worker::execute`], through [`crate::Database::execute_read_only`].
    pub fn execute_read_only(&mut self, sql: String, max_rows: usize) -> Result<()> {
        self.send(sql, Some(max_rows), false, None)
    }

    fn send(
        &mut self,
        sql: String,
        read_only_rows: Option<usize>,
        refresh_schema: bool,
        params: Option<Vec<Param>>,
    ) -> Result<()> {
        if !self.ready {
            bail!("database is not ready");
        }
        if self.active.is_some() {
            bail!("a query is already running");
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.requests.try_send(Query {
            sql,
            cancelled: cancelled.clone(),
            read_only_rows,
            refresh_schema,
            params,
        })?;
        self.active = Some(cancelled);
        Ok(())
    }

    pub fn cancel(&self) {
        if let Some(token) = &self.active {
            token.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a transaction was open after the last statement that finished (as of the last
    /// [`Event::Finished`] polled). Dropping the worker rolls an open one back.
    pub fn in_transaction(&self) -> bool {
        self.in_transaction.load(Ordering::Acquire)
    }

    /// Where SQLite found the error of the last statement that finished (as of the last
    /// [`Event::Finished`] polled): a byte offset into that statement's text. `None` when it
    /// succeeded or SQLite named no place (a constraint failing while it ran, say).
    pub fn error_offset(&self) -> Option<usize> {
        Some(self.error_offset.load(Ordering::Acquire)).filter(|&at| at != NO_OFFSET)
    }

    pub fn is_busy(&self) -> bool {
        self.active.is_some()
    }

    /// Requests cancellation and disconnects the queue without blocking. The caller may poll
    /// the returned handle's `is_finished()`; do not join it on the UI thread.
    pub fn close(mut self) -> std::thread::JoinHandle<()> {
        self.cancel();
        self.thread.take().expect("worker owns its thread")
    }

    pub fn poll(&mut self) -> Option<Event> {
        match self.events.try_recv() {
            Ok(event) => {
                match &event {
                    Event::Opened(result) => self.ready = result.is_ok(),
                    Event::Schema(_) => {}
                    Event::Finished(_) | Event::Parameters(_) => self.active = None,
                }
                Some(event)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                // The connection is gone, and any transaction with it.
                self.ready = false;
                self.in_transaction.store(false, Ordering::Release);
                self.active
                    .take()
                    .map(|_| Event::Finished(Err("SQL worker disconnected".into())))
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
    }
}
