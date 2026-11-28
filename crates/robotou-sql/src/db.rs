//! The backend-neutral database interface and the SQLite implementation.
//!
//! Paging: a SQLite statement borrows its connection, and a `rusqlite::Rows` resets the
//! statement when dropped, so a cursor cannot be stored next to the connection that owns it
//! without unsafe code. Instead [`Db::open_query`] returns a [`Cursor`] that borrows the
//! database mutably for as long as it lives. The worker thread holds that cursor on its own
//! stack while the query is open and answers page requests on it; the connection stays
//! exclusively in use, so other jobs must wait until the query is closed.

use std::mem::ManuallyDrop;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, Statement};

use crate::schema::{self, Schema};
use crate::sqlsplit::{self, Kind, Stmt};
use crate::value::Value;

/// Which engine a [`Db`] speaks. A closed set so the pane can match on it; more engines add
/// variants later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// SQLite.
    Sqlite,
}

/// Errors the layer raises itself (engine errors pass through as they are).
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// A write or DDL on a read-only connection.
    #[error("the connection is read-only, so {0} statements are refused")]
    ReadOnly(&'static str),
    /// A script was given where one statement is required.
    #[error("expected one statement, found {0}")]
    NotOneStatement(usize),
    /// A query was expected, but the statement returns no rows to page.
    #[error("this statement returns no rows to page; use execute")]
    NotAQuery,
    /// A statement that the engine says would change the database, where only reads are allowed.
    #[error("the statement would change the database, so it is refused")]
    NotReadOnly,
}

/// Name, declared type and origin of one result column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    /// Name in the result (alias or column name).
    pub name: String,
    /// Declared type of the source column; `None` for expressions.
    pub decl_type: Option<String>,
    /// Source table; `None` for expressions.
    pub table: Option<String>,
    /// Source column in that table.
    pub origin_column: Option<String>,
}

/// Rows of a result, in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// Result columns (repeated on every page, so a page can stand alone).
    pub columns: Vec<ColumnMeta>,
    /// Up to the requested number of rows.
    pub rows: Vec<Vec<Value>>,
    /// True when no row follows this page.
    pub done: bool,
}

/// What a write reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecResult {
    /// Rows changed by an INSERT, UPDATE, DELETE or REPLACE (0 otherwise).
    pub rows_affected: u64,
    /// Row id of the last INSERT or REPLACE.
    pub last_insert_id: Option<i64>,
}

/// Transaction state after a job, shown in the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TxState {
    /// A transaction is open (explicitly or opened by the first write).
    pub in_transaction: bool,
    /// Write and DDL statements run since the transaction began.
    pub statements: u64,
    /// Rows changed by those statements.
    pub rows: u64,
}

/// Boxed callback that interrupts the running statement from any thread.
pub type InterruptFn = Box<dyn Fn() + Send + Sync>;

/// A database connection. Implementations are used from one worker thread.
pub trait Db: Send {
    /// The engine.
    fn dialect(&self) -> Dialect;

    /// The schema: tables, views, columns, indexes, foreign keys, checks and row counts.
    fn schema(&mut self) -> Result<Schema>;

    /// Opens a cursor over a query (one statement that returns rows). The connection is
    /// borrowed until the cursor is dropped.
    fn open_query<'a>(&'a mut self, sql: &str) -> Result<Box<dyn Cursor + 'a>>;

    /// Like `open_query`, but the engine must also confirm that the statement does not
    /// change the database (SQLite: `sqlite3_stmt_readonly`). Used for agent queries.
    fn open_read_only_query<'a>(&'a mut self, sql: &str) -> Result<Box<dyn Cursor + 'a>>;

    /// Runs one statement that is not paged: writes, DDL, transaction control, settings.
    /// Write and DDL statements first open a transaction when none is open.
    fn execute(&mut self, sql: &str) -> Result<ExecResult>;

    /// Opens a transaction (no-op when one is open).
    fn begin(&mut self) -> Result<()>;
    /// Commits the open transaction (no-op when none is open).
    fn commit(&mut self) -> Result<()>;
    /// Rolls back the open transaction (no-op when none is open).
    fn rollback(&mut self) -> Result<()>;

    /// Whether a transaction is open.
    fn in_transaction(&self) -> bool;
    /// Writes since the transaction began.
    fn tx_state(&self) -> TxState;

    /// A function that interrupts the running statement, callable from another thread.
    fn interrupt_handle(&self) -> Option<InterruptFn>;

    /// Whether writes are refused.
    fn is_read_only(&self) -> bool;
}

