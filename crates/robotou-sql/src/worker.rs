//! The background thread that owns one database connection. The pane sends [`DbJob`]s and
//! polls [`DbEvent`]s, so the UI thread never waits for SQLite. Jobs are answered in order.
//!
//! An open query is a [`Cursor`] that lives on this thread's stack (see `db.rs` for why). While
//! it is open, the thread answers only `FetchMore` and `Close` for it; any other job gets an
//! error ("a query is still open") until the query is closed or fully read. `Interrupt` does not
//! go through the queue: [`DbWorker::interrupt`] calls the engine's interrupt handle directly,
//! so a long query can be stopped while the thread is busy with it.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::{anyhow, Result};

use crate::db::{
    single_statement, Cursor, Db, DbError, Dialect, ExecResult, InterruptFn, Page, TxState,
};
use crate::schema::Schema;
use crate::sqlsplit::{self, Kind, Stmt};

/// Rows per page for the grid and for the first page of each batch result.
pub const PAGE_SIZE: usize = 200;

/// Identifies the open query of a worker. Issued by the worker, never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueryHandle(pub u64);

/// Work for the worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbJob {
    /// Echoed in the matching [`DbEvent`]. Ids start at 1; 0 is the open event.
    pub id: u64,
    /// What to do.
    pub kind: JobKind,
}

/// The kinds of job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobKind {
    /// Read the schema.
    Schema,
    /// Run one statement. A query (SELECT and friends) opens a cursor and answers with the
    /// first `fetch` rows; anything else is executed and answers with its effect.
    Run {
        /// One statement.
        sql: String,
        /// Rows in the first page.
        fetch: usize,
    },
    /// Run one query that must only read. The statement is refused unless it is a query and
    /// the engine confirms that it does not change the database. Used for agent queries.
    RunReadOnly {
        /// One statement.
        sql: String,
        /// Rows in the first page.
        fetch: usize,
    },
    /// Next `n` rows of the open query.
    FetchMore {
        /// The query from the `Rows` reply.
        handle: QueryHandle,
        /// Rows to fetch.
        n: usize,
    },
    /// Close the query (also when it is already finished).
    Close {
        /// The query to close.
        handle: QueryHandle,
    },
    /// Execute one statement that is not paged (writes, DDL, settings).
    Exec {
        /// One statement.
        sql: String,
    },
    /// Open a transaction.
    Begin,
    /// Commit.
    Commit,
    /// Roll back.
    Rollback,
    /// Run statements in order and summarise. Stops at the first error.
    RunBatch {
        /// Statements (each may hold several; they are split again).
        statements: Vec<String>,
    },
}

/// The answer to one job, or the error text.
#[derive(Debug, Clone, PartialEq)]
pub struct DbEvent {
    /// The job's id (0 for the open event).
    pub id: u64,
    /// The answer.
    pub result: Result<DbReply, String>,
}

/// Successful answers.
#[derive(Debug, Clone, PartialEq)]
pub enum DbReply {
    /// The connection is open (event id 0).
    Opened {
        /// The engine.
        dialect: Dialect,
        /// Whether writes are refused.
        read_only: bool,
        /// Transaction state (open, empty).
        tx: TxState,
    },
    /// Answer to `Schema`.
    Schema(Schema),
    /// Answer to `Run` of a query: the handle and the first page.
    Rows {
        /// Handle for `FetchMore` and `Close`. Not valid after `page.done`.
        handle: QueryHandle,
        /// The first page.
        page: Page,
    },
    /// Answer to `FetchMore`.
    Page(Page),
    /// Answer to `Close`.
    Closed,
    /// Answer to `Exec`, or to `Run` of a non-query.
    Executed {
        /// What the statement did.
        result: ExecResult,
        /// Transaction state afterwards.
        tx: TxState,
    },
    /// Answer to `Begin`, `Commit`, `Rollback`.
    Tx(TxState),
    /// Answer to `RunBatch`.
    Batch(BatchSummary),
}

/// Outcome of a batch: what ran, what it returned or changed, and the error that stopped it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BatchSummary {
    /// Statements attempted (including the one that failed).
    pub statements: usize,
    /// Result sets, each with its first page of up to [`PAGE_SIZE`] rows.
    pub result_sets: Vec<ResultSet>,
    /// Rows changed by INSERT, UPDATE and DELETE statements.
    pub rows_affected: u64,
    /// The error that stopped the batch, if any. The batch runs no statement after it.
    pub error: Option<BatchError>,
    /// Wall time in milliseconds.
    pub elapsed_ms: u64,
    /// Transaction state afterwards.
    pub tx: TxState,
}

