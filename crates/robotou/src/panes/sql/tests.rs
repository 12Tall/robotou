use super::*;
use robotou_sql::Database;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "robotou-sql-pane-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("db.sqlite")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
/// Until nothing runs and every open database has its schema (which follows the opening).
fn wait(p: &mut SqlPane) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.busy() || p.conns.iter().any(|c| c.connected && !c.schema_read) {
        p.tick();
        assert!(Instant::now() < deadline, "SQL pane timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn close(p: &mut SqlPane) {
    if let Some(w) = p.conns[p.active].worker.take() {
        w.close().join().unwrap();
    }
}
fn screen(p: &mut SqlPane) -> String {
    screen_sized(p, 80, 20)
}
fn screen_sized(p: &mut SqlPane, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut Vec::new());
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn insert(p: &mut SqlPane, text: &str) {
    p.run_command("editor.insert_text", &[text.into()], &mut Ctx::new());
}

#[test]
fn an_open_sql_form_dispatches_bindings_before_draft_keys() {
    let mut pane = SqlPane::console_with_wizard();
    let mut ctx = Ctx::new();
    assert_eq!(
        pane.popup_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut ctx
        ),
        Handled::No
    );
    assert_eq!(pane.wizard.as_ref().unwrap().name, "");
    assert_eq!(
        pane.popup_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut ctx
        ),
        Handled::Yes
    );
    assert_eq!(pane.wizard.as_ref().unwrap().name, "x");
    pane.popup_key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &mut ctx,
    );
    assert_eq!(pane.wizard.as_ref().unwrap().name, "");

    let mut app = crate::app::App::new_default();
    app.execute("sql.open_console", vec!["--new".into()])
        .unwrap();
    app.keymap
        .merge_toml("[[bind]]\nkey='ctrl+y'\ncommand='palette.open'")
        .unwrap();
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
    assert!(matches!(app.mode, crate::modes::Mode::Palette(_)));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert!(matches!(app.mode, crate::modes::Mode::Palette(_)));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    for c in "unique-sql-name".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(crate::tests::screen(&mut app).contains("unique-sql-name"));
}

#[test]
fn empty_screen() {
    insta::assert_snapshot!(screen(&mut SqlPane::from_state(&Value::Null)));
}

#[test]
fn loading_and_error_screens() {
    let mut p = SqlPane::from_state(&json!({"draft":"SELECT 1;"}));
    p.conns[p.active].opening = true;
    p.message = "Opening database...".into();
    insta::assert_snapshot!("sql_loading", screen(&mut p));
    p.conns[p.active].opening = false;
    p.message = "Error opening database: file is not a database".into();
    insta::assert_snapshot!("sql_error", screen(&mut p));
}

#[test]
fn connected_and_result_screens() {
    let mut p = SqlPane::from_state(&json!({"draft":"SELECT NULL, '', '你好';"}));
    p.conns[p.active].connected = true;
    p.message = "Connected. Ctrl+Enter runs SQL; sql tables browses schema.".into();
    insta::assert_snapshot!("sql_connected", screen(&mut p));
    p.result = Some(QueryResult {
        columns: vec!["null_value".into(), "empty_text".into(), "greeting".into()],
        rows: vec![vec![
            Cell::Null,
            Cell::Text {
                text: "".into(),
                truncated: false,
            },
            Cell::Text {
                text: "你好".into(),
                truncated: false,
            },
        ]],
        truncated: false,
        affected_rows: 0,
        elapsed: Duration::ZERO,
    });
    p.results_focus = true;
    p.message = "1 rows shown; 0 changes; 0.0 ms".into();
    insta::assert_snapshot!("sql_results", screen(&mut p));
    p.confirm_write = true;
    p.decision.reset();
    let shown = screen(&mut p);
    assert!(shown.contains("Enable writable mode"), "{shown}");
    assert!(shown.contains("Cancel"), "{shown}");
    assert!(shown.lines().next().unwrap().contains("SQL"), "{shown}");
}

#[test]
fn save_decision_scrolls_long_changes_without_moving_default_cancel() {
    let mut p = SqlPane::from_state(&Value::Null);
    p.confirm_save = Some(
        (0..12)
            .map(|n| format!("UPDATE very_long_table_name SET value = {n} WHERE id = {n}"))
            .collect(),
    );
    p.decision.reset();

    let first = screen_sized(&mut p, 38, 10);
    assert!(first.contains("Cancel"), "{first}");
    assert!(!first.contains("id = 11"), "{first}");
    screen_sized(&mut p, 38, 7);
    assert!(p.decision.viewport > 0 && p.decision.viewport < 5);
    key(&mut p, KeyCode::PageDown, KeyModifiers::NONE);
    assert_eq!(p.decision.scroll, p.decision.viewport);
    key(&mut p, KeyCode::End, KeyModifiers::NONE);
    let last = screen_sized(&mut p, 38, 10);
    assert!(last.contains("id = 11"), "{last}");
    assert!(last.contains("Cancel"), "{last}");

    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        p.confirm_save.is_none(),
        "scrolling does not change the choice"
    );
    assert!(p.save.is_none());
}

#[test]
fn creation_is_explicit_and_writes_need_confirmation() {
    let f = Fixture::new();
    let mut p = SqlPane::from_state(&Value::Null);
    p.command("sql.connect", &[f.path().display().to_string()])
        .unwrap();
    wait(&mut p);
    assert!(!p.conns[p.active].connected);
    assert!(!f.path().exists());
    p.command("sql.create", &[f.path().display().to_string()])
        .unwrap();
    wait(&mut p);
    assert!(p.conns[p.active].connected);
    assert_eq!(p.conns[p.active].mode, OpenMode::ReadOnly);
    insert(&mut p, "CREATE TABLE t(x)");
    p.execute_draft().unwrap();
    wait(&mut p);
    assert!(p.message.contains("failed"));
    p.command("sql.writable", &[]).unwrap();
    assert_eq!(p.conns[p.active].mode, OpenMode::ReadOnly);
    assert!(p.confirm_write);
    assert!(p.execute_draft().is_err());
    p.handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    assert!(!p.confirm_write);
    assert_eq!(p.conns[p.active].mode, OpenMode::ReadOnly);
    p.command("sql.writable", &[]).unwrap();
    p.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    assert!(!p.confirm_write, "default Enter cancels");
    assert_eq!(p.conns[p.active].mode, OpenMode::ReadOnly);
    p.command("sql.writable", &[]).unwrap();
    screen_sized(&mut p, 32, 5);
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(p.conns[p.active].mode, OpenMode::ReadOnly);
    p.command("sql.writable", &[]).unwrap();
    screen(&mut p);
    p.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    p.handle_key(
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
        &mut Ctx::new(),
    );
    assert!(p.confirm_write, "a repeated Enter cannot authorize writes");
    p.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    wait(&mut p);
    assert_eq!(p.conns[p.active].mode, OpenMode::ReadWrite);
    p.execute_draft().unwrap();
    wait(&mut p);
    assert!(p.result.is_some());
    close(&mut p);
}

#[test]
fn selection_is_executed_and_schema_can_be_browsed_without_changing_draft() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":"SELECT 1; SELECT 2;"}));
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    // A selection runs as it is: two statements are refused.
    for _ in 0..19 {
        p.editor.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &mut Ctx::new(),
        );
    }
    p.execute_draft().unwrap();
    wait(&mut p);
    assert!(p.message.contains("failed"), "{}", p.message);
    for _ in 0..10 {
        p.editor.handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            &mut Ctx::new(),
        );
    }
    p.execute_draft().unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(1)]);
    p.tables().unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().columns, ["name", "type"]);
    assert_eq!(p.draft(), "SELECT 1; SELECT 2;");
    close(&mut p);
}

#[test]
fn session_restore_is_disconnected_readonly_and_never_runs_saved_sql() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut original =
        SqlPane::from_state(&json!({"path":f.path(),"draft":"CREATE TABLE surprise(x)"}));
    original
        .connect(f.path(), OpenMode::ReadWrite, false)
        .unwrap();
    wait(&mut original);
    let saved = original.save_state();
    assert_eq!(saved["connections"], json!([f.path()]));
    assert_eq!(saved["active"], 0);
    close(&mut original);
    let mut restored = SqlPane::from_state(&saved);
    assert!(restored.conns[restored.active].worker.is_none());
    assert_eq!(restored.conns[restored.active].mode, OpenMode::ReadOnly);
    assert!(!restored.tick());
    restored.command("sql.connect", &[]).unwrap();
    wait(&mut restored);
    restored.tables().unwrap();
    wait(&mut restored);
    assert!(restored.result.as_ref().unwrap().rows.is_empty());
    assert_eq!(restored.draft(), "CREATE TABLE surprise(x)");
    close(&mut restored);
}

