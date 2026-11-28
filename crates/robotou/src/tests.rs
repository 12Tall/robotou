//! App-level tests: rendered screens (snapshots) and key sequences. Nothing here touches the
//! real data directory; `App::new_default` has persistence switched off.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::Terminal;
use robotou_core::keymap::Keymap;
use robotou_core::session::{load_session, save_session};
use robotou_core::{DividerId, Hit, Layout, PaneKind, SplitDir};

use crate::app::{App, DockKind, Focus};
use crate::modes::Mode;
use crate::ui;

static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A small project in a unique temp dir, removed when dropped. Its root folder is always
/// called `project`, so screens show that name and nothing machine-specific.
pub struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    pub fn new() -> Fixture {
        let n = FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("robotou-fixture-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("project");
        std::fs::create_dir_all(root.join("src")).expect("fixture dirs");
        std::fs::create_dir_all(root.join("target")).expect("fixture dirs");
        std::fs::write(root.join("README.md"), "# project\n").expect("fixture file");
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}\n").expect("fixture file");
        std::fs::write(root.join(".gitignore"), "target/\n").expect("fixture file");
        std::fs::write(root.join("target").join("debug.txt"), "").expect("fixture file");
        Fixture { dir }
    }

    /// The project root (`<temp>/project`).
    pub fn root(&self) -> PathBuf {
        self.dir.join("project")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A unique file under the temp dir with `text` in it, removed when dropped.
struct TempFile {
    dir: PathBuf,
    path: PathBuf,
}

impl TempFile {
    fn new(name: &str, text: &str) -> TempFile {
        let n = FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("robotou-open-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(name);
        std::fs::write(&path, text).expect("temp file");
        TempFile { dir, path }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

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

/// The transient status message, if one is showing.
fn status_text(app: &App) -> Option<&str> {
    app.status.as_ref().map(|(m, _)| m.as_str())
}

#[test]
fn open_edit_save_from_the_command_line() {
    let file = TempFile::new("notes.txt", "hello\n");
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, &format!("open {}", file.path.display()));
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(active_name(&app), "code");
    assert!(matches!(app.focus, Focus::Center));
    assert!(screen(&mut app).contains("notes.txt"));

    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);

    assert_eq!(
        status_text(&app).map(|s| s.starts_with("saved ")),
        Some(true)
    );
    assert_eq!(
        std::fs::read_to_string(&file.path).unwrap(),
        "Xhello\n",
        "the typed char is on disk after Ctrl+S"
    );
}

#[test]
fn open_same_file_again_switches_to_its_sub_tab() {
    let file = TempFile::new("a.txt", "a\n");
    let mut app = App::new_default();
    let path = file.path.to_string_lossy().into_owned();
    app.execute("editor.open", vec![path.clone()]).unwrap();
    app.execute("subtab.new", Vec::new()).unwrap();
    app.execute("editor.open", vec![path]).unwrap();
    assert!(screen(&mut app).contains("a.txt"));
    press(&mut app, KeyCode::Char('Q'), KeyModifiers::NONE);
    assert_eq!(
        std::fs::read_to_string(&file.path).unwrap(),
        "a\n",
        "not saved yet; the file was not opened twice"
    );
}

#[test]
fn bad_files_are_refused_with_a_message() {
    let file = TempFile::new("bin.dat", "");
    std::fs::write(&file.path, [0xffu8, 0xfe, 0x00]).unwrap();
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    assert_eq!(
        status_text(&app),
        Some("cannot open bin.dat: not UTF-8 text")
    );
    assert!(
        screen(&mut app).contains("Welcome to robotou"),
        "nothing was opened"
    );
}

#[test]
fn goto_file_filters_and_opens_the_match() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    assert!(matches!(app.mode, Mode::GotoFile(_)));
    type_text(&mut app, "main");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(active_name(&app), "code");
    assert!(screen(&mut app).contains("main.rs"));
}

#[test]
fn goto_file_popup_renders_matches() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    type_text(&mut app, "read");
    let text = screen(&mut app);
    assert!(text.contains("Go to file"));
    assert!(text.contains("README.md"));
    assert!(!text.contains("target"), "ignored paths are not listed");
}

#[test]
fn paste_inserts_into_the_focused_editor() {
    let mut app = App::new_default();
    app.execute("subtab.new", Vec::new()).unwrap();
    app.handle_paste("pasted line");
    assert!(screen(&mut app).contains("pasted line"));
}

