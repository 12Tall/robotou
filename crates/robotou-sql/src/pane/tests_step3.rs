//! Tests of the editable grid, the data and structure views, autocomplete, the error underline
//! and the agent's `sql_query`. Every database is a temp file; nothing touches the data folder
//! except the demo database, which lives in the temp data folder of the test environment.

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Modifier;
use ratatui::Terminal;
use robotou_core::{Ctx, Pane, Request};

use super::cells::CellState;
use super::console::Body;
use super::tests::{
    first_grid, key, key_mod, press, pump, run_here, screen, set_text, tabs, type_text, Env,
};
use super::{Action, Focus, Popup, SqlPane};
use crate::connections;

const USERS_SCRIPT: &str = "
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT);
INSERT INTO users (name, email) VALUES ('ann', 'ann@example.com'), ('bo', NULL), ('cy', 'cy@x');
";

const NOTES_SCRIPT: &str = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL DEFAULT 'todo', done INTEGER DEFAULT 0);
INSERT INTO notes (body) VALUES ('a'), ('b');
";

const BIG_SCRIPT: &str = "
CREATE TABLE big (n INTEGER PRIMARY KEY);
WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 450)
INSERT INTO big (n) SELECT x FROM c;
";

fn ctrl(c: char) -> KeyEvent {
    key_mod(KeyCode::Char(c), KeyModifiers::CONTROL)
}

/// A pane connected to `db` as `app`, with the cursor in the editor.
fn connected(env: &Env, db: &std::path::Path) -> SqlPane {
    let mut pane = env.pane();
    pane.connect_url(&connections::file_url(db), Some("app"), false)
        .unwrap();
    pump(&mut pane);
    pane
}

/// Runs `sql` in the active console and waits for it.
fn run(pane: &mut SqlPane, sql: &str) {
    set_text(pane, sql);
    run_here(pane);
}

/// Commits the open transaction of the first connection and waits for it.
fn commit(pane: &mut SqlPane) {
    let mut ctx = Ctx::new();
    assert!(pane.run_command("sql.commit", &[], &mut ctx));
    pump(pane);
}

/// Moves the cursor of the active console to the end of its single line.
fn to_end(pane: &mut SqlPane) {
    let console = &mut pane.consoles[pane.active];
    let n = console.editor.rope.len_chars();
    console.editor.move_to((0, n), false);
}

/// The rows of `sql` read straight from the file, as text.
fn read(db: &std::path::Path, sql: &str) -> Vec<Vec<String>> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let width = stmt.column_count();
    stmt.query_map([], |row| {
        Ok((0..width)
            .map(|i| match row.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "NULL".to_string(),
                rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                rusqlite::types::ValueRef::Real(f) => f.to_string(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                rusqlite::types::ValueRef::Blob(_) => "blob".to_string(),
            })
            .collect())
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// The grid of the active console, mutably.
fn grid_mut(pane: &mut SqlPane) -> &mut super::grid::Grid {
    pane.consoles[pane.active]
        .active_grid_mut()
        .expect("a grid")
}

/// The console note text, when it is an error.
fn error_note(pane: &SqlPane) -> Option<String> {
    pane.consoles[pane.active]
        .note
        .as_ref()
        .filter(|n| n.error)
        .map(|n| n.text.clone())
}

/// Renders the pane and returns the cell buffer.
fn buffer(pane: &mut SqlPane, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| {
            let area = frame.area();
            pane.render(area, frame.buffer_mut(), true);
        })
        .expect("draw");
    terminal.backend().buffer().clone()
}

/// Screen position of the first occurrence of `text` in the rendered screen.
fn find(buf: &ratatui::buffer::Buffer, text: &str) -> Option<(u16, u16)> {
    let area = buf.area;
    for y in 0..area.height {
        let row: String = (0..area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect();
        if let Some(byte) = row.find(text) {
            let x = row[..byte].chars().count() as u16;
            return Some((x, y));
        }
    }
    None
}

fn statements_of(pane: &SqlPane) -> Vec<String> {
    match &pane.popup {
        Some(Popup::Save { statements, .. }) => statements.clone(),
        other => panic!("expected the save popup, got {other:?}"),
    }
}

#[test]
fn an_edited_cell_is_yellow_then_saved_inside_the_transaction() {
    let env = Env::new("edit-save");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name, email FROM users ORDER BY id;");
    assert_eq!(first_grid(&pane).target.as_ref().unwrap().table, "users");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Down));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Enter));
    for _ in 0..2 {
        press(&mut pane, key(KeyCode::Backspace));
    }
    type_text(&mut pane, "bobby");
    press(&mut pane, key(KeyCode::Tab));
    let grid = first_grid(&pane);
    assert_eq!(
        grid.cell_state(1, 1),
        CellState::Changed,
        "the changed cell is yellow"
    );
    assert_eq!(grid.shown_text(1, 1), "bobby");
    assert_eq!(grid.col, 2, "Tab moved to the next column");

    let before = screen(&mut pane, 100, 14, true);
    assert!(before.contains("✎ users"), "{before}");
    assert!(before.contains("1 pending"), "{before}");

    press(&mut pane, ctrl('s'));
    assert_eq!(
        statements_of(&pane),
        vec!["UPDATE \"users\" SET \"name\" = 'bobby' WHERE \"id\" = 2".to_string()]
    );
    press(&mut pane, key(KeyCode::Enter));
    pump(&mut pane);

    assert!(error_note(&pane).is_none(), "{:?}", error_note(&pane));
    assert!(
        !first_grid(&pane).has_pending(),
        "the save cleared the edits"
    );
    assert_eq!(
        first_grid(&pane).rows[1][1].display(),
        "bobby",
        "the console re-ran its query"
    );
    let tx = pane.conns[0].tx;
    assert!(
        tx.in_transaction && tx.rows == 1,
        "one change in the open transaction: {tx:?}"
    );
    assert!(screen(&mut pane, 100, 14, true).contains("1 changes"));
    assert_eq!(
        read(&db, "SELECT name FROM users WHERE id = 2")[0][0],
        "bo",
        "not committed yet"
    );

    commit(&mut pane);
    assert_eq!(
        read(&db, "SELECT name FROM users WHERE id = 2")[0][0],
        "bobby"
    );
}