#[test]
fn results_navigation_mouse_and_small_sizes() {
    let mut p = SqlPane::from_state(&Value::Null);
    p.result = Some(QueryResult {
        columns: (0..6).map(|n| format!("col{n}")).collect(),
        rows: (0..30)
            .map(|n| (0..6).map(|_| Cell::Integer(n)).collect())
            .collect(),
        truncated: false,
        affected_rows: 0,
        elapsed: Duration::ZERO,
    });
    p.results_focus = true;
    screen(&mut p);
    p.handle_key(
        KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    p.handle_key(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    screen(&mut p);
    assert_eq!(p.selected, 29);
    assert_eq!((p.col, p.left), (1, 0), "Right moves the cell cursor");
    for _ in 0..10 {
        p.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
    }
    screen(&mut p);
    assert_eq!(p.col, 5, "the last column");
    assert!(p.left > 0, "the columns shown follow it");
    assert!(p.top > 0);
    p.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: p.result_area.x,
            row: p.result_area.y + 2,
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );
    assert_eq!(p.selected, 26);
    for width in 0..5 {
        for height in 0..5 {
            let area = Rect::new(0, 0, width, height);
            p.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        }
    }
}

#[test]
fn results_keep_their_scrollbar_while_the_draft_has_focus() {
    let mut p = SqlPane::from_state(&Value::Null);
    p.result = Some(QueryResult {
        columns: vec!["value".into()],
        rows: (0..100).map(|n| vec![Cell::Integer(n)]).collect(),
        truncated: false,
        affected_rows: 0,
        elapsed: Duration::ZERO,
    });
    p.results_focus = false;
    p.tree.focus = false;
    let area = Rect::new(0, 0, 80, 20);
    let mut bars = Vec::new();
    p.render(area, &mut Buffer::empty(area), true, &mut bars);
    let results = bars
        .iter()
        .find(|region| region.part == robotou_core::ScrollbarPart::SqlResult)
        .expect("results bar");
    assert_eq!(results.bar.position.total, 100);
    assert!(results.bar.position.total > results.bar.position.shown);
}

#[test]
fn a_result_replaced_by_tick_ends_a_same_sized_scrollbar_drag() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    let query = |last| {
        format!(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<{last}) SELECT x FROM n"
        )
    };
    p.execute_sql(query(100), ResultKind::Query).unwrap();
    wait(&mut p);
    let area = Rect::new(0, 0, 80, 20);
    let mut bars = Vec::new();
    p.render(area, &mut Buffer::empty(area), true, &mut bars);
    let first = *bars
        .iter()
        .find(|region| region.part == robotou_core::ScrollbarPart::SqlResult)
        .expect("first results bar");
    let drag = robotou_core::scrollbar::ScrollDrag::start(first, first.bar.thumb.y).unwrap();

    p.execute_sql(query(100), ResultKind::Query).unwrap();
    wait(&mut p);
    let mut bars = Vec::new();
    p.render(area, &mut Buffer::empty(area), true, &mut bars);
    let second = *bars
        .iter()
        .find(|region| region.part == robotou_core::ScrollbarPart::SqlResult)
        .expect("replacement results bar");
    assert_ne!(second.content, first.content);
    assert_eq!(drag.first_at(second, second.bar.thumb.y), None);
    close(&mut p);
}

#[test]
fn table_selection_inspects_columns_and_refresh_sees_schema_changes() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let db = Database::open(&f.path(), OpenMode::ReadWrite).unwrap();
    let token = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    db.execute("CREATE TABLE \"a'b\"(id INTEGER, name TEXT)", token())
        .unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.tables().unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 1);
    p.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Structure("a'b".into()));
    assert_eq!(p.selected_text(1).as_deref(), Some("id"));
    p.columns("a'b").unwrap();
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Columns);
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 2);
    db.execute("CREATE TABLE second(x)", token()).unwrap();
    p.tables().unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 2);
    close(&mut p);
}

#[test]
fn escape_cancels_query_then_editor_and_connection_are_reusable() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.execute_sql("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT sum(x) FROM n".into(), ResultKind::Query).unwrap();
    assert!(p.wants_esc());
    p.handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut Ctx::new(),
    );
    wait(&mut p);
    assert!(p.message.contains("failed"));
    insert(&mut p, "SELECT 1");
    p.execute_draft().unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(1)]);
    close(&mut p);
}

#[test]
fn results_are_copied_and_exported_to_new_files() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":"SELECT 1 AS id, 'it''s' AS name"}));
    p.copies = Some(Vec::new());
    let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let mut ctx = Ctx::new();
    assert!(p.run_command("sql.copy", &s(&["csv"]), &mut ctx));
    assert!(p.message.contains("no result to copy"), "{}", p.message);

    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.execute_draft().unwrap();
    wait(&mut p);

    p.run_command("sql.copy", &s(&["csv"]), &mut ctx);
    assert_eq!(p.message, "Copied 1 rows as CSV");
    p.run_command("sql.copy", &s(&["sql", "my", "table"]), &mut ctx);
    assert_eq!(
        p.copies.as_ref().unwrap(),
        &[
            "id,name\r\n1,it's\r\n".to_string(),
            "INSERT INTO \"my table\" (\"id\", \"name\") VALUES (1, 'it''s');\n".to_string(),
        ]
    );
    p.run_command("sql.copy", &s(&["xml"]), &mut ctx);
    assert!(p.message.contains("usage: sql copy"), "{}", p.message);
    p.run_command("sql.copy", &s(&["csv", "t"]), &mut ctx);
    assert!(p.message.contains("only for sql"), "{}", p.message);

    // A file named after the table; never over an existing file.
    let out = f.0.join("people.sql");
    p.run_command(
        "sql.export",
        &s(&["sql", &out.display().to_string()]),
        &mut ctx,
    );
    assert!(
        p.message.starts_with("Wrote 1 rows as SQL INSERTs"),
        "{}",
        p.message
    );
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "INSERT INTO \"people\" (\"id\", \"name\") VALUES (1, 'it''s');\n"
    );
    p.run_command(
        "sql.export",
        &s(&["json", &out.display().to_string()]),
        &mut ctx,
    );
    assert!(p.message.contains("not overwritten"), "{}", p.message);
    assert!(std::fs::read_to_string(&out).unwrap().starts_with("INSERT"));
    p.run_command("sql.export", &s(&["json"]), &mut ctx);
    assert!(p.message.contains("usage: sql export"), "{}", p.message);
    close(&mut p);
}

#[test]
fn the_menu_prompts_for_copy_and_export() {
    let mut p = SqlPane::from_state(&Value::Null);
    let menu: Vec<String> = p
        .menu()
        .into_iter()
        .map(|m| m.command.as_str().to_string())
        .collect();
    assert!(menu.contains(&"sql.prompt_copy".to_string()));
    let mut ctx = Ctx::new();
    assert!(p.run_command("sql.prompt_export", &[], &mut ctx));
}

fn key(p: &mut SqlPane, code: KeyCode, modifiers: KeyModifiers) {
    p.handle_key(KeyEvent::new(code, modifiers), &mut Ctx::new());
}

#[test]
fn ctrl_enter_runs_the_statement_under_the_cursor() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":"-- two\nSELECT 1;\n\nSELECT 'a;b';\n"}));
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    // Above the first statement: the first.
    key(&mut p, KeyCode::Enter, KeyModifiers::CONTROL);
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(1)]);
    // On the blank last line, after the second statement: the second.
    p.results_focus = false;
    key(&mut p, KeyCode::End, KeyModifiers::CONTROL);
    key(&mut p, KeyCode::Enter, KeyModifiers::CONTROL);
    wait(&mut p);
    assert_eq!(
        p.result.as_ref().unwrap().rows[0],
        vec![Cell::Text {
            text: "a;b".into(),
            truncated: false
        }]
    );
    let mut empty = SqlPane::from_state(&json!({"draft":"-- nothing\n"}));
    assert!(empty.execute_draft().is_err());
    close(&mut p);
}

#[test]
fn run_all_runs_each_statement_in_turn_and_stops_at_the_first_error() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":
        "CREATE TABLE t(x);\nINSERT INTO t VALUES (1), (2);\nSELECT count(*) FROM t;"}));
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    key(
        &mut p,
        KeyCode::Enter,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(
        p.message.starts_with("Running statement 1 of 3"),
        "{}",
        p.message
    );
    assert!(p.busy());
    wait(&mut p);
    assert!(
        p.message.starts_with("Statement 3 of 3: 1 rows shown"),
        "{}",
        p.message
    );
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(2)]);
    assert_eq!(p.batch_total, 0);

    // The failing statement stops the run; the ones before it stay done.
    p.editor = EditorPane::draft(
        "SQL draft",
        "INSERT INTO t VALUES (3); SELECT nope; INSERT INTO t VALUES (4);",
    );
    p.command("sql.run_all", &[]).unwrap();
    wait(&mut p);
    assert!(
        p.message.starts_with("Statement 2 of 3: Query failed"),
        "{}",
        p.message
    );
    assert!(p
        .message
        .ends_with("the statements before it ran and are not undone"));
    p.execute_sql("SELECT group_concat(x) FROM t".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    assert_eq!(
        p.result.as_ref().unwrap().rows[0],
        vec![Cell::Text {
            text: "1,2,3".into(),
            truncated: false
        }]
    );
    assert!(p.command("sql.run_all", &[]).is_ok());
    wait(&mut p);
    close(&mut p);
}

#[test]
fn cancel_drops_the_rest_of_a_run_all_and_the_agent_waits_for_it() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":
        "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT sum(x) FROM n; SELECT 2;"}));
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.command("sql.run_all", &[]).unwrap();
    let mut ctx = Ctx::new();
    p.agent_query(r#"{"chat_id":1,"call_id":"c","sql":"SELECT 1"}"#, &mut ctx);
    assert!(p.agent.is_none(), "refused while the run is going");
    key(&mut p, KeyCode::Esc, KeyModifiers::NONE);
    wait(&mut p);
    assert!(
        p.message.starts_with("Statement 1 of 2: Query failed"),
        "{}",
        p.message
    );
    assert!(p.result.is_none(), "the second statement did not run");
    close(&mut p);
}

