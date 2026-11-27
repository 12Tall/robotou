use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::{keymap::Keymap, PaneKind};
use serde_json::json;

use crate::{app::App, modes::Mode};

#[test]
fn sql_commands_switch_workspace_and_paste_edits_the_draft() {
    let mut app = App::new_default();
    assert!(app.panes.values().any(|p| p.kind() == PaneKind::Sql));
    app.execute("sql.prompt_connect", vec![]).unwrap();
    assert_eq!(app.ws.active_tab().name, "sql");
    let Mode::CmdLine(line) = &app.mode else {
        panic!("connect menu must open command line")
    };
    assert_eq!(line.text.iter().collect::<String>(), "sql-connect ");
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
    assert!(app.registry.find_slash("sql-connect").is_some());
    assert!(app.registry.find_slash("sql-run").is_some());
}

#[test]
fn old_sql_placeholders_upgrade_without_touching_disk() {
    let mut app = App::new_default();
    let mut session = app.capture();
    let record = session
        .panes
        .iter_mut()
        .find(|r| r.kind == PaneKind::Sql)
        .unwrap();
    record.kind = PaneKind::Placeholder("sql".into());
    record.state = json!({"path":"/not/a/real/database.sqlite", "draft":"DROP TABLE important;"});
    app = App::from_session(session, "test", Keymap::defaults());
    let sql = app
        .panes
        .values()
        .find(|p| p.kind() == PaneKind::Sql)
        .unwrap();
    assert!(sql.status().unwrap().contains("disconnected"));
    assert_eq!(sql.save_state()["draft"], "DROP TABLE important;");
    assert_eq!(sql.save_state().as_object().unwrap().len(), 2);
}

#[test]
fn recreating_sql_adds_a_pane_instead_of_destroying_an_editor() {
    let mut app = App::new_default();
    app.execute("tab.goto", vec!["sql".into()]).unwrap();
    let old = app.focused_id();
    app.panes.insert(
        old,
        Box::new(robotou_editor::EditorPane::draft("keep me", "unsaved text")),
    );
    app.execute("sql.focus", vec![]).unwrap();
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
    assert_eq!(app.panes[&old].kind(), PaneKind::Editor);
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Sql);
}