#[test]
fn quit_with_unsaved_files_asks_once_more() {
    let file = TempFile::new("unsaved.txt", "x\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('!'), KeyModifiers::NONE);

    // Ctrl+Q is hover inside an editor, so quitting from here uses Alt+Q.
    press(&mut app, KeyCode::Char('q'), KeyModifiers::ALT);
    assert!(!app.quit);
    assert_eq!(
        status_text(&app),
        Some("unsaved files: unsaved.txt — quit again to confirm")
    );
    press(&mut app, KeyCode::Char('q'), KeyModifiers::ALT);
    assert!(app.quit);
}

#[test]
fn editor_sub_tabs_switch_and_close_with_confirmation() {
    let file = TempFile::new("one.txt", "1\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    app.execute("subtab.new", Vec::new()).unwrap();
    assert!(screen(&mut app).contains("untitled"));
    press(&mut app, KeyCode::Left, KeyModifiers::ALT);
    assert!(
        screen(&mut app).contains("one.txt"),
        "Alt+Left goes back to the file"
    );
    app.execute("subtab.close", Vec::new()).unwrap();
    assert_eq!(
        status_text(&app),
        None,
        "a clean buffer closes without a prompt"
    );
    assert!(screen(&mut app).contains("untitled"));
}

#[test]
fn default_app_shows_fixture_tree_without_machine_paths() {
    let mut app = App::new_default();
    let text = screen(&mut app);
    assert!(text.contains("project"));
    assert!(!text.contains("/tmp"));
    assert!(!text.contains("robotou-fixture"));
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
fn ctrl_f4_closes_an_editor_tab_while_there_are_several_then_the_pane() {
    let a = TempFile::new("f4_tab_a.txt", "a\n");
    let b = TempFile::new("f4_tab_b.txt", "b\n");
    let mut app = App::new_default();
    app.execute("pane.split_right", Vec::new()).unwrap();
    app.execute("editor.open", vec![a.path.to_string_lossy().into_owned()])
        .unwrap();
    app.execute("editor.open", vec![b.path.to_string_lossy().into_owned()])
        .unwrap();
    let tabs = |app: &App| app.panes[&app.focused_id()].sub_tab_count();
    assert_eq!(tabs(&app), 2);

    press(&mut app, KeyCode::F(4), KeyModifiers::CONTROL);
    assert_eq!(tabs(&app), 1, "Ctrl+F4 closes the tab in the editor");
    assert_eq!(
        app.ws.active_tab().layout.pane_ids().len(),
        2,
        "the pane stays"
    );

    press(&mut app, KeyCode::F(4), KeyModifiers::CONTROL);
    assert_eq!(
        app.ws.active_tab().layout.pane_ids().len(),
        1,
        "with one file left, Ctrl+F4 closes the pane"
    );
}

#[test]
fn close_file_and_next_tab_commands_reach_the_editor() {
    let a = TempFile::new("cmd_tab_a.txt", "a\n");
    let b = TempFile::new("cmd_tab_b.txt", "b\n");
    let mut app = App::new_default();
    app.execute("editor.open", vec![a.path.to_string_lossy().into_owned()])
        .unwrap();
    app.execute("editor.open", vec![b.path.to_string_lossy().into_owned()])
        .unwrap();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "close-file");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let text = screen(&mut app);
    assert!(
        !text.contains("cmd_tab_b.txt"),
        "/close-file closed the tab"
    );
    assert!(text.contains("cmd_tab_a.txt"));
    app.execute("editor.next_tab", Vec::new()).unwrap();
    app.execute("editor.close_tab", Vec::new()).unwrap();
    assert!(
        !screen(&mut app).contains("cmd_tab_a.txt"),
        "the last file closed too"
    );
}

#[test]
fn middle_click_on_a_tab_closes_it() {
    let a = TempFile::new("mid_app_a.txt", "a\n");
    let b = TempFile::new("mid_app_b.txt", "b\n");
    let mut app = App::new_default();
    app.execute("editor.open", vec![a.path.to_string_lossy().into_owned()])
        .unwrap();
    app.execute("editor.open", vec![b.path.to_string_lossy().into_owned()])
        .unwrap();
    let screen = draw(&mut app);
    let (x, y) = find_text(&screen, "mid_app_b.txt").expect("the tab is on screen");
    app.handle_mouse_at(
        mouse(MouseEventKind::Down(MouseButton::Middle), x + 1, y),
        Instant::now(),
    );
    let screen = draw(&mut app);
    assert!(find_text(&screen, "mid_app_b.txt").is_none(), "b is closed");
    assert!(find_text(&screen, "mid_app_a.txt").is_some(), "a stays");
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

#[test]
fn editor_with_small_file_screen() {
    let file = TempFile::new("hello.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::End, KeyModifiers::NONE);
    insta::assert_snapshot!(screen(&mut app));
}

#[test]
fn session_restores_open_file_with_its_cursor() {
    let file = TempFile::new("saved.txt", "alpha\nbeta\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::End, KeyModifiers::NONE);
    let mut back = App::from_session(app.capture(), "roundtrip", Keymap::defaults());
    let text = screen(&mut back);
    assert!(text.contains("saved.txt"));
    assert!(text.contains("Ln 2, Col 5"), "cursor position comes back");
}

#[test]
fn run_in_terminal_shows_the_dock_and_types_the_command() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "run echo hi");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
    assert!(
        app.ws.active_tab().docks.terminal,
        "/run shows the terminal"
    );
    let text = screen(&mut app);
    assert!(text.contains("shell 1"), "the first shell was started");
    assert!(text.contains("echo hi"), "the command was typed into it");
}

#[test]
fn terminal_commands_reach_the_dock_while_it_is_hidden() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    assert!(!app.ws.active_tab().docks.terminal, "the dock is hidden");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "new build");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        !app.ws.active_tab().docks.terminal,
        "/new leaves the dock hidden"
    );
    assert!(status_text(&app).is_none(), "no unknown-command message");

    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    assert!(
        screen(&mut app).contains(" 1 build"),
        "the new session is there"
    );
}