/// One query result inside a batch.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultSet {
    /// Position of the statement in the batch (0-based).
    pub index: usize,
    /// The statement text.
    pub sql: String,
    /// The first page.
    pub page: Page,
}

/// The statement that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchError {
    /// Position of the statement in the batch (0-based).
    pub index: usize,
    /// The statement text.
    pub sql: String,
    /// The engine's message.
    pub message: String,
}

/// Handle on the worker thread. Dropping it ends the thread once its queue is done.
pub struct DbWorker {
    jobs: Sender<DbJob>,
    events: Receiver<DbEvent>,
    interrupt: Arc<Mutex<Option<InterruptFn>>>,
    next_id: u64,
}

impl DbWorker {
    /// Starts the thread. `open` runs on that thread (so the connection is created there);
    /// its outcome arrives as the first event, id 0.
    pub fn spawn(open: Box<dyn FnOnce() -> Result<Box<dyn Db>> + Send>) -> DbWorker {
        let (jobs, job_rx) = channel();
        let (event_tx, events) = channel();
        let interrupt: Arc<Mutex<Option<InterruptFn>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&interrupt);
        thread::spawn(move || run(open, &job_rx, &event_tx, &slot));
        DbWorker {
            jobs,
            events,
            interrupt,
            next_id: 1,
        }
    }

    /// Queues a job and returns its id. `None` when the thread has stopped.
    pub fn send(&mut self, kind: JobKind) -> Option<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.jobs.send(DbJob { id, kind }).ok().map(|()| id)
    }

    /// Every event that has arrived, without waiting.
    pub fn drain(&self) -> Vec<DbEvent> {
        self.events.try_iter().collect()
    }

    /// Interrupts the running statement. Safe to call from any thread, a no-op when nothing runs
    /// or the connection is not open yet.
    pub fn interrupt(&self) {
        if let Ok(guard) = self.interrupt.lock() {
            if let Some(interrupt) = guard.as_ref() {
                interrupt();
            }
        }
    }
}

fn run(
    open: Box<dyn FnOnce() -> Result<Box<dyn Db>> + Send>,
    jobs: &Receiver<DbJob>,
    events: &Sender<DbEvent>,
    slot: &Mutex<Option<InterruptFn>>,
) {
    let mut db = match open() {
        Ok(db) => db,
        Err(err) => {
            let _ = events.send(DbEvent {
                id: 0,
                result: Err(format!("{err:#}")),
            });
            return;
        }
    };
    if let Ok(mut guard) = slot.lock() {
        *guard = db.interrupt_handle();
    }
    let _ = events.send(DbEvent {
        id: 0,
        result: Ok(DbReply::Opened {
            dialect: db.dialect(),
            read_only: db.is_read_only(),
            tx: db.tx_state(),
        }),
    });
    serve(db.as_mut(), jobs, events);
}

fn serve(db: &mut dyn Db, jobs: &Receiver<DbJob>, events: &Sender<DbEvent>) {
    let mut next_handle = 1u64;
    while let Ok(job) = jobs.recv() {
        let id = job.id;
        match job.kind {
            JobKind::Run { sql, fetch } => {
                run_query(db, id, (&sql, fetch, false), &mut next_handle, jobs, events)
            }
            JobKind::RunReadOnly { sql, fetch } => {
                run_query(db, id, (&sql, fetch, true), &mut next_handle, jobs, events)
            }
            JobKind::Schema => send(events, id, db.schema().map(DbReply::Schema)),
            JobKind::Exec { sql } => send(events, id, exec(db, &sql)),
            JobKind::Begin => {
                let result = db.begin();
                send(events, id, tx_reply(db, result));
            }
            JobKind::Commit => {
                let result = db.commit();
                send(events, id, tx_reply(db, result));
            }
            JobKind::Rollback => {
                let result = db.rollback();
                send(events, id, tx_reply(db, result));
            }
            JobKind::RunBatch { statements } => {
                let summary = run_batch(db, &statements);
                send(events, id, Ok(DbReply::Batch(summary)));
            }
            // No cursor is open here, so there is nothing to fetch or close.
            JobKind::FetchMore { handle, .. } => send(events, id, Err(not_open(handle))),
            JobKind::Close { .. } => send(events, id, Ok(DbReply::Closed)),
        }
    }
}

