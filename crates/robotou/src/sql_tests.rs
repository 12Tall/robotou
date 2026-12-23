use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::{keymap::Keymap, PaneKind};
use serde_json::json;

use crate::{
    app::{App, Focus, Launcher},
    modes::Mode,
};

#[test]
fn sql_commands_switch_workspace_and_paste_edits_the_draft() {
    let mut app = App::new_default();
    // No console until a sql command needs one: then the DB box opens with it.
    assert!(!app.panes.values().any(|p| p.kind() == PaneKind::Sql));
    let code = app.ws.active_tab().layout.clone();
    app.execute("sql.prompt_connect", vec![]).unwrap();
    assert_eq!(app.modal, Some(Launcher::Db));
    assert_eq!(app.focus, Focus::Modal);
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Sql);
    assert_eq!(app.box_of(app.focused_id()), Some(Launcher::Db));
    assert_eq!(
        app.ws.active_tab().layout,
        code,
        "the code tab is left alone"
    );
    let Mode::Palette(line) = &app.mode else {
        panic!("connect menu must open the palette")
    };
    assert_eq!(line.text(), ">connect ");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_paste("SELECT 42;");
    let pane = app.panes.get(&app.focused_id()).unwrap();
    assert_eq!(pane.save_state()["draft"], "SELECT 42;");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(app
        .panes
        .get(&app.focused_id())
        .unwrap()
        .status()
        .unwrap()
        .contains("connect a database first"));
    // The key executed SQL; it did not insert a newline into the draft.
    assert_eq!(
        app.panes.get(&app.focused_id()).unwrap().save_state()["draft"],
        "SELECT 42;"
    );
    assert!(app.registry.find_slash("sql connect").is_some());
    assert!(app.registry.find_slash("sql run").is_some());
}

#[test]
fn old_sql_placeholders_upgrade_without_touching_disk() {
    let mut app = App::new_default();
    // An older session: a SQL tab holding the SQL pane, saved as a placeholder.
    let id = app.ws.alloc_pane_id();
    app.ws
        .tabs
        .insert(1, robotou_core::workspace::Tab::new("sql", id));
    app.panes.insert(
        id,
        crate::panes::make_pane(&PaneKind::Sql, &serde_json::Value::Null),
    );
    let mut session = app.capture();
    let record = session
        .panes
        .iter_mut()
        .find(|r| r.kind == PaneKind::Sql)
        .unwrap();
    record.kind = PaneKind::Placeholder("sql".into());
    record.state = json!({"path":"/not/a/real/database.sqlite", "draft":"DROP TABLE important;"});
    app = App::from_session(session, "test", Keymap::defaults());
    // The SQL tab's console went to the DB box; the code tab keeps its editor alone.
    assert!(!app.ws.tabs.iter().any(|t| t.name == "sql"));
    let code = &app.ws.tabs[0];
    assert_eq!(code.layout.pane_ids().len(), 1);
    assert!(!code
        .layout
        .pane_ids()
        .iter()
        .any(|id| app.panes[id].kind() == PaneKind::Sql));
    let console = app.boxes[&Launcher::Db]
        .pane_ids()
        .into_iter()
        .find(|id| app.panes[id].kind() == PaneKind::Sql)
        .expect("the console is in the DB box");
    let sql = &app.panes[&console];
    assert!(sql.status().unwrap().contains("disconnected"));
    assert_eq!(sql.save_state()["draft"], "DROP TABLE important;");
    // Only paths and the draft: never results, modes or live handles.
    let mut keys: Vec<_> = sql
        .save_state()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort();
    assert_eq!(keys, ["active", "connections", "draft", "path"]);
}

#[test]
fn sql_commands_from_another_tab_go_back_to_the_console_used_last() {
    let mut app = crate::tests::app_with_user_tabs();
    let editor = app.focused_id();
    app.execute("sql.focus", vec![]).unwrap();
    let console = app.focused_id();
    assert_eq!(app.panes[&console].kind(), PaneKind::Sql);
    assert_eq!(
        app.panes[&editor].kind(),
        PaneKind::Editor,
        "the editor stays"
    );
    assert_eq!(app.box_of(console), Some(Launcher::Db));
    app.execute("panel.toggle_db", vec![]).unwrap();
    assert_eq!(app.modal, None, "the launcher again closes the box");
    app.execute("tab.goto", vec!["notes".into()]).unwrap();
    app.execute("sql.focus", vec![]).unwrap();
    assert_eq!(app.ws.active_tab().name, "notes", "the tab stays");
    assert_eq!(app.focused_id(), console, "no second console");
    let consoles = app.boxes[&Launcher::Db]
        .pane_ids()
        .into_iter()
        .filter(|id| app.panes[id].kind() == PaneKind::Sql)
        .count();
    assert_eq!(consoles, 1);
}

