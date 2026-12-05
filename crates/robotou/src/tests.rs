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

/// Ticks the app until the go-to-file popup has its file list.
fn wait_for_goto_files(app: &mut App) {
    let start = Instant::now();
    while matches!(&app.mode, Mode::GotoFile(state) if state.is_loading()) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "file list did not arrive"
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Renders the app into a 100x30 test buffer and returns its text.
pub(crate) fn screen(app: &mut App) -> String {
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
    wait_for_goto_files(&mut app);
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
    wait_for_goto_files(&mut app);
    type_text(&mut app, "read");
    let text = screen(&mut app);
    assert!(text.contains("Go to file"));
    assert!(text.contains("README.md"));
    assert!(!text.contains("target"), "ignored paths are not listed");
}

#[test]
fn goto_file_opens_at_once_and_fills_in_the_list() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    // The popup is up before the listing; typing works meanwhile and filters what arrives.
    assert!(matches!(app.mode, Mode::GotoFile(_)));
    type_text(&mut app, "read");
    wait_for_goto_files(&mut app);
    let text = screen(&mut app);
    assert!(text.contains("Go to file"));
    assert!(!text.contains("loading"));
    assert!(text.contains("README.md"));
    if let Mode::GotoFile(state) = &app.mode {
        assert_eq!(state.query, "read");
    }
}

#[test]
fn closing_a_loading_goto_popup_lets_its_worker_finish() {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (finished, done) = std::sync::mpsc::channel::<()>();
    let mut state = crate::modes::GotoState::loading(move || {
        let _ = wait.recv();
        let _ = finished.send(());
        vec![std::path::PathBuf::from("late.rs")]
    });
    assert!(state.is_loading());
    assert!(!state.poll(), "nothing has arrived yet");
    // Closing the popup drops the receiver; the worker's late answer goes nowhere.
    drop(state);
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(10))
        .expect("the worker ran to the end");
}

#[test]
fn a_remote_session_is_refused_rather_than_opened_locally() {
    let app = App::new_default();
    let mut file = app.capture();
    assert!(crate::persist::check_openable(&file, "default").is_ok());
    file.target = robotou_core::WorkspaceTarget::Ssh {
        host: "dev".into(),
        root: "/srv/project".into(),
    };
    let err = crate::persist::check_openable(&file, "work").unwrap_err();
    assert!(err
        .to_string()
        .contains("session work is a remote workspace (ssh dev:/srv/project)"));
}

#[test]
fn save_without_a_new_name_refuses_while_saving_is_off() {
    // Test apps do not persist, like an app started over a remote session it could not open.
    let mut app = App::new_default();
    assert!(!app.persist);
    let err = app.execute("session.save", Vec::new()).unwrap_err();
    assert!(err.to_string().contains("not saving over session default"));
    let same = app
        .execute("session.save", vec!["default".into()])
        .unwrap_err();
    assert!(same.to_string().contains("not saving over"));
    assert!(app.execute("session.save", vec!["../bad".into()]).is_err());
    assert!(!app.persist, "a refused or invalid name leaves saving off");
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
    type_text(&mut app, "spl");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    insta::assert_snapshot!(screen(&mut app));
}

#[test]
fn alt_page_down_skips_hidden_tabs_when_wrapping() {
    let mut app = App::new_default();
    // Hide the web tab: paging steps over it.
    app.ws.tabs[2].hidden = true;
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "sql");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "otp", "web is hidden");
    for _ in 0..2 {
        press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    }
    assert_eq!(active_name(&app), "settings");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "code", "wraps after the last tab");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "sql");
    press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "code");
    press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
    assert_eq!(
        active_name(&app),
        "settings",
        "prev from code wraps to the last tab"
    );
}

#[test]
fn esc_opens_the_command_line_and_slash_there_the_menu() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::CmdLine(_)));
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Menu));
    // `/` after other text is just a character.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "open a/b");
    match &app.mode {
        Mode::CmdLine(state) => assert_eq!(state.text(), "open a/b"),
        other => panic!("expected the command line, got {other:?}"),
    }
}

