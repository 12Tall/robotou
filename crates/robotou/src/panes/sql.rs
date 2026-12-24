//! SQL workspace: the existing editor owns the draft; the SQLite worker owns the connection.

mod draw;
mod log;
mod params;
pub(crate) mod target;
#[cfg(test)]
mod tests;
mod tree;
mod wizard;

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    layout::Rect,
};
use robotou_core::clipboard::{copied_note, Copied};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{
    is_text_field_key, CommandSpec, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind, SqlSnapshot,
};
use robotou_editor::EditorPane;
use robotou_sql::complete::{self, Schema};
use robotou_sql::connections::{Connections, Entry};
use robotou_sql::dataview::{DataView, PAGE_SIZE};
use robotou_sql::edits::{self, Edits};
use robotou_sql::export::{self, Format};
use robotou_sql::history::{self, History};
use robotou_sql::{split, Cell, Event, OpenMode, QueryResult, Worker};
use serde_json::{json, Value};

/// Both SQL forms start below the pane's one-line toolbar. Keep keyboard
/// focus, completion anchors and pane-relative clicks on the same row.
#[derive(Debug, Default, Clone, Copy)]
struct FormLayout {
    header: usize,
    skip: usize,
    height: usize,
}

impl FormLayout {
    fn new(header: usize, focus: usize, height: u16) -> Self {
        let height = usize::from(height);
        Self {
            header,
            skip: (header + focus + 1).saturating_sub(height),
            height,
        }
    }

    fn field_at(self, row: u16) -> Option<usize> {
        let y = usize::from(row).checked_sub(1)?;
        if y >= self.height {
            return None;
        }
        (y + self.skip).checked_sub(self.header)
    }
}

/// Rows `sql_query` returns when the call does not say, and at most.
const AGENT_ROWS: usize = 50;
const AGENT_MAX_ROWS: usize = 500;
/// Rows of the last result `@sql` attaches.
const SNAPSHOT_ROWS: usize = 50;
/// The table `sql copy sql` writes INSERTs for when none is named.
const INSERT_TABLE: &str = "query_result";
/// A result column's width, its gap included, until the user drags its header's edge.
const COLUMN_WIDTH: u16 = 24;
/// The narrowest a dragged column gets, its gap included.
const MIN_COLUMN_WIDTH: u16 = 4;

/// A `sql_query` call of the agent, answered when its result comes back.
struct AgentCall {
    chat_id: u64,
    call_id: String,
    max_rows: usize,
}

#[derive(Clone, PartialEq, Eq)]
enum ResultKind {
    Query,
    Tables,
    Columns,
    /// `sql history`: Enter puts the statement into the draft.
    History,
    /// `sql structure` of this table: Enter on a foreign key opens the other table's.
    Structure(String),
    /// A page of the data view (`data`).
    Data,
    /// How the rows of this view's table are found again, asked before its first page.
    DataKey(DataView),
}

/// A cell of the data view being edited in place.
/// A row of the data view: one of the page, by its key, or a new one, by its number.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowRef {
    Existing(Vec<String>),
    New(usize),
}

struct CellEdit {
    row: RowRef,
    column: String,
    original: Cell,
    /// The text editing started from, and the text now.
    start: String,
    text: String,
}

/// Selection, scrolling and mouse targets shared by the two risky SQL decisions.
#[derive(Default)]
struct Decision {
    affirmative: bool,
    scroll: u16,
    max_scroll: u16,
    viewport: u16,
    area: Rect,
    cancel: Rect,
    affirm: Rect,
}

impl Decision {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn cycle(&mut self) {
        self.affirmative = self.viewport > 0 && !self.affirmative;
    }

    fn scroll_by(&mut self, down: bool, step: u16) {
        let step = step.min(self.viewport);
        self.scroll = if down {
            self.scroll.saturating_add(step).min(self.max_scroll)
        } else {
            self.scroll.saturating_sub(step)
        };
    }
}

/// `sql save` running: the statements still to send, each with whether it must change
/// exactly one row; the number of the one on the worker (0 is the savepoint); the first
/// failure, after which only the rollback to the savepoint is left.
struct Save {
    queue: VecDeque<(String, bool)>,
    step: usize,
    check: bool,
    changes: usize,
    failed: Option<String>,
}

/// One database of the pane: its file, its worker (the open connection) and what is known of
/// it. The pane runs statements on the active one; the others stay open as they are, with any
/// transaction they hold.
#[derive(Default)]
struct Conn {
    path: Option<PathBuf>,
    worker: Option<Worker>,
    opening: bool,
    connected: bool,
    mode: OpenMode,
    /// A transaction is open on the connection (as of the last statement), and the rows its
    /// statements changed so far.
    tx_open: bool,
    tx_changes: u64,
    /// Its tables and columns, from the worker's [`Event::Schema`], and whether that came since
    /// it opened (it follows the opening).
    schema: Schema,
    schema_read: bool,
    mirrored: bool,
    schema_changed: bool,
    /// From its saved entry in `connections.toml`, if it has one: name, colour, and whether
    /// writable mode is refused.
    label: Option<String>,
    color: Option<String>,
    locked: bool,
    uri_read_only: bool,
    /// The database file's size and modification time when last seen, so a write is noticed
    /// and reported as a save (a remote workspace's copy then goes to the host).
    stamp: Option<(u64, std::time::SystemTime)>,
}

/// The size and modification time of the file at `path`.
fn file_stamp(path: &std::path::Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

impl Conn {
    /// The saved name, else the file name, for the header, the tree and `sql use`.
    fn name(&self) -> String {
        if let Some(label) = &self.label {
            return label.clone();
        }
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| t!("no database"))
    }
}

pub struct SqlPane {
    /// The db panel of the left column: only the tree, whose tables and databases open as
    /// consoles in the main area.
    panel: bool,
    /// A console opened from the db panel: its tab's name (`app.db: users`).
    console: Option<String>,
    /// A table whose rows a new console shows once its database is open.
    open_when_connected: Option<String>,
    /// The db panel: the saved connection a first Delete asked about; the next forgets it.
    forget_armed: Option<String>,
    editor: EditorPane,
    /// A database the app should open or create on the workspace host on the next tick.
    handoff: Option<(&'static str, String)>,
    /// `sql disconnect` waits for a worker answer so a committed write is reported first.
    disconnect_when_idle: bool,
    /// Relative paths in the form belong to the remote workspace (`sql.remote_mode`).
    remote: bool,
    workspace_root: PathBuf,
    /// Copies of the files and folders being deleted on the host (`sql.remote_deletes`).
    remote_deletes: Vec<PathBuf>,
    /// The databases, in the order they were opened; never empty. `active` is the one the
    /// draft, the results and the commands work on.
    conns: Vec<Conn>,
    active: usize,
    confirm_write: bool,
    decision: Decision,
    result: Option<QueryResult>,
    last_query_error: Option<String>,
    // Desktop-only estimates, sampled once per result. Zero in widths.1 means automatic.
    auto_widths: Vec<u16>,
    auto_padding: u16,
    result_content: robotou_core::scrollbar::ScrollContent,
    result_kind: ResultKind,
    results_focus: bool,
    selected: usize,
    top: usize,
    /// The first column shown, and the selected one (the cell cursor's column).
    left: usize,
    col: usize,
    /// Column widths (the header and its gap) the user set by dragging a header's right edge,
    /// for the columns they were set for: a result with other columns starts again with
    /// automatic widths, while paging or sorting a table keeps them.
    widths: (Vec<String>, Vec<u16>),
    /// A header's right edge being dragged: the column, where the drag started, its width then.
    resizing: Option<(usize, u16, u16)>,
    message: String,
    editor_area: Rect,
    result_area: Rect,
    /// The agent's query running on the worker, if the running query is the agent's.
    agent: Option<AgentCall>,
    /// Tests collect copies here instead of touching the clipboard.
    copies: Option<Vec<String>>,
    /// Run all: the statements still to run, the number of the running one (from 1) and how
    /// many there were. One at a time; the first error or a cancel drops the rest.
    /// With each statement, where it starts in the draft (`None`: not from the draft).
    batch: VecDeque<(String, Option<usize>)>,
    batch_number: usize,
    batch_total: usize,
    /// Where statements the user runs are kept (`None` keeps none: tests, no data folder).
    history_file: Option<PathBuf>,
    /// The full statements of a shown `sql history`, by row.
    history_rows: Vec<String>,
    /// The statement on the worker: for whom, its text, when it was sent. Logged when it ends.
    running: Option<(log::Source, String, Instant)>,
    /// Where the user's running statement starts in the draft (bytes), when it came from it:
    /// an error in it is underlined there.
    sent_from: Option<usize>,
    /// The draft's version when an error was underlined: editing it removes the underline.
    error_version: Option<u64>,
    /// This session's statements, oldest first; `log_open` shows the last [`log::LOG_LINES`].
    log: VecDeque<log::Entry>,
    log_open: bool,
    /// The data view: kept while other results show, so `sql filter` and paging resume it.
    data: Option<DataView>,
    /// `sql begin`, `sql commit` or `sql rollback` is on the worker: its result does not
    /// replace the shown one.
    tx_command: Option<TxCommand>,
    /// The data view's unsaved edits, once its table's key is known; else why it cannot be
    /// edited.
    edits: Option<Edits>,
    not_editable: Option<String>,
    cell_edit: Option<CellEdit>,
    /// `sql save` showing the statements it would run, waiting for Enter.
    confirm_save: Option<Vec<String>>,
    save: Option<Save>,
    /// Said before the data view's next status line ("Saved 3 changes"), once.
    data_note: Option<String>,
    /// The active connection's tables and columns, shared with the draft's completer (a copy
    /// of its [`Conn::schema`]).
    schema: Rc<RefCell<Schema>>,
    /// The databases and their tables on the left.
    tree: tree::Tree,
    tree_content: robotou_core::scrollbar::ScrollContent,
    /// `connections.toml` (`None` keeps nothing: tests, no config folder), what it lists, and
    /// why it could not be read (it is then never overwritten).
    connections_file: Option<PathBuf>,
    saved: Connections,
    saved_error: Option<String>,
    /// The connection form, while it is open.
    wizard: Option<wizard::Wizard>,
    /// The values of the parameters of a statement that waits for them.
    params: Option<params::ParamsForm>,
    /// What was given last for each parameter name, offered again.
    param_values: HashMap<String, String>,
    /// Where `sql demo` makes its database (`None`: no data folder), and the answer of the
    /// thread making it.
    demo_file: Option<PathBuf>,
    demo: Option<std::sync::mpsc::Receiver<std::result::Result<bool, String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxCommand {
    Begin,
    Commit,
    Rollback,
}

impl TxCommand {
    fn sql(self) -> &'static str {
        match self {
            Self::Begin => "BEGIN",
            Self::Commit => "COMMIT",
            Self::Rollback => "ROLLBACK",
        }
    }
}

impl SqlPane {
    pub fn from_state(state: &Value) -> Self {
        // `connections` lists every database; older sessions saved one `path`.
        let mut paths: Vec<PathBuf> = state
            .get("connections")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        if paths.is_empty() {
            paths.extend(state.get("path").and_then(Value::as_str).map(PathBuf::from));
        }
        let restored = !paths.is_empty();
        let mut conns: Vec<Conn> = paths
            .into_iter()
            .map(|path| Conn {
                path: Some(path),
                ..Conn::default()
            })
            .collect();
        if conns.is_empty() {
            conns.push(Conn::default());
        }
        let active = state
            .get("active")
            .and_then(Value::as_u64)
            .map_or(0, |i| (i as usize).min(conns.len() - 1));
        let schema = Rc::new(RefCell::new(Schema::default()));
        let editor = draft_editor(
            state.get("draft").and_then(Value::as_str).unwrap_or(""),
            &schema,
        );
        let mut pane = Self {
            panel: false,
            console: state
                .get("console")
                .and_then(Value::as_str)
                .map(str::to_string),
            open_when_connected: None,
            forget_armed: None,
            editor,
            message: if restored {
                t!("Restored draft; disconnected. sql connect to open read-only.")
            } else {
                t!("Use sql connect <path> or sql create <new-path>.")
            },
            conns,
            active,
            confirm_write: false,
            decision: Decision::default(),
            result: None,
            last_query_error: None,
            auto_widths: Vec::new(),
            auto_padding: 0,
            result_content: robotou_core::scrollbar::ScrollContent::new(),
            result_kind: ResultKind::Query,
            results_focus: false,
            selected: 0,
            top: 0,
            left: 0,
            col: 0,
            widths: (Vec::new(), Vec::new()),
            resizing: None,
            editor_area: Rect::default(),
            result_area: Rect::default(),
            agent: None,
            copies: None,
            batch: VecDeque::new(),
            batch_number: 0,
            batch_total: 0,
            history_file: if cfg!(test) {
                None
            } else {
                robotou_core::config::data_dir().map(|d| d.join(history::FILE_NAME))
            },
            history_rows: Vec::new(),
            running: None,
            sent_from: None,
            error_version: None,
            log: VecDeque::new(),
            log_open: false,
            data: None,
            tx_command: None,
            edits: None,
            not_editable: None,
            cell_edit: None,
            confirm_save: None,
            save: None,
            data_note: None,
            schema,
            tree: tree::Tree::new(),
            tree_content: robotou_core::scrollbar::ScrollContent::new(),
            connections_file: None,
            saved: Connections::default(),
            saved_error: None,
            wizard: None,
            params: None,
            param_values: HashMap::new(),
            demo_file: if cfg!(test) {
                None
            } else {
                robotou_core::config::data_dir().map(|d| d.join(robotou_sql::demo::FILE_NAME))
            },
            demo: None,
            handoff: None,
            disconnect_when_idle: false,
            remote: false,
            workspace_root: std::env::current_dir().unwrap_or_default(),
            remote_deletes: Vec::new(),
        };
        if !cfg!(test) {
            pane.connections_file = robotou_core::config::config_dir()
                .map(|d| d.join(robotou_sql::connections::FILE_NAME));
        }
        pane.load_saved();
        // A console restored from a session is still a console: the panel has the tree.
        if pane.console.is_some() {
            pane.tree.open = false;
            pane.tree.focus = false;
        }
        pane
    }

    /// The db panel: the tree alone, over the whole pane. Enter on a table or a database opens
    /// a console in the main area (`sql.open_console`).
    pub fn panel(state: &Value) -> Self {
        let mut pane = Self::from_state(state);
        pane.panel = true;
        pane.tree.open = true;
        pane.tree.focus = true;
        pane.message = String::new();
        pane
    }

    pub(crate) fn collect_schemas<'a>(
        &'a mut self,
        updates: &mut Vec<(PathBuf, Schema)>,
        open: &mut Vec<&'a std::path::Path>,
    ) {
        for conn in &mut self.conns {
            let Some(path) = conn
                .path
                .as_deref()
                .filter(|_| conn.connected || conn.opening)
            else {
                continue;
            };
            open.push(path);
            if std::mem::take(&mut conn.schema_changed) && conn.connected {
                updates.push((path.to_owned(), conn.schema.clone()));
            }
        }
    }