#[test]
fn paste_goes_to_the_focused_terminal() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    app.handle_paste("pasted text");
    assert!(screen(&mut app).contains("pasted text"));
}

#[test]
fn esc_then_e_sends_esc_to_the_focused_pane() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "run echo before");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Menu));
    press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal), "the menu closed");
    assert!(status_text(&app).is_none());
}

#[test]
fn menu_context_keys_do_not_shadow_global_keys() {
    let global = [
        "/", "f", "g", "t", "a", "1", "h", "j", "k", "l", "s", "v", "e", "z", "w", "[", "]", "?",
        "q",
    ];
    use robotou_core::Pane;
    let editor = robotou_editor::EditorPane::new();
    let terminal = robotou_term::TerminalPane::new_detached();
    let git = robotou_git::GitPane::new_detached();
    let browser = robotou_browser::BrowserPane::new();
    let sql = robotou_sql::pane::SqlPane::new();
    for item in editor
        .menu()
        .into_iter()
        .chain(terminal.menu())
        .chain(git.menu())
        .chain(browser.menu())
        .chain(sql.menu())
    {
        assert!(
            !global.contains(&item.key.as_str()),
            "context key {} shadows a global key",
            item.key
        );
        assert!(
            item.key.len() == 1 && "bcdimnruxy".contains(&item.key),
            "key {}",
            item.key
        );
    }
}

#[test]
fn editor_menu_save_is_b() {
    let file = TempFile::new("menu.txt", "one\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
    assert_eq!(std::fs::read_to_string(&file.path).unwrap(), "Xone\n");
}

#[test]
fn terminal_menu_r_prefills_the_rename_command_line() {
    let mut app = App::new_default();
    app.execute("term.new", vec!["first".into()]).unwrap();
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
    match &app.mode {
        Mode::CmdLine(state) => assert_eq!(state.text(), "rename "),
        other => panic!("expected the command line, got {other:?}"),
    }
    type_text(&mut app, "logs");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(status_text(&app).is_none());
    assert!(
        screen(&mut app).contains(" 1 logs"),
        "the sub-tab was renamed"
    );
}

#[test]
fn editor_find_goto_and_replace_keys_reach_the_pane() {
    let file = TempFile::new("keys.txt", "alpha beta alpha\nthird\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    type_text(&mut app, "alpha");
    assert!(
        screen(&mut app).contains("1/2"),
        "Ctrl+F opens the bar and counts"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));

    press(&mut app, KeyCode::F(3), KeyModifiers::NONE);
    assert!(
        screen(&mut app).contains("Ln 1, Col 17"),
        "F3 selects the second match"
    );
    press(&mut app, KeyCode::F(3), KeyModifiers::SHIFT);
    assert!(
        screen(&mut app).contains("Ln 1, Col 6"),
        "Shift+F3 goes back to the first match"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
    type_text(&mut app, "2");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        screen(&mut app).contains("Ln 2, Col 1"),
        "Ctrl+G goes to line 2"
    );

    press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert!(
        screen(&mut app).contains("Replace:"),
        "Ctrl+R shows the replace row"
    );
}

#[test]
fn find_command_from_the_command_line_and_menu_key_i() {
    let file = TempFile::new("cmd.txt", "one two\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "find two");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        screen(&mut app).contains("1/1"),
        "/find runs and selects the match"
    );

    // Esc closes the bar, a second Esc drops the selected match, a third opens the menu.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
    assert!(screen(&mut app).contains("Find:"), "menu key i opens find");
}

/// A temp git repository with one commit, removed when dropped. Tests that use it return early
/// when there is no `git` program.
struct GitFixture {
    dir: PathBuf,
}

impl GitFixture {
    fn new(tag: &str) -> Option<GitFixture> {
        if !robotou_git::git_available() {
            eprintln!("skipped {tag}: no git program");
            return None;
        }
        let n = FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("robotou-app-git-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let fixture = GitFixture { dir };
        fixture.git(&["init", "-q"]);
        fixture.git(&["config", "user.name", "Test User"]);
        fixture.git(&["config", "user.email", "test@example.invalid"]);
        fixture.git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(fixture.dir.join("notes.txt"), "one\n").expect("file");
        fixture.git(&["add", "-A"]);
        fixture.git(&["commit", "-q", "-m", "start"]);
        Some(fixture)
    }

    fn git(&self, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed");
    }
}

impl Drop for GitFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn slash_commit_without_a_message_says_so() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "commit");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(status_text(&app), Some("commit message required"));
}