#[test]
fn history_keeps_what_the_user_ran_and_puts_it_back_into_the_draft() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":"SELECT 1;\nSELECT 'x'\n  AS y;"}));
    assert!(p.show_history("").is_err(), "no database yet");
    p.history_file = Some(f.0.join("data").join(robotou_sql::history::FILE_NAME));
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.command("sql.run_all", &[]).unwrap();
    wait(&mut p);
    p.tables().unwrap(); // the pane's own queries are not kept
    wait(&mut p);
    let mut ctx = Ctx::new();
    // The agent's queries are not kept either.
    p.agent_query(r#"{"chat_id":1,"call_id":"c","sql":"SELECT 42"}"#, &mut ctx);
    wait(&mut p);

    p.command("sql.history", &[]).unwrap();
    assert!(p.result_kind == ResultKind::History);
    let rows = &p.result.as_ref().unwrap().rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0][1],
        Cell::Text {
            text: "SELECT 'x' AS y;".into(),
            truncated: false
        },
        "newest first, on one line"
    );
    p.command("sql.history", &["select".into(), "1".into()])
        .unwrap();
    assert_eq!(p.history_rows, ["SELECT 1;"]);

    // Enter adds it at the end of the draft, where Ctrl+Enter runs it.
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(p.draft(), "SELECT 1;\nSELECT 'x'\n  AS y;\nSELECT 1;");
    assert!(!p.results_focus);
    key(&mut p, KeyCode::Enter, KeyModifiers::CONTROL);
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(1)]);

    // Kept per database, across panes.
    let mut other = SqlPane::from_state(&Value::Null);
    other.history_file = p.history_file.clone();
    other.conns[other.active].path = Some(f.0.join("other.sqlite"));
    other.command("sql.history", &[]).unwrap();
    assert!(other.history_rows.is_empty());
    other.conns[other.active].path = Some(f.path());
    other.command("sql.history", &[]).unwrap();
    assert_eq!(other.history_rows.len(), 2);

    // A damaged file is reported and left alone, not replaced by an empty history.
    let file = p.history_file.clone().unwrap();
    std::fs::write(&file, "{damaged").unwrap();
    insert(&mut p, "\nSELECT 3");
    p.execute_draft().unwrap();
    wait(&mut p);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{damaged");
    assert!(p
        .show_history("")
        .unwrap_err()
        .to_string()
        .contains("cannot read SQL history"));
    close(&mut p);
}

#[test]
fn the_log_records_every_statement_with_who_ran_it() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":"SELECT 1;\nSELECT nope;"}));
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.command("sql.run_all", &[]).unwrap();
    wait(&mut p);
    p.tables().unwrap();
    wait(&mut p);
    let mut ctx = Ctx::new();
    p.agent_query(r#"{"chat_id":1,"call_id":"c","sql":"SELECT 42"}"#, &mut ctx);
    wait(&mut p);
    let seen: Vec<(log::Source, bool)> = p.log.iter().map(|e| (e.source, e.error)).collect();
    assert_eq!(
        seen,
        [
            (log::Source::User, false),
            (log::Source::User, true),
            (log::Source::Schema, false),
            (log::Source::Agent, false),
        ]
    );
    assert_eq!(p.log[0].detail, "1 rows");
    assert!(p.log[1].detail.starts_with("error: no such column: nope"));
    assert_eq!(p.log[2].detail, "0 rows");
    assert_eq!(p.log[1].sql, "SELECT nope;");
    close(&mut p);

    // The strip shows the last entry; Alt+L shows the last few.
    let mut p = SqlPane::from_state(&Value::Null);
    for (i, (detail, error)) in [("1 rows", false), ("error: no such table: t", true)]
        .into_iter()
        .enumerate()
    {
        p.log.push_back(log::Entry {
            time: format!("09:41:0{i}Z"),
            ms: 3,
            source: log::Source::User,
            detail: detail.into(),
            sql: format!("SELECT {i} FROM t"),
            error,
        });
    }
    assert!(screen(&mut p)
        .ends_with("log ▸ 09:41:01Z      3 ms  you     error: no such table: t SELECT 1 FROM t"));
    key(&mut p, KeyCode::Char('l'), KeyModifiers::ALT);
    insta::assert_snapshot!("sql_log_open", screen(&mut p));
    p.command("sql.log", &[]).unwrap();
    assert!(!p.log_open);
}

#[test]
fn structure_view_follows_foreign_keys_and_reports_missing_tables() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let db = Database::open(&f.path(), OpenMode::ReadWrite).unwrap();
    let token = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    db.execute("CREATE TABLE owners(id INTEGER PRIMARY KEY)", token())
        .unwrap();
    db.execute(
        "CREATE TABLE pets(owner INT REFERENCES owners(id) CHECK (owner > 0))",
        token(),
    )
    .unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.command("sql.structure", &["pets".into()]).unwrap();
    wait(&mut p);
    let sections: Vec<String> = (0..p.result.as_ref().unwrap().rows.len())
        .map(|i| {
            p.selected = i;
            p.selected_text(0).unwrap()
        })
        .collect();
    assert_eq!(sections, ["column", "references", "check", "create"]);
    // Enter on the foreign key opens the table it references, and back.
    p.selected = 1;
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Structure("owners".into()));
    p.selected = 1;
    assert_eq!(p.selected_text(0).as_deref(), Some("referenced by"));
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Structure("pets".into()));
    // Enter elsewhere does nothing.
    p.selected = 0;
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(!p.busy());

    p.command("sql.structure", &["nope".into()]).unwrap();
    wait(&mut p);
    assert!(
        p.message.contains("no table or view named nope"),
        "{}",
        p.message
    );
    assert!(p.command("sql.structure", &[]).is_err());
    assert_eq!(p.log.back().unwrap().source, log::Source::Schema);
    close(&mut p);
}

fn mouse_at(p: &mut SqlPane, kind: MouseEventKind, column: u16, row: u16, double: bool) {
    let mut ctx = Ctx::new();
    ctx.set_double_click(double);
    p.handle_mouse(
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
        &mut ctx,
    );
}

#[test]
fn desktop_columns_fit_unicode_and_keep_dragged_widths_on_resize() {
    let mut p = SqlPane::from_state(&Value::Null);
    let result = QueryResult {
        columns: vec!["id".into(), "项目".into(), "owner".into()],
        rows: vec![vec![Cell::Integer(1), text("桌面工作区"), Cell::Null]],
        truncated: false,
        affected_rows: 0,
        elapsed: Duration::ZERO,
    };
    let widths = draw::preferred_widths(&result);
    assert_eq!(widths, [5, 13, 8]);
    p.replace_result(Some(result));
    p.auto_widths = widths;
    p.result_area.width = 26;
    p.fit_desktop_columns();
    assert_eq!(p.column_at(17), Some((1, true)));
    assert_eq!(p.column_at(18), Some((2, false)));
    p.set_column_width(0, 6);
    p.col = 2;
    p.fit_desktop_columns();
    p.follow_column();
    assert_eq!(p.left, 1);
    assert_eq!(p.column_width(1), 13);
    p.result_area.width = 35;
    p.fit_desktop_columns();
    assert_eq!(p.left, 0);
    assert_eq!(p.column_width(0), 6);
    assert_eq!(p.column_width(1), 17);
    assert_eq!(p.column_at(34), Some((2, true)));
    p.replace_result(None);
    assert!(p.auto_widths.is_empty());
    assert_eq!(p.auto_padding, 0);
}

#[test]
fn desktop_auto_widths_bound_samples_and_cell_size() {
    let mut result = QueryResult {
        columns: vec!["v".into()],
        rows: vec![vec![Cell::Null]; 24],
        truncated: false,
        affected_rows: 0,
        elapsed: Duration::ZERO,
    };
    result.rows.push(vec![text(&"大".repeat(100))]);
    assert_eq!(draw::preferred_widths(&result), [5]);
    result.rows.remove(0);
    assert_eq!(draw::preferred_widths(&result), [32]);
    result.columns.clear();
    assert!(draw::preferred_widths(&result).is_empty());
}

#[test]
fn result_columns_resize_and_cells_answer_the_mouse() {
    let left = MouseEventKind::Down(MouseButton::Left);
    let long = "x".repeat(100);
    let mut p = SqlPane::from_state(&Value::Null);
    p.copies = Some(Vec::new());
    p.result = Some(QueryResult {
        columns: vec!["id".into(), "note".into()],
        rows: vec![
            vec![Cell::Integer(1), text(&long)],
            vec![Cell::Integer(2), text("short")],
        ],
        truncated: false,
        affected_rows: 0,
        elapsed: Duration::ZERO,
    });
    screen(&mut p);
    let (x0, header) = (p.result_area.x, p.result_area.y + 1);
    let first_row = header + 1;
    assert_eq!(p.column_at(x0 + 23), Some((0, true)), "the gap is the edge");
    assert_eq!(p.column_at(x0 + 24), Some((1, false)));

    // Dragging the first header's edge narrows the column; the next one moves along.
    mouse_at(&mut p, left, x0 + 23, header, false);
    mouse_at(
        &mut p,
        MouseEventKind::Drag(MouseButton::Left),
        x0 + 13,
        header,
        false,
    );
    mouse_at(
        &mut p,
        MouseEventKind::Up(MouseButton::Left),
        x0 + 13,
        header,
        false,
    );
    assert!(p.resizing.is_none());
    assert_eq!(p.column_width(0), 14);
    let shown = screen(&mut p);
    let header_line = shown.lines().nth(usize::from(header)).unwrap();
    let note_at = header_line[..header_line.find("note").unwrap()]
        .chars()
        .count();
    assert_eq!(note_at, usize::from(x0 + 14), "{shown}");
    // Not below the narrowest.
    mouse_at(&mut p, left, x0 + 13, header, false);
    mouse_at(
        &mut p,
        MouseEventKind::Drag(MouseButton::Left),
        0,
        header,
        false,
    );
    mouse_at(
        &mut p,
        MouseEventKind::Up(MouseButton::Left),
        0,
        header,
        false,
    );
    assert_eq!(p.column_width(0), MIN_COLUMN_WIDTH);
    // A double click on the edge fits the header and the values ("id" and its sort mark).
    let edge = x0 + MIN_COLUMN_WIDTH - 1;
    mouse_at(&mut p, left, edge, header, true);
    assert_eq!(p.column_width(0), 5);
    assert!(p.resizing.is_none(), "a double click does not start a drag");
    // The widths stay with these columns only.
    p.result.as_mut().unwrap().columns = vec!["a".into(), "b".into()];
    assert_eq!(p.column_width(0), COLUMN_WIDTH);
    p.result.as_mut().unwrap().columns = vec!["id".into(), "note".into()];
    assert_eq!(p.column_width(0), 5);

    // Tooltips: a header names its column, a cut value shows whole, one that fits says nothing.
    let note = x0 + 5;
    assert_eq!(p.tooltip(note, header).unwrap()[0], "note");
    let tip = p.tooltip(note, first_row).unwrap();
    assert_eq!(tip.concat(), format!("\"{long}\""));
    assert!(p.tooltip(note, first_row + 1).is_none());
    assert!(p.tooltip(note, first_row + 2).is_none(), "below the rows");

    // A right press selects the cell; the right-click menu starts with copying it.
    mouse_at(
        &mut p,
        MouseEventKind::Down(MouseButton::Right),
        x0,
        first_row + 1,
        false,
    );
    assert!(p.results_focus);
    assert_eq!((p.selected, p.col), (1, 0));
    assert_eq!(p.context_menu()[0].command, "sql.copy_cell".into());
    key(&mut p, KeyCode::Char('c'), KeyModifiers::CONTROL);
    mouse_at(&mut p, left, note, first_row, false);
    assert_eq!((p.selected, p.col), (0, 1));
    p.run_command("sql.copy_cell", &[], &mut Ctx::new());
    assert_eq!(p.copies.as_deref().unwrap(), ["2".to_string(), long]);
    // Under the last row nothing changes.
    mouse_at(&mut p, left, x0, first_row + 5, false);
    assert_eq!((p.selected, p.col), (0, 1));

    // A double click does what Enter does: here a history entry goes into the draft.
    p.result_kind = ResultKind::History;
    p.history_rows = vec!["SELECT 1".into(), "SELECT 2".into()];
    mouse_at(&mut p, left, x0, first_row + 1, false);
    assert!(p.draft().is_empty(), "one click only selects");
    mouse_at(&mut p, left, x0, first_row + 1, true);
    assert_eq!(p.draft(), "SELECT 2");
}