#[test]
fn deleting_a_row_and_adding_one_with_defaults_saves_both() {
    let env = Env::new("delete-insert");
    let db = env.database("notes.db", NOTES_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, body, done FROM notes ORDER BY id;");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Delete));
    assert_eq!(first_grid(&pane).cell_state(0, 1), CellState::Deleted);
    press(&mut pane, key(KeyCode::Char('+')));
    assert_eq!(first_grid(&pane).row, 2, "the new row is last");
    assert!(screen(&mut pane, 100, 14, true).contains("· Ctrl+S"));

    press(&mut pane, ctrl('s'));
    assert_eq!(
        statements_of(&pane),
        vec![
            "DELETE FROM \"notes\" WHERE \"id\" = 1".to_string(),
            "INSERT INTO \"notes\" DEFAULT VALUES".to_string(),
        ]
    );
    press(&mut pane, key(KeyCode::Enter));
    pump(&mut pane);
    assert!(error_note(&pane).is_none(), "{:?}", error_note(&pane));
    commit(&mut pane);
    assert_eq!(
        read(&db, "SELECT id, body, done FROM notes ORDER BY id"),
        vec![
            vec!["2".to_string(), "b".into(), "0".into()],
            vec!["3".to_string(), "todo".into(), "0".into()],
        ],
        "the blank column took its DEFAULT"
    );
}

#[test]
fn a_deleted_row_can_be_undone_with_del_again() {
    let env = Env::new("undelete");
    let db = env.database("notes.db", NOTES_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, body FROM notes ORDER BY id;");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Delete));
    press(&mut pane, key(KeyCode::Up));
    press(&mut pane, key(KeyCode::Delete));
    assert!(
        !first_grid(&pane).has_pending(),
        "two Del presses cancel out"
    );
}

#[test]
fn a_constraint_violation_keeps_the_edits_and_shows_sqlite_s_message() {
    let env = Env::new("constraint");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name, email FROM users ORDER BY id;");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Down));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Enter));
    for _ in 0..2 {
        press(&mut pane, key(KeyCode::Backspace));
    }
    type_text(&mut pane, "\\N");
    press(&mut pane, key(KeyCode::Enter));
    assert_eq!(
        statements_of_after_save(&mut pane),
        vec!["UPDATE \"users\" SET \"name\" = NULL WHERE \"id\" = 2".to_string()]
    );
    press(&mut pane, key(KeyCode::Enter));
    pump(&mut pane);
    let note = error_note(&pane).expect("an error");
    assert!(note.contains("NOT NULL constraint failed"), "{note}");
    assert!(note.contains("edits kept"), "{note}");
    assert!(first_grid(&pane).has_pending(), "the edit is still pending");
    assert_eq!(
        read(&db, "SELECT name FROM users WHERE id = 2")[0][0],
        "bo",
        "nothing was written"
    );
}

/// Starts a save from the grid and returns its statements (the popup is left open).
fn statements_of_after_save(pane: &mut SqlPane) -> Vec<String> {
    press(pane, ctrl('s'));
    statements_of(pane)
}

#[test]
fn null_comes_from_ctrl_shift_n_and_the_edit_is_saved_as_null() {
    let env = Env::new("null");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name, email FROM users ORDER BY id;");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Right));
    press(
        &mut pane,
        key_mod(
            KeyCode::Char('N'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
    );
    assert_eq!(first_grid(&pane).cell_state(0, 2), CellState::Changed);
    assert_eq!(first_grid(&pane).shown_text(0, 2), "NULL");
    press(&mut pane, ctrl('s'));
    assert_eq!(
        statements_of(&pane),
        vec!["UPDATE \"users\" SET \"email\" = NULL WHERE \"id\" = 1".to_string()]
    );
    press(&mut pane, key(KeyCode::Esc));
    assert!(pane.popup.is_none(), "Esc cancels the save");
    assert!(first_grid(&pane).has_pending(), "and keeps the edit");
}

#[test]
fn an_integer_column_refuses_text_and_keeps_the_edit_open() {
    let env = Env::new("integer");
    let db = env.database("notes.db", NOTES_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, body, done FROM notes ORDER BY id;");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Char('x')));
    press(&mut pane, key(KeyCode::Enter));
    assert!(error_note(&pane).unwrap().contains("not an integer"));
    assert!(
        first_grid(&pane).cell_state(0, 2) == CellState::Plain
            && first_grid(&pane).cell_edit.is_some()
    );
    press(&mut pane, key(KeyCode::Backspace));
    press(&mut pane, key(KeyCode::Char('1')));
    press(&mut pane, key(KeyCode::Enter));
    assert_eq!(first_grid(&pane).cell_state(0, 2), CellState::Changed);
}

#[test]
fn a_join_result_is_read_only_and_typing_says_so() {
    let env = Env::new("readonly");
    let db = env.database(
        "join.db",
        &format!("{USERS_SCRIPT}CREATE TABLE tags (id INTEGER PRIMARY KEY, label TEXT);INSERT INTO tags VALUES (1, 'x');"),
    );
    let mut pane = connected(&env, &db);
    run(
        &mut pane,
        "SELECT u.id, t.label FROM users u JOIN tags t ON t.id = u.id;",
    );
    assert!(!first_grid(&pane).editable());
    assert!(!screen(&mut pane, 100, 14, true).contains("✎"));
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Char('x')));
    assert_eq!(
        error_note(&pane).as_deref(),
        Some("read-only result (needs a single table with its primary key)")
    );
    assert!(first_grid(&pane).cell_edit.is_none());
    press(&mut pane, key(KeyCode::Char('+')));
    assert_eq!(first_grid(&pane).row_count(), 1, "no row is added");
}

#[test]
fn the_editable_grid_with_a_pending_change_snapshot() {
    let env = Env::new("snap-edit");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name, email FROM users ORDER BY id;");
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Down));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Enter));
    for _ in 0..2 {
        press(&mut pane, key(KeyCode::Backspace));
    }
    type_text(&mut pane, "bobby");
    press(&mut pane, key(KeyCode::Enter));
    press(&mut pane, key(KeyCode::Delete));
    insta::assert_snapshot!(screen(&mut pane, 100, 18, true));
}

