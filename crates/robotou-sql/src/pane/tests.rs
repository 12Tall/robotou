//! Pane tests on temp databases and a temp connections file. Nothing touches the real data
//! folder: every pane is built with [`Paths`] inside a temp dir that is removed afterwards.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_core::{Ctx, Handled, Pane};

use super::console::Body;
use super::{Clock, Focus, Paths, SqlPane};
use crate::connections;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A temp folder with `connections.toml` and `data/` inside, removed when dropped.
pub struct Env {
    pub dir: PathBuf,
}

impl Env {
    pub fn new(tag: &str) -> Env {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("robotou-sql-pane-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).expect("temp dir");
        Env { dir }
    }

    pub fn connections(&self) -> PathBuf {
        self.dir.join("connections.toml")
    }

    pub fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    /// A pane on this environment with a fixed clock.
    pub fn pane(&self) -> SqlPane {
        SqlPane::new()
            .with_paths(Paths {
                connections: Some(self.connections()),
                data_dir: Some(self.data()),
            })
            .with_clock(Clock::Fixed(45_296))
    }

    /// A SQLite file with the given script run in it.
    pub fn database(&self, name: &str, script: &str) -> PathBuf {
        let path = self.dir.join(name);
        let conn = rusqlite::Connection::open(&path).expect("temp database");
        conn.execute_batch(script).expect("temp script");
        path
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A key press without modifiers.
pub fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

/// Sends a key to the pane, with its requests.
pub fn press(pane: &mut SqlPane, event: KeyEvent) -> (Handled, Vec<robotou_core::Request>) {
    let mut ctx = Ctx::new();
    let handled = pane.handle_key(event, &mut ctx);
    (handled, ctx.take_requests())
}

/// Types `text`; newlines press Enter.
pub fn type_text(pane: &mut SqlPane, text: &str) {
    for c in text.chars() {
        let code = if c == '\n' {
            KeyCode::Enter
        } else {
            KeyCode::Char(c)
        };
        press(pane, key(code));
    }
}

/// Replaces the text of the active console and puts the cursor at its start.
pub fn set_text(pane: &mut SqlPane, text: &str) {
    let index = pane.active;
    let conn = pane.consoles[index].conn.clone();
    let id = pane.consoles[index].id;
    pane.consoles[index] = super::console::Console::new(id, &conn, text, (0, 0));
}

/// Collects answers until nothing runs, or fails after five seconds.
pub fn pump(pane: &mut SqlPane) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pane.tick();
        let busy = pane.consoles.iter().any(|c| c.busy.is_some());
        let pending = pane.conns.iter().any(|c| {
            !c.pending.is_empty() || c.schema_busy || c.state == super::conn::State::Opening
        });
        if (!busy && !pending) || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Runs the statement under the cursor (Ctrl+Enter) and waits for the answer.
pub fn run_here(pane: &mut SqlPane) {
    press(pane, key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    pump(pane);
}

/// The result tabs of the active console, as (title, body kind).
pub fn tabs(pane: &SqlPane) -> Vec<(String, &'static str)> {
    pane.consoles[pane.active]
        .results
        .iter()
        .map(|t| {
            let kind = match t.body {
                Body::Grid(_) => "grid",
                Body::Lines(_) => "lines",
                Body::Doc(_) => "doc",
            };
            (t.title.clone(), kind)
        })
        .collect()
}

/// The grid of the first result tab.
pub fn first_grid(pane: &SqlPane) -> &super::grid::Grid {
    match &pane.consoles[pane.active].results[0].body {
        Body::Grid(grid) => grid,
        _ => panic!("expected a grid"),
    }
}

/// Text of the message lines of the tab `index`.
pub fn lines_of(pane: &SqlPane, index: usize) -> Vec<(String, bool)> {
    match &pane.consoles[pane.active].results[index].body {
        Body::Lines(lines) => lines.iter().map(|l| (l.text.clone(), l.error)).collect(),
        _ => panic!("expected lines"),
    }
}

/// Renders the pane at `width` by `height` into text, row by row.
pub fn screen(pane: &mut SqlPane, width: u16, height: u16, focused: bool) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| {
            let area = frame.area();
            pane.render(area, frame.buffer_mut(), focused);
        })
        .expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..height {
        let row: String = (0..width)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect();
        out.push_str(row.trim_end());
        out.push('\n');
    }
    out
}

/// Makes a read-only connection entry in the connections file of `env`.
fn write_connections(env: &Env, entries: &[(&str, &Path, bool)]) {
    let file = connections::ConnectionsFile {
        databases: entries
            .iter()
            .map(|(name, path, read_only)| connections::DatabaseEntry {
                name: (*name).to_string(),
                url: connections::file_url(path),
                read_only: *read_only,
                color: Some("red".into()),
            })
            .collect(),
    };
    connections::save(&env.connections(), &file).expect("connections file");
}

const USERS_SCRIPT: &str = "
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT);
INSERT INTO users (name, email) VALUES ('ann', 'ann@example.com'), ('bo', NULL), ('cy', 'cy@x');
";

const BIG_SCRIPT: &str = "
CREATE TABLE big (n INTEGER PRIMARY KEY);
WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 450)
INSERT INTO big (n) SELECT x FROM c;
";

