use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
    Arc,
};

use anyhow::{bail, Result};

use crate::{Database, OpenMode, QueryResult};

#[derive(Debug)]
pub enum Event {
    Opened(std::result::Result<(), String>),
    /// The tables and columns ([`crate::complete::SCHEMA_QUERY`]), read by the worker itself
    /// after opening and, before the statement's own [`Event::Finished`], after a statement
    /// that may have changed them. Not a request of the caller: the worker is not busy for it.
    Schema(std::result::Result<QueryResult, String>),
    Finished(std::result::Result<QueryResult, String>),
}

struct Query {
    sql: String,
    cancelled: Arc<AtomicBool>,
    /// `Some(rows)`: run only if it cannot change anything, keeping that many rows.
    read_only_rows: Option<usize>,
    /// Read the schema again after the statement ([`Event::Schema`]).
    refresh_schema: bool,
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
                        None => db.execute(&query.sql, query.cancelled.clone()),
                    }
                    .map_err(|e| format!("{e:#}"));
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
            thread: Some(thread),
        })
    }

    /// Runs `sql`; a statement that may change the schema (CREATE, ALTER, DROP, ROLLBACK) also
    /// reads it again ([`Event::Schema`]).
    pub fn execute(&mut self, sql: String) -> Result<()> {
        let refresh = crate::complete::changes_schema(&sql);
        self.send(sql, None, refresh)
    }

    /// Like [`Worker::execute`], and reads the schema again whatever the statement is (another
    /// connection may have changed it).
    pub fn execute_and_read_schema(&mut self, sql: String) -> Result<()> {
        self.send(sql, None, true)
    }

    /// Like [`Worker::execute`], through [`crate::Database::execute_read_only`].
    pub fn execute_read_only(&mut self, sql: String, max_rows: usize) -> Result<()> {
        self.send(sql, Some(max_rows), false)
    }

    fn send(
        &mut self,
        sql: String,
        read_only_rows: Option<usize>,
        refresh_schema: bool,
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
                    Event::Finished(_) => self.active = None,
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
