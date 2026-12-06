use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use robotou_core::t;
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

/// The answer to a statement [`Database::execute_read_only`] refuses.
pub const REFUSED_WRITE: &str =
    "sql_query only runs read-only statements; ask the user to run writes";

/// A value typed for a statement's parameter (`?`, `?1`, `:name`, `@name`, `$name`).
#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

impl Param {
    /// What was typed: `null` (any case) is NULL; a number is a number; text in single quotes
    /// is that text (`'42'` is the text 42, `''` doubles a quote); anything else is the text as
    /// typed.
    pub fn parse(typed: &str) -> Param {
        let trimmed = typed.trim();
        if trimmed.eq_ignore_ascii_case("null") {
            return Param::Null;
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return Param::Integer(n);
        }
        let numeric = !trimmed.is_empty()
            && trimmed.chars().any(|c| c.is_ascii_digit())
            && trimmed
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'));
        if let Some(x) = trimmed
            .parse::<f64>()
            .ok()
            .filter(|x| numeric && x.is_finite())
        {
            return Param::Real(x);
        }
        if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
            return Param::Text(trimmed[1..trimmed.len() - 1].replace("''", "'"));
        }
        Param::Text(typed.to_string())
    }
}

impl rusqlite::ToSql for Param {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, Value};
        Ok(ToSqlOutput::Owned(match self {
            Param::Null => Value::Null,
            Param::Integer(n) => Value::Integer(*n),
            Param::Real(x) => Value::Real(*x),
            Param::Text(t) => Value::Text(t.clone()),
        }))
    }
}

/// The error of a statement run without values for its parameters: their names, in order
/// (`?1`, `?2` for unnamed ones). The caller asks for the values and runs it again with them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsParameters(pub Vec<String>);

impl std::fmt::Display for NeedsParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the statement needs values for {}", self.0.join(", "))
    }
}

impl std::error::Error for NeedsParameters {}

/// Pragmas a read-only caller (the agent) may run: introspection only. Other pragmas can change
/// the connection (`foreign_keys`, `writable_schema`, …) without writing to the file, so SQLite
/// still calls them read-only. (Ported from draft PR #8, `archive/pr8-sql`.)
const INTROSPECTION_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "database_list",
    "collation_list",
    "function_list",
    "compile_options",
];

/// `sql` without the whitespace and comments (`-- …` and `/* … */`) it starts with.
pub(crate) fn skip_leading_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            sql = rest.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(rest) = sql.strip_prefix("/*") {
            sql = rest.split_once("*/").map_or("", |(_, after)| after);
        } else {
            return sql;
        }
    }
}