    pub(crate) fn clear_closed_schemas(&mut self, open: &[&std::path::Path]) -> bool {
        let mut changed = false;
        for conn in &mut self.conns {
            if conn.mirrored && !conn.path.as_deref().is_some_and(|p| open.contains(&p)) {
                conn.schema = Schema::default();
                conn.mirrored = false;
                conn.schema_read = false;
                changed = true;
            }
        }
        if changed {
            self.tree_content.changed();
        }
        changed
    }

    pub(crate) fn is_open(&self) -> bool {
        let conn = &self.conns[self.active];
        conn.connected || conn.opening
    }

    // The console owns the worker. The panel only needs a snapshot until the
    // user asks it to refresh independently.
    pub(crate) fn show_schema(&mut self, path: PathBuf, schema: Schema) {
        let i = self
            .conns
            .iter()
            .position(|c| c.path.as_ref() == Some(&path))
            .or_else(|| self.conns.iter().position(|c| c.path.is_none()))
            .unwrap_or_else(|| {
                self.conns.push(Conn::default());
                self.conns.len() - 1
            });
        let conn = &mut self.conns[i];
        if conn.worker.is_some() {
            return;
        }
        conn.path = Some(path);
        conn.mirrored = true;
        conn.schema_read = true;
        conn.schema = schema;
        self.tree.set_conn(conn, true);
        self.apply_saved();
        self.tree_content.changed();
    }

    /// A console on the database `path`, read only, named `<database>: <table>` (or
    /// `<database>: console`). With a table, its rows are loaded at once.
    pub fn console(path: PathBuf, table: Option<&str>) -> Self {
        let mut pane = Self::from_state(&Value::Null);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        pane.console = Some(format!(
            "{name}: {}",
            table.unwrap_or_else(|| tr("console"))
        ));
        // The panel has the tree; the console is the draft and the results.
        pane.tree.open = false;
        pane.tree.focus = false;
        pane.open_when_connected = table.map(str::to_string);
        if let Err(err) = pane.connect(path, OpenMode::ReadOnly, false) {
            pane.message = format!("{err:#}");
        }
        pane
    }

    /// A console on no database yet: where `sql …` commands go when no console is open.
    pub fn blank_console() -> Self {
        let mut pane = Self::from_state(&Value::Null);
        pane.console = Some(t!("console"));
        pane.tree.open = false;
        pane.tree.focus = false;
        pane
    }

    /// A console that starts with the new connection form.
    pub fn console_with_wizard() -> Self {
        let mut pane = Self::from_state(&Value::Null);
        pane.console = Some(t!("new connection"));
        if let Err(err) = pane.new_connection() {
            pane.message = format!("{err:#}");
        }
        pane
    }

    /// Reads `connections.toml` again. A file that cannot be read is reported and left alone.
    fn load_saved(&mut self) {
        let Some(file) = &self.connections_file else {
            return;
        };
        match Connections::load(file) {
            Ok(saved) => {
                self.saved = saved;
                self.saved_error = None;
            }
            Err(err) => {
                self.saved_error = Some(format!("{}: {err}", file.display()));
                self.message = t!("Saved connections not read: {file}", file = file.display());
            }
        }
        self.apply_saved();
    }

    /// Gives each open database the name, colour and lock of its saved entry.
    fn apply_saved(&mut self) {
        for conn in &mut self.conns {
            let entry = conn.path.as_deref().and_then(|p| self.saved.for_path(p));
            conn.label = entry.map(|e| e.name.clone());
            conn.color = entry.and_then(|e| e.color.clone());
            conn.locked = entry.is_some_and(|e| e.read_only);
        }
    }

    /// Writes `connections.toml`.
    fn write_saved(&mut self) -> Result<()> {
        if let Some(err) = &self.saved_error {
            bail!(t!(
                "{err}; fix or remove it first, it is not overwritten",
                err
            ));
        }
        let file = self
            .connections_file
            .as_ref()
            .context(t!("no config folder to keep connections in"))?;
        self.saved
            .save(file)
            .with_context(|| t!("cannot write {file}", file = file.display()))?;
        self.apply_saved();
        Ok(())
    }

    /// `sql new`, `+ new connection`: the empty form.
    fn new_connection(&mut self) -> Result<()> {
        if self.busy() || self.confirm_write {
            bail!(t!("wait for the operation to finish first"));
        }
        let names = self
            .saved
            .databases
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let mut form = wizard::Wizard::new(!self.remote).with_names(names);
        form.set_workspace(&self.workspace_root, !self.remote);
        self.wizard = Some(form);
        Ok(())
    }

    /// `sql edit`: the form for the active database (its saved entry, if any).
    fn edit_connection(&mut self) -> Result<()> {
        let conn = &self.conns[self.active];
        let path = conn.path.clone().context(t!("open a database first"))?;
        let entry = self.saved.for_path(&path);
        let names = self
            .saved
            .databases
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let mut form = wizard::Wizard::edit(
            &conn.name(),
            &path,
            entry.is_some_and(|e| e.read_only),
            entry.and_then(|e| e.color.as_deref()),
            !self.remote,
        )
        .with_names(names);
        form.set_workspace(&self.workspace_root, !self.remote);
        self.wizard = Some(form);
        Ok(())
    }