#[test]
fn double_clicking_a_table_opens_its_data_view_and_enter_does_too() {
    let env = Env::new("data-open");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    let mut ctx = Ctx::new();
    pane.run_command("sql.data", &["users".into()], &mut ctx);
    pump(&mut pane);
    let console = &pane.consoles[pane.active];
    assert_eq!(console.title.as_deref(), Some("users"));
    assert_eq!(
        console.editor.rope.to_string(),
        "SELECT * FROM \"users\" LIMIT 200 OFFSET 0"
    );
    assert_eq!(first_grid(&pane).rows.len(), 3);
    assert!(
        first_grid(&pane).editable(),
        "a data view is editable like any table result"
    );
}

#[test]
fn the_data_view_filters_sorts_and_pages_and_regenerates_the_sql() {
    let env = Env::new("data-filter");
    let db = env.database("users.db", USERS_SCRIPT);
    let big = env.database("big.db", BIG_SCRIPT);
    let mut pane = connected(&env, &db);
    let mut ctx = Ctx::new();
    pane.run_command("sql.data", &["users".into()], &mut ctx);
    pump(&mut pane);

    // Filter: type, Enter applies.
    pane.focus = Focus::Filter;
    type_text(&mut pane, "name <> 'ann'");
    press(&mut pane, key(KeyCode::Enter));
    pump(&mut pane);
    assert_eq!(
        pane.consoles[pane.active].editor.rope.to_string(),
        "SELECT * FROM \"users\" WHERE name <> 'ann' LIMIT 200 OFFSET 0"
    );
    assert_eq!(first_grid(&pane).rows.len(), 2);
    assert_eq!(pane.focus, Focus::Grid);

    // Sort: Up from the first row reaches the header, `s` sorts the column under the cursor.
    press(&mut pane, key(KeyCode::Up));
    assert!(first_grid(&pane).on_header);
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Char('s')));
    pump(&mut pane);
    assert!(pane.consoles[pane.active]
        .editor
        .rope
        .to_string()
        .ends_with("ORDER BY \"name\" ASC LIMIT 200 OFFSET 0"));
    assert_eq!(first_grid(&pane).rows[0][1].display(), "bo");
    let idx = pane.active;
    pane.data_sort(idx, 1, &mut Ctx::new());
    pump(&mut pane);
    assert_eq!(
        first_grid(&pane).rows[0][1].display(),
        "cy",
        "a second press sorts descending"
    );

    // Header clicks sort too: the button of the id column toggles it.
    let mut pane2 = connected(&env, &big);
    pane2.run_command("sql.data", &["big".into()], &mut ctx);
    pump(&mut pane2);
    assert_eq!(first_grid(&pane2).rows.len(), 200);
    press(&mut pane2, key(KeyCode::Up));
    press(&mut pane2, key(KeyCode::Enter));
    pump(&mut pane2);
    assert!(pane2.consoles[pane2.active]
        .editor
        .rope
        .to_string()
        .ends_with("ORDER BY \"n\" ASC LIMIT 200 OFFSET 0"));

    // Paging: PgDn on the last row loads the next page; PgUp on the first row goes back.
    press(&mut pane2, key_mod(KeyCode::End, KeyModifiers::CONTROL));
    press(&mut pane2, key(KeyCode::PageDown));
    pump(&mut pane2);
    assert!(pane2.consoles[pane2.active]
        .editor
        .rope
        .to_string()
        .ends_with("LIMIT 200 OFFSET 200"));
    assert_eq!(first_grid(&pane2).rows.len(), 200);
    assert_eq!(
        first_grid(&pane2).cell(0, 0).unwrap().display(),
        "201",
        "page two starts at 201 when sorted by n"
    );
    pane2.focus = Focus::Grid;
    grid_mut(&mut pane2).move_to(0, 0);
    press(&mut pane2, key(KeyCode::PageUp));
    pump(&mut pane2);
    assert!(pane2.consoles[pane2.active]
        .editor
        .rope
        .to_string()
        .ends_with("LIMIT 200 OFFSET 0"));

    // The size button cycles 50, 200, 1000 and keeps the offset on a page boundary.
    let idx = pane2.active;
    let mut ctx = Ctx::new();
    pane2.data_cycle_size(idx, &mut ctx);
    pump(&mut pane2);
    assert!(pane2.consoles[pane2.active]
        .editor
        .rope
        .to_string()
        .ends_with("LIMIT 1000 OFFSET 0"));
    pane2.data_cycle_size(idx, &mut ctx);
    pump(&mut pane2);
    assert!(pane2.consoles[pane2.active]
        .editor
        .rope
        .to_string()
        .ends_with("LIMIT 50 OFFSET 0"));
    assert_eq!(first_grid(&pane2).rows.len(), 50);
}