#[test]
fn vsplit_command_adds_and_focuses_center_pane() {
    let mut app = App::new_default();
    let before = app.ws.active_tab().focus;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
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
    type_text(&mut app, "close");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let text = screen(&mut app);
    assert!(
        !text.contains("cmd_tab_b.txt"),
        "editor close closed the tab"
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
    app.ws.active_tab_mut().docks.git = true;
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

fn drawer(app: &App) -> &crate::modes::CmdLineState {
    match &app.mode {
        Mode::CmdLine(state) => state,
        other => panic!("no command drawer: {other:?}"),
    }
}

#[test]
fn the_drawer_lists_commands_by_category_and_a_pick_runs_on_the_second_enter() {
    let mut app = App::new_default();
    press(
        &mut app,
        KeyCode::Char('a'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    let all = drawer(&app).suggestions.len();
    assert_eq!(drawer(&app).category, 0);
    assert!(all > 50, "every action is listed: {all}");

    // PgDn moves through the categories; Session holds the split commands.
    let session = crate::drawer::names()
        .iter()
        .position(|n| *n == "Session")
        .unwrap();
    for _ in 0..session {
        press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
    }
    let st = drawer(&app);
    assert_eq!(st.category, session);
    assert!(st.suggestions.len() < all);
    assert!(st
        .suggestions
        .iter()
        .all(|s| crate::drawer::of(&s.id) == session));
    let at = st
        .suggestions
        .iter()
        .position(|s| s.id == "pane.split_right")
        .expect("split right is in Session");
    for _ in 0..at {
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    }

    // The first Enter only picks it; Esc drops the pick; Enter, Enter runs it.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(drawer(&app).armed.as_ref().unwrap().id, "pane.split_right");
    assert_eq!(
        app.ws.active_tab().layout.pane_ids().len(),
        1,
        "not run yet"
    );
    draw(&mut app);
    assert!(screen(&mut app).contains("Enter runs:"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        drawer(&app).armed.is_none(),
        "Esc drops the pick, the drawer stays"
    );
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
}

#[test]
fn a_part_of_a_name_is_picked_and_a_whole_one_runs_at_once() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "sessions");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal), "typed in full: runs");
    assert!(app.find_center_pane(&PaneKind::Sessions).is_some());

    app.execute("cmdline.open", Vec::new()).unwrap();
    type_text(&mut app, "spli");
    // Not a command yet: Enter takes the suggestion and waits.
    let panes = app.ws.active_tab().layout.pane_ids().len();
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let st = drawer(&app);
    assert_eq!(st.text(), "split");
    assert!(st.armed.is_some());
    assert_eq!(
        app.ws.active_tab().layout.pane_ids().len(),
        panes,
        "not run yet"
    );
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), panes + 1);

    // A category with no match says so; a click on a category shows it.
    app.execute("cmdline.open", Vec::new()).unwrap();
    press(&mut app, KeyCode::PageDown, KeyModifiers::NONE); // Editor
    type_text(&mut app, "qui");
    assert!(drawer(&app).suggestions.is_empty());
    draw(&mut app);
    assert!(screen(&mut app).contains("no Editor command matches"));
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    draw(&mut app);
    let sql = crate::drawer::names()
        .iter()
        .position(|n| *n == "SQL")
        .unwrap();
    let rect = app
        .drawer_targets
        .iter()
        .find(|(_, t)| *t == crate::drawer::Target::Category(sql))
        .map(|(r, _)| *r)
        .unwrap();
    click(&mut app, rect.x + 1, rect.y);
    assert_eq!(drawer(&app).category, sql);
    assert!(drawer(&app)
        .suggestions
        .iter()
        .all(|s| s.id.starts_with("sql.")));
}

