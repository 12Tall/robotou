//! The SQL pane of the sql tab: a connections tree on the left, query consoles on the right.
//! Each console has a query editor, result tabs with a grid, and shares the pane's SQL log.
//! Connections run on worker threads (see `conn`); the pane sends jobs and polls their answers
//! from `tick`. Keys live in `keys`, mouse in `mouse`, drawing in `draw`.

mod agent_sql;
mod cells;
mod complete;
mod conn;
mod console;
mod dataview;
mod draw;
mod errors;
mod grid;
pub mod highlight;
mod history;
mod keys;
mod mouse;
mod save;
mod structure;
mod tree;
mod views;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_step3;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{KeyEvent, MouseEvent};
use ratatui::layout::Rect;
use robotou_core::{Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind, SqlSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::connections::{self, ConnectionsFile, DatabaseEntry, Location};
use crate::db::{DbError, Dialect};
use crate::demo;
use crate::edits::editable;
use crate::export;
use crate::sqlsplit::{self, Kind};
use crate::worker::{BatchSummary, DbReply, JobKind, PAGE_SIZE};
use agent_sql::AgentQuery;
use conn::{Conn, Pending, State};
use console::{Body, Console, Line, Prompt, ResultTab, Work};
use errors::error_token;
use grid::Grid;
use tree::Node;

/// Where the pane keeps its files. The app uses the system folders; tests point them at a temp
/// dir so that nothing real is read or written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Paths {
    /// `connections.toml`.
    pub connections: Option<PathBuf>,
    /// The data folder: the demo database and the history.
    pub data_dir: Option<PathBuf>,
}

impl Paths {
    /// The system folders (`~/.config/robotou`, the platform data folder).
    pub fn system() -> Paths {
        Paths {
            connections: connections::connections_path(),
            data_dir: directories::ProjectDirs::from("", "", "robotou")
                .map(|dirs| dirs.data_dir().to_path_buf()),
        }
    }

    fn demo_file(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|dir| dir.join(demo::DEMO_FILE))
    }
}

/// Where times come from. `Fixed` makes the log deterministic for snapshots: the time of day
/// is fixed and durations read 0 ms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// The wall clock (UTC time of day).
    System,
    /// Seconds since midnight, and durations of 0.
    Fixed(u32),
}

/// Which part of the pane has the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The connections tree.
    Tree,
    /// The query editor of the active console.
    #[default]
    Editor,
    /// The result grid of the active console.
    Grid,
    /// The filter bar of a data view.
    Filter,
}

/// What a clickable part of the pane does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Previous page of a data view.
    Prev,
    /// Next page of a data view.
    Next,
    /// Next page size of a data view.
    Size,
    /// Back to the table view of a data view with a custom query.
    Restore,
    /// The filter bar: focus it.
    Filter,
    /// Sort by the grid column with this index.
    Sort(usize),
}

/// A clickable part of the last render, in screen cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Button {
    pub rect: Rect,
    pub action: Action,
}

/// A popup over the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Popup {
    /// Search the history of the active console's connection.
    History { query: String, selected: usize },
    /// The full value of a cell.
    Cell { title: String, text: String },
    /// The statements that a save will run; Enter runs them, Esc cancels.
    Save {
        console: u64,
        tab: u64,
        table: String,
        statements: Vec<String>,
        scroll: usize,
    },
}

/// Export formats of the copy keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
    Markdown,
    Inserts,
}

/// One statement in the SQL log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub time: String,
    pub ms: u64,
    pub detail: String,
    pub sql: String,
    pub error: bool,
}

/// Rectangles of the last render, in screen cells of the pane's area.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Regions {
    pub tree: Rect,
    pub console_strip: Rect,
    pub toolbar: Option<Rect>,
    pub editor: Rect,
    pub result_strip: Rect,
    /// The filter bar of a data view.
    pub filter: Option<Rect>,
    pub grid: Rect,
    pub prompt: Option<Rect>,
    pub log: Rect,
    /// Where the `[Commit]` and `[Rollback]` buttons are drawn, as column ranges of the toolbar.
    pub commit: (u16, u16),
    pub rollback: (u16, u16),
}

/// The saved form of the pane. Results are not kept; the text, cursor and tree state are.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    consoles: Vec<SavedConsole>,
    active: usize,
    expanded: Vec<String>,
    tables: Vec<(String, String)>,
    /// Connections opened with `/connect` and not saved to `connections.toml`.
    open: Vec<DatabaseEntry>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedConsole {
    conn: String,
    text: String,
    cursor: (usize, usize),
}

/// The SQL pane.
pub struct SqlPane {
    paths: Paths,
    clock: Clock,
    loaded: bool,
    conns: Vec<Conn>,
    consoles: Vec<Console>,
    active: usize,
    next_id: u64,
    focus: Focus,
    tree_cursor: usize,
    tree_top: usize,
    expanded: BTreeSet<String>,
    open_tables: BTreeSet<(String, String)>,
    log: Vec<LogEntry>,
    log_open: bool,
    popup: Option<Popup>,
    regions: Regions,
    origin: (u16, u16),
    copies: Option<Arc<Mutex<Vec<String>>>>,
    /// Connections from a saved session that are added after the connections file is read.
    restore: Vec<DatabaseEntry>,
    /// Consoles to run again after a save, in order: (console id, statement).
    reruns: VecDeque<(u64, String)>,
    /// `sql_query` calls of the agent in progress, by query id.
    agent_queries: BTreeMap<u64, AgentQuery>,
    /// Answers of finished `sql_query` calls, delivered from `tick_ctx`.
    agent_answers: Vec<agent_sql::AgentAnswer>,
    /// The last tree click: row index and time, for double-clicks.
    last_click: Option<(usize, Instant)>,
    /// Clickable parts of the last render.
    buttons: Vec<Button>,
}