#[test]
fn closing_a_console_with_a_draft_asks_first() {
    let mut app = App::new_default();
    app.execute("sql.focus", vec![]).unwrap();
    let console = app.focused_id();
    app.handle_paste("SELECT 1;");
    app.execute("pane.close", vec![]).unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(asked.contains("SQL draft"), "{asked}");
    assert!(app.panes.contains_key(&console));
    app.answer_confirm(true);
    assert!(!app.panes.contains_key(&console));
}

#[test]
fn closing_last_console_replaces_it_in_place_and_round_trips_every_layout() {
    use robotou_core::layout::{Layout, SplitDir};
    use robotou_core::session::{BoxRecord, PaneRecord};
    use robotou_core::PaneId;

    for case in ["default", "custom-ratio", "panel-less", "opaque-stack"] {
        let mut file = App::new_default().capture();
        file.boxes.retain(|record| record.name != "db");
        let panel = file
            .panes
            .iter()
            .find(|record| record.kind == PaneKind::SqlPanel)
            .unwrap()
            .id;
        let console = PaneId(file.next_pane + 700);
        file.panes.push(PaneRecord::new(
            console,
            PaneKind::Sql,
            serde_json::Value::Null,
        ));

        let mut layout = match case {
            "panel-less" => Layout::leaf(console),
            _ => {
                let mut layout = Layout::leaf(panel);
                assert!(layout.split(panel, SplitDir::Right, console));
                layout
            }
        };
        match case {
            "default" => assert!(layout.set_ratio_at(&[], 0.3)),
            "custom-ratio" => assert!(layout.set_ratio_at(&[], 0.43)),
            "opaque-stack" => {
                assert!(layout.set_ratio_at(&[], 0.64));
                let opaque = PaneId(file.next_pane + 701);
                let kind = PaneKind::Addon {
                    addon: robotou_addon_api::AddonId::new("future-db").unwrap(),
                    view: robotou_addon_api::ViewId::new("opaque-stack").unwrap(),
                };
                file.panes.push(PaneRecord::new(
                    opaque,
                    kind,
                    serde_json::json!({"opaque":"kept"}),
                ));
                assert!(layout.stack_onto(console, opaque));
                assert!(layout.show(console));
            }
            "panel-less" => {}
            _ => unreachable!(),
        }
        file.boxes
            .push(BoxRecord::new("db".into(), layout.clone(), console));

        let mut app = App::from_session(file, case, Keymap::defaults());
        app.open_modal(Launcher::Db);
        app.focus_pane(console);
        app.execute("pane.close", Vec::new()).unwrap();
        assert!(!app.panes.contains_key(&console), "{case}");
        let replacement = app.boxes[&Launcher::Db]
            .pane_ids()
            .into_iter()
            .find(|id| app.panes[id].kind() == PaneKind::Sql)
            .unwrap();
        let mut expected = layout;
        assert!(expected.replace(console, replacement));
        let area = &app.boxes[&Launcher::Db];
        assert_eq!(area.layout, expected, "{case}");
        assert_eq!(area.focus, replacement, "{case}");
        assert_eq!(app.focused_id(), replacement, "{case}");

        let captured = app.capture();
        let saved = captured
            .boxes
            .iter()
            .find(|record| record.name == "db")
            .unwrap();
        assert_eq!(saved.layout, expected, "capture {case}");
        assert_eq!(saved.focus, replacement, "capture {case}");
        let restored = App::from_session(captured, "db-restored", Keymap::defaults());
        let restored_area = &restored.boxes[&Launcher::Db];
        assert_eq!(restored_area.layout, expected, "restore {case}");
        assert_eq!(restored_area.focus, replacement, "restore {case}");
    }
}

/// Records the agent answers broadcast to it.
struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<(bool, String)>>>);

impl robotou_core::Pane for Recorder {
    fn kind(&self) -> PaneKind {
        PaneKind::Agent
    }
    fn title(&self) -> String {
        "recorder".into()
    }
    fn render(
        &mut self,
        _: ratatui::layout::Rect,
        _: &mut ratatui::buffer::Buffer,
        _: bool,
        _: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
    }
    fn handle_event(&mut self, ev: &robotou_core::PaneEvent, _: &mut robotou_core::Ctx) {
        if let robotou_core::PaneEvent::AgentToolResult { ok, content, .. } = ev {
            self.0.lock().unwrap().push((*ok, content.clone()));
        }
    }
}