/// True unless `sql` changes the connection without writing, which SQLite still calls
/// read-only: transaction control (`BEGIN`, `COMMIT`, `SAVEPOINT`, …), which would leave the
/// user's connection in a transaction, and a `PRAGMA` outside [`INTROSPECTION_PRAGMAS`].
fn introspection_only(sql: &str) -> bool {
    let rest = skip_leading_comments(sql);
    let first: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_lowercase();
    if matches!(
        first.as_str(),
        "begin" | "commit" | "end" | "rollback" | "savepoint" | "release"
    ) {
        return false;
    }
    if first != "pragma" {
        return true;
    }
    let name: String = rest[6..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .collect();
    // `main.table_info` names a schema first.
    let name = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    INTROSPECTION_PRAGMAS.contains(&name.as_str())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    #[default]
    ReadOnly,
    ReadWrite,
}

/// Display values retain SQLite types; NULL is never confused with an empty string.
#[derive(Debug, Clone, PartialEq)]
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
            bail!(
                "{}",
                t!(
                    "database is not an existing file: {path}",
                    path = path.display()
                )
            );
        }
        let flags = match mode {
            OpenMode::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
            OpenMode::ReadWrite => OpenFlags::SQLITE_OPEN_READ_WRITE,
        } | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(path, flags)
            .with_context(|| t!("cannot open database {path}", path = path.display()))?;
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

    /// True while a transaction is open: one the user began (`BEGIN`, `SAVEPOINT`) and has
    /// not committed or rolled back. SQLite ends it by itself on some errors, an interrupt
    /// among them, so ask after every statement.
    pub fn in_transaction(&self) -> bool {
        !self.connection.is_autocommit()
    }

    /// Runs exactly one statement. The token must be fresh for each request.
    /// SQLite's parser rejects trailing statements before stepping the first statement.
    /// Cancellation is best effort, not an undo operation: completed writes can persist.
    pub fn execute(&self, sql: &str, cancelled: Arc<AtomicBool>) -> Result<QueryResult> {
        self.run(sql, None, cancelled, MAX_ROWS, false)
    }

    /// Like [`Database::execute`], with `params` bound to the statement's parameters in order.
    /// `None` for a statement that has some fails with [`NeedsParameters`]; a wrong number of
    /// values fails too.
    pub fn execute_with(
        &self,
        sql: &str,
        params: Option<&[Param]>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<QueryResult> {
        self.run(sql, params, cancelled, MAX_ROWS, false)
    }

    /// Runs one statement only if it cannot change anything: SQLite must call it read-only
    /// (`sqlite3_stmt_readonly`) and a `PRAGMA` must be an introspection one. Keeps at most
    /// `max_rows` rows (and [`MAX_ROWS`] at most). For callers that must never write, such as the
    /// agent, whatever mode the connection is in.
    pub fn execute_read_only(
        &self,
        sql: &str,
        max_rows: usize,
        cancelled: Arc<AtomicBool>,
    ) -> Result<QueryResult> {
        self.run(sql, Some(&[]), cancelled, max_rows.clamp(1, MAX_ROWS), true)
    }

    fn run(
        &self,
        sql: &str,
        params: Option<&[Param]>,
        cancelled: Arc<AtomicBool>,
        limit: usize,
        read_only: bool,
    ) -> Result<QueryResult> {
        if cancelled.load(Ordering::Relaxed) {
            bail!("query cancelled");
        }
        let token = cancelled.clone();
        self.connection
            .progress_handler(1_000, Some(move || token.load(Ordering::Relaxed)))?;
        let result = self.execute_inner(sql, params, &cancelled, limit, read_only);
        self.connection.progress_handler(0, None::<fn() -> bool>)?;
        result
    }

    fn execute_inner(
        &self,
        sql: &str,
        params: Option<&[Param]>,
        cancelled: &AtomicBool,
        limit: usize,
        read_only: bool,
    ) -> Result<QueryResult> {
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
        let count = statement.parameter_count();
        match params {
            // The read-only caller (the agent) gives none: it cannot be asked for values.
            _ if count > 0 && read_only => bail!("query parameters are not supported here"),
            None if count > 0 => {
                let names = (1..=count)
                    .map(|i| {
                        statement
                            .parameter_name(i)
                            .map_or_else(|| format!("?{i}"), str::to_owned)
                    })
                    .collect();
                return Err(NeedsParameters(names).into());
            }
            Some(values) if values.len() != count => {
                bail!(
                    "the statement has {count} parameter(s), {} value(s) given",
                    values.len()
                )
            }
            Some(values) => {
                for (i, value) in values.iter().enumerate() {
                    statement.raw_bind_parameter(i + 1, value)?;
                }
            }
            None => {}
        }
        let readonly = statement.readonly();
        if read_only && (!readonly || !introspection_only(sql)) {
            bail!(REFUSED_WRITE);
        }
        let columns: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let count = columns.len();
        let before = self.connection.total_changes();
        let mut cursor = statement.raw_query();
        let mut rows = Vec::new();
        let mut bytes = columns.iter().map(String::len).sum::<usize>();
        let mut truncated = false;
        while let Some(row) = cursor.next()? {
            if cancelled.load(Ordering::Relaxed) {
                bail!("query cancelled");
            }
            if rows.len() >= limit || truncated {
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