#[test]
fn unknown_command_line_entry_reports_status() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "nope");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("unknown command: nope")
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
    type_text(&mut app, "term run echo hi");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
    assert!(
        app.ws.active_tab().docks.terminal,
        "term run shows the terminal"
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
    type_text(&mut app, "term new build");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        !app.ws.active_tab().docks.terminal,
        "term new leaves the dock hidden"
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
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "run echo before");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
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
    for item in editor
        .menu()
        .into_iter()
        .chain(terminal.menu())
        .chain(git.menu())
        .chain(browser.menu())
        .chain(crate::panes::sql::SqlPane::from_state(&serde_json::Value::Null).menu())
    {
        assert!(
            !global.contains(&item.key.as_str()),
            "context key {} shadows a global key",
            item.key
        );
        assert!(
            item.key.len() == 1 && "bcdimnopruxy".contains(&item.key),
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
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
    assert_eq!(std::fs::read_to_string(&file.path).unwrap(), "Xone\n");
}

#[test]
fn terminal_menu_r_prefills_the_rename_command_line() {
    let mut app = App::new_default();
    app.execute("term.new", vec!["first".into()]).unwrap();
    press(&mut app, KeyCode::F(12), KeyModifiers::ALT);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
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
    type_text(&mut app, "find two");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        screen(&mut app).contains("1/1"),
        "editor find runs and selects the match"
    );

    // Esc closes the bar, a second Esc drops the selected match, a third opens the command
    // line, where `/` opens the menu.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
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
fn git_commit_without_a_message_says_so() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "git commit");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(status_text(&app), Some("commit message required"));
    // `commit` alone is git's or SQL's: from the editor it is not guessed.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "commit");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        status_text(&app),
        Some("unknown command: commit — did you mean git commit or sql commit?")
    );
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

#[test]
fn alt_d_shows_the_files_unsaved_edits_and_changes_since_the_last_commit() {
    let Some(repo) = GitFixture::new("changes") else {
        return;
    };
    std::fs::write(repo.dir.join("notes.txt"), "one\ntwo\n").expect("edit");
    std::fs::write(repo.dir.join("other.txt"), "other\n").expect("new file");
    let mut app = App::new_with_root(&repo.dir);
    app.open_file(repo.dir.join("notes.txt"));
    app.execute("editor.insert_text", vec!["zero\n".into()])
        .unwrap();
    press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
    wait_for(&mut app, |app| screen(app).contains("changes: notes.txt"));
    let shown = screen(&mut app);
    assert!(shown.contains("+zero"), "the unsaved edit: {shown}");
    assert!(shown.contains("+two"), "the saved change: {shown}");
    assert!(!shown.contains("+other"), "only this file: {shown}");

    // Again, on the diff tab (no file): everything.
    press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT);
    wait_for(&mut app, |app| screen(app).contains("+other"));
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
    assert!(!app.hitmap.entries.iter().any(|(_, h)| *h == Hit::Tab(6)));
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
    app.ws.active_tab_mut().docks.git = true;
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