#[test]
fn ctrl_k_prefills_the_commit_command_line() {
    let mut app = App::new_default();
    app.execute("panel.toggle_git", Vec::new()).unwrap();
    press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
    match &app.mode {
        Mode::CmdLine(state) => assert_eq!(state.text(), "commit "),
        other => panic!("expected the command line, got {other:?}"),
    }
}

#[test]
fn diff_from_the_changes_list_opens_a_read_only_buffer() {
    let Some(repo) = GitFixture::new("diff") else {
        return;
    };
    std::fs::write(repo.dir.join("notes.txt"), "one\ntwo\n").expect("edit");
    let mut app = App::new_with_root(&repo.dir);
    app.panes.insert(
        app.docks.git,
        Box::new(robotou_git::GitPane::new(&repo.dir)),
    );
    app.execute("panel.toggle_git", Vec::new()).unwrap();
    app.execute("subtab.next", Vec::new()).unwrap();
    wait_for(&mut app, |app| screen(app).contains("Changes (1)"));
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| screen(app).contains("diff: notes.txt"));
    assert_eq!(active_name(&app), "code", "the diff opens in the code tab");

    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
    assert_eq!(status_text(&app), Some("read-only"));
    assert!(screen(&mut app).contains("+two"), "the diff text is shown");
}