fn tick_until(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) {
    let start = std::time::Instant::now();
    while !done(app) {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "{what}"
        );
        app.tick();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn sql_status(app: &App) -> String {
    app.panes
        .values()
        .find(|p| p.kind() == PaneKind::Sql)
        .and_then(|p| p.status())
        .unwrap_or_default()
}

/// Runs `sql_query` as the agent would and waits for the answer.
fn sql_query(app: &mut App, input: serde_json::Value) -> (bool, String) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let id = app.ws.alloc_pane_id();
    app.panes.insert(id, Box::new(Recorder(seen.clone())));
    app.run_agent_tool(1, "c1".into(), "sql_query".into(), input);
    tick_until(app, "the agent got no answer", |_| {
        !seen.lock().unwrap().is_empty()
    });
    app.panes.remove(&id);
    let answer = seen.lock().unwrap()[0].clone();
    answer
}

#[test]
fn the_agent_queries_the_open_database_read_only_and_mentions_it() {
    let dir = crate::test_temp::dir("sql-agent");
    let path = dir.join("shop.db");
    robotou_sql::Database::create(&path).unwrap();
    let db = robotou_sql::Database::open(&path, robotou_sql::OpenMode::ReadWrite).unwrap();
    let go = |sql: &str| {
        db.execute(
            sql,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
    };
    go("CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT)");
    go("INSERT INTO items(name) VALUES ('pen'), ('ink'), ('paper')");
    drop(db);

    let mut app = App::new_default();
    let (ok, text) = sql_query(&mut app, json!({"sql": "SELECT 1"}));
    assert!(!ok && text.contains("no SQL console is open"), "{text}");

    app.execute("sql.connect", vec![path.to_string_lossy().into_owned()])
        .unwrap();
    tick_until(&mut app, "never connected", |app| {
        sql_status(app).starts_with("Connected")
    });
    let (ok, text) = sql_query(
        &mut app,
        json!({"sql": "SELECT id, name FROM items ORDER BY id", "max_rows": 2}),
    );
    assert!(ok, "{text}");
    assert!(
        text.starts_with("Database: shop.db\n\n| id | name |"),
        "{text}"
    );
    assert!(
        text.contains("| 2 | ink |") && !text.contains("paper"),
        "{text}"
    );
    assert!(text.contains("2 rows shown; the result has more"), "{text}");

    let (ok, text) = sql_query(&mut app, json!({"sql": "DELETE FROM items"}));
    assert!(!ok);
    assert_eq!(text, robotou_sql::REFUSED_WRITE);
    let (ok, text) = sql_query(&mut app, json!({"sql": "PRAGMA table_info(items)"}));
    assert!(ok && text.contains("| name |"), "{text}");

    // `@sql` attaches the draft and the user's last result (the agent's did not replace it).
    app.handle_paste("SELECT name FROM items WHERE id = 3");
    app.execute("sql.execute", vec![]).unwrap();
    tick_until(&mut app, "the user's query never finished", |app| {
        sql_status(app).contains("rows shown")
    });
    let snapshot = app
        .panes
        .values()
        .find_map(|p| p.sql_snapshot())
        .expect("a snapshot");
    assert_eq!(snapshot.database, "shop.db");
    assert_eq!(snapshot.statement, "SELECT name FROM items WHERE id = 3");
    assert_eq!(snapshot.rows, 1);
    assert!(
        snapshot.markdown.contains("| paper |"),
        "{}",
        snapshot.markdown
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_typed_filter_keeps_its_quotes() {
    let dir = crate::test_temp::dir("sql-filter");
    let path = dir.join("names.db");
    robotou_sql::Database::create(&path).unwrap();
    let db = robotou_sql::Database::open(&path, robotou_sql::OpenMode::ReadWrite).unwrap();
    for sql in [
        "CREATE TABLE people(name TEXT)",
        "INSERT INTO people VALUES ('bob'), ('o''hara'), ('a  b')",
    ] {
        db.execute(
            sql,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
    }
    drop(db);
    let mut app = App::new_default();
    app.execute("sql.connect", vec![path.to_string_lossy().into_owned()])
        .unwrap();
    tick_until(&mut app, "never connected", |app| {
        sql_status(app).starts_with("Connected")
    });
    app.run_cmdline("sql go people");
    tick_until(&mut app, "no data view", |app| {
        sql_status(app).starts_with("people: rows 1–3")
    });
    for (line, shown) in [
        ("sql filter name = 'bob'", "people: rows 1–1"),
        (
            "sql filter name = 'o''hara' OR name = \"name\"",
            "people: rows 1–3",
        ),
        (
            "sql filter  name = 'a  b' ",
            "people: rows 1–1 · filter: name = 'a b'",
        ),
    ] {
        app.run_cmdline(line);
        tick_until(&mut app, line, |app| sql_status(app).starts_with(shown));
    }
    app.run_cmdline("sql filter");
    tick_until(&mut app, "filter not cleared", |app| {
        sql_status(app).starts_with("people: rows 1–3 ·")
    });
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sql_text_given_to_the_pane_runs_and_leaves_the_draft_alone() {
    let dir = crate::test_temp::dir("sql-bar");
    let path = dir.join("bar.db");
    robotou_sql::Database::create(&path).unwrap();
    let mut app = App::new_default();
    app.execute("sql.connect", vec![path.to_string_lossy().into_owned()])
        .unwrap();
    tick_until(&mut app, "never connected", |app| {
        sql_status(app).starts_with("Connected")
    });
    let draft = |app: &App| {
        app.panes
            .values()
            .find(|p| p.kind() == PaneKind::Sql)
            .unwrap()
            .save_state()["draft"]
            .clone()
    };
    let before = draft(&app);
    app.execute(
        "sql.run_text",
        vec!["SELECT 6 * 7 AS answer;\nSELECT 'two'".into()],
    )
    .unwrap();
    tick_until(&mut app, "statements did not run", |app| {
        sql_status(app).starts_with("Statement 2 of 2: 1 rows shown")
    });
    assert_eq!(draft(&app), before, "the draft is left alone");

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn relative_database_commands_follow_each_workspace_even_after_restore() {
    for command in ["sql.connect", "sql.open_console", "sql.create"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace-only.db");
        if command != "sql.create" {
            robotou_sql::Database::create(&path).unwrap();
        }
        let mut app = App::new_with_root(dir.path());
        app.ensure_box(Launcher::Db);
        let mut restored = App::from_session(app.capture(), "restored", Keymap::defaults());
        restored
            .execute(command, vec!["workspace-only.db".into()])
            .unwrap();
        tick_until(&mut restored, "database path did not resolve", |app| {
            path.is_file()
                && app
                    .panes
                    .values()
                    .any(|p| p.kind() == PaneKind::Sql && p.save_state()["path"] == json!(path))
        });
        assert!(path.is_file());
    }
}

#[test]
fn a_sqlite_file_opened_from_the_files_tree_opens_a_console() {
    let dir = crate::test_temp::dir("sql-open");
    let path = dir.join("shop.db");
    robotou_sql::Database::create(&path).unwrap();
    let db = robotou_sql::Database::open(&path, robotou_sql::OpenMode::ReadWrite).unwrap();
    db.execute(
        "CREATE TABLE inventory(id INTEGER)",
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    drop(db);
    // A `.db` that is not SQLite stays a file for the editor.
    let notes = dir.join("notes.db");
    std::fs::write(&notes, "just text\n").unwrap();

    let mut app = App::new_default();
    app.open_file(path.clone());
    tick_until(&mut app, "never connected", |app| {
        sql_status(app).starts_with("Connected")
    });
    tick_until(&mut app, "table missing from DB panel", |app| {
        crate::tests::screen(app).contains("inventory")
    });
    let id = app.focused_id();
    app.handle_paste("SELECT 42");
    app.open_file(path);
    assert_eq!(app.focused_id(), id);
    assert_eq!(app.panes[&id].save_state()["draft"], "SELECT 42");
    assert!(app.panes[&app.docks.db].sql_snapshot().is_none());
    app.open_file(notes.clone());
    assert!(app
        .panes
        .values()
        .any(|p| p.open_file_text(&notes).is_some()));
}

#[test]
fn the_db_panel_opens_a_table_as_a_console_tab_in_the_code_tab() {
    use crate::app::Focus;
    let dir = crate::test_temp::dir("db-panel");
    let path = dir.join("shop.db");
    robotou_sql::Database::create(&path).unwrap();
    let db = robotou_sql::Database::open(&path, robotou_sql::OpenMode::ReadWrite).unwrap();
    for sql in [
        "CREATE TABLE people(name TEXT)",
        "INSERT INTO people VALUES ('bob'), ('ann')",
    ] {
        db.execute(
            sql,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
    }
    drop(db);

    let mut app = App::new_default();
    app.execute("panel.toggle_db", Vec::new()).unwrap();
    assert_eq!(app.modal, Some(crate::app::Launcher::Db));
    assert_eq!(app.focused_id(), app.docks.db, "the databases list first");
    // In the panel, sql connect adds the database to its tree.
    app.execute("sql.connect", vec![path.to_string_lossy().into_owned()])
        .unwrap();
    tick_until(&mut app, "the table is never listed", |app| {
        crate::tests::screen(app).contains("people")
    });
    // The hint row shows the panel's keys, not a console's.
    let hints: Vec<String> = crate::hintbar::english(&app)
        .0
        .into_iter()
        .map(|h| h.label)
        .collect();
    assert!(
        hints.contains(&"open in a console".to_string()),
        "{hints:?}"
    );
    assert!(!hints.contains(&"run".to_string()), "{hints:?}");
    // Down to the table, Enter: its rows open as a console tab of the box, in place of the
    // blank console nobody typed into.
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, Focus::Modal);
    let console = app.focused_id();
    assert_eq!(app.panes[&console].title(), "shop.db: people");
    assert_eq!(db_stack(&app, console), 1);
    assert_eq!(
        app.ws.active_tab().layout.pane_ids().len(),
        1,
        "not in the code tab"
    );
    tick_until(&mut app, "the rows never arrive", |app| {
        let screen = crate::tests::screen(app);
        screen.contains("bob") && screen.contains("ann")
    });
    // The console takes the sql commands while it has focus.
    app.execute("sql.tables", Vec::new()).unwrap();
    assert_eq!(app.focused_id(), console);
    // The same table again goes to its tab.
    app.focus_pane(app.docks.db);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focused_id(), console);
    assert_eq!(db_stack(&app, console), 1);
    // Delete removes only a saved connection; n opens the form in a new console.
    app.focus_pane(app.docks.db);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
    let shown = crate::tests::screen(&mut app);
    assert!(shown.contains("only a saved connection"), "{shown}");
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    assert_eq!(db_stack(&app, console), 2);
    assert_eq!(app.panes[&app.focused_id()].title(), "new connection");
    // Restored with the session, it is still a console: the tree stays in the panel.
    let mut back = App::from_session(app.capture(), "test", Keymap::defaults());
    let restored = back.panes.get_mut(&console).unwrap();
    assert_eq!(restored.title(), "shop.db: people");
    let area = ratatui::layout::Rect::new(0, 0, 80, 20);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    restored.render(area, &mut buf, true, &mut Vec::new());
    let shown: String = buf.content().iter().map(|c| c.symbol()).collect();
    assert!(!shown.contains("new connection"), "{shown}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// How many console tabs the DB box's stack of `console` has.
fn db_stack(app: &App, console: robotou_core::PaneId) -> usize {
    app.boxes[&crate::app::Launcher::Db]
        .layout
        .stack_of(console)
        .len()
}

/// The DB box: the focus keys move between the db panel and the consoles, `stack next` goes
/// through the consoles, and a session keeps them with their drafts.
#[test]
fn the_db_box_moves_between_its_panes_and_is_kept_in_the_session() {
    let mut app = App::new_default();
    app.execute("sql.open_console", vec!["a.db".into()])
        .unwrap();
    let first = app.focused_id();
    app.handle_paste("SELECT 'a';");
    app.execute("sql.open_console", vec!["b.db".into()])
        .unwrap();
    let second = app.focused_id();
    assert_ne!(first, second);
    crate::tests::screen(&mut app);
    app.execute("focus.left", vec![]).unwrap();
    assert_eq!(app.focused_id(), app.docks.db);
    assert_eq!(app.focus, Focus::Modal);
    app.execute("focus.right", vec![]).unwrap();
    assert_eq!(app.focused_id(), second);
    app.execute("stack.next", vec![]).unwrap();
    assert_eq!(app.focused_id(), first);

    let back = App::from_session(app.capture(), "db-box", Keymap::defaults());
    assert_eq!(back.modal, None, "the box opens when asked");
    let consoles: Vec<_> = back.boxes[&Launcher::Db]
        .pane_ids()
        .into_iter()
        .filter(|id| back.panes[id].kind() == PaneKind::Sql)
        .collect();
    assert_eq!(consoles.len(), 2);
    assert!(consoles
        .iter()
        .any(|id| back.panes[id].save_state()["draft"] == "SELECT 'a';"));
    assert!(back
        .ws
        .tabs
        .iter()
        .flat_map(|t| t.layout.pane_ids())
        .all(|id| back.panes[&id].kind() != PaneKind::Sql));
}