/// The rows of the screen as text.
fn screen_rows(app: &mut App) -> (Vec<String>, (u16, u16)) {
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("test backend");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    let backend = terminal.backend();
    let cursor = backend.cursor_position();
    let buffer = backend.buffer();
    let rows = (0..30)
        .map(|y| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();
    (rows, (cursor.x, cursor.y))
}

#[test]
fn the_command_bar_takes_several_lines_and_grows_upward() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "sql filter name = 'a'");
    press(&mut app, KeyCode::Enter, KeyModifiers::ALT);
    type_text(&mut app, "OR name = 'b'");
    press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    type_text(&mut app, "OR x");
    let Mode::CmdLine(state) = &app.mode else {
        panic!("still typing")
    };
    assert_eq!(state.text(), "sql filter name = 'a'\nOR name = 'b'\nOR x");
    let (rows, cursor) = screen_rows(&mut app);
    // The input row is 28, above the status bar.
    assert!(
        rows[26].ends_with("sql filter name = 'a'"),
        "{:?}",
        &rows[25..]
    );
    assert_eq!(rows[27].trim(), "OR name = 'b'");
    assert!(rows[28].trim_start().starts_with("OR x"), "{}", rows[28]);
    assert_eq!(cursor.1, 28);

    // Up moves within the lines, then browses the history from the first.
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    press(&mut app, KeyCode::Home, KeyModifiers::NONE);
    let Mode::CmdLine(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.cursor, 22, "start of the second line");
    let (_, cursor) = screen_rows(&mut app);
    assert_eq!(cursor.1, 27);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    // A long line wraps; the bar never takes more than a third of the screen.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, &"word ".repeat(400));
    let (rows, cursor) = screen_rows(&mut app);
    assert_eq!(cursor.1, 28);
    assert!(rows[19].contains("word"), "{}", rows[19]);
    assert!(
        !rows[18].contains("word word"),
        "ten rows at most: {}",
        rows[18]
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    // A pasted text keeps its lines; the history keeps the whole entry.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.handle_paste("nosuch one\r\ntwo");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(app.history().last().unwrap(), "nosuch one\ntwo");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    let Mode::CmdLine(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.text(), "nosuch one\ntwo");
}

#[test]
fn a_message_too_long_for_the_status_line_shows_in_full_above_it() {
    let mut app = App::new_default();
    app.notify("first line of the answer\nsecond line\nthird");
    let (rows, _) = screen_rows(&mut app);
    // Above the input row (28); the status bar (29) has it on one line.
    assert_eq!(rows[25].trim(), "first line of the answer");
    assert_eq!(rows[26].trim(), "second line");
    assert_eq!(rows[27].trim(), "third");
    assert!(
        rows[29].contains("first line of the answer ⏎ second line"),
        "{}",
        rows[29]
    );
    // A short message stays on the status bar alone.
    app.notify("saved");
    let (rows, _) = screen_rows(&mut app);
    assert!(!rows[27].contains("saved") && rows[29].contains("saved"));
}

#[test]
fn arrows_choose_a_suggestion_and_enter_takes_it() {
    let mut app = App::new_default();
    let state = |app: &App| match &app.mode {
        Mode::CmdLine(st) => (st.text(), st.selected, st.suggestions.clone()),
        other => panic!("no command line: {other:?}"),
    };
    // An earlier line, so Up could browse the history.
    app.execute("cmdline.open", Vec::new()).unwrap();
    type_text(&mut app, "nosuch earlier");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

    app.execute("cmdline.open", Vec::new()).unwrap();
    type_text(&mut app, "sess");
    let (_, selected, suggestions) = state(&app);
    assert!(suggestions.len() >= 2, "{suggestions:?}");
    assert_eq!(selected, 0);
    // Down moves the highlight; the line stays as typed. Up from the first wraps to the last.
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(state(&app).0, "sess");
    assert_eq!(state(&app).1, 1);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(state(&app).1, suggestions.len() - 1, "wraps around");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    // Enter takes the chosen one instead of running the line.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let (text, _, _) = state(&app);
    assert!(
        text.trim_end() == suggestions[1].line,
        "{text:?} is not {:?}",
        suggestions[1].line
    );

    // With nothing suggested, Up still browses the history.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.execute("cmdline.open", Vec::new()).unwrap();
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(state(&app).0, "nosuch earlier");
}