/// Ticks the app until `done` holds, for up to ten seconds.
fn wait_for(app: &mut App, done: impl Fn(&mut App) -> bool) {
    for _ in 0..1000 {
        app.tick();
        if done(app) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the app did not reach the expected state in time");
}

// Mouse: clicks, drags, double clicks and the wheel, driven through a real render so that the
// hit map is the one the app builds while drawing.

/// Renders the app into a 100x30 buffer, which also refreshes the app's hit map.
fn draw(app: &mut App) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("test backend");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    terminal.backend().buffer().clone()
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn press_at(app: &mut App, column: u16, row: u16, at: Instant) {
    app.handle_mouse_at(
        mouse(MouseEventKind::Down(MouseButton::Left), column, row),
        at,
    );
}

fn click(app: &mut App, column: u16, row: u16) {
    press_at(app, column, row, Instant::now());
    app.handle_mouse_at(
        mouse(MouseEventKind::Up(MouseButton::Left), column, row),
        Instant::now(),
    );
}

/// The rectangle the hit map gives to `hit`. Panics when it is not on screen.
fn rect_of(app: &App, hit: &Hit) -> Rect {
    app.hitmap
        .entries
        .iter()
        .rev()
        .find(|(_, h)| h == hit)
        .map(|(rect, _)| *rect)
        .unwrap_or_else(|| panic!("{hit:?} is not on screen"))
}

/// The root split ratio of the active tab's centre layout.
fn root_ratio(app: &App) -> f32 {
    match app.ws.active_tab().layout {
        Layout::Split { ratio, .. } => ratio,
        Layout::Leaf { .. } => panic!("the centre is not split"),
    }
}

/// The text of the first row of `buf` that contains `needle`, as the cell where it starts.
fn find_text(buf: &Buffer, needle: &str) -> Option<(u16, u16)> {
    let area = buf.area;
    for y in 0..area.height {
        let line: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
        if let Some(byte) = line.find(needle) {
            return Some((line[..byte].chars().count() as u16, y));
        }
    }
    None
}

#[test]
fn clicking_a_tab_label_switches_tab() {
    let mut app = App::new_default();
    draw(&mut app);
    let sql = rect_of(&app, &Hit::Tab(1));
    click(&mut app, sql.x + 1, sql.y);
    assert_eq!(active_name(&app), "sql");
    // Hidden tabs have no label, so they cannot be clicked.
    assert!(!app.hitmap.entries.iter().any(|(_, h)| *h == Hit::Tab(4)));
}

#[test]
fn clicking_a_dock_toggle_focuses_then_hides_the_dock() {
    let mut app = App::new_default();
    draw(&mut app);
    let git = rect_of(&app, &Hit::DockToggle("git"));
    click(&mut app, git.x, git.y);
    assert_eq!(
        app.focus,
        Focus::Dock(DockKind::Git),
        "visible but not focused: focus it"
    );
    draw(&mut app);
    let git = rect_of(&app, &Hit::DockToggle("git"));
    click(&mut app, git.x, git.y);
    assert!(
        !app.ws.active_tab().docks.git,
        "focused: the click hides it"
    );
    assert_eq!(app.focus, Focus::Center);
}

#[test]
fn clicking_inside_a_pane_focuses_it() {
    let mut app = App::new_default();
    draw(&mut app);
    let files = app
        .pane_rects(app.screen)
        .into_iter()
        .find(|(id, _)| *id == app.docks.files)
        .map(|(_, rect)| rect)
        .expect("files pane");
    click(&mut app, files.x + 3, files.y + 3);
    assert_eq!(app.focus, Focus::Dock(DockKind::Files));
    // A press on the top border of a centre pane focuses it. (Its left border is under the
    // dock divider, where a press starts a drag instead.)
    let editor = app.ws.active_tab().focus;
    draw(&mut app);
    let centre = rect_of(&app, &Hit::Pane(editor));
    click(&mut app, centre.x + 5, centre.y);
    assert_eq!(
        app.focused_id(),
        editor,
        "the border still focuses the pane"
    );
}

#[test]
fn dragging_the_centre_divider_changes_the_ratio() {
    let mut app = App::new_default();
    app.run_command("pane.split_right", Vec::new());
    draw(&mut app);
    let divider = DividerId::Split {
        path: Vec::new(),
        dir: SplitDir::Right,
    };
    let boundary = rect_of(&app, &Hit::Divider(divider.clone()));
    let area = app
        .dividers(app.screen)
        .into_iter()
        .find(|(id, _, _)| *id == divider)
        .map(|(_, _, area)| area)
        .expect("the split's area");
    assert!((root_ratio(&app) - 0.5).abs() < 1e-6);

    let t = Instant::now();
    press_at(&mut app, boundary.x, boundary.y + 3, t);
    let target = area.x + area.width * 3 / 4;
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            target,
            boundary.y + 3,
        ),
        t,
    );
    let expected = f32::from(target - area.x) / f32::from(area.width);
    assert!(
        (root_ratio(&app) - expected).abs() < 1e-6,
        "ratio {}",
        root_ratio(&app)
    );
    app.handle_mouse_at(mouse(MouseEventKind::Up(MouseButton::Left), target, 0), t);
    assert_eq!(app.drag, None);
}

#[test]
fn dragging_the_left_dock_edge_changes_its_width() {
    let mut app = App::new_default();
    draw(&mut app);
    let edge = rect_of(&app, &Hit::Divider(DividerId::LeftWidth));
    assert_eq!(app.ws.docks.left_width, 28);
    let t = Instant::now();
    press_at(&mut app, edge.x, 5, t);
    app.handle_mouse_at(mouse(MouseEventKind::Drag(MouseButton::Left), 40, 5), t);
    assert_eq!(app.ws.docks.left_width, 40);
    // Dragging past the limit stops at it, as the keys do.
    app.handle_mouse_at(mouse(MouseEventKind::Drag(MouseButton::Left), 500, 5), t);
    assert_eq!(app.ws.docks.left_width, 120);
}

#[test]
fn dragging_the_files_git_divider_changes_the_left_column_split() {
    let mut app = App::new_default();
    draw(&mut app);
    let divider = rect_of(&app, &Hit::Divider(DividerId::LeftSplit));
    let column = app
        .dividers(app.screen)
        .iter()
        .find(|(id, _, _)| *id == DividerId::LeftSplit)
        .map(|(_, _, area)| *area)
        .expect("left column");
    let t = Instant::now();
    press_at(&mut app, column.x + 2, divider.y, t);
    let row = column.y + column.height / 4;
    app.handle_mouse_at(
        mouse(MouseEventKind::Drag(MouseButton::Left), column.x + 2, row),
        t,
    );
    let expected = f32::from(row - column.y) / f32::from(column.height);
    assert!((app.ws.docks.left_split - expected).abs() < 1e-6);
    draw(&mut app);
    let files = app
        .pane_rects(app.screen)
        .into_iter()
        .find(|(id, _)| *id == app.docks.files)
        .map(|(_, r)| r)
        .expect("files");
    assert_eq!(
        files.height,
        (f32::from(column.height) * app.ws.docks.left_split).round() as u16
    );
}