#[test]
fn data_view_pages_filters_and_sorts_read_only() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let db = Database::open(&f.path(), OpenMode::ReadWrite).unwrap();
    let token = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    db.execute("CREATE TABLE n(i INTEGER, odd INTEGER)", token())
        .unwrap();
    db.execute(
        "INSERT INTO n WITH RECURSIVE c(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM c WHERE i < 450) SELECT i, i % 2 FROM c",
        token(),
    )
    .unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":"-- mine"}));
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    let first = |p: &SqlPane| p.result.as_ref().unwrap().rows[0][0].clone();
    let count = |p: &SqlPane| p.result.as_ref().unwrap().rows.len();

    // Opened from the table list with v.
    p.tables().unwrap();
    wait(&mut p);
    key(&mut p, KeyCode::Char('v'), KeyModifiers::NONE);
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Data);
    assert_eq!((count(&p), first(&p)), (200, Cell::Integer(1)));
    assert!(p.message.starts_with("n: rows 1–200+ ·"), "{}", p.message);
    assert_eq!(p.log.back().unwrap().source, log::Source::View);

    key(&mut p, KeyCode::Char('n'), KeyModifiers::NONE);
    wait(&mut p);
    key(&mut p, KeyCode::Char('n'), KeyModifiers::NONE);
    wait(&mut p);
    assert_eq!((count(&p), first(&p)), (50, Cell::Integer(401)));
    assert!(p.message.starts_with("n: rows 401–450 ·"), "{}", p.message);
    key(&mut p, KeyCode::Char('n'), KeyModifiers::NONE);
    assert!(!p.busy(), "no page after the last");
    key(&mut p, KeyCode::Char('p'), KeyModifiers::NONE);
    wait(&mut p);
    assert_eq!(first(&p), Cell::Integer(201));

    // Sorting by the first visible column, then by a header click; both start at page one.
    key(&mut p, KeyCode::Char('s'), KeyModifiers::NONE);
    wait(&mut p);
    key(&mut p, KeyCode::Char('s'), KeyModifiers::NONE);
    wait(&mut p);
    assert_eq!(first(&p), Cell::Integer(450));
    // No primary key: the rowid comes first, so rows can be edited.
    assert_eq!(p.result.as_ref().unwrap().columns, ["rowid", "i", "odd"]);
    assert!(screen(&mut p).contains("rowid ▼"));
    let header = p.result_area.y + 1;
    p.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: p.result_area.x + 25,
            row: header,
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );
    wait(&mut p);
    assert_eq!(p.data.as_ref().unwrap().sort, Some(("i".into(), true)));

    p.command("sql.filter", &["i".into(), "<=".into(), "3".into()])
        .unwrap();
    wait(&mut p);
    p.command("sql.sort", &["i".into(), "desc".into()]).unwrap();
    wait(&mut p);
    assert_eq!((count(&p), first(&p)), (3, Cell::Integer(3)));
    assert!(
        p.message.contains("filter: i <= 3 · sort: i desc"),
        "{}",
        p.message
    );

    // A filter is the user's SQL but cannot write, even on a writable connection.
    p.command(
        "sql.filter",
        &["1); DELETE FROM n; SELECT * FROM n WHERE (1".into()],
    )
    .unwrap();
    wait(&mut p);
    assert!(p.message.contains("Query failed"), "{}", p.message);
    let left = db.execute("SELECT count(*) FROM n", token()).unwrap().rows[0][0].clone();
    assert_eq!(left, Cell::Integer(450));
    p.command("sql.filter", &["nope = 1".into()]).unwrap();
    wait(&mut p);
    assert!(p.message.contains("Query failed"), "{}", p.message);
    // A filter cannot ask for the values of parameters.
    p.command("sql.filter", &["i = :i".into()]).unwrap();
    wait(&mut p);
    assert!(p.params.is_none());
    assert!(
        p.message.contains("parameters are not supported here"),
        "{}",
        p.message
    );
    p.command("sql.filter", &[]).unwrap();
    wait(&mut p);
    assert_eq!(count(&p), 200);
    assert!(p
        .command("sql.sort", &["a".into(), "b".into(), "c".into()])
        .is_err());
    assert_eq!(p.draft(), "-- mine", "the draft is never touched");
    close(&mut p);

    let mut fresh = SqlPane::from_state(&Value::Null);
    assert!(fresh.command("sql.filter", &["x".into()]).is_err());
    assert!(fresh.command("sql.data", &[]).is_err());
}