#[test]
fn the_command_bar_offers_the_tab_s_commands_first_and_keeps_a_history_per_tab() {
    let mut app = App::new_default();
    let open = |app: &mut App| {
        press(app, KeyCode::Esc, KeyModifiers::NONE);
    };
    // Every candidate, in order; the bar shows the first few as they are typed.
    let completions = |app: &mut App, typed: &str| app.completion_candidates(typed);

    // The focused pane's actions come first, without its name; then one-word commands; then
    // other panes' full names.
    app.execute("tab.goto", vec!["sql".into()]).unwrap();
    let names = completions(&mut app, "s");
    assert_eq!(&names[..3], ["save", "sort", "structure"], "{names:?}");
    assert!(names.contains(&"split".to_string()), "{names:?}");
    assert!(names.contains(&"session save".to_string()), "{names:?}");
    assert!(
        !names.contains(&"sql save".to_string()),
        "no doubles: {names:?}"
    );
    assert!(app.palette_items("")[0].id.0.starts_with("sql."));
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    let names = completions(&mut app, "s");
    assert_eq!(&names[..2], ["save", "signature"], "{names:?}");
    assert!(names.contains(&"sql save".to_string()), "{names:?}");
    // After a pane's name, its actions.
    let names = completions(&mut app, "sql ro");
    assert_eq!(names, ["sql rollback", "sql rows"]);
    assert!(!app.palette_items("")[0].id.0.starts_with("sql."));

    // Each tab browses its own lines.
    open(&mut app);
    type_text(&mut app, "nosuch code-line");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    app.execute("tab.goto", vec!["sql".into()]).unwrap();
    open(&mut app);
    type_text(&mut app, "nosuch sql-line");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    open(&mut app);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    let Mode::CmdLine(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.text(), "nosuch sql-line", "only this tab's");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    open(&mut app);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    let Mode::CmdLine(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.text(), "nosuch code-line");
}

#[test]
fn clicking_a_hint_does_what_its_key_does() {
    use crate::hintbar::HintAction;
    let target = |app: &App, wanted: &HintAction| {
        app.hint_targets
            .iter()
            .find(|(_, action)| action == wanted)
            .map(|(rect, _)| *rect)
            .unwrap_or_else(|| panic!("no hint for {wanted:?}"))
    };
    let mut app = App::new_default();
    draw(&mut app);
    // The space before a hint is not part of it.
    let (first, _) = app.hint_targets[0].clone();
    click(&mut app, first.x - 1, first.y);
    assert!(
        matches!(app.mode, Mode::Normal),
        "a click beside a hint does nothing"
    );
    let menu = target(&app, &HintAction::Command("menu.open"));
    click(&mut app, menu.x + 1, menu.y);
    assert!(matches!(app.mode, Mode::Menu));

    // In the menu, the hint to leave it is a key: Esc.
    draw(&mut app);
    let back = target(
        &app,
        &HintAction::Keys(vec![KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)]),
    );
    click(&mut app, back.x, back.y);
    assert!(matches!(app.mode, Mode::Normal));

    draw(&mut app);
    let palette = target(&app, &HintAction::Command("palette.open"));
    click(&mut app, palette.x + palette.width - 1, palette.y);
    assert!(matches!(app.mode, Mode::CmdLine(_)));
}

fn right_click(app: &mut App, column: u16, row: u16) {
    app.handle_mouse_at(
        mouse(MouseEventKind::Down(MouseButton::Right), column, row),
        Instant::now(),
    );
}