#[test]
fn double_click_on_a_divider_resets_it() {
    let mut app = App::new_default();
    app.run_command("pane.split_right", Vec::new());
    app.ws.docks.left_width = 40;
    draw(&mut app);
    let edge = rect_of(&app, &Hit::Divider(DividerId::LeftWidth));
    let split_id = DividerId::Split {
        path: Vec::new(),
        dir: SplitDir::Right,
    };
    let split = rect_of(&app, &Hit::Divider(split_id));

    let t = Instant::now();
    press_at(&mut app, split.x, split.y + 3, t);
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            split.x + 8,
            split.y + 3,
        ),
        t,
    );
    app.handle_mouse_at(
        mouse(MouseEventKind::Up(MouseButton::Left), split.x + 8, 0),
        t,
    );
    assert!(
        (root_ratio(&app) - 0.5).abs() > 0.05,
        "the drag moved the split"
    );

    // Two presses in the same cell within 400 ms are a double click; the second resets.
    press_at(&mut app, split.x, split.y + 3, t);
    press_at(
        &mut app,
        split.x,
        split.y + 3,
        t + Duration::from_millis(300),
    );
    app.handle_mouse_at(
        mouse(MouseEventKind::Up(MouseButton::Left), split.x, split.y + 3),
        t,
    );
    assert!((root_ratio(&app) - 0.5).abs() < 1e-6, "back to 50%");

    // The dock edge resets to its default width.
    press_at(&mut app, edge.x, 5, t);
    press_at(&mut app, edge.x, 5, t + Duration::from_millis(100));
    assert_eq!(app.ws.docks.left_width, 28);
}

#[test]
fn presses_further_apart_than_400_ms_are_not_a_double_click() {
    let mut app = App::new_default();
    draw(&mut app);
    let edge = rect_of(&app, &Hit::Divider(DividerId::LeftWidth));
    let t = Instant::now();
    app.ws.docks.left_width = 40;
    press_at(&mut app, edge.x, 5, t);
    press_at(&mut app, edge.x, 5, t + Duration::from_millis(401));
    assert_eq!(app.ws.docks.left_width, 40);
}

#[test]
fn scrolling_an_unfocused_files_pane_leaves_focus_alone() {
    let mut app = App::new_default();
    draw(&mut app);
    let files = app
        .pane_rects(app.screen)
        .into_iter()
        .find(|(id, _)| *id == app.docks.files)
        .map(|(_, rect)| rect)
        .expect("files pane");
    let before = app.panes[&app.docks.files].save_state();
    let focus = app.focus;
    app.handle_mouse_at(
        mouse(MouseEventKind::ScrollDown, files.x + 2, files.y + 2),
        Instant::now(),
    );
    assert_eq!(app.focus, focus, "the wheel does not move focus");
    let after = app.panes[&app.docks.files].save_state();
    assert_ne!(
        before["selected"], after["selected"],
        "the wheel reached the tree"
    );
}

#[test]
fn double_clicking_a_file_in_the_tree_opens_it() {
    // The fixture must outlive the test: the editor reads the file from disk.
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    let buf = draw(&mut app);
    let (x, y) = find_text(&buf, "README.md").expect("README.md in the tree");
    let t = Instant::now();
    press_at(&mut app, x + 1, y, t);
    assert_eq!(app.ws.active_tab().name, "code", "one click only selects");
    assert_ne!(app.focused_kind(), PaneKind::Editor);
    press_at(&mut app, x + 1, y, t + Duration::from_millis(150));
    assert_eq!(app.focused_kind(), PaneKind::Editor);
    assert!(
        screen(&mut app).contains("README.md ×"),
        "the file is open as a tab in the focused editor"
    );
}

#[test]
fn a_click_closes_the_menu_without_running_anything() {
    let mut app = App::new_default();
    draw(&mut app);
    app.mode = Mode::Menu;
    let focus = app.focus;
    click(&mut app, 50, 15);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.focus, focus);
}

// The web tab: a browser pane on a local fixture server. Nothing reaches the internet.

const FIXTURE_PAGE: &str = "<!doctype html><html><head><title>Fixture</title></head><body>\
<h1>Fixture page</h1>\
<p>Some text with a <a href=\"/docs\">link to the docs</a> and <a href=\"/about\">about</a>.</p>\
<ul><li>first item</li><li>second item</li></ul>\
<form action=\"/search\" method=\"get\"><input type=\"text\" name=\"q\">\
<input type=\"submit\" value=\"Search\"></form></body></html>";