#[test]
fn transactions_are_shown_counted_committed_and_rolled_back() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    let err = p.command("sql.begin", &[]).unwrap_err().to_string();
    assert!(err.contains("read-only"), "{err}");
    assert!(p.command("sql.commit", &[]).is_err(), "nothing to commit");
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.execute_sql("CREATE TABLE t(x)".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    assert!(!p.conns[p.active].tx_open);

    p.command("sql.begin", &[]).unwrap();
    wait(&mut p);
    assert!(p.conns[p.active].tx_open, "{}", p.message);
    assert!(p.command("sql.begin", &[]).is_err(), "already open");
    p.execute_sql("INSERT INTO t VALUES (1), (2)".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    p.execute_sql("UPDATE t SET x = x + 1".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    assert_eq!(p.conns[p.active].tx_changes, 4);
    assert!(screen(&mut p).contains("● TRANSACTION, 4 rows changed"));
    assert_eq!(p.unsaved_files().len(), 1, "quitting asks first");
    // Nothing drops the connection while it is open.
    for (id, args) in [
        ("sql.disconnect", vec![]),
        ("sql.readonly", vec![]),
        ("sql.writable", vec![]),
        ("sql.connect", vec![f.path().display().to_string()]),
    ] {
        let err = p.command(id, &args).unwrap_err().to_string();
        assert!(err.contains("sql commit or sql rollback"), "{id}: {err}");
    }
    assert!(p.conns[p.active].connected && p.conns[p.active].tx_open);

    let shown = p.result.as_ref().unwrap().affected_rows;
    p.command("sql.rollback", &[]).unwrap();
    wait(&mut p);
    assert!(!p.conns[p.active].tx_open);
    assert_eq!(p.message, "Rolled back (4 rows changed undone).");
    assert_eq!(
        p.result.as_ref().unwrap().affected_rows,
        shown,
        "the result stays"
    );
    assert!(p.unsaved_files().is_empty());

    // A statement typed in the draft opens one too; commit keeps the rows.
    p.execute_sql("BEGIN".into(), ResultKind::Query).unwrap();
    wait(&mut p);
    assert!(p.conns[p.active].tx_open);
    p.execute_sql("INSERT INTO t VALUES (7)".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    p.run_command("sql.commit", &[], &mut Ctx::new());
    wait(&mut p);
    assert_eq!(p.message, "Committed (1 row changed).");
    assert!(!p.conns[p.active].tx_open);
    assert!(p.log.iter().any(|e| format!("{e:?}").contains("COMMIT")));
    p.execute_sql("SELECT group_concat(x) FROM t".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    assert_eq!(
        p.result.as_ref().unwrap().rows[0],
        vec![Cell::Text {
            text: "7".into(),
            truncated: false
        }]
    );
    p.command("sql.disconnect", &[]).unwrap();
}

#[test]
fn a_failed_run_all_in_a_transaction_can_be_rolled_back() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":
        "INSERT INTO t VALUES (1); SELECT nope; INSERT INTO t VALUES (2);"}));
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.execute_sql("CREATE TABLE t(x)".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    p.command("sql.begin", &[]).unwrap();
    wait(&mut p);
    p.command("sql.run_all", &[]).unwrap();
    wait(&mut p);
    assert!(
        p.message.ends_with("sql rollback undoes them"),
        "{}",
        p.message
    );
    p.command("sql.rollback", &[]).unwrap();
    wait(&mut p);
    p.execute_sql("SELECT count(*) FROM t".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(0)]);

    // Cancelling a statement in a transaction: SQLite rolls the transaction back.
    p.command("sql.begin", &[]).unwrap();
    wait(&mut p);
    p.execute_sql(
        "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) \
         INSERT INTO t SELECT x FROM n"
            .into(),
        ResultKind::Query,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    p.command("sql.cancel", &[]).unwrap();
    wait(&mut p);
    assert!(!p.conns[p.active].tx_open);
    assert!(
        p.message
            .ends_with("SQLite rolled back the open transaction"),
        "{}",
        p.message
    );
    close(&mut p);
}

/// A database with `people(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER)` and three
/// rows, and a view.
fn people(f: &Fixture) -> Database {
    Database::create(&f.path()).unwrap();
    let db = Database::open(&f.path(), OpenMode::ReadWrite).unwrap();
    let token = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    for sql in [
        "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER)",
        "INSERT INTO people VALUES (1, 'ann', 30), (2, 'bob', 40), (3, 'cy', 50)",
        "CREATE VIEW adults AS SELECT * FROM people",
    ] {
        db.execute(sql, token()).unwrap();
    }
    db
}

fn rows(db: &Database) -> Vec<Vec<Cell>> {
    db.execute(
        "SELECT id, name, age FROM people ORDER BY id",
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap()
    .rows
}

fn text(t: &str) -> Cell {
    Cell::Text {
        text: t.into(),
        truncated: false,
    }
}

fn type_text(p: &mut SqlPane, text: &str) {
    for c in text.chars() {
        key(p, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

#[test]
fn data_view_cells_are_edited_rows_deleted_and_saved_in_a_savepoint() {
    let f = Fixture::new();
    let db = people(&f);
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);
    p.command("sql.data", &["people".into()]).unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 3);
    assert_eq!(p.result.as_ref().unwrap().columns, ["id", "name", "age"]);
    let err = p.start_cell_edit().unwrap_err().to_string();
    assert!(err.contains("writable"), "{err}");

    // Reconnecting writable shows the table again.
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Data);
    assert!(p.message.contains("Enter: edit"), "{}", p.message);

    // name of ann: "ann" -> "anna" (typed, with a Backspace).
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.cell_edit.is_some());
    assert!(p.wants_esc());
    type_text(&mut p, "ax");
    key(&mut p, KeyCode::Backspace, KeyModifiers::NONE);
    assert!(screen(&mut p).contains("anna▏"));
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.cell_edit.is_none());
    assert!(screen(&mut p).contains("\"anna\""));
    // Esc drops an edit; unchanged text is no change.
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    type_text(&mut p, "zzz");
    key(&mut p, KeyCode::Esc, KeyModifiers::NONE);
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(p.edits.as_ref().unwrap().count(), 1);

    // age of bob: NULL. cy: deleted.
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    p.command("sql.null", &[]).unwrap();
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Delete, KeyModifiers::NONE);
    assert!(p.message.contains("3 unsaved"), "{}", p.message);
    assert!(p.start_cell_edit().is_err(), "a deleted row is not edited");
    assert_eq!(p.unsaved_files(), ["3 unsaved SQL edits to people"]);

    // Nothing drops them unsaved.
    for (id, args) in [
        ("sql.data", vec!["adults".to_string()]),
        ("sql.disconnect", vec![]),
        ("sql.readonly", vec![]),
    ] {
        let err = p.command(id, &args).unwrap_err().to_string();
        assert!(err.contains("sql save or sql discard"), "{id}: {err}");
    }

    // Paging and sorting keep them.
    key(&mut p, KeyCode::Char('s'), KeyModifiers::NONE);
    wait(&mut p);
    assert_eq!(p.edits.as_ref().unwrap().count(), 3);

    // The preview, then the save.
    p.command("sql.save", &[]).unwrap();
    let shown = screen(&mut p);
    assert!(shown.contains("Save 3 changes?"), "{shown}");
    assert!(shown.contains("UPDATE \"people\" SET \"name\" = 'anna' WHERE \"id\" = 1"));
    assert!(shown.contains("DELETE FROM \"people\" WHERE \"id\" = 3"));
    key(&mut p, KeyCode::Esc, KeyModifiers::NONE);
    assert!(p.confirm_save.is_none());
    assert_eq!(rows(&db).len(), 3, "nothing ran");
    p.run_command("sql.save", &[], &mut Ctx::new());
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.confirm_save.is_none(), "default Enter cancels");
    assert_eq!(rows(&db).len(), 3, "nothing ran");
    p.run_command("sql.save", &[], &mut Ctx::new());
    screen(&mut p);
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.busy());
    wait(&mut p);
    assert!(p.message.starts_with("Saved 3 changes"), "{}", p.message);
    assert_eq!(
        rows(&db),
        vec![
            vec![Cell::Integer(1), text("anna"), Cell::Integer(30)],
            vec![Cell::Integer(2), text("bob"), Cell::Null],
        ]
    );
    assert!(p.edits.as_ref().unwrap().is_empty());
    assert!(!p.conns[p.active].tx_open);
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 2, "reloaded");
    let logged: Vec<_> = p
        .log
        .iter()
        .filter(|e| e.source == log::Source::Edit)
        .collect();
    assert_eq!(logged.len(), 5, "savepoint, 3 changes, release");

    assert!(p.command("sql.save", &[]).is_err(), "nothing left to save");
    p.command("sql.disconnect", &[]).unwrap();
}

#[test]
fn a_failing_or_stale_change_rolls_the_whole_save_back() {
    let f = Fixture::new();
    let db = people(&f);
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.command("sql.data", &["people".into()]).unwrap();
    wait(&mut p);
    // age of ann, then name of bob to NULL (NOT NULL fails).
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut p, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut p, "31");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut p, KeyCode::Left, KeyModifiers::NONE);
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    p.command("sql.null", &[]).unwrap();
    p.command("sql.save", &[]).unwrap();
    p.start_save().unwrap();
    wait(&mut p);
    assert!(
        p.message
            .starts_with("Nothing saved: change 2 of 2 failed: NOT NULL"),
        "{}",
        p.message
    );
    assert_eq!(rows(&db)[0][2], Cell::Integer(30), "change 1 was undone");
    assert_eq!(p.edits.as_ref().unwrap().count(), 2, "the edits are kept");
    assert!(!p.conns[p.active].tx_open);

    // Rename ann instead; meanwhile another connection deletes her row.
    p.command("sql.discard", &[]).unwrap();
    assert!(p.edits.as_ref().unwrap().is_empty());
    key(&mut p, KeyCode::Up, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    type_text(&mut p, "!");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    db.execute(
        "DELETE FROM people WHERE id = 1",
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    p.command("sql.save", &[]).unwrap();
    p.start_save().unwrap();
    wait(&mut p);
    assert!(
        p.message.contains("it changed 0 rows, not 1"),
        "{}",
        p.message
    );
    close(&mut p);
}

#[test]
fn views_are_shown_but_not_edited_and_saves_join_an_open_transaction() {
    let f = Fixture::new();
    let db = people(&f);
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.command("sql.data", &["adults".into()]).unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 3);
    assert!(
        p.message.contains("not editable: only tables"),
        "{}",
        p.message
    );
    let err = p.start_cell_edit().unwrap_err().to_string();
    assert!(err.contains("this is a view"), "{err}");

    p.command("sql.begin", &[]).unwrap();
    wait(&mut p);
    p.command("sql.data", &["people".into()]).unwrap();
    wait(&mut p);
    key(&mut p, KeyCode::Delete, KeyModifiers::NONE);
    p.command("sql.save", &[]).unwrap();
    p.start_save().unwrap();
    wait(&mut p);
    assert!(
        p.message.contains("sql commit writes them"),
        "{}",
        p.message
    );
    assert!(p.conns[p.active].tx_open);
    p.command("sql.rollback", &[]).unwrap();
    wait(&mut p);
    assert_eq!(rows(&db).len(), 3, "rolled back with the transaction");
    close(&mut p);
}

#[test]
fn a_deferred_constraint_failing_at_release_undoes_the_save() {
    let f = Fixture::new();
    let db = people(&f);
    let token = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    db.execute(
        "CREATE TABLE pets(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES people(id) DEFERRABLE INITIALLY DEFERRED)",
        token(),
    )
    .unwrap();
    db.execute("INSERT INTO pets VALUES (1, 3)", token())
        .unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.execute_sql("PRAGMA foreign_keys = ON".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    p.command("sql.data", &["people".into()]).unwrap();
    wait(&mut p);
    key(&mut p, KeyCode::End, KeyModifiers::NONE);
    key(&mut p, KeyCode::Delete, KeyModifiers::NONE);
    p.command("sql.save", &[]).unwrap();
    p.start_save().unwrap();
    wait(&mut p);
    assert!(
        p.message
            .starts_with("Nothing saved: ending the save failed: FOREIGN KEY"),
        "{}",
        p.message
    );
    assert!(!p.conns[p.active].tx_open);
    assert_eq!(rows(&db).len(), 3);
    close(&mut p);
}

#[test]
fn the_draft_completes_tables_columns_and_new_tables() {
    let f = Fixture::new();
    let _db = people(&f);
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    assert!(p.schema.borrow().tables.iter().any(|t| t.name == "people"));

    // Typing a word asks; Tab accepts the best match.
    type_text(&mut p, "SELECT * FROM peo");
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    type_text(&mut p, " p WHERE p.na");
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(p.draft(), "SELECT * FROM people p WHERE p.name");

    // A table created from the draft is offered after it runs; Ctrl+Space asks.
    p.editor = EditorPane::draft("SQL draft", "CREATE TABLE \"order lines\"(qty INTEGER)");
    p.execute_draft().unwrap();
    wait(&mut p);
    p.editor = draft_editor("", &p.schema);
    p.results_focus = false;
    type_text(&mut p, "INSERT INTO ord");
    p.run_command("editor.complete", &[], &mut Ctx::new());
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(p.draft(), "INSERT INTO \"order lines\"");
    close(&mut p);
}

#[test]
fn the_draft_is_highlighted_as_sql() {
    let mut p = SqlPane::from_state(&json!({"draft": "SELECT 'x' -- c"}));
    let area = Rect::new(0, 0, 60, 12);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut Vec::new());
    let style_of = |text: &str| {
        let y = 2;
        let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
        let x = row
            .find(text)
            .unwrap_or_else(|| panic!("{text} in {row:?}"));
        let x = row[..x].chars().count() as u16;
        buf[(x, y)].fg
    };
    let theme = |capture| robotou_core::theme::style_for_capture(capture).fg;
    assert_eq!(Some(style_of("SELECT")), theme("keyword"));
    assert_eq!(Some(style_of("'x'")), theme("string"));
    assert_eq!(Some(style_of("-- c")), theme("comment"));
}