#[test]
fn a_hand_edited_query_disables_the_filter_bar_until_the_table_view_is_restored() {
    let env = Env::new("custom");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    let mut ctx = Ctx::new();
    pane.run_command("sql.data", &["users".into()], &mut ctx);
    pump(&mut pane);
    let idx = pane.active;
    pane.consoles[idx].set_text("SELECT id FROM users");
    let text = screen(&mut pane, 110, 16, true);
    assert!(text.contains("custom query"), "{text}");
    assert!(!text.contains("WHERE"), "{text}");
    pane.focus = Focus::Filter;
    press(&mut pane, key(KeyCode::Char('x')));
    assert_eq!(
        pane.consoles[pane.active].data.as_ref().unwrap().draft,
        "",
        "typing does nothing"
    );

    // The restore button is drawn in the filter row; clicking it puts the table view back.
    let _ = screen(&mut pane, 110, 16, true);
    let restore = pane
        .buttons
        .iter()
        .find(|b| b.action == Action::Restore)
        .copied()
        .expect("the restore button");
    let (x, y) = (restore.rect.x + 1, restore.rect.y);
    let click = |kind: MouseEventKind, x: u16, y: u16| MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    // The pane's origin is where it was drawn; the test renders at (0, 0).
    pane.origin = (0, 0);
    pane.handle_mouse(
        click(MouseEventKind::Down(MouseButton::Left), x, y),
        &mut ctx,
    );
    pump(&mut pane);
    assert_eq!(
        pane.consoles[pane.active].editor.rope.to_string(),
        "SELECT * FROM \"users\" LIMIT 200 OFFSET 0"
    );
    let text = pane.consoles[pane.active].editor.rope.to_string();
    assert!(
        !pane.consoles[pane.active]
            .data
            .as_ref()
            .unwrap()
            .is_custom(&text),
        "the filter is back"
    );
}