/// Statements kept in the log.
const LOG_MAX: usize = 1000;
/// Lines of the log shown when it is expanded.
pub const LOG_LINES: usize = 12;

impl Default for SqlPane {
    fn default() -> Self {
        Self::new()
    }
}

impl SqlPane {
    /// An empty pane on the system folders. Nothing is read until the pane is first drawn.
    pub fn new() -> SqlPane {
        Self::from_state(&Json::Null)
    }

    /// A pane rebuilt from its saved state, on the system folders.
    pub fn from_state(state: &Json) -> SqlPane {
        let saved: Saved = serde_json::from_value(state.clone()).unwrap_or_default();
        let mut consoles = Vec::new();
        let mut next_id = 1;
        for item in saved.consoles {
            let mut console = Console::new(next_id, &item.conn, &item.text, item.cursor);
            console.note = Some(Line {
                text: "results are not kept between sessions; run the statement again".into(),
                error: false,
            });
            consoles.push(console);
            next_id += 1;
        }
        if consoles.is_empty() {
            consoles.push(Console::new(next_id, "", "", (0, 0)));
            next_id += 1;
        }
        let active = saved.active.min(consoles.len() - 1);
        SqlPane {
            paths: Paths::system(),
            clock: Clock::System,
            loaded: false,
            conns: Vec::new(),
            consoles,
            active,
            next_id,
            focus: Focus::Editor,
            tree_cursor: 0,
            tree_top: 0,
            expanded: saved.expanded.into_iter().collect(),
            open_tables: saved.tables.into_iter().collect(),
            log: Vec::new(),
            log_open: false,
            popup: None,
            regions: Regions::default(),
            origin: (0, 0),
            copies: None,
            restore: saved.open,
            reruns: VecDeque::new(),
            agent_queries: BTreeMap::new(),
            agent_answers: Vec::new(),
            last_click: None,
            buttons: Vec::new(),
        }
    }

    /// Uses `paths` instead of the system folders. Connections are read again on first use.
    pub fn with_paths(mut self, paths: Paths) -> SqlPane {
        self.paths = paths;
        self.loaded = false;
        self.conns.clear();
        self
    }

    /// Uses `clock` for the log.
    pub fn with_clock(mut self, clock: Clock) -> SqlPane {
        self.clock = clock;
        self
    }

    /// Makes copies go to the returned list instead of the system clipboard (tests).
    pub fn record_copies(&mut self) -> Arc<Mutex<Vec<String>>> {
        let list = Arc::new(Mutex::new(Vec::new()));
        self.copies = Some(Arc::clone(&list));
        list
    }