    /// Enter in the form: checks it, saves the entry and opens the database.
    fn submit_wizard(&mut self) -> Result<()> {
        let mut form = self.wizard.clone().context(t!("no form"))?;
        let target = target::parse(form.path.trim(), self.remote, form.create)?;
        form.read_only |= target.read_only;
        let typed = target.path.as_str();
        if typed.is_empty() {
            bail!(t!("enter the database file"));
        }
        let path = if self.remote {
            PathBuf::from(typed)
        } else {
            robotou_core::cmdline::expand_home(typed)
        };
        // A local namesake must never shadow a relative path on the host.
        if self.remote && (path.is_relative() || (!form.create && !path.is_file())) {
            let command = if form.create {
                "sql.create"
            } else {
                "sql.connect"
            };
            self.wizard = None;
            self.handoff = Some((command, typed.to_string()));
            self.message = format!("Opening {typed}...");
            return Ok(());
        }
        let path = self.workspace_root.join(path);
        if form.create && path.exists() {
            bail!(t!(
                "{path} exists; untick Create to open it",
                path = path.display()
            ));
        }
        if !form.create && !path.is_file() {
            bail!(t!(
                "{path} is not a file; tick Create to make it",
                path = path.display()
            ));
        }
        let name = match form.name.trim() {
            "" => path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "database".into()),
            name => name.to_string(),
        };
        if let Some(old) = &form.editing {
            self.saved.remove(&old.to_string_lossy());
        }
        self.saved.put(Entry {
            name: name.clone(),
            path: path.clone(),
            read_only: form.read_only,
            color: form.color_name(),
        });
        self.write_saved()?;
        self.wizard = None;
        let open = self.conns[self.active].path.as_ref() == Some(&path)
            && self.conns[self.active].worker.is_some();
        if !open {
            self.open_database(path, form.create)?;
        }
        if form.read_only && self.conns[self.active].mode == OpenMode::ReadWrite {
            self.connect(
                self.conns[self.active].path.clone().expect("open"),
                OpenMode::ReadOnly,
                false,
            )?;
        }
        self.message = t!("Saved {name} in connections.toml.", name);
        Ok(())
    }

    /// `sql forget [name]`: removes a saved entry (the active database's when no
    /// name is given). The database itself is not touched.
    fn forget_connection(&mut self, name: &str) -> Result<()> {
        let key = if name.is_empty() {
            self.conns[self.active]
                .path
                .as_ref()
                .and_then(|p| self.saved.for_path(p))
                .map(|e| e.name.clone())
                .context(t!("the active database is not saved; name one"))?
        } else {
            name.to_string()
        };
        if !self.saved.remove(&key) {
            bail!(t!("no saved connection {key}", key));
        }
        self.write_saved()?;
        self.message = t!("Forgot {key}; the file is untouched.", key);
        Ok(())
    }

    /// `sql demo`: makes the demo database in the data folder (once; it is reused after) on
    /// another thread, then opens it.
    fn demo(&mut self) -> Result<()> {
        if self.demo.is_some() {
            bail!(t!("the demo database is being made"));
        }
        let path = self
            .demo_file
            .clone()
            .context(t!("no data folder for the demo database"))?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("robotou-sql-demo".into())
            .spawn(move || {
                let _ = tx.send(robotou_sql::demo::create(&path).map_err(|e| format!("{e:#}")));
            })?;
        self.demo = Some(rx);
        self.message = t!("Making the demo database...");
        Ok(())
    }

    /// The demo thread answered: open the database.
    fn demo_ready(&mut self) -> bool {
        let Some(answer) = self.demo.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(answer) => Some(answer),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err(t!("the demo thread stopped")))
            }
        }) else {
            return false;
        };
        self.demo = None;
        let opened = answer.map_err(anyhow::Error::msg).and_then(|made| {
            let path = self.demo_file.clone().context(t!("no data folder"))?;
            self.open_database(path, false)?;
            Ok(made)
        });
        self.message = match opened {
            Ok(true) => t!("Made the demo database: users, issues, commits. Opening..."),
            Ok(false) => t!("Opening the demo database..."),
            Err(err) => t!("Error: {err}", err = format!("{err:#}")),
        };
        true
    }

    /// `sql begin`, `sql commit`, `sql rollback`. Logged, not kept in history, and the
    /// shown result stays.
    fn transaction(&mut self, command: TxCommand) -> Result<()> {
        if self.busy() || self.confirm_write {
            bail!(t!("wait for the operation to finish first"));
        }
        if !self.conns[self.active].connected {
            bail!(t!("connect a database first"));
        }
        match command {
            TxCommand::Begin if self.conns[self.active].tx_open => {
                bail!(t!("a transaction is already open"))
            }
            TxCommand::Begin if self.conns[self.active].mode == OpenMode::ReadOnly => {
                bail!(t!("the database is read-only; sql writable allows writes"))
            }
            TxCommand::Commit | TxCommand::Rollback if !self.conns[self.active].tx_open => {
                bail!(t!("no transaction is open"))
            }
            _ => {}
        }
        let sql = command.sql();
        self.statement_worker()?.execute(sql.into())?;
        self.sent(log::Source::User, sql);
        self.tx_command = Some(command);
        self.message = format!("{sql}...");
        Ok(())
    }

    /// Refuses to drop the connection while a transaction is open: that would roll it back.
    fn check_no_transaction(&self) -> Result<()> {
        if self.conns[self.active].tx_open {
            bail!(t!(
                "a transaction is open ({changes}); sql commit or sql rollback first",
                changes = changes(self.conns[self.active].tx_changes)
            ));
        }
        Ok(())
    }

    /// Notes whether a transaction is open after a statement, counting the rows it changed.
    fn track_transaction(&mut self, result: &std::result::Result<QueryResult, String>) {
        let open = self.conns[self.active]
            .worker
            .as_ref()
            .is_some_and(Worker::in_transaction);
        if !open || !self.conns[self.active].tx_open {
            self.conns[self.active].tx_changes = 0;
        }
        if open {
            if let Ok(result) = result {
                self.conns[self.active].tx_changes += result.affected_rows;
            }
        }
        self.conns[self.active].tx_open = open;
    }

    /// `sql go <table>`: asks how the table's rows are found again (for editing), then
    /// shows its first page.
    fn open_data(&mut self, table: &str) -> Result<()> {
        if table.is_empty() {
            bail!(t!("usage: sql go <table>"));
        }
        if self.confirm_write {
            bail!(t!("confirm or reject writable mode first"));
        }
        self.check_no_edits()?;
        let sql = edits::key_query(table);
        self.statement_worker()?
            .execute_read_only(sql.clone(), robotou_sql::MAX_ROWS)?;
        self.sent(log::Source::Schema, &sql);
        self.replace_result(None);
        self.result_kind = ResultKind::DataKey(DataView::new(table));
        self.message = t!("Loading... Esc cancels.");
        Ok(())
    }

    /// The table's key arrived: keep it for editing (or why it cannot be edited), then load
    /// the first page.
    fn key_loaded(&mut self, mut view: DataView, result: std::result::Result<QueryResult, String>) {
        // The query itself failed (or was cancelled): stop here.
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                self.message = t!("Query failed: {err}", err);
                return;
            }
        };
        match edits::key_from(&result) {
            Ok(key) => {
                if let edits::Key::Rowid(name) = &key {
                    view.rowid = Some(name.clone());
                }
                self.edits = Some(Edits::new(&view.table, key));
                self.not_editable = None;
            }
            Err(err) => {
                self.edits = None;
                self.not_editable = Some(format!("{err:#}"));
            }
        }
        if let Err(err) = self.load_page(view, true) {
            self.message = t!("Error: {err}", err = format!("{err:#}"));
        }
    }

    /// Refuses what would drop the data view's unsaved edits.
    fn check_no_edits(&self) -> Result<()> {
        match &self.edits {
            Some(edits) if !edits.is_empty() => bail!(t!(
                "{count} unsaved edits to {table}; sql save or sql discard first",
                count = edits.count(),
                table = edits.table
            )),
            _ => Ok(()),
        }
    }

    /// Whether the data view's rows can be edited now, and why not.
    fn check_editable(&self) -> Result<()> {
        if self.result_kind != ResultKind::Data {
            bail!(t!(
                "edit a table in the data view: v on a sql tables row, or sql go <table>"
            ));
        }
        if let Some(why) = &self.not_editable {
            bail!(t!("this table cannot be edited: {why}", why));
        }
        if self.busy() {
            bail!(t!("wait for the operation to finish first"));
        }
        if self.conns[self.active].mode == OpenMode::ReadOnly {
            bail!(t!("editing needs writable mode: sql writable"));
        }
        self.edits.as_ref().context(t!("open the table again"))?;
        Ok(())
    }

    /// The selected row (a row of the page, or a new row after them), the selected column and
    /// the cell's value as loaded (NULL for a new row), or why it cannot be edited now.
    fn edit_target(&self) -> Result<(RowRef, String, Cell)> {
        self.check_editable()?;
        let edits = self.edits.as_ref().expect("checked");
        let result = self.result.as_ref().context(t!("no rows"))?;
        let column = result
            .columns
            .get(self.col)
            .context(t!("no column"))?
            .clone();
        if let Some(row) = result.rows.get(self.selected) {
            let key = edits.row_key(&result.columns, row)?;
            return Ok((RowRef::Existing(key), column, row[self.col].clone()));
        }
        let new = self.selected - result.rows.len();
        if new >= edits.new_rows() {
            bail!(t!("no row is selected"));
        }
        Ok((RowRef::New(new), column, Cell::Null))
    }

    /// Enter on a cell of the data view: edit it in place, starting from its pending value.
    fn start_cell_edit(&mut self) -> Result<()> {
        let (row, column, original) = self.edit_target()?;
        let edits = self.edits.as_ref().expect("edit_target checked");
        let pending = match &row {
            RowRef::Existing(key) if edits.is_deleted(key) => {
                bail!(t!("the row is marked deleted; Delete unmarks it"))
            }
            RowRef::Existing(key) => edits.pending(key, &column),
            RowRef::New(i) => edits.new_value(*i, &column),
        };
        let start = match pending {
            Some(edits::Value::Text(text)) => text.clone(),
            Some(edits::Value::Null) => String::new(),
            None => edits::edit_text(&original).context(t!(
                "the result holds only part of this cell (long text or a blob); change it with UPDATE in the draft"
            ))?,
        };
        self.cell_edit = Some(CellEdit {
            row,
            column,
            original,
            text: start.clone(),
            start,
        });
        self.message = t!("Editing: Enter keeps the value, Esc drops it; sql null sets NULL.");
        Ok(())
    }

    /// Keeps the edited value as a pending change (the text as typed; unchanged text is none).
    fn finish_cell_edit(&mut self) {
        let Some(edit) = self.cell_edit.take() else {
            return;
        };
        if edit.text != edit.start {
            if let Some(edits) = self.edits.as_mut() {
                let value = edits::Value::Text(edit.text);
                match edit.row {
                    RowRef::Existing(key) => edits.set(key, &edit.column, value, &edit.original),
                    RowRef::New(i) => edits.set_new(i, &edit.column, value),
                }
            }
        }
        self.data_message();
    }

    /// `sql null`: the selected cell's pending value becomes NULL.
    fn set_null(&mut self) -> Result<()> {
        let (row, column, original) = self.edit_target()?;
        let edits = self.edits.as_mut().expect("edit_target checked");
        match row {
            RowRef::Existing(key) => edits.set(key, &column, edits::Value::Null, &original),
            RowRef::New(i) => edits.set_new(i, &column, edits::Value::Null),
        }
        self.data_message();
        Ok(())
    }

    /// Delete on a row: marks it to be deleted on save, or not any more; a new row goes.
    fn toggle_delete(&mut self) -> Result<()> {
        let (row, _, _) = self.edit_target()?;
        let edits = self.edits.as_mut().expect("edit_target checked");
        match row {
            RowRef::Existing(key) => {
                edits.toggle_delete(key);
            }
            RowRef::New(i) => {
                edits.remove_new(i);
                self.selected = self.selected.min(self.row_count().saturating_sub(1));
            }
        }
        self.data_message();
        Ok(())
    }

    /// `+` / Insert: a new row after the page's rows, selected, at its first column.
    fn add_row(&mut self) -> Result<()> {
        self.check_editable()?;
        let rows = self.result.as_ref().map_or(0, |r| r.rows.len());
        let new = self.edits.as_mut().expect("checked").add_row();
        self.selected = rows + new;
        self.col = 0;
        self.data_message();
        Ok(())
    }

    fn replace_result(&mut self, result: Option<QueryResult>) {
        self.last_query_error = None;
        self.auto_padding = 0;
        self.auto_widths = result
            .as_ref()
            .filter(|_| robotou_core::graphics::cell_size().is_some())
            .map(draw::preferred_widths)
            .unwrap_or_default();
        self.result = result;
        self.result_content.changed();
    }

    /// Rows the results show: the result's, and in the data view the new rows after them.
    fn row_count(&self) -> usize {
        let rows = self.result.as_ref().map_or(0, |r| r.rows.len());
        let new = match (&self.result_kind, &self.edits) {
            (ResultKind::Data, Some(edits)) => edits.new_rows(),
            _ => 0,
        };
        rows + new
    }

    /// `sql save`: shows the statements; Enter runs them.
    fn preview_save(&mut self) -> Result<()> {
        let edits = self
            .edits
            .as_ref()
            .filter(|e| !e.is_empty())
            .context(t!("no unsaved edits"))?;
        if self.busy() || self.confirm_write {
            bail!(t!("wait for the operation to finish first"));
        }
        if self.conns[self.active].mode == OpenMode::ReadOnly {
            bail!(t!("saving needs writable mode: sql writable"));
        }
        self.confirm_save = Some(edits.statements());
        self.decision.reset();
        Ok(())
    }

    /// Runs the previewed statements in a savepoint: the first failure, or a statement that
    /// does not change exactly one row, rolls them all back.
    fn start_save(&mut self) -> Result<()> {
        let statements = self.confirm_save.take().context(t!("nothing to save"))?;
        let changes = statements.len();
        let mut queue: VecDeque<(String, bool)> =
            statements.into_iter().map(|sql| (sql, true)).collect();
        queue.push_front((format!("SAVEPOINT {}", edits::SAVEPOINT), false));
        queue.push_back((format!("RELEASE {}", edits::SAVEPOINT), false));
        self.save = Some(Save {
            queue,
            step: 0,
            check: false,
            changes,
            failed: None,
        });
        self.save_next();
        Ok(())
    }

    /// Sends the save's next statement, or ends the save when none is left.
    fn save_next(&mut self) {
        let Some(next) = self.save.as_mut().map(|save| save.queue.pop_front()) else {
            return;
        };
        let Some((sql, check)) = next else {
            self.save_ended();
            return;
        };
        let started = self
            .statement_worker()
            .and_then(|worker| worker.execute(sql.clone()));
        match started {
            Ok(()) => {
                let save = self.save.as_mut().expect("a save is running");
                save.check = check;
                self.message = t!(
                    "Saving: {step} of {changes}... Esc cancels.",
                    step = save.step,
                    changes = save.changes
                );
                self.sent(log::Source::Edit, &sql);
            }
            Err(err) => {
                let save = self.save.as_mut().expect("a save is running");
                save.failed.get_or_insert_with(|| format!("{err:#}"));
                save.queue.clear();
                self.save_ended();
            }
        }
    }

    /// A statement of the save finished.
    fn save_finished(&mut self, result: std::result::Result<QueryResult, String>) {
        let Some(save) = self.save.as_mut() else {
            return;
        };
        let error = match result {
            Err(err) => Some(err),
            Ok(r) if save.check && r.affected_rows != 1 => Some(t!(
                "it changed {affected_rows} rows, not 1: the row is not as it was loaded",
                affected_rows = r.affected_rows
            )),
            Ok(_) => None,
        };
        match (error, &save.failed) {
            (Some(err), None) => {
                save.failed = Some(if save.step == 0 {
                    t!("the save could not start: {err}", err)
                } else if save.step > save.changes {
                    // RELEASE: a deferred constraint, say, failed at commit.
                    t!("ending the save failed: {err}", err)
                } else {
                    t!(
                        "change {step} of {changes} failed: {err}",
                        step = save.step,
                        changes = save.changes,
                        err
                    )
                });
                save.queue.clear();
                if save.step > 0 {
                    save.queue
                        .push_back((format!("ROLLBACK TO {}", edits::SAVEPOINT), false));
                    save.queue
                        .push_back((format!("RELEASE {}", edits::SAVEPOINT), false));
                }
            }
            (Some(err), Some(failed)) => {
                save.failed = Some(t!("{failed} (and undoing it failed: {err})", failed, err));
            }
            (None, _) => {}
        }
        save.step += 1;
        self.save_next();
    }

    fn save_ended(&mut self) {
        let Some(save) = self.save.take() else {
            return;
        };
        if let Some(failed) = save.failed {
            self.message = t!("Nothing saved: {failed}. The edits are kept.", failed);
            return;
        }
        if let Some(edits) = self.edits.as_mut() {
            *edits = Edits::new(&edits.table.clone(), edits.key.clone());
        }
        let mut saved = if save.changes == 1 {
            t!("Saved 1 change")
        } else {
            t!("Saved {n} changes", n = save.changes)
        };
        if self.conns[self.active].tx_open {
            saved.push_str(tr(" in the open transaction; sql commit writes them"));
        }
        if let Some(view) = self.data.clone() {
            if let Err(err) = self.load_page(view, false) {
                self.message = t!(
                    "{saved}; reloading failed: {err}",
                    saved,
                    err = format!("{err:#}")
                );
                return;
            }
        }
        self.message = format!("{saved}. {}", tr("Reloading..."));
        self.data_note = Some(saved);
    }

    /// The data view's status line: where it is, its keys, and unsaved edits.
    fn data_message(&mut self) {
        let Some(view) = &self.data else {
            return;
        };
        let rows = self.result.as_ref().map_or(0, |r| r.rows.len());
        let mut message = self
            .data_note
            .take()
            .map(|note| format!("{note}. "))
            .unwrap_or_default();
        message.push_str(&format!(
            "{} · {}",
            view.describe(rows),
            tr("n/p: page · s: sort by this column · f: filter")
        ));
        match (&self.edits, &self.not_editable) {
            (Some(edits), _) if self.conns[self.active].mode == OpenMode::ReadWrite => {
                message.push_str(&format!(
                    " · {}",
                    tr("Enter: edit cell · +: new row · Del: delete row")
                ));
                if !edits.is_empty() {
                    message.push_str(&t!(
                        " · {edits} unsaved: sql save or sql discard",
                        edits = edits.count()
                    ));
                }
            }
            (_, Some(why)) => message.push_str(&t!(" · not editable: {why}", why)),
            _ => {}
        }
        self.message = message;
    }

    /// Runs `view`'s page read-only, so a filter cannot write even in writable mode. `fresh`
    /// starts at the first column; paging and sorting keep the columns in view.
    fn load_page(&mut self, view: DataView, fresh: bool) -> Result<()> {
        if self.confirm_write {
            bail!(t!("confirm or reject writable mode first"));
        }
        let sql = view.query();
        self.statement_worker()?
            .execute_read_only(sql.clone(), PAGE_SIZE + 1)?;
        self.cell_edit = None;
        self.sent(log::Source::View, &sql);
        self.data = Some(view);
        self.replace_result(None);
        self.result_kind = ResultKind::Data;
        self.selected = 0;
        self.top = 0;
        if fresh {
            self.left = 0;
            self.col = 0;
        }
        self.message = t!("Loading... Esc cancels.");
        Ok(())
    }

    /// The data view, changed by `change`, loaded again. `change` returns false when there is
    /// nothing to load (no next page, say).
    fn change_view(&mut self, change: impl FnOnce(&mut DataView) -> bool) -> Result<()> {
        let mut view = self
            .data
            .clone()
            .context(t!("open a table with sql go <table> first"))?;
        if !change(&mut view) {
            return Ok(());
        }
        self.load_page(view, false)
    }

    /// `sql sort [column [asc|desc]]`; no arguments clears the sort.
    fn sort_command(&mut self, args: &[String]) -> Result<()> {
        let sort = match args {
            [] => None,
            [column] => Some((column.clone(), true)),
            [column, dir] if dir.eq_ignore_ascii_case("asc") => Some((column.clone(), true)),
            [column, dir] if dir.eq_ignore_ascii_case("desc") => Some((column.clone(), false)),
            _ => bail!(t!("usage: sql sort [column [asc|desc]]")),
        };
        self.change_view(|view| {
            view.set_sort(sort);
            true
        })
    }

    /// Column `column`'s width in the results, its gap included: dragged, or the default.
    fn column_width(&self, column: usize) -> u16 {
        let room = self.result_area.width.max(1);
        let set = match &self.result {
            Some(result) if self.widths.0 == result.columns => self.widths.1.get(column).copied(),
            _ => None,
        };
        set.filter(|&w| w != 0)
            .or_else(|| self.auto_widths.get(column).map(|w| w + self.auto_padding))
            .unwrap_or(COLUMN_WIDTH)
            .clamp(1, room)
    }

    // Share spare room without displacing columns or changing a user-dragged width.
    fn fit_desktop_columns(&mut self) {
        if self.auto_widths.is_empty() || self.resizing.is_some() {
            return;
        }
        let manual = self
            .result
            .as_ref()
            .is_some_and(|r| self.widths.0 == r.columns);
        let mut free = self.result_area.width;
        let mut count = 0;
        for (i, &natural) in self.auto_widths.iter().enumerate() {
            let fixed = if manual { self.widths.1[i] } else { 0 };
            let width = if fixed == 0 {
                count += 1;
                natural
            } else {
                fixed
            };
            let Some(rest) = free.checked_sub(width) else {
                self.auto_padding = 0;
                return;
            };
            free = rest;
        }
        self.left = 0;
        self.auto_padding = free.checked_div(count).unwrap_or_default().min(6);
    }

    /// Sets column `column`'s width, its gap included.
    fn set_column_width(&mut self, column: usize, width: u16) {
        let Some(result) = &self.result else {
            return;
        };
        if self.widths.0 != result.columns {
            self.widths = (result.columns.clone(), vec![0; result.columns.len()]);
        }
        let room = self.result_area.width.max(MIN_COLUMN_WIDTH);
        if let Some(w) = self.widths.1.get_mut(column) {
            *w = width.clamp(MIN_COLUMN_WIDTH, room);
        }
    }

    /// The columns shown from the first one (`left`): each with its pane column and width,
    /// its gap included. Only whole columns, but always at least one.
    fn column_slots(&self) -> Vec<(usize, u16, u16)> {
        let Some(result) = &self.result else {
            return Vec::new();
        };
        let mut slots = Vec::new();
        let mut x = 0u16;
        for column in self.left..result.columns.len() {
            let width = self.column_width(column);
            if !slots.is_empty() && x.saturating_add(width) > self.result_area.width {
                break;
            }
            slots.push((column, self.result_area.x + x, width));
            x = x.saturating_add(width);
        }
        slots
    }

    /// Moves the first column shown so that the cell cursor's column is in view.
    fn follow_column(&mut self) {
        let columns = self.result.as_ref().map_or(0, |r| r.columns.len());
        self.col = self.col.min(columns.saturating_sub(1));
        if self.col < self.left {
            self.left = self.col;
        }
        while self.left < self.col && !self.column_slots().iter().any(|s| s.0 == self.col) {
            self.left += 1;
        }
    }

    /// The column shown at pane column `x` in the results, and whether `x` is its right edge
    /// (the gap after it, where dragging changes its width).
    fn column_at(&self, x: u16) -> Option<(usize, bool)> {
        self.column_slots()
            .into_iter()
            .find(|&(_, at, width)| x >= at && x < at + width)
            .map(|(column, at, width)| (column, width > 1 && x == at + width - 1))
    }

    /// The width that fits column `column`'s header and the rows shown, its gap included.
    fn fitting_width(&self, column: usize) -> u16 {
        use unicode_width::UnicodeWidthStr;
        let Some(result) = &self.result else {
            return COLUMN_WIDTH;
        };
        let header = result
            .columns
            .get(column)
            .map_or(0, |name| name.width() + 2);
        let rows = self.result_area.height.saturating_sub(2) as usize;
        let cells = result
            .rows
            .iter()
            .skip(self.top)
            .take(rows)
            .filter_map(|row| row.get(column))
            .map(|cell| draw::display_cell(cell).width())
            .max()
            .unwrap_or(0);
        u16::try_from(header.max(cells) + 1).unwrap_or(u16::MAX)
    }

    /// The selected cell's value as text, for copying: a string without its quotes; a BLOB
    /// has none.
    fn cell_value(&self) -> Result<(String, bool)> {
        let cell = self
            .result
            .as_ref()
            .and_then(|r| r.rows.get(self.selected))
            .and_then(|row| row.get(self.col))
            .context(t!("No cell is selected"))?;
        Ok(match cell {
            Cell::Null => ("NULL".into(), false),
            Cell::Integer(n) => (n.to_string(), false),
            Cell::Real(n) => (n.to_string(), false),
            Cell::Text { text, truncated } => (text.clone(), *truncated),
            Cell::Blob { .. } => bail!(t!("A BLOB cannot be copied as text")),
        })
    }

    /// `sql copy-cell`: the selected cell's value to the clipboard.
    fn copy_cell(&mut self) -> Result<()> {
        let (text, truncated) = self.cell_value()?;
        let copied = match &mut self.copies {
            Some(copies) => {
                copies.push(text.clone());
                Copied::System
            }
            None => self.editor.copy_to_clipboard(&text),
        };
        self.message = if truncated {
            t!(
                "Copied the cell's first {chars} characters (the rest was not read){note}",
                chars = text.chars().count(),
                note = copied_note(copied)
            )
        } else {
            t!("Copied the cell{note}", note = copied_note(copied))
        };
        Ok(())
    }

    /// Notes the statement just sent to the worker, for the log.
    fn sent(&mut self, source: log::Source, sql: &str) {
        self.running = Some((source, sql.to_string(), Instant::now()));
    }

    /// Keeps a statement the user sent in the open database's history. Failing to write the
    /// history file never stops the query.
    fn remember(&self, sql: &str) {
        let (Some(file), Some(database)) = (&self.history_file, &self.conns[self.active].path)
        else {
            return;
        };
        let saved = History::load(file).and_then(|mut history| {
            history.record(database, sql);
            history.save(file)
        });
        if let Err(err) = saved {
            tracing::warn!("SQL history {} not updated: {err}", file.display());
        }
    }

    /// `sql history [filter]`: this database's statements, newest first, as the result.
    fn show_history(&mut self, filter: &str) -> Result<()> {
        if self.busy() || self.confirm_write {
            bail!(t!("wait for the operation to finish first"));
        }
        let database = self.conns[self.active]
            .path
            .as_ref()
            .context(t!("connect a database first; history is kept per database"))?;
        let file = self
            .history_file
            .as_ref()
            .context(t!("no data folder to keep history in"))?;
        let statements = History::load(file)
            .with_context(|| t!("cannot read SQL history {file}", file = file.display()))?
            .matches(database, filter);
        let rows = statements
            .iter()
            .enumerate()
            .map(|(i, sql)| {
                let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                vec![
                    Cell::Integer(i as i64 + 1),
                    Cell::Text {
                        text: flat,
                        truncated: false,
                    },
                ]
            })
            .collect();
        self.message = if statements.is_empty() {
            t!("No statements in this database's history match.")
        } else {
            t!(
                "{n} statements, newest first. Enter puts one into the draft.",
                n = statements.len()
            )
        };
        self.history_rows = statements;
        self.replace_result(Some(QueryResult {
            columns: vec!["#".into(), "statement".into()],
            rows,
            truncated: false,
            affected_rows: 0,
            elapsed: std::time::Duration::ZERO,
        }));
        self.result_kind = ResultKind::History;
        self.focus_results();
        self.selected = 0;
        self.top = 0;
        self.left = 0;
        self.col = 0;
        Ok(())
    }

    /// Adds history row `row` at the end of the draft, on its own line, with the cursor after
    /// it so Ctrl+Enter runs it.
    fn insert_from_history(&mut self, row: usize, ctx: &mut Ctx) {
        let Some(sql) = self.history_rows.get(row).cloned() else {
            return;
        };
        self.editor
            .handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL), ctx);
        let draft = self.draft();
        let text = if draft.is_empty() || draft.ends_with('\n') {
            sql
        } else {
            format!("\n{sql}")
        };
        self.editor.run_command("editor.insert_text", &[text], ctx);
        self.focus_draft();
        self.message = t!("Statement added to the draft; Ctrl+Enter runs it.");
    }

    /// The selection and where it starts in the draft (bytes), if there is one.
    fn selection(&self) -> Option<(String, usize)> {
        let text = self.editor.selection_text()?;
        let buffer = self.editor.active_buffer()?;
        let (start, _) = buffer.selection()?;
        Some((text, buffer.rope.char_to_byte(buffer.char_index(start))))
    }

    /// The selection, else the statement under the cursor (or the nearest one before it), and
    /// where it starts in the draft.
    fn statement_to_run(&self) -> Result<(String, usize)> {
        if let Some(selection) = self.selection() {
            return Ok(selection);
        }
        let buffer = self
            .editor
            .active_buffer()
            .context(t!("enter a SQL statement"))?;
        let offset = buffer.rope.char_to_byte(
            buffer
                .char_index(buffer.cursor)
                .min(buffer.rope.len_chars()),
        );
        let statements = split::split(&buffer.rope.to_string());
        split::statement_at(&statements, offset)
            .map(|s| (s.text.clone(), s.range.start))
            .context(t!("enter a SQL statement"))
    }

    /// Runs every statement of the selection, or of the draft, one after another.
    fn run_all(&mut self) -> Result<()> {
        let (text, base) = self.selection().unwrap_or_else(|| (self.draft(), 0));
        let statements = split::split(&text)
            .into_iter()
            .map(|s| (s.text, Some(base + s.range.start)))
            .collect();
        self.run_statements(statements)
    }

    /// `sql.run_text`: SQL typed in the command bar, run statement by statement like run all;
    /// the draft is left alone.
    fn run_text(&mut self, text: &str) -> Result<()> {
        let statements = split::split(text)
            .into_iter()
            .map(|s| (s.text, None))
            .collect();
        self.run_statements(statements)
    }

    /// Runs `statements` one after another on the worker, stopping at the first error.
    fn run_statements(&mut self, statements: VecDeque<(String, Option<usize>)>) -> Result<()> {
        let Some((first, from)) = statements.front().cloned() else {
            bail!(t!("enter a SQL statement"));
        };
        self.execute_sql(first, ResultKind::Query)?;
        self.sent_from = from;
        self.batch_total = statements.len();
        self.batch_number = 1;
        self.batch = statements;
        self.batch.pop_front();
        self.batch_message();
        Ok(())
    }

    fn batch_message(&mut self) {
        if self.batch_total > 1 {
            self.message = t!("Running statement {batch_number} of {batch_total}... Esc cancels the rest; completed statements are not undone.", batch_number = self.batch_number, batch_total = self.batch_total);
        }
    }

    fn end_batch(&mut self) {
        self.batch.clear();
        self.batch_number = 0;
        self.batch_total = 0;
    }

    /// The last result as `format`, or why it cannot be exported.
    fn export(&self, format: Format, table: &str) -> Result<export::Export> {
        let result = self
            .result
            .as_ref()
            .context(t!("no result to copy; run a query first"))?;
        export::export(result, format, table)
    }

    /// `sql copy <format> [table]`: the last result on the clipboard. The draft's clipboard
    /// keeps it too, so Ctrl+V in the draft works without a system clipboard.
    fn copy(&mut self, args: &[String]) -> Result<()> {
        let usage = t!("usage: sql copy <csv|json|md|sql> [table]");
        let format = args
            .first()
            .and_then(|a| Format::parse(a))
            .context(usage.clone())?;
        if args.len() > 1 && format != Format::Inserts {
            bail!(t!("{usage}; a table is named only for sql", usage));
        }
        let table = args.get(1..).map(|a| a.join(" ")).unwrap_or_default();
        let table = if table.is_empty() {
            INSERT_TABLE
        } else {
            &table
        };
        let out = self.export(format, table)?;
        let copied = match &mut self.copies {
            Some(copies) => {
                copies.push(out.text.clone());
                Copied::System
            }
            None => self.editor.copy_to_clipboard(&out.text),
        };
        self.message = t!(
            "Copied {what}{note}",
            what = out.summary(format),
            note = copied_note(copied)
        );
        Ok(())
    }

    /// `sql export <format> <path>`: the last result written to a new file. INSERTs name the
    /// table after the file (`users.sql` gives `users`).
    fn export_file(&mut self, args: &[String]) -> Result<()> {
        let usage = t!("usage: sql export <csv|json|md|sql> <new-path>");
        let format = args
            .first()
            .and_then(|a| Format::parse(a))
            .context(usage.clone())?;
        let path = args.get(1..).map(|a| a.join(" ")).unwrap_or_default();
        if path.is_empty() {
            bail!(usage);
        }
        let path = robotou_core::cmdline::expand_home(&path);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        let table = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| INSERT_TABLE.into());
        let out = self.export(format, &table)?;
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| {
                t!(
                    "cannot create {path} (existing files are not overwritten)",
                    path = path.display()
                )
            })?;
        file.write_all(out.text.as_bytes())
            .with_context(|| t!("writing {path}", path = path.display()))?;
        self.message = t!(
            "Wrote {what} to {path}",
            what = out.summary(format),
            path = path.display()
        );
        Ok(())
    }

    /// `sql_query` from the agent (`request` is JSON: `chat_id`, `call_id`, `sql`, `max_rows`):
    /// runs the statement read-only on the worker. The user's draft and results are left alone.
    /// Answered at once when nothing can run.
    fn agent_query(&mut self, request: &str, ctx: &mut Ctx) {
        let request: Value = serde_json::from_str(request).unwrap_or(Value::Null);
        let chat_id = request["chat_id"].as_u64().unwrap_or(0);
        let call_id = request["call_id"].as_str().unwrap_or_default().to_string();
        let max_rows = request["max_rows"]
            .as_u64()
            .map_or(AGENT_ROWS, |n| (n as usize).clamp(1, AGENT_MAX_ROWS));
        let sql = request["sql"].as_str().unwrap_or_default().to_string();
        let refusal = if !self.conns[self.active].connected {
            Some("no database is open in the sql tab; the user opens one with sql connect <path>")
        } else if self.busy() || self.confirm_write {
            Some("the sql tab is busy with the user's query; try again when it finishes")
        } else {
            None
        };
        if let Some(why) = refusal {
            answer(ctx, chat_id, call_id, false, why.to_string());
            return;
        }
        let started = self
            .statement_worker()
            .and_then(|worker| worker.execute_read_only(sql.clone(), max_rows));
        match started {
            Ok(()) => {
                self.sent(log::Source::Agent, &sql);
                self.agent = Some(AgentCall {
                    chat_id,
                    call_id,
                    max_rows,
                });
                self.message = t!("Running the agent's read-only query...");
            }
            Err(err) => answer(ctx, chat_id, call_id, false, format!("{err:#}")),
        }
    }

    fn database_name(&self) -> String {
        self.conns[self.active]
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn busy(&self) -> bool {
        self.conns[self.active].opening
            || !self.batch.is_empty()
            || self.save.is_some()
            || self.conns[self.active]
                .worker
                .as_ref()
                .is_some_and(Worker::is_busy)
    }

    /// The one gate before any statement starts on the active connection.
    fn statement_worker(&mut self) -> Result<&mut Worker> {
        let held = self.conns[self.active].path.as_deref().is_some_and(|path| {
            let path = local_name(path);
            self.remote_deletes
                .iter()
                .any(|deleted| path.starts_with(deleted))
        });
        if held {
            bail!(t!(
                "the database is being deleted on the host; wait for it to finish"
            ));
        }
        self.conns[self.active]
            .worker
            .as_mut()
            .context(t!("connect a database first"))
    }

    fn connect(&mut self, path: PathBuf, mode: OpenMode, create: bool) -> Result<()> {
        if self.busy() {
            bail!(t!("cancel or disconnect the active operation first"));
        }
        self.check_no_transaction()?;
        self.check_no_edits()?;
        let path = self.workspace_root.join(path);
        if self.conns[self.active].path.as_ref() != Some(&path) {
            self.data = None;
            self.edits = None;
            self.not_editable = None;
        }
        // The new connection reads the schema when it opens.
        *self.schema.borrow_mut() = Schema::default();
        self.cell_edit = None;
        let worker = if create {
            Worker::create(path.clone())?
        } else {
            Worker::open(path.clone(), mode)?
        };
        self.conns[self.active].worker = Some(worker);
        self.conns[self.active].schema_read = false;
        self.conns[self.active].mirrored = false;
        self.end_batch();
        self.running = None;
        self.conns[self.active].path = Some(path);
        self.conns[self.active].mode = mode;
        self.conns[self.active].connected = false;
        self.conns[self.active].opening = true;
        self.confirm_write = false;
        self.replace_result(None);
        self.message = t!("Opening database...");
        Ok(())
    }

    /// `sql connect <path>`, `sql create <path>`: the database gets its own connection, read
    /// only. One already in the list is switched to (and reopened when it is closed); the active
    /// one is reopened (dropping writable mode); a new one is added beside the others, which
    /// stay open.
    fn open_database(&mut self, path: PathBuf, create: bool) -> Result<()> {
        let path = if self.remote {
            path
        } else {
            robotou_core::cmdline::expand_home(&path.to_string_lossy())
        };
        let path = self.workspace_root.join(path);
        let known = self
            .conns
            .iter()
            .position(|c| c.path.as_ref() == Some(&path));
        match known {
            Some(i) if !create => {
                if i != self.active {
                    self.switch(i)?;
                    if self.conns[i].worker.is_some() {
                        return Ok(());
                    }
                }
            }
            _ if self.conns[self.active].path.is_some() => {
                // A new database beside the others.
                self.check_can_switch()?;
                self.conns.push(Conn::default());
                self.switch(self.conns.len() - 1)?;
            }
            _ => {}
        }
        self.connect(path, OpenMode::ReadOnly, create)?;
        self.apply_saved();
        self.tree.set_conn(&self.conns[self.active], true);
        Ok(())
    }

    fn focus_results(&mut self) {
        self.results_focus = true;
        self.tree.focus = false;
    }

    fn focus_draft(&mut self) {
        self.results_focus = false;
        self.tree.focus = false;
    }

    /// F6: the tree (when shown), the draft, the results, in turn.
    fn cycle_focus(&mut self) {
        if self.tree.focus {
            self.tree.focus = false;
            self.focus_draft();
        } else if !self.results_focus {
            self.focus_results();
        } else {
            self.results_focus = false;
            self.tree.focus = self.tree.open;
        }
    }

    /// Alt+B, `sql tree`: shows the tree with the focus, or hides it.
    fn toggle_tree(&mut self) {
        self.tree.open = !self.tree.open;
        self.tree.focus = self.tree.open;
        if self.tree.focus {
            self.results_focus = false;
        }
    }

    /// Refuses to leave the active connection while it is in use or has unsaved edits.
    fn check_can_switch(&self) -> Result<()> {
        if self.busy() || self.confirm_write || self.confirm_save.is_some() {
            bail!(t!("wait for the operation to finish first"));
        }
        self.check_no_edits()
    }

    /// Makes connection `i` the active one. Its transaction, if any, stays as it is; the
    /// results and the data view, which belong to the one left, are cleared.
    fn switch(&mut self, i: usize) -> Result<()> {
        if i == self.active {
            return Ok(());
        }
        self.check_can_switch()?;
        self.active = i;
        self.data = None;
        self.edits = None;
        self.not_editable = None;
        self.cell_edit = None;
        self.replace_result(None);
        self.result_kind = ResultKind::Query;
        self.clear_error_mark();
        *self.schema.borrow_mut() = self.conns[i].schema.clone();
        let conn = &self.conns[i];
        self.message = t!(
            "Now on {name} ({number} of {all}){note}.",
            name = conn.name(),
            number = i + 1,
            all = self.conns.len(),
            note = if conn.worker.is_none() {
                tr("; closed: sql connect opens it")
            } else if conn.tx_open {
                tr("; a transaction is open")
            } else {
                ""
            }
        );
        Ok(())
    }

    /// `sql use [number|name]`: switches connection (opening it when it is closed); without
    /// an argument, lists them.
    fn use_command(&mut self, which: &str) -> Result<()> {
        if which.is_empty() {
            let list: Vec<String> = self
                .conns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    format!(
                        "{}{} {}{}",
                        if i == self.active { "▸" } else { "" },
                        i + 1,
                        c.name(),
                        if c.tx_open { " ●" } else { "" }
                    )
                })
                .collect();
            self.message = t!(
                "Connections: {list}. sql use <number|name>",
                list = list.join(", ")
            );
            return Ok(());
        }
        let i = which
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|&i| i < self.conns.len())
            .or_else(|| {
                self.conns.iter().position(|c| {
                    c.name().eq_ignore_ascii_case(which)
                        || c.path.as_deref() == Some(std::path::Path::new(which))
                })
            })
            .with_context(|| t!("no connection {which}; sql use lists them", which))?;
        self.switch(i)?;
        match self.conns[i].path.clone() {
            Some(path) if self.conns[i].worker.is_none() => {
                self.connect(path, OpenMode::ReadOnly, false)
            }
            _ => Ok(()),
        }
    }

    fn disconnect(&mut self) {
        self.disconnect_when_idle = false;
        if self.conns.len() > 1 {
            // Another connection takes over; this one goes from the list.
            let closed = self.conns.remove(self.active);
            let name = closed.name();
            drop(closed);
            self.end_batch();
            self.running = None;
            self.tx_command = None;
            self.confirm_write = false;
            self.save = None;
            self.confirm_save = None;
            self.active = self.active.min(self.conns.len() - 1);
            let next = self.active;
            self.data = None;
            self.edits = None;
            self.not_editable = None;
            self.cell_edit = None;
            self.replace_result(None);
            self.result_kind = ResultKind::Query;
            self.clear_error_mark();
            *self.schema.borrow_mut() = self.conns[next].schema.clone();
            self.message = t!(
                "Closed {name}; now on {next}.",
                name,
                next = self.conns[next].name()
            );
            return;
        }
        // Worker::drop requests cancellation and detaches: never join the UI thread. An open
        // transaction is rolled back with the connection; callers check first.
        self.conns[self.active].worker = None;
        self.conns[self.active].tx_open = false;
        self.conns[self.active].tx_changes = 0;
        self.tx_command = None;
        self.cell_edit = None;
        self.confirm_save = None;
        self.save = None;
        *self.schema.borrow_mut() = Schema::default();
        self.end_batch();
        self.running = None;
        self.conns[self.active].connected = false;
        self.conns[self.active].opening = false;
        self.conns[self.active].mode = OpenMode::ReadOnly;
        self.confirm_write = false;
        self.replace_result(None);
        self.message = t!("Disconnected; draft preserved. sql connect to reconnect read-only.");
    }

    fn execute_sql(&mut self, sql: String, kind: ResultKind) -> Result<()> {
        self.execute_sql_with(sql, kind, None)
    }

    /// Like [`SqlPane::execute_sql`], with values for the statement's parameters.
    fn execute_sql_with(
        &mut self,
        sql: String,
        kind: ResultKind,
        params: Option<Vec<robotou_sql::Param>>,
    ) -> Result<()> {
        if self.confirm_write {
            bail!(t!("confirm or reject writable mode first"));
        }
        if sql.trim().is_empty() {
            bail!(t!("enter a SQL statement"));
        }
        let worker = self.statement_worker()?;
        match params {
            Some(params) => worker.execute_with(sql.clone(), params)?,
            None if kind == ResultKind::Tables => worker.execute_and_read_schema(sql.clone())?,
            None => worker.execute(sql.clone())?,
        }
        self.sent_from = None;
        self.clear_error_mark();
        if kind == ResultKind::Query {
            self.remember(&sql);
            self.sent(log::Source::User, &sql);
        } else {
            self.sent(log::Source::Schema, &sql);
        }
        self.replace_result(None);
        self.result_kind = kind;
        self.selected = 0;
        self.top = 0;
        self.left = 0;
        self.col = 0;
        self.message = t!("Running... Esc cancels; cancellation is not undo.");
        Ok(())
    }

    /// Runs the statement of the parameters form with the values typed there.
    fn run_with_params(&mut self) -> Result<()> {
        let form = self.params.clone().context(t!("no form"))?;
        let params = form.params();
        if let Err(err) = self.execute_sql_with(form.sql.clone(), ResultKind::Query, Some(params)) {
            self.end_batch();
            return Err(err);
        }
        self.params = None;
        for (name, value) in form.names.iter().zip(&form.values) {
            self.param_values.insert(name.clone(), value.clone());
        }
        self.sent_from = form.from;
        Ok(())
    }

    fn execute_draft(&mut self) -> Result<()> {
        let (text, from) = self.statement_to_run()?;
        self.execute_sql(text, ResultKind::Query)?;
        self.sent_from = Some(from);
        Ok(())
    }

    fn draft(&self) -> String {
        self.editor
            .active_buffer()
            .map(|b| b.rope.to_string())
            .unwrap_or_default()
    }

    /// `sql tables`, which also reads the schema for autocomplete again (another connection
    /// may have changed it).
    fn tables(&mut self) -> Result<()> {
        self.execute_sql("SELECT name, type FROM sqlite_schema WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*' ORDER BY name".into(), ResultKind::Tables)
    }

    fn columns(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            bail!(t!("usage: sql columns <table>"));
        }
        self.execute_sql(
            format!(
                "SELECT cid, name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('{}')",
                name.replace('\'', "''")
            ),
            ResultKind::Columns,
        )
    }

    /// `sql structure <table>`: columns, indexes, keys both ways, triggers, checks, CREATE.
    fn structure(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            bail!(t!("usage: sql structure <table>"));
        }
        self.execute_sql(
            robotou_sql::structure::query(name),
            ResultKind::Structure(name.to_string()),
        )
    }

    /// The text of column `column` of the selected result row, if it is whole text.
    /// The table "show all rows" is for, with its database: the one selected in the tables
    /// tree (or whose column is), else the one selected in the `sql tables` list, else the
    /// one the data view shows.
    fn chosen_table(&self) -> Option<(usize, String)> {
        if self.results_focus && !self.tree.focus {
            if self.result_kind == ResultKind::Tables {
                return self.selected_text(0).map(|t| (self.active, t));
            }
            if let Some(view) = &self.data {
                return Some((self.active, view.table.clone()));
            }
        }
        if self.tree.open {
            let nodes = self.tree.nodes(&self.conns, &self.saved);
            if let Some(tree::Node::Table(c, t) | tree::Node::Column(c, t, _)) =
                nodes.get(self.tree.selected)
            {
                return Some((*c, self.conns[*c].schema.tables[*t].name.clone()));
            }
        }
        if self.result_kind == ResultKind::Tables {
            return self.selected_text(0).map(|t| (self.active, t));
        }
        self.data
            .as_ref()
            .map(|view| (self.active, view.table.clone()))
    }

    fn selected_text(&self, column: usize) -> Option<String> {
        match self.result.as_ref()?.rows.get(self.selected)?.get(column)? {
            Cell::Text {
                text,
                truncated: false,
            } => Some(text.clone()),
            _ => None,
        }
    }

    fn report(&mut self, result: Result<()>, ctx: &mut Ctx) {
        if let Err(err) = result {
            self.message = t!("Error: {err}", err = format!("{err:#}"));
            ctx.notify(self.message.clone());
        }
    }

    fn command(&mut self, id: &str, args: &[String]) -> Result<()> {
        if !args.is_empty()
            && !matches!(
                id,
                "sql.connect"
                    | "sql.create"
                    | "sql.use"
                    | "sql.forget_connection"
                    | "sql.columns"
                    | "sql.copy"
                    | "sql.export"
                    | "sql.history"
                    | "sql.structure"
                    | "sql.data"
                    | "sql.filter"
                    | "sql.sort"
            )
        {
            bail!(t!(
                "this SQL command does not accept arguments; edit/select SQL in the draft"
            ));
        }
        match id {
            "sql.connect" | "sql.create" => {
                let mut locked = false;
                let path = if args.is_empty() && id == "sql.connect" {
                    self.conns[self.active]
                        .path
                        .clone()
                        .context(t!("usage: sql connect <path>"))?
                } else {
                    if args.is_empty() {
                        bail!(t!("usage: sql create <new-path>"));
                    }
                    let target = target::parse(&args.join(" "), self.remote, id == "sql.create")?;
                    locked = target.read_only;
                    PathBuf::from(target.path)
                };
                if args.is_empty() {
                    self.connect(path, OpenMode::ReadOnly, false)
                } else {
                    self.open_database(path, id == "sql.create")?;
                    if locked && self.conns[self.active].mode == OpenMode::ReadWrite {
                        let path = self.conns[self.active].path.clone().expect("open");
                        self.connect(path, OpenMode::ReadOnly, false)?;
                    }
                    self.conns[self.active].uri_read_only = locked;
                    Ok(())
                }
            }
            "sql.use" => self.use_command(&args.join(" ")),
            "sql.disconnect" => {
                if !self.conns[self.active].opening {
                    self.check_no_transaction()?;
                    self.check_no_edits()?;
                }
                let busy = self.conns[self.active].opening
                    || self.conns[self.active]
                        .worker
                        .as_ref()
                        .is_some_and(Worker::is_busy);
                if busy {
                    self.batch.clear();
                    if let Some(worker) = &self.conns[self.active].worker {
                        worker.cancel();
                    }
                    self.disconnect_when_idle = true;
                    self.message = t!("Cancellation requested (completed writes are not undone).");
                } else {
                    self.disconnect();
                }
                Ok(())
            }
            "sql.null" => self.set_null(),
            "sql.edit_cell" => self.start_cell_edit(),
            "sql.save" => self.preview_save(),
            "sql.discard" => {
                let edits = self
                    .edits
                    .as_mut()
                    .filter(|e| !e.is_empty())
                    .context(t!("no unsaved edits"))?;
                let count = edits.count();
                *edits = Edits::new(&edits.table.clone(), edits.key.clone());
                self.cell_edit = None;
                self.selected = self.selected.min(self.row_count().saturating_sub(1));
                self.data_message();
                self.message = t!(
                    "Discarded {count} unsaved edits. {message}",
                    count,
                    message = self.message
                );
                Ok(())
            }
            "sql.new_connection" => self.new_connection(),
            "sql.edit_connection" => self.edit_connection(),
            "sql.forget_connection" => self.forget_connection(&args.join(" ")),
            "sql.demo" => self.demo(),
            "sql.begin" => self.transaction(TxCommand::Begin),
            "sql.commit" => self.transaction(TxCommand::Commit),
            "sql.rollback" => self.transaction(TxCommand::Rollback),
            "sql.writable" => {
                if self.busy() {
                    bail!(t!("wait for the operation to finish first"));
                }
                if !self.conns[self.active].connected {
                    bail!(t!("connect a database first"));
                }
                if self.conns[self.active].uri_read_only {
                    bail!(t!("This connection string requires read-only mode."));
                }
                if self.conns[self.active].locked {
                    bail!(t!("saved as read only in connections.toml (sql edit)"));
                }
                self.check_no_transaction()?;
                self.confirm_write = true;
                self.decision.reset();
                self.message =
                    tr("SQL may permanently change or delete data. Cancellation is not undo.")
                        .to_string();
                Ok(())
            }
            "sql.readonly" => self.connect(
                self.conns[self.active]
                    .path
                    .clone()
                    .context(t!("connect a database first"))?,
                OpenMode::ReadOnly,
                false,
            ),
            "sql.execute" => self.execute_draft(),
            "sql.run_all" => self.run_all(),
            "sql.cancel" => {
                self.batch.clear();
                if self.conns[self.active].opening {
                    self.disconnect();
                } else if let Some(worker) = &self.conns[self.active].worker {
                    worker.cancel();
                    self.message = t!("Cancellation requested (completed writes are not undone).");
                }
                Ok(())
            }
            "sql.tables" => self.tables(),
            "sql.columns" => self.columns(&args.join(" ")),
            "sql.structure" => self.structure(&args.join(" ")),
            "sql.data" => self.open_data(&args.join(" ")),
            "sql.filter" => {
                let filter = args.join(" ");
                self.change_view(|view| {
                    view.set_filter(&filter);
                    true
                })
            }
            "sql.sort" => self.sort_command(args),
            "sql.copy" => self.copy(args),
            "sql.copy_cell" => self.copy_cell(),
            "sql.history" => self.show_history(&args.join(" ")),
            "sql.export" => self.export_file(args),
            "sql.log" => {
                self.log_open = !self.log_open;
                Ok(())
            }
            "sql.focus" => {
                self.cycle_focus();
                Ok(())
            }
            "sql.tree" => {
                self.toggle_tree();
                Ok(())
            }
            _ => bail!(t!("unknown SQL command: {id}", id)),
        }
    }

    fn move_result(&mut self, step: isize) {
        let max = self.row_count().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(step).min(max);
    }
}