#[test]
fn run_statement_under_cursor_shows_rows_in_the_grid() {
    let env = Env::new("run");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(
        &mut pane,
        "SELECT id, name FROM users ORDER BY id;\nSELECT 99;\n",
    );
    press(&mut pane, key(KeyCode::Down));
    // The cursor is on the second statement.
    run_here(&mut pane);
    assert_eq!(tabs(&pane), vec![("#1".into(), "grid")]);
    let grid = first_grid(&pane);
    assert_eq!(grid.rows.len(), 1);
    assert_eq!(grid.cell_text(0, 0), "99");
    press(&mut pane, key(KeyCode::Up));
    run_here(&mut pane);
    assert_eq!(first_grid(&pane).rows.len(), 3);
}

#[test]
fn scrolling_to_the_end_fetches_pages_until_done() {
    let env = Env::new("paging");
    let db = env.database("big.db", BIG_SCRIPT);
    write_connections(&env, &[("big", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("big"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT n FROM big ORDER BY n;");
    run_here(&mut pane);
    let grid = first_grid(&pane);
    assert_eq!(grid.rows.len(), 200, "first page");
    assert!(!grid.done && grid.handle.is_some());
    press(&mut pane, key(KeyCode::F(6)));
    for _ in 0..1000 {
        if first_grid(&pane).done {
            break;
        }
        press(&mut pane, key(KeyCode::Down));
        pump(&mut pane);
    }
    let grid = first_grid(&pane);
    assert_eq!(grid.rows.len(), 450);
    assert!(
        grid.done && grid.handle.is_none(),
        "the last page closed the query"
    );
    assert!(pane.conns[0].open_query.is_none());
}

#[test]
fn running_another_statement_closes_the_open_cursor_first() {
    let env = Env::new("cursor");
    let db = env.database("big.db", BIG_SCRIPT);
    write_connections(&env, &[("big", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("big"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT n FROM big;\nSELECT 'second';\n");
    run_here(&mut pane);
    assert!(
        pane.conns[0].open_query.is_some(),
        "the first query is open"
    );
    press(&mut pane, key(KeyCode::Down));
    run_here(&mut pane);
    let grid = first_grid(&pane);
    assert_eq!(grid.cell_text(0, 0), "second");
    assert!(pane.conns[0].open_query.is_none());
}

#[test]
fn batch_gives_one_tab_per_result_and_a_summary() {
    let env = Env::new("batch");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(
        &mut pane,
        "SELECT 1 AS one;\nINSERT INTO users (name) VALUES ('dee');\nSELECT name FROM users;\n",
    );
    press(&mut pane, key(KeyCode::F(9)));
    pump(&mut pane);
    assert_eq!(
        tabs(&pane),
        vec![
            ("#1".into(), "grid"),
            ("#2".into(), "grid"),
            ("summary".into(), "lines"),
        ]
    );
    let summary = lines_of(&pane, 2);
    assert!(
        summary.iter().any(|(t, _)| t == "statements: 3"),
        "{summary:?}"
    );
    assert!(
        summary.iter().any(|(t, _)| t == "result sets: 2"),
        "{summary:?}"
    );
    assert!(
        summary.iter().any(|(t, _)| t == "rows affected: 1"),
        "{summary:?}"
    );
    assert_eq!(first_grid_at(&pane, 1).rows.len(), 4);
}

fn first_grid_at(pane: &SqlPane, index: usize) -> &super::grid::Grid {
    match &pane.consoles[pane.active].results[index].body {
        Body::Grid(grid) => grid,
        _ => panic!("expected a grid"),
    }
}

#[test]
fn unbounded_delete_needs_exactly_yes() {
    let env = Env::new("yes");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "DELETE FROM users;");
    run_here(&mut pane);
    let prompt = pane.consoles[pane.active]
        .prompt
        .clone()
        .expect("asks first");
    assert!(prompt
        .message
        .contains("DELETE without WHERE affects every row"));
    type_text(&mut pane, "no\n");
    pump(&mut pane);
    assert!(pane.consoles[pane.active].prompt.is_none());
    assert_eq!(count(&db), 3, "a refusal runs nothing");

    run_here(&mut pane);
    type_text(&mut pane, "yes\n");
    pump(&mut pane);
    assert!(
        pane.conns[0].tx.in_transaction,
        "the delete is inside a transaction"
    );
    let mut ctx = Ctx::new();
    pane.run_command("sql.commit", &[], &mut ctx);
    pump(&mut pane);
    assert_eq!(count(&db), 0);
}

fn count(db: &Path) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row("SELECT count(*) FROM users", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn read_only_connection_refuses_writes_and_sends_nothing() {
    let env = Env::new("ro");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("ro", &db, true)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("ro"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "INSERT INTO users (name) VALUES ('x');");
    run_here(&mut pane);
    assert!(pane.consoles[pane.active]
        .note
        .as_ref()
        .is_some_and(|n| n.error && n.text.contains("read-only")));
    assert!(!pane.conns[0].tx.in_transaction);
    assert_eq!(count(&db), 3);
}

#[test]
fn an_insert_opens_a_transaction_that_commit_and_rollback_settle() {
    let env = Env::new("tx");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "INSERT INTO users (name) VALUES ('dee');");
    run_here(&mut pane);
    assert!(pane.conns[0].tx.in_transaction);
    let text = screen(&mut pane, 120, 32, true);
    assert!(text.contains("1 changes"), "{text}");
    assert!(text.contains("Commit") && text.contains("Rollback"));

    let mut ctx = Ctx::new();
    assert!(pane.run_command("sql.rollback", &[], &mut ctx));
    pump(&mut pane);
    assert!(!pane.conns[0].tx.in_transaction);
    assert_eq!(count(&db), 3, "rollback restores the row count");
    assert!(!screen(&mut pane, 120, 32, true).contains("changes"));

    set_text(&mut pane, "INSERT INTO users (name) VALUES ('eve');");
    run_here(&mut pane);
    let mut ctx = Ctx::new();
    pane.run_command("sql.commit", &[], &mut ctx);
    pump(&mut pane);
    assert!(!pane.conns[0].tx.in_transaction);
    assert_eq!(count(&db), 4);
}

#[test]
fn interrupt_stops_a_long_recursive_query() {
    let env = Env::new("interrupt");
    let db = env.database("empty.db", "CREATE TABLE t (x);");
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(
        &mut pane,
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c;",
    );
    run_here_without_wait(&mut pane);
    std::thread::sleep(Duration::from_millis(300));
    assert!(pane.wants_esc(), "the statement runs");
    press(&mut pane, key(KeyCode::Esc));
    pump(&mut pane);
    assert!(pane.consoles[pane.active].busy.is_none());
    let tabs = tabs(&pane);
    assert_eq!(
        tabs.first().map(|t| t.0.as_str()),
        Some("error"),
        "{tabs:?}"
    );
    assert!(lines_of(&pane, 0)[0].0.contains("interrupt"));
}

fn run_here_without_wait(pane: &mut SqlPane) {
    press(pane, key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
}

#[test]
fn an_error_is_shown_in_red_with_the_engine_message() {
    let env = Env::new("error");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT * FROM nowhere;");
    run_here(&mut pane);
    let lines = lines_of(&pane, 0);
    assert!(lines[0].1, "error lines are red");
    assert!(lines[0].0.contains("no such table"), "{lines:?}");
    assert!(pane.consoles[pane.active].busy.is_none());
}

#[test]
fn grid_moves_the_cell_cursor_and_enter_shows_the_full_value() {
    let env = Env::new("grid");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    // `id + 0` makes the result read-only: these tests are about the read-only grid.
    set_text(
        &mut pane,
        "SELECT id + 0 AS id, name, email FROM users ORDER BY id;",
    );
    run_here(&mut pane);
    press(&mut pane, key(KeyCode::F(6)));
    assert_eq!(pane.focus, Focus::Grid);
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Down));
    assert_eq!((first_grid(&pane).row, first_grid(&pane).col), (1, 1));
    press(&mut pane, key(KeyCode::End));
    assert_eq!(first_grid(&pane).col, 2);
    press(&mut pane, key(KeyCode::Up));
    press(&mut pane, key(KeyCode::Enter));
    assert!(
        matches!(pane.popup, Some(super::Popup::Cell { ref text, .. }) if text == "ann@example.com")
    );
    press(&mut pane, key(KeyCode::Esc));
    assert!(pane.popup.is_none());
    let text = screen(&mut pane, 120, 32, true);
    assert!(text.contains("NULL"), "NULL is shown: {text}");
}

#[test]
fn copy_as_csv_and_markdown_use_the_whole_result() {
    let env = Env::new("copy");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    let copies = pane.record_copies();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT id, name FROM users ORDER BY id;");
    run_here(&mut pane);
    let mut ctx = Ctx::new();
    pane.run_command("sql.copy_csv", &[], &mut ctx);
    pane.run_command("sql.copy", &["md".into()], &mut ctx);
    let copied = copies.lock().unwrap().clone();
    assert_eq!(copied.len(), 2);
    assert_eq!(copied[0], "id,name\r\n1,ann\r\n2,bo\r\n3,cy\r\n");
    assert_eq!(
        copied[1],
        "| id | name |\n| --- | --- |\n| 1 | ann |\n| 2 | bo |\n| 3 | cy |\n"
    );
}

#[test]
fn history_is_saved_per_connection_and_the_popup_inserts_a_statement() {
    let env = Env::new("history");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT name\nFROM users;\nSELECT 42;");
    press(&mut pane, key(KeyCode::F(9)));
    pump(&mut pane);
    let file = env.data().join(super::history::FILE_NAME);
    let saved = super::history::load_all(&file);
    assert_eq!(
        saved["app"],
        vec![
            "SELECT name\nFROM users;".to_string(),
            "SELECT 42;".to_string()
        ]
    );
    let mut ctx = Ctx::new();
    pane.run_command("sql.history", &[], &mut ctx);
    type_text(&mut pane, "users");
    press(&mut pane, key(KeyCode::Enter));
    assert!(pane.popup.is_none());
    let text = pane.consoles[pane.active].editor.rope.to_string();
    assert!(text.contains("SELECT name\nFROM users;"), "{text:?}");
    assert_eq!(pane.focus, Focus::Editor);
    // A new pane on the same folders reads the same history once the connection is used again.
    let mut again = env.pane();
    again
        .connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    assert_eq!(again.history_matches("users").len(), 1);
}

#[test]
fn connect_adds_a_new_entry_to_connections_toml_once() {
    let env = Env::new("connect");
    let db = env.database("sales.db", USERS_SCRIPT);
    let mut pane = env.pane();
    let name = pane.connect_url(&db.to_string_lossy(), None, true).unwrap();
    assert_eq!(name, "sales");
    pump(&mut pane);
    let file = connections::load(&env.connections()).unwrap();
    assert_eq!(file.databases.len(), 1);
    assert_eq!(file.databases[0].name, "sales");
    assert!(file.databases[0].url.starts_with("sqlite://"));
    // The same file again is the same connection.
    let again = pane.connect_url(&db.to_string_lossy(), None, true).unwrap();
    assert_eq!(again, "sales");
    assert_eq!(
        connections::load(&env.connections())
            .unwrap()
            .databases
            .len(),
        1
    );
}

#[test]
fn demo_creates_the_database_in_the_data_folder_and_connects_to_it() {
    let env = Env::new("demo");
    let mut pane = env.pane();
    assert_eq!(pane.connect_demo().unwrap(), "demo");
    assert!(env.data().join(crate::demo::DEMO_FILE).exists());
    pump(&mut pane);
    set_text(&mut pane, "SELECT id, name FROM users ORDER BY id LIMIT 5;");
    run_here(&mut pane);
    assert_eq!(first_grid(&pane).rows.len(), 5);
    let file = connections::load(&env.connections()).unwrap();
    assert_eq!(file.databases[0].name, "demo");
}

#[test]
fn the_tree_lists_tables_with_their_columns_and_keys() {
    let env = Env::new("tree");
    let mut pane = env.pane();
    pane.connect_demo().unwrap();
    pump(&mut pane);
    // The connection is expanded by connect; open the users table.
    let mut ctx = Ctx::new();
    let nodes = pane.tree_nodes();
    let users = nodes
        .iter()
        .position(
            |n| matches!(n, super::tree::Node::Table(_, ti) if pane.table_name(0, *ti) == "users"),
        )
        .expect("users table");
    pane.tree_activate(users, &mut ctx);
    let text = screen(&mut pane, 120, 32, true);
    assert!(text.contains("demo"), "{text}");
    assert!(text.contains("id INTEGER 🔑"), "{text}");
    assert!(text.contains("⚡"), "indexes are listed: {text}");
}

#[test]
fn the_session_round_trips_consoles_text_cursor_and_tree() {
    let env = Env::new("session");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    set_text(&mut pane, "SELECT 1;\nSELECT 2;");
    pane.consoles[0].editor.move_to((1, 3), false);
    let mut ctx = Ctx::new();
    pane.handle_event(&robotou_core::PaneEvent::NewSubTab, &mut ctx);
    pane.consoles[1].editor.insert_text("SELECT 3;");
    pane.handle_event(&robotou_core::PaneEvent::SubTab(-1), &mut ctx);
    let state = pane.save_state();
    let restored = SqlPane::from_state(&state).with_paths(Paths {
        connections: Some(env.connections()),
        data_dir: Some(env.data()),
    });
    assert_eq!(restored.consoles.len(), 2);
    assert_eq!(
        restored.consoles[0].editor.rope.to_string(),
        "SELECT 1;\nSELECT 2;"
    );
    assert_eq!(restored.consoles[0].editor.cursor, (1, 3));
    assert_eq!(restored.consoles[1].editor.rope.to_string(), "SELECT 3;");
    assert_eq!(restored.consoles[0].conn, "app");
    assert_eq!(restored.active, 0);
    assert!(
        restored.conns.is_empty(),
        "workers are not started on restore"
    );
    assert!(
        restored.consoles[0].results.is_empty(),
        "results are not kept"
    );
}

#[test]
fn opening_a_connection_without_a_file_shows_an_error_and_keeps_the_pane() {
    let env = Env::new("missing");
    let missing = env.dir.join("missing.db");
    let mut pane = env.pane();
    pane.connect_url(&missing.to_string_lossy(), None, false)
        .unwrap();
    pump(&mut pane);
    let state = pane.conns[0].state.clone();
    assert!(
        matches!(state, super::conn::State::Failed(ref m) if m.contains("cannot open")),
        "{state:?}"
    );
    let text = screen(&mut pane, 120, 32, true);
    assert!(text.contains("error:"), "{text}");
}

#[test]
fn transactions_are_listed_for_the_quit_guard() {
    let env = Env::new("quitlist");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "INSERT INTO users (name) VALUES ('q');");
    run_here(&mut pane);
    assert_eq!(pane.open_transactions(), vec!["app".to_string()]);
    pane.finish_transactions(false);
    assert!(pane.open_transactions().is_empty());
    assert_eq!(count(&db), 3);
}

#[test]
fn the_menu_keys_are_the_sql_ones() {
    let pane = SqlPane::new();
    let keys: Vec<String> = pane.menu().into_iter().map(|m| m.key).collect();
    for key in &keys {
        assert!("bcdimnruxy".contains(key.as_str()), "{key}");
    }
    assert_eq!(keys.len(), 10);
}

#[test]
fn a_batch_with_an_error_shows_the_results_before_it_and_the_error_in_red() {
    let env = Env::new("batch-error");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(
        &mut pane,
        "SELECT 1 AS one;\nSELECT * FROM nowhere;\nSELECT 3;\n",
    );
    press(&mut pane, key(KeyCode::F(9)));
    pump(&mut pane);
    assert_eq!(
        tabs(&pane),
        vec![("#1".into(), "grid"), ("summary".into(), "lines")]
    );
    let summary = lines_of(&pane, 1);
    let error = summary
        .iter()
        .find(|(_, error)| *error)
        .expect("an error line");
    assert!(error.0.starts_with("error in statement 2"), "{summary:?}");
    assert!(error.0.contains("no such table"), "{summary:?}");
    assert!(
        !summary.iter().any(|(t, _)| t == "statements: 3"),
        "the batch stops at the error"
    );
}

#[test]
fn copy_cell_and_row_use_the_grid_cursor() {
    let env = Env::new("copy-cell");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    let copies = pane.record_copies();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    // `id + 0` makes the result read-only: these tests are about the read-only grid.
    set_text(
        &mut pane,
        "SELECT id + 0 AS id, name, email FROM users ORDER BY id;",
    );
    run_here(&mut pane);
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Down));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Char('y')));
    press(&mut pane, key_mod(KeyCode::Char('Y'), KeyModifiers::SHIFT));
    let copied = copies.lock().unwrap().clone();
    assert_eq!(copied, vec!["bo".to_string(), "2\tbo\tNULL".to_string()]);
}

#[test]
fn esc_in_the_grid_returns_to_the_editor() {
    let env = Env::new("grid-esc");
    let db = env.database("users.db", USERS_SCRIPT);
    write_connections(&env, &[("app", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT id FROM users;");
    run_here(&mut pane);
    press(&mut pane, key(KeyCode::F(6)));
    assert!(
        pane.wants_esc(),
        "Esc goes to the pane while the grid has focus"
    );
    press(&mut pane, key(KeyCode::Esc));
    assert_eq!(pane.focus, Focus::Editor);
    assert!(!pane.wants_esc());
}

#[test]
fn esc_b_cycles_through_the_connections() {
    let env = Env::new("cycle");
    let a = env.database("a.db", "CREATE TABLE a (x);");
    let b = env.database("b.db", "CREATE TABLE b (x);");
    write_connections(&env, &[("first", &a, false), ("second", &b, false)]);
    let mut pane = env.pane();
    pane.ensure_loaded();
    assert_eq!(pane.consoles[0].conn, "");
    let mut ctx = Ctx::new();
    pane.run_command("sql.switch_connection", &[], &mut ctx);
    assert_eq!(pane.consoles[0].conn, "first");
    pane.run_command("sql.switch_connection", &[], &mut ctx);
    assert_eq!(pane.consoles[0].conn, "second");
    pane.run_command("sql.switch_connection", &[], &mut ctx);
    assert_eq!(pane.consoles[0].conn, "first");
}

#[test]
fn connect_without_save_stays_out_of_the_file_but_survives_the_session() {
    let env = Env::new("session-conn");
    let db = env.database("scratch.db", USERS_SCRIPT);
    let mut pane = env.pane();
    let name = pane
        .connect_url(&connections::file_url(&db), None, false)
        .unwrap();
    assert_eq!(name, "scratch");
    assert!(!pane.is_saved("scratch"));
    pump(&mut pane);
    assert!(
        !env.connections().exists(),
        "nothing is written to connections.toml"
    );

    let state = pane.save_state();
    let mut restored = SqlPane::from_state(&state).with_paths(Paths {
        connections: Some(env.connections()),
        data_dir: Some(env.data()),
    });
    restored.ensure_loaded();
    assert_eq!(
        restored
            .conn_index("scratch")
            .map(|i| restored.conns[i].entry.url.clone()),
        Some(connections::file_url(&db))
    );
    assert!(!restored.is_saved("scratch"));
    restored
        .connect_url(&connections::file_url(&db), None, true)
        .unwrap();
    assert!(restored.is_saved("scratch"));
    assert_eq!(
        connections::load(&env.connections()).unwrap().databases[0].name,
        "scratch"
    );
}

#[test]
fn a_second_console_waits_while_the_first_one_runs_on_the_same_connection() {
    let env = Env::new("two-consoles");
    let db = env.database("big.db", BIG_SCRIPT);
    write_connections(&env, &[("big", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("big"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT n FROM big;");
    // Send without collecting the answer, then start a statement in another console.
    press(&mut pane, key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    let mut ctx = Ctx::new();
    pane.handle_event(&robotou_core::PaneEvent::NewSubTab, &mut ctx);
    pane.consoles[1].conn = "big".into();
    pane.consoles[1].editor.insert_text("SELECT 1;");
    press(&mut pane, key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(
        pane.consoles[1].busy.is_none(),
        "the second statement waits"
    );
    pump(&mut pane);
    // The first console's grid arrives; the refused statement left no result behind.
    assert!(pane.consoles[1].results.is_empty());
    pane.select_console(0);
    assert_eq!(first_grid(&pane).rows.len(), 200);
}

#[test]
fn a_grid_whose_query_was_closed_says_how_many_rows_it_shows() {
    let env = Env::new("truncated");
    let db = env.database("big.db", BIG_SCRIPT);
    write_connections(&env, &[("big", &db, false)]);
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(&db), Some("big"), false)
        .unwrap();
    pump(&mut pane);
    set_text(&mut pane, "SELECT n FROM big;");
    run_here(&mut pane);
    pane.handle_event(&robotou_core::PaneEvent::NewSubTab, &mut Ctx::new());
    pane.consoles[1].conn = "big".into();
    pane.consoles[1].editor.insert_text("SELECT 7;");
    pane.select_console(1);
    run_here(&mut pane);
    pane.select_console(0);
    let grid = first_grid(&pane);
    assert!(grid.truncated);
    assert_eq!(grid.rows.len(), 200);
    let text = screen(&mut pane, 120, 32, true);
    assert!(
        text.contains("showing first 200 rows (more not fetched)"),
        "{text}"
    );
}