    /// Reads the connections file and the history of every connection, once.
    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if let Some(path) = self.paths.connections.clone() {
            match connections::load(&path) {
                Ok(file) => {
                    for entry in file.databases {
                        self.add_conn(entry, true);
                    }
                }
                Err(err) => self.report_error(format!("{err:#}")),
            }
        }
        for entry in std::mem::take(&mut self.restore) {
            if !self.conns.iter().any(|c| c.entry.url == entry.url) {
                let name = self.unique_name(&entry.name);
                self.add_conn(DatabaseEntry { name, ..entry }, false);
            }
        }
    }

    /// Adds a connection with the history saved for its name.
    fn add_conn(&mut self, entry: DatabaseEntry, saved: bool) {
        let history = self.load_history(&entry.name);
        self.conns.push(Conn::new(entry, history, saved));
    }

    fn load_history(&self, name: &str) -> Vec<String> {
        self.paths
            .data_dir
            .as_ref()
            .and_then(|dir| history::load_all(&dir.join(history::FILE_NAME)).remove(name))
            .unwrap_or_default()
    }

    fn report_error(&mut self, message: String) {
        self.consoles[self.active].note = Some(Line {
            text: message,
            error: true,
        });
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn conn_index(&self, name: &str) -> Option<usize> {
        self.conns.iter().position(|c| c.entry.name == name)
    }

    fn console_index(&self, id: u64) -> Option<usize> {
        self.consoles.iter().position(|c| c.id == id)
    }

    /// The connection of the active console, by index.
    fn active_conn(&self) -> Option<usize> {
        self.conn_index(&self.consoles[self.active].conn)
    }

    fn active_console(&mut self) -> &mut Console {
        let index = self.active;
        &mut self.consoles[index]
    }

    /// A name no connection has yet: `base`, then `base-2`, `base-3` …
    fn unique_name(&self, base: &str) -> String {
        let taken = |name: &str| self.conns.iter().any(|c| c.entry.name == name);
        if !taken(base) {
            return base.to_string();
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|name| !taken(name))
            .unwrap_or_default()
    }

    /// Adds or finds the connection for `url` and makes it the connection of the active console.
    /// With `save`, the connection is written to `connections.toml`; otherwise it lasts for the
    /// session. Returns its name.
    pub fn connect_url(
        &mut self,
        url: &str,
        name: Option<&str>,
        save: bool,
    ) -> Result<String, String> {
        self.ensure_loaded();
        let location = connections::parse_url(url).map_err(|e| format!("{e:#}"))?;
        let stored_url = match &location {
            Location::File(path) if !path.is_absolute() => {
                let absolute = std::env::current_dir()
                    .map(|dir| dir.join(path))
                    .unwrap_or_else(|_| path.clone());
                connections::file_url(&absolute)
            }
            Location::File(path) => connections::file_url(path),
            Location::Memory => url.trim().to_string(),
        };
        let index = match self
            .conns
            .iter()
            .position(|c| c.entry.url == stored_url || c.location.as_ref() == Some(&location))
        {
            Some(index) => {
                if save && !self.conns[index].saved {
                    self.conns[index].saved = true;
                    self.save_connections();
                }
                index
            }
            None => {
                let base = name.map(str::to_string).unwrap_or_else(|| match &location {
                    Location::File(path) => path
                        .file_stem()
                        .map_or("database".to_string(), |s| s.to_string_lossy().into_owned()),
                    Location::Memory => "memory".to_string(),
                });
                let entry = DatabaseEntry {
                    name: self.unique_name(&base),
                    url: stored_url,
                    read_only: false,
                    color: None,
                };
                self.add_conn(entry, save);
                if save {
                    self.save_connections();
                }
                self.conns.len() - 1
            }
        };
        let name = self.conns[index].entry.name.clone();
        self.active_console().conn = name.clone();
        self.expanded.insert(name.clone());
        self.start(index);
        Ok(name)
    }

    /// Whether the connection called `name` is written to `connections.toml`.
    pub fn is_saved(&self, name: &str) -> bool {
        self.conn_index(name).is_some_and(|ci| self.conns[ci].saved)
    }

    /// Creates the demo database when it is missing and connects to it as `demo`.
    pub fn connect_demo(&mut self) -> Result<String, String> {
        let path = self
            .paths
            .demo_file()
            .ok_or_else(|| "no data folder for the demo database".to_string())?;
        if !path.exists() {
            demo::create_demo(&path).map_err(|e| format!("{e:#}"))?;
        }
        let url = connections::file_url(&path);
        self.connect_url(&url, Some("demo"), true)
    }

    /// Writes the saved connections back to `connections.toml`.
    fn save_connections(&mut self) {
        let Some(path) = self.paths.connections.clone() else {
            return;
        };
        let file = ConnectionsFile {
            databases: self
                .conns
                .iter()
                .filter(|c| c.saved)
                .map(|c| c.entry.clone())
                .collect(),
        };
        if let Err(err) = connections::save(&path, &file) {
            self.report_error(format!("{err:#}"));
        }
    }

    /// Starts the worker of connection `ci` if it is not running yet.
    fn start(&mut self, ci: usize) {
        let conn = &mut self.conns[ci];
        if !conn.ensure_worker() {
            conn.state = State::Failed("the URL does not describe a database".into());
        }
    }

    /// Sends a job to connection `ci`. Returns the job id, or `None` (and marks the connection
    /// failed) when the worker is gone.
    fn send(&mut self, ci: usize, kind: JobKind, pending: Pending) -> Option<u64> {
        self.start(ci);
        let conn = &mut self.conns[ci];
        let id = conn.worker.as_mut()?.send(kind);
        match id {
            Some(id) => {
                conn.pending.insert(id, pending);
                Some(id)
            }
            None => {
                conn.worker = None;
                conn.state = State::Failed("the database worker stopped".into());
                None
            }
        }
    }

    /// Reads the schema of connection `ci` unless a read is on its way or it is not open.
    fn request_schema(&mut self, ci: usize) {
        let conn = &self.conns[ci];
        if conn.schema_busy || !matches!(conn.state, State::Ready { .. }) {
            return;
        }
        self.conns[ci].schema_busy = true;
        if self.send(ci, JobKind::Schema, Pending::Schema).is_none() {
            self.conns[ci].schema_busy = false;
        }
    }

    /// Closes the query that the worker holds open for connection `ci`. The grids that read it
    /// keep their rows and are marked truncated.
    fn close_cursor(&mut self, ci: usize) {
        let Some(handle) = self.conns[ci].open_query.take() else {
            return;
        };
        let name = self.conns[ci].entry.name.clone();
        for console in self.consoles.iter_mut().filter(|c| c.conn == name) {
            for tab in &mut console.results {
                if let Body::Grid(grid) = &mut tab.body {
                    if grid.handle == Some(handle) {
                        grid.handle = None;
                        grid.fetching = false;
                        grid.truncated = !grid.done;
                    }
                }
            }
        }
        self.send(ci, JobKind::Close { handle }, Pending::Close);
    }

    /// Time since `started` in milliseconds; 0 with a fixed clock.
    fn elapsed_ms(&self, started: Instant) -> u64 {
        match self.clock {
            Clock::System => u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            Clock::Fixed(_) => 0,
        }
    }

    fn clock_time(&self) -> String {
        let secs = match self.clock {
            Clock::Fixed(secs) => secs,
            Clock::System => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| (d.as_secs() % 86_400) as u32),
        };
        format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    }

    fn log_entry(&mut self, sql: &str, ms: u64, detail: String, error: bool) {
        let time = self.clock_time();
        self.log.push(LogEntry {
            time,
            ms,
            detail,
            sql: sql.split_whitespace().collect::<Vec<_>>().join(" "),
            error,
        });
        let excess = self.log.len().saturating_sub(LOG_MAX);
        self.log.drain(..excess);
    }

    /// Runs the statement under the cursor of the active console.
    fn run_current(&mut self, ctx: &mut Ctx) {
        match self.active_console().statement_at_cursor() {
            Some(sql) => self.start_work(Work::Statement(sql), false, ctx),
            None => ctx.notify("no statement under the cursor"),
        }
    }

    /// Runs every statement of the active console.
    fn run_all(&mut self, ctx: &mut Ctx) {
        let text = self.active_console().editor.rope.to_string();
        if text.trim().is_empty() {
            ctx.notify("the editor is empty");
            return;
        }
        self.start_work(Work::Batch(text), false, ctx);
    }

    /// Checks and sends a run of the active console.
    fn start_work(&mut self, work: Work, confirmed: bool, ctx: &mut Ctx) {
        let ai = self.active;
        self.start_work_at(ai, work, confirmed, ctx);
    }

    /// Sets the message of console `ai`.
    fn note_at(&mut self, ai: usize, text: impl Into<String>, error: bool) {
        self.consoles[ai].note = Some(Line {
            text: text.into(),
            error,
        });
    }

    /// Checks and sends a run of console `ai`. Writes on a read-only connection are refused here;
    /// an unbounded write asks for `yes` first, unless `confirmed`. Nothing runs while another
    /// console of the same connection waits for the worker.
    fn start_work_at(&mut self, ai: usize, work: Work, confirmed: bool, ctx: &mut Ctx) {
        if self.consoles[ai].busy.is_some() {
            ctx.notify("still running; Esc interrupts");
            return;
        }
        let name = self.consoles[ai].conn.clone();
        let conn = self.conn_index(&name);
        let other_busy = conn.is_some_and(|ci| {
            self.conns[ci].pending.values().any(|p| {
                matches!(
                    p,
                    Pending::Run { .. }
                        | Pending::Batch { .. }
                        | Pending::Save { .. }
                        | Pending::Agent { .. }
                )
            })
        });
        if other_busy {
            ctx.notify("another console on this connection is still running");
            return;
        }
        let Some(ci) = conn else {
            let message = if name.is_empty() {
                "no connection: /connect <url or path>, or /demo".to_string()
            } else {
                format!("no connection named {name}")
            };
            self.note_at(ai, message, true);
            return;
        };
        let (text, batch) = match &work {
            Work::Statement(sql) => (sql.clone(), false),
            Work::Batch(sql) => (sql.clone(), true),
        };
        let stmts = sqlsplit::split(&text);
        if self.conns[ci].read_only() {
            let kinds: Vec<Kind> = stmts.iter().map(sqlsplit::classify).collect();
            let refused = if kinds.contains(&Kind::Ddl) {
                Some("DDL")
            } else if kinds.contains(&Kind::Write) {
                Some("write")
            } else {
                None
            };
            if let Some(what) = refused {
                self.note_at(ai, DbError::ReadOnly(what).to_string(), true);
                return;
            }
        }
        if !confirmed {
            if let Some(stmt) = stmts.iter().find(|s| sqlsplit::is_unbounded_write(s)) {
                let verb = sqlsplit::leading_keyword(&stmt.text).unwrap_or_default();
                let console = &mut self.consoles[ai];
                console.prompt = Some(Prompt {
                    work,
                    message: format!("{verb} without WHERE affects every row — type yes to run"),
                    typed: String::new(),
                });
                console.note = None;
                return;
            }
        }
        self.close_cursor(ci);
        let console_id = self.consoles[ai].id;
        let started = Instant::now();
        let kind_pending = if batch {
            (
                JobKind::RunBatch {
                    statements: vec![text.clone()],
                },
                Pending::Batch {
                    console: console_id,
                    started,
                },
            )
        } else {
            (
                JobKind::Run {
                    sql: text.clone(),
                    fetch: PAGE_SIZE,
                },
                Pending::Run {
                    console: console_id,
                    sql: text.clone(),
                    started,
                },
            )
        };
        let Some(job) = self.send(ci, kind_pending.0, kind_pending.1) else {
            self.note_at(ai, "the database worker stopped", true);
            return;
        };
        for stmt in &stmts {
            history::push(&mut self.conns[ci].history, &stmt.text);
        }
        self.save_history(ci);
        let console = &mut self.consoles[ai];
        console.busy = Some(job);
        console.started = Some(started);
        console.note = None;
        console.last_sql = Some(text);
    }

    /// Writes the history of every connection to `sql-history.json` in the data folder.
    fn save_history(&self, ci: usize) {
        let Some(dir) = self.paths.data_dir.as_ref() else {
            return;
        };
        let path = dir.join(history::FILE_NAME);
        let mut all = history::load_all(&path);
        all.insert(
            self.conns[ci].entry.name.clone(),
            self.conns[ci].history.clone(),
        );
        let _ = history::save_all(&path, &all);
    }

    /// Interrupts the statement that runs on the active console.
    fn interrupt(&mut self, ctx: &mut Ctx) {
        let Some(ci) = self.active_conn() else {
            return;
        };
        if self.consoles[self.active].busy.is_some() {
            if let Some(worker) = self.conns[ci].worker.as_ref() {
                worker.interrupt();
            }
            ctx.notify("interrupting…");
        }
    }

    /// Commits (or rolls back) the open transaction of the active connection.
    fn transaction(&mut self, commit: bool, ctx: &mut Ctx) {
        let Some(ci) = self.active_conn() else {
            ctx.notify("no connection");
            return;
        };
        if !self.conns[ci].tx.in_transaction {
            ctx.notify("no open transaction");
            return;
        }
        self.close_cursor(ci);
        self.send(
            ci,
            if commit {
                JobKind::Commit
            } else {
                JobKind::Rollback
            },
            Pending::Tx { commit },
        );
    }

    /// Commits (or rolls back) every open transaction and waits for the answers. Used on quit,
    /// because closing the worker would roll them back.
    pub fn finish_transactions(&mut self, commit: bool) {
        for ci in 0..self.conns.len() {
            if self.conns[ci].tx.in_transaction {
                self.close_cursor(ci);
                self.send(
                    ci,
                    if commit {
                        JobKind::Commit
                    } else {
                        JobKind::Rollback
                    },
                    Pending::Tx { commit },
                );
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while self
            .conns
            .iter()
            .any(|c| c.pending.values().any(|p| matches!(p, Pending::Tx { .. })))
            && Instant::now() < deadline
        {
            self.drain();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Collects the answers of every worker. Returns true when something arrived.
    fn drain(&mut self) -> bool {
        let mut changed = false;
        for ci in 0..self.conns.len() {
            let events = match self.conns[ci].worker.as_ref() {
                Some(worker) => worker.drain(),
                None => continue,
            };
            for event in events {
                changed = true;
                self.on_event(ci, event.id, event.result);
            }
        }
        self.pump_reruns();
        changed
    }

    fn on_event(&mut self, ci: usize, id: u64, result: Result<DbReply, String>) {
        if id == 0 {
            match result {
                Ok(DbReply::Opened {
                    dialect,
                    read_only,
                    tx,
                }) => {
                    let conn = &mut self.conns[ci];
                    conn.state = State::Ready { dialect, read_only };
                    conn.tx = tx;
                    self.request_schema(ci);
                }
                Ok(_) => {}
                Err(message) => {
                    let conn = &mut self.conns[ci];
                    conn.state = State::Failed(message.clone());
                    conn.worker = None;
                    conn.open_query = None;
                    conn.schema_busy = false;
                    let pending: Vec<Pending> = conn.pending.drain().map(|(_, p)| p).collect();
                    for pending in pending {
                        self.on_failed(pending, &message);
                    }
                }
            }
            return;
        }
        let Some(pending) = self.conns[ci].pending.remove(&id) else {
            return;
        };
        match pending {
            Pending::Schema => {
                let conn = &mut self.conns[ci];
                conn.schema_busy = false;
                if let Ok(DbReply::Schema(schema)) = result {
                    conn.schema = Some(schema);
                }
            }
            Pending::Run {
                console,
                sql,
                started,
            } => self.on_run(ci, console, &sql, started, result),
            Pending::Batch { console, started } => self.on_batch(ci, console, started, result),
            Pending::Fetch {
                console,
                result: tab,
            } => self.on_fetch(ci, console, tab, result),
            Pending::Close | Pending::Silent => {}
            Pending::Tx { commit } => self.on_tx(ci, commit, result),
            Pending::Save {
                console,
                tab,
                table,
                started,
            } => self.on_save(ci, console, tab, &table, started, result),
            Pending::Agent { query } => self.on_agent(ci, query, result),
        }
    }

    /// A job the failed worker never answered: its console stops waiting.
    fn on_failed(&mut self, pending: Pending, message: &str) {
        if let Pending::Agent { query } = pending {
            self.finish_agent(query, Some(message.to_string()));
            return;
        }
        let console = match pending {
            Pending::Run { console, .. }
            | Pending::Batch { console, .. }
            | Pending::Save { console, .. }
            | Pending::Fetch { console, .. } => console,
            _ => return,
        };
        if let Some(index) = self.console_index(console) {
            let c = &mut self.consoles[index];
            c.busy = None;
            c.started = None;
            c.note = Some(Line {
                text: message.to_string(),
                error: true,
            });
        }
    }

    fn set_tab(&mut self, console: u64, tab: ResultTab, sole: bool) {
        let Some(index) = self.console_index(console) else {
            return;
        };
        let c = &mut self.consoles[index];
        if sole {
            c.results.clear();
        }
        c.results.push(tab);
        c.show(c.results.len() - 1);
        c.busy = None;
        c.started = None;
    }

    fn lines_tab(&mut self, console: u64, title: &str, lines: Vec<Line>) {
        let id = self.new_id();
        let tab = ResultTab {
            id,
            title: title.to_string(),
            body: Body::Lines(lines),
        };
        self.set_tab(console, tab, true);
    }

    fn on_run(
        &mut self,
        ci: usize,
        console: u64,
        sql: &str,
        started: Instant,
        result: Result<DbReply, String>,
    ) {
        let ms = self.elapsed_ms(started);
        match result {
            Ok(DbReply::Rows { handle, page }) => {
                let rows = page.rows.len();
                let done = page.done;
                let open = if done { None } else { Some(handle) };
                let target = self.conns[ci]
                    .schema
                    .as_ref()
                    .and_then(|schema| editable(&page.columns, schema));
                let mut grid = Grid::new(page, open);
                grid.sql = sql.to_string();
                grid.target = target;
                let detail = if done {
                    format!("{rows} rows")
                } else {
                    format!("{rows}+ rows")
                };
                if self.console_index(console).is_none() {
                    // Nobody will read the rows: close the cursor again.
                    self.conns[ci].open_query = open;
                    self.close_cursor(ci);
                    return;
                }
                self.conns[ci].open_query = open;
                let id = self.new_id();
                let tab = ResultTab {
                    id,
                    title: "#1".into(),
                    body: Body::Grid(Box::new(grid)),
                };
                self.set_tab(console, tab, true);
                self.log_entry(sql, ms, detail, false);
            }
            Ok(DbReply::Executed { result, tx }) => {
                self.conns[ci].tx = tx;
                let mut text = format!("{} rows affected · {ms} ms", result.rows_affected);
                if tx.in_transaction {
                    text.push_str(" · transaction open");
                }
                let detail = format!("{} affected", result.rows_affected);
                self.log_entry(sql, ms, detail, false);
                self.lines_tab(console, "result", vec![Line { text, error: false }]);
                if sqlsplit::classify_sql(sql) == Kind::Ddl {
                    self.conns[ci].schema = None;
                    self.request_schema(ci);
                }
            }
            Ok(_) => {}
            Err(message) => {
                self.log_entry(sql, ms, format!("error: {message}"), true);
                self.mark_error(console, &message);
                self.lines_tab(
                    console,
                    "error",
                    vec![Line {
                        text: message,
                        error: true,
                    }],
                );
            }
        }
    }

    /// Underlines the name an error message points at in the editor of console `console`.
    fn mark_error(&mut self, console: u64, message: &str) {
        if let (Some(index), Some(token)) = (self.console_index(console), error_token(message)) {
            let version = self.consoles[index].editor.version();
            self.consoles[index].error_mark = Some((token, version));
        }
    }

    fn on_batch(
        &mut self,
        ci: usize,
        console: u64,
        started: Instant,
        result: Result<DbReply, String>,
    ) {
        let ms = self.elapsed_ms(started);
        match result {
            Ok(DbReply::Batch(summary)) => self.show_batch(ci, console, summary),
            Ok(_) => {}
            Err(message) => {
                self.log_entry("batch", ms, format!("error: {message}"), true);
                self.lines_tab(
                    console,
                    "error",
                    vec![Line {
                        text: message,
                        error: true,
                    }],
                );
            }
        }
    }

    fn show_batch(&mut self, ci: usize, console: u64, summary: BatchSummary) {
        self.conns[ci].tx = summary.tx;
        let mut tabs = Vec::new();
        let result_count = summary.result_sets.len();
        for (k, set) in summary.result_sets.into_iter().enumerate() {
            let done = set.page.done;
            let rows = set.page.rows.len();
            let target = self.conns[ci]
                .schema
                .as_ref()
                .and_then(|schema| editable(&set.page.columns, schema));
            let mut grid = Grid::new(set.page, None);
            grid.sql = set.sql.clone();
            grid.target = target;
            grid.truncated = !done;
            let id = self.new_id();
            tabs.push(ResultTab {
                id,
                title: format!("#{}", k + 1),
                body: Body::Grid(Box::new(grid)),
            });
            let detail = if done {
                format!("{rows} rows")
            } else {
                format!("{rows}+ rows")
            };
            self.log_entry(&set.sql, summary.elapsed_ms, detail, false);
        }
        let mut lines = vec![
            line(format!("statements: {}", summary.statements)),
            line(format!("result sets: {result_count}")),
            line(format!("rows affected: {}", summary.rows_affected)),
            line(format!("time: {} ms", summary.elapsed_ms)),
        ];
        if let Some(error) = &summary.error {
            self.mark_error(console, &error.message);
            let text = format!("error in statement {}: {}", error.index + 1, error.message);
            self.log_entry(
                &error.sql,
                summary.elapsed_ms,
                format!("error: {}", error.message),
                true,
            );
            lines.push(Line { text, error: true });
        } else {
            self.log_entry(
                "batch",
                summary.elapsed_ms,
                format!("{} rows affected", summary.rows_affected),
                false,
            );
        }
        let id = self.new_id();
        tabs.push(ResultTab {
            id,
            title: "summary".into(),
            body: Body::Lines(lines),
        });
        self.conns[ci].schema = None;
        self.request_schema(ci);
        if let Some(index) = self.console_index(console) {
            let c = &mut self.consoles[index];
            c.results = tabs;
            c.show(0);
            c.busy = None;
            c.started = None;
        }
    }

    fn on_fetch(&mut self, ci: usize, console: u64, tab: u64, result: Result<DbReply, String>) {
        let Some(index) = self.console_index(console) else {
            if let Ok(DbReply::Page(page)) = result {
                if !page.done {
                    // Nobody shows the rest: close the query.
                    self.close_cursor(ci);
                } else {
                    self.conns[ci].open_query = None;
                }
            }
            return;
        };
        let c = &mut self.consoles[index];
        let Some(ResultTab {
            body: Body::Grid(grid),
            ..
        }) = c.tab_mut(tab)
        else {
            return;
        };
        match result {
            Ok(DbReply::Page(page)) => {
                let done = page.done;
                grid.push_page(page);
                if done {
                    self.conns[ci].open_query = None;
                }
            }
            Ok(_) => grid.fetching = false,
            Err(message) => {
                grid.fetching = false;
                grid.handle = None;
                grid.truncated = !grid.done;
                self.conns[ci].open_query = None;
                self.log_entry("fetch", 0, format!("error: {message}"), true);
            }
        }
    }

    fn on_tx(&mut self, ci: usize, commit: bool, result: Result<DbReply, String>) {
        let word = if commit { "COMMIT" } else { "ROLLBACK" };
        match result {
            Ok(DbReply::Tx(state)) => {
                self.conns[ci].tx = state;
                self.log_entry(word, 0, "ok".into(), false);
            }
            Ok(_) => {}
            Err(message) => {
                self.log_entry(word, 0, format!("error: {message}"), true);
                self.report_error(message);
            }
        }
    }

    /// Asks for the next page of the active grid when the cursor is near its end.
    fn maybe_fetch(&mut self) {
        let ai = self.active;
        let Some(ci) = self.active_conn() else {
            return;
        };
        let console_id = self.consoles[ai].id;
        let Some(grid) = self.consoles[ai].active_grid_mut() else {
            return;
        };
        if !grid.want_more() {
            return;
        }
        let Some(handle) = grid.handle else {
            return;
        };
        grid.fetching = true;
        let tab = self.consoles[ai].results[self.consoles[ai].active].id;
        self.send(
            ci,
            JobKind::FetchMore {
                handle,
                n: PAGE_SIZE,
            },
            Pending::Fetch {
                console: console_id,
                result: tab,
            },
        );
    }

    /// Adds a console on the connection of the active one.
    pub fn new_console(&mut self) {
        let conn = self.consoles[self.active].conn.clone();
        let id = self.new_id();
        self.consoles.push(Console::new(id, &conn, "", (0, 0)));
        self.active = self.consoles.len() - 1;
        self.focus = Focus::Editor;
    }

    /// Closes the active console, after its query is closed. The last console stays.
    fn close_console(&mut self, ctx: &mut Ctx) {
        if self.consoles.len() <= 1 {
            ctx.notify("the last console stays; Ctrl+F4 closes the pane");
            return;
        }
        if let Some(ci) = self.active_conn() {
            self.close_cursor(ci);
        }
        self.consoles.remove(self.active);
        self.active = self.active.min(self.consoles.len() - 1);
    }

    fn select_console(&mut self, index: usize) {
        self.active = index.min(self.consoles.len() - 1);
        self.focus = Focus::Editor;
    }

    /// The connection names with an open transaction.
    pub fn open_transaction_names(&self) -> Vec<String> {
        self.conns
            .iter()
            .filter(|c| c.tx.in_transaction)
            .map(|c| c.entry.name.clone())
            .collect()
    }

    /// The rows of the connections tree now.
    fn tree_nodes(&self) -> Vec<Node> {
        tree::nodes(&self.conns, &self.expanded, &self.open_tables)
    }

    /// Acts on a tree row: a connection becomes the console's connection and expands; a table
    /// shows or hides its columns; `+ connection` prefills the command line.
    fn tree_activate(&mut self, index: usize, ctx: &mut Ctx) {
        let nodes = self.tree_nodes();
        let Some(node) = nodes.get(index).cloned() else {
            return;
        };
        match node {
            Node::Conn(ci) => {
                let name = self.conns[ci].entry.name.clone();
                self.active_console().conn = name.clone();
                if self.expanded.contains(&name) {
                    self.expanded.remove(&name);
                } else {
                    self.expanded.insert(name);
                    self.start(ci);
                }
            }
            Node::Table(ci, ti) => {
                let key = (self.conns[ci].entry.name.clone(), self.table_name(ci, ti));
                if !self.open_tables.remove(&key) {
                    self.open_tables.insert(key);
                }
            }
            Node::Add => ctx.run("cmdline.prefill", vec!["/connect ".to_string()]),
            Node::Column(..) | Node::Index(..) | Node::Note(..) => {}
        }
        self.focus = Focus::Tree;
    }

    /// Name of table `ti` of connection `ci`, or empty.
    fn table_name(&self, ci: usize, ti: usize) -> String {
        self.conns[ci]
            .schema
            .as_ref()
            .and_then(|s| s.tables.get(ti))
            .map(|t| t.name.clone())
            .unwrap_or_default()
    }

    /// Copies the shown grid in `format`, the whole loaded result.
    fn copy_grid(&mut self, format: Format, ctx: &mut Ctx) {
        let ai = self.active;
        let dialect = self
            .active_conn()
            .map_or(Dialect::Sqlite, |ci| self.conns[ci].dialect());
        let Some(grid) = self.consoles[ai].active_grid_mut() else {
            ctx.notify("no result to copy");
            return;
        };
        let text = match format {
            Format::Csv => export::to_csv(&grid.columns, &grid.rows),
            Format::Json => export::to_json(&grid.columns, &grid.rows),
            Format::Markdown => export::to_markdown(&grid.columns, &grid.rows),
            Format::Inserts => {
                let table = grid
                    .columns
                    .first()
                    .and_then(|c| c.table.clone())
                    .unwrap_or_else(|| "query_result".into());
                export::to_sql_inserts(&table, &grid.columns, &grid.rows, dialect)
            }
        };
        let what = match format {
            Format::Csv => "CSV",
            Format::Json => "JSON",
            Format::Markdown => "Markdown",
            Format::Inserts => "SQL INSERTs",
        };
        self.copy_text(text, what, ctx);
    }

    /// Puts `text` on the clipboard (or the test list) and says what was copied.
    fn copy_text(&mut self, text: String, what: &str, ctx: &mut Ctx) {
        if let Some(list) = &self.copies {
            if let Ok(mut list) = list.lock() {
                list.push(text);
            }
            ctx.notify(format!("copied {what}"));
            return;
        }
        match robotou_core::clipboard::set_text(&text) {
            Ok(()) => ctx.notify(format!("copied {what}")),
            Err(err) => ctx.notify(format!("clipboard unavailable: {err}")),
        }
    }

    /// Opens the popup for a command: connection list or history.
    fn open_popup(&mut self, popup: Popup) {
        self.popup = Some(popup);
    }

    /// The history of the active connection, newest first, that match `query`.
    pub fn history_matches(&self, query: &str) -> Vec<String> {
        let needle = query.to_lowercase();
        self.active_conn()
            .map(|ci| {
                self.conns[ci]
                    .history
                    .iter()
                    .rev()
                    .filter(|sql| sql.to_lowercase().contains(&needle))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Makes the next connection of the connections list the one of the active console.
    fn cycle_connection(&mut self) {
        if self.conns.is_empty() {
            self.report_error("no connections yet: /connect <path>, or /demo".into());
            return;
        }
        let next = self
            .active_conn()
            .map_or(0, |ci| (ci + 1) % self.conns.len());
        let name = self.conns[next].entry.name.clone();
        self.active_console().conn = name.clone();
        self.expanded.insert(name);
        self.start(next);
    }

    /// Runs a pane command. Returns false for an id this pane does not know.
    fn command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        match id {
            "sql.connect" => {
                let save = args.iter().any(|a| a == "--save");
                let url = args
                    .iter()
                    .filter(|a| *a != "--save")
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ");
                if url.trim().is_empty() {
                    ctx.notify("usage: /connect <url or path> [--save]");
                } else {
                    match self.connect_url(&url, None, save) {
                        Ok(name) if self.is_saved(&name) => {
                            ctx.notify(format!("connected to {name}, saved in connections.toml"));
                        }
                        Ok(name) => {
                            ctx.notify(format!("connected to {name} · /connect --save keeps it"));
                        }
                        Err(err) => ctx.notify(err),
                    }
                }
            }
            "sql.demo" => match self.connect_demo() {
                Ok(name) => ctx.notify(format!("demo database connected as {name}")),
                Err(err) => ctx.notify(err),
            },
            "sql.run_current" => self.run_current(ctx),
            "sql.run_all" => self.run_all(ctx),
            "sql.commit" => self.transaction(true, ctx),
            "sql.rollback" => self.transaction(false, ctx),
            "sql.rollback_all" => self.finish_transactions(false),
            "sql.new_console" => self.new_console(),
            "sql.close_console" => self.close_console(ctx),
            "sql.history" => self.open_popup(Popup::History {
                query: String::new(),
                selected: 0,
            }),
            "sql.switch_connection" => self.cycle_connection(),
            "sql.copy" => match args.first().map(String::as_str) {
                Some("csv") => self.copy_grid(Format::Csv, ctx),
                Some("json") => self.copy_grid(Format::Json, ctx),
                Some("md" | "markdown") => self.copy_grid(Format::Markdown, ctx),
                Some("sql") => self.copy_grid(Format::Inserts, ctx),
                _ => ctx.notify("usage: /copy csv|json|md|sql"),
            },
            "sql.copy_csv" => self.copy_grid(Format::Csv, ctx),
            "sql.copy_json" => self.copy_grid(Format::Json, ctx),
            "sql.copy_markdown" => self.copy_grid(Format::Markdown, ctx),
            "sql.copy_inserts" => self.copy_grid(Format::Inserts, ctx),
            "sql.toggle_log" => self.log_open = !self.log_open,
            "sql.interrupt" => self.interrupt(ctx),
            "sql.refresh" => {
                if let Some(ci) = self.active_conn() {
                    self.conns[ci].schema = None;
                    self.request_schema(ci);
                }
            }
            "sql.paste" => {
                let text = args.join("\n");
                self.active_console().editor.insert_text(&text);
                self.focus = Focus::Editor;
            }
            "sql.data" => {
                let table = args.join(" ");
                if table.trim().is_empty() {
                    ctx.notify("usage: /data <table>");
                } else {
                    self.open_data_for_active(table.trim(), ctx);
                }
            }
            "sql.structure" => {
                let table = args.join(" ");
                if table.trim().is_empty() {
                    ctx.notify("usage: /structure <table>");
                } else {
                    self.open_structure_for_active(table.trim(), ctx);
                }
            }
            "sql.save" => self.request_save(ctx),
            "sql.ask_agent" => self.ask_agent_for_query(ctx),
            "sql.agent_query" => self.agent_query(args),
            _ => return false,
        }
        true
    }
}

fn line(text: String) -> Line {
    Line { text, error: false }
}

impl Pane for SqlPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Sql
    }

    fn title(&self) -> String {
        "SQL".into()
    }

    fn status_title(&self) -> String {
        let console = &self.consoles[self.active];
        if console.conn.is_empty() {
            "SQL".into()
        } else {
            format!("SQL · {}", console.conn)
        }
    }

    fn render(&mut self, area: Rect, buf: &mut Screen, focused: bool) {
        self.ensure_loaded();
        self.origin = (area.x, area.y);
        draw::render(self, area, buf, focused);
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        keys::handle(self, key, ctx)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        mouse::handle(self, ev, ctx)
    }

    fn handle_event(&mut self, ev: &PaneEvent, ctx: &mut Ctx) {
        match ev {
            PaneEvent::SubTab(delta) => {
                let count = self.consoles.len() as i64;
                let next = (self.active as i64 + i64::from(*delta)).rem_euclid(count);
                self.select_console(next as usize);
            }
            PaneEvent::NewSubTab => self.new_console(),
            PaneEvent::CloseSubTab => self.close_console(ctx),
            _ => {}
        }
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        self.command(id, args, ctx)
    }

    fn menu(&self) -> Vec<MenuItem> {
        [
            ("b", "next connection", "sql.switch_connection"),
            ("c", "commit", "sql.commit"),
            ("r", "roll back", "sql.rollback"),
            ("u", "history", "sql.history"),
            ("d", "copy result as CSV", "sql.copy_csv"),
            ("i", "copy result as JSON", "sql.copy_json"),
            ("m", "copy result as Markdown", "sql.copy_markdown"),
            ("y", "copy result as SQL INSERTs", "sql.copy_inserts"),
            ("x", "close console", "subtab.close"),
            ("n", "ask the agent for a query", "sql.ask_agent"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.to_string(),
            label: label.to_string(),
            command: command.into(),
        })
        .collect()
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("Ctrl+Enter", "run statement"),
            ("F9", "run all"),
            ("F6", "editor/grid"),
            ("F7", "tree"),
            ("Alt+T", "new console"),
            ("Esc m", "copy menu"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn save_state(&self) -> Json {
        let saved = Saved {
            consoles: self
                .consoles
                .iter()
                .map(|c| SavedConsole {
                    conn: c.conn.clone(),
                    text: c.editor.rope.to_string(),
                    cursor: c.editor.cursor,
                })
                .collect(),
            active: self.active,
            expanded: self.expanded.iter().cloned().collect(),
            tables: self.open_tables.iter().cloned().collect(),
            open: self
                .conns
                .iter()
                .filter(|c| !c.saved)
                .map(|c| c.entry.clone())
                .collect(),
        };
        serde_json::to_value(saved).unwrap_or(Json::Null)
    }

    fn tick(&mut self) -> bool {
        self.ensure_loaded();
        let changed = self.drain();
        let busy = self.consoles.iter().any(|c| c.busy.is_some());
        changed || busy
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let changed = self.tick();
        let answers = self.take_agent_answers();
        let any = !answers.is_empty();
        for answer in answers {
            ctx.broadcast(robotou_core::PaneEvent::AgentToolResult {
                chat_id: answer.chat_id,
                call_id: answer.call_id,
                ok: answer.ok,
                content: answer.content,
            });
        }
        changed || any
    }

    fn wants_esc(&self) -> bool {
        let console = &self.consoles[self.active];
        self.popup.is_some()
            || matches!(self.focus, Focus::Grid | Focus::Filter)
            || console.prompt.is_some()
            || console.busy.is_some()
            || console.complete.is_some()
            || console
                .results
                .get(console.active)
                .is_some_and(|t| matches!(&t.body, Body::Grid(g) if g.cell_edit.is_some()))
    }

    fn sql_snapshot(&self) -> Option<SqlSnapshot> {
        self.sql_console_snapshot()
    }

    fn status(&self) -> Option<String> {
        let console = &self.consoles[self.active];
        let (line, col) = console.editor.cursor;
        let mut text = format!("{}:{}", line + 1, col + 1);
        if let Some(started) = console.started {
            text.push_str(&format!(" · running {} ms", self.elapsed_ms(started)));
        }
        Some(text)
    }

    fn sub_tab_count(&self) -> usize {
        self.consoles.len()
    }

    fn open_transactions(&self) -> Vec<String> {
        self.open_transaction_names()
    }
}