pub fn commands() -> Vec<CommandSpec> {
    [
        (
            "sql.connect",
            "SQL: connect existing file (read-only)",
            "sql connect",
        ),
        ("sql.create", "SQL: create new database", "sql create"),
        (
            "sql.disconnect",
            "SQL: close the active database / cancel",
            "sql close",
        ),
        (
            "sql.new_connection",
            "SQL: add a database (a form: name, file, read only, colour)",
            "sql new",
        ),
        (
            "sql.edit_connection",
            "SQL: edit the active database's saved connection",
            "sql edit",
        ),
        (
            "sql.forget_connection",
            "SQL: remove a saved connection (the file stays)",
            "sql forget",
        ),
        (
            "sql.demo",
            "SQL: open the demo database (made on first use)",
            "sql demo",
        ),
        (
            "sql.tree",
            "SQL: show or hide the tree of databases and tables",
            "sql tree",
        ),
        (
            "sql.use",
            "SQL: switch database (number or name; none lists them)",
            "sql use",
        ),
        (
            "sql.writable",
            "SQL: enable writes (confirmation required)",
            "sql writable",
        ),
        ("sql.readonly", "SQL: reconnect read-only", "sql readonly"),
        (
            "sql.execute",
            "SQL: run selection or statement at cursor",
            "sql run",
        ),
        (
            "sql.run_all",
            "SQL: run every statement in turn",
            "sql run-all",
        ),
        ("sql.cancel", "SQL: cancel operation", "sql cancel"),
        (
            "sql.begin",
            "SQL: begin a transaction (writes wait for commit)",
            "sql begin",
        ),
        (
            "sql.commit",
            "SQL: commit the open transaction",
            "sql commit",
        ),
        (
            "sql.rollback",
            "SQL: roll back the open transaction",
            "sql rollback",
        ),
        ("sql.tables", "SQL: refresh tables and views", "sql tables"),
        ("sql.columns", "SQL: inspect table columns", "sql columns"),
        (
            "sql.structure",
            "SQL: table structure (columns, keys, indexes, CREATE)",
            "sql structure",
        ),
        (
            "sql.data",
            "SQL: browse and edit a table page by page",
            "sql go",
        ),
        (
            "sql.show_rows",
            "SQL: show all rows of the selected table, page by page",
            "sql rows",
        ),
        (
            "sql.edit_cell",
            "SQL: edit the data view's selected cell",
            "sql edit-cell",
        ),
        (
            "sql.null",
            "SQL: set the data view's selected cell to NULL",
            "sql null",
        ),
        (
            "sql.save",
            "SQL: save the data view's edits (shows the statements first)",
            "sql save",
        ),
        (
            "sql.discard",
            "SQL: discard the data view's unsaved edits",
            "sql discard",
        ),
        (
            "sql.filter",
            "SQL: filter the data view (WHERE expression; empty clears)",
            "sql filter",
        ),
        (
            "sql.sort",
            "SQL: sort the data view by a column",
            "sql sort",
        ),
        (
            "sql.copy",
            "SQL: copy result as CSV, JSON, Markdown or INSERTs",
            "sql copy",
        ),
        (
            "sql.copy_cell",
            "SQL: copy the selected cell's value",
            "sql copy-cell",
        ),
        (
            "sql.export",
            "SQL: write result to a new file",
            "sql export",
        ),
        (
            "sql.history",
            "SQL: statements run on this database",
            "sql history",
        ),
        (
            "sql.log",
            "SQL: show or hide the log of statements run",
            "sql log",
        ),
        (
            "sql.focus",
            "SQL: switch query / results focus",
            "sql focus",
        ),
    ]
    .into_iter()
    .map(|(id, title, slash)| {
        let mut spec = CommandSpec::new(id, title).slash(slash);
        if let Some(args) = sql_args(id) {
            spec = spec.args(args);
        }
        // A filter is SQL: its quotes are part of it.
        if id == "sql.filter" {
            spec.raw()
        } else {
            spec
        }
    })
    .collect()
}

