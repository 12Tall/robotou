//! What the agent reads from the SQL pane: `sql_query` (one read-only statement on the active
//! connection, answered as a Markdown table) and `@sql` (the console under the cursor).
//!
//! `sql_query` goes through the connection's worker like a console query, so the single-cursor
//! rule holds: while a console statement or a save is in flight the call is answered "busy, try
//! again". An open grid cursor on the connection is closed first, as running a statement does; the
//! grid keeps its rows and says it was truncated. Rows are read a page at a time and counted up to
//! [`COUNT_CAP`], so "N more rows" is exact up to that count.

use robotou_core::{Ctx, SqlSnapshot};
use serde_json::Value as Json;

use super::conn::Pending;
use super::SqlPane;
use crate::db::ColumnMeta;
use crate::export;
use crate::sqlsplit::{self, Kind};
use crate::value::Value;
use crate::worker::{DbReply, JobKind, QueryHandle, PAGE_SIZE};

/// Rows beyond the returned ones that are counted, to say how many more there are.
pub const COUNT_CAP: usize = 10_000;
/// Rows of the last result that `@sql` attaches.
pub const SNAPSHOT_ROWS: usize = 50;
/// Rows `sql_query` returns when the call does not say.
pub const DEFAULT_ROWS: usize = 50;
/// The most rows `sql_query` returns.
pub const MAX_ROWS: usize = 500;