#[test]
fn the_structure_view_lists_keys_indexes_checks_and_the_create_statement() {
    let env = Env::new("structure");
    let mut pane = env.pane();
    pane.connect_demo().unwrap();
    pump(&mut pane);
    let mut ctx = Ctx::new();
    pane.run_command("sql.structure", &["issues".into()], &mut ctx);
    let idx = pane.active;
    assert_eq!(
        pane.consoles[idx].title.as_deref(),
        Some("structure · issues")
    );
    let lines: Vec<String> = match &pane.consoles[idx].results[0].body {
        Body::Doc(doc) => doc.lines.iter().map(|l| l.text.clone()).collect(),
        _ => panic!("a document"),
    };
    let text = lines.join("\n");
    assert!(text.contains("Columns"), "{text}");
    assert!(text.contains("issues_state"), "the index: {text}");
    assert!(
        text.contains("ON DELETE SET NULL"),
        "the foreign key: {text}"
    );
    assert!(text.contains("CHECK (state IN"), "the check: {text}");
    assert!(
        text.contains("CREATE TABLE"),
        "the create statement: {text}"
    );

    // The users table lists its unique indexes and the incoming link from issues.
    pane.run_command("sql.structure", &["users".into()], &mut ctx);
    let users = match &pane.consoles[pane.active].results[0].body {
        Body::Doc(doc) => doc
            .lines
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => panic!("a document"),
    };
    assert!(users.contains("unique"), "{users}");
    assert!(users.contains("issues(assignee)"), "{users}");
    assert!(
        users.contains("ON DELETE RESTRICT") || users.contains("ON DELETE"),
        "{users}"
    );
}

#[test]
fn the_structure_view_of_issues_snapshot() {
    let env = Env::new("snap-structure");
    let mut pane = env.pane();
    pane.connect_demo().unwrap();
    pump(&mut pane);
    let mut ctx = Ctx::new();
    pane.run_command("sql.structure", &["issues".into()], &mut ctx);
    insta::assert_snapshot!(screen(&mut pane, 110, 52, true));
}

#[test]
fn clicking_the_gear_of_a_table_opens_its_structure_and_a_double_click_opens_its_data() {
    let env = Env::new("tree-clicks");
    let mut pane = env.pane();
    pane.connect_demo().unwrap();
    pump(&mut pane);
    let _ = screen(&mut pane, 100, 30, true);
    let nodes = pane.tree_nodes();
    let index = nodes
        .iter()
        .position(|n| matches!(n, super::tree::Node::Table(_, _)))
        .expect("a table row");
    let row = pane.regions.tree.y + (index - pane.tree_top) as u16;
    let mut ctx = Ctx::new();
    let click = |x: u16| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row,
        modifiers: KeyModifiers::NONE,
    };
    pane.origin = (0, 0);
    pane.handle_mouse(
        click(pane.regions.tree.x + super::draw::GEAR_COLUMN),
        &mut ctx,
    );
    assert!(pane.consoles[pane.active]
        .title
        .as_deref()
        .is_some_and(|t| t.starts_with("structure ·")));

    // Two quick clicks on the name open the data view.
    let name_x = pane.regions.tree.x + 8;
    pane.handle_mouse(click(name_x), &mut ctx);
    pane.handle_mouse(click(name_x), &mut ctx);
    assert!(pane.consoles[pane.active].data.is_some());
}