#[test]
fn right_click_opens_the_pane_menu_at_the_pointer_and_its_letters_run_entries() {
    let mut app = App::new_default();
    app.execute("subtab.new", Vec::new()).unwrap();
    type_text(&mut app, "hello world");
    draw(&mut app);
    let pane = rect_of(&app, &Hit::Pane(app.focused_id()));
    let at = (pane.x + 4, pane.y + 4);
    right_click(&mut app, at.0, at.1);
    let Mode::Context(menu) = &app.mode else {
        panic!("no menu: {:?}", app.mode);
    };
    assert_eq!(menu.at, at);
    let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(&labels[..4], ["cut", "copy", "paste", "select all"]);
    let shown = screen(&mut app);
    assert!(shown.contains("select all") && shown.contains("all actions…"));

    // `a` selects all; typing then replaces it.
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    type_text(&mut app, "replaced");
    let shown = screen(&mut app);
    assert!(shown.contains("replaced") && !shown.contains("hello world"));

    // Esc closes it, and so does a click elsewhere.
    right_click(&mut app, at.0, at.1);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    right_click(&mut app, at.0, at.1);
    click(&mut app, 0, 0);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn the_last_entry_opens_the_palette_and_shift_f10_opens_the_menu() {
    let mut app = App::new_default();
    app.execute("subtab.new", Vec::new()).unwrap();
    draw(&mut app);
    press(&mut app, KeyCode::F(10), KeyModifiers::SHIFT);
    let Mode::Context(menu) = &app.mode else {
        panic!("Shift+F10 opened no menu: {:?}", app.mode);
    };
    let area = menu.area(app.screen);
    // The palette entry is the last row inside the border.
    click(&mut app, area.x + 2, area.bottom() - 2);
    assert!(matches!(app.mode, Mode::CmdLine(_)));
}

#[test]
fn the_terminal_menu_starts_with_copy_and_paste() {
    let mut app = App::new_default();
    app.execute("panel.toggle_terminal", Vec::new()).unwrap();
    draw(&mut app);
    let pane = rect_of(&app, &Hit::Pane(app.focused_id()));
    right_click(&mut app, pane.x + 3, pane.y + 3);
    let Mode::Context(menu) = &app.mode else {
        panic!("no menu: {:?}", app.mode);
    };
    let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(&labels[..2], ["copy selection", "paste"]);
}

#[test]
fn no_one_word_command_is_also_a_pane_action() {
    use robotou_core::PaneKind;
    let app = App::new_default();
    let scopes: Vec<&str> = [
        PaneKind::Editor,
        PaneKind::Files,
        PaneKind::Git,
        PaneKind::Terminal,
        PaneKind::Agent,
        PaneKind::Problems,
        PaneKind::Usages,
        PaneKind::Browser,
        PaneKind::Sql,
        PaneKind::Settings,
        PaneKind::Debug,
    ]
    .iter()
    .filter_map(PaneKind::scope)
    .collect();
    assert_eq!(app.registry.clashes(&scopes), vec![]);
}

#[test]
fn another_panes_action_is_not_guessed_and_the_full_names_are_suggested() {
    let mut app = App::new_default();
    app.focus = Focus::Center;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "run make");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let (message, _) = app.status.clone().expect("a status message");
    assert_eq!(
        message,
        "unknown command: run — did you mean term run or sql run?"
    );
}

/// The labels of the suggestions shown for what is typed so far, and the signature.
fn suggestions(app: &App) -> (Vec<String>, Option<String>) {
    let Mode::CmdLine(state) = &app.mode else {
        panic!("command line open")
    };
    (
        state.suggestions.iter().map(|s| s.label.clone()).collect(),
        state.signature.clone(),
    )
}

fn bar_text(app: &App) -> String {
    let Mode::CmdLine(state) = &app.mode else {
        panic!("command line open")
    };
    state.text()
}

#[test]
fn the_command_bar_suggests_as_you_type_and_tab_takes_the_suggestion() {
    let mut app = App::new_default();
    app.focus = Focus::Center;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "spl");
    let (names, _) = suggestions(&app);
    assert_eq!(names, ["split"], "shown without pressing Tab");
    let Mode::CmdLine(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.ghost().as_deref(), Some("it"), "the rest, dimmed");
    let shown = screen(&mut app);
    assert!(shown.contains("Split"), "titles are shown:\n{shown}");
    // Right takes the dimmed rest.
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), "split");

    // Several suggestions: Tab takes the highlighted one, then moves on; Shift+Tab goes back.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "git ");
    let (names, _) = suggestions(&app);
    assert_eq!(names, ["git commit", "git push"]);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), "git commit");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), "git push");
    press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(bar_text(&app), "git commit");

    // A single suggestion is taken with a space when the command takes arguments, and the
    // arguments are shown.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "session l");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), "session load ");
    let (_, signature) = suggestions(&app);
    assert_eq!(
        signature.as_deref(),
        Some("session load <session>  Load session")
    );
    assert!(screen(&mut app).contains("session load <session>"));
}