/// A local server that serves the fixture page at `/` and search results at `/search`. Returns
/// its base URL, `http://127.0.0.1:<port>`.
fn fixture_server() -> String {
    robotou_browser::testing::install_test_agent();
    robotou_browser::testing::serve(|req| {
        if req.target == "/" {
            robotou_browser::testing::Reply::text(200, FIXTURE_PAGE)
        } else if req.target.starts_with("/search") {
            robotou_browser::testing::Reply::text(
                200,
                "<title>Results</title><p>results for rust</p>",
            )
        } else {
            robotou_browser::testing::Reply::text(404, "<title>Not found</title>")
        }
    })
}

#[test]
fn web_tab_shows_a_fixture_page() {
    let base = fixture_server();
    let mut app = App::new_default();
    app.execute("browser.open", vec![format!("{base}/")])
        .expect("browser.open");
    wait_for(&mut app, |app| screen(app).contains("Fixture page"));
    assert_eq!(app.ws.active_tab().name, "web");
    let port = base.rsplit(':').next().unwrap_or_default();
    let text = screen(&mut app).replace(&format!(":{port}"), ":PORT");
    insta::assert_snapshot!(text);
}

#[test]
fn slash_web_searches_with_the_configured_engine() {
    let base = fixture_server();
    let mut app = App::new_default();
    app.execute(
        "browser.configure",
        vec![format!("[browser]\nsearch_url = \"{base}/search?q={{}}\"")],
    )
    .expect("configure");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    type_text(&mut app, "web rust");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| screen(app).contains("results for rust"));
    assert!(screen(&mut app).contains("/search?q=rust"));
}

#[test]
fn browser_commands_switch_to_the_web_tab() {
    let base = fixture_server();
    let mut app = App::new_default();
    app.execute("tab.goto", vec!["code".into()])
        .expect("code tab");
    app.execute("browser.open", vec![format!("{base}/")])
        .expect("browser.open");
    assert_eq!(app.ws.active_tab().name, "web");
    wait_for(&mut app, |app| screen(app).contains("Fixture page"));
    assert!(app.execute("browser.nope", Vec::new()).is_err());
}

#[test]
fn browser_pane_title_is_browser() {
    let app = App::new_default();
    let pane = app
        .panes
        .values()
        .find(|pane| pane.kind() == PaneKind::Browser)
        .expect("browser pane");
    assert_eq!(pane.title(), "browser");
}