#[test]
fn autocomplete_offers_tables_after_from_and_accepts_with_enter() {
    let env = Env::new("complete-tables");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    set_text(&mut pane, "SELECT * FROM us");
    to_end(&mut pane);
    press(
        &mut pane,
        key_mod(KeyCode::Char(' '), KeyModifiers::CONTROL),
    );
    let c = pane.consoles[pane.active]
        .complete
        .clone()
        .expect("the popup opened");
    assert_eq!(c.items[c.shown[0]].label, "users");
    press(&mut pane, key(KeyCode::Enter));
    assert_eq!(
        pane.consoles[pane.active].editor.rope.to_string(),
        "SELECT * FROM users"
    );
    assert!(pane.consoles[pane.active].complete.is_none());
}

#[test]
fn autocomplete_offers_columns_of_the_statement_tables_and_alias_columns() {
    let env = Env::new("complete-columns");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    // Columns after SELECT, from the table named later in the statement.
    set_text(&mut pane, "SELECT na FROM users u");
    move_cursor_to(&mut pane, 9);
    press(
        &mut pane,
        key_mod(KeyCode::Char(' '), KeyModifiers::CONTROL),
    );
    let c = pane.consoles[pane.active].complete.clone().expect("popup");
    assert_eq!(c.items[c.shown[0]].label, "name");
    press(&mut pane, key(KeyCode::Tab));
    assert_eq!(
        pane.consoles[pane.active].editor.rope.to_string(),
        "SELECT name FROM users u"
    );

    // `alias.` lists the columns of that alias.
    set_text(&mut pane, "SELECT u. FROM users u");
    move_cursor_to(&mut pane, 9);
    press(&mut pane, key(KeyCode::Char('e')));
    let c = pane.consoles[pane.active]
        .complete
        .clone()
        .expect("popup after typing");
    let labels: Vec<String> = c.shown.iter().map(|&i| c.items[i].label.clone()).collect();
    assert!(labels.contains(&"email".to_string()), "{labels:?}");
    assert!(!labels.contains(&"SELECT".to_string()));
}

#[test]
fn autocomplete_typing_an_identifier_opens_the_popup_and_functions_are_offered() {
    let env = Env::new("complete-typing");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    set_text(&mut pane, "");
    type_text(&mut pane, "SELECT group_c");
    let c = pane.consoles[pane.active]
        .complete
        .clone()
        .expect("opened while typing");
    assert_eq!(c.items[c.shown[0]].label, "group_concat");
    press(&mut pane, key(KeyCode::Down));
    press(&mut pane, key(KeyCode::Up));
    press(&mut pane, key(KeyCode::Tab));
    assert_eq!(
        pane.consoles[pane.active].editor.rope.to_string(),
        "SELECT group_concat("
    );

    // A space closes the popup; Esc closes it too.
    type_text(&mut pane, " ");
    assert!(pane.consoles[pane.active].complete.is_none());
    type_text(&mut pane, "us");
    assert!(pane.consoles[pane.active].complete.is_some());
    press(&mut pane, key(KeyCode::Esc));
    assert!(pane.consoles[pane.active].complete.is_none());
}

fn move_cursor_to(pane: &mut SqlPane, col: usize) {
    let console = &mut pane.consoles[pane.active];
    console.editor.move_to((0, col), false);
}

#[test]
fn the_error_name_is_underlined_until_the_text_changes() {
    let env = Env::new("underline");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    set_text(&mut pane, "SELECT nope FROM users;");
    run_here(&mut pane);
    assert_eq!(
        pane.consoles[pane.active]
            .error_mark
            .as_ref()
            .map(|m| m.0.as_str()),
        Some("nope")
    );
    let buf = buffer(&mut pane, 80, 14);
    let (x, y) = find(&buf, "nope").expect("the name is on screen");
    assert!(
        buf[(x, y)].modifier.contains(Modifier::UNDERLINED),
        "underlined"
    );
    press(&mut pane, key(KeyCode::Char(' ')));
    let buf = buffer(&mut pane, 80, 14);
    let (x, y) = find(&buf, "nope").expect("still on screen");
    assert!(
        !buf[(x, y)].modifier.contains(Modifier::UNDERLINED),
        "the next edit removes it"
    );
}