/// The arguments of the SQL commands that take some, as shown while typing them.
fn sql_args(id: &str) -> Option<&'static str> {
    Some(match id {
        "sql.connect" => "<path>",
        "sql.create" => "<new-path>",
        "sql.forget" => "[name]",
        "sql.use" => "<number|name>",
        "sql.go" | "sql.data" | "sql.columns" | "sql.structure" => "<table>",
        "sql.filter" => "<expression>",
        "sql.sort" => "[column [asc|desc]]",
        "sql.copy" => "<csv|json|md|sql> [table]",
        "sql.export" => "<csv|json|md|sql> <new-path>",
        "sql.history" => "[words]",
        _ => return None,
    })
}

/// `path` in the form the names of running deletes are compared in.
fn local_name(path: &std::path::Path) -> PathBuf {
    use crate::remote_files::{normalize_local_path, without_verbatim};
    without_verbatim(normalize_local_path(path))
}

impl Pane for SqlPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        if self.panel {
            return vec![Tool::new("+", "sql.open_console", "New connection").args(&["--new"])];
        }
        let connected = self
            .conns
            .get(self.active)
            .is_some_and(|c| c.worker.is_some());
        let running = self.running.is_some();
        vec![
            Tool::new("▶", "sql.execute", "Run the statement at the cursor")
                .enabled(connected && !running),
            Tool::new("▶▶", "sql.run_all", "Run every statement").enabled(connected && !running),
            Tool::new("■", "sql.cancel", "Stop the running statement").enabled(running),
        ]
    }

    fn kind(&self) -> PaneKind {
        if self.panel {
            PaneKind::SqlPanel
        } else {
            PaneKind::Sql
        }
    }
    fn title(&self) -> String {
        if self.panel {
            return "db".into();
        }
        self.console.clone().unwrap_or_else(|| "sql".into())
    }
    fn palette_values(&self, id: &str) -> Vec<String> {
        match id {
            "sql.forget" => self
                .saved
                .databases
                .iter()
                .map(|entry| entry.name.clone())
                .collect(),
            "sql.use" => self
                .conns
                .iter()
                .enumerate()
                .flat_map(|(index, conn)| [(index + 1).to_string(), conn.name()])
                .collect(),
            "sql.go" | "sql.data" | "sql.columns" | "sql.structure" => self
                .conns
                .get(self.active)
                .into_iter()
                .flat_map(|conn| conn.schema.tables.iter().map(|table| table.name.clone()))
                .collect(),
            "sql.sort" => self
                .result
                .as_ref()
                .into_iter()
                .flat_map(|result| result.columns.iter().cloned())
                .collect(),
            "sql.copy" => self
                .conns
                .get(self.active)
                .into_iter()
                .flat_map(|conn| conn.schema.tables.iter().map(|table| table.name.clone()))
                .collect(),
            "sql.history" => self.history_rows.clone(),
            _ => Vec::new(),
        }
    }
    fn palette_value_work(&self, id: &str) -> Option<Box<dyn FnOnce() -> Vec<String> + Send>> {
        if id != "sql.history" {
            return None;
        }
        let file = self.history_file.clone()?;
        let database = self.conns.get(self.active)?.path.clone()?;
        Some(Box::new(move || {
            History::load(&file)
                .map(|history| history.matches(&database, ""))
                .unwrap_or_default()
        }))
    }
    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        match part {
            robotou_core::ScrollbarPart::SqlTree => {
                let nodes = self.tree.nodes(&self.conns, &self.saved);
                self.tree.set_first_row(first, &nodes);
            }
            robotou_core::ScrollbarPart::SqlResult => {
                let total = self.row_count();
                let shown = self.result_area.height.saturating_sub(2) as usize;
                self.top = first.min(total.saturating_sub(shown));
                if self.selected < self.top {
                    self.selected = self.top;
                } else if shown > 0 && self.selected >= self.top + shown {
                    self.selected = self.top + shown - 1;
                }
            }
            robotou_core::ScrollbarPart::SqlDraft => self
                .editor
                .set_scrollbar(robotou_core::ScrollbarPart::Editor, first),
            _ => {}
        }
    }
    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.draw(area, buf, focused, scrollbars);
    }
    fn commands(&self) -> Vec<CommandSpec> {
        commands()
    }
    fn hints(&self) -> Vec<(String, String)> {
        if let Some(form) = &self.wizard {
            return form.hints();
        }
        if self.params.is_some() {
            return crate::hintbar::pairs(&[("Tab", "next field"), ("Enter", "run")]);
        }
        if self.panel {
            return [
                ("Enter", "open in a console"),
                ("→/←", "expand/collapse"),
                ("n", "new connection"),
                ("F5", "refresh"),
                ("Delete", "remove"),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        }
        [
            ("Ctrl+Enter", "run"),
            ("Ctrl+Shift+Enter", "run all"),
            ("Alt+L", "log"),
            ("F6", "tree/query/results"),
            ("Alt+B", "tree"),
            ("Esc", "cancel/menu"),
            ("Ctrl+S", "save session"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect()
    }
    fn menu(&self) -> Vec<MenuItem> {
        let rows = match self.chosen_table() {
            Some((_, table)) => t!("show all rows of {table}", table),
            None => "show all rows of a table…".to_string(),
        };
        [
            ("r", "run statement", "sql.execute"),
            ("u", "run all statements", "sql.run_all"),
            ("m", rows.as_str(), "sql.show_rows"),
            ("b", "tables", "sql.tables"),
            ("c", "connect", "sql.prompt_connect"),
            ("d", "disconnect", "sql.disconnect"),
            ("y", "copy result", "sql.prompt_copy"),
            ("x", "export result", "sql.prompt_export"),
            ("i", "history", "sql.history"),
            ("o", "commit transaction", "sql.commit"),
            ("n", "roll back transaction", "sql.rollback"),
            ("p", "save edits", "sql.save"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.into(),
            label: label.into(),
            command: command.into(),
        })
        .collect()
    }
    fn context_menu(&self) -> Vec<MenuItem> {
        let mut items = Vec::new();
        let item = |key: &str, label: &str, command: &str| MenuItem {
            key: key.into(),
            label: label.into(),
            command: command.into(),
        };
        if self.panel {
            use tree::Node;
            let nodes = self.tree.nodes(&self.conns, &self.saved);
            let selected = nodes.get(self.tree.selected);
            match selected {
                Some(Node::Table(..) | Node::Column(..)) => {
                    items.push(item("m", "Show table data", "sql.panel_open"))
                }
                Some(Node::Saved(_) | Node::Conn(_) | Node::Note(..)) => {
                    items.push(item("o", "Open connection", "sql.panel_open"))
                }
                _ => {}
            }
            if matches!(
                selected,
                Some(Node::Table(..) | Node::Column(..) | Node::Conn(_))
            ) {
                items.push(item("r", "Refresh tables", "sql.panel_refresh"));
            }
            items.push(item("n", "New connection", "sql.open_console --new"));
            return items;
        }
        if self.busy() {
            return vec![item("s", "Stop the running statement", "sql.cancel")];
        }
        let conn = &self.conns[self.active];
        if !conn.connected && self.result.is_none() {
            return vec![
                item("c", "connect", "sql.prompt_connect"),
                item("n", "New connection", "sql.open_console --new"),
            ];
        }
        if self.results_focus && self.result.is_some() {
            items.push(MenuItem {
                key: "v".into(),
                label: "copy cell value".into(),
                command: "sql.copy_cell".into(),
            });
            if self.result_kind == ResultKind::Data && self.check_editable().is_ok() {
                for (key, label, command) in [
                    ("e", "edit cell", "sql.edit_cell"),
                    ("l", "set cell to NULL", "sql.null"),
                ] {
                    items.push(MenuItem {
                        key: key.into(),
                        label: label.into(),
                        command: command.into(),
                    });
                }
            }
        }
        let draft = !self.draft().trim().is_empty();
        let edits = self.edits.as_ref().is_some_and(|e| !e.is_empty());
        items.extend(
            self.menu()
                .into_iter()
                .filter(|i| match i.command.as_str() {
                    "sql.execute" | "sql.run_all" => draft,
                    "sql.commit" | "sql.rollback" => conn.tx_open,
                    "sql.prompt_copy" | "sql.prompt_export" => self.result.is_some(),
                    "sql.save" => edits,
                    "sql.disconnect" => !edits && !conn.tx_open,
                    _ => true,
                }),
        );
        if conn.mode == OpenMode::ReadOnly && !conn.locked && !conn.uri_read_only {
            items.push(item("w", "Enable writes…", "sql.writable"));
        } else if conn.mode == OpenMode::ReadWrite && !conn.tx_open && !edits {
            items.push(item("t", "Begin transaction", "sql.begin"));
            items.push(item("w", "Read only", "sql.readonly"));
        }
        items
    }
    fn tooltip(&self, column: u16, row: u16) -> Option<Vec<String>> {
        if self.tree.area.contains((column, row).into()) {
            return self.tree.sticky.hint((row - self.tree.area.y).into());
        }
        if self.panel || !self.result_area.contains((column, row).into()) {
            return None;
        }
        let result = self.result.as_ref()?;
        let (index, edge) = self.column_at(column)?;
        let name = result.columns.get(index)?;
        if row == self.result_area.y + 1 {
            let mut lines = vec![name.clone()];
            if edge {
                lines.push(tr("Drag to change the width; double-click to fit").to_string());
            } else if self.result_kind == ResultKind::Data {
                lines.push(tr("Click to sort by this column").to_string());
            }
            return Some(lines);
        }
        let line = self.top + usize::from(row.checked_sub(self.result_area.y + 2)?);
        let cell = result.rows.get(line)?.get(index)?;
        let text = draw::display_cell(cell);
        let room = usize::from(self.column_width(index).saturating_sub(1));
        let cut = matches!(
            cell,
            Cell::Text {
                truncated: true,
                ..
            }
        );
        if unicode_width::UnicodeWidthStr::width(text.as_str()) <= room && !cut {
            return None;
        }
        // The whole value, a few lines of it at most.
        const WIDTH: usize = 60;
        const LINES: usize = 8;
        let chars: Vec<char> = text.chars().collect();
        let mut lines: Vec<String> = chars.chunks(WIDTH).map(|c| c.iter().collect()).collect();
        if lines.len() > LINES {
            lines.truncate(LINES);
            lines.push(t!("… {chars} characters in all", chars = chars.len()));
        } else if cut {
            lines.push(tr("(only the start was read)").to_string());
        }
        Some(lines)
    }
    fn unsaved_files(&self) -> Vec<String> {
        let mut unsaved = Vec::new();
        if let Some(edits) = self.edits.as_ref().filter(|e| !e.is_empty()) {
            unsaved.push(t!(
                "{count} unsaved SQL edits to {table}",
                count = edits.count(),
                table = edits.table
            ));
        }
        for conn in self.conns.iter().filter(|c| c.tx_open) {
            unsaved.push(t!(
                "SQL transaction on {name} ({changes}, not committed)",
                name = conn.name(),
                changes = changes(conn.tx_changes)
            ));
        }
        unsaved
    }
    fn save_state(&self) -> Value {
        let connections: Vec<&PathBuf> =
            self.conns.iter().filter_map(|c| c.path.as_ref()).collect();
        // Its place among the ones saved (those with a path).
        let active = self.conns[..self.active]
            .iter()
            .filter(|c| c.path.is_some())
            .count();
        let mut state = json!({
            "connections": connections,
            "active": active,
            "path": self.conns[self.active].path,
            "draft": self.draft(),
        });
        // A console's tab name; the sql tab's pane saves as before.
        if let (Some(console), Some(map)) = (&self.console, state.as_object_mut()) {
            map.insert("console".into(), json!(console));
        }
        state
    }
    fn selection_text(&self) -> Option<String> {
        self.editor.selection_text()
    }
    fn status(&self) -> Option<String> {
        Some(self.message.clone())
    }
    fn wants_esc(&self) -> bool {
        self.confirm_write
            || self.wizard.is_some()
            || self.params.is_some()
            || self.confirm_save.is_some()
            || self.cell_edit.is_some()
            || self.busy()
            || (!self.results_focus && self.editor.wants_esc())
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        if id == "sql.run_text" {
            let result = self.run_text(args.first().map_or("", String::as_str));
            self.report(result, ctx);
            return true;
        }
        if id == "sql.remote_mode" {
            self.remote = args.first().is_some_and(|a| a == "on");
            if let Some(root) = args.get(1) {
                self.workspace_root = PathBuf::from(root);
            }
            if let Some(form) = &mut self.wizard {
                form.set_workspace(&self.workspace_root, !self.remote);
            }
            return true;
        }
        if id == "sql.remote_deletes" {
            self.remote_deletes = args.iter().map(|path| local_name(path.as_ref())).collect();
            return true;
        }
        if id == "sql.agent_query" {
            self.agent_query(args.first().map_or("", String::as_str), ctx);
            return true;
        }
        if self.panel && matches!(id, "sql.panel_open" | "sql.panel_refresh" | "sql.show_rows") {
            let code = if id == "sql.panel_refresh" {
                KeyCode::F(5)
            } else {
                KeyCode::Enter
            };
            return self.tree_key(KeyEvent::new(code, KeyModifiers::NONE), ctx);
        }
        if id == "sql.show_rows" {
            match self.chosen_table() {
                Some((c, table)) => {
                    let result = self.switch(c).and_then(|()| self.open_data(&table));
                    self.report(result, ctx);
                }
                None => ctx.run("cmdline.prefill", vec!["sql go ".into()]),
            }
            return true;
        }
        let prompt = match id {
            "sql.prompt_connect" => Some("sql connect "),
            "sql.prompt_copy" => Some("sql copy "),
            "sql.prompt_export" => Some("sql export "),
            _ => None,
        };
        if let Some(prompt) = prompt {
            ctx.run("cmdline.prefill", vec![prompt.into()]);
            return true;
        }
        if commands().iter().any(|c| c.id.as_str() == id) {
            let result = self.command(id, args);
            self.report(result, ctx);
            return true;
        }
        if id == "editor.save" {
            ctx.run("session.save", vec![]);
            return true;
        }
        if matches!(
            id,
            "editor.insert_text"
                | "editor.complete"
                | "editor.find"
                | "editor.replace"
                | "editor.goto_line"
                | "editor.find_next"
                | "editor.find_prev"
                | "editor.undo"
                | "editor.redo"
                | "editor.duplicate_line"
                | "editor.cursor_next_match"
                | "editor.cursor_remove_last"
                | "editor.cursor_all_matches"
                | "editor.cursor_above"
                | "editor.cursor_below"
                // F2 / Shift+F2: to the error underlined in the draft.
                | "problems.next"
                | "problems.prev"
        ) {
            if !self.confirm_write {
                self.focus_draft();
                return self.editor.run_command(id, args, ctx);
            }
            return true;
        }
        false
    }

    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.confirm_write {
            if key.kind != KeyEventKind::Press {
                return Handled::Yes;
            }
            match key.code {
                KeyCode::Esc => {
                    self.confirm_write = false;
                    self.decision.reset();
                    self.message = t!("Writable mode rejected.");
                }
                KeyCode::PageDown => self.decision.scroll_by(true, self.decision.viewport),
                KeyCode::PageUp => self.decision.scroll_by(false, self.decision.viewport),
                KeyCode::Enter if self.decision.affirmative && self.decision.viewport > 0 => {
                    let result = self.connect(
                        self.conns[self.active]
                            .path
                            .clone()
                            .expect("confirmation has a path"),
                        OpenMode::ReadWrite,
                        false,
                    );
                    self.report(result, ctx);
                }
                KeyCode::Enter => {
                    self.confirm_write = false;
                    self.decision.reset();
                    self.message = t!("Writable mode rejected.");
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Tab
                | KeyCode::BackTab => self.decision.cycle(),
                _ if is_text_field_key(&key) => {}
                _ => return Handled::No,
            }
            return Handled::Yes;
        }
        if let Some(form) = self.params.as_mut() {
            match form.key(key) {
                params::Action::None => {}
                params::Action::Cancel => {
                    self.params = None;
                    self.end_batch();
                    self.message = t!("Not run: it needs values for its parameters.");
                }
                params::Action::Submit => {
                    let result = self.run_with_params();
                    self.report(result, ctx);
                }
                params::Action::Ignored if is_text_field_key(&key) => {}
                params::Action::Ignored => return Handled::No,
            }
            return Handled::Yes;
        }
        if let Some(form) = self.wizard.as_mut() {
            match form.key(key) {
                wizard::Action::None => {}
                wizard::Action::Cancel => self.wizard = None,
                wizard::Action::Submit => {
                    if let Err(err) = self.submit_wizard() {
                        if let Some(form) = self.wizard.as_mut() {
                            form.error = Some(format!("{err:#}"));
                        } else {
                            self.report(Err(err), ctx);
                        }
                    }
                }
                wizard::Action::Ignored if is_text_field_key(&key) => {}
                wizard::Action::Ignored => return Handled::No,
            }
            return Handled::Yes;
        }
        if self.confirm_save.is_some() {
            if key.kind != KeyEventKind::Press {
                return Handled::Yes;
            }
            match key.code {
                KeyCode::Esc => {
                    self.confirm_save = None;
                    self.decision.reset();
                    self.data_message();
                }
                KeyCode::Enter if self.decision.affirmative && self.decision.viewport > 0 => {
                    let result = self.start_save();
                    self.report(result, ctx);
                }
                KeyCode::Enter => {
                    self.confirm_save = None;
                    self.decision.reset();
                    self.data_message();
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Tab
                | KeyCode::BackTab => self.decision.cycle(),
                KeyCode::PageDown => self.decision.scroll_by(true, self.decision.viewport),
                KeyCode::PageUp => self.decision.scroll_by(false, self.decision.viewport),
                KeyCode::Home => self.decision.scroll = 0,
                KeyCode::End => self.decision.scroll = self.decision.max_scroll,
                _ if is_text_field_key(&key) => {}
                _ => return Handled::No,
            }
            return Handled::Yes;
        }
        if let Some(edit) = self.cell_edit.as_mut() {
            match key.code {
                KeyCode::Enter => self.finish_cell_edit(),
                KeyCode::Esc => {
                    self.cell_edit = None;
                    self.data_message();
                }
                KeyCode::Backspace => {
                    edit.text.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    edit.text.clear();
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    edit.text.push(c);
                }
                _ if is_text_field_key(&key) => {}
                _ => return Handled::No,
            }
            return Handled::Yes;
        }
        if !self.results_focus {
            return self.editor.popup_key(key, ctx);
        }
        Handled::No
    }

    fn popup_paste(&mut self, text: &str, ctx: &mut Ctx) -> Handled {
        if self.confirm_write || self.confirm_save.is_some() {
            return Handled::Yes;
        }
        if let Some(form) = self.params.as_mut() {
            form.paste(text);
            return Handled::Yes;
        }
        if let Some(form) = self.wizard.as_mut() {
            form.paste(text);
            return Handled::Yes;
        }
        if let Some(edit) = self.cell_edit.as_mut() {
            edit.text.extend(text.chars().filter(|c| !c.is_control()));
            return Handled::Yes;
        }
        if !self.results_focus {
            return self.editor.popup_paste(text, ctx);
        }
        Handled::No
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.popup_key(key, ctx) == Handled::Yes {
            return Handled::Yes;
        }
        // The db panel has only its tree.
        if self.panel {
            self.tree.focus = true;
            return if self.tree_key(key, ctx) {
                Handled::Yes
            } else {
                Handled::No
            };
        }
        if key.code == KeyCode::Esc && self.busy() {
            let result = self.command("sql.cancel", &[]);
            self.report(result, ctx);
            return Handled::Yes;
        }
        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL) {
            let result = if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.run_all()
            } else {
                self.execute_draft()
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if key.code == KeyCode::Char('l') && key.modifiers == KeyModifiers::ALT {
            self.log_open = !self.log_open;
            return Handled::Yes;
        }
        if key.code == KeyCode::F(6) {
            self.cycle_focus();
            return Handled::Yes;
        }
        if key.code == KeyCode::Char('b') && key.modifiers == KeyModifiers::ALT {
            self.toggle_tree();
            return Handled::Yes;
        }
        if self.tree.focus && self.tree_key(key, ctx) {
            return Handled::Yes;
        }
        if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
            ctx.run("session.save", vec![]);
            return Handled::Yes;
        }
        if !self.results_focus {
            // The generic editor uses // comments, which are not SQL comments.
            if matches!(key.code, KeyCode::Char('/' | '_'))
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                ctx.notify(t!("SQL comments use -- or /* ... */"));
                return Handled::Yes;
            }
            return self.editor.handle_key(key, ctx);
        }
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            let result = self.copy_cell();
            self.report(result, ctx);
            return Handled::Yes;
        }
        let page = self.result_area.height.saturating_sub(2).max(1) as isize;
        match key.code {
            KeyCode::Up => self.move_result(-1),
            KeyCode::Down => self.move_result(1),
            KeyCode::PageUp => self.move_result(-page),
            KeyCode::PageDown => self.move_result(page),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.move_result(isize::MAX),
            // The cell cursor; the columns shown follow it.
            KeyCode::Left => self.col = self.col.saturating_sub(1),
            KeyCode::Right => {
                self.col = (self.col + 1).min(
                    self.result
                        .as_ref()
                        .map_or(0, |r| r.columns.len().saturating_sub(1)),
                )
            }
            KeyCode::Char('+') | KeyCode::Insert if self.result_kind == ResultKind::Data => {
                let result = self.add_row();
                self.report(result, ctx);
            }
            KeyCode::Enter if self.result_kind == ResultKind::History => {
                self.insert_from_history(self.selected, ctx);
            }
            KeyCode::Char('v') if self.result_kind == ResultKind::Tables => {
                if let Some(name) = self.selected_text(0) {
                    let result = self.open_data(&name);
                    self.report(result, ctx);
                }
            }
            KeyCode::Char('n') if self.result_kind == ResultKind::Data => {
                let result = self.change_view(DataView::next_page);
                self.report(result, ctx);
            }
            KeyCode::Char('p') if self.result_kind == ResultKind::Data => {
                let result = self.change_view(DataView::prev_page);
                self.report(result, ctx);
            }
            KeyCode::Char('s') if self.result_kind == ResultKind::Data => {
                let column = self
                    .result
                    .as_ref()
                    .and_then(|r| r.columns.get(self.col))
                    .cloned();
                if let Some(column) = column {
                    let result = self.change_view(|view| {
                        view.cycle_sort(&column);
                        true
                    });
                    self.report(result, ctx);
                }
            }
            KeyCode::Enter | KeyCode::F(2) if self.result_kind == ResultKind::Data => {
                let result = self.start_cell_edit();
                self.report(result, ctx);
            }
            KeyCode::Delete if self.result_kind == ResultKind::Data => {
                let result = self.toggle_delete();
                self.report(result, ctx);
            }
            KeyCode::Char('f') if self.result_kind == ResultKind::Data => {
                let filter = self.data.as_ref().map_or("", |v| v.filter.as_str());
                ctx.run("cmdline.prefill", vec![format!("sql filter {filter}")]);
            }
            KeyCode::Enter if self.result_kind == ResultKind::Tables => {
                if let Some(name) = self.selected_text(0) {
                    let result = self.structure(&name);
                    self.report(result, ctx);
                }
            }
            KeyCode::Enter if matches!(self.result_kind, ResultKind::Structure(_)) => {
                let section = self.selected_text(0);
                let linked = matches!(
                    section.as_deref(),
                    Some(
                        robotou_sql::structure::REFERENCES | robotou_sql::structure::REFERENCED_BY
                    )
                );
                if let Some(name) = self.selected_text(1).filter(|_| linked) {
                    let result = self.structure(&name);
                    self.report(result, ctx);
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn handle_mouse(&mut self, mut ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if self.confirm_write || self.confirm_save.is_some() {
            match ev.kind {
                MouseEventKind::ScrollDown => self.decision.scroll_by(true, 3),
                MouseEventKind::ScrollUp => self.decision.scroll_by(false, 3),
                MouseEventKind::Down(MouseButton::Left)
                    if crate::confirm::point_in(self.decision.cancel, ev.column, ev.row) =>
                {
                    if self.confirm_write {
                        self.confirm_write = false;
                        self.message = t!("Writable mode rejected.");
                    } else {
                        self.confirm_save = None;
                        self.data_message();
                    }
                    self.decision.reset();
                }
                MouseEventKind::Down(MouseButton::Left)
                    if crate::confirm::point_in(self.decision.affirm, ev.column, ev.row) =>
                {
                    if self.confirm_write {
                        let result = self.connect(
                            self.conns[self.active]
                                .path
                                .clone()
                                .expect("confirmation has a path"),
                            OpenMode::ReadWrite,
                            false,
                        );
                        self.report(result, ctx);
                    } else {
                        let result = self.start_save();
                        self.report(result, ctx);
                    }
                }
                MouseEventKind::Down(MouseButton::Left)
                    if !crate::confirm::point_in(self.decision.area, ev.column, ev.row) =>
                {
                    if self.confirm_write {
                        self.confirm_write = false;
                        self.message = t!("Writable mode rejected.");
                    } else {
                        self.confirm_save = None;
                        self.data_message();
                    }
                    self.decision.reset();
                }
                _ => {}
            }
            return Handled::Yes;
        }
        if let Some(form) = self.wizard.as_mut() {
            if form.mouse(&ev) {
                return Handled::Yes;
            }
            return Handled::Yes;
        }
        if let Some(form) = &mut self.params {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                form.click(ev.row);
            }
            return Handled::Yes;
        }
        if self.cell_edit.is_some() {
            return Handled::Yes;
        }
        if let Some((column, from, width)) = self.resizing {
            match ev.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    let to = i32::from(width) + i32::from(ev.column) - i32::from(from);
                    self.set_column_width(column, to.clamp(0, i32::from(u16::MAX)) as u16);
                    return Handled::Yes;
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    self.resizing = None;
                    return Handled::Yes;
                }
                _ => self.resizing = None,
            }
        }
        if self.tree.area.contains((ev.column, ev.row).into()) {
            let row = usize::from(ev.row - self.tree.area.y);
            match ev.kind {
                MouseEventKind::Down(MouseButton::Right) => self.tree_select_for_menu(row),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.results_focus = false;
                    self.tree_click(row, ctx);
                }
                MouseEventKind::ScrollDown => {
                    self.tree.focus = true;
                    self.tree_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), ctx);
                }
                MouseEventKind::ScrollUp => {
                    self.tree.focus = true;
                    self.tree_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), ctx);
                }
                _ => {}
            }
            return Handled::Yes;
        }
        if self.editor_area.contains((ev.column, ev.row).into()) {
            self.tree.focus = false;
            self.focus_draft();
            ev.column -= self.editor_area.x;
            ev.row -= self.editor_area.y;
            return self.editor.handle_mouse(ev, ctx);
        }
        if self.result_area.contains((ev.column, ev.row).into()) {
            self.tree.focus = false;
            self.focus_results();
            let header = ev.row == self.result_area.y + 1;
            match ev.kind {
                MouseEventKind::ScrollDown => self.move_result(3),
                MouseEventKind::ScrollUp => self.move_result(-3),
                // A header's right edge: dragging changes the column's width, a double click
                // fits it to the header and the rows shown.
                MouseEventKind::Down(MouseButton::Left)
                    if header && matches!(self.column_at(ev.column), Some((_, true))) =>
                {
                    let Some((column, _)) = self.column_at(ev.column) else {
                        return Handled::Yes;
                    };
                    if ctx.double_click() {
                        self.set_column_width(column, self.fitting_width(column));
                    } else {
                        self.resizing = Some((column, ev.column, self.column_width(column)));
                    }
                }
                // Elsewhere on a data view's header: sort by that column.
                MouseEventKind::Down(MouseButton::Left)
                    if header && self.result_kind == ResultKind::Data && !self.busy() =>
                {
                    let name = self
                        .column_at(ev.column)
                        .and_then(|(c, _)| self.result.as_ref()?.columns.get(c).cloned());
                    if let Some(name) = name {
                        let result = self.change_view(|view| {
                            view.cycle_sort(&name);
                            true
                        });
                        self.report(result, ctx);
                    }
                }
                // A cell: selects it; a double click does what Enter does there (edit the
                // cell of a data view, open a table's structure, take a history entry). A
                // right press selects the cell the right-click menu then works on.
                MouseEventKind::Down(button @ (MouseButton::Left | MouseButton::Right))
                    if ev.row >= self.result_area.y + 2 =>
                {
                    let row = self.top + (ev.row - self.result_area.y - 2) as usize;
                    if row >= self.row_count() {
                        return Handled::Yes;
                    }
                    let Some((column, _)) = self.column_at(ev.column) else {
                        return Handled::Yes;
                    };
                    let again = self.selected == row && self.col == column;
                    self.selected = row;
                    self.col = column;
                    if button == MouseButton::Left && again && ctx.double_click() {
                        return self
                            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), ctx);
                    }
                }
                _ => {}
            }
            return Handled::Yes;
        }
        Handled::No
    }

    fn open_copy_paths(&self) -> Vec<PathBuf> {
        self.conns
            .iter()
            .filter(|conn| !self.panel || conn.worker.is_some())
            .filter_map(|conn| conn.path.clone())
            .collect()
    }

    fn active_file_operations(&self) -> Vec<PathBuf> {
        self.conns
            .iter()
            .filter(|conn| {
                conn.opening
                    || conn
                        .worker
                        .as_ref()
                        .is_some_and(robotou_sql::Worker::is_busy)
            })
            .filter_map(|conn| conn.path.clone())
            .collect()
    }

    fn prepare_close(&mut self) {
        self.batch.clear();
        for worker in self.conns.iter().filter_map(|conn| conn.worker.as_ref()) {
            worker.cancel();
        }
    }

    fn sql_snapshot(&self) -> Option<SqlSnapshot> {
        if !self.conns[self.active].connected {
            return None;
        }
        let (rows, markdown) = match &self.result {
            Some(result) => (
                result.rows.len().min(SNAPSHOT_ROWS),
                robotou_sql::export::markdown(result, SNAPSHOT_ROWS),
            ),
            None => (0, String::new()),
        };
        Some(SqlSnapshot {
            database: self.database_name(),
            statement: self.editor.selection_text().unwrap_or_else(|| self.draft()),
            rows,
            markdown,
        })
    }

    fn tick(&mut self) -> bool {
        let changed = self.tick_ctx(&mut Ctx::new());
        if changed {
            self.tree_content.changed();
            self.result_content.changed();
        }
        changed
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let mut changed = self.editor.tick();
        changed |= self.wizard.as_mut().is_some_and(wizard::Wizard::poll);
        if let Some((command, arg)) = self.handoff.take() {
            ctx.run(command, vec![arg]);
            changed = true;
        }
        changed |= self.demo_ready();
        let edited = self
            .editor
            .active_buffer()
            .is_some_and(|b| Some(b.version()) != self.error_version);
        if self.error_version.is_some() && edited {
            self.clear_error_mark();
            changed = true;
        }
        // The other connections only open and read their schema: nothing runs on them.
        for i in (0..self.conns.len()).filter(|&i| i != self.active) {
            let conn = &mut self.conns[i];
            while let Some(event) = conn.worker.as_mut().and_then(Worker::poll) {
                changed = true;
                match event {
                    Event::Opened(result) => {
                        conn.opening = false;
                        conn.connected = result.is_ok();
                    }
                    Event::Schema(Ok(result)) => {
                        conn.schema = Schema::from_result(&result);
                        conn.schema_changed = true;
                        conn.schema_read = true;
                    }
                    Event::Schema(Err(_)) => conn.schema_read = true,
                    Event::Finished(_) | Event::Parameters(_) => {}
                }
            }
        }
        let mut finished = false;
        while let Some(event) = self.conns[self.active]
            .worker
            .as_mut()
            .and_then(Worker::poll)
        {
            changed = true;
            finished |= matches!(event, Event::Finished(_));
            match event {
                Event::Opened(result) => {
                    let conn = &mut self.conns[self.active];
                    conn.stamp = conn.path.as_deref().and_then(file_stamp);
                    self.conns[self.active].opening = false;
                    self.conns[self.active].connected = result.is_ok();
                    self.message = match result {
                        Ok(()) => t!("Connected. Ctrl+Enter runs SQL; sql tables browses schema."),
                        Err(err) => t!("Error opening database: {err}", err),
                    };
                    // A console from the db panel: its table's rows.
                    if let Some(table) = self
                        .open_when_connected
                        .take()
                        .filter(|_| self.conns[self.active].connected)
                    {
                        if let Err(err) = self.open_data(&table) {
                            self.message = t!("Error: {err}", err = format!("{err:#}"));
                        }
                    }
                    // Reconnected to the same database (writable, say): show the table again.
                    if let Some(view) = self
                        .data
                        .clone()
                        .filter(|_| self.conns[self.active].connected)
                    {
                        if let Err(err) = self.load_page(view, false) {
                            self.message = t!("Error: {err}", err = format!("{err:#}"));
                        }
                    }
                }
                Event::Parameters(names) => {
                    // Only the user's statements are run without values (read-only runs, such as a
                    // table's filter or the agent's, refuse parameters): ask for them.
                    let sql = self
                        .running
                        .take()
                        .map(|(_, sql, _)| sql)
                        .unwrap_or_default();
                    let from = self.sent_from.take();
                    self.params = Some(params::ParamsForm::new(
                        sql,
                        from,
                        names,
                        &self.param_values,
                    ));
                    self.message = t!(
                        "Enter the values of its parameters: Enter runs it, Esc leaves it unrun."
                    );
                }
                Event::Finished(result) if self.save.is_some() => {
                    self.log_finished(&result);
                    self.track_transaction(&result);
                    self.save_finished(result);
                }
                Event::Schema(Ok(result)) => {
                    let schema = Schema::from_result(&result);
                    *self.schema.borrow_mut() = schema.clone();
                    self.conns[self.active].schema_changed = true;
                    self.conns[self.active].schema = schema;
                    self.conns[self.active].schema_read = true;
                }
                Event::Schema(Err(err)) => {
                    self.conns[self.active].schema_read = true;
                    tracing::warn!("SQL schema for autocomplete not read: {err}");
                }
                Event::Finished(result) if self.tx_command.is_some() => {
                    self.log_finished(&result);
                    let ended = self.conns[self.active].tx_changes;
                    self.track_transaction(&result);
                    let command = self.tx_command.take().expect("checked");
                    self.message = match (command, result) {
                        (TxCommand::Begin, Ok(_)) => {
                            t!("Transaction begun: changes wait for sql commit or sql rollback.")
                        }
                        (TxCommand::Commit, Ok(_)) => {
                            t!("Committed ({changes}).", changes = changes(ended))
                        }
                        (TxCommand::Rollback, Ok(_)) => {
                            t!("Rolled back ({changes} undone).", changes = changes(ended))
                        }
                        (command, Err(err)) => {
                            t!("{command} failed: {err}", command = command.sql(), err)
                        }
                    };
                }
                Event::Finished(result) if self.agent.is_some() => {
                    self.log_finished(&result);
                    self.track_transaction(&result);
                    let call = self.agent.take().expect("checked");
                    let (ok, content) = match result {
                        Ok(result) => (
                            true,
                            format!(
                                "Database: {}\n\n{}",
                                self.database_name(),
                                robotou_sql::export::markdown(&result, call.max_rows)
                            ),
                        ),
                        Err(err) => (false, err),
                    };
                    self.message = t!("Answered the agent's query.");
                    answer(ctx, call.chat_id, call.call_id, ok, content);
                }
                Event::Finished(result) => {
                    self.log_finished(&result);
                    let was_open = self.conns[self.active].tx_open;
                    self.track_transaction(&result);
                    self.finished(result, was_open);
                }
            }
        }
        if finished {
            self.report_written(ctx);
        }
        if self.disconnect_when_idle
            && !self.conns[self.active].opening
            && self.conns[self.active]
                .worker
                .as_ref()
                .is_none_or(|worker| !worker.is_busy())
        {
            self.disconnect_when_idle = false;
            match self.check_no_transaction() {
                Ok(()) => self.disconnect(),
                Err(error) => self.message = t!("Error: {err}", err = format!("{error:#}")),
            }
            changed = true;
        }
        changed
    }
}