#[test]
fn the_command_bar_completes_tab_names_and_project_files() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.focus = Focus::Center;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut app, "tab s");
    let (names, _) = suggestions(&app);
    assert_eq!(names, ["sql", "settings"]);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), "tab sql");

    // The files arrive from a worker thread; the list fills in when they do.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "open main.r");
    let start = Instant::now();
    while suggestions(&app).0.is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10), "no files");
        app.tick();
        std::thread::sleep(Duration::from_millis(20));
    }
    let (names, signature) = suggestions(&app);
    assert_eq!(names[0], "src/main.rs", "{names:?}");
    assert_eq!(signature.as_deref(), Some("open <path>  Open file"));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), "open src/main.rs");
}

#[test]
fn terminal_keep_running_setting_is_read_and_checked() {
    use crate::persist::terminal_keep_running;
    assert_eq!(terminal_keep_running(""), Ok(None));
    assert_eq!(
        terminal_keep_running("[terminal]\nkeep_running = false\n"),
        Ok(Some(false))
    );
    assert!(terminal_keep_running("[terminal]\nkeep_running = 1\n").is_err());
}

#[test]
fn files_icons_setting_is_read_and_checked() {
    use crate::persist::files_icons;
    assert_eq!(files_icons(""), Ok(None));
    assert_eq!(files_icons("[files]\nicons = false\n"), Ok(Some(false)));
    assert!(files_icons("[files]\nicons = \"no\"\n").is_err());
}

#[test]
fn alt_o_opens_the_workspace_picker_and_open_folder_asks_for_one() {
    let root = TempFile::new("a.txt", "");
    let mut app = App::new_with_root(&root.dir);
    press(&mut app, KeyCode::Char('o'), KeyModifiers::ALT);
    let Mode::Workspaces(state) = &app.mode else {
        panic!("no picker: {:?}", app.mode.label());
    };
    let labels: Vec<String> = state.choices.iter().map(|c| c.label()).collect();
    assert_eq!(labels[0], "🗀 Open folder…");
    assert_eq!(labels[1], "⇄ Connect to host…");
    assert!(
        labels.iter().any(|l| l.contains(" (open)  ")),
        "the open workspace is listed: {labels:?}"
    );
    let text = screen(&mut app);
    assert!(text.contains("Open a workspace"), "{text}");
    // Enter on the first row: the command line, ready for a folder next to this one.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let Mode::CmdLine(line) = &app.mode else {
        panic!("no command line");
    };
    let text: String = line.text.iter().collect();
    assert!(text.starts_with("workspace open "), "{text}");
    assert!(text.ends_with('/'), "{text}");
}