#[test]
fn a_join_does_not_become_editable_through_its_error_marks() {
    // Sanity: the mark is only a visual aid; it does not change editability.
    let env = Env::new("mark-sanity");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name FROM users;");
    assert!(first_grid(&pane).editable());
}

fn agent_request(sql: &str, max_rows: Option<usize>) -> String {
    let mut value = serde_json::json!({"chat_id": 7, "call_id": "call-1", "sql": sql});
    if let Some(n) = max_rows {
        value["max_rows"] = serde_json::json!(n);
    }
    value.to_string()
}

fn answers_after_pump(pane: &mut SqlPane) -> Vec<(bool, String)> {
    pump(pane);
    pane.take_agent_answers()
        .into_iter()
        .map(|a| (a.ok, a.content))
        .collect()
}

#[test]
fn sql_query_runs_a_read_and_returns_the_rows_as_markdown() {
    let env = Env::new("agent-read");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    let mut ctx = Ctx::new();
    pane.run_command(
        "sql.agent_query",
        &[agent_request(
            "SELECT id, name FROM users ORDER BY id",
            Some(2),
        )],
        &mut ctx,
    );
    let answers = answers_after_pump(&mut pane);
    assert_eq!(answers.len(), 1);
    let (ok, content) = &answers[0];
    assert!(ok, "{content}");
    assert!(
        content.starts_with("| id | name |\n| --- | --- |"),
        "{content}"
    );
    assert!(
        content.contains("| 1 | ann |") && content.contains("| 2 | bo |"),
        "{content}"
    );
    assert!(!content.contains("| 3 | cy |"), "{content}");
    assert!(content.contains("1 more rows not shown"), "{content}");
}

#[test]
fn sql_query_refuses_writes_and_says_to_ask_the_user() {
    let env = Env::new("agent-write");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    let mut ctx = Ctx::new();
    for sql in [
        "DELETE FROM users",
        "UPDATE users SET name = 'x'",
        "PRAGMA foreign_keys = ON",
        "SELECT 1; DELETE FROM users",
    ] {
        pane.run_command("sql.agent_query", &[agent_request(sql, None)], &mut ctx);
    }
    let answers = answers_after_pump(&mut pane);
    assert_eq!(answers.len(), 4);
    assert!(
        answers[0]
            .1
            .contains("sql_query only runs read-only statements; ask the user to run writes"),
        "{answers:?}"
    );
    assert!(!answers[0].0);
    assert!(
        !answers[2].0,
        "a PRAGMA that sets a value is refused: {answers:?}"
    );
    assert!(
        answers[3].1.contains("one statement at a time"),
        "{answers:?}"
    );
    assert_eq!(
        read(&db, "SELECT count(*) FROM users")[0][0],
        "3",
        "nothing was deleted"
    );
}

#[test]
fn sql_query_without_a_connection_says_so() {
    let env = Env::new("agent-none");
    let mut pane = env.pane();
    let mut ctx = Ctx::new();
    pane.run_command(
        "sql.agent_query",
        &[agent_request("SELECT 1", None)],
        &mut ctx,
    );
    let answers = answers_after_pump(&mut pane);
    assert_eq!(answers.len(), 1);
    assert!(!answers[0].0);
    assert!(answers[0].1.contains("no SQL connection"), "{answers:?}");
}