impl SqlPane {
    /// After a statement, with no transaction left open: when the database file changed, it is
    /// reported saved, so a copy from a remote workspace is sent to the host.
    fn report_written(&mut self, ctx: &mut Ctx) {
        let conn = &mut self.conns[self.active];
        if conn.tx_open || !conn.connected {
            return;
        }
        let Some(path) = conn.path.clone() else {
            return;
        };
        let stamp = file_stamp(&path);
        if stamp.is_some() && stamp != conn.stamp {
            conn.stamp = stamp;
            ctx.file_saved(path);
        }
    }

    /// Logs the statement that was running.
    fn log_finished(&mut self, result: &std::result::Result<QueryResult, String>) {
        if let Some((source, sql, at)) = self.running.take() {
            log::push(
                &mut self.log,
                log::Entry::new(source, &sql, at.elapsed(), result),
            );
        }
    }

    /// The user's statement finished: show it, then run the next statement of a run all.
    /// `was_open`: a transaction was open before the statement.
    fn finished(&mut self, result: std::result::Result<QueryResult, String>, was_open: bool) {
        // Set only for a statement of the draft; never left over for the next result.
        let from = self.sent_from.take();
        if let ResultKind::DataKey(view) = &self.result_kind {
            let view = view.clone();
            self.key_loaded(view, result);
            return;
        }
        let (number, total) = (self.batch_number, self.batch_total);
        let step = if total > 1 {
            t!("Statement {number} of {total}: ", number, total)
        } else {
            String::new()
        };
        let result = match (&self.result_kind, result) {
            (ResultKind::Structure(table), Ok(result)) => {
                robotou_sql::structure::finish(table, result).map_err(|e| e.to_string())
            }
            (_, result) => result,
        };
        match result {
            Ok(mut result) if self.result_kind == ResultKind::Data => {
                if let Some(view) = self.data.as_mut() {
                    let keep = view.page_fetched(result.rows.len());
                    result.rows.truncate(keep);
                    result.truncated = false;
                }
                self.replace_result(Some(result));
                self.focus_results();
                self.selected = self.selected.min(
                    self.result
                        .as_ref()
                        .map_or(0, |r| r.rows.len().saturating_sub(1)),
                );
                self.data_message();
            }
            Ok(result) if matches!(self.result_kind, ResultKind::Structure(_)) => {
                self.message =
                    t!("Structure. Enter on a references / referenced by row opens that table.");
                self.replace_result(Some(result));
                self.focus_results();
                self.selected = 0;
                self.top = 0;
                self.left = 0;
                self.col = 0;
            }
            Ok(result) => {
                self.message = t!(
                    "{step}{rows} rows shown{truncated}; {changes} changes; {ms} ms",
                    step,
                    rows = result.rows.len(),
                    truncated = if result.truncated {
                        format!(" ({})", tr("TRUNCATED"))
                    } else {
                        String::new()
                    },
                    changes = result.affected_rows,
                    ms = format!("{:.1}", result.elapsed.as_secs_f64() * 1000.0)
                );
                self.replace_result(Some(result));
                self.focus_results();
                self.selected = 0;
                self.top = 0;
                self.left = 0;
                self.col = 0;
            }
            Err(err) => {
                self.mark_error(from, &err);
                self.message = t!("{step}Query failed: {err}", step, err);
                if was_open && !self.conns[self.active].tx_open {
                    self.message
                        .push_str(tr("; SQLite rolled back the open transaction"));
                } else if number > 1 && self.conns[self.active].tx_open {
                    self.message.push_str(tr(
                        "; the statements before it ran in the open transaction: sql rollback undoes them",
                    ));
                } else if number > 1 {
                    self.message
                        .push_str(tr("; the statements before it ran and are not undone"));
                }
                self.last_query_error = Some(self.message.clone());
                self.end_batch();
                return;
            }
        }
        let Some((next, from)) = self.batch.pop_front() else {
            self.end_batch();
            return;
        };
        let started = self
            .statement_worker()
            .and_then(|worker| worker.execute(next.clone()));
        match started {
            Ok(()) => {
                self.remember(&next);
                self.sent(log::Source::User, &next);
                self.sent_from = from;
                self.result_kind = ResultKind::Query;
                self.batch_number += 1;
                self.batch_message();
            }
            Err(err) => {
                self.message = t!(
                    "Statement {number} of {total} not started: {err}",
                    number = number + 1,
                    total,
                    err = format!("{err:#}")
                );
                self.end_batch();
            }
        }
    }
}