/// An open query, paged on demand.
pub trait Cursor {
    /// The result columns.
    fn columns(&self) -> &[ColumnMeta];
    /// The next `n` rows (fewer at the end). `done` is exact: it is true when no row follows.
    fn next_page(&mut self, n: usize) -> Result<Page>;
}

/// How to open a SQLite file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    /// Open with `SQLITE_OPEN_READ_ONLY` and refuse writes.
    pub read_only: bool,
    /// Create the file when it does not exist (ignored when read-only).
    pub create_if_missing: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            read_only: false,
            create_if_missing: true,
        }
    }
}

/// The SQLite backend. `":memory:"` opens a private in-memory database.
pub struct SqliteDb {
    conn: Connection,
    read_only: bool,
    statements: u64,
    rows: u64,
}

impl SqliteDb {
    /// Opens `path` and enables foreign key enforcement.
    pub fn open(path: impl AsRef<Path>, options: OpenOptions) -> Result<SqliteDb> {
        let path = path.as_ref();
        let conn = if path == Path::new(":memory:") {
            Connection::open_in_memory()?
        } else {
            let mode = if options.read_only {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            } else if options.create_if_missing {
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
            } else {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            };
            Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .with_context(|| format!("cannot open {}", path.display()))?
        };
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(SqliteDb {
            conn,
            read_only: options.read_only,
            statements: 0,
            rows: 0,
        })
    }

    fn refuse_if_read_only(&self, kind: Kind) -> Result<()> {
        match kind {
            Kind::Write if self.read_only => Err(DbError::ReadOnly("write").into()),
            Kind::Ddl if self.read_only => Err(DbError::ReadOnly("DDL").into()),
            _ => Ok(()),
        }
    }

    fn reset_counters(&mut self) {
        self.statements = 0;
        self.rows = 0;
    }
}

/// Splits `sql` and insists on exactly one statement.
pub fn single_statement(sql: &str) -> Result<Stmt> {
    let mut stmts = sqlsplit::split(sql);
    if stmts.len() == 1 {
        Ok(stmts.remove(0))
    } else {
        Err(DbError::NotOneStatement(stmts.len()).into())
    }
}

impl SqliteDb {
    fn open_cursor<'a>(&'a mut self, sql: &str, strict: bool) -> Result<Box<dyn Cursor + 'a>> {
        let stmt = single_statement(sql)?;
        if sqlsplit::classify(&stmt) != Kind::Read {
            return Err(DbError::NotAQuery.into());
        }
        let prepared = self.conn.prepare(&stmt.text)?;
        if strict && !prepared.readonly() {
            return Err(DbError::NotReadOnly.into());
        }
        let columns = column_metas(&prepared);
        Ok(Box::new(SqliteCursor {
            stmt: prepared,
            columns,
            peeked: None,
            done: false,
        }))
    }
}

impl Db for SqliteDb {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn schema(&mut self) -> Result<Schema> {
        schema::introspect(&self.conn)
    }

    fn open_query<'a>(&'a mut self, sql: &str) -> Result<Box<dyn Cursor + 'a>> {
        self.open_cursor(sql, false)
    }

    fn open_read_only_query<'a>(&'a mut self, sql: &str) -> Result<Box<dyn Cursor + 'a>> {
        self.open_cursor(sql, true)
    }

    fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        let stmt = single_statement(sql)?;
        let kind = sqlsplit::classify(&stmt);
        self.refuse_if_read_only(kind)?;

        // Auto-BEGIN: the first write of a session opens a transaction, so nothing is
        // committed until the user says so.
        let opened_here = matches!(kind, Kind::Write | Kind::Ddl) && self.conn.is_autocommit();
        if opened_here {
            self.conn.execute_batch("BEGIN")?;
        }
        match self.run_statement(&stmt.text, kind) {
            Ok(result) => {
                if matches!(kind, Kind::Write | Kind::Ddl) {
                    self.statements += 1;
                    self.rows += result.rows_affected;
                }
                if kind == Kind::Transaction && self.conn.is_autocommit() {
                    self.reset_counters();
                }
                Ok(result)
            }
            Err(error) => {
                // Do not leave an empty transaction behind that this call opened.
                if opened_here {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                Err(error)
            }
        }
    }

    fn begin(&mut self) -> Result<()> {
        if self.conn.is_autocommit() {
            self.conn.execute_batch("BEGIN")?;
            self.reset_counters();
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("COMMIT")?;
        }
        self.reset_counters();
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("ROLLBACK")?;
        }
        self.reset_counters();
        Ok(())
    }

    fn in_transaction(&self) -> bool {
        !self.conn.is_autocommit()
    }

    fn tx_state(&self) -> TxState {
        TxState {
            in_transaction: self.in_transaction(),
            statements: self.statements,
            rows: self.rows,
        }
    }

    fn interrupt_handle(&self) -> Option<InterruptFn> {
        let handle = self.conn.get_interrupt_handle();
        Some(Box::new(move || handle.interrupt()))
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }
}