fn run_query(
    db: &mut dyn Db,
    id: u64,
    (sql, fetch, read_only): (&str, usize, bool),
    next_handle: &mut u64,
    jobs: &Receiver<DbJob>,
    events: &Sender<DbEvent>,
) {
    let stmt = match single_statement(sql) {
        Ok(stmt) => stmt,
        Err(err) => return send(events, id, Err(err)),
    };
    if sqlsplit::classify(&stmt) != Kind::Read {
        if read_only {
            return send(events, id, Err(DbError::NotReadOnly.into()));
        }
        return send(events, id, exec(db, &stmt.text));
    }
    let handle = QueryHandle(*next_handle);
    *next_handle += 1;
    let opened = if read_only {
        db.open_read_only_query(&stmt.text)
    } else {
        db.open_query(&stmt.text)
    };
    let mut cursor = match opened {
        Ok(cursor) => cursor,
        Err(err) => return send(events, id, Err(err)),
    };
    match cursor.next_page(fetch.max(1)) {
        Ok(page) => {
            let done = page.done;
            send(events, id, Ok(DbReply::Rows { handle, page }));
            if !done {
                serve_cursor(cursor.as_mut(), handle, jobs, events);
            }
        }
        Err(err) => send(events, id, Err(err)),
    }
}

/// Answers jobs while `open` is being read. Returns when the query is closed, read to the end,
/// or failed, or when the queue closes.
fn serve_cursor(
    cursor: &mut dyn Cursor,
    open: QueryHandle,
    jobs: &Receiver<DbJob>,
    events: &Sender<DbEvent>,
) {
    while let Ok(job) = jobs.recv() {
        let id = job.id;
        match job.kind {
            JobKind::FetchMore { handle, n } if handle == open => {
                match cursor.next_page(n.max(1)) {
                    Ok(page) => {
                        let done = page.done;
                        send(events, id, Ok(DbReply::Page(page)));
                        if done {
                            return;
                        }
                    }
                    Err(err) => {
                        send(events, id, Err(err));
                        return;
                    }
                }
            }
            JobKind::Close { .. } => {
                send(events, id, Ok(DbReply::Closed));
                return;
            }
            JobKind::FetchMore { handle, .. } => send(events, id, Err(not_open(handle))),
            _ => send(
                events,
                id,
                Err(anyhow!(
                    "a query is still open (handle {}); close it first",
                    open.0
                )),
            ),
        }
    }
}

fn exec(db: &mut dyn Db, sql: &str) -> Result<DbReply> {
    let result = db.execute(sql)?;
    Ok(DbReply::Executed {
        result,
        tx: db.tx_state(),
    })
}

fn tx_reply(db: &dyn Db, result: Result<()>) -> Result<DbReply> {
    result.map(|()| DbReply::Tx(db.tx_state()))
}

enum Outcome {
    Rows(Page),
    Affected(u64),
}

fn run_batch(db: &mut dyn Db, statements: &[String]) -> BatchSummary {
    let started = Instant::now();
    let mut summary = BatchSummary::default();
    let mut index = 0;
    'batch: for text in statements {
        for stmt in sqlsplit::split(text) {
            summary.statements += 1;
            match run_one(db, &stmt) {
                Ok(Outcome::Rows(page)) => summary.result_sets.push(ResultSet {
                    index,
                    sql: stmt.text.clone(),
                    page,
                }),
                Ok(Outcome::Affected(rows)) => summary.rows_affected += rows,
                Err(err) => {
                    summary.error = Some(BatchError {
                        index,
                        sql: stmt.text.clone(),
                        message: format!("{err:#}"),
                    });
                    break 'batch;
                }
            }
            index += 1;
        }
    }
    summary.tx = db.tx_state();
    summary.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    summary
}

fn run_one(db: &mut dyn Db, stmt: &Stmt) -> Result<Outcome> {
    if sqlsplit::classify(stmt) == Kind::Read {
        let mut cursor = db.open_query(&stmt.text)?;
        let page = cursor.next_page(PAGE_SIZE)?;
        Ok(Outcome::Rows(page))
    } else {
        Ok(Outcome::Affected(db.execute(&stmt.text)?.rows_affected))
    }
}

fn not_open(handle: QueryHandle) -> anyhow::Error {
    anyhow!("query {} is not open", handle.0)
}