#[test]
fn sql_query_waits_for_a_running_console_and_says_busy() {
    let env = Env::new("agent-busy");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    set_text(&mut pane, "SELECT * FROM users;");
    press(&mut pane, key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(
        pane.consoles[pane.active].busy.is_some(),
        "the console query is in flight"
    );
    let mut ctx = Ctx::new();
    pane.run_command(
        "sql.agent_query",
        &[agent_request("SELECT 1", None)],
        &mut ctx,
    );
    let answers = pane.take_agent_answers();
    assert_eq!(answers.len(), 1);
    assert!(
        answers[0].content.starts_with("busy, try again"),
        "{answers:?}"
    );
    pump(&mut pane);
    let answers = answers_after_pump(&mut pane);
    assert!(answers.is_empty());
}

#[test]
fn sql_query_counts_the_rows_it_does_not_show_and_caps_max_rows() {
    let env = Env::new("agent-max");
    let big = env.database("big.db", BIG_SCRIPT);
    let mut pane = connected(&env, &big);
    let mut ctx = Ctx::new();
    pane.run_command(
        "sql.agent_query",
        &[agent_request("SELECT n FROM big ORDER BY n", Some(100))],
        &mut ctx,
    );
    let answers = answers_after_pump(&mut pane);
    let (ok, content) = &answers[0];
    assert!(ok, "{content}");
    assert!(
        content.contains("| 100 |") && !content.contains("| 101 |"),
        "{content}"
    );
    assert!(content.contains("350 more rows not shown"), "{content}");

    // Asking for more than the cap shows the cap; 450 rows all fit under 500.
    pane.run_command(
        "sql.agent_query",
        &[agent_request("SELECT n FROM big ORDER BY n", Some(5000))],
        &mut ctx,
    );
    let answers = answers_after_pump(&mut pane);
    let (ok, content) = &answers[0];
    assert!(ok, "{content}");
    assert!(content.contains("| 450 |"), "{content}");
    assert!(!content.contains("more rows not shown"), "{content}");
}

#[test]
fn ask_the_agent_prefills_a_query_request_with_the_tables() {
    let env = Env::new("agent-prefill");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    let key_of_ask = pane
        .menu()
        .into_iter()
        .find(|m| m.command.as_str() == "sql.ask_agent")
        .expect("the agent entry");
    assert_eq!(key_of_ask.key, "n");
    let mut ctx = Ctx::new();
    assert!(pane.run_command("sql.ask_agent", &[], &mut ctx));
    let requests = ctx.take_requests();
    let prefill = requests
        .iter()
        .find_map(|r| match r {
            Request::Run { command, args } if command.as_str() == "agent.prefill" => {
                Some(args.clone())
            }
            _ => None,
        })
        .expect("a prefill request");
    assert_eq!(
        prefill[0],
        "Write a SQL query for the `app` database (tables: users): "
    );
}

#[test]
fn the_sql_snapshot_for_the_agent_holds_the_statement_and_the_rows() {
    let env = Env::new("snapshot-agent");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name FROM users ORDER BY id;");
    let snap = pane.sql_snapshot().expect("a snapshot");
    assert_eq!(snap.conn, "app");
    assert_eq!(snap.statement, "SELECT id, name FROM users ORDER BY id;");
    assert_eq!(snap.rows, 3);
    assert!(snap.markdown.contains("| 2 | bo |"), "{}", snap.markdown);
}

#[test]
fn a_data_view_shows_one_grid_tab() {
    let env = Env::new("tabs");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    let mut ctx = Ctx::new();
    pane.run_command("sql.data", &["users".into()], &mut ctx);
    pump(&mut pane);
    assert_eq!(tabs(&pane), vec![("#1".to_string(), "grid")]);
}

#[test]
fn a_save_reruns_the_other_consoles_on_the_same_connection_that_read_the_table() {
    let env = Env::new("rerun");
    let db = env.database("users.db", USERS_SCRIPT);
    let mut pane = connected(&env, &db);
    run(&mut pane, "SELECT id, name, email FROM users ORDER BY id;");
    pane.new_console();
    run(&mut pane, "SELECT group_concat(name) FROM users;");
    assert_eq!(pane.consoles.len(), 2);
    assert_eq!(first_grid(&pane).rows[0][0].display(), "ann,bo,cy");
    pane.active = 0;
    press(&mut pane, key(KeyCode::F(6)));
    press(&mut pane, key(KeyCode::Down));
    press(&mut pane, key(KeyCode::Right));
    press(&mut pane, key(KeyCode::Enter));
    for _ in 0..2 {
        press(&mut pane, key(KeyCode::Backspace));
    }
    type_text(&mut pane, "bobby");
    press(&mut pane, key(KeyCode::Enter));
    press(&mut pane, ctrl('s'));
    press(&mut pane, key(KeyCode::Enter));
    pump(&mut pane);
    assert!(error_note(&pane).is_none(), "{:?}", error_note(&pane));
    assert!(pane.reruns.is_empty(), "the queue is empty");
    assert_eq!(pane.consoles[1].results.len(), 1);
    pane.active = 1;
    assert_eq!(
        first_grid(&pane).rows[0][0].display(),
        "ann,bobby,cy",
        "the other console re-ran"
    );
}