/// The draft's diagnostics as `(line, start col, end col, message)`.
fn marks(p: &SqlPane) -> Vec<(u32, u32, u32, String)> {
    p.editor
        .active_buffer()
        .unwrap()
        .diagnostics
        .iter()
        .map(|d| {
            (
                d.range.start.line,
                d.range.start.col,
                d.range.end.col,
                d.message.clone(),
            )
        })
        .collect()
}

#[test]
fn a_failing_statement_is_underlined_where_sqlite_found_the_error() {
    let f = Fixture::new();
    let _db = people(&f);
    let draft = "SELECT 1;\n-- é\nSELECT nope FROM people;\nSELECT * FROM gone;";
    let mut p = SqlPane::from_state(&json!({ "draft": draft }));
    p.connect(f.path(), OpenMode::ReadOnly, false).unwrap();
    wait(&mut p);

    // Ctrl+Enter on the third line: SQLite's place, as a line and column of the draft.
    p.editor
        .run_command("editor.goto_line", &["3".into()], &mut Ctx::new());
    key(&mut p, KeyCode::Enter, KeyModifiers::CONTROL);
    wait(&mut p);
    assert_eq!(marks(&p), [(2, 7, 11, "no such column: nope".to_string())]);
    assert!(
        p.message.ends_with("Query failed: no such column: nope"),
        "{}",
        p.message
    );
    // F8 (next problem) goes to it from elsewhere in the draft, Shift+F8 too.
    let cursor = |p: &SqlPane| p.editor.active_buffer().unwrap().cursor;
    p.editor
        .run_command("editor.goto_line", &["1".into()], &mut Ctx::new());
    assert!(p.run_command("problems.next", &[], &mut Ctx::new()));
    assert_eq!(cursor(&p), (2, 7));
    p.editor
        .run_command("editor.goto_line", &["4".into()], &mut Ctx::new());
    assert!(p.run_command("problems.prev", &[], &mut Ctx::new()));
    assert_eq!(cursor(&p), (2, 7));

    // Run all stops at the same statement; the next run clears the mark first.
    p.command("sql.run_all", &[]).unwrap();
    wait(&mut p);
    assert_eq!(marks(&p).len(), 1);
    assert_eq!(marks(&p)[0].0, 2);
    assert_eq!(p.last_query_error.as_ref(), Some(&p.message));
    assert!(p.result.is_some(), "retain the earlier statement's result");

    // Editing the draft removes it.
    p.results_focus = false;
    key(&mut p, KeyCode::Char(' '), KeyModifiers::NONE);
    p.tick();
    assert!(marks(&p).is_empty());

    // No place from SQLite: the name in the message, found in the statement.
    p.editor = draft_editor(draft, &p.schema);
    p.editor
        .run_command("editor.goto_line", &["4".into()], &mut Ctx::new());
    p.execute_draft().unwrap();
    wait(&mut p);
    assert_eq!(marks(&p), [(3, 14, 18, "no such table: gone".to_string())]);

    // A success clears it; an error outside the draft (a data view page) marks nothing.
    assert!(p.last_query_error.is_some() && p.result.is_none());
    p.execute_sql("SELECT 2".into(), ResultKind::Query).unwrap();
    assert!(p.last_query_error.is_none());
    wait(&mut p);
    assert!(marks(&p).is_empty());
    p.command("sql.data", &["people".into()]).unwrap();
    wait(&mut p);
    p.command("sql.filter", &["nope = 1".into()]).unwrap();
    wait(&mut p);
    assert!(p.message.contains("no such column: nope"), "{}", p.message);
    assert!(marks(&p).is_empty());
    close(&mut p);
}

#[test]
fn several_databases_stay_open_and_the_active_one_takes_the_statements() {
    let f = Fixture::new();
    let _db = people(&f);
    let second = f.0.join("second.sqlite");
    Database::create(&second).unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.command("sql.connect", &[f.path().display().to_string()])
        .unwrap();
    wait(&mut p);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.command("sql.begin", &[]).unwrap();
    wait(&mut p);
    p.execute_sql("DELETE FROM people WHERE id = 1".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);

    // A second database opens beside the first, whose transaction stays open.
    p.command("sql.connect", &[second.display().to_string()])
        .unwrap();
    wait(&mut p);
    assert_eq!((p.conns.len(), p.active), (2, 1));
    assert!(p.conns[0].tx_open && p.conns[0].worker.is_some());
    assert_eq!(p.conns[1].mode, OpenMode::ReadOnly);
    assert!(screen(&mut p).contains("SQL 2/2 (+1 open transaction) [READ ONLY]"));
    assert!(
        p.schema.borrow().tables.is_empty(),
        "the second one's (empty) schema"
    );
    p.execute_sql(
        "SELECT count(*) FROM sqlite_schema".into(),
        ResultKind::Query,
    )
    .unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(0)]);
    assert_eq!(
        p.unsaved_files(),
        ["SQL transaction on db.sqlite (1 row changed, not committed)"]
    );

    // Back to the first by name: its schema, its open transaction.
    p.command("sql.use", &["db.sqlite".into()]).unwrap();
    assert_eq!(p.active, 0);
    assert!(p.schema.borrow().tables.iter().any(|t| t.name == "people"));
    p.execute_sql("SELECT count(*) FROM people".into(), ResultKind::Query)
        .unwrap();
    wait(&mut p);
    assert_eq!(p.result.as_ref().unwrap().rows[0], vec![Cell::Integer(2)]);
    // Connecting an open one switches to it; the list says where each is.
    p.command("sql.connect", &[second.display().to_string()])
        .unwrap();
    assert_eq!(p.active, 1);
    p.command("sql.use", &[]).unwrap();
    assert_eq!(
        p.message,
        "Connections: 1 db.sqlite ●, ▸2 second.sqlite. sql use <number|name>"
    );
    assert!(p.command("sql.use", &["9".into()]).is_err());

    // The session keeps both, and the active one.
    let saved = p.save_state();
    assert_eq!(saved["connections"], json!([f.path(), second]));
    let restored = SqlPane::from_state(&saved);
    assert_eq!((restored.conns.len(), restored.active), (2, 1));
    assert!(restored.conns.iter().all(|c| c.worker.is_none()));

    // Closing the active one moves to the other; the last one keeps its path to reopen.
    p.command("sql.disconnect", &[]).unwrap();
    assert_eq!((p.conns.len(), p.active), (1, 0));
    assert!(p
        .message
        .starts_with("Closed second.sqlite; now on db.sqlite"));
    let err = p.command("sql.disconnect", &[]).unwrap_err().to_string();
    assert!(err.contains("transaction is open"), "{err}");
    p.command("sql.rollback", &[]).unwrap();
    wait(&mut p);
    p.command("sql.disconnect", &[]).unwrap();
    assert_eq!(p.conns.len(), 1);
    assert_eq!(p.conns[0].path.as_deref(), Some(f.path().as_path()));
}