/// Pragmas the agent may run: introspection only. Other pragmas can change the connection's
/// state (`foreign_keys`, `query_only`, `writable_schema`, …) without writing to the file, so
/// SQLite still calls them read-only.
const AGENT_PRAGMAS: &[&str] = &[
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

/// True unless `sql` is a pragma outside `AGENT_PRAGMAS`.
pub fn agent_pragma_allowed(sql: &str) -> bool {
    let rest = sql.trim_start();
    let Some(head) = rest.get(..6) else {
        return true;
    };
    if !head.eq_ignore_ascii_case("pragma") {
        return true;
    }
    let name: String = rest[6..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .collect();
    // `main.table_info` names a schema first.
    let name = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    AGENT_PRAGMAS.contains(&name.as_str())
}

/// A `sql_query` call in progress.
#[derive(Debug)]
pub struct AgentQuery {
    /// The chat the call belongs to.
    pub chat_id: u64,
    /// The call id the answer goes back with.
    pub call_id: String,
    /// Rows to return.
    pub max_rows: usize,
    /// Columns of the result, once known.
    pub columns: Vec<ColumnMeta>,
    /// The first `max_rows` rows.
    pub rows: Vec<Vec<Value>>,
    /// Rows read beyond `max_rows`.
    pub extra: usize,
    /// The open cursor, while rows remain.
    pub handle: Option<QueryHandle>,
}

/// The answer of a finished `sql_query` call, delivered to the agent from `tick_ctx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAnswer {
    pub chat_id: u64,
    pub call_id: String,
    pub ok: bool,
    pub content: String,
}

/// The message for a statement `sql_query` refuses.
pub const REFUSED_WRITE: &str =
    "sql_query only runs read-only statements; ask the user to run writes";

impl SqlPane {
    /// Runs a `sql_query` call. `args[0]` is JSON: `chat_id`, `call_id`, `sql`, `max_rows`.
    /// Refusals and busy answers are queued at once; a query is answered when its rows are read.
    pub(super) fn agent_query(&mut self, args: &[String]) {
        self.ensure_loaded();
        let request: Json = args
            .first()
            .and_then(|a| serde_json::from_str(a).ok())
            .unwrap_or(Json::Null);
        let chat_id = request["chat_id"].as_u64().unwrap_or(0);
        let call_id = request["call_id"].as_str().unwrap_or_default().to_string();
        let max_rows = request["max_rows"]
            .as_u64()
            .map_or(DEFAULT_ROWS, |n| (n as usize).clamp(1, MAX_ROWS));
        let sql = request["sql"].as_str().unwrap_or_default().to_string();
        let stmts = sqlsplit::split(&sql);
        if stmts.len() != 1 {
            self.refuse_agent(
                chat_id,
                &call_id,
                format!(
                    "sql_query runs one statement at a time (got {})",
                    stmts.len()
                ),
            );
            return;
        }
        if sqlsplit::classify(&stmts[0]) != Kind::Read || !agent_pragma_allowed(&stmts[0].text) {
            self.refuse_agent(chat_id, &call_id, REFUSED_WRITE.to_string());
            return;
        }
        let Some(ci) = self.active_conn() else {
            self.refuse_agent(
                chat_id,
                &call_id,
                "no SQL connection: open one with /connect or /demo".to_string(),
            );
            return;
        };
        let name = self.conns[ci].entry.name.clone();
        let busy = self.conns[ci].pending.values().any(|p| {
            matches!(
                p,
                Pending::Run { .. }
                    | Pending::Batch { .. }
                    | Pending::Save { .. }
                    | Pending::Agent { .. }
                    | Pending::Fetch { .. }
            )
        }) || self
            .consoles
            .iter()
            .any(|c| c.conn == name && c.busy.is_some());
        if busy {
            self.refuse_agent(
                chat_id,
                &call_id,
                "busy, try again: a query of the SQL pane is still running".to_string(),
            );
            return;
        }
        self.close_cursor(ci);
        let query = self.new_id();
        self.agent_queries.insert(
            query,
            AgentQuery {
                chat_id,
                call_id: call_id.clone(),
                max_rows,
                columns: Vec::new(),
                rows: Vec::new(),
                extra: 0,
                handle: None,
            },
        );
        let sent = self.send(
            ci,
            JobKind::RunReadOnly {
                sql: stmts[0].text.clone(),
                fetch: max_rows + 1,
            },
            Pending::Agent { query },
        );
        if sent.is_none() {
            self.agent_queries.remove(&query);
            self.refuse_agent(chat_id, &call_id, "the database worker stopped".to_string());
        }
    }

    /// Queues a refusal of a `sql_query` call.
    fn refuse_agent(&mut self, chat_id: u64, call_id: &str, content: String) {
        self.agent_answers.push(AgentAnswer {
            chat_id,
            call_id: call_id.to_string(),
            ok: false,
            content,
        });
    }

    /// An answer to a `sql_query` job: the first page opens the rows, later pages count them.
    pub(super) fn on_agent(&mut self, ci: usize, query: u64, result: Result<DbReply, String>) {
        match result {
            Ok(DbReply::Rows { handle, page }) => {
                let done = page.done;
                if let Some(q) = self.agent_queries.get_mut(&query) {
                    q.columns = page.columns;
                    absorb(q, page.rows);
                    q.handle = (!done).then_some(handle);
                }
                self.conns[ci].open_query = (!done).then_some(handle);
                self.agent_step(ci, query, done);
            }
            Ok(DbReply::Page(page)) => {
                let done = page.done;
                if let Some(q) = self.agent_queries.get_mut(&query) {
                    absorb(q, page.rows);
                    if done {
                        q.handle = None;
                    }
                }
                if done {
                    self.conns[ci].open_query = None;
                }
                self.agent_step(ci, query, done);
            }
            Ok(_) => {}
            Err(message) => {
                self.conns[ci].open_query = None;
                self.finish_agent(query, Some(message));
            }
        }
    }

    /// Reads on, or closes the cursor and answers when the rows are read or counted enough.
    fn agent_step(&mut self, ci: usize, query: u64, done: bool) {
        let Some(q) = self.agent_queries.get(&query) else {
            return;
        };
        let (extra, handle) = (q.extra, q.handle);
        if !done && extra < COUNT_CAP {
            if let Some(handle) = handle {
                self.send(
                    ci,
                    JobKind::FetchMore {
                        handle,
                        n: PAGE_SIZE,
                    },
                    Pending::Agent { query },
                );
                return;
            }
        }
        if let (false, Some(handle)) = (done, handle) {
            self.send(ci, JobKind::Close { handle }, Pending::Silent);
            self.conns[ci].open_query = None;
        }
        self.finish_agent(query, None);
    }

    /// Answers a `sql_query` call: the table with its rows, or the error. `error` None means the
    /// call succeeded.
    pub(super) fn finish_agent(&mut self, query: u64, error: Option<String>) {
        let Some(q) = self.agent_queries.remove(&query) else {
            return;
        };
        let answer = match error {
            Some(content) => AgentAnswer {
                chat_id: q.chat_id,
                call_id: q.call_id,
                ok: false,
                content,
            },
            None => {
                let mut content = export::to_markdown(&q.columns, &q.rows);
                if q.extra > 0 {
                    let plus = if q.extra >= COUNT_CAP { "+" } else { "" };
                    content.push_str(&format!("\n\n{}{plus} more rows not shown", q.extra));
                }
                AgentAnswer {
                    chat_id: q.chat_id,
                    call_id: q.call_id,
                    ok: true,
                    content,
                }
            }
        };
        self.agent_answers.push(answer);
    }

    /// The answers of finished `sql_query` calls, oldest first.
    pub(super) fn take_agent_answers(&mut self) -> Vec<AgentAnswer> {
        std::mem::take(&mut self.agent_answers)
    }

    /// `@sql`: the statement under the cursor of the active console and the first rows of its
    /// last result. `None` when the active console has no connection.
    pub(super) fn sql_console_snapshot(&self) -> Option<SqlSnapshot> {
        let console = &self.consoles[self.active];
        if console.conn.is_empty() {
            return None;
        }
        let statement = console
            .statement_text()
            .unwrap_or_else(|| console.editor.rope.to_string().trim().to_string());
        let (rows, markdown) = match console.last_grid() {
            Some(grid) => {
                let n = grid.rows.len().min(SNAPSHOT_ROWS);
                (n, export::to_markdown(&grid.columns, &grid.rows[..n]))
            }
            None => (0, String::new()),
        };
        Some(SqlSnapshot {
            conn: console.conn.clone(),
            statement,
            rows,
            markdown,
        })
    }

    /// Esc menu `e`: prefills the agent's message with a request for a query on the active
    /// connection, naming its tables.
    pub(super) fn ask_agent_for_query(&mut self, ctx: &mut Ctx) {
        let Some(ci) = self.active_conn() else {
            ctx.notify("no SQL connection: /connect or /demo first");
            return;
        };
        let name = self.conns[ci].entry.name.clone();
        let tables = match self.conns[ci].schema.as_ref() {
            Some(schema) => schema
                .tables
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>()
                .join(", "),
            None => "(the schema is still loading)".to_string(),
        };
        ctx.run(
            "agent.prefill",
            vec![format!(
                "Write a SQL query for the `{name}` database (tables: {tables}): "
            )],
        );
    }
}

/// Adds rows to a query: the first `max_rows` are kept, the rest are counted.
fn absorb(q: &mut AgentQuery, rows: Vec<Vec<Value>>) {
    for row in rows {
        if q.rows.len() < q.max_rows {
            q.rows.push(row);
        } else {
            q.extra += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::agent_pragma_allowed;

    #[test]
    fn only_introspection_pragmas_are_allowed_for_the_agent() {
        assert!(agent_pragma_allowed("SELECT 1"));
        assert!(agent_pragma_allowed("PRAGMA table_info(users)"));
        assert!(agent_pragma_allowed("pragma main.index_list('users')"));
        assert!(!agent_pragma_allowed("PRAGMA writable_schema(1)"));
        assert!(!agent_pragma_allowed("PRAGMA foreign_keys"));
        assert!(!agent_pragma_allowed("  PRAGMA query_only(0)"));
    }
}