#[test]
fn ctrl_click_and_ctrl_enter_on_a_url_in_the_editor_open_it_in_the_browser() {
    robotou_browser::testing::install_test_agent();
    let base = robotou_browser::testing::serve(|_| {
        robotou_browser::testing::Reply::text(200, "<title>Opened</title><p>Opened page</p>")
    });
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    let file = fixture.root().join("links.md");
    std::fs::write(&file, format!("see {base}/x\nline two\nline three\n")).expect("file");
    app.open_file(file);
    screen(&mut app);
    let editor_rect = app
        .hitmap
        .entries
        .iter()
        .find_map(|(rect, hit)| match hit {
            Hit::Pane(id)
                if app
                    .panes
                    .get(id)
                    .is_some_and(|pane| pane.kind() == PaneKind::Editor) =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("the editor is on screen");
    // Inside the border, row 1 is the first line (row 0 is the tab strip); the gutter of a
    // three-line file is three cells, and column 8 of the text is inside the URL.
    let (column, row) = (editor_rect.x + 1 + 3 + 8, editor_rect.y + 2);
    let ctrl_down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::CONTROL,
    };
    app.handle_mouse_at(ctrl_down, Instant::now());
    wait_for(&mut app, |app| screen(app).contains("Opened page"));
    assert_eq!(app.ws.active_tab().name, "web");
    let browser = app
        .panes
        .values()
        .find(|pane| pane.kind() == PaneKind::Browser)
        .expect("browser pane");
    assert_eq!(
        browser.sub_tab_count(),
        2,
        "the URL opened in a new page tab"
    );

    // Ctrl+Enter with the cursor on a URL does the same; without one it says so.
    app.execute("tab.goto", vec!["code".into()])
        .expect("code tab");
    app.focus = Focus::Center;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert_eq!(
        app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("no URL under the cursor")
    );
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
    wait_for(&mut app, |app| {
        app.panes
            .values()
            .find(|pane| pane.kind() == PaneKind::Browser)
            .is_some_and(|pane| pane.sub_tab_count() == 3)
    });
}

// ---- SQL tab ----------------------------------------------------------------------------------

/// A temp folder for the SQL pane's connections file and data, removed when dropped.
struct SqlDir {
    dir: PathBuf,
}

impl SqlDir {
    fn new(tag: &str) -> SqlDir {
        let n = FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("robotou-app-sql-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).expect("temp dir");
        SqlDir { dir }
    }

    fn paths(&self) -> robotou_sql::pane::Paths {
        robotou_sql::pane::Paths {
            connections: Some(self.dir.join("connections.toml")),
            data_dir: Some(self.dir.join("data")),
        }
    }

    fn database(&self, name: &str, script: &str) -> PathBuf {
        let path = self.dir.join(name);
        rusqlite::Connection::open(&path)
            .and_then(|c| c.execute_batch(script))
            .expect("temp database");
        path
    }
}

impl Drop for SqlDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// An app whose SQL pane reads and writes only the folders of `dirs`.
fn app_with_sql(dirs: &SqlDir) -> App {
    let mut app = App::new_default();
    let id = app.sql_pane_id().expect("the sql tab has a pane");
    let pane = robotou_sql::pane::SqlPane::new()
        .with_paths(dirs.paths())
        .with_clock(robotou_sql::pane::Clock::Fixed(45_296));
    app.panes.insert(id, Box::new(pane));
    app
}

/// Ticks the app until the SQL pane has no statement running (or after five seconds).
fn pump_sql(app: &mut App) {
    let id = app.sql_pane_id().expect("sql pane");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.tick();
        let busy = app.panes.get(&id).is_some_and(|p| p.wants_esc());
        if !busy || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Renders the app at `width` by `height` cells as text.
fn screen_sized(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    format!("{}", terminal.backend())
}

#[test]
fn sql_connect_offers_save_and_with_save_adds_the_file_to_connections_toml() {
    let dirs = SqlDir::new("connect");
    let db = dirs.database("sales.db", "CREATE TABLE t (x);");
    let mut app = app_with_sql(&dirs);
    app.execute("sql.connect", vec![db.to_string_lossy().into_owned()])
        .unwrap();
    assert_eq!(app.ws.active_tab().name, "sql");
    assert_eq!(
        status_text(&app),
        Some("connected to sales · /connect --save keeps it")
    );
    assert!(!dirs.dir.join("connections.toml").exists());

    app.execute(
        "sql.connect",
        vec![db.to_string_lossy().into_owned(), "--save".into()],
    )
    .unwrap();
    assert_eq!(
        status_text(&app),
        Some("connected to sales, saved in connections.toml")
    );
    let file = robotou_sql::connections::load(&dirs.dir.join("connections.toml")).unwrap();
    assert_eq!(file.databases.len(), 1);
    assert_eq!(file.databases[0].name, "sales");
}

#[test]
fn demo_command_creates_the_database_in_the_data_folder_from_another_tab() {
    let dirs = SqlDir::new("demo");
    let mut app = app_with_sql(&dirs);
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    app.execute("sql.demo", Vec::new()).unwrap();
    assert_eq!(app.ws.active_tab().name, "sql");
    assert!(dirs.dir.join("data").join("robotou-demo.db").exists());
    assert_eq!(status_text(&app), Some("demo database connected as demo"));
}

#[test]
fn quit_with_an_open_transaction_asks_and_a_second_quit_rolls_back() {
    let dirs = SqlDir::new("quit");
    let db = dirs.database("app.db", "CREATE TABLE t (x);");
    let mut app = app_with_sql(&dirs);
    app.execute("sql.connect", vec![db.to_string_lossy().into_owned()])
        .unwrap();
    type_text(&mut app, "INSERT INTO t VALUES (1);");
    press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
    pump_sql(&mut app);

    press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert!(!app.quit, "the first quit only warns");
    assert_eq!(
        status_text(&app),
        Some("open transaction on app — commit or roll back first, or quit again to roll back")
    );

    press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert!(app.quit);
    let rows: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "rolled back");
}

#[test]
fn a_key_between_the_two_quits_cancels_the_quit_guard() {
    let dirs = SqlDir::new("cancel");
    let db = dirs.database("app.db", "CREATE TABLE t (x);");
    let mut app = app_with_sql(&dirs);
    app.execute("sql.connect", vec![db.to_string_lossy().into_owned()])
        .unwrap();
    type_text(&mut app, "INSERT INTO t VALUES (1);");
    press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
    pump_sql(&mut app);
    press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert!(!app.quit, "the guard was re-armed, not skipped");
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn sql_tab_with_the_demo_database_and_a_select_screen() {
    let dirs = SqlDir::new("snapshot");
    let mut app = app_with_sql(&dirs);
    app.execute("sql.demo", Vec::new()).unwrap();
    type_text(
        &mut app,
        "SELECT id, name, email FROM users ORDER BY id LIMIT 5;",
    );
    press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
    pump_sql(&mut app);
    // The schema loads on its own job, so wait for the tree as well.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut text = screen_sized(&mut app, 120, 32);
    while text.contains("reading schema") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        app.tick();
        text = screen_sized(&mut app, 120, 32);
    }
    insta::assert_snapshot!("sql_tab_demo_select", text);
}