/// The draft editor, highlighted as SQL and completing from `schema`.
fn draft_editor(text: &str, schema: &Rc<RefCell<Schema>>) -> EditorPane {
    let mut editor = EditorPane::draft("SQL draft", text);
    editor.set_language(robotou_editor::highlight::Language::Sql);
    let schema = schema.clone();
    editor.set_completer(Box::new(move |sql, offset| {
        complete::complete(&schema.borrow(), sql, offset)
            .into_iter()
            .map(completion_item)
            .collect()
    }));
    editor
}

impl SqlPane {
    /// Underlines where the user's failed statement went wrong in the draft, when that can be
    /// told: SQLite's place, else the name the message gives.
    fn mark_error(&mut self, from: Option<usize>, message: &str) {
        let Some(from) = from else {
            return;
        };
        let offset = self.conns[self.active]
            .worker
            .as_ref()
            .and_then(Worker::error_offset);
        let draft = self.draft();
        let Some(statement) = draft.get(from..) else {
            return;
        };
        let Some(place) = robotou_sql::errors::place(statement, message, offset) else {
            return;
        };
        let Some(buffer) = self.editor.active_buffer() else {
            return;
        };
        let pos = |byte: usize| {
            let char = buffer.rope.byte_to_char((from + byte).min(draft.len()));
            let line = buffer.rope.char_to_line(char);
            robotou_core::LspPos::new(line as u32, (char - buffer.rope.line_to_char(line)) as u32)
        };
        let diagnostic = robotou_core::Diagnostic {
            range: robotou_core::LspRange::new(pos(place.start), pos(place.end)),
            severity: robotou_core::Severity::Error,
            message: message.to_string(),
            source: Some("sqlite".into()),
            code: None,
        };
        self.error_version = Some(buffer.version());
        self.editor.set_diagnostics(vec![diagnostic]);
    }

    fn clear_error_mark(&mut self) {
        if self.error_version.take().is_some() {
            self.editor.set_diagnostics(Vec::new());
        }
    }
}

/// A candidate of [`complete::complete`] for the editor's popup. The editor sets the range.
fn completion_item(item: complete::Item) -> robotou_core::CompletionItem {
    let start = robotou_core::LspPos::new(0, 0);
    robotou_core::CompletionItem {
        label: item.label,
        kind: item.kind.into(),
        detail: item.detail,
        insert: robotou_core::TextEditC {
            range: robotou_core::LspRange::new(start, start),
            text: item.insert,
        },
        extra_edits: Vec::new(),
        snippet: false,
    }
}

/// "1 row changed", "3 rows changed".
fn changes(rows: u64) -> String {
    if rows == 1 {
        t!("1 row changed")
    } else {
        t!("{rows} rows changed", rows)
    }
}

/// Answers a `sql_query` call: the agent pane takes the result from the broadcast.
fn answer(ctx: &mut Ctx, chat_id: u64, call_id: String, ok: bool, content: String) {
    ctx.broadcast(PaneEvent::AgentToolResult {
        chat_id,
        call_id,
        ok,
        content,
    });
}