/// The tree's rows as shown, without trailing spaces.
fn tree_rows(p: &mut SqlPane) -> Vec<String> {
    let area = Rect::new(0, 0, 160, 30);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut Vec::new());
    let tree = p.tree.area;
    (tree.y..tree.bottom())
        .map(|y| {
            (tree.x..tree.right().saturating_sub(1))
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .filter(|row| !row.is_empty())
        .collect()
}

#[test]
fn the_tree_lists_databases_tables_and_columns_and_acts_on_them() {
    let f = Fixture::new();
    let db = people(&f);
    let token = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    db.execute(
        "CREATE TABLE pets(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES people(id))",
        token(),
    )
    .unwrap();
    db.execute("CREATE INDEX by_owner ON pets(owner)", token())
        .unwrap();
    let second = f.0.join("second.sqlite");
    Database::create(&second).unwrap();
    let mut p = SqlPane::from_state(&Value::Null);
    p.command("sql.connect", &[f.path().display().to_string()])
        .unwrap();
    wait(&mut p);
    assert_eq!(
        tree_rows(&mut p),
        [
            "▾ ● db.sqlite",
            "  ▸ adults (view)",
            "  ▸ people",
            "  ▸ pets",
            "+ new connection"
        ]
    );

    // Alt+B focuses (and shows) the tree; Right unfolds a table.
    key(&mut p, KeyCode::Char('b'), KeyModifiers::ALT);
    key(&mut p, KeyCode::Char('b'), KeyModifiers::ALT);
    assert!(p.tree.open && p.tree.focus);
    for _ in 0..3 {
        key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    }
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    let rows = tree_rows(&mut p);
    assert_eq!(rows[4], "      id INTEGER 🔑");
    // A wide character takes two cells.
    assert!(rows[5].starts_with("      owner INTEGER ⚡"), "{}", rows[5]);
    assert!(rows[5].ends_with(" → people.id"), "{}", rows[5]);

    // Enter on a column puts its name in the draft; on a table, its structure.
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(p.draft(), "owner");
    assert!(!p.tree.focus, "the draft has the focus");
    key(&mut p, KeyCode::F(6), KeyModifiers::NONE);
    key(&mut p, KeyCode::F(6), KeyModifiers::NONE);
    assert!(p.tree.focus, "F6: draft, results, tree");
    key(&mut p, KeyCode::Left, KeyModifiers::NONE);
    assert_eq!(p.tree.selected, 3, "Left goes up to the table");
    key(&mut p, KeyCode::Left, KeyModifiers::NONE);
    assert_eq!(tree_rows(&mut p).len(), 5, "and folds it");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut p);
    assert!(matches!(&p.result_kind, ResultKind::Structure(t) if t == "pets"));
    // v browses it.
    p.tree.focus = true;
    key(&mut p, KeyCode::Char('v'), KeyModifiers::NONE);
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Data);
    assert_eq!(p.data.as_ref().unwrap().table, "pets");
    // The menu offers all its rows, and the entry opens them.
    let item = p
        .menu()
        .into_iter()
        .find(|i| i.command.0 == "sql.show_rows")
        .expect("menu entry");
    assert_eq!(item.label, "show all rows of pets");
    p.result_kind = ResultKind::Query;
    p.data = None;
    assert!(p.run_command("sql.show_rows", &[], &mut Ctx::new()));
    wait(&mut p);
    assert!(p.result_kind == ResultKind::Data);
    assert_eq!(p.data.as_ref().unwrap().table, "pets");

    // A second database shows below; Enter on the first switches back.
    p.command("sql.connect", &[second.display().to_string()])
        .unwrap();
    wait(&mut p);
    let rows = tree_rows(&mut p);
    assert_eq!(rows[4], "▾ ● second.sqlite");
    assert_eq!(rows[5], "    no tables");
    p.tree.focus = true;
    p.tree.selected = 0;
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(p.active, 0);

    // A click selects a row; a second click on it folds it.
    let (x, y) = (p.tree.area.x + 2, p.tree.area.y + 4);
    let click = |p: &mut SqlPane| {
        p.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
            &mut Ctx::new(),
        );
    };
    p.tree.focus = false;
    click(&mut p);
    assert_eq!((p.tree.selected, p.tree.focus), (4, true));
    click(&mut p);
    assert_eq!(tree_rows(&mut p)[4], "▸ ● second.sqlite");

    // A closed database says so and opens on Enter.
    p.command("sql.use", &["2".into()]).unwrap();
    p.command("sql.disconnect", &[]).unwrap();
    let mut restored = SqlPane::from_state(&p.save_state());
    restored.tree.set_conn(&restored.conns[0], true);
    assert_eq!(
        tree_rows(&mut restored)[..2],
        ["▾ ○ db.sqlite", "    closed: Enter opens it"]
    );
    restored.tree.focus = true;
    restored.tree.selected = 1;
    key(&mut restored, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut restored);
    assert!(restored.conns[0].connected);
    close(&mut restored);
    close(&mut p);
}

fn type_in(p: &mut SqlPane, text: &str) {
    for c in text.chars() {
        key(p, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

#[test]
fn remote_form_resolves_relative_paths_on_the_host_even_with_a_local_namesake() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("shop.db");
    std::fs::write(&local, "local project file").unwrap();
    for (name, create, command) in [
        ("shop.db", false, "sql.connect"),
        ("new.db", true, "sql.create"),
    ] {
        let mut pane = SqlPane::console_with_wizard();
        pane.run_command(
            "sql.remote_mode",
            &["on".into(), dir.path().display().to_string()],
            &mut Ctx::new(),
        );
        let form = pane.wizard.as_mut().unwrap();
        form.path = name.into();
        form.create = create;
        pane.submit_wizard().unwrap();
        assert_eq!(pane.handoff, Some((command, name.to_string())));
        assert!(pane.saved.databases.is_empty());
        assert!(!dir.path().join("new.db").exists());
    }
}

#[test]
fn the_connection_form_saves_entries_that_the_tree_lists() {
    let f = Fixture::new();
    let _db = people(&f);
    let file = f.0.join("config").join("connections.toml");
    let mut p = SqlPane::from_state(&Value::Null);
    p.connections_file = Some(file.clone());

    // `+ new connection` opens the form; a missing file is refused until Create is ticked.
    p.tree.focus = true;
    p.tree.selected = 0;
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.wizard.is_some() && p.wants_esc());
    type_in(&mut p, "Shop");
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    type_in(&mut p, &f.0.join("new.db").display().to_string());
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    let error = p.wizard.as_ref().unwrap().error.clone().unwrap();
    assert!(error.contains("tick Create"), "{error}");
    assert!(screen(&mut p).contains("New connection"));
    key(&mut p, KeyCode::Esc, KeyModifiers::NONE);
    assert!(p.wizard.is_none());

    // The people database: name, read only, green.
    p.command("sql.new_connection", &[]).unwrap();
    type_in(&mut p, "people db");
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    type_in(&mut p, &f.path().display().to_string());
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    type_in(&mut p, " ");
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    type_in(&mut p, " "); // open colour list, preview green, then save
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert!(
        p.wizard.is_none(),
        "{:?}",
        p.wizard.as_ref().map(|w| &w.error)
    );
    wait(&mut p);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("name = \"people db\""), "{text}");
    assert!(
        text.contains("read_only = true") && text.contains("color = \"green\""),
        "{text}"
    );
    assert_eq!(p.conns[p.active].name(), "people db");
    assert!(p.conns[p.active].connected);
    let err = p.command("sql.writable", &[]).unwrap_err().to_string();
    assert!(err.contains("saved as read only"), "{err}");
    assert_eq!(tree_rows(&mut p)[0], "▾ ● people db");

    // Edited: renamed, writable allowed again.
    p.command("sql.edit_connection", &[]).unwrap();
    key(&mut p, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_in(&mut p, "crm");
    for _ in 0..3 {
        key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    }
    type_in(&mut p, " ");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.wizard.is_none());
    let saved = robotou_sql::connections::Connections::load(&file).unwrap();
    assert_eq!(saved.databases.len(), 1);
    assert_eq!(saved.databases[0].name, "crm");
    assert!(!saved.databases[0].read_only);
    p.command("sql.writable", &[]).unwrap();
    key(&mut p, KeyCode::Esc, KeyModifiers::NONE);

    // Closed, it stays in the tree; Enter opens it again.
    let mut later = SqlPane::from_state(&Value::Null);
    later.connections_file = Some(file.clone());
    later.load_saved();
    assert_eq!(tree_rows(&mut later), ["▸ ○ crm", "+ new connection"]);
    later.tree.focus = true;
    key(&mut later, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut later);
    assert_eq!(later.conns[later.active].name(), "crm");
    assert!(later.conns[later.active].connected);

    // Forgotten: the file is untouched.
    later.command("sql.forget_connection", &[]).unwrap();
    assert!(robotou_sql::connections::Connections::load(&file)
        .unwrap()
        .databases
        .is_empty());
    assert!(f.path().exists());
    assert_eq!(later.conns[later.active].name(), "db.sqlite");

    // A file that does not read is reported and never overwritten.
    std::fs::write(&file, "databases = 3").unwrap();
    later.load_saved();
    let err = later.forget_connection("x").unwrap_err().to_string();
    assert!(err.contains("no saved connection"), "{err}");
    later.saved.put(robotou_sql::connections::Entry {
        name: "x".into(),
        path: f.path(),
        read_only: false,
        color: None,
    });
    let err = later.write_saved().unwrap_err().to_string();
    assert!(err.contains("not overwritten"), "{err}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "databases = 3");
    close(&mut later);
    close(&mut p);
}

#[test]
fn the_demo_database_is_made_once_and_opened() {
    let f = Fixture::new();
    let mut p = SqlPane::from_state(&Value::Null);
    p.demo_file = Some(f.0.join("data").join(robotou_sql::demo::FILE_NAME));
    p.command("sql.demo", &[]).unwrap();
    assert!(p.command("sql.demo", &[]).is_err(), "one at a time");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !p.conns[p.active].connected {
        p.tick();
        assert!(Instant::now() < deadline, "{}", p.message);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(p.conns[p.active].name(), "robotou-demo.db");
    wait(&mut p);
    let tables: Vec<_> = p
        .schema
        .borrow()
        .tables
        .iter()
        .map(|t| t.name.clone())
        .collect();
    assert_eq!(tables, ["commits", "issues", "users"]);
    close(&mut p);
}

#[test]
fn the_tree_says_when_the_schema_is_still_being_read() {
    let mut p = SqlPane::from_state(&json!({"connections": ["/x/a.db"]}));
    p.conns[0].connected = true;
    p.tree.set_conn(&p.conns[0], true);
    assert_eq!(tree_rows(&mut p)[..2], ["▾ ● a.db", "    reading schema…"]);
    p.conns[0].schema_read = true;
    assert_eq!(tree_rows(&mut p)[1], "    no tables");
}

#[test]
fn any_cell_is_edited_and_new_rows_are_inserted_on_save() {
    let f = Fixture::new();
    let db = people(&f);
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.command("sql.data", &["people".into()]).unwrap();
    wait(&mut p);

    // bob's age, two cells to the right.
    key(&mut p, KeyCode::Down, KeyModifiers::NONE);
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut p, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut p, "41");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);

    // A new row: selected after the page's rows, at its first column; its cells start at DEFAULT.
    key(&mut p, KeyCode::Char('+'), KeyModifiers::NONE);
    assert_eq!((p.selected, p.col), (3, 0));
    assert!(screen(&mut p).contains("DEFAULT"));
    key(&mut p, KeyCode::Right, KeyModifiers::NONE);
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    type_text(&mut p, "dee");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    // Another, dropped again with Delete.
    key(&mut p, KeyCode::Insert, KeyModifiers::NONE);
    assert_eq!(p.selected, 4);
    key(&mut p, KeyCode::Delete, KeyModifiers::NONE);
    assert_eq!(p.edits.as_ref().unwrap().new_rows(), 1);
    assert_eq!(p.selected, 3);

    p.command("sql.save", &[]).unwrap();
    assert_eq!(
        p.confirm_save.as_deref().unwrap(),
        [
            "UPDATE \"people\" SET \"age\" = '41' WHERE \"id\" = 2",
            "INSERT INTO \"people\" (\"name\") VALUES ('dee')",
        ]
    );
    p.start_save().unwrap();
    wait(&mut p);
    assert!(p.message.starts_with("Saved 2 changes"), "{}", p.message);
    assert_eq!(rows(&db)[1][2], Cell::Integer(41));
    assert_eq!(
        rows(&db)[3],
        vec![Cell::Integer(4), text("dee"), Cell::Null]
    );
    assert_eq!(p.result.as_ref().unwrap().rows.len(), 4, "reloaded with it");

    // A new row that breaks NOT NULL (no name) undoes the whole save.
    key(&mut p, KeyCode::Char('+'), KeyModifiers::NONE);
    p.command("sql.save", &[]).unwrap();
    p.start_save().unwrap();
    wait(&mut p);
    assert!(p.message.contains("NOT NULL"), "{}", p.message);
    assert_eq!(rows(&db).len(), 4);
    assert_eq!(p.edits.as_ref().unwrap().new_rows(), 1, "kept to fix");
    close(&mut p);
}