fn send(events: &Sender<DbEvent>, id: u64, result: Result<DbReply>) {
    let _ = events.send(DbEvent {
        id,
        result: result.map_err(|err| format!("{err:#}")),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{OpenOptions, SqliteDb};
    use crate::value::Value;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(10);

    fn spawn_memory() -> DbWorker {
        DbWorker::spawn(Box::new(|| {
            Ok(Box::new(SqliteDb::open(":memory:", OpenOptions::default())?) as Box<dyn Db>)
        }))
    }

    /// Sends one job and waits for its event (events of other ids are skipped).
    fn call(worker: &mut DbWorker, kind: JobKind) -> Result<DbReply, String> {
        let id = worker.send(kind).unwrap();
        loop {
            let event = worker.events.recv_timeout(WAIT).expect("worker answered");
            if event.id == id {
                return event.result;
            }
        }
    }

    fn opened(worker: &mut DbWorker) {
        let event = worker.events.recv_timeout(WAIT).unwrap();
        assert!(matches!(
            event.result,
            Ok(DbReply::Opened {
                read_only: false,
                ..
            })
        ));
    }

    fn rows_of(reply: DbReply) -> (QueryHandle, Option<Page>) {
        match reply {
            DbReply::Rows { handle, page } => (handle, Some(page)),
            other => panic!("expected rows, got {other:?}"),
        }
    }

    #[test]
    fn opens_and_reports_the_engine() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        assert!(matches!(
            call(&mut worker, JobKind::Schema),
            Ok(DbReply::Schema(_))
        ));
    }

    #[test]
    fn open_failure_arrives_as_event_zero() {
        let worker = DbWorker::spawn(Box::new(|| Err::<Box<dyn Db>, _>(anyhow!("no such file"))));
        let event = worker.events.recv_timeout(WAIT).unwrap();
        assert_eq!(event.id, 0);
        assert!(event.result.unwrap_err().contains("no such file"));
    }

    #[test]
    fn paging_fetches_200_then_more_until_done() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        let sql = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i < 450) SELECT i FROM c";
        let (handle, page) = rows_of(
            call(
                &mut worker,
                JobKind::Run {
                    sql: sql.into(),
                    fetch: PAGE_SIZE,
                },
            )
            .unwrap(),
        );
        let page = page.unwrap();
        assert_eq!(page.rows.len(), 200);
        assert!(!page.done);

        let mut total = page.rows.len();
        loop {
            match call(
                &mut worker,
                JobKind::FetchMore {
                    handle,
                    n: PAGE_SIZE,
                },
            )
            .unwrap()
            {
                DbReply::Page(page) => {
                    total += page.rows.len();
                    if page.done {
                        break;
                    }
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(total, 450);
        // The query is finished: fetching again or closing is answered, not hung.
        assert!(call(&mut worker, JobKind::FetchMore { handle, n: 10 }).is_err());
        assert!(matches!(
            call(&mut worker, JobKind::Close { handle }),
            Ok(DbReply::Closed)
        ));
    }

    #[test]
    fn other_jobs_wait_with_an_error_while_a_query_is_open() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        let sql = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT i FROM c";
        let (handle, _) = rows_of(
            call(
                &mut worker,
                JobKind::Run {
                    sql: sql.into(),
                    fetch: 5,
                },
            )
            .unwrap(),
        );

        let err = call(&mut worker, JobKind::Schema).unwrap_err();
        assert!(err.contains("still open"), "{err}");
        let err = call(
            &mut worker,
            JobKind::Exec {
                sql: "CREATE TABLE z(x)".into(),
            },
        )
        .unwrap_err();
        assert!(err.contains("still open"), "{err}");

        // The open query keeps paging after the refused jobs.
        match call(&mut worker, JobKind::FetchMore { handle, n: 3 }).unwrap() {
            DbReply::Page(page) => assert_eq!(page.rows[0][0], Value::Integer(6)),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            call(&mut worker, JobKind::Close { handle }),
            Ok(DbReply::Closed)
        ));
        assert!(matches!(
            call(&mut worker, JobKind::Schema),
            Ok(DbReply::Schema(_))
        ));
    }

    #[test]
    fn writes_auto_begin_and_report_pending_changes() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        call(
            &mut worker,
            JobKind::Exec {
                sql: "CREATE TABLE t(x INTEGER)".into(),
            },
        )
        .unwrap();
        call(&mut worker, JobKind::Commit).unwrap();

        let reply = call(
            &mut worker,
            JobKind::Run {
                sql: "INSERT INTO t VALUES (1), (2), (3)".into(),
                fetch: 10,
            },
        )
        .unwrap();
        match reply {
            DbReply::Executed { result, tx } => {
                assert_eq!(result.rows_affected, 3);
                assert!(tx.in_transaction);
                assert_eq!((tx.statements, tx.rows), (1, 3));
            }
            other => panic!("{other:?}"),
        }
        let reply = call(
            &mut worker,
            JobKind::Exec {
                sql: "DELETE FROM t WHERE x = 1".into(),
            },
        )
        .unwrap();
        assert!(matches!(
            reply,
            DbReply::Executed {
                tx: TxState {
                    statements: 2,
                    rows: 4,
                    ..
                },
                ..
            }
        ));

        match call(&mut worker, JobKind::Rollback).unwrap() {
            DbReply::Tx(tx) => assert_eq!(tx, TxState::default()),
            other => panic!("{other:?}"),
        }
        let (handle, page) = rows_of(
            call(
                &mut worker,
                JobKind::Run {
                    sql: "SELECT count(*) FROM t".into(),
                    fetch: 5,
                },
            )
            .unwrap(),
        );
        assert_eq!(page.unwrap().rows, vec![vec![Value::Integer(0)]]);
        call(&mut worker, JobKind::Close { handle }).unwrap();
    }

    #[test]
    fn commit_keeps_writes_and_begin_is_explicit() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        call(&mut worker, JobKind::Begin).unwrap();
        call(
            &mut worker,
            JobKind::Exec {
                sql: "CREATE TABLE t(x)".into(),
            },
        )
        .unwrap();
        call(
            &mut worker,
            JobKind::Exec {
                sql: "INSERT INTO t VALUES (7)".into(),
            },
        )
        .unwrap();
        match call(&mut worker, JobKind::Commit).unwrap() {
            DbReply::Tx(tx) => assert!(!tx.in_transaction),
            other => panic!("{other:?}"),
        }
        let (handle, page) = rows_of(
            call(
                &mut worker,
                JobKind::Run {
                    sql: "SELECT x FROM t".into(),
                    fetch: 5,
                },
            )
            .unwrap(),
        );
        assert_eq!(page.unwrap().rows, vec![vec![Value::Integer(7)]]);
        call(&mut worker, JobKind::Close { handle }).unwrap();
    }

    #[test]
    fn batch_summary_stops_at_the_first_error() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        let statements = vec![
            "CREATE TABLE t(x INTEGER NOT NULL); INSERT INTO t VALUES (1), (2)".to_string(),
            "SELECT x FROM t ORDER BY x".to_string(),
            "INSERT INTO t VALUES (NULL)".to_string(),
            "INSERT INTO t VALUES (3)".to_string(),
        ];
        let reply = call(&mut worker, JobKind::RunBatch { statements }).unwrap();
        let DbReply::Batch(summary) = reply else {
            panic!("batch")
        };
        // Entries split into CREATE, INSERT, SELECT, failing INSERT, and the one after it.
        assert_eq!(
            summary.statements, 4,
            "the statement after the error never runs"
        );
        assert_eq!(summary.rows_affected, 2);
        assert_eq!(summary.result_sets.len(), 1);
        assert_eq!(summary.result_sets[0].index, 2);
        assert_eq!(summary.result_sets[0].page.rows.len(), 2);
        let error = summary.error.expect("error recorded");
        assert_eq!(error.index, 3);
        assert!(error.message.contains("NOT NULL"), "{}", error.message);
        assert!(summary.tx.in_transaction);

        // Nothing after the error ran.
        let (handle, page) = rows_of(
            call(
                &mut worker,
                JobKind::Run {
                    sql: "SELECT count(*) FROM t".into(),
                    fetch: 5,
                },
            )
            .unwrap(),
        );
        assert_eq!(page.unwrap().rows, vec![vec![Value::Integer(2)]]);
        call(&mut worker, JobKind::Close { handle }).unwrap();
    }

    #[test]
    fn interrupt_stops_a_running_query_from_the_ui_side() {
        let path = crate::testutil::temp_path("worker-interrupt");
        let p = path.clone();
        let mut worker = DbWorker::spawn(Box::new(move || {
            Ok(Box::new(SqliteDb::open(&p, OpenOptions::default())?) as Box<dyn Db>)
        }));
        opened(&mut worker);
        let id = worker
            .send(JobKind::Run {
                sql: "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT count(*) FROM c".into(),
                fetch: 10,
            })
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        worker.interrupt();
        let event = worker.events.recv_timeout(WAIT).unwrap();
        assert_eq!(event.id, id);
        assert!(event.result.is_err());
        drop(worker);
        crate::testutil::remove(&path);
    }

    #[test]
    fn run_refuses_scripts_and_unknown_handles_are_errors() {
        let mut worker = spawn_memory();
        opened(&mut worker);
        assert!(call(
            &mut worker,
            JobKind::Run {
                sql: "SELECT 1; SELECT 2".into(),
                fetch: 5
            }
        )
        .is_err());
        assert!(call(
            &mut worker,
            JobKind::FetchMore {
                handle: QueryHandle(99),
                n: 5
            }
        )
        .is_err());
        assert!(matches!(
            call(
                &mut worker,
                JobKind::Close {
                    handle: QueryHandle(99)
                }
            ),
            Ok(DbReply::Closed)
        ));
    }
}
