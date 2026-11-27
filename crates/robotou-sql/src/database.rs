use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rusqlite::{
    fallible_iterator::FallibleIterator,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    types::ValueRef,
    Batch, Connection, OpenFlags,
};

pub const MAX_ROWS: usize = 1_000;
pub const MAX_CELL_BYTES: usize = 4_096;
pub const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    #[default]
    ReadOnly,
    ReadWrite,
}

/// Display values retain SQLite types; NULL is never confused with an empty string.
#[derive(Debug, PartialEq)]
pub enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text { text: String, truncated: bool },
    Blob { bytes: usize },
}

impl Cell {
    fn from_value(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(n) => Self::Integer(n),
            ValueRef::Real(n) => Self::Real(n),
            ValueRef::Blob(bytes) => Self::Blob { bytes: bytes.len() },
            ValueRef::Text(bytes) => {
                // Bound allocation even for invalid UTF-8 (lossy conversion may expand it).
                let mut prefix = &bytes[..bytes.len().min(MAX_CELL_BYTES)];
                if bytes.len() > prefix.len() {
                    if let Err(error) = std::str::from_utf8(prefix) {
                        if error.error_len().is_none() {
                            prefix = &prefix[..error.valid_up_to()];
                        }
                    }
                }
                let decoded = String::from_utf8_lossy(prefix);
                let mut end = decoded.len().min(MAX_CELL_BYTES);
                while !decoded.is_char_boundary(end) {
                    end -= 1;
                }
                Self::Text {
                    text: decoded[..end].to_owned(),
                    truncated: bytes.len() > MAX_CELL_BYTES || end < decoded.len(),
                }
            }
        }
    }

    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Text { text, .. } => text.len(),
                _ => 0,
            }
    }
}

#[derive(Debug)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// More rows existed than were retained. Cell truncation is recorded separately.
    pub truncated: bool,
    pub affected_rows: u64,
    pub elapsed: Duration,
}

pub struct Database {
    connection: Connection,
}

impl Database {
    /// Opens an existing file only; paths are literal (SQLite URI handling is disabled).
    pub fn open(path: &Path, mode: OpenMode) -> Result<Self> {
        if !path.is_file() {
            bail!("database is not an existing file: {}", path.display());
        }
        let flags = match mode {
            OpenMode::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
            OpenMode::ReadWrite => OpenFlags::SQLITE_OPEN_READ_WRITE,
        } | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(path, flags)
            .with_context(|| format!("cannot open database {}", path.display()))?;
        connection.busy_timeout(Duration::from_millis(250))?;
        // Force schema access: SQLite otherwise accepts a non-database until the first query.
        connection.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
        connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, 8 * 1024 * 1024)?;
        connection.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 1024 * 1024)?;
        connection.set_limit(Limit::SQLITE_LIMIT_COLUMN, 256)?;
        if mode == OpenMode::ReadOnly {
            connection.pragma_update(None, "query_only", true)?;
        }
        connection.authorizer(Some(move |ctx: AuthContext<'_>| {
            match ctx.action {
                // Connections are deliberately scoped to one file. VACUUM INTO also attaches.
                AuthAction::Attach { .. } | AuthAction::Detach { .. } => Authorization::Deny,
                AuthAction::Pragma { pragma_name, .. }
                    if pragma_name.eq_ignore_ascii_case("query_only") =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }
        }))?;
        Ok(Self { connection })
    }

    /// Creates a new file without overwriting an existing path. Execution still requires open().
    pub fn create(path: &Path) -> Result<()> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        drop(file);
        let db = Self::open(path, OpenMode::ReadWrite)?;
        db.connection.execute_batch("PRAGMA user_version = 0")?;
        Ok(())
    }

    /// Runs exactly one statement. The token must be fresh for each request.
    /// SQLite's parser rejects trailing statements before stepping the first statement.
    /// Cancellation is best effort, not an undo operation: completed writes can persist.
    pub fn execute(&self, sql: &str, cancelled: Arc<AtomicBool>) -> Result<QueryResult> {
        if cancelled.load(Ordering::Relaxed) {
            bail!("query cancelled");
        }
        let token = cancelled.clone();
        self.connection
            .progress_handler(1_000, Some(move || token.load(Ordering::Relaxed)))?;
        let result = self.execute_inner(sql, &cancelled);
        self.connection.progress_handler(0, None::<fn() -> bool>)?;
        result
    }

    fn execute_inner(&self, sql: &str, cancelled: &AtomicBool) -> Result<QueryResult> {
        let start = Instant::now();
        if sql.contains('\0') {
            bail!("SQL contains a NUL byte");
        }
        // Connection::prepare recursively prepares the entire tail in rusqlite 0.39.
        // A pasted script can overflow the worker stack before it is rejected. Batch
        // uses SQLite's parser iteratively; inspect at most two statements, step neither.
        let mut batch = Batch::new(&self.connection, sql);
        let mut statement = batch.next()?.context("enter a SQL statement")?;
        if batch.next()?.is_some() {
            bail!("only one SQL statement may run at a time");
        }
        if statement.parameter_count() > 0 {
            bail!("query parameters are not supported yet");
        }
        let readonly = statement.readonly();
        let columns: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let count = columns.len();
        let before = self.connection.total_changes();
        let mut cursor = statement.query([])?;
        let mut rows = Vec::new();
        let mut bytes = columns.iter().map(String::len).sum::<usize>();
        let mut truncated = false;
        while let Some(row) = cursor.next()? {
            if cancelled.load(Ordering::Relaxed) {
                bail!("query cancelled");
            }
            if rows.len() >= MAX_ROWS || truncated {
                truncated = true;
                if readonly {
                    break;
                }
                // Drain RETURNING to completion: never report successful partial execution.
                continue;
            }
            let cells = (0..count)
                .map(|i| row.get_ref(i).map(Cell::from_value))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let size = cells.iter().map(Cell::size).sum::<usize>();
            if bytes + size > MAX_RESULT_BYTES {
                truncated = true;
                if readonly {
                    break;
                }
            } else {
                bytes += size;
                rows.push(cells);
            }
        }
        drop(cursor);
        drop(statement);
        Ok(QueryResult {
            columns,
            rows,
            truncated,
            affected_rows: self.connection.total_changes() - before,
            elapsed: start.elapsed(),
        })
    }
}
