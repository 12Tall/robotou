//! App-level tests: rendered screens (snapshots) and key sequences. Nothing here touches the
//! real data directory; `App::new_default` has persistence switched off.

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_core::keymap::Keymap;
use robotou_core::session::{load_session, save_session};

use crate::app::{App, DockKind, Focus};
use crate::modes::Mode;
use crate::ui;

fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    app.handle_key(KeyEvent::new(code, mods));
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

/// Renders the app into a 100x30 test buffer and returns its text.
fn screen(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("test backend");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    format!("{}", terminal.backend())
}

fn active_name(app: &App) -> &str {
    &app.ws.active_tab().name
}

#[test]
fn default_screen() {
    let mut app = App::new_default();
    insta::assert_snapshot!(screen(&mut app));
}

#[test]
fn menu_open_screen() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    insta::assert_snapshot!(screen(&mut app));
}

#[test]
fn command_line_after_tab_completion_screen() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "spl");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    insta::assert_snapshot!(screen(&mut app));
}

#[test]
fn alt_page_down_skips_hidden_office_when_wrapping() {
    let mut app = App::new_default();
    for _ in 0..3 {
        press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    }
    assert_eq!(active_name(&app), "settings");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(
        active_name(&app),
        "code",
        "settings -> office is hidden, so wrap to code"
    );
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "sql");
    press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "code");
    press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "settings", "prev from code skips office");
}

#[test]
fn esc_then_slash_opens_command_line() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Menu));
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::CmdLine(_)));
}

#[test]
fn vsplit_command_adds_and_focuses_center_pane() {
    let mut app = App::new_default();
    let before = app.ws.active_tab().focus;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "vsplit");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

    let tab = app.ws.active_tab();
    assert_eq!(tab.layout.pane_ids().len(), 2);
    assert_ne!(tab.focus, before);
    assert!(tab.layout.contains(tab.focus));
    assert_eq!(app.focus, Focus::Center);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn ctrl_f4_closes_center_pane() {
    let mut app = App::new_default();
    app.execute("pane.split_right", Vec::new()).unwrap();
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
    press(&mut app, KeyCode::F(4), KeyModifiers::CONTROL);
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 1);
}

#[test]
fn closing_the_last_center_pane_is_refused() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::F(4), KeyModifiers::CONTROL);
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 1);
    assert_eq!(
        app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("cannot close the last pane")
    );
}

#[test]
fn alt_f12_focuses_then_hides_then_shows_terminal() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
    assert!(app.ws.active_tab().docks.terminal);

    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    assert!(!app.ws.active_tab().docks.terminal);
    assert_eq!(app.focus, Focus::Center);

    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    assert!(app.ws.active_tab().docks.terminal);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
}

#[test]
fn alt_2_focuses_git() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Git));
}

#[test]
fn focus_right_from_files_goes_to_center_pane() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Files));
    let center = app.ws.active_tab().focus;
    press(
        &mut app,
        KeyCode::Right,
        KeyModifiers::ALT | KeyModifiers::SHIFT,
    );
    assert_eq!(app.focus, Focus::Center);
    assert_eq!(app.ws.active_tab().focus, center);
}

#[test]
fn panel_visibility_is_per_tab() {
    let mut app = App::new_default();
    app.execute("tab.next", Vec::new()).unwrap();
    assert!(!app.ws.active_tab().docks.files);
    app.execute("tab.prev", Vec::new()).unwrap();
    assert!(app.ws.active_tab().docks.files);
}

#[test]
fn palette_opens_with_ctrl_shift_a_and_runs_a_command() {
    let mut app = App::new_default();
    press(
        &mut app,
        KeyCode::Char('a'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(matches!(app.mode, Mode::Palette(_)));
    type_text(&mut app, "split_right");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
}

#[test]
fn unknown_command_line_entry_reports_status() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "nope");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("unknown command: /nope")
    );
}

#[test]
fn session_round_trip_rebuilds_tabs_layouts_and_docks() {
    let mut app = App::new_default();
    app.execute("pane.split_right", Vec::new()).unwrap();
    app.ws.tabs[0].docks.agent = false;
    app.execute("tab.next", Vec::new()).unwrap();

    let dir = std::env::temp_dir().join(format!("robotou-app-test-{}", std::process::id()));
    let path = dir.join("roundtrip.json");
    save_session(&path, &app.capture()).expect("save");
    let loaded = load_session(&path).expect("load");
    let _ = std::fs::remove_dir_all(&dir);

    let back = App::from_session(loaded, "roundtrip", Keymap::defaults());
    assert_eq!(back.ws.tabs.len(), app.ws.tabs.len());
    for (a, b) in app.ws.tabs.iter().zip(&back.ws.tabs) {
        assert_eq!(a.name, b.name);
        assert_eq!(a.layout, b.layout);
        assert_eq!(a.docks, b.docks);
        assert_eq!(a.hidden, b.hidden);
    }
    assert_eq!(back.ws.active_tab().name, "sql");
    assert!(!back.ws.tabs[0].docks.agent);
    assert_eq!(back.docks, app.docks, "dock ids survive the round trip");
    assert_eq!(back.panes.len(), app.panes.len());
}