impl SqliteDb {
    fn run_statement(&mut self, text: &str, kind: Kind) -> Result<ExecResult> {
        let mut prepared = self.conn.prepare(text)?;
        let changed = if prepared.column_count() == 0 {
            prepared.execute([])? as u64
        } else {
            // Statements that return rows (DELETE … RETURNING): run them to the end.
            let mut rows = prepared.query([])?;
            while rows.next()?.is_some() {}
            0
        };
        let rows_affected = if kind == Kind::Write { changed } else { 0 };
        let inserts = matches!(
            sqlsplit::leading_keyword(text).as_deref(),
            Some("INSERT" | "REPLACE")
        );
        let last_insert_id =
            (kind == Kind::Write && inserts).then(|| self.conn.last_insert_rowid());
        Ok(ExecResult {
            rows_affected,
            last_insert_id,
        })
    }
}

fn column_metas(stmt: &Statement<'_>) -> Vec<ColumnMeta> {
    let decl_types: Vec<Option<String>> = stmt
        .columns()
        .map(|c| c.decl_type().map(str::to_string))
        .collect();
    stmt.columns_with_metadata()
        .zip(decl_types)
        .map(|(meta, decl_type)| ColumnMeta {
            name: meta.name().to_string(),
            decl_type,
            table: meta.table_name().map(str::to_string),
            origin_column: meta.origin_name().map(str::to_string),
        })
        .collect()
}

/// Cursor over a prepared SELECT. The statement stays in SQLite's stepping state between
/// pages: each page builds a `Rows` over it, and `ManuallyDrop` keeps that `Rows` from
/// resetting the statement when the page is done.
struct SqliteCursor<'a> {
    stmt: Statement<'a>,
    columns: Vec<ColumnMeta>,
    /// A row read ahead to know whether the result ends exactly at a page boundary.
    peeked: Option<Vec<Value>>,
    done: bool,
}

impl Cursor for SqliteCursor<'_> {
    fn columns(&self) -> &[ColumnMeta] {
        &self.columns
    }

    fn next_page(&mut self, n: usize) -> Result<Page> {
        let width = self.columns.len();
        let mut rows = Vec::with_capacity(n.min(1024));
        if n > 0 {
            if let Some(row) = self.peeked.take() {
                rows.push(row);
            }
            if !self.done {
                let mut raw = ManuallyDrop::new(self.stmt.raw_query());
                while rows.len() < n {
                    match raw.next()? {
                        Some(row) => rows.push(read_row(row, width)?),
                        None => {
                            self.done = true;
                            break;
                        }
                    }
                }
                if !self.done && self.peeked.is_none() {
                    match raw.next()? {
                        Some(row) => self.peeked = Some(read_row(row, width)?),
                        None => self.done = true,
                    }
                }
            }
        }
        Ok(Page {
            columns: self.columns.clone(),
            rows,
            done: self.done && self.peeked.is_none(),
        })
    }
}