fn type_keys(p: &mut SqlPane, text: &str) {
    for c in text.chars() {
        key(p, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

#[test]
fn a_statement_with_parameters_asks_for_their_values_then_runs() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft": "SELECT :name || '!', ? + 1;"}));
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    key(&mut p, KeyCode::Enter, KeyModifiers::CONTROL);
    wait(&mut p);
    assert!(p.params.is_some(), "{}", p.message);
    let shown = screen(&mut p);
    assert!(
        shown.contains("Parameters") && shown.contains(":name") && shown.contains("?2"),
        "{shown}"
    );
    assert!(p.wants_esc());
    type_keys(&mut p, "it's");
    key(&mut p, KeyCode::Tab, KeyModifiers::NONE);
    type_keys(&mut p, "41");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    assert!(p.params.is_none());
    wait(&mut p);
    let result = p.result.as_ref().expect("ran");
    assert_eq!(
        result.rows[0],
        vec![
            Cell::Text {
                text: "it's!".into(),
                truncated: false
            },
            Cell::Integer(42)
        ]
    );

    // Run again: the last values are offered; Esc leaves it unrun.
    key(&mut p, KeyCode::Enter, KeyModifiers::CONTROL);
    wait(&mut p);
    let form = p.params.as_ref().expect("asked again");
    assert_eq!(form.values, ["it's", "41"]);
    key(&mut p, KeyCode::Esc, KeyModifiers::NONE);
    assert!(p.params.is_none());
    assert!(p.message.starts_with("Not run"), "{}", p.message);
    assert!(!p.busy());
    close(&mut p);
}

#[test]
fn run_all_waits_for_a_statements_parameters_and_goes_on() {
    let f = Fixture::new();
    Database::create(&f.path()).unwrap();
    let mut p = SqlPane::from_state(&json!({"draft":
        "CREATE TABLE t(x);\nINSERT INTO t VALUES (?);\nSELECT x FROM t;"}));
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.command("sql.run_all", &[]).unwrap();
    // The run is not over while statement 2 waits for its value: still busy.
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.params.is_none() {
        p.tick();
        assert!(Instant::now() < deadline, "{}", p.message);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(p.busy());
    type_keys(&mut p, "'007'");
    key(&mut p, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut p);
    assert!(p.message.starts_with("Statement 3 of 3"), "{}", p.message);
    assert_eq!(
        p.result.as_ref().unwrap().rows[0],
        vec![Cell::Text {
            text: "007".into(),
            truncated: false
        }]
    );
    close(&mut p);
}

#[test]
fn a_sort_refused_during_a_delete_keeps_the_cell_text_being_typed() {
    let f = Fixture::new();
    let _db = people(&f);
    let mut p = SqlPane::from_state(&Value::Null);
    p.connect(f.path(), OpenMode::ReadWrite, false).unwrap();
    wait(&mut p);
    p.open_data("people").unwrap();
    wait(&mut p);
    p.col = 1;
    p.start_cell_edit().unwrap();
    type_text(&mut p, "-typed");
    let typed = p.cell_edit.as_ref().unwrap().text.clone();
    let path = f.path().to_string_lossy().into_owned();
    p.run_command("sql.remote_deletes", &[path], &mut Ctx::new());
    let result = p.command("sql.sort", &["name".into()]);
    let kept = p.cell_edit.as_ref().map(|edit| edit.text.clone());
    p.run_command("sql.remote_deletes", &[], &mut Ctx::new());
    p.command("sql.sort", &["name".into()]).unwrap();
    wait(&mut p);
    close(&mut p);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("database is being deleted"), "{error}");
    assert_eq!(kept, Some(typed));
}

#[test]
fn sqlite_connection_strings_open_existing_files_and_enforce_read_only() {
    let dir = Fixture::new();
    let path = dir.0.join("目录 test.sqlite");
    Database::create(&path).unwrap();
    for input in [
        "sqlite://目录%20test.sqlite?mode=ro".to_string(),
        format!("{}?mode=ro", url::Url::from_file_path(&path).unwrap()),
        "Data Source=目录 test.sqlite;Mode=ReadOnly;".to_string(),
    ] {
        let mut pane = SqlPane::blank_console();
        pane.workspace_root = dir.0.clone();
        pane.command("sql.connect", &[input]).unwrap();
        wait(&mut pane);
        assert!(pane.is_open(), "{}", pane.message);
        assert_eq!(pane.conns[pane.active].path.as_ref(), Some(&path));
        assert!(pane.command("sql.writable", &[]).is_err());
        assert!(!pane.confirm_write);
        close(&mut pane);
    }
}

#[test]
fn sqlite_connection_strings_keep_paths_literal_and_reject_other_options() {
    for path in ["temp%20db.sqlite", "a b.db", "./file:literal.db"] {
        assert_eq!(target::parse(path, false, false).unwrap().path, path);
    }
    for input in [
        "file://host/db",
        "sqlite://",
        "sqlite://bad%2",
        "file:a%00.db",
        "file:a.db?mode=rwc",
        "Data Source=a;Password=secret",
        "mysql://user:secret@host/db",
    ] {
        let error = target::parse(input, false, false)
            .err()
            .expect("refuse")
            .to_string();
        assert!(!error.contains("secret"));
    }
    assert!(target::parse("sqlite://new.db", false, true).is_err());
}

#[test]
fn sqlite_wizard_saves_decoded_file_and_retains_failed_input() {
    let dir = Fixture::new();
    Database::create(&dir.path()).unwrap();
    let mut pane = SqlPane::console_with_wizard();
    pane.workspace_root = dir.0.clone();
    let file = dir.0.join("connections.toml");
    pane.connections_file = Some(file.clone());
    pane.wizard.as_mut().unwrap().path = "file:db.sqlite?mode=rwc".into();
    assert!(pane.submit_wizard().is_err());
    assert_eq!(
        pane.wizard.as_ref().unwrap().path,
        "file:db.sqlite?mode=rwc"
    );
    assert!(!file.exists());
    pane.wizard.as_mut().unwrap().path = "sqlite://db.sqlite?mode=ro".into();
    pane.submit_wizard().unwrap();
    wait(&mut pane);
    assert!(pane.is_open());
    let saved = std::fs::read_to_string(file).unwrap();
    assert!(saved.contains("db.sqlite") && !saved.contains("mode=ro"));
    assert!(pane.command("sql.writable", &[]).is_err());
    close(&mut pane);
}

#[test]
fn sticky_database_and_table_jump_without_collapsing() {
    let f = Fixture::new();
    let db = people(&f);
    db.execute(
        "CREATE TABLE many(a,b,c,d,e,f,g,h,i,j,k,l,m,n,o,p)",
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .unwrap();
    let mut pane = SqlPane::panel(&Value::Null);
    pane.command("sql.connect", &[f.path().display().to_string()])
        .unwrap();
    wait(&mut pane);
    let table = tree_rows(&mut pane)
        .iter()
        .position(|s| s.contains("many"))
        .unwrap();
    pane.tree.selected = table;
    key(&mut pane, KeyCode::Right, KeyModifiers::NONE);
    let area = Rect::new(6, 3, 35, 5);
    let draw = |p: &mut SqlPane| {
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf, true, &mut Vec::new());
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    draw(&mut pane);
    pane.set_scrollbar(robotou_core::ScrollbarPart::SqlTree, 8);
    let rows = draw(&mut pane);
    assert!(
        rows[0].contains("db.sqlite") && rows[1].contains("many"),
        "{rows:?}"
    );
    pane.tree_click(1, &mut Ctx::new());
    assert_eq!(pane.tree.selected, table);
    assert!(draw(&mut pane).iter().any(|line| line.contains("▾ many")));
}

#[test]
fn db_tree_context_targets_right_clicked_table_and_routes_to_console() {
    let f = Fixture::new();
    let _db = people(&f);
    let mut p = SqlPane::panel(&Value::Null);
    p.command("sql.connect", &[f.path().display().to_string()])
        .unwrap();
    wait(&mut p);
    let rows = tree_rows(&mut p);
    let row = rows.iter().position(|s| s.ends_with("people")).unwrap();
    let area = p.tree.area;
    mouse_at(
        &mut p,
        MouseEventKind::Down(MouseButton::Right),
        area.x + 2,
        area.y + row as u16,
        false,
    );
    let menu = p.context_menu();
    assert_eq!(menu[0].command.as_str(), "sql.panel_open");
    assert!(!menu.iter().any(|m| m.command.as_str() == "sql.execute"));
    let mut ctx = Ctx::new();
    assert!(p.run_command(menu[0].command.as_str(), &[], &mut ctx));
    assert!(
        matches!(ctx.take_requests().as_slice(),[robotou_core::pane::Request::Run{command,args}] if command.as_str()=="sql.open_console" && args[1]=="people")
    );
}