#[test]
fn workspace_open_switches_to_the_folders_own_session() {
    let here = TempFile::new("a.txt", "");
    let there = TempFile::new("b.txt", "");
    let mut app = App::new_with_root(&here.dir);
    app.execute(
        "workspace.open",
        vec![here.dir.to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(
        app.switch_to.is_none(),
        "the open folder is not opened again"
    );
    assert!(status_text(&app).unwrap_or_default().ends_with("is open"));

    app.execute(
        "workspace.open",
        vec![there.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(app.switch_to.is_none(), "a file is not a folder");

    app.execute(
        "workspace.open",
        vec![there.dir.to_string_lossy().into_owned()],
    )
    .unwrap();
    let to = app.switch_to.clone().expect("switches");
    let folder = std::fs::canonicalize(&there.dir).unwrap();
    assert_eq!(
        to.session,
        crate::workspaces::session_for_folder(to.folder.as_deref().unwrap())
    );
    assert_eq!(std::fs::canonicalize(to.folder.unwrap()).unwrap(), folder);
    assert!(app.quit, "the main loop starts the folder");
}

#[test]
fn the_menu_at_the_left_of_the_tab_bar_has_the_workspace_entries() {
    let mut app = App::new_default();
    screen(&mut app);
    let menu = rect_of(&app, &Hit::MainMenu);
    click(&mut app, menu.x + 1, menu.y);
    let Mode::Context(open) = &app.mode else {
        panic!("no menu");
    };
    let commands: Vec<&str> = open.items.iter().map(|i| i.command.as_str()).collect();
    assert!(commands.contains(&"workspace.open_prompt"), "{commands:?}");
    assert!(commands.contains(&"workspace.pick"), "{commands:?}");
    assert!(commands.contains(&"remote.open"), "{commands:?}");
    assert!(
        !commands.contains(&"remote.close"),
        "no remote workspace to close"
    );
    // Every entry is a command the app runs.
    for command in &commands {
        if *command == "app.quit" {
            continue;
        }
        let mut other = App::new_default();
        other
            .execute(command, Vec::new())
            .unwrap_or_else(|e| panic!("{command}: {e}"));
    }
    // `r` picks the recent workspaces.
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Workspaces(_)));
}

#[test]
fn the_welcome_pages_start_actions_are_clickable() {
    let mut app = App::new_default();
    let text = screen(&mut app);
    assert!(text.contains("Recent workspaces…"), "{text}");
    let editor = app.focused_id();
    let inner = app.pane_inner(editor).expect("editor on screen");
    // The row of "Recent workspaces…".
    let row = robotou_editor::WELCOME_ACTIONS[2].0;
    click(&mut app, inner.x + 4, inner.y + row);
    assert!(
        matches!(app.mode, Mode::Workspaces(_)),
        "{:?}",
        app.mode.label()
    );
}

#[test]
fn workspace_open_completes_folders_on_the_command_line() {
    let root = TempFile::new("a.txt", "");
    std::fs::create_dir(root.dir.join("nested-folder")).unwrap();
    let mut app = App::new_default();
    let base = root.dir.to_string_lossy().replace('\\', "/");
    app.execute(
        "cmdline.prefill",
        vec![format!("workspace open {base}/nes")],
    )
    .unwrap();
    let Mode::CmdLine(line) = &app.mode else {
        panic!("no command line");
    };
    assert!(
        line.suggestions
            .iter()
            .any(|s| s.label == format!("{base}/nested-folder/")),
        "{:?}",
        line.suggestions
    );
}

#[test]
fn mail_is_a_top_tab_and_mail_lock_works_from_any_tab() {
    let mut app = App::new_default();
    app.execute("mail.open", Vec::new()).unwrap();
    assert_eq!(active_name(&app), "mail");
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Mail);
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    app.execute("mail.lock", Vec::new()).unwrap();
}

#[test]
fn otp_is_a_top_tab_and_otp_lock_works_from_any_tab() {
    let mut app = App::new_default();
    app.execute("otp.open", Vec::new()).unwrap();
    assert_eq!(active_name(&app), "otp");
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Otp);
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    app.execute("otp.lock", Vec::new()).unwrap();
}

#[test]
fn u_in_the_files_panel_uploads_the_file_typed_on_the_command_line() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let source = outside.path().join("data.csv");
    std::fs::write(&source, "a,b\n").unwrap();
    let mut app = App::new_default();
    let mut files = robotou_files::FilesPane::new(project.path());
    assert!(files.wait_idle(Duration::from_secs(10)));
    app.panes.insert(app.docks.files, Box::new(files));
    press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Files));
    press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
    match &app.mode {
        Mode::CmdLine(state) => assert_eq!(state.text(), "upload "),
        other => panic!("expected the command line, got {other:?}"),
    }
    type_text(&mut app, &source.display().to_string());
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let uploaded = project.path().join("data.csv");
    let start = Instant::now();
    while !status_text(&app).is_some_and(|s| s.starts_with("uploaded")) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            status_text(&app)
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(std::fs::read_to_string(&uploaded).unwrap(), "a,b\n");
}