fn read_row(row: &rusqlite::Row<'_>, width: usize) -> Result<Vec<Value>> {
    use rusqlite::types::ValueRef;
    (0..width)
        .map(|i| {
            Ok(match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(v) => Value::Integer(v),
                ValueRef::Real(v) => Value::Real(v),
                ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => Value::Blob(b.to_vec()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> SqliteDb {
        SqliteDb::open(":memory:", OpenOptions::default()).unwrap()
    }

    fn all_rows(db: &mut dyn Db, sql: &str) -> Vec<Vec<Value>> {
        let mut cursor = db.open_query(sql).unwrap();
        let mut out = Vec::new();
        loop {
            let page = cursor.next_page(3).unwrap();
            out.extend(page.rows);
            if page.done {
                return out;
            }
        }
    }

    #[test]
    fn page_boundaries_are_exact() {
        let mut db = memory();
        db.execute("CREATE TABLE n(x INTEGER)").unwrap();
        db.execute("INSERT INTO n WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i < 6) SELECT i FROM c").unwrap();
        let mut cursor = db.open_query("SELECT x FROM n ORDER BY x").unwrap();
        let first = cursor.next_page(3).unwrap();
        assert_eq!(first.rows.len(), 3);
        assert!(!first.done, "three of six rows: more follow");
        let second = cursor.next_page(3).unwrap();
        assert_eq!(second.rows.len(), 3);
        assert!(second.done, "exactly three rows left must report done");
        assert_eq!(cursor.next_page(3).unwrap().rows.len(), 0);
    }

    #[test]
    fn large_result_pages_in_chunks_of_200() {
        let mut db = memory();
        let sql = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i < 450) SELECT i, 'row ' || i AS label FROM c";
        let mut cursor = db.open_query(sql).unwrap();
        assert_eq!(cursor.columns()[0].name, "i");
        let p1 = cursor.next_page(200).unwrap();
        assert_eq!((p1.rows.len(), p1.done), (200, false));
        let p2 = cursor.next_page(200).unwrap();
        assert_eq!((p2.rows.len(), p2.done), (200, false));
        let p3 = cursor.next_page(200).unwrap();
        assert_eq!((p3.rows.len(), p3.done), (50, true));
        assert_eq!(p3.rows[49][1], Value::Text("row 450".into()));
    }

    #[test]
    fn query_metadata_reports_origin_and_decl_type() {
        let mut db = memory();
        db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)")
            .unwrap();
        db.execute("INSERT INTO t(name) VALUES ('a')").unwrap();
        let mut cursor = db
            .open_query("SELECT rowid, id, name AS label, 1 + 1 FROM t")
            .unwrap();
        let page = cursor.next_page(10).unwrap();
        let cols = &page.columns;
        assert_eq!(cols[2].name, "label");
        assert_eq!(cols[2].table.as_deref(), Some("t"));
        assert_eq!(cols[2].origin_column.as_deref(), Some("name"));
        assert_eq!(cols[2].decl_type.as_deref(), Some("TEXT"));
        assert_eq!(cols[3].table, None);
        assert_eq!(cols[3].origin_column, None);
        assert_eq!(cols[3].decl_type, None);
        assert_eq!(cols[1].origin_column.as_deref(), Some("id"));
        assert_eq!(
            page.rows,
            vec![vec![
                Value::Integer(1),
                Value::Integer(1),
                Value::Text("a".into()),
                Value::Integer(2)
            ]]
        );
    }

    #[test]
    fn write_opens_a_transaction_and_commit_or_rollback_restore_state() {
        let mut db = memory();
        db.execute("CREATE TABLE t(x INTEGER)").unwrap();
        db.commit().unwrap();
        assert!(!db.in_transaction());

        let r = db.execute("INSERT INTO t VALUES (1), (2)").unwrap();
        assert_eq!(r.rows_affected, 2);
        assert_eq!(r.last_insert_id, Some(2));
        assert!(db.in_transaction(), "first write begins a transaction");
        db.execute("UPDATE t SET x = x + 10").unwrap();
        let state = db.tx_state();
        assert!(state.in_transaction);
        assert_eq!(state.statements, 2);
        assert_eq!(state.rows, 4);

        db.rollback().unwrap();
        assert!(!db.in_transaction());
        assert!(all_rows(&mut db, "SELECT x FROM t").is_empty());
        let state = db.tx_state();
        assert_eq!(state, TxState::default());

        db.execute("INSERT INTO t VALUES (5)").unwrap();
        db.commit().unwrap();
        assert_eq!(
            all_rows(&mut db, "SELECT x FROM t"),
            vec![vec![Value::Integer(5)]]
        );
        assert_eq!(db.tx_state(), TxState::default());
    }

    #[test]
    fn typed_transaction_statements_update_the_flag() {
        let mut db = memory();
        db.execute("CREATE TABLE t(x)").unwrap();
        db.commit().unwrap();
        db.execute("BEGIN").unwrap();
        assert!(db.in_transaction());
        db.execute("INSERT INTO t VALUES (1)").unwrap();
        assert_eq!(db.tx_state().statements, 1);
        db.execute("COMMIT").unwrap();
        assert!(!db.in_transaction());
        assert_eq!(db.tx_state(), TxState::default());
    }

    #[test]
    fn failed_first_write_does_not_leave_a_transaction_open() {
        let mut db = memory();
        db.execute("CREATE TABLE t(x INTEGER NOT NULL)").unwrap();
        db.commit().unwrap();
        assert!(db.execute("INSERT INTO t VALUES (NULL)").is_err());
        assert!(!db.in_transaction());
    }

    #[test]
    fn read_only_query_refuses_pragmas_that_write_the_database() {
        let mut db = memory();
        db.execute("CREATE TABLE t (x)").unwrap();
        // `PRAGMA user_version(7)` writes the database header.
        let err = db
            .open_read_only_query("PRAGMA user_version(7)")
            .err()
            .expect("refused");
        assert!(matches!(
            err.downcast_ref::<DbError>(),
            Some(DbError::NotReadOnly)
        ));
        assert!(db.open_read_only_query("SELECT * FROM t").is_ok());
        assert!(db.open_read_only_query("PRAGMA table_info(t)").is_ok());
    }

    #[test]
    fn read_only_refuses_writes_and_ddl() {
        let path = crate::testutil::temp_path("ro");
        {
            let mut rw = SqliteDb::open(&path, OpenOptions::default()).unwrap();
            rw.execute("CREATE TABLE t(x)").unwrap();
            rw.commit().unwrap();
        }
        let mut ro = SqliteDb::open(
            &path,
            OpenOptions {
                read_only: true,
                create_if_missing: false,
            },
        )
        .unwrap();
        assert!(ro.is_read_only());
        let err = ro
            .execute("INSERT INTO t VALUES (1)")
            .unwrap_err()
            .to_string();
        assert!(err.contains("read-only"), "{err}");
        let err = ro.execute("DROP TABLE t").unwrap_err().to_string();
        assert!(err.contains("DDL"), "{err}");
        assert!(!ro.in_transaction());
        assert!(ro.open_query("SELECT * FROM t").is_ok());
        crate::testutil::remove(&path);
    }

    #[test]
    fn open_missing_file_without_create_fails() {
        let path = crate::testutil::temp_path("missing");
        let opts = OpenOptions {
            read_only: false,
            create_if_missing: false,
        };
        assert!(SqliteDb::open(&path, opts).is_err());
    }

    #[test]
    fn open_query_refuses_non_queries_and_scripts() {
        let mut db = memory();
        assert!(db.open_query("INSERT INTO t VALUES (1)").is_err());
        assert!(db.open_query("SELECT 1; SELECT 2").is_err());
        assert!(db.execute("SELECT 1; SELECT 2").is_err());
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let mut db = memory();
        db.execute("CREATE TABLE p(id INTEGER PRIMARY KEY)")
            .unwrap();
        db.execute("CREATE TABLE c(pid REFERENCES p(id))").unwrap();
        assert!(db.execute("INSERT INTO c VALUES (99)").is_err());
    }

    #[test]
    fn interrupt_stops_a_long_recursive_query() {
        let path = crate::testutil::temp_path("interrupt");
        let mut db = SqliteDb::open(&path, OpenOptions::default()).unwrap();
        let interrupt = db.interrupt_handle().unwrap();
        let handle = std::thread::spawn(move || {
            let sql = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT count(*) FROM c";
            db.execute(sql)
        });
        std::thread::sleep(Duration::from_millis(200));
        interrupt();
        let result = handle.join().unwrap();
        assert!(
            result.is_err(),
            "the endless recursive query must be interrupted"
        );
        crate::testutil::remove(&path);
    }

    #[test]
    fn single_statement_helper() {
        assert!(single_statement("SELECT 1;").is_ok());
        assert!(
            matches!(single_statement("SELECT 1; SELECT 2"), Err(e) if e.to_string().contains("found 2"))
        );
        assert!(single_statement("  ").is_err());
    }
}
