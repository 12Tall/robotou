//! App-level tests: rendered screens (snapshots) and key sequences. Nothing here touches the
//! real data directory; `App::new_default` has persistence switched off.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::Terminal;
use robotou_core::keymap::Keymap;
use robotou_core::session::{load_session, save_session};
use robotou_core::{Ctx, DividerId, Hit, Layout, Pane, PaneKind, SplitDir};

use crate::app::{App, BoxArea, DockKind, Focus, Launcher};
use crate::modes::Mode;
use crate::ui;

static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct FocusRecorder(Arc<Mutex<Vec<String>>>);

impl Pane for FocusRecorder {
    fn kind(&self) -> PaneKind {
        PaneKind::Terminal
    }

    fn title(&self) -> String {
        "terminal".into()
    }

    fn render(
        &mut self,
        _area: Rect,
        _buf: &mut Buffer,
        focused: bool,
        _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.0
            .lock()
            .unwrap()
            .push(format!("render:{}", if focused { "on" } else { "off" }));
    }

    fn run_command(&mut self, id: &str, args: &[String], _ctx: &mut Ctx) -> bool {
        if id == "term.assistance_focus" {
            self.0.lock().unwrap().push(args.join(" "));
            true
        } else {
            false
        }
    }
}

fn focus_recorder_app() -> (App, Arc<Mutex<Vec<String>>>) {
    let mut app = App::new_default();
    let events = Arc::new(Mutex::new(Vec::new()));
    app.panes.insert(
        app.docks.terminal,
        Box::new(FocusRecorder(Arc::clone(&events))),
    );
    (app, events)
}

#[test]
fn focus_pane_notifies_terminal_assistance_immediately() {
    let (mut app, events) = focus_recorder_app();
    app.ws.active_tab_mut().docks.terminal = true;
    app.focus_pane(app.docks.terminal);
    app.focus_pane(app.ws.active_tab().focus);
    assert_eq!(&*events.lock().unwrap(), &["on", "off"]);
}

#[test]
fn toggle_dock_notifies_terminal_assistance_immediately() {
    let (mut app, events) = focus_recorder_app();
    app.ws.active_tab_mut().docks.terminal = false;
    app.toggle_dock(DockKind::Terminal);
    app.toggle_dock(DockKind::Terminal);
    assert_eq!(&*events.lock().unwrap(), &["on", "off"]);
}

#[test]
fn hide_all_docks_notifies_terminal_assistance_immediately() {
    let (mut app, events) = focus_recorder_app();
    app.ws.active_tab_mut().docks.terminal = true;
    app.focus_pane(app.docks.terminal);
    events.lock().unwrap().clear();
    app.execute("panel.hide_all", Vec::new()).unwrap();
    assert_eq!(&*events.lock().unwrap(), &["off"]);
}

#[test]
fn panel_hide_terminal_notifies_assistance_immediately() {
    let (mut app, events) = focus_recorder_app();
    app.ws.active_tab_mut().docks.terminal = true;
    app.focus_pane(app.docks.terminal);
    events.lock().unwrap().clear();
    app.execute("panel.hide_terminal", Vec::new()).unwrap();
    assert_eq!(&*events.lock().unwrap(), &["off"]);
}

#[test]
fn app_focus_loss_notifies_terminal_assistance_immediately() {
    let (mut app, events) = focus_recorder_app();
    app.ws.active_tab_mut().docks.terminal = true;
    app.focus_pane(app.docks.terminal);
    events.lock().unwrap().clear();
    app.set_application_focused(false);
    assert_eq!(&*events.lock().unwrap(), &["off"]);
}

#[test]
fn render_cannot_refocus_a_pane_while_the_application_is_unfocused() {
    let (mut app, events) = focus_recorder_app();
    app.ws.active_tab_mut().docks.terminal = true;
    app.focus_pane(app.docks.terminal);
    app.set_application_focused(false);
    events.lock().unwrap().clear();

    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event == "render:off"));

    events.lock().unwrap().clear();
    app.set_application_focused(true);
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event == "render:on"));
}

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

/// Re-run a test that exercises persisted sessions with an isolated data directory.
/// Unit tests must not depend on, lock or write the user's real robotou sessions.
fn rerun_with_isolated_home(test: &str) -> bool {
    const CHILD: &str = "ROBOTOU_ISOLATED_HOME_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let home = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(test)
        .args(["--exact", "--nocapture"])
        .env(CHILD, "1")
        .env(robotou_core::config::HOME_ENV, home.path())
        .status()
        .unwrap();
    assert!(status.success(), "isolated test {test} ended {status}");
    true
}

/// Ticks the app until the palette has the project's files.
fn wait_for_goto_files(app: &mut App) {
    let start = Instant::now();
    while app.palette_files.as_ref().is_some_and(|f| f.is_loading()) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "file list did not arrive"
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The open palette.
fn palette(app: &App) -> &crate::palette::PaletteState {
    match &app.mode {
        Mode::Palette(state) => state,
        other => panic!("no palette: {other:?}"),
    }
}

/// The labels of the palette's rows.
fn palette_labels(app: &App) -> Vec<String> {
    palette(app).rows.iter().map(|r| r.label.clone()).collect()
}

/// Opens the palette on actions (`>`), as Alt+A does.
fn open_actions(app: &mut App) {
    app.execute("palette.open", Vec::new()).unwrap();
}

/// Renders the app into a 100x30 test buffer and returns its text.
pub(crate) fn screen(app: &mut App) -> String {
    screen_sized(app, 100, 30)
}

pub(crate) fn assert_build_snapshot(name: &str, value: String) {
    let name = if cfg!(feature = "mail") {
        name.to_string()
    } else {
        format!("{name}_no_mail")
    };
    insta::assert_snapshot!(name, value);
}

fn screen_sized(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    format!("{}", terminal.backend())
}

fn app_with_center(pane: Box<dyn robotou_core::Pane>) -> (App, robotou_core::PaneId) {
    let mut app = App::new_default();
    let id = app.focused_id();
    app.panes.insert(id, pane);
    (app, id)
}

/// Renders the app into a `width`x30 test buffer and returns its text.
fn screen_at(app: &mut App, width: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, 30)).expect("test backend");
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
    open_actions(&mut app);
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
fn a_binary_file_opens_as_a_text_preview() {
    let file = TempFile::new("bin.dat", "");
    std::fs::write(&file.path, [0xffu8, 0xfe, 0x00]).unwrap();
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    assert_eq!(app.focused_kind(), PaneKind::Editor);
    assert!(app.panes[&app.focused_id()].preview_selection().is_some());
    wait_for(&mut app, |app| screen(app).contains("00000000"));
}

/// An open file changed on disk (the tree's watch said so, M8-3b) is read again when nothing is
/// unsaved; robotou's own save changes nothing; with unsaved changes it is left alone and said
/// once.
#[test]
fn an_open_file_follows_the_disk_unless_it_has_unsaved_changes() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    let file = fixture.root().join("README.md");
    app.open_file(file.clone());
    let text = |app: &App| {
        app.panes
            .values()
            .find_map(|p| p.open_file_text(&file))
            .unwrap()
    };
    let changed = |app: &mut App| {
        app.execute("files.changed", vec![file.to_string_lossy().into_owned()])
            .unwrap();
    };
    assert_eq!(text(&app), "# project\n");
    changed(&mut app);
    assert_eq!(text(&app), "# project\n", "nothing changed");

    std::fs::write(&file, "# changed outside\n").unwrap();
    changed(&mut app);
    assert_eq!(text(&app), "# changed outside\n");

    app.execute("editor.insert_text", vec!["mine ".into()])
        .unwrap();
    std::fs::write(&file, "# again outside\n").unwrap();
    changed(&mut app);
    assert_eq!(
        text(&app),
        "mine # changed outside\n",
        "unsaved text is kept"
    );
    assert!(screen(&mut app).contains("changed on disk; you have unsaved changes"));
    // "*": anything may have changed; the open file is looked at too, and still kept.
    app.execute("files.changed", vec!["*".into()]).unwrap();
    assert_eq!(text(&app), "mine # changed outside\n");
}

#[test]
fn only_a_commit_or_checkout_inside_git_refreshes_the_git_panel() {
    use std::path::Path;
    assert!(crate::app::moves_git(Path::new("/p/src/main.rs")));
    assert!(crate::app::moves_git(Path::new("/p/.git/HEAD")));
    assert!(crate::app::moves_git(Path::new("/p/.git/refs/heads/main")));
    assert!(!crate::app::moves_git(Path::new("/p/.git/index")));
    assert!(!crate::app::moves_git(Path::new("/p/.git/objects/ab/cdef")));
}

#[test]
fn goto_file_filters_and_opens_the_match() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    wait_for_goto_files(&mut app);
    assert_eq!(palette(&app).text(), "", "searches everything");
    type_text(&mut app, "main");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(active_name(&app), "code");
    assert!(screen(&mut app).contains("main.rs"));
    // The file is remembered and comes first next time.
    app.execute("goto.file", Vec::new()).unwrap();
    let first = &palette(&app).rows[0];
    assert_eq!(first.group, crate::palette::Group::Recent);
    assert_eq!(first.label, "main.rs");
}

fn wait_for_picker(app: &mut App) {
    let start = Instant::now();
    while palette(app).loading {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "path listing timed out"
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn picker_review_handles_hidden_overflow_and_preserves_filter_and_selection() {
    let root = tempfile::tempdir().unwrap();
    for n in 0..16 {
        std::fs::write(root.path().join(format!("笔记 {n:02}.txt")), "kept").unwrap();
    }
    let mut app = App::new_with_root(root.path());
    app.execute("file.open_prompt", vec![]).unwrap();
    wait_for_picker(&mut app);
    for _ in 0..16 {
        press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    }
    type_text(&mut app, "15");
    wait_for_picker(&mut app);
    let original = (
        palette(&app).text(),
        palette(&app).cursor,
        palette(&app).selected,
    );
    assert_eq!(palette(&app).hidden_marks(), 15);
    draw(&mut app);
    let button = crate::palette_view::review_button(app.palette_targets.0, palette(&app));
    click(&mut app, button.x + 1, button.y);
    assert_eq!(palette(&app).review_index(), Some(15));
    draw_sized(&mut app, 48, 13);
    assert!(app.palette_scrollbar.is_some());
    assert_eq!(app.palette_targets.1.last().unwrap().1, 15);
    press(&mut app, KeyCode::Home, KeyModifiers::NONE);
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    draw_sized(&mut app, 48, 13);
    let rect = app.palette_targets.1[0].0;
    click(&mut app, rect.x + 2, rect.y);
    assert_eq!(palette(&app).marked_len(), 14);
    press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(palette(&app).marked_paths()[0].ends_with("01.txt"));
    app.paste_in_palette("ignore");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        (
            palette(&app).text(),
            palette(&app).cursor,
            palette(&app).selected
        ),
        original
    );
    assert_eq!(palette(&app).marked_len(), 15);
    assert_eq!(palette(&app).hidden_marks(), 14);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    press(&mut app, KeyCode::Home, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let pane = &app.panes[&app.focused_id()];
    assert_eq!(pane.sub_tab_count(), 15);
    assert!(pane.location().unwrap().0.ends_with("笔记 01.txt"));
    let removed = root.path().join("笔记 00.txt");
    assert!(pane.open_file_text(&removed).is_none());
    assert_eq!(std::fs::read_to_string(removed).unwrap(), "kept");
}

#[test]
fn picker_review_adds_to_agent_atomically_and_preserves_the_draft() {
    let root = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.png"] {
        std::fs::write(root.path().join(name), "sample").unwrap();
    }
    let mut app = App::new_with_root(root.path());
    app.execute("agent.prefill", vec!["keep my text".into()])
        .unwrap();
    app.execute("file.open_prompt", vec![]).unwrap();
    wait_for_picker(&mut app);
    for _ in 0..3 {
        press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    }
    type_text(&mut app, "c.png");
    wait_for_picker(&mut app);
    assert_eq!(palette(&app).hidden_marks(), 2);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    std::fs::remove_file(root.path().join("b.txt")).unwrap();
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    assert_eq!(palette(&app).review_index(), Some(1));
    assert_eq!(
        palette(&app).review_message(),
        Some("File missing. Restore it or remove it from the selection.")
    );
    assert_eq!(palette(&app).marked_len(), 3);
    assert!(!screen_sized(&mut app, 150, 40).contains("@file a.txt"));
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    assert!(palette(&app).review_message().is_none());
    draw_sized(&mut app, 150, 40);
    let (button, _, _) = crate::palette_view::review::buttons(app.palette_targets.0)
        .into_iter()
        .find(|(_, _, key)| key.code == KeyCode::Char('a'))
        .unwrap();
    click(&mut app, button.x + 1, button.y);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    let shown = screen_sized(&mut app, 150, 40);
    for text in ["keep my text", "@file a.txt", "@image c.png"] {
        assert!(shown.contains(text), "{shown}");
    }
    assert!(!shown.contains("@file b.txt"));
    assert!(app
        .panes
        .values()
        .all(|pane| pane.open_file_text(&root.path().join("a.txt")).is_none()));
}

#[test]
fn agent_file_versions_cancel_restores_review_and_blocks_repeats_and_tiny_screens() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("draft.txt");
    std::fs::write(&path, "saved").unwrap();
    let mut app = App::new_with_root(root.path());
    app.open_file(path.clone());
    type_text(&mut app, "local");
    app.execute("file.open_prompt", vec![]).unwrap();
    wait_for_picker(&mut app);
    press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    draw_sized(&mut app, 80, 24);
    let mut held = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
    held.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
    app.handle_key(held);
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Confirm(_)));
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(palette(&app).review_index(), Some(0));
    assert_eq!(palette(&app).marked_len(), 1);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    draw_sized(&mut app, 9, 6);
    press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Confirm(_)));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(palette(&app).marked_len(), 1);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    let dialog = draw_sized(&mut app, 46, 16);
    let (x, y) = (0..16)
        .find_map(|y| {
            let line: String = (0..46).map(|x| dialog[(x, y)].symbol()).collect();
            line.find("E Editor text").map(|x| (x as u16, y))
        })
        .expect("narrow layout exposes editor button");
    click(&mut app, x + 1, y);
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    assert!(screen_sized(&mut app, 150, 40).contains("@editor draft.txt"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "saved");
}

#[test]
fn empty_picker_review_does_not_run_input_or_repeat_delete() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("only.txt"), "kept").unwrap();
    let mut app = App::new_with_root(root.path());
    app.execute("file.open_prompt", vec![]).unwrap();
    wait_for_picker(&mut app);
    press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    let mut held = KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE);
    held.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
    app.handle_palette_key(held);
    assert_eq!(palette(&app).marked_len(), 1);
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    assert_eq!(palette(&app).marked_len(), 0);
    for (w, h) in [
        (1, 1),
        (3, 6),
        (9, 9),
        (32, 10),
        (71, 12),
        (72, 12),
        (100, 30),
    ] {
        draw_sized(&mut app, w, h);
    }
    press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    assert_eq!(palette(&app).marked_len(), 1);
    assert_eq!(palette(&app).review_index(), None);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(palette(&app).marked_len(), 0);
}

#[test]
fn open_picker_mouse_range_crosses_folders_only_by_navigation() {
    let root = tempfile::tempdir().unwrap();
    let docs = root.path().join("Design notes");
    std::fs::create_dir(&docs).unwrap();
    for path in [
        root.path().join("first.txt"),
        docs.join("first.txt"),
        docs.join("second.txt"),
        docs.join("未选.txt"),
    ] {
        std::fs::write(path, "test").unwrap();
    }
    let mut app = App::new_with_root(root.path());
    app.execute("file.open_prompt", vec![]).unwrap();
    wait_for_picker(&mut app);
    let hit = |app: &mut App, i: usize, mods: KeyModifiers, dx: u16| {
        draw(app);
        let (r, _) = app
            .palette_targets
            .1
            .iter()
            .find(|(_, index)| *index == i)
            .unwrap();
        let mut ev = mouse(MouseEventKind::Down(MouseButton::Left), r.x + dx, r.y);
        ev.modifiers = mods;
        app.handle_mouse_at(ev, Instant::now());
    };
    hit(&mut app, 1, KeyModifiers::NONE, 2);
    assert_eq!(palette(&app).marked_len(), 1);
    hit(&mut app, 0, KeyModifiers::NONE, 6);
    wait_for_picker(&mut app);
    assert_eq!(palette(&app).hidden_marks(), 1);
    hit(&mut app, 0, KeyModifiers::CONTROL, 7);
    hit(&mut app, 1, KeyModifiers::SHIFT, 7);
    assert_eq!(palette(&app).marked_len(), 3);
    draw_sized(&mut app, 52, 14);
    assert_eq!(palette(&app).hidden_marks(), 1);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let pane = &app.panes[&app.focused_id()];
    assert_eq!(pane.sub_tab_count(), 3);
    assert!(pane
        .open_file_text(&root.path().join("first.txt"))
        .is_some());
    assert!(pane.open_file_text(&docs.join("first.txt")).is_some());
    assert!(pane.open_file_text(&docs.join("未选.txt")).is_none());
}

#[test]
fn open_picker_marks_survive_filter_and_tab_but_escape_clears_before_close() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("folder")).unwrap();
    for f in ["alpha space.md", "beta.md", "gamma.md"] {
        std::fs::write(tmp.path().join(f), "").unwrap();
    }
    let mut app = App::new_with_root(tmp.path());
    app.execute("file.open_prompt", vec![]).unwrap();
    wait_for_picker(&mut app);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
    assert_eq!(palette(&app).marked_len(), 1);
    press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
    assert_eq!(palette(&app).marked_len(), 2);
    type_text(&mut app, "gam");
    wait_for_picker(&mut app);
    assert_eq!(palette(&app).hidden_marks(), 2);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    wait_for_picker(&mut app);
    assert_eq!(palette(&app).marked_len(), 2);
    let typed = palette(&app).text();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(palette(&app).marked_len(), 0);
    assert_eq!(palette(&app).text(), typed);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn palette_file_marks_survive_filtering_open_in_order_and_clear_before_close() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    wait_for_goto_files(&mut app);
    type_text(&mut app, "m");
    let files: Vec<usize> = palette(&app)
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            matches!(row.action, crate::palette::Action::File(_)).then_some(index)
        })
        .collect();
    assert!(files.len() >= 2, "{:?}", palette_labels(&app));
    if let Mode::Palette(state) = &mut app.mode {
        state.selected = files[0];
    }
    press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    assert_eq!(palette(&app).marked_len(), 1);
    press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
    assert!(
        palette(&app).marked_len() >= 2,
        "Shift+Down extends over files"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Palette(_)), "marks clear first");
    assert_eq!(palette(&app).marked_len(), 0);

    let readme = palette(&app)
        .rows
        .iter()
        .position(|row| row.label == "README.md")
        .expect("README row");
    if let Mode::Palette(state) = &mut app.mode {
        state.selected = readme;
    }
    press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "main");
    assert_eq!(
        palette(&app).marked_len(),
        1,
        "the hidden path stays marked"
    );
    press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    assert_eq!(palette(&app).marked_len(), 2);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    let pane = &app.panes[&app.focused_id()];
    assert_eq!(pane.sub_tab_count(), 2);
    assert_eq!(
        pane.location().unwrap().0,
        fixture.root().join("src/main.rs"),
        "the selected row is opened last and active"
    );
}

#[test]
fn palette_enter_with_marks_does_not_open_the_unmarked_selected_file() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    wait_for_goto_files(&mut app);
    let readme = palette(&app)
        .rows
        .iter()
        .position(|row| row.label == "README.md")
        .expect("README row");
    if let Mode::Palette(state) = &mut app.mode {
        state.selected = readme;
    }
    press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "main");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

    let pane = &app.panes[&app.focused_id()];
    assert_eq!(pane.sub_tab_count(), 1);
    assert_eq!(pane.location().unwrap().0, fixture.root().join("README.md"));
}

#[test]
fn upload_palette_marks_several_files_and_still_takes_one_typed_path() {
    let fixture = Fixture::new();
    let sources = tempfile::tempdir().unwrap();
    for (name, text) in [
        ("one.txt", "one"),
        ("two.txt", "two"),
        ("three.txt", "three"),
    ] {
        std::fs::write(sources.path().join(name), text).unwrap();
    }
    let mut app = App::new_with_root(&fixture.root());
    let prefix = format!(
        ">files upload {}{}",
        sources.path().display(),
        std::path::MAIN_SEPARATOR
    );
    app.open_palette(&prefix);
    let start = Instant::now();
    loop {
        app.tick();
        if palette(&app).rows.len() == 3 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    press(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    assert_eq!(palette(&app).marked_len(), 2);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let start = Instant::now();
    while !(fixture.root().join("one.txt").exists() && fixture.root().join("three.txt").exists()) {
        app.tick();
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        !fixture.root().join("two.txt").exists(),
        "the selected unmarked file was not uploaded"
    );

    let single = sources.path().join("two.txt");
    let mut single_app = App::new_with_root(&fixture.root());
    single_app.open_palette(&format!(">files upload {}", single.display()));
    press(&mut single_app, KeyCode::Enter, KeyModifiers::NONE);
    let start = Instant::now();
    while !fixture.root().join("two.txt").exists() {
        single_app.tick();
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn goto_file_popup_renders_matches() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    wait_for_goto_files(&mut app);
    type_text(&mut app, "read");
    let text = screen(&mut app);
    assert!(text.contains("Search everywhere"), "{text}");
    assert!(text.contains("README.md"));
    assert!(!text.contains("target"), "ignored paths are not listed");
}

#[test]
fn goto_file_opens_at_once_and_fills_in_the_list() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.execute("goto.file", Vec::new()).unwrap();
    // The palette is up before the listing; typing works meanwhile and filters what arrives.
    assert!(matches!(app.mode, Mode::Palette(_)));
    type_text(&mut app, "read");
    wait_for_goto_files(&mut app);
    let text = screen(&mut app);
    assert!(text.contains("README.md"), "{text}");
    assert_eq!(palette(&app).text(), "read");
}

#[test]
fn closing_a_loading_goto_popup_lets_its_worker_finish() {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (finished, done) = std::sync::mpsc::channel::<()>();
    let mut state = crate::modes::FileListing::loading(move || {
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
    assert!(app
        .execute("session.save", vec!["folder-reserved".into()])
        .is_err());
    assert!(app
        .execute("session.save", vec!["FOLDER-reserved".into()])
        .is_err());
    assert!(!app.persist, "a refused or invalid name leaves saving off");
}

#[test]
fn session_commands_validate_names_and_confirm_deletion() {
    let mut app = App::new_default();
    assert!(app
        .execute("session.new", vec!["folder-reserved".into()])
        .is_err());
    assert!(app
        .execute(
            "session.rename",
            vec!["default".into(), "../invalid".into()]
        )
        .is_err());
    let active = app
        .execute("session.delete", vec!["default".into()])
        .unwrap_err();
    assert!(active.to_string().contains("cannot be deleted"));

    app.session_before_host = Some("parked".into());
    let parked = app
        .execute("session.delete", vec!["parked".into()])
        .unwrap_err();
    assert!(parked.to_string().contains("cannot be deleted"));

    app.execute("session.delete", vec!["another".into()])
        .unwrap();
    assert!(crate::confirm::asked(&app).contains("Delete session another?"));
}

#[test]
fn paste_inserts_into_the_focused_editor() {
    let mut app = App::new_default();
    app.execute("subtab.new", Vec::new()).unwrap();
    app.handle_paste("pasted line");
    assert!(screen(&mut app).contains("pasted line"));
}

#[test]
fn quit_with_unsaved_files_asks_and_the_same_key_again_quits() {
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
    app.handle_key(KeyEvent::new_with_kind(
        KeyCode::Char('q'),
        KeyModifiers::ALT,
        ratatui::crossterm::event::KeyEventKind::Repeat,
    ));
    assert!(!app.quit);
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Quit robotou?")
            && asked.contains("unsaved.txt")
            && asked.contains("Quit anyway"),
        "{asked}"
    );
    press(&mut app, KeyCode::Char('q'), KeyModifiers::ALT);
    assert!(app.quit);
}

#[test]
fn quitting_from_the_command_line_asks_in_the_box_too() {
    let file = TempFile::new("typed_quit.txt", "x\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('!'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::ALT);
    type_text(&mut app, "quit");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(!app.quit);
    assert!(crate::confirm::asked(&app).contains("typed_quit.txt"));
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(app.quit);
}

/// A job shows in the status line with how far it is, a click there lists the jobs, and one
/// that can stop is stopped from the list; it goes once its holder ends it.
#[test]
fn a_job_shows_in_the_status_line_and_the_list_until_it_ends() {
    let mut app = App::new_default();
    let job = robotou_core::jobs::Job::cancellable("copying big.iso");
    job.phase("sending");
    job.progress(
        512 * 1024,
        Some(2 * 1024 * 1024),
        robotou_core::jobs::Unit::Bytes,
    );
    app.add_job(job.watch());
    let shown = screen(&mut app);
    assert!(
        shown.contains("25% copying big.iso · sending · 512.0 KB of 2.0 MB"),
        "{shown}"
    );

    let at = app
        .status_targets
        .iter()
        .find(|(_, item)| *item == crate::statusbar::StatusItem::Jobs)
        .map(|(r, _)| *r)
        .expect("the jobs item");
    click(&mut app, at.x + 1, at.y);
    assert!(matches!(app.mode, Mode::Jobs(_)));
    let listed = screen(&mut app);
    assert!(
        listed.contains("Jobs") && listed.contains("▕███"),
        "{listed}"
    );
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    assert!(job.cancelled());
    assert!(screen(&mut app).contains("stopping"));

    // One that cannot stop says so.
    let other = robotou_core::jobs::Job::new("installing");
    app.add_job(other.watch());
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    assert!(status_text(&app)
        .unwrap_or_default()
        .contains("cannot be stopped"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(screen(&mut app).contains("+1 more"));

    drop(job);
    drop(other);
    app.tick();
    assert!(app.job_views().is_empty());
    assert!(!screen(&mut app).contains("copying big.iso"));
}

fn fake_release() -> crate::update::Release {
    crate::update::Release {
        commit: "2995bae40f652e0048fa9a17781598df6c9ea744".into(),
        asset: "robotou-x86_64-unknown-linux-musl.tar.gz".into(),
        url: "https://github.com/12Tall/robotou/releases/download/v0.1.0/x".into(),
        sha256: "a".repeat(64),
        date: Some("2026-12-10".into()),
    }
}

static UPDATE_INSTALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Help › Check for updates shows the newest build, its date and what changed; "Update now"
/// installs it as a job, and Cancel leaves everything as it was.
#[test]
fn checking_for_updates_shows_what_changed_and_updates_when_agreed() {
    let mut app = App::new_default();
    app.updates.built = Some("6c6ce1b42dd239a454a29d512182babeb33f5660");
    app.updates.find = || {
        Ok(crate::update::Available {
            release: fake_release(),
            changes: Some(crate::update::Changes {
                titles: vec![
                    "Long work shows its progress (#278)".into(),
                    "One confirm box asks before risky actions (#277)".into(),
                ],
                total: 2,
            }),
        })
    };
    app.updates.install = |release, progress| {
        assert_eq!(release.short(), "2995bae");
        progress.progress(1, Some(2), robotou_core::jobs::Unit::Bytes);
        UPDATE_INSTALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };
    let wait_for = |app: &mut App, done: &dyn Fn(&App) -> bool| {
        let until = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < until, "timed out");
            app.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    app.execute("app.update", Vec::new()).unwrap();
    wait_for(&mut app, &|app| matches!(app.mode, Mode::Confirm(_)));
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Update robotou?")
            && asked.contains("2995bae, published 2026-12-10")
            && asked.contains("2 change(s)")
            && asked.contains("• Long work shows its progress (#278)")
            && asked.contains("Update now"),
        "{asked}"
    );
    // Cancel (chosen at first) installs nothing.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(UPDATE_INSTALLS.load(std::sync::atomic::Ordering::SeqCst), 0);

    app.execute("app.update", Vec::new()).unwrap();
    wait_for(&mut app, &|app| matches!(app.mode, Mode::Confirm(_)));
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    wait_for(&mut app, &|app| {
        status_text(app).is_some_and(|s| s.contains("robotou was updated to 2995bae"))
    });
    assert_eq!(UPDATE_INSTALLS.load(std::sync::atomic::Ordering::SeqCst), 1);
    wait_for(&mut app, &|app| app.job_views().is_empty());

    // A local build is told what is newest, and never replaced from here.
    app.updates.built = None;
    app.execute("app.update", Vec::new()).unwrap();
    wait_for(&mut app, &|app| {
        status_text(app).is_some_and(|s| s.contains("built locally"))
    });
    assert!(matches!(app.mode, Mode::Normal));

    // A failed check says why.
    app.updates.find = || Err("cannot reach GitHub".into());
    app.execute("app.update", Vec::new()).unwrap();
    wait_for(&mut app, &|app| {
        status_text(app)
            .is_some_and(|s| s.contains("cannot check for updates: cannot reach GitHub"))
    });
}

/// After an update, what changed shows once in a box with one button, which only closes it.
#[test]
fn what_is_new_shows_once_after_an_update() {
    let mut app = App::new_default();
    let (tx, rx) = std::sync::mpsc::channel();
    app.updates.whats_new = Some(rx);
    tx.send((
        "6c6ce1b42dd239a454a29d512182babeb33f5660".to_string(),
        crate::update::Changes {
            titles: vec!["Long work shows its progress (#278)".into()],
            total: 1,
        },
    ))
    .unwrap();
    app.tick();
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("What's new in robotou")
            && asked.contains("Updated from 6c6ce1b")
            && asked.contains("• Long work shows its progress (#278)")
            && asked.contains("Close"),
        "{asked}"
    );
    let shown = screen(&mut app);
    assert!(!shown.contains("Cancel"), "{shown}");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
}

/// `git history` opens the history box over the screen, the top row keeps its four launchers,
/// and Esc closes the box.
#[test]
fn git_history_opens_a_box_that_esc_closes() {
    let mut app = App::new_default();
    app.execute("git.history", Vec::new()).unwrap();
    assert_eq!(app.modal, Some(Launcher::History));
    let shown = screen(&mut app);
    assert!(shown.contains("Git history"), "{shown}");
    assert!(
        !shown.lines().next().unwrap_or_default().contains("⎇"),
        "{shown}"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, None);
    // Again: the same box, read again.
    let first = app.boxes[&Launcher::History].layout.pane_ids();
    app.execute("git.history", Vec::new()).unwrap();
    assert_eq!(app.modal, Some(Launcher::History));
    assert_eq!(app.boxes[&Launcher::History].layout.pane_ids(), first);
    // Made for another repository, it is made again for this workspace's.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    let id = first[0];
    app.panes.insert(
        id,
        crate::panes::make_pane(
            &robotou_core::PaneKind::GitHistory,
            &serde_json::json!({ "root": "/somewhere/else" }),
        ),
    );
    app.execute("git.history", Vec::new()).unwrap();
    let again = app.boxes[&Launcher::History].layout.pane_ids();
    assert_ne!(again, first);
    assert!(!app.panes.contains_key(&id));
}

#[test]
fn the_confirm_box_screen() {
    let file = TempFile::new("confirm_snapshot.txt", "x\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('!'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('q'), KeyModifiers::ALT);
    assert_build_snapshot("the_confirm_box_screen", screen(&mut app));
}

#[test]
fn the_confirm_box_says_what_it_asks() {
    let file = TempFile::new("shown.txt", "x\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('!'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('q'), KeyModifiers::ALT);
    let shown = screen(&mut app);
    for text in [
        "Quit robotou?",
        "quitting loses them",
        "shown.txt",
        "Cancel",
        "Quit anyway",
        "CONFIRM",
    ] {
        assert!(shown.contains(text), "{text}:\n{shown}");
    }
    // ← → choose the button; Enter presses it.
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    assert!(!app.quit);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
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

/// The default app with three more tabs, as an older session may have them (robotou starts with
/// the code tab only): notes, logs and extra, without panels.
pub(crate) fn app_with_user_tabs() -> App {
    let mut app = App::new_default();
    for name in ["notes", "logs", "extra"] {
        let id = app.ws.alloc_pane_id();
        let mut tab = robotou_core::Tab::new(name, id);
        tab.docks = robotou_core::DockVisibility {
            files: false,
            git: false,
            db: false,
            mail: false,
            terminal: false,
            agent: false,
        };
        app.ws.tabs.push(tab);
        app.panes.insert(
            id,
            crate::panes::make_pane(&PaneKind::Editor, &serde_json::Value::Null),
        );
    }
    app
}

#[test]
fn default_screen() {
    let mut app = App::new_default();
    assert_build_snapshot("default_screen", screen(&mut app));
}

#[test]
fn welcome_mascot_is_coloured_and_visible_on_a_narrow_screen() {
    let mut app = App::new_default();
    let wide = draw_sized(&mut app, 100, 30);
    assert!((0..wide.area.height).any(|y| {
        (0..wide.area.width).any(|x| {
            let cell = &wide[(x, y)];
            cell.symbol() == "o" && cell.fg == ratatui::style::Color::Yellow
        })
    }));

    let narrow = draw_sized(&mut app, 60, 20);
    let has_hat = (0..narrow.area.height).any(|y| {
        let row = (0..narrow.area.width)
            .map(|x| narrow[(x, y)].symbol())
            .collect::<String>();
        row.contains("( o-o )")
    });
    assert!(has_hat);
}

#[test]
fn palette_open_screen() {
    let mut app = App::new_default();
    open_actions(&mut app);
    assert_build_snapshot("palette_open_screen", screen(&mut app));
}

#[test]
fn palette_after_tab_completion_screen() {
    let mut app = App::new_default();
    open_actions(&mut app);
    type_text(&mut app, "session lo");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_build_snapshot("palette_after_tab_completion_screen", screen(&mut app));
}

#[test]
fn alt_page_down_skips_hidden_tabs_when_wrapping() {
    let mut app = app_with_user_tabs();
    // Hide the notes tab: paging steps over it.
    app.ws.tabs[1].hidden = true;
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "logs", "notes is hidden");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "extra");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "code", "wraps after the last tab");
    press(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "logs");
    press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
    assert_eq!(active_name(&app), "code");
    press(&mut app, KeyCode::PageUp, KeyModifiers::ALT);
    assert_eq!(
        active_name(&app),
        "extra",
        "prev from code wraps to the last tab"
    );
}

#[test]
fn esc_goes_to_the_pane_and_opens_nothing() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    // The palette is a key away; Esc closes it.
    press(&mut app, KeyCode::Char('a'), KeyModifiers::ALT);
    assert_eq!(palette(&app).text(), ">");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn vsplit_command_adds_and_focuses_center_pane() {
    let mut app = App::new_default();
    let before = app.ws.active_tab().focus;
    open_actions(&mut app);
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
fn ctrl_f4_on_a_dirty_tab_asks_and_closes_only_when_agreed() {
    let a = TempFile::new("dirty_f4_a.txt", "a\n");
    let b = TempFile::new("dirty_f4_b.txt", "b\n");
    let mut app = App::new_default();
    app.execute("editor.open", vec![a.path.to_string_lossy().into_owned()])
        .unwrap();
    app.execute("editor.open", vec![b.path.to_string_lossy().into_owned()])
        .unwrap();
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);

    press(&mut app, KeyCode::F(4), KeyModifiers::CONTROL);
    assert_eq!(app.panes[&app.focused_id()].sub_tab_count(), 2);
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Close dirty_f4_b.txt without saving?") && asked.contains("dirty_f4_b.txt"),
        "{asked}"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(
        app.panes[&app.focused_id()]
            .open_file_text(&b.path)
            .as_deref(),
        Some("xyb\n"),
        "cancelled: the tab and its text stay, and keys go to it again"
    );

    press(&mut app, KeyCode::F(4), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(app.panes[&app.focused_id()].sub_tab_count(), 1);
    assert_eq!(
        app.panes[&app.focused_id()]
            .open_file_text(&a.path)
            .as_deref(),
        Some("a\n")
    );
    assert!(app.panes[&app.focused_id()]
        .open_file_text(&b.path)
        .is_none());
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
    open_actions(&mut app);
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
    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
    assert!(app.ws.active_tab().docks.terminal);

    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    assert!(!app.ws.active_tab().docks.terminal);
    assert_eq!(app.focus, Focus::Center);

    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    assert!(app.ws.active_tab().docks.terminal);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
}

#[test]
fn agent_settings_button_opens_provider_configuration_and_returns_to_agent() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('0'), KeyModifiers::ALT);
    let id = app.focused_id();
    let tools = app.panes[&id].toolbar();
    let index = tools
        .iter()
        .position(|t| t.command == "settings.agent")
        .unwrap();
    draw_sized(&mut app, 140, 40);
    let area = rect_of(&app, &Hit::Tool(id, index));
    let (x, y) = (area.x, area.y);
    click(&mut app, x, y);
    assert_eq!(app.modal, Some(Launcher::Settings));
    assert!(screen_sized(&mut app, 140, 40).contains("Set up an agent provider"));
    press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.focused_id(), id);
}

#[test]
fn alt_digits_are_jetbrains_tool_windows_and_ctrl_shift_f12_hides_them_all() {
    let mut app = App::new_default();
    // Alt+9 shows and focuses git; again (focused) hides it.
    press(&mut app, KeyCode::Char('9'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Git));
    assert!(app.ws.active_tab().docks.git);
    press(&mut app, KeyCode::Char('9'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Center);
    assert!(!app.ws.active_tab().docks.git);
    // Alt+0 is the agent; Alt+2 opens and then closes the Sessions pane.
    press(&mut app, KeyCode::Char('0'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
    assert_eq!(app.modal, Some(Launcher::Sessions));
    assert_eq!(app.focus, Focus::Modal);
    assert_eq!(app.focused_kind(), PaneKind::Sessions);
    press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
    assert_eq!(app.modal, None);
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    assert!(app.find_center_pane(&PaneKind::Sessions).is_none());
    // Ctrl+Shift+F12 hides every panel, and brings back the same ones.
    let shown: Vec<DockKind> = DockKind::ALL
        .into_iter()
        .filter(|k| k.visible(app.ws.active_tab()))
        .collect();
    assert!(shown.contains(&DockKind::Agent), "{shown:?}");
    let hide_all = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    press(&mut app, KeyCode::F(12), hide_all);
    assert!(DockKind::ALL
        .iter()
        .all(|k| !k.visible(app.ws.active_tab())));
    assert_eq!(app.focus, Focus::Center);
    press(&mut app, KeyCode::F(12), hide_all);
    let back: Vec<DockKind> = DockKind::ALL
        .into_iter()
        .filter(|k| k.visible(app.ws.active_tab()))
        .collect();
    assert_eq!(back, shown);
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
    let mut app = app_with_user_tabs();
    app.execute("tab.next", Vec::new()).unwrap();
    assert!(!app.ws.active_tab().docks.files);
    app.execute("tab.prev", Vec::new()).unwrap();
    assert!(app.ws.active_tab().docks.files);
}

#[test]
fn the_palette_lists_every_action_with_its_key_and_one_enter_runs_it() {
    let mut app = App::new_default();
    open_actions(&mut app);
    let all = palette(&app).rows.len();
    assert!(all > 50, "every action is listed: {all}");
    let split = palette(&app)
        .rows
        .iter()
        .find(|r| r.label == "Split right")
        .expect("split right is listed")
        .clone();
    assert_eq!(split.key, "Ctrl+Alt+\\");
    type_text(&mut app, "split right");
    assert_eq!(palette(&app).rows[0].label, "Split right");
    draw(&mut app);
    let text = screen(&mut app);
    assert!(text.contains("Actions"), "{text}");
    assert!(text.contains("Split right"), "{text}");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
    // What was run comes first next time.
    open_actions(&mut app);
    assert_eq!(palette(&app).rows[0].label, "Split right");
    assert_eq!(palette(&app).rows[0].group, crate::palette::Group::Recent);
}

#[test]
fn usage_explains_how_to_push_when_shift_is_not_reported() {
    let usage = include_str!("../../../docs/usage.md");
    assert!(usage
        .contains("If Shift is not reported, open the palette, type `git push`, then press Enter"));
}

#[test]
fn the_vscode_palette_does_not_show_ctrl_k_for_commit_in_the_editor() {
    let mut app = App::new_default();
    app.keymap = Keymap::vscode();
    open_actions(&mut app);
    let commit = palette(&app)
        .rows
        .iter()
        .find(|row| row.label == "Git commit")
        .expect("git commit is listed");
    assert!(commit.key.is_empty(), "the editor uses Ctrl+K for hover");
}

#[test]
fn a_typed_name_runs_and_a_command_with_arguments_asks_for_them() {
    let mut app = App::new_default();
    open_actions(&mut app);
    type_text(&mut app, "sessions");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal), "typed in full: runs");
    assert_eq!(app.modal, Some(Launcher::Sessions));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, None);

    // A command that needs an argument is filled in and asks for it; Enter then runs it.
    open_actions(&mut app);
    type_text(&mut app, "session load");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">session load ");
    assert_eq!(
        palette(&app).signature.as_deref(),
        Some("session load <session>  Load session")
    );

    // A whole command line after `>` runs as typed.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, ">split");
    let panes = app.ws.active_tab().layout.pane_ids().len();
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), panes + 1);

    // `?` lists the prefixes; Enter on one puts it in the box.
    open_actions(&mut app);
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "?");
    let labels = palette_labels(&app);
    assert!(labels.contains(&">".to_string()), "{labels:?}");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">");
}

#[test]
fn unknown_command_line_entry_reports_status() {
    let mut app = App::new_default();
    open_actions(&mut app);
    type_text(&mut app, "nope zzz qqq");
    assert!(palette(&app).rows.is_empty(), "{:?}", palette_labels(&app));
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("unknown command: nope")
    );
}

#[test]
fn session_round_trip_rebuilds_tabs_layouts_and_docks() {
    let mut app = app_with_user_tabs();
    app.execute("pane.split_right", Vec::new()).unwrap();
    app.ws.tabs[0].docks.agent = false;
    app.execute("tab.next", Vec::new()).unwrap();

    let dir = crate::test_temp::dir("app");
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
    assert_eq!(back.ws.active_tab().name, "notes");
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
    assert_build_snapshot("editor_with_small_file_screen", screen(&mut app));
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

type TerminalCalls = Vec<(String, Vec<String>)>;

#[derive(Clone, Default)]
struct TerminalCommandLog(Arc<Mutex<TerminalCalls>>);

struct RecordingTerminal {
    log: TerminalCommandLog,
}

impl robotou_core::Pane for RecordingTerminal {
    fn kind(&self) -> PaneKind {
        PaneKind::Terminal
    }

    fn title(&self) -> String {
        "terminal".into()
    }

    fn render(
        &mut self,
        _area: Rect,
        _buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
    }

    fn run_command(&mut self, id: &str, args: &[String], _ctx: &mut robotou_core::Ctx) -> bool {
        self.log.0.lock().unwrap().push((id.into(), args.to_vec()));
        true
    }
}

#[test]
fn terminal_opening_commands_presync_the_known_screen_size_before_starting() {
    for (id, args) in [
        ("term.new", vec!["build".to_string()]),
        ("term.run", vec!["echo".to_string(), "hi".to_string()]),
        ("panel.toggle_terminal", Vec::new()),
    ] {
        let mut app = App::new_default();
        app.screen = Rect::new(0, 0, 140, 40);
        app.ws.active_tab_mut().docks.terminal = false;
        let log = TerminalCommandLog::default();
        app.panes.insert(
            app.docks.terminal,
            Box::new(RecordingTerminal { log: log.clone() }),
        );

        app.execute(id, args).unwrap();
        let geometry = app.geometry(app.screen);
        let inner = ui::chrome(geometry.bottom.expect("terminal dock"), geometry.body).inner;
        let expected = vec![
            inner.height.saturating_sub(1).to_string(),
            inner.width.to_string(),
        ];
        let calls = log.0.lock().unwrap().clone();
        let resize = calls
            .iter()
            .position(|(command, call_args)| command == "term.resize" && call_args == &expected)
            .unwrap_or_else(|| panic!("{id} did not pre-size to {expected:?}: {calls:?}"));
        assert_ne!(expected, ["24", "80"], "the test must reject defaults");
        if id.starts_with("term.") {
            let start = calls
                .iter()
                .position(|(command, _)| command == id)
                .expect("terminal command");
            assert!(resize < start, "{id} started before its resize: {calls:?}");
        }
    }
}

#[test]
fn run_in_terminal_shows_the_dock_and_types_the_command() {
    let mut app = App::new_default();
    open_actions(&mut app);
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
    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    assert!(!app.ws.active_tab().docks.terminal, "the dock is hidden");
    open_actions(&mut app);
    type_text(&mut app, "term new build");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        app.ws.active_tab().docks.terminal,
        "term new shows the dock"
    );
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
    assert!(status_text(&app).is_none(), "no unknown-command message");

    assert!(
        screen(&mut app).contains(" 1 build"),
        "the new session is there"
    );
}

#[test]
fn paste_goes_to_the_focused_terminal() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    app.handle_paste("pasted text");
    assert!(screen(&mut app).contains("pasted text"));
}

#[test]
fn esc_goes_straight_to_the_terminal() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('4'), KeyModifiers::ALT);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal), "nothing opened");
    assert!(status_text(&app).is_none());
}

#[test]
fn menu_keys_are_mnemonics_or_valid_shortcuts() {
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
            if item.key.len() == 1 {
                "bcdimnopruvxy".contains(&item.key)
            } else {
                robotou_core::keymap::Chord::parse(&item.key).is_ok()
            },
            "key {}",
            item.key
        );
    }
}

#[test]
fn the_palette_runs_the_focused_editor_s_save() {
    let file = TempFile::new("menu.txt", "one\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
    // The focused editor's own `save`, found in the palette.
    open_actions(&mut app);
    type_text(&mut app, "save");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(std::fs::read_to_string(&file.path).unwrap(), "Xone\n");
}

#[test]
fn terminal_menu_f2_prefills_the_rename_command_line() {
    let mut app = App::new_default();
    app.execute("term.new", vec!["first".into()]).unwrap();
    draw(&mut app);
    press(&mut app, KeyCode::F(10), KeyModifiers::SHIFT);
    press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">rename ");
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
fn go_to_line_keeps_text_input_out_of_the_file() {
    let file = TempFile::new("goto-input.txt", "first\nsecond\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();

    press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    app.handle_paste("not a line");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);

    assert_eq!(
        app.panes[&app.focused_id()]
            .open_file_text(&file.path)
            .as_deref(),
        Some("first\nsecond\n")
    );
    assert_eq!(
        std::fs::read_to_string(&file.path).unwrap(),
        "first\nsecond\n"
    );
}

#[test]
fn an_open_editor_find_bar_dispatches_bindings_before_editing() {
    let file = TempFile::new("find-bindings.txt", "first line\nsecond line\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    app.keymap
        .merge_toml("[[bind]]\nkey='ctrl+y'\ncommand='palette.open'")
        .unwrap();
    press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);

    press(&mut app, KeyCode::Char('a'), KeyModifiers::ALT);
    assert!(matches!(app.mode, Mode::Palette(_)));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert!(matches!(app.mode, Mode::Palette(_)));
    assert_eq!(
        app.panes[&app.focused_id()]
            .open_file_text(&file.path)
            .as_deref(),
        Some("first line\nsecond line\n")
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    type_text(&mut app, "first");
    assert!(
        screen(&mut app).contains("1/1"),
        "typing still reaches find"
    );
    press(
        &mut app,
        KeyCode::Char('r'),
        KeyModifiers::ALT | KeyModifiers::SHIFT,
    );
    assert!(
        screen(&mut app).contains("1/1"),
        "Alt+Shift+R stays with find"
    );
}

#[test]
fn an_open_find_bar_keeps_alt_shift_r_for_regex() {
    for (code, modifiers) in [
        (KeyCode::Char('r'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        (KeyCode::Char('R'), KeyModifiers::ALT),
    ] {
        let file = TempFile::new("find-regex.txt", "a. ab\n");
        let mut app = App::new_default();
        app.execute(
            "editor.open",
            vec![file.path.to_string_lossy().into_owned()],
        )
        .unwrap();
        app.keymap
            .merge_toml("[[bind]]\nkey='alt+shift+r'\ncommand='messages.show'")
            .unwrap();
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        type_text(&mut app, "a.");
        assert!(screen(&mut app).contains("1/1"));
        press(&mut app, code, modifiers);
        let shown = screen(&mut app);
        assert!(shown.contains("Find:") && shown.contains("1/2"), "{shown}");
    }
}

#[test]
fn find_command_from_the_palette_and_ctrl_f() {
    let file = TempFile::new("cmd.txt", "one two\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    open_actions(&mut app);
    type_text(&mut app, "find two");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        screen(&mut app).contains("1/1"),
        "editor find runs and selects the match"
    );

    // Esc closes the bar, a second Esc drops the selected match; Ctrl+F opens find again.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!screen(&mut app).contains("Find:"));
    press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    assert!(screen(&mut app).contains("Find:"), "Ctrl+F opens find");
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
    open_actions(&mut app);
    type_text(&mut app, "git commit");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    // It needs a message: the palette asks for it, and without one says so.
    assert_eq!(bar_text(&app), ">git commit ");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(status_text(&app), Some("commit message required"));
    // `commit` alone is git's or SQL's: from the editor it is not guessed.
    app.run_cmdline("commit");
    assert_eq!(
        status_text(&app),
        Some("unknown command: commit — did you mean git commit or sql commit?")
    );
}

#[test]
fn git_shortcuts_wait_in_the_palette_for_confirmation() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(palette(&app).text(), ">git commit ");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(
        &mut app,
        KeyCode::Char('k'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert_eq!(palette(&app).text(), ">git push");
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
    draw_sized(app, 100, 30)
}

fn draw_sized(app: &mut App, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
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
fn find_text_after(buf: &Buffer, needle: &str, min_x: u16, min_y: u16) -> Option<(u16, u16)> {
    let area = buf.area;
    for y in min_y..area.height {
        let line: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
        let mut byte = 0;
        while let Some(found) = line[byte..].find(needle) {
            let prefix = &line[..byte + found];
            let x = robotou_core::cells::width(prefix) as u16;
            if x >= min_x {
                return Some((x, y));
            }
            byte += found + needle.len();
        }
    }
    None
}

#[cfg(feature = "mail")]
fn find_text_from(buf: &Buffer, needle: &str, min_x: u16) -> Option<(u16, u16)> {
    let area = buf.area;
    for y in 0..area.height {
        let line: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
        let mut byte = 0;
        while let Some(found) = line[byte..].find(needle) {
            let prefix = &line[..byte + found];
            let x = robotou_core::cells::width(prefix) as u16;
            if x >= min_x {
                return Some((x, y));
            }
            byte += found + needle.len();
        }
    }
    None
}

struct AppMouseProbe {
    notices: Arc<Mutex<Vec<MouseEvent>>>,
}

impl Pane for AppMouseProbe {
    fn kind(&self) -> PaneKind {
        PaneKind::Editor
    }

    fn title(&self) -> String {
        "app mouse probe".into()
    }

    fn render(
        &mut self,
        _area: Rect,
        _buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
    }

    fn app_mouse(&mut self, event: MouseEvent) {
        self.notices.lock().unwrap().push(event);
    }
}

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
    let mut app = app_with_user_tabs();
    draw(&mut app);
    let web = rect_of(&app, &Hit::Tab(1));
    click(&mut app, web.x + 1, web.y);
    assert_eq!(active_name(&app), "notes");
    // Hidden tabs have no label, so they cannot be clicked.
    assert!(!app.hitmap.entries.iter().any(|(_, h)| *h == Hit::Tab(5)));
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
fn every_press_outside_focused_content_notifies_without_changing_routing() {
    let mut app = App::new_default();
    app.run_command("pane.split_right", Vec::new());
    let focused = app.focused_id();
    let notices = Arc::new(Mutex::new(Vec::new()));
    app.panes.insert(
        focused,
        Box::new(AppMouseProbe {
            notices: Arc::clone(&notices),
        }),
    );
    draw(&mut app);
    let pane = rect_of(&app, &Hit::Pane(focused));
    click(&mut app, pane.x + 3, pane.y);
    assert_eq!(app.focused_id(), focused);
    assert_eq!(notices.lock().unwrap().len(), 1);

    draw(&mut app);
    let divider = DividerId::Split {
        path: Vec::new(),
        dir: SplitDir::Right,
    };
    let boundary = rect_of(&app, &Hit::Divider(divider));
    let before = root_ratio(&app);
    click(&mut app, boundary.x, boundary.y + 2);
    assert_eq!(app.focused_id(), focused);
    assert_eq!(root_ratio(&app), before, "a click still does not resize");
    assert_eq!(notices.lock().unwrap().len(), 2);

    app.handle_mouse_at(
        mouse(
            MouseEventKind::Down(MouseButton::Middle),
            boundary.x,
            boundary.y + 2,
        ),
        Instant::now(),
    );
    assert_eq!(notices.lock().unwrap().len(), 3);

    app.handle_mouse_at(
        mouse(
            MouseEventKind::Down(MouseButton::Right),
            0,
            app.screen.height.saturating_sub(1),
        ),
        Instant::now(),
    );
    assert_eq!(notices.lock().unwrap().len(), 4, "status/hint press");

    draw(&mut app);
    let pane = rect_of(&app, &Hit::Pane(focused));
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Down(MouseButton::Middle),
            pane.x + 3,
            pane.y + 2,
        ),
        Instant::now(),
    );
    assert_eq!(
        notices.lock().unwrap().len(),
        4,
        "press delivered to focused content is not an app notification"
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

// Both pickers use app overlays, so their bars are outside scrollbars_drawn.
fn check_device_picker_scrollbar() -> robotou_core::ScrollbarPart {
    let mut app = App::new_default();
    app.execute("sessions.serial", vec![]).unwrap();
    screen_sized(&mut app, 48, 10);
    let bar = app.overlay_scrollbar.expect("serial form overflows");
    let part = robotou_core::ScrollbarPart::DevicePicker;
    let region = robotou_core::ScrollbarRegion::new(part, app.overlay_scrollbar_content.get(), bar);
    let left = MouseButton::Left;
    app.handle_mouse(mouse(MouseEventKind::Down(left), bar.thumb.x, bar.thumb.y));
    assert_eq!(
        app.overlay_scrollbar_drag,
        robotou_core::scrollbar::ScrollDrag::start(region, bar.thumb.y)
    );
    let end = bar.track.bottom() - 1;
    app.handle_mouse(mouse(MouseEventKind::Drag(left), bar.track.x, end));
    app.handle_mouse(mouse(MouseEventKind::Up(left), bar.track.x, end));
    screen_sized(&mut app, 48, 10);
    assert_eq!(
        app.overlay_scrollbar.unwrap().position.first,
        bar.position.last()
    );
    assert!(matches!(&app.mode,Mode::Devices(p) if p.selected+1==bar.position.total));
    assert!(app.overlay_scrollbar_drag.is_none());
    part
}

fn check_lsp_picker_scrollbar() -> robotou_core::ScrollbarPart {
    use robotou_core::scrollbar::ScrollDrag;

    let workspace = Fixture::new();
    let manager =
        robotou_lsp::LspManager::new(robotou_lsp::LspConfig::defaults(), workspace.root());
    let mut app = App::new_default().with_lsp(manager);
    app.execute("lsp.manage", vec![]).unwrap();
    screen_sized(&mut app, 48, 10);
    let bar = app.overlay_scrollbar.expect("the server list overflows");
    let part = robotou_core::ScrollbarPart::LspPicker;
    let region = robotou_core::ScrollbarRegion::new(part, app.overlay_scrollbar_content.get(), bar);
    let left = MouseButton::Left;
    app.handle_mouse(mouse(MouseEventKind::Down(left), bar.thumb.x, bar.thumb.y));
    let expected = ScrollDrag::start(region, bar.thumb.y).unwrap();
    assert_eq!(app.overlay_scrollbar_drag, Some(expected));

    let bottom = bar.track.bottom() - 1;
    app.handle_mouse(mouse(MouseEventKind::Drag(left), bar.track.x, bottom));
    app.handle_mouse(mouse(MouseEventKind::Up(left), bar.track.x, bottom));
    screen_sized(&mut app, 48, 10);
    assert_eq!(
        app.overlay_scrollbar.unwrap().position.first,
        bar.position.last()
    );
    assert!(matches!(&app.mode, Mode::Lsp(state) if state.selected + 1 == bar.position.total));
    assert!(app.overlay_scrollbar_drag.is_none());

    app.scrollbars = false;
    screen_sized(&mut app, 48, 10);
    assert!(app.overlay_scrollbar.is_none());
    part
}

#[test]
fn real_pane_scrollbar_matrix_keeps_mouse_scroll_after_redraw() {
    let files_fixture = Fixture::new();
    for n in 0..100 {
        std::fs::write(files_fixture.root().join(format!("file-{n:03}.txt")), "x\n").unwrap();
    }
    let mut files_app = App::new_default();
    let mut files = robotou_files::FilesPane::new(&files_fixture.root());
    assert!(files.wait_idle(Duration::from_secs(10)));
    files_app
        .panes
        .insert(files_app.docks.files, Box::new(files));
    let files_id = files_app.docks.files;

    let sql_fixture = Fixture::new();
    let database = sql_fixture.root().join("scrollbars.sqlite");
    robotou_sql::Database::create(&database).unwrap();
    let db = robotou_sql::Database::open(&database, robotou_sql::OpenMode::ReadWrite).unwrap();
    let cancelled = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    for n in 0..40 {
        db.execute(
            &format!("CREATE TABLE table_{n:02}(value INTEGER)"),
            cancelled(),
        )
        .unwrap();
    }
    drop(db);
    let draft = format!(
        "{}WITH RECURSIVE n(value) AS (VALUES(1) UNION ALL SELECT value + 1 FROM n WHERE value < 100) SELECT value FROM n",
        "-- draft line\n".repeat(100)
    );
    let mut sql_app = App::new_default();
    // The DB box's console, with the draft and the database.
    sql_app.execute("sql.focus", Vec::new()).unwrap();
    let sql_id = sql_app.focused_id();
    sql_app.panes.insert(
        sql_id,
        Box::new(crate::panes::sql::SqlPane::from_state(&serde_json::json!({
            "path": database,
            "draft": draft,
        }))),
    );
    sql_app.execute("sql.connect", Vec::new()).unwrap();
    sql_app.execute("sql.focus", Vec::new()).unwrap();
    sql_app.execute("sql.focus", Vec::new()).unwrap();
    press(&mut sql_app, KeyCode::Right, KeyModifiers::NONE);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sql_app.scrollbars_drawn.iter().any(|(pane, region)| {
        *pane == sql_id && region.part == robotou_core::ScrollbarPart::SqlTree
    }) {
        assert!(Instant::now() < deadline, "SQL tree did not load");
        sql_app.tick();
        screen(&mut sql_app);
        std::thread::sleep(Duration::from_millis(1));
    }
    sql_app.execute("sql.execute", Vec::new()).unwrap();
    while !sql_app.scrollbars_drawn.iter().any(|(pane, region)| {
        *pane == sql_id && region.part == robotou_core::ScrollbarPart::SqlResult
    }) {
        assert!(Instant::now() < deadline, "SQL result did not load");
        sql_app.tick();
        screen(&mut sql_app);
        std::thread::sleep(Duration::from_millis(1));
    }

    let editor_file = TempFile::new("matrix-editor.txt", &"editor line\n".repeat(100));
    let mut editor_app = App::new_default();
    editor_app
        .execute(
            "editor.open",
            vec![editor_file.path.to_string_lossy().into_owned()],
        )
        .unwrap();
    let editor_id = editor_app.focused_id();

    let mut settings = crate::panes::settings::SettingsPane::with_dir(Some(files_fixture.root()));
    robotou_core::Pane::handle_key(
        &mut settings,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut robotou_core::Ctx::new(),
    );
    let (settings_app, settings_id) = app_with_center(Box::new(settings));

    let mut usages = crate::panes::UsagesPane::from_state(&serde_json::Value::Null);
    let locations = (0..100)
        .map(|line| {
            (
                robotou_core::Location {
                    path: PathBuf::from("src/main.rs"),
                    range: robotou_core::LspRange::new(
                        robotou_core::LspPos::new(line, 0),
                        robotou_core::LspPos::new(line, 1),
                    ),
                },
                format!("usage {line}"),
            )
        })
        .collect();
    robotou_core::Pane::handle_event(
        &mut usages,
        &robotou_core::PaneEvent::Locations {
            title: "Usages".into(),
            items: locations,
        },
        &mut robotou_core::Ctx::new(),
    );
    let (usages_app, usages_id) = app_with_center(Box::new(usages));

    let mut problems = crate::panes::ProblemsPane::from_state(&serde_json::Value::Null);
    let diagnostics = (0..100)
        .map(|line| robotou_core::Diagnostic {
            range: robotou_core::LspRange::new(
                robotou_core::LspPos::new(line, 0),
                robotou_core::LspPos::new(line, 1),
            ),
            severity: robotou_core::Severity::Error,
            message: format!("problem {line}"),
            source: None,
            code: None,
        })
        .collect();
    robotou_core::Pane::handle_event(
        &mut problems,
        &robotou_core::PaneEvent::Lsp(std::sync::Arc::new(robotou_core::LspReply::Diagnostics {
            path: PathBuf::from("src/main.rs"),
            version: None,
            items: diagnostics,
        })),
        &mut robotou_core::Ctx::new(),
    );
    let (problems_app, problems_id) = app_with_center(Box::new(problems));

    let mut debug = crate::panes::debug::DebugPane::from_state(&serde_json::Value::Null);
    robotou_core::Pane::handle_event(
        &mut debug,
        &robotou_core::PaneEvent::Debug(std::sync::Arc::new(robotou_core::DebugView {
            breakpoints: (0..100)
                .map(|line| (PathBuf::from("src/main.rs"), line, true))
                .collect(),
            ..robotou_core::DebugView::default()
        })),
        &mut robotou_core::Ctx::new(),
    );
    let (debug_app, debug_id) = app_with_center(Box::new(debug));

    let replace_files = (0..50)
        .map(|n| crate::panes::ReplaceFileView {
            path: PathBuf::from(format!("src/file-{n}.rs")),
            name: format!("src/file-{n}.rs"),
            lines: vec![crate::panes::ReplaceLineView {
                line: 1,
                col: 0,
                old: "old".into(),
                new: "new".into(),
            }],
            issue: None,
        })
        .collect();
    let (replace_app, replace_id) = app_with_center(Box::new(crate::panes::ReplacePane::new(
        replace_files,
        Vec::new(),
    )));

    let sessions = robotou_core::sessions::SessionsView {
        local_heading: "This machine".into(),
        rows: (0..100)
            .map(|n| robotou_core::sessions::SessionRow {
                place: robotou_core::sessions::SessionPlace::Local,
                session: robotou_core::sessions::KeptSession {
                    name: format!("session-{n}"),
                    command: "shell".into(),
                    dir: "/tmp".into(),
                    ..robotou_core::sessions::KeptSession::default()
                },
                shown_here: None,
                idle: 0,
                old: false,
            })
            .collect(),
        ..robotou_core::sessions::SessionsView::default()
    };
    let mut sessions_pane = crate::panes::sessions::SessionsPane::new();
    robotou_core::Pane::handle_event(
        &mut sessions_pane,
        &robotou_core::PaneEvent::Sessions(std::sync::Arc::new(sessions)),
        &mut robotou_core::Ctx::new(),
    );
    let (sessions_app, sessions_id) = app_with_center(Box::new(sessions_pane));

    let commits = (0..100)
        .map(|n| robotou_git::Commit {
            hash: format!("{n:040}"),
            parents: Vec::new(),
            refs: Vec::new(),
            author: "A".into(),
            time: n,
            subject: format!("commit {n}"),
        })
        .collect();
    let (git_log_app, git_log_id) = app_with_center(Box::new(robotou_git::GitPane::preloaded(
        &files_fixture.root(),
        commits,
        Vec::new(),
    )));
    let changes = (0..100)
        .map(|n| robotou_git::Change {
            path: PathBuf::from(format!("src/file-{n}.rs")),
            staged: None,
            unstaged: Some('M'),
            orig_path: None,
        })
        .collect();
    let mut git_changes =
        robotou_git::GitPane::preloaded(&files_fixture.root(), Vec::new(), changes);
    robotou_core::Pane::handle_event(
        &mut git_changes,
        &robotou_core::PaneEvent::SubTab(1),
        &mut robotou_core::Ctx::new(),
    );
    #[cfg(feature = "mail")]
    let (mail_read_app, mail_read_id) = app_with_center(Box::new(
        robotou_mail_addon::tui::MailPane::reading_for_test("mail body\n".repeat(100)),
    ));

    let (git_changes_app, git_changes_id) = app_with_center(Box::new(git_changes));

    let mut apps = vec![
        files_app,
        sql_app,
        editor_app,
        settings_app,
        usages_app,
        problems_app,
        debug_app,
        replace_app,
        sessions_app,
        git_log_app,
        git_changes_app,
    ];
    #[cfg_attr(not(feature = "mail"), allow(unused_mut))]
    let mut cases = vec![
        ("files", 0, files_id, robotou_core::ScrollbarPart::Files),
        ("SQL tree", 1, sql_id, robotou_core::ScrollbarPart::SqlTree),
        (
            "SQL results",
            1,
            sql_id,
            robotou_core::ScrollbarPart::SqlResult,
        ),
        (
            "SQL draft",
            1,
            sql_id,
            robotou_core::ScrollbarPart::SqlDraft,
        ),
        ("editor", 2, editor_id, robotou_core::ScrollbarPart::Editor),
        (
            "settings form",
            3,
            settings_id,
            robotou_core::ScrollbarPart::SettingsForm,
        ),
        ("usages", 4, usages_id, robotou_core::ScrollbarPart::Usages),
        (
            "problems",
            5,
            problems_id,
            robotou_core::ScrollbarPart::Problems,
        ),
        ("debug", 6, debug_id, robotou_core::ScrollbarPart::Debug),
        (
            "replace",
            7,
            replace_id,
            robotou_core::ScrollbarPart::Replace,
        ),
        (
            "sessions",
            8,
            sessions_id,
            robotou_core::ScrollbarPart::Sessions,
        ),
        (
            "git log",
            9,
            git_log_id,
            robotou_core::ScrollbarPart::GitLog,
        ),
        (
            "git changes",
            10,
            git_changes_id,
            robotou_core::ScrollbarPart::GitChanges,
        ),
    ];
    // Only the Mail case needs the add-on; the other panes keep their coverage without it.
    #[cfg(feature = "mail")]
    {
        apps.push(mail_read_app);
        cases.push((
            "open mail message",
            apps.len() - 1,
            mail_read_id,
            robotou_core::ScrollbarPart::MailRead,
        ));
    }
    for &(name, app_index, id, part) in &cases {
        let app = &mut apps[app_index];
        let mut exact_transition = None;
        for height in 6..=500 {
            screen_sized(app, 100, height);
            screen_sized(app, 100, height);
            let one_more = app.scrollbars_drawn.iter().any(|(pane, region)| {
                *pane == id
                    && region.part == part
                    && region.bar.position.total == region.bar.position.shown + 1
            });
            if !one_more {
                continue;
            }
            screen_sized(app, 100, height + 1);
            screen_sized(app, 100, height + 1);
            let fits = app
                .scrollbars_drawn
                .iter()
                .all(|(pane, region)| *pane != id || region.part != part);
            if fits {
                exact_transition = Some(height);
                break;
            }
        }
        assert!(
            exact_transition.is_some(),
            "{name} has no bar at an exact fit and a bar for one row more"
        );

        // The DB box is a little smaller than the main area: its results need a few more rows.
        let check_height = if app_index == 1 { 20 } else { 15 };
        app.panes.get_mut(&id).unwrap().set_scrollbar(part, 0);
        screen_sized(app, 100, check_height);
        let region = app
            .scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.part == part)
            .map(|(_, region)| *region)
            .unwrap_or_else(|| panic!("{name} bar"));
        assert_eq!(region.bar.position.first, 0, "{name} starts at the top");
        let selection = (app.panes[&id].title(), app.panes[&id].status());
        let requested = region.bar.page_at(region.bar.track.bottom() - 1);
        app.handle_mouse_at(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                region.bar.track.x,
                region.bar.track.bottom() - 1,
            ),
            Instant::now(),
        );
        screen_sized(app, 100, check_height);
        let first = app
            .scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.part == part)
            .map(|(_, region)| region.bar.position.first)
            .unwrap_or_else(|| panic!("{name} bar after page down"));
        assert_eq!(first, requested, "{name} page down survives redraw");

        let paged = app
            .scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.part == part)
            .map(|(_, region)| *region)
            .unwrap();
        app.handle_mouse_at(
            mouse(
                MouseEventKind::Down(MouseButton::Right),
                paged.bar.track.x,
                paged.bar.track.y,
            ),
            Instant::now(),
        );
        assert!(
            matches!(app.mode, Mode::Normal),
            "{name} right click stops at the bar"
        );

        app.handle_mouse_at(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                paged.bar.thumb.x,
                paged.bar.thumb.y,
            ),
            Instant::now(),
        );
        app.handle_mouse_at(
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                0,
                paged.bar.track.bottom() + 10,
            ),
            Instant::now(),
        );
        screen_sized(app, 100, check_height);
        let at_bottom = app
            .scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.part == part)
            .map(|(_, region)| *region)
            .unwrap();
        assert_eq!(
            at_bottom.bar.position.first,
            at_bottom.bar.position.last(),
            "{name} drags to the bottom"
        );
        app.handle_mouse_at(
            mouse(MouseEventKind::Up(MouseButton::Left), 0, 0),
            Instant::now(),
        );
        app.handle_mouse_at(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                at_bottom.bar.thumb.x,
                at_bottom.bar.thumb.y,
            ),
            Instant::now(),
        );
        app.handle_mouse_at(
            mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0),
            Instant::now(),
        );
        screen_sized(app, 100, check_height);
        let at_top = app
            .scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.part == part)
            .map(|(_, region)| region.bar.position.first)
            .unwrap();
        assert_eq!(at_top, 0, "{name} drags to the top");
        app.handle_mouse_at(
            mouse(MouseEventKind::Up(MouseButton::Left), 0, 0),
            Instant::now(),
        );
        assert_eq!(
            (app.panes[&id].title(), app.panes[&id].status()),
            selection,
            "{name} bar leaves the selection alone"
        );

        for _ in 0..20 {
            app.handle_mouse_at(
                mouse(
                    MouseEventKind::ScrollDown,
                    region.bar.track.x.saturating_sub(1),
                    region.bar.track.y + region.bar.track.height / 2,
                ),
                Instant::now(),
            );
        }
        screen_sized(app, 100, check_height);
        let wheeled = app
            .scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.part == part)
            .map(|(_, region)| region.bar.position.first)
            .unwrap_or_else(|| panic!("{name} bar after the wheel"));
        assert!(wheeled > 0, "{name} wheel scrolls its real pane");
        app.panes.get_mut(&id).unwrap().set_scrollbar(part, 0);

        app.scrollbars = false;
        screen_sized(app, 100, check_height);
        assert!(
            app.scrollbars_drawn
                .iter()
                .all(|(pane, region)| *pane != id || region.part != part),
            "{name} obeys off"
        );
        app.scrollbars = true;
    }

    let excluded = [
        (
            robotou_core::ScrollbarPart::MailFolders,
            "mail folders need a live account vault",
        ),
        (
            robotou_core::ScrollbarPart::MailList,
            "mail lists need a live account worker",
        ),
        (
            robotou_core::ScrollbarPart::Otp,
            "OTP rows need an unlocked encrypted vault",
        ),
        (
            robotou_core::ScrollbarPart::SettingsEditor,
            "the embedded editor is covered by the editor case",
        ),
        (
            robotou_core::ScrollbarPart::Browser,
            "browser layout is asynchronous and tested in its crate",
        ),
        (
            robotou_core::ScrollbarPart::AgentChat,
            "agent rows need a running provider exchange",
        ),
        (
            robotou_core::ScrollbarPart::Preview,
            "preview layout is asynchronous and tested in its module",
        ),
        (
            robotou_core::ScrollbarPart::Terminal,
            "a real terminal needs a PTY",
        ),
        (
            robotou_core::ScrollbarPart::Completion,
            "editor overlays are not pane parts",
        ),
        (
            robotou_core::ScrollbarPart::CodeActions,
            "editor overlays are not pane parts",
        ),
        (
            robotou_core::ScrollbarPart::Signature,
            "editor overlays are not pane parts",
        ),
        (
            robotou_core::ScrollbarPart::Hover,
            "editor overlays are not pane parts",
        ),
        (
            robotou_core::ScrollbarPart::FieldSuggestions,
            "field suggestions are overlays, not pane parts",
        ),
        (
            robotou_core::ScrollbarPart::Palette,
            "the palette is an app overlay",
        ),
        (
            robotou_core::ScrollbarPart::WorkspacePicker,
            "the workspace picker is an app overlay",
        ),
        (
            robotou_core::ScrollbarPart::HostPicker,
            "the host picker is an app overlay",
        ),
        (
            robotou_core::ScrollbarPart::PortPicker,
            "the port picker is an app overlay",
        ),
        (
            robotou_core::ScrollbarPart::QuarkPicker,
            "the Quark picker is an app overlay tested in quark::tests",
        ),
        (
            robotou_core::ScrollbarPart::UsbPicker,
            "the USB picker is an app overlay tested in usb::tests",
        ),
    ];
    assert!(excluded.iter().all(|(_, reason)| !reason.is_empty()));
    #[cfg_attr(feature = "mail", allow(unused_mut))]
    let mut covered: std::collections::HashSet<_> = cases
        .iter()
        .map(|(_, _, _, part)| *part)
        .chain([
            check_lsp_picker_scrollbar(),
            check_device_picker_scrollbar(),
        ])
        .chain(excluded.iter().map(|(part, _)| *part))
        .collect();
    // Without the Mail add-on there is no Mail reader to exercise.
    #[cfg(not(feature = "mail"))]
    covered.insert(robotou_core::ScrollbarPart::MailRead);
    assert_eq!(
        covered,
        robotou_core::ScrollbarPart::ALL.into_iter().collect(),
        "every part is exercised here or named in scrollbars.md"
    );

    let app = &mut apps[0];
    screen(app);
    let region = app
        .scrollbars_drawn
        .iter()
        .find(|(pane, region)| {
            *pane == files_id && region.part == robotou_core::ScrollbarPart::Files
        })
        .map(|(_, region)| *region)
        .unwrap();
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            region.bar.thumb.x,
            region.bar.thumb.y,
        ),
        Instant::now(),
    );
    assert!(app.scrollbar_drag.is_some());
    app.panes.get_mut(&files_id).unwrap().handle_event(
        &robotou_core::PaneEvent::FilesChanged(None),
        &mut robotou_core::Ctx::new(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.tick();
        screen(app);
        let changed = app.scrollbars_drawn.iter().any(|(pane, drawn)| {
            *pane == files_id
                && drawn.part == robotou_core::ScrollbarPart::Files
                && drawn.content != region.content
        });
        if changed {
            break;
        }
        assert!(Instant::now() < deadline, "files did not refresh");
        std::thread::sleep(Duration::from_millis(1));
    }
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            region.bar.thumb.x,
            region.bar.track.bottom(),
        ),
        Instant::now(),
    );
    assert!(app.scrollbar_drag.is_none(), "changed files end the drag");
}

#[test]
fn a_scrollbar_pages_and_drags_without_reaching_the_text() {
    let text: String = (0..200).map(|n| format!("line {n}\n")).collect();
    let file = TempFile::new("scrollbar.txt", &text);
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    screen(&mut app);
    let id = app.focused_id();
    let bar = app
        .scrollbars_drawn
        .iter()
        .find(|(pane, region)| *pane == id && region.part == robotou_core::ScrollbarPart::Editor)
        .map(|(_, region)| region.bar)
        .unwrap();
    assert_eq!(bar.track.x + 1, app.pane_inner(id).unwrap().right());

    app.handle_mouse_at(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            bar.track.x,
            bar.track.bottom() - 1,
        ),
        Instant::now(),
    );
    assert!(app.press_target.is_none());
    screen(&mut app);
    let paged = app
        .scrollbars_drawn
        .iter()
        .find(|(pane, region)| *pane == id && region.part == robotou_core::ScrollbarPart::Editor)
        .map(|(_, region)| region.bar)
        .unwrap();
    assert!(paged.position.first > 0);

    let grip = paged.thumb.y;
    app.handle_mouse_at(
        mouse(MouseEventKind::Down(MouseButton::Left), paged.thumb.x, grip),
        Instant::now() + Duration::from_millis(10),
    );
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            paged.track.bottom() + 10,
        ),
        Instant::now() + Duration::from_millis(20),
    );
    screen(&mut app);
    let dragged = app
        .scrollbars_drawn
        .iter()
        .find(|(pane, region)| *pane == id && region.part == robotou_core::ScrollbarPart::Editor)
        .map(|(_, region)| region.bar)
        .unwrap();
    assert_eq!(dragged.position.first, dragged.position.last());
    app.handle_mouse_at(
        mouse(MouseEventKind::Up(MouseButton::Left), 0, 0),
        Instant::now() + Duration::from_millis(30),
    );
    assert!(app.scrollbar_drag.is_none());
}

#[test]
fn right_press_on_a_scrollbar_does_not_reach_the_editor() {
    let text: String = (0..200).map(|n| format!("line {n}\n")).collect();
    let file = TempFile::new("scrollbar-right.txt", &text);
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    screen(&mut app);
    let id = app.focused_id();
    let before = app.panes[&id].status();
    let bar = app
        .scrollbars_drawn
        .iter()
        .find(|(pane, region)| *pane == id && region.part == robotou_core::ScrollbarPart::Editor)
        .map(|(_, region)| region.bar)
        .unwrap();
    app.handle_mouse_at(
        mouse(
            MouseEventKind::Down(MouseButton::Right),
            bar.track.x,
            bar.track.y + 5,
        ),
        Instant::now(),
    );
    assert_eq!(app.panes[&id].status(), before);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn editor_thumb_uses_the_viewport_finalized_by_ctrl_end() {
    let text: String = (0..200).map(|n| format!("line {n}\n")).collect();
    let file = TempFile::new("scrollbar-end.txt", &text);
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    screen(&mut app);
    press(&mut app, KeyCode::End, KeyModifiers::CONTROL);
    screen(&mut app);
    let id = app.focused_id();
    let bar = app
        .scrollbars_drawn
        .iter()
        .find(|(pane, region)| *pane == id && region.part == robotou_core::ScrollbarPart::Editor)
        .map(|(_, region)| region.bar)
        .unwrap();
    assert_eq!(bar.position.first, bar.position.last());
    assert_eq!(app.panes[&id].status().as_deref(), Some("Ln 201, Col 1"));
}

#[test]
fn off_hides_the_palette_scrollbar() {
    let mut app = App::new_default();
    app.scrollbars = false;
    open_actions(&mut app);
    screen(&mut app);
    assert!(app.palette_scrollbar.is_none());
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
fn a_click_outside_closes_the_palette_and_one_on_a_row_runs_it() {
    let mut app = App::new_default();
    open_actions(&mut app);
    draw(&mut app);
    let focus = app.focus;
    let (area, _) = app.palette_targets;
    click(&mut app, area.x + 1, area.bottom() + 2);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.focus, focus);

    open_actions(&mut app);
    type_text(&mut app, "split right");
    draw(&mut app);
    // Inside the box but not on a row: it stays.
    let (area, targets) = app.palette_targets.clone();
    click(&mut app, area.x + 2, area.y + 1);
    assert!(matches!(app.mode, Mode::Palette(_)));
    let (row, _) = targets[0];
    click(&mut app, row.x + 2, row.y);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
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
    // The page loads while the app ticks, which also samples this machine's metrics into the
    // status line: the snapshot is of the page, not of how fast that sample came.
    app.apply_status_metrics_config(crate::host_metrics::StatusMetricsConfig {
        enabled: false,
        ..Default::default()
    });
    app.execute("browser.open", vec![format!("{base}/")])
        .expect("browser.open");
    wait_for(&mut app, |app| screen(app).contains("Fixture page"));
    assert_eq!(app.ws.active_tab().name, "code");
    assert_eq!(app.focused_kind(), PaneKind::Browser);
    let port = base.rsplit(':').next().unwrap_or_default();
    let text = screen(&mut app).replace(&format!(":{port}"), ":PORT");
    assert_build_snapshot("web_tab_shows_a_fixture_page", text);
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
    open_actions(&mut app);
    type_text(&mut app, "web rust");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| screen(app).contains("results for rust"));
    assert!(screen(&mut app).contains("/search?q=rust"));
}

#[test]
fn an_open_browser_address_bar_dispatches_bindings_before_page_keys() {
    let mut app = App::new_default();
    app.execute("browser.open", vec!["about:home".into()])
        .unwrap();
    app.execute("browser.focus_address", Vec::new()).unwrap();
    app.keymap
        .merge_toml("[[bind]]\nkey='ctrl+y'\ncommand='palette.open'")
        .unwrap();

    press(&mut app, KeyCode::Char('a'), KeyModifiers::ALT);
    assert!(matches!(app.mode, Mode::Palette(_)));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert!(matches!(app.mode, Mode::Palette(_)));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    let shown = screen(&mut app);
    assert!(shown.contains("about:home") && !shown.contains("about:homey"));

    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "unique-address");
    assert!(screen(&mut app).contains("unique-address"));
}

#[test]
fn browser_commands_open_the_browser_in_the_code_tab() {
    let base = fixture_server();
    let mut app = App::new_default();
    let editor = app.focused_id();
    app.execute("browser.open", vec![format!("{base}/")])
        .expect("browser.open");
    assert_eq!(app.ws.active_tab().name, "code");
    assert_eq!(app.focused_kind(), PaneKind::Browser);
    // The next pane of the code tab's stack, after the editor.
    assert_eq!(
        app.ws.active_tab().layout.stack_of(editor),
        [editor, app.focused_id()]
    );
    wait_for(&mut app, |app| screen(app).contains("Fixture page"));
    assert!(app.execute("browser.nope", Vec::new()).is_err());
}

#[test]
fn browser_pane_title_is_browser() {
    let mut app = App::new_default();
    assert!(
        !app.panes
            .values()
            .any(|pane| pane.kind() == PaneKind::Browser),
        "no browser until it is used"
    );
    let id = app.browser_pane_id();
    assert_eq!(app.panes[&id].title(), "browser");
    assert!(
        !app.ws.tabs.iter().any(|tab| tab.layout.contains(id)),
        "made for the agent's pages, not shown"
    );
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
    let editor = app.focused_id();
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
    assert_eq!(app.ws.active_tab().name, "code");
    assert_eq!(app.focused_kind(), PaneKind::Browser);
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
    app.focus_pane(editor);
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
fn pasted_lines_join_into_one_line_in_the_palette() {
    let mut app = App::new_default();
    open_actions(&mut app);
    app.handle_paste("nosuch one\r\ntwo");
    assert_eq!(palette(&app).text(), ">nosuch one  two");
    let (_, cursor) = screen_rows(&mut app);
    assert_eq!(cursor.1, 2, "the box is near the top");
}

#[test]
fn a_long_pane_origin_cannot_hide_the_message_in_the_menu() {
    let mut app = App::new_default();
    let source = format!("Pane 42: {}file", "路径/".repeat(50));
    for text in ["save failed", "read failed"] {
        app.record_notice_from(text.into(), true, "pane:42".into(), source.clone(), "Files");
    }
    app.run_status_item(crate::statusbar::StatusItem::Message, (0, 0));
    let Mode::Context(menu) = &app.mode else {
        panic!("notification menu did not open")
    };
    for text in ["save failed", "read failed"] {
        assert!(menu
            .items
            .iter()
            .any(|entry| entry.label.contains("Pane 42:") && entry.label.contains(text)));
    }
    assert!(app.notices.history().all(|notice| notice.source == source));
}

#[test]
fn read_only_alerts_keep_their_actual_editor_pane_sources() {
    let mut app = App::new_default();
    let first = app.focused_id();
    app.show_in_editor(
        "editor.open_scratch",
        vec!["first.diff".into(), "diff".into(), "+first\n".into()],
    );
    app.split_focused(robotou_core::SplitDir::Right).unwrap();
    let second = app.focused_id();
    assert_ne!(first, second);
    app.show_in_editor(
        "editor.open_scratch",
        vec!["second.diff".into(), "diff".into(), "+second\n".into()],
    );

    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
    app.focus_pane(first);
    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);

    assert_eq!(app.notices.active.len(), 2);
    let first_label = format!("Pane {}:", first.0);
    let second_label = format!("Pane {}:", second.0);
    let first_source = app
        .notices
        .active
        .iter()
        .find(|notice| notice.source.starts_with(&first_label))
        .map(|notice| notice.source.clone())
        .expect("first editor source");
    let second_source = app
        .notices
        .active
        .iter()
        .find(|notice| notice.source.starts_with(&second_label))
        .map(|notice| notice.source.clone())
        .expect("second editor source");
    assert_ne!(first_source, second_source);
    app.run_status_item(crate::statusbar::StatusItem::Message, (0, 0));
    let Mode::Context(menu) = &app.mode else {
        panic!("notification menu did not open")
    };
    assert!(menu
        .items
        .iter()
        .any(|item| item.label.contains(&first_source)));
    assert!(menu
        .items
        .iter()
        .any(|item| item.label.contains(&second_source)));
    app.mode = Mode::Normal;

    press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
    assert_eq!(app.notices.active.len(), 2, "same source is deduplicated");
    let remaining = app.notices.active[1].id;
    app.notices.dismiss();
    assert_eq!(app.notices.active.len(), 1);
    assert_eq!(app.notices.active[0].id, remaining);
    assert_eq!(app.notices.history().count(), 2);
    assert!(app
        .notices
        .history()
        .any(|notice| notice.source == first_source));
    assert!(app
        .notices
        .history()
        .any(|notice| notice.source == second_source));
}

#[test]
fn a_long_notice_stays_at_the_top_with_full_text_in_history() {
    let mut app = App::new_default();
    let message = "first line of the answer\nsecond line\nthird";
    app.notify(message);
    app.notify("saved");
    let (rows, _) = screen_rows(&mut app);
    let top = rows[..9].join("\n");
    assert!(
        top.contains("first line of the answer") && top.contains("second line…"),
        "{top}"
    );
    assert!(top.contains("saved"));
    assert!(!rows[24..].join("\n").contains("first line"));
    assert!(app.notices.history().any(|n| n.text == message));
}

#[test]
fn arrows_choose_a_row_and_enter_runs_it() {
    let mut app = App::new_default();
    open_actions(&mut app);
    type_text(&mut app, "split");
    let rows = palette(&app).rows.clone();
    assert!(rows.len() >= 2, "{rows:?}");
    assert_eq!(palette(&app).selected, 0);
    // Down moves the highlight; the text stays as typed. Up from the first wraps to the last.
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">split");
    assert_eq!(palette(&app).selected, 1);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(palette(&app).selected, rows.len() - 1, "wraps around");
    // Tab puts the highlighted command in the box, to add arguments.
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    let crate::palette::Action::Command { line, .. } = &rows[1].action else {
        panic!("{:?}", rows[1]);
    };
    let line = line.clone();
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(palette(&app).text().trim_end(), format!(">{line}"));
}

#[test]
fn the_palette_offers_the_tab_s_commands_first() {
    let mut app = App::new_default();
    app.execute("tab.goto", vec!["settings".into()]).unwrap();
    assert!(app.palette_items("")[0].id.0.starts_with("settings."));
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    assert!(!app.palette_items("")[0].id.0.starts_with("settings."));
    // Names are searched too: `sql ro` finds both.
    let ids: Vec<String> = app
        .palette_items("sql ro")
        .into_iter()
        .map(|s| s.id.0)
        .take(2)
        .collect();
    assert!(ids.contains(&"sql.rollback".to_string()), "{ids:?}");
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
    let search = target(&app, &HintAction::Command("goto.file".into()));
    click(&mut app, search.x + 1, search.y);
    assert_eq!(palette(&app).text(), "");

    // In the palette, the hint to leave it is a key: Esc.
    draw(&mut app);
    let back = target(
        &app,
        &HintAction::Keys(vec![KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)]),
    );
    click(&mut app, back.x, back.y);
    assert!(matches!(app.mode, Mode::Normal));

    draw(&mut app);
    let actions = target(&app, &HintAction::Command("palette.open".into()));
    click(&mut app, actions.x + actions.width - 1, actions.y);
    assert_eq!(palette(&app).text(), ">");
}

fn right_click(app: &mut App, column: u16, row: u16) {
    app.handle_mouse_at(
        mouse(MouseEventKind::Down(MouseButton::Right), column, row),
        Instant::now(),
    );
}

#[test]
fn right_click_opens_the_pane_menu_at_the_pointer_and_its_shortcuts_run_entries() {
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
    assert!(shown.contains("select all") && !shown.contains("all actions…"));

    // Ctrl+A selects all; typing then replaces it.
    press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
    assert!(matches!(app.mode, Mode::Normal));
    type_text(&mut app, "replaced");
    let shown = screen(&mut app);
    assert!(shown.contains("replaced") && !shown.contains("hello world"));

    // Esc closes it, and so does a click elsewhere.
    right_click(&mut app, at.0, at.1);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    right_click(&mut app, at.0, at.1);
    click(&mut app, pane.x + 1, pane.bottom() - 2);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn shift_f10_opens_a_context_menu_without_global_commands() {
    let mut app = App::new_default();
    app.execute("subtab.new", Vec::new()).unwrap();
    draw(&mut app);
    press(&mut app, KeyCode::F(10), KeyModifiers::SHIFT);
    let Mode::Context(menu) = &app.mode else {
        panic!("Shift+F10 opened no menu: {:?}", app.mode);
    };
    assert_eq!(menu.count(), menu.items.len());
    assert!(!menu
        .items
        .iter()
        .any(|item| item.command.as_str() == "palette.open"));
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
    app.run_cmdline("run make");
    let (message, _) = app.status.clone().expect("a status message");
    assert_eq!(
        message,
        "unknown command: run — did you mean term run or sql run?"
    );
}

/// The labels of the palette's rows, and the signature.
fn suggestions(app: &App) -> (Vec<String>, Option<String>) {
    (palette_labels(app), palette(app).signature.clone())
}

fn bar_text(app: &App) -> String {
    palette(app).text()
}

#[test]
fn the_palette_finds_names_as_you_type_and_tab_fills_them_in() {
    let mut app = App::new_default();
    app.focus = Focus::Center;
    open_actions(&mut app);
    type_text(&mut app, "spl");
    let rows = palette(&app).rows.clone();
    assert!(rows[0].label.starts_with("Split"), "{rows:?}");
    let shown = screen(&mut app);
    assert!(shown.contains("Split"), "titles are shown:\n{shown}");

    // `git ` is a search among git's commands; Tab fills one in.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, ">git ");
    let details: Vec<String> = palette(&app)
        .rows
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert!(
        details.iter().any(|d| d.starts_with("git commit")),
        "{details:?}"
    );
    assert!(palette(&app).signature.is_none());

    // Tab on a command that takes arguments adds a space, and the arguments are shown.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, ">session load");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), ">session load ");
    let (_, signature) = suggestions(&app);
    assert_eq!(
        signature.as_deref(),
        Some("session load <session>  Load session")
    );
    assert!(screen(&mut app).contains("session load <session>"));
}

#[test]
fn the_palette_completes_tab_names_and_project_files() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    app.focus = Focus::Center;
    open_actions(&mut app);
    type_text(&mut app, "tab c");
    let (names, _) = suggestions(&app);
    assert_eq!(names, ["code"]);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(bar_text(&app), ">tab code");

    // The files arrive from a worker thread; the list fills in when they do.
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, ">open main.r");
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
    assert_eq!(bar_text(&app), ">open src/main.rs");
    // Enter on a value runs the line.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(screen(&mut app).contains("main.rs"));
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
    use crate::persist::files_watch;
    assert_eq!(files_watch(""), Ok(None));
    assert_eq!(files_watch("[files]\nwatch = false\n"), Ok(Some(false)));
    assert!(files_watch("[files]\nwatch = 1\n").is_err());
}

#[test]
fn alt_o_opens_the_workspace_picker_and_open_folder_asks_for_one() {
    if rerun_with_isolated_home(
        "tests::alt_o_opens_the_workspace_picker_and_open_folder_asks_for_one",
    ) {
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let _guard = crate::workspaces::test_data_dir(data.path());
    let root = TempFile::new("a.txt", "");
    let mut app = App::new_with_root(&root.dir);
    app.session_name = crate::workspaces::session_for_folder(&app.files_root());
    crate::workspaces::remember(app.workspace_place());
    press(&mut app, KeyCode::Char('o'), KeyModifiers::ALT);
    let Mode::Workspaces(state) = &app.mode else {
        panic!("no picker: {:?}", app.mode.label());
    };
    let labels: Vec<String> = state.choices.iter().map(|c| c.label()).collect();
    assert_eq!(labels[0], "🗀 Open local folder…");
    assert_eq!(labels[1], "⇄ Connect to host…");
    assert_eq!(labels[2], "◆ Save session as…");
    assert_eq!(labels[3], "＋ New session…");
    assert!(
        labels.iter().any(|l| l.contains(" (open)  ·")),
        "the open workspace is listed: {labels:?}"
    );
    let text = screen(&mut app);
    assert!(text.contains("Open a workspace"), "{text}");
    // Enter on Open folder: the command line, ready for a folder next to this one.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let text = bar_text(&app);
    assert!(text.starts_with(">workspace open "), "{text}");
    assert!(text.ends_with('/'), "{text}");
}

#[cfg(unix)]
#[test]
fn workspace_open_recognizes_the_active_folder_under_an_alias() {
    if rerun_with_isolated_home("tests::workspace_open_recognizes_the_active_folder_under_an_alias")
    {
        return;
    }
    let here = TempFile::new("a.txt", "");
    let alias = here.dir.join("alias");
    std::os::unix::fs::symlink(&here.dir, &alias).unwrap();
    let mut app = App::new_with_root(&alias);
    app.session_name = crate::workspaces::session_for_folder(&app.files_root());
    app.workspace_open(&here.dir);
    assert!(app.switch_to.is_none());
    assert!(status_text(&app).unwrap_or_default().ends_with("is open"));
}

#[test]
fn workspace_open_switches_to_the_folders_own_session() {
    if rerun_with_isolated_home("tests::workspace_open_switches_to_the_folders_own_session") {
        return;
    }
    let here = TempFile::new("a.txt", "");
    let there = TempFile::new("b.txt", "");
    let mut app = App::new_with_root(&here.dir);
    app.session_name = crate::workspaces::session_for_folder(&app.files_root());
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
    let to = app.switch_to.as_ref().unwrap_or_else(|| {
        panic!(
            "switches; status: {:?}; mode: {}",
            status_text(&app),
            app.mode.label()
        )
    });
    let folder = std::fs::canonicalize(&there.dir).unwrap();
    assert_eq!(
        to.session,
        crate::workspaces::session_for_folder(to.folder.as_deref().unwrap())
    );
    assert_eq!(
        std::fs::canonicalize(to.folder.as_ref().unwrap()).unwrap(),
        folder
    );
    assert!(app.quit, "the main loop starts the folder");
}

#[test]
fn workspace_open_leaves_unopenable_saved_folder_sessions_untouched() {
    if rerun_with_isolated_home(
        "tests::workspace_open_leaves_unopenable_saved_folder_sessions_untouched",
    ) {
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let spellings = vec![real.clone()];
    // Alias semantics are Unix-specific; the real-path cases run on Windows too.
    #[cfg(unix)]
    let spellings = {
        let mut spellings = spellings;
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        spellings.push(alias);
        spellings
    };

    for invalid in [true, false] {
        for spelling in &spellings {
            let name = crate::workspaces::session_for_folder(spelling);
            let path = robotou_core::session::session_path(&name).unwrap();
            let mut saved = App::new_with_root(spelling);
            let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&name).unwrap();
            saved.persist = true;
            saved.session_name = name.clone();
            saved.session_lock = Some(lock);
            saved.save_now().unwrap();
            drop(saved);
            if invalid {
                std::fs::write(&path, b"not json").unwrap();
            } else {
                let mut file: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                let files = file["panes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|pane| {
                        pane.get("kind") == Some(&serde_json::json!(robotou_core::PaneKind::Files))
                    })
                    .unwrap();
                files["state"].as_object_mut().unwrap().remove("root");
                std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
            }
            let bytes = std::fs::read(&path).unwrap();

            let mut app = App::new_with_root(root.path());
            app.session_name = "unrelated".into();
            app.workspace_open(spelling);
            let to = app.switch_to.take().unwrap_or_else(|| {
                panic!(
                    "unopenable {name} should still be opened: {:?}",
                    status_text(&app)
                )
            });
            assert_eq!(to.session, name);
            let mut desk = crate::desk::Desk::default();
            desk.open(&mut app, to);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let notice = status_text(&app).unwrap_or_default();
            if invalid {
                assert!(
                    notice.contains("saved session was invalid; started fresh"),
                    "{notice}"
                );
            } else {
                assert!(notice.contains("not saved over it"), "{notice}");
            }

            drop(app);
            let busy = crate::workspaces::SessionLock::acquire(&name).unwrap();
            let mut refused = App::new_with_root(root.path());
            refused.session_name = "unrelated".into();
            refused.workspace_open(spelling);
            assert!(refused.switch_to.is_none());
            assert!(status_text(&refused)
                .unwrap_or_default()
                .contains(&format!("session {name} is open")));
            drop(busy);
        }
    }
}

#[test]
fn workspace_open_parks_a_named_session_instead_of_retargeting_it() {
    if rerun_with_isolated_home(
        "tests::workspace_open_parks_a_named_session_instead_of_retargeting_it",
    ) {
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let here = TempFile::new("a.txt", "");
    let there = TempFile::new("b.txt", "");
    let mut app = App::new_with_root(&here.dir);
    app.execute("session.save", vec!["kept-name".into()])
        .unwrap();
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);

    app.execute(
        "workspace.open",
        vec![there.dir.to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(
        app.session_name,
        crate::workspaces::session_for_folder(&real_path(&there.dir))
    );
    assert_eq!(real_path(&app.files_root()), real_path(&there.dir));
    assert!(app.desk.tabs.iter().any(|tab| tab.name == "kept-name"));

    app.session_load("kept-name").unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, "kept-name");
    assert_eq!(real_path(&app.files_root()), real_path(&here.dir));
}

/// `path` as robotou names a folder it opens: Windows also has short names (`RUNNER~1`).
fn real_path(path: &std::path::Path) -> PathBuf {
    crate::workspaces::strip_verbatim(std::fs::canonicalize(path).unwrap())
}

#[test]
fn hot_workspaces_keep_unsaved_buffers_locks_and_slot_identity() {
    const CHILD: &str = "ROBOTOU_HOT_WORKSPACES_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("tests::hot_workspaces_keep_unsaved_buffers_locks_and_slot_identity")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("draft.txt");
    std::fs::write(&path, "original").unwrap();
    let mut app = App::new_with_root(root.path());
    app.execute("session.save", vec!["alpha".into()]).unwrap();
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);
    let first = app.desk.id;
    app.open_file(path.clone());
    type_text(&mut app, "draft-A");
    app.execute("session.new", vec!["beta".into()]).unwrap();
    assert!(!app.quit);
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, "beta");
    assert_ne!(app.desk.id, first);
    assert_eq!(app.files_root(), root.path());
    assert!(crate::workspaces::SessionLock::acquire("ALPHA").is_err());
    assert!(screen(&mut app).contains("alpha*"));
    assert!(app.unsaved_files().is_empty());
    app.open_file(path.clone());
    type_text(&mut app, "draft-B");
    app.execute("session.load", vec!["ALPHA".into()]).unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.desk.id, first);
    assert!(screen(&mut app).contains("draft-Aoriginal"));
    app.execute("session.rename", vec!["alpha".into(), "renamed".into()])
        .unwrap();
    assert_eq!(app.desk.id, first);
    app.execute("session.next", vec![]).unwrap();
    assert!(desk.poll(&mut app));
    assert!(screen(&mut app).contains("draft-Boriginal"));
    assert_eq!(crate::workspaces::last_session(), "beta");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
    assert!(desk.resume(&mut app));
    assert_eq!(app.session_name, "renamed");
    assert_eq!(app.desk.tabs.len(), 1);
    assert!(crate::workspaces::SessionLock::acquire("beta").is_ok());
}

#[test]
fn restored_terminal_follows_workspace_changes_but_preserves_shell_subdirectories() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let sub = root.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    for stale in [true, false] {
        let mut file = App::new_with_root(root.path()).capture();
        let term = file
            .panes
            .iter_mut()
            .find(|r| r.kind == PaneKind::Terminal)
            .unwrap();
        term.state = serde_json::json!({
            "root": if stale { other.path() } else { root.path() },
            "sessions": [{"name":"shell", "cwd": if stale { other.path() } else { &sub }, "kept":"old"}]
        });
        let restored = App::from_session(file, "test", Keymap::defaults());
        let state = restored.panes[&restored.docks.terminal].save_state();
        assert_eq!(state["root"], serde_json::json!(root.path()));
        assert_eq!(
            state["sessions"][0]["cwd"],
            serde_json::json!(if stale { root.path() } else { &sub })
        );
        assert_eq!(state["sessions"][0]["kept"].is_null(), stale);
    }
}

#[test]
fn named_session_keeps_its_local_folder_when_other_folders_open() {
    const CHILD_PROCESS: &str = "ROBOTOU_NAMED_LOCAL_FOLLOWS_CHILD";
    if std::env::var_os(CHILD_PROCESS).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("tests::named_session_keeps_its_local_folder_when_other_folders_open")
            .args(["--exact", "--nocapture"])
            .env(CHILD_PROCESS, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "isolated named local session regression ended {status}"
        );
        return;
    }

    const NAME: &str = "local-follows-window";
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let child = real_path(&child);
    let parent_path = real_path(parent.path());

    let mut app = App::new_with_root(&child);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    app.persist = true;
    app.session_name = NAME.into();
    app.session_lock = Some(lock);
    app.save_now().unwrap();
    app.execute(
        "workspace.open",
        vec![parent_path.to_string_lossy().into_owned()],
    )
    .unwrap();
    let mut next = app.switch_to.take().expect("parent switch");
    assert_eq!(
        next.session,
        crate::workspaces::session_for_folder(&parent_path)
    );
    assert!(next.lock.is_some());
    drop(app);

    std::env::set_current_dir(next.folder.as_ref().unwrap()).unwrap();
    let app = crate::persist::start(&next.session, next.fresh, None, next.lock.take());
    assert_eq!(real_path(&app.files_root()), parent_path);
    app.save_now().unwrap();
    drop(app);

    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    let mut app = crate::persist::start(NAME, false, None, Some(lock));
    assert_eq!(real_path(&app.files_root()), child);
    app.execute("workspace.open", vec![child.to_string_lossy().into_owned()])
        .unwrap();
    let mut next = app.switch_to.take().expect("child switch");
    assert_eq!(next.session, crate::workspaces::session_for_folder(&child));
    drop(app);

    std::env::set_current_dir(next.folder.as_ref().unwrap()).unwrap();
    let app = crate::persist::start(&next.session, next.fresh, None, next.lock.take());
    assert_eq!(real_path(&app.files_root()), child);
    app.save_now().unwrap();
    drop(app);

    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    let app = crate::persist::start(NAME, false, None, Some(lock));
    assert_eq!(real_path(&app.files_root()), child);
    drop(app);

    // Automatic sessions still change identity with the folder.
    let automatic = crate::workspaces::session_for_folder(&parent_path);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&automatic).unwrap();
    let mut app = App::new_with_root(&parent_path);
    app.persist = true;
    app.session_name = automatic.clone();
    app.session_lock = Some(lock);
    app.save_now().unwrap();
    app.execute("workspace.open", vec![child.to_string_lossy().into_owned()])
        .unwrap();
    let next = app.switch_to.as_ref().expect("automatic child switch");
    assert_ne!(next.session, automatic);
    assert_eq!(next.session, crate::workspaces::session_for_folder(&child));
    assert!(next.lock.is_some());
}

#[test]
fn opening_a_folder_asks_for_unsaved_text() {
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let file = child.join("note.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&child);
    app.open_file(file);
    app.execute("editor.insert_text", vec!["unsaved ".into()])
        .unwrap();

    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(app.switch_to.is_none());
    assert!(crate::confirm::asked(&app).contains("Leave this workspace?"));

    app.answer_confirm(true);
    let switched = app.switch_to.expect("agreeing switches");
    assert_eq!(switched.folder, Some(real_path(parent.path())));
}

#[test]
fn opening_a_folder_defaults_to_cancel_and_y_goes_ahead() {
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let file = child.join("note.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&child);
    app.open_file(file);
    app.execute("editor.insert_text", vec!["unsaved ".into()])
        .unwrap();

    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(crate::confirm::asked(&app).contains("note.txt"));
    // Enter again presses Cancel, chosen at first: nothing is lost by a key pressed twice.
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app.switch_to.is_none());

    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(
        app.switch_to
            .as_ref()
            .and_then(|switch| switch.folder.clone()),
        Some(real_path(parent.path())),
        "status: {:?}",
        status_text(&app)
    );
}

#[test]
fn esc_cancels_switching_folders_and_the_next_open_asks_again() {
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let file = child.join("note.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&child);
    app.open_file(file);
    app.execute("editor.insert_text", vec!["unsaved ".into()])
        .unwrap();
    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));

    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(app.switch_to.is_none());
    assert!(crate::confirm::asked(&app).contains("note.txt"));
}

#[test]
fn open_folder_and_quit_questions_do_not_confirm_each_other() {
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let file = child.join("note.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&child);
    app.open_file(file);
    app.execute("editor.insert_text", vec!["unsaved ".into()])
        .unwrap();

    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(crate::confirm::asked(&app).contains("Leave this workspace?"));
    app.execute("app.quit", Vec::new()).unwrap();
    assert!(!app.quit);
    assert!(crate::confirm::asked(&app).contains("Quit robotou?"));
    app.answer_confirm(false);

    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    assert!(app.switch_to.is_none());
    assert!(crate::confirm::asked(&app).contains("note.txt"));
}

#[test]
fn double_clicking_the_root_stays_put_and_explicit_open_asks_first() {
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let file = child.join("note.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&child);
    app.open_file(file);
    app.execute("editor.insert_text", vec!["unsaved ".into()])
        .unwrap();
    screen(&mut app);
    let inner = app.pane_inner(app.docks.files).unwrap();
    let at = Instant::now();
    for (offset, kind) in [
        (0, MouseEventKind::Down(MouseButton::Left)),
        (20, MouseEventKind::Up(MouseButton::Left)),
        (100, MouseEventKind::Down(MouseButton::Left)),
        (120, MouseEventKind::Up(MouseButton::Left)),
    ] {
        app.handle_mouse_at(
            mouse(kind, inner.x + 1, inner.y),
            at + Duration::from_millis(offset),
        );
    }
    assert!(app.switch_to.is_none());
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(real_path(&app.files_root()), real_path(&child));
    app.execute(
        "workspace.open",
        vec![parent.path().to_string_lossy().into_owned()],
    )
    .unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Leave this workspace?") && asked.contains("note.txt"),
        "{asked}"
    );

    screen(&mut app);
    let (x, y) = crate::confirm::yes_button(&app);
    click(&mut app, x, y);
    let switched = app.switch_to.expect("the button goes ahead");
    assert_eq!(switched.folder, Some(real_path(parent.path())));
}

#[test]
fn quit_from_the_menu_asks_and_the_box_answers_by_key_or_mouse() {
    for by_mouse in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let child = parent.path().join(if by_mouse { "mouse" } else { "keys" });
        std::fs::create_dir(&child).unwrap();
        let file = child.join("note.txt");
        std::fs::write(&file, "saved\n").unwrap();
        let mut app = App::new_with_root(&child);
        app.open_file(file);
        app.execute("editor.insert_text", vec!["unsaved ".into()])
            .unwrap();
        if by_mouse {
            screen(&mut app);
            let file_menu = rect_of(&app, &Hit::Menu(0));
            click(&mut app, file_menu.x + 1, file_menu.y);
            let (area, row) = match &app.mode {
                Mode::Context(menu) => (
                    menu.area(app.screen),
                    menu.items
                        .iter()
                        .position(|item| item.command.as_str() == "app.quit")
                        .unwrap(),
                ),
                other => panic!("no File menu: {other:?}"),
            };
            click(&mut app, area.x + 2, area.y + 1 + row as u16);
        } else {
            press(&mut app, KeyCode::Char('f'), KeyModifiers::ALT);
            let quit = match &app.mode {
                Mode::Context(menu) => menu
                    .items
                    .iter()
                    .find(|item| item.command.as_str() == "app.quit")
                    .and_then(|item| item.key.chars().next())
                    .unwrap(),
                other => panic!("no File menu: {other:?}"),
            };
            press(&mut app, KeyCode::Char(quit), KeyModifiers::NONE);
        }
        assert!(!app.quit);
        assert!(crate::confirm::asked(&app).contains("note.txt"));
        if by_mouse {
            screen(&mut app);
            let (x, y) = crate::confirm::yes_button(&app);
            click(&mut app, x, y);
        } else {
            press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        }
        assert!(app.quit);
    }
}

fn picker_metadata(name: &str) -> crate::workspaces::SessionMetadata {
    crate::workspaces::SessionMetadata {
        name: name.into(),
        session_id: None,
        saved_unix_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        pane_count: 4,
        file_count: 2,
        local_root: None,
        missing_local_root: false,
        remote_target: Some("dev".into()),
        remote_root: Some("/日".into()),
    }
}

#[test]
fn workspace_picker_renders_session_metadata_and_quick_actions() {
    let mut app = App::new_default();
    let mut missing = picker_metadata("missing");
    missing.local_root = Some(PathBuf::from("missing-folder"));
    missing.missing_local_root = true;
    missing.remote_target = None;
    missing.remote_root = None;
    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![
            crate::workspaces::Choice::SaveSessionAs,
            crate::workspaces::Choice::NewSession,
            crate::workspaces::Choice::Session {
                name: "work".into(),
                open: true,
                metadata: Some(picker_metadata("work")),
            },
            crate::workspaces::Choice::Session {
                name: "missing".into(),
                open: false,
                metadata: Some(missing),
            },
        ],
        ..Default::default()
    });
    let (rows, _) = screen_rows(&mut app);
    let screen = rows.join("\n");
    assert!(screen.contains("Save session as…"), "{screen}");
    assert!(screen.contains("New session…"), "{screen}");
    assert!(screen.contains("(open)"), "{screen}");
    assert!(screen.contains("4 panes · 2 files"), "{screen}");
    assert!(screen.contains("⇄ dev:/"), "{screen}");
    assert!(screen.contains('日'), "{screen}");
    assert!(screen.contains("[missing] missing-folder"), "{screen}");

    let mut terminal = Terminal::new(TestBackend::new(32, 10)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    assert_eq!(terminal.backend().buffer().area.width, 32);
}

#[test]
fn workspace_picker_keys_run_quick_actions_rename_and_delete_confirmation() {
    let mut app = App::new_default();
    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![crate::workspaces::Choice::SaveSessionAs],
        ..Default::default()
    });
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">session save ");

    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![crate::workspaces::Choice::NewSession],
        ..Default::default()
    });
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">session new ");

    let session = crate::workspaces::Choice::Session {
        name: "team-work".into(),
        open: false,
        metadata: Some(picker_metadata("team-work")),
    };
    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![session.clone()],
        ..Default::default()
    });
    press(&mut app, KeyCode::F(2), KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), ">session rename team-work ");

    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![session],
        ..Default::default()
    });
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    let asked = crate::confirm::asked(&app);
    assert!(asked.contains("Delete session team-work?"), "{asked}");
    assert!(asked.contains("permanently deleted"), "{asked}");
}

#[test]
fn status_bar_shows_only_named_session_badges() {
    let mut app = App::new_default();
    app.persist = true;
    app.session_name = "team-work".into();
    let (rows, _) = screen_rows(&mut app);
    assert!(rows[28].contains("◆ team-work"), "{}", rows[28]);

    app.session_name = "folder-project-12345678".into();
    let (rows, _) = screen_rows(&mut app);
    assert!(!rows[28].contains('◆'), "{}", rows[28]);
}

#[test]
fn a_workspace_switch_asks_and_the_box_answers_by_key_or_mouse() {
    if rerun_with_isolated_home(
        "tests::a_workspace_switch_asks_and_the_box_answers_by_key_or_mouse",
    ) {
        return;
    }
    for by_mouse in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let child = parent.path().join(if by_mouse { "mouse" } else { "keys" });
        let other = parent.path().join("other");
        std::fs::create_dir(&child).unwrap();
        std::fs::create_dir(&other).unwrap();
        let file = child.join("note.txt");
        std::fs::write(&file, "saved\n").unwrap();
        let mut app = App::new_with_root(&child);
        app.open_file(file);
        app.execute("editor.insert_text", vec!["unsaved ".into()])
            .unwrap();
        let choice = crate::workspaces::Choice::Recent {
            place: crate::workspaces::Place::Local(other.clone()),
            current: false,
            metadata: None,
        };
        app.mode = Mode::Workspaces(crate::workspaces::PickerState {
            choices: vec![choice.clone()],
            ..Default::default()
        });
        if by_mouse {
            screen(&mut app);
            let area = ui::popup_area(app.screen);
            click(&mut app, area.x + 2, area.y + 2);
        } else {
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        }
        assert!(app.switch_to.is_none());
        assert!(
            matches!(app.mode, Mode::Confirm(_)),
            "status: {:?}; mode: {}",
            status_text(&app),
            app.mode.label()
        );
        assert!(crate::confirm::asked(&app).contains("note.txt"));
        if by_mouse {
            screen(&mut app);
            let (x, y) = crate::confirm::yes_button(&app);
            click(&mut app, x, y);
        } else {
            press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        }
        let switch = app.switch_to.unwrap();
        assert_eq!(
            switch.session,
            crate::workspaces::session_for_folder(&real_path(&other))
        );
        assert_eq!(switch.folder, Some(real_path(&other)));
    }
}

#[test]
fn a_failed_session_save_keeps_the_current_workspace_running() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(root.path());
    app.persist = true;
    app.session_name = "../cannot-save".into();
    let active = app.ws.active;
    let pane_count = app.panes.len();
    app.switch_workspace(crate::workspaces::Switch {
        session: "next".into(),
        lock: None,
        folder: Some(other.path().to_path_buf()),
        fresh: true,
        recent_remote: None,
    });
    assert!(!app.quit);
    assert!(app.switch_to.is_none());
    assert_eq!(app.ws.active, active);
    assert_eq!(app.panes.len(), pane_count);
    assert!(status_text(&app)
        .unwrap_or_default()
        .contains("could not be saved"));
}

#[test]
fn quit_and_workspace_switch_questions_do_not_confirm_each_other() {
    if rerun_with_isolated_home(
        "tests::quit_and_workspace_switch_questions_do_not_confirm_each_other",
    ) {
        return;
    }
    let parent = tempfile::tempdir().unwrap();
    let child = parent.path().join("child");
    let other = parent.path().join("other");
    std::fs::create_dir(&child).unwrap();
    std::fs::create_dir(&other).unwrap();
    let file = child.join("note.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&child);
    app.open_file(file);
    app.execute("editor.insert_text", vec!["unsaved ".into()])
        .unwrap();
    let choice = crate::workspaces::Choice::Recent {
        place: crate::workspaces::Place::Local(other),
        current: false,
        metadata: None,
    };
    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![choice.clone()],
        ..Default::default()
    });
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.switch_to.is_none());
    assert!(
        matches!(app.mode, Mode::Confirm(_)),
        "status: {:?}; mode: {}",
        status_text(&app),
        app.mode.label()
    );
    assert!(crate::confirm::asked(&app).contains("Leave this workspace?"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    press(&mut app, KeyCode::Char('f'), KeyModifiers::ALT);
    let quit = match &app.mode {
        Mode::Context(menu) => menu
            .items
            .iter()
            .find(|item| item.command.as_str() == "app.quit")
            .and_then(|item| item.key.chars().next())
            .unwrap(),
        other => panic!("no File menu: {other:?}"),
    };
    press(&mut app, KeyCode::Char(quit), KeyModifiers::NONE);
    assert!(!app.quit);
    assert!(crate::confirm::asked(&app).contains("Quit robotou?"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    app.mode = Mode::Workspaces(crate::workspaces::PickerState {
        choices: vec![choice],
        ..Default::default()
    });
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.switch_to.is_none());
    assert!(crate::confirm::asked(&app).contains("Leave this workspace?"));
}

#[test]
fn navigation_at_the_file_tree_root_keeps_the_workspace() {
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
    for key in [KeyCode::Home, KeyCode::Backspace, KeyCode::Enter] {
        press(&mut app, key, KeyModifiers::NONE);
        assert!(app.switch_to.is_none());
        assert_eq!(real_path(&app.files_root()), real_path(project.path()));
    }
}

#[test]
fn files_root_is_not_previewed_or_opened_outside() {
    let project = tempfile::tempdir().unwrap();
    let child = project.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let mut app = App::new_with_root(&child);
    press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
    press(&mut app, KeyCode::Home, KeyModifiers::NONE);

    assert_eq!(
        app.execute("file.preview", Vec::new())
            .unwrap_err()
            .to_string(),
        "focus a file or give its path"
    );
    assert_eq!(
        app.execute("file.open_outside", Vec::new())
            .unwrap_err()
            .to_string(),
        "focus a file or give its path"
    );
    assert!(app.outside_job.is_none());
}

#[test]
fn removed_workspace_commands_cannot_trigger_a_switch() {
    let mut app = App::new_default();
    for command in ["workspace.parent", "workspace.parent_selected"] {
        assert!(app.execute(command, vec![]).is_err());
        assert!(app.switch_to.is_none());
    }
}

#[test]
fn quick_new_commands_stay_in_their_addon_window() {
    let mut app = App::new_default();
    app.open_menu(0);
    let Mode::Context(menu) = &app.mode else {
        panic!("File menu missing")
    };
    for name in ["mail", "calendar", "todo"] {
        let id = format!("{name}.new");
        let included = name != "mail" || cfg!(feature = "mail");
        assert!(!menu.items.iter().any(|item| item.command.as_str() == id));
        assert!(!app
            .palette_items("")
            .iter()
            .any(|item| item.id.as_str() == id));
        assert_eq!(app.registry.get(&id).is_some(), included);
        if included {
            assert_eq!(
                app.registry
                    .find_slash(&format!("{name} new"))
                    .unwrap()
                    .id
                    .as_str(),
                id
            );
        }
    }
}

#[cfg(feature = "mail")]
#[test]
fn quick_new_in_mail_actions_opens_the_mail_composer() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["me@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let reader = app.focused_id();
    app.panes.insert(
        reader,
        Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
            "example".into(),
        )),
    );
    app.close_modal();
    draw(&mut app);
    let rect = rect_of(
        &app,
        &Hit::AddonLauncher {
            addon: "mail".into(),
            launcher: "mail".into(),
        },
    );
    let at = (rect.x + 1, rect.y);
    assert!(!app.tooltip_at(at).unwrap().join(" ").contains("New email"));
    click(&mut app, at.0, at.1);
    draw(&mut app);
    let button = rect_of(&app, &Hit::AddonAction("mail.new".into()));
    assert_eq!(button.y, ui::modal_area(app.screen, app.hint_row()).inner.y);
    assert!(app
        .addon_menu()
        .unwrap()
        .items
        .iter()
        .any(|i| i.command.as_str() == "sync.calendar_setup"));
    click(&mut app, button.x, button.y);
    assert_eq!(app.focused_id(), reader);
    assert!(screen(&mut app).contains("New message from"));
    assert_eq!(app.boxes[&Launcher::Mail].pane_ids().len(), 2);
}

#[test]
fn the_file_menu_keeps_file_actions_and_sessions_owns_workspace_commands() {
    let mut app = App::new_default();
    screen(&mut app);
    let menu = rect_of(&app, &Hit::Menu(0));
    click(&mut app, menu.x + 1, menu.y);
    let Mode::Context(open) = &app.mode else {
        panic!("no menu");
    };
    let commands: Vec<&str> = open.items.iter().map(|i| i.command.as_str()).collect();
    assert!(
        commands.contains(&"workspace.open_local_prompt"),
        "{commands:?}"
    );
    assert!(!commands.contains(&"workspace.open_prompt"), "{commands:?}");
    assert!(commands.contains(&"editor.save"));
    assert!(commands
        .iter()
        .all(|cmd| !cmd.starts_with("session")
            && !matches!(*cmd, "workspace.pick" | "workspace.prune")));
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
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('i'), KeyModifiers::ALT);
    let Mode::Context(sessions) = &app.mode else {
        panic!("no Sessions menu")
    };
    assert_eq!(sessions.bar, Some(6));
    let commands: Vec<_> = sessions
        .items
        .iter()
        .map(|row| row.command.as_str())
        .collect();
    let mut expected = vec![
        "",
        "workspace.open_local_prompt",
        "remote.open",
        "workspace.pick",
        "",
        "session.prev",
        "session.next",
    ];
    #[cfg(any(target_os = "linux", windows))]
    expected.push("session.popout");
    expected.extend([
        "",
        "session.new_prompt",
        "session.manage",
        "",
        "sessions.open",
        "session.activity",
    ]);
    #[cfg(target_os = "linux")]
    expected.push("session.connections");
    assert_eq!(commands, expected);
    let recent = commands
        .iter()
        .position(|command| *command == "workspace.pick")
        .unwrap();
    assert_eq!(sessions.keys[recent], "Alt+O");
    let index = |command: &str| {
        commands
            .iter()
            .position(|candidate| *candidate == command)
            .unwrap()
    };
    let headings: Vec<_> = commands
        .iter()
        .enumerate()
        .filter_map(|(i, command)| command.is_empty().then_some(i))
        .collect();
    let local = index("workspace.open_local_prompt");
    let previous = index("session.prev");
    let next = index("session.next");
    let recent = index("workspace.pick");
    assert!(headings.iter().all(|i| sessions.dimmed[*i]));
    assert!(sessions.dimmed[previous] && sessions.dimmed[next]);
    assert_eq!(sessions.selected, local);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert!(
        matches!(&app.mode, Mode::Context(menu) if menu.selected == previous),
        "Down skips the Switch heading"
    );
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert!(matches!(&app.mode, Mode::Context(menu) if menu.selected == recent));
    // Headings have no mnemonic and arrows skip them; 'r' picks recent and running.
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Workspaces(_)));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    let menu = rect_of(&app, &Hit::Menu(6));
    click(&mut app, menu.x + 1, menu.y);
    assert!(matches!(&app.mode, Mode::Context(m) if m.bar == Some(6)));
    app.execute("session.manage", vec![]).unwrap();
    let Mode::Context(manage) = &app.mode else {
        panic!("missing session management")
    };
    for id in [
        "session.save_prompt",
        "session.rename_prompt",
        "session.delete_prompt",
        "workspace.prune",
    ] {
        assert!(manage.items.iter().any(|row| row.command.as_str() == id));
    }
}

#[test]
fn menus_show_keys_dim_what_does_not_apply_and_arrows_move_between_them() {
    let mut app = App::new_default();
    screen(&mut app);
    // From the files panel, where editor entries do nothing.
    press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
    assert_eq!(app.focus, Focus::Dock(DockKind::Files));
    // Alt+V opens View under its word, with the preset's keys.
    press(&mut app, KeyCode::Char('v'), KeyModifiers::ALT);
    let Mode::Context(view) = &app.mode else {
        panic!("no menu")
    };
    assert_eq!(view.bar, Some(2));
    assert_eq!(view.at.0, rect_of(&app, &Hit::Menu(2)).x);
    let files = view
        .items
        .iter()
        .position(|i| i.command.as_str() == "panel.toggle_files")
        .unwrap();
    assert_eq!(view.keys[files], "Alt+1");
    let shown = screen(&mut app);
    assert!(
        shown.contains("Files panel") && shown.contains("Alt+1"),
        "{shown}"
    );
    // → goes to Go; the line entry needs an editor.
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    let Mode::Context(go) = &app.mode else {
        panic!("no menu")
    };
    assert_eq!(go.bar, Some(3));
    let line = go
        .items
        .iter()
        .position(|i| i.command.as_str() == "palette.open :")
        .unwrap();
    assert!(go.dimmed[line]);
    let symbol = go
        .items
        .iter()
        .position(|i| i.command.as_str() == "palette.open @")
        .unwrap();
    assert!(!go.dimmed[symbol]);
    // An entry with arguments runs with them: the palette on `@`.
    let letter = go.items[symbol].key.chars().next().unwrap();
    press(&mut app, KeyCode::Char(letter), KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), "@");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    // A click on another word while a menu is open opens that one.
    press(&mut app, KeyCode::Char('h'), KeyModifiers::ALT);
    let run = rect_of(&app, &Hit::Menu(4));
    click(&mut app, run.x + 1, run.y);
    assert!(matches!(&app.mode, Mode::Context(m) if m.bar == Some(4)));
}

#[test]
fn session_manager_mouse_filter_consumes_digits_and_escape_restores_editor() {
    let mut app = App::new_default();
    let desk = crate::desk::Desk::default();
    desk.sync(&mut app);
    let focus = app.focused_id();
    let layout = app.ws.active_tab().layout.pane_ids();
    draw_sized(&mut app, 120, 32);
    let button = rect_of(&app, &Hit::Launcher("sessions"));
    assert_eq!(button.y, rect_of(&app, &Hit::Launcher("db")).y);
    click(&mut app, button.x + 1, button.y);
    assert_eq!(app.modal, Some(Launcher::Sessions));
    let text = screen_sized(&mut app, 120, 32);
    let (y, row) = text
        .lines()
        .enumerate()
        .find(|(_, row)| row.contains("[Ctrl+F Filter]"))
        .unwrap();
    let x = row.split_once("[Ctrl+F Filter]").unwrap().0.chars().count();
    click(&mut app, x as u16 + 2, y as u16);
    type_text(&mut app, "123");
    assert!(screen_sized(&mut app, 120, 32).contains("/ 123"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, Some(Launcher::Sessions));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, None);
    assert_eq!(app.focused_id(), focus);
    assert_eq!(app.ws.active_tab().layout.pane_ids(), layout);
}

#[test]
fn a_narrow_top_row_folds_the_menus_into_the_menu_symbol() {
    let mut app = App::new_default();
    for width in [100, 80, 60, 45, 40, 14] {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
        let row = |y| {
            (0..width)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        let top = row(0);
        let plugins = row(1);
        if width >= 90 {
            assert!(top.contains("Edit Sessions View"), "{top}");
        } else {
            assert!(top.starts_with(" ≡ ") && !top.contains("File"), "{top}");
        }
        assert!(!top.contains("⚷") && !top.contains("⛁"), "{top}");
        assert!(plugins.contains("⚷") && plugins.contains("⛁"), "{plugins}");
        #[cfg(feature = "mail")]
        assert!(plugins.contains("✉"), "{plugins}");
        assert!(!plugins.contains("files") && !plugins.contains("agent"));
        if width >= 40 {
            assert!(
                top.contains("agent") && top.contains("files") && top.contains("⚙"),
                "{top}"
            );
            assert!(plugins.contains("⚷ OTP"), "{plugins}");
            let toggle = rect_of(&app, &Hit::DockToggle("agent"));
            assert!(toggle.right() <= rect_of(&app, &Hit::Launcher("settings")).x);
        }
        assert_eq!(rect_of(&app, &Hit::Launcher("db")).y, 1);
    }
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
    std::fs::create_dir(root.dir.join("nested-folder/child")).unwrap();
    let mut app = App::new_default();
    let base = root.dir.to_string_lossy().replace('\\', "/");
    app.execute(
        "cmdline.prefill",
        vec![format!("workspace open {base}/nes")],
    )
    .unwrap();
    let start = Instant::now();
    let labels = loop {
        let labels = palette_labels(&app);
        if labels.contains(&format!("{base}/nested-folder/")) {
            break labels;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{labels:?}");
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(labels.contains(&format!("{base}/nested-folder/")));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert!(palette(&app).path_unhighlighted);
    while palette_labels(&app).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5));
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    // A folder typed by hand runs as typed; one chosen with the arrows runs as chosen.
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert!(palette(&app).arrowed);
    assert!(!palette(&app).path_unhighlighted);
}

#[test]
fn a_complete_palette_path_is_not_replaced_by_tab() {
    let dir = tempfile::tempdir().unwrap();
    let exact = dir.path().join("data");
    std::fs::write(&exact, "").unwrap();
    std::fs::write(dir.path().join("data.backup"), "").unwrap();
    let mut app = App::new_default();
    let line = format!("files new_file {}", exact.display());
    app.execute("cmdline.prefill", vec![line.clone()]).unwrap();
    let start = Instant::now();
    while !palette(&app).path_unhighlighted {
        assert!(start.elapsed() < Duration::from_secs(5));
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(palette_labels(&app)
        .iter()
        .any(|label| label.ends_with("data.backup")));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), format!(">{line}"));
}

#[test]
fn a_complete_palette_folder_is_not_replaced_by_tab() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("parent");
    std::fs::create_dir_all(folder.join("child")).unwrap();
    let separator = std::path::MAIN_SEPARATOR;
    let line = format!("workspace open {}{separator}", folder.display());
    let mut app = App::new_default();
    app.execute("cmdline.prefill", vec![line.clone()]).unwrap();
    let start = Instant::now();
    while !palette(&app).path_unhighlighted {
        assert!(start.elapsed() < Duration::from_secs(5));
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(palette_labels(&app)
        .iter()
        .any(|label| label.ends_with(&format!("child{separator}"))));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(palette(&app).text(), format!(">{line}"));
}

#[test]
fn enter_runs_an_empty_path_argument_instead_of_filling_a_row() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("alpha")).unwrap();
    let mut app = App::new_default();
    let mut files = robotou_files::FilesPane::new(project.path());
    assert!(files.wait_idle(Duration::from_secs(10)));
    app.panes.insert(app.docks.files, Box::new(files));
    app.execute("cmdline.prefill", vec!["files new_folder ".into()])
        .unwrap();
    let start = Instant::now();
    while palette_labels(&app).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5));
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(!matches!(app.mode, Mode::Palette(_)));
}

#[test]
fn ctrl_space_relists_palette_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new_default();
    let prefix = dir.path().join("new").display().to_string();
    app.execute("cmdline.prefill", vec![format!("workspace open {prefix}")])
        .unwrap();
    for _ in 0..20 {
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    std::fs::create_dir(dir.path().join("new-folder")).unwrap();
    press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    let start = Instant::now();
    while !palette_labels(&app)
        .iter()
        .any(|label| label.ends_with(&format!("new-folder{}", std::path::MAIN_SEPARATOR)))
    {
        assert!(start.elapsed() < Duration::from_secs(5));
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(feature = "mail")]
struct RecordingMailPanel {
    commands: Arc<Mutex<Vec<String>>>,
}

#[cfg(feature = "mail")]
impl Pane for RecordingMailPanel {
    fn launcher_badge(&self) -> Option<u64> {
        Some(134)
    }

    fn kind(&self) -> PaneKind {
        PaneKind::MailPanel
    }

    fn title(&self) -> String {
        "recording Mail panel".into()
    }

    fn render(
        &mut self,
        _area: Rect,
        _buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
    }

    fn run_command(&mut self, id: &str, _args: &[String], _ctx: &mut Ctx) -> bool {
        self.commands.lock().unwrap().push(id.to_string());
        false
    }
}

#[cfg(feature = "mail")]
fn app_with_recording_mail_panel() -> (App, Arc<Mutex<Vec<String>>>) {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    let mut app = App::new_default();
    let commands = Arc::new(Mutex::new(Vec::new()));
    app.panes.insert(
        app.docks.mail,
        Box::new(RecordingMailPanel {
            commands: Arc::clone(&commands),
        }),
    );
    (app, commands)
}

#[cfg(feature = "mail")]
#[test]
fn launcher_badge_caps_the_full_and_compact_mail_labels() {
    let (mut app, commands) = app_with_recording_mail_panel();
    for width in [200, 80, 24] {
        let screen = screen_at(&mut app, width);
        let row = screen.lines().nth(1).unwrap();
        assert!(row.contains("99+") && !row.contains("134"), "{row}");
        if width == 200 {
            assert!(row.contains("Mail 99+"), "{row}");
        } else if width == 24 {
            assert!(!row.contains("Mail"), "{row}");
        }
    }
    let tiny = draw_sized(&mut app, 16, 18);
    let (x, y) = find_text(&tiny, "…").expect("overflow menu");
    assert_eq!(y, 1);
    assert_eq!(app.hitmap.hit(x, y), Some(&Hit::MainMenu));
    assert!(commands.lock().unwrap().is_empty());
}

#[cfg(feature = "mail")]
#[test]
fn every_mail_activation_stays_in_the_workspace() {
    for route in [
        "mail.open",
        "/mail",
        "tab mail",
        "launcher",
        "View -> Mail",
        "Alt+7",
    ] {
        let (mut app, commands) = app_with_recording_mail_panel();
        match route {
            "mail.open" => app.execute("mail.open", Vec::new()).unwrap(),
            "/mail" => {
                let command = app.registry.find_slash("mail").unwrap().id.to_string();
                app.execute(&command, Vec::new()).unwrap();
            }
            "tab mail" => app.execute("tab.goto", vec!["mail".into()]).unwrap(),
            "launcher" => app.toggle_modal(Launcher::Mail),
            "View -> Mail" => {
                app.open_menu(2);
                let Mode::Context(menu) = &app.mode else {
                    panic!("View menu did not open")
                };
                let command = menu
                    .items
                    .iter()
                    .find(|item| item.label == "Mail")
                    .unwrap()
                    .command
                    .as_str()
                    .to_string();
                app.execute(&command, Vec::new()).unwrap();
            }
            "Alt+7" => press(&mut app, KeyCode::Char('7'), KeyModifiers::ALT),
            _ => unreachable!(),
        }
        assert!(
            commands.lock().unwrap().is_empty(),
            "{route} launched a browser"
        );
        assert_eq!(app.modal, Some(Launcher::Mail), "{route}");
        for retired in ["mail.web", "mail.web_opened"] {
            assert!(crate::addons::command(retired).is_none());
            assert!(app.registry.get(retired).is_none());
            // Unknown IDs may be offered to the focused panel, which rejects them.
            assert!(app.execute(retired, Vec::new()).is_err());
        }
        assert_eq!(app.modal, Some(Launcher::Mail));
    }
}

#[cfg(feature = "mail")]
#[test]
fn mail_is_a_box_with_the_panel_beside_one_mail_pane() {
    let mut app = App::new_default();
    let code = app.ws.active_tab().layout.clone();
    assert!(!app.ws.tabs.iter().any(|t| t.name == "mail"));
    // `mail`, `tab mail`, the launcher and Alt+7 open the box with the panel focused.
    app.execute("mail.open", Vec::new()).unwrap();
    assert_eq!(app.modal, Some(Launcher::Mail));
    assert_eq!(app.focus, Focus::Modal);
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::MailPanel);
    press(&mut app, KeyCode::Char('7'), KeyModifiers::ALT);
    assert_eq!(app.modal, None, "Alt+7 closes it again");
    app.execute("tab.goto", vec!["mail".into()]).unwrap();
    assert_eq!(app.modal, Some(Launcher::Mail));
    app.execute("tab.goto", vec!["sql".into()]).unwrap();
    assert_eq!(app.modal, Some(Launcher::Db));

    // Whatever the panel asks for is shown in the box's one mail pane, beside the panel.
    app.execute("otp.open", Vec::new()).unwrap();
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let me = "me@example.com";
    app.execute("mail.open_folder", args(&[me, "INBOX"]))
        .unwrap();
    assert_eq!(app.modal, Some(Launcher::Mail));
    let mail = app.focused_id();
    assert_eq!(app.panes[&mail].kind(), PaneKind::Mail);
    assert_eq!(app.panes[&mail].title(), "Mail (locked)");
    assert_eq!(
        app.boxes[&Launcher::Mail].pane_ids(),
        [app.docks.mail, mail]
    );
    let panel_width = |app: &App| {
        app.boxes[&Launcher::Mail]
            .layout
            .rects(ratatui::layout::Rect::new(0, 0, 100, 30))[0]
            .1
            .width
    };
    assert_eq!(panel_width(&app), 19);
    for (old, expected) in [(0.25, 19), (0.30, 19), (0.37, 37)] {
        let mut saved = app.capture();
        saved
            .boxes
            .iter_mut()
            .find(|area| area.name == "mail")
            .unwrap()
            .layout
            .set_ratio_at(&[], old);
        let back = App::from_session(saved, "test", Keymap::defaults());
        assert_eq!(panel_width(&back), expected);
    }
    for (command, with) in [
        ("mail.open_message", args(&[me, "INBOX", "7"])),
        ("mail.compose", args(&[me])),
        ("mail.compose", args(&[me, "INBOX", "7", "reply"])),
        ("mail.add_account", args(&[])),
        ("mail.open_folder", args(&[me, "Sent"])),
    ] {
        app.execute("otp.open", Vec::new()).unwrap();
        app.execute(command, with).unwrap();
        assert_eq!(app.focused_id(), mail, "{command}");
        assert_eq!(app.boxes[&Launcher::Mail].pane_ids().len(), 2);
    }
    for wrong in [args(&[me, "INBOX", "seven"]), args(&[me])] {
        assert!(app.execute("mail.open_message", wrong).is_err());
    }
    assert_eq!(
        app.ws.active_tab().layout,
        code,
        "the code tab is left alone"
    );
    app.execute("focus.left", Vec::new()).unwrap();
    assert_eq!(app.focused_id(), app.docks.mail);

    // Kept with the session; an older one with a mail tab in the code tab has one, in the box.
    let state = serde_json::json!({"part": "message", "account": me, "folder": "INBOX", "uid": 7});
    app.close_modal();
    app.open_in_stack(crate::panes::make_pane(&PaneKind::Mail, &state));
    let back = App::from_session(app.capture(), "test", Keymap::defaults());
    let states: Vec<_> = back
        .panes
        .values()
        .filter(|p| p.kind() == PaneKind::Mail)
        .map(|p| p.save_state())
        .collect();
    assert_eq!(
        states,
        [serde_json::json!({"account": me, "folder": "Sent"})]
    );
    assert_eq!(back.ws.active_tab().layout.pane_ids().len(), 1);
    assert_eq!(back.boxes[&Launcher::Mail].pane_ids().len(), 2);

    // Closing the mail pane leaves the panel; closing the panel closes the box.
    app.focus_pane(mail);
    app.execute("pane.close", Vec::new()).unwrap();
    assert!(!app.panes.contains_key(&mail));
    assert_eq!(app.focused_id(), app.docks.mail);
    assert_eq!(app.modal, Some(Launcher::Mail));
    app.execute("pane.close", Vec::new()).unwrap();
    assert_eq!(app.modal, None);

    app.execute("mail.lock", Vec::new()).unwrap();
}

#[cfg(feature = "mail")]
#[test]
fn addon_launcher_palette_menu_and_settings_use_the_same_descriptor() {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    let mut app = App::new_default();
    let descriptor = crate::addons::descriptors()
        .into_iter()
        .find(|descriptor| descriptor.id.as_str() == "mail")
        .unwrap();
    let launcher = &descriptor.launchers[0];
    assert_eq!(
        app.registry.get(launcher.command).unwrap().title,
        launcher.description
    );

    draw(&mut app);
    assert!(app.hitmap.entries.iter().any(|(_, hit)| matches!(
        hit,
        Hit::AddonLauncher { addon, launcher }
            if addon == "mail" && launcher == "mail"
    )));

    app.open_menu(2);
    let Mode::Context(menu) = &app.mode else {
        panic!("View menu did not open")
    };
    assert!(menu
        .items
        .iter()
        .any(|item| { item.label == launcher.title && item.command.as_str() == launcher.command }));

    let form = crate::panes::settings::form::Form::new("[addons.mail]\nenabled = true\n");
    assert!(form.rows.iter().any(|row| matches!(
        row,
        crate::panes::settings::form::Row::Field(field)
            if field.label == descriptor.title && field.on
    )));
    assert!(form.rows.iter().any(|row| matches!(
        row,
        crate::panes::settings::form::Row::Button(title, _, _)
            if *title == descriptor.settings[0].title
    )));
    app.execute(
        "addon.settings",
        vec![
            descriptor.id.to_string(),
            descriptor.settings[0].id.to_string(),
        ],
    )
    .unwrap();
    assert_eq!(app.modal, Some(Launcher::Mail));
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Mail);
}

#[cfg(feature = "mail")]
#[test]
fn mail_off_toggle_keeps_dirty_composer_and_running_services_until_restart() {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    let mut app = App::new_default();
    let mail = app.docks.mail;
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::composing_for_test()),
    );
    let constructions = robotou_mail_addon::tui::constructions();
    assert_eq!(app.panes[&mail].unsaved_files(), ["new message"]);

    app.execute(
        "addons.configure",
        vec!["[addons.mail]\nenabled = true\n".into()],
    )
    .unwrap();
    assert_eq!(robotou_mail_addon::tui::constructions(), constructions);
    assert_eq!(app.panes[&mail].unsaved_files(), ["new message"]);

    app.execute(
        "addons.configure",
        vec!["[addons.mail]\nenabled = false\n".into()],
    )
    .unwrap();

    assert!(crate::addons::is_enabled("mail"));
    assert_eq!(robotou_mail_addon::tui::constructions(), constructions);
    assert_eq!(app.panes[&mail].unsaved_files(), ["new message"]);
    assert_eq!(app.panes[&mail].kind(), PaneKind::Mail);
}

#[cfg(feature = "mail")]
#[test]
fn addon_enable_prompts_translate_descriptor_display_text() {
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        crate::addons::set_runtime_enabled("mail", false).unwrap();
        let mut app = App::new_default();
        app.execute("addon.launch", vec!["mail".into(), "mail".into()])
            .unwrap();
        let asked = crate::confirm::asked(&app);
        assert!(asked.contains("邮件"), "{asked}");
        assert!(!asked.contains("Enable add-on Mail?"), "{asked}");
    });
}

#[cfg(feature = "mail")]
#[test]
fn disabled_mail_is_gated_before_valid_and_malformed_argument_validators() {
    crate::addons::set_runtime_enabled("mail", false).unwrap();
    crate::app::reset_addon_validator_invocations();
    let mut app = App::new_default();
    let cases = [
        ("mail.open_folder", vec!["me@example.test", "INBOX"]),
        ("mail.open_folder", vec!["me@example.test"]),
        ("mail.open_message", vec!["me@example.test", "INBOX", "7"]),
        (
            "mail.open_message",
            vec!["me@example.test", "INBOX", "seven"],
        ),
        ("mail.compose", vec!["me@example.test"]),
        ("mail.compose", vec!["me@example.test", "extra"]),
        ("mail.add_account", vec![]),
        ("mail.add_account", vec!["extra"]),
    ];
    for (command, args) in cases {
        let error = app
            .execute(command, args.into_iter().map(str::to_string).collect())
            .unwrap_err()
            .to_string();
        assert_eq!(error, "The Mail add-on is disabled.", "{command}");
    }
    assert_eq!(crate::app::addon_validator_invocations(), 0);

    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        let error = app
            .execute("mail.open_folder", vec!["malformed".into()])
            .unwrap_err()
            .to_string();
        assert_eq!(error, "邮件附加组件已禁用。");
    });
    assert_eq!(crate::app::addon_validator_invocations(), 0);
    crate::addons::set_runtime_enabled("mail", true).unwrap();
}

#[cfg(feature = "mail")]
#[test]
fn disabled_startup_keeps_mail_vault_out_of_otp_until_live_enable() {
    const CHILD: &str = "ROBOTOU_DISABLED_MAIL_VAULT_OTP";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("tests::disabled_startup_keeps_mail_vault_out_of_otp_until_live_enable")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let config = robotou_core::config::config_path().unwrap();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[addons.mail]\nenabled = false\n").unwrap();
    let data = robotou_core::config::data_dir().unwrap();
    let mail_vault = data.join("mail/accounts.json");
    std::fs::create_dir_all(mail_vault.parent().unwrap()).unwrap();
    let mut mail = robotou_mail_addon::tui::MailPane::with(
        Some(mail_vault.clone()),
        robotou_otp::Cost::MIN,
        robotou_core::clipboard::Clipboard::internal_only(),
    )
    .sharing(robotou_otp::Keyring::new(), None);
    for text in ["long passphrase", "long passphrase"] {
        for character in text.chars() {
            mail.handle_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut Ctx::new(),
            );
        }
        mail.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
    }
    let start = Instant::now();
    while mail.status().as_deref() != Some("0 accounts") {
        assert!(start.elapsed() < Duration::from_secs(5));
        mail.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(mail.run_command("mail.lock", &[], &mut Ctx::new()));
    drop(mail);

    // Mail is still disabled: completing the ordinary independent OTP creation flow must neither
    // discover nor depend on the existing Mail vault.
    let otp_vault = data.join("otp/codes.json");
    let mut independent = robotou_otp_addon::tui::OtpPane::new();
    for text in ["independent passphrase", "independent passphrase"] {
        for character in text.chars() {
            independent.handle_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &mut Ctx::new(),
            );
        }
        independent.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
    }
    let start = Instant::now();
    while independent.status().as_deref() != Some("0 codes") {
        assert!(start.elapsed() < Duration::from_secs(5));
        independent.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(otp_vault.exists());
    independent.lock();
    drop(independent);
    std::fs::remove_file(&otp_vault).unwrap();

    let mut app = crate::persist::start_for_test("disabled-mail-otp", true, None, |_| {});
    assert!(!crate::addons::is_enabled("mail"));
    assert!(
        !otp_vault.exists(),
        "OTP vault unexpectedly exists before opening"
    );
    let registered = robotou_vault::registered_vaults(Some(&otp_vault));
    assert!(
        !registered.contains(&mail_vault),
        "disabled Mail vault registered among {registered:?}"
    );
    assert!(
        registered.is_empty(),
        "unexpected sibling vaults: {registered:?}"
    );
    app.execute("otp.open", Vec::new()).unwrap();
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Otp);
    app.tick();
    assert!(!otp_vault.exists(), "OTP vault was created while disabled");
    assert!(screen(&mut app).contains("New 2FA vault"));
    assert!(!robotou_vault::registered_vaults(Some(&otp_vault)).contains(&mail_vault));

    crate::addons::set_runtime_enabled("mail", true).unwrap();
    assert!(robotou_vault::registered_vaults(Some(&otp_vault)).contains(&mail_vault));
    app.tick();
    let screen = screen(&mut app);
    assert!(screen.contains("2FA vault — locked"), "{screen}");
    assert!(!screen.contains("New 2FA vault"), "{screen}");
    let mut mail = robotou_mail_addon::tui::MailPane::with(
        Some(mail_vault),
        robotou_otp::Cost::MIN,
        robotou_core::clipboard::Clipboard::internal_only(),
    )
    .sharing(robotou_otp::Keyring::shared(), Some(otp_vault));

    type_text(&mut app, "long passphrase");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let start = Instant::now();
    while app.panes[&app.focused_id()].status().as_deref() != Some("0 codes") {
        assert!(start.elapsed() < Duration::from_secs(5));
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    while mail.status().as_deref() != Some("0 accounts") {
        assert!(start.elapsed() < Duration::from_secs(5));
        mail.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(feature = "mail")]
#[test]
fn disabled_mail_uses_inert_opaque_panes_and_reenables_without_losing_state() {
    crate::addons::set_runtime_enabled("mail", false).unwrap();
    let before = robotou_mail_addon::tui::constructions();
    let mut app = App::new_default();
    assert_eq!(robotou_mail_addon::tui::constructions(), before);
    assert_eq!(
        app.panes[&app.docks.mail].kind(),
        crate::addons::mail_kind("panel")
    );

    // A disabled launcher must not construct a Mail pane or start workers.
    app.open_modal(Launcher::Mail);
    let panel = app.docks.mail;
    let mut ctx = robotou_core::Ctx::new();
    assert!(!app
        .panes
        .get_mut(&panel)
        .unwrap()
        .run_command("mail.web", &[], &mut ctx));
    assert!(ctx.take_requests().is_empty());
    assert_eq!(robotou_mail_addon::tui::constructions(), before);

    // OTP remains independent of Mail enablement.
    app.execute("otp.open", Vec::new()).unwrap();
    assert_eq!(app.panes[&app.focused_id()].kind(), PaneKind::Otp);

    let saved = app.capture();
    let mail = saved
        .panes
        .iter()
        .find(|record| record.id == app.docks.mail)
        .unwrap();
    assert_eq!(mail.kind, crate::addons::mail_kind("panel"));

    crate::addons::set_runtime_enabled("mail", true).unwrap();
    app.reconcile_addon_panes("mail");
    assert_eq!(app.panes[&app.docks.mail].kind(), PaneKind::MailPanel);
}

#[cfg(feature = "mail")]
#[test]
fn mail_compatibility_migration_uses_real_isolated_start_save_restart_sequences() {
    const CHILD: &str = "ROBOTOU_MAIL_MIGRATION_SEQUENCE";
    if let Some(scenario) = std::env::var_os(CHILD) {
        let scenario = scenario.to_string_lossy();
        crate::addons::set_runtime_enabled("mail", false).unwrap();
        const SESSION: &str = "mail-migration";
        let config_path = robotou_core::config::config_path().unwrap();
        let vault_path = robotou_mail_addon::tui::vault_path().unwrap();
        let write_config = |text: &str| {
            std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
            std::fs::write(&config_path, text).unwrap();
        };
        let create_vault = || {
            std::fs::create_dir_all(vault_path.parent().unwrap()).unwrap();
            std::fs::write(&vault_path, "contents-are-never-read").unwrap();
        };
        let write_session = |name: &str| {
            let path = robotou_core::session::session_path(name).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "contents are deliberately not parsed").unwrap();
        };
        match scenario.as_ref() {
            "config-only" => write_config("# existing profile\n"),
            "session-only" => write_session("other-session"),
            "vault-only" => create_vault(),
            "explicit-false" => {
                create_vault();
                write_config("[addons.mail]\nenabled = false\n");
            }
            "no-mail-first" => write_config(
                &crate::addons::migrate_legacy_mail("# existing profile\n", true).unwrap(),
            ),
            "new-profile" | "reset" => {}
            other => panic!("unknown scenario {other}"),
        }

        let start_and_save = || {
            let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(SESSION).unwrap();
            let app = crate::persist::start(SESSION, false, None, Some(lock));
            let enabled = crate::addons::is_enabled("mail");
            app.save_now().unwrap();
            drop(app);
            enabled
        };
        let first_enabled = start_and_save();
        let first = std::fs::read_to_string(&config_path).unwrap();
        match scenario.as_ref() {
            "new-profile" | "reset" => {
                assert!(!first_enabled, "{first}");
                assert!(crate::addons::legacy_mail_migration_done(&first).unwrap());
                assert!(!crate::addons::has_explicit(&first, "mail"));
            }
            "explicit-false" => {
                assert!(!first_enabled, "{first}");
                assert_eq!(first, "[addons.mail]\nenabled = false\n");
            }
            _ => {
                assert!(first_enabled, "{first}");
                assert!(crate::addons::legacy_mail_migration_done(&first).unwrap());
                assert!(first.contains("enabled = true"), "{first}");
            }
        }
        if scenario == "reset" {
            crate::addons::persist_enablement("mail", true).unwrap();
            create_vault();
            let enabled = std::fs::read_to_string(&config_path).unwrap();
            let reset = crate::panes::settings::form::apply(
                &enabled,
                &crate::panes::settings::form::Change::Remove(vec![
                    crate::panes::settings::form::Seg::Key("addons".into()),
                    crate::panes::settings::form::Seg::Key("mail".into()),
                    crate::panes::settings::form::Seg::Key("enabled".into()),
                ]),
            )
            .unwrap();
            write_config(&reset);
        }
        let restarted_enabled = start_and_save();
        let restarted = std::fs::read_to_string(config_path).unwrap();
        if matches!(
            scenario.as_ref(),
            "new-profile" | "reset" | "explicit-false"
        ) {
            assert!(!restarted_enabled, "{restarted}");
        } else {
            assert!(restarted_enabled, "{restarted}");
        }
        if scenario == "reset" {
            assert!(crate::addons::legacy_mail_migration_done(&restarted).unwrap());
            assert!(!crate::addons::has_explicit(&restarted, "mail"));
        }
        return;
    }

    for scenario in [
        "new-profile",
        "config-only",
        "session-only",
        "vault-only",
        "no-mail-first",
        "explicit-false",
        "reset",
    ] {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("tests::mail_compatibility_migration_uses_real_isolated_start_save_restart_sequences")
            .args(["--exact", "--nocapture"])
            .env(CHILD, scenario)
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "migration scenario {scenario} ended {status}"
        );
    }
}

#[cfg(feature = "mail")]
#[test]
fn failed_initial_mail_migration_is_not_retried_by_a_workspace_switch() {
    const STAGE: &str = "ROBOTOU_MAIL_MIGRATION_ONCE_STAGE";
    if let Some(stage) = std::env::var_os(STAGE) {
        crate::addons::set_runtime_enabled("mail", false).unwrap();
        let config_path = robotou_core::config::config_path().unwrap();
        let data_dir = robotou_core::config::data_dir().unwrap();
        let sessions = data_dir.join("sessions");
        let vault = data_dir.join("mail").join("accounts.json");
        match stage.to_string_lossy().as_ref() {
            "initial-and-switch" => {
                std::fs::create_dir_all(&data_dir).unwrap();
                std::fs::write(&sessions, "not a directory").unwrap();
                let initial = crate::persist::start("initial", true, None, None);
                assert!(!crate::addons::is_enabled("mail"));
                assert!(!config_path.exists());
                drop(initial);

                std::fs::remove_file(&sessions).unwrap();
                std::fs::create_dir_all(vault.parent().unwrap()).unwrap();
                std::fs::write(&vault, "contents-are-never-read").unwrap();
                let switched = crate::persist::start_with_setup(
                    "switched",
                    true,
                    None,
                    None,
                    crate::persist::Reopen::Saved,
                    false,
                    |_| {},
                );
                assert!(!crate::addons::is_enabled("mail"));
                assert!(!config_path.exists());
                drop(switched);
            }
            "cold-restart" => {
                let restarted = crate::persist::start("restarted", true, None, None);
                assert!(crate::addons::is_enabled("mail"));
                let config = std::fs::read_to_string(config_path).unwrap();
                assert!(crate::addons::legacy_mail_migration_done(&config).unwrap());
                assert!(config.contains("enabled = true"), "{config}");
                drop(restarted);
            }
            other => panic!("unknown migration-once stage {other}"),
        }
        return;
    }

    let home = tempfile::tempdir().unwrap();
    for stage in ["initial-and-switch", "cold-restart"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("tests::failed_initial_mail_migration_is_not_retried_by_a_workspace_switch")
            .args(["--exact", "--nocapture"])
            .env(STAGE, stage)
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "migration-once stage {stage} ended {status}"
        );
    }
}

#[cfg(not(feature = "mail"))]
#[test]
fn missing_mail_build_records_the_same_existing_profile_decision() {
    const CHILD: &str = "ROBOTOU_NO_MAIL_PROFILE_MIGRATION";
    if std::env::var_os(CHILD).is_some() {
        let vault = robotou_core::config::data_dir()
            .unwrap()
            .join("mail")
            .join("accounts.json");
        std::fs::create_dir_all(vault.parent().unwrap()).unwrap();
        std::fs::write(vault, "contents-are-never-read").unwrap();
        let (_, lock) = crate::workspaces::SessionLock::acquire_resolved("no-mail").unwrap();
        let app = crate::persist::start("no-mail", false, None, Some(lock));
        app.save_now().unwrap();
        let config = crate::persist::user_config_text();
        assert!(crate::addons::legacy_mail_migration_done(&config).unwrap());
        assert!(config.contains("enabled = true"), "{config}");
        assert_eq!(
            app.panes[&app.docks.mail].kind(),
            crate::addons::mail_kind("panel")
        );
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("tests::missing_mail_build_records_the_same_existing_profile_decision")
        .args(["--exact", "--nocapture"])
        .env(CHILD, "1")
        .env(robotou_core::config::HOME_ENV, home.path())
        .status()
        .unwrap();
    assert!(status.success(), "no-Mail migration child ended {status}");
}

#[test]
fn legacy_and_unknown_addon_session_records_restore_without_data_loss() {
    let app = App::new_default();
    let id = app.focused_id();
    let mut legacy = app.capture();
    let record = legacy
        .panes
        .iter_mut()
        .find(|record| record.id == id)
        .unwrap();
    record.kind = PaneKind::Mail;
    record.state = serde_json::json!({"account":"legacy@example.test","folder":"INBOX"});

    #[cfg(feature = "mail")]
    {
        crate::addons::set_runtime_enabled("mail", true).unwrap();
        let enabled = App::from_session(legacy.clone(), "legacy-enabled", Keymap::defaults());
        assert!(enabled
            .panes
            .values()
            .any(|pane| pane.kind() == PaneKind::Mail));
    }

    crate::addons::set_runtime_enabled("mail", false).unwrap();
    let disabled = App::from_session(legacy, "legacy-disabled", Keymap::defaults());
    let restored = disabled.panes.get(&id).unwrap();
    assert_eq!(restored.kind(), crate::addons::mail_kind("main"));
    assert_eq!(
        restored.save_state(),
        serde_json::json!({"account":"legacy@example.test","folder":"INBOX"})
    );

    let unknown_kind = PaneKind::Addon {
        addon: robotou_addon_api::AddonId::new("future-mail").unwrap(),
        view: robotou_addon_api::ViewId::new("inbox.v9").unwrap(),
    };
    let unknown_state = serde_json::json!({"opaque":[1,"two",{"three":true}]});
    let ordinary = App::new_default();
    let unknown_id = ordinary.focused_id();
    let mut unknown = ordinary.capture();
    let record = unknown
        .panes
        .iter_mut()
        .find(|record| record.id == unknown_id)
        .unwrap();
    record.kind = unknown_kind.clone();
    record.state = unknown_state.clone();
    let round_trip = App::from_session(unknown, "unknown-addon", Keymap::defaults()).capture();
    let record = round_trip
        .panes
        .iter()
        .find(|record| record.id == unknown_id)
        .unwrap();
    assert_eq!(record.kind, unknown_kind);
    assert_eq!(record.state, unknown_state);

    #[cfg(feature = "mail")]
    crate::addons::set_runtime_enabled("mail", true).unwrap();
}

#[test]
fn unknown_addon_box_and_unavailable_panes_restore_capture_opaque_json_bytes() {
    let base = App::new_default();
    let mut file = base.capture();
    file.boxes.retain(|record| record.name != "mail");
    let unknown_id = robotou_core::PaneId(file.next_pane + 100);
    let settings_id = robotou_core::PaneId(file.next_pane + 101);
    let disabled_id = robotou_core::PaneId(file.next_pane + 102);
    let unknown_kind = PaneKind::Addon {
        addon: robotou_addon_api::AddonId::new("future-addon").unwrap(),
        view: robotou_addon_api::ViewId::new("main.v9").unwrap(),
    };
    let settings_kind = crate::addons::mail_kind("settings");
    let disabled_kind = crate::addons::mail_kind("main");
    for (id, kind, marker) in [
        (unknown_id, unknown_kind.clone(), "UNKNOWN_OPAQUE"),
        (settings_id, settings_kind.clone(), "SETTINGS_OPAQUE"),
        (disabled_id, disabled_kind.clone(), "DISABLED_OPAQUE"),
    ] {
        file.panes.push(robotou_core::session::PaneRecord::new(
            id,
            kind,
            serde_json::json!({"marker":marker}),
        ));
    }
    file.tabs.push(robotou_core::workspace::Tab::new(
        "disabled-mail",
        disabled_id,
    ));
    let unknown_box = robotou_core::session::BoxRecord::new(
        "future-launcher".into(),
        robotou_core::layout::Layout::leaf(unknown_id),
        unknown_id,
    );
    let unknown_box_json = serde_json::to_string(&unknown_box).unwrap();
    file.boxes.push(unknown_box);
    let mut mail_layout = robotou_core::layout::Layout::leaf(settings_id);
    assert!(mail_layout.stack_onto(settings_id, disabled_id));
    let mail_box = robotou_core::session::BoxRecord::new("mail".into(), mail_layout, settings_id);
    let mail_box_json = serde_json::to_string(&mail_box).unwrap();
    file.boxes.push(mail_box);
    let canonical = serde_json::to_string(&file).unwrap();
    let unknown_state = r#"{ "z":1e+02, "escaped":"\\u0061", "order":[3,2,1] }"#;
    let settings_state = r#"[ 4, 3, {"future":true} ]"#;
    let disabled_state = r#"{ "folder":"INBOX", "future":9e-01 }"#;
    let pane_future = r#"[ 9, {"b":2,"a":1} ]"#;
    let box_future = r#"{ "version":9e+00, "values":[3, 2, 1] }"#;
    let mail_box_future = r#"[ {"mail":true}, 7e+00 ]"#;
    let mut input = canonical.replace(
        &unknown_box_json,
        &format!(
            "{},\"box_future\":{box_future}}}",
            unknown_box_json.strip_suffix('}').unwrap()
        ),
    );
    input = input.replace(
        &mail_box_json,
        &format!(
            "{},\"mail_box_future\":{mail_box_future}}}",
            mail_box_json.strip_suffix('}').unwrap()
        ),
    );
    for (marker, state) in [
        ("UNKNOWN_OPAQUE", unknown_state),
        ("SETTINGS_OPAQUE", settings_state),
        ("DISABLED_OPAQUE", disabled_state),
    ] {
        input = input.replacen(
            &format!(r#""state":{{"marker":"{marker}"}}"#),
            &format!(r#""state":{state},"future_field":{pane_future}"#),
            1,
        );
    }
    assert_ne!(input, canonical);

    crate::addons::set_runtime_enabled("mail", false).unwrap();
    let loaded: robotou_core::session::SessionFile = serde_json::from_str(&input).unwrap();
    let loaded_mail = loaded
        .boxes
        .iter()
        .find(|record| record.name == "mail")
        .unwrap();
    assert!(loaded_mail.layout.contains(settings_id));
    assert!(!crate::panes::addon_pane_has_factory(&settings_kind));
    assert!(crate::persist::box_has_unavailable_panes(
        loaded_mail,
        &loaded.panes
    ));
    let loaded_mail_ids = loaded_mail.layout.pane_ids();
    let app = App::from_session(loaded, "future", Keymap::defaults());
    assert!(!app.panes.contains_key(&unknown_id));
    assert_eq!(app.panes[&settings_id].kind(), settings_kind);
    assert_eq!(app.panes[&disabled_id].kind(), disabled_kind);
    assert_eq!(
        app.boxes.get(&Launcher::Mail).unwrap().layout.pane_ids(),
        loaded_mail_ids
    );
    let captured = app.capture();
    let unknown_box = captured
        .boxes
        .iter()
        .find(|record| record.name == "future-launcher")
        .unwrap();
    assert!(unknown_box.has_opaque_json());
    assert!(unknown_box.layout.contains(unknown_id));
    let preserved_mail_box = captured
        .boxes
        .iter()
        .find(|record| record.name == "mail")
        .unwrap();
    assert!(
        preserved_mail_box.has_opaque_json(),
        "captured boxes: {}",
        serde_json::to_string(&captured.boxes).unwrap()
    );
    assert!(preserved_mail_box.layout.contains(settings_id));
    assert!(preserved_mail_box.layout.contains(disabled_id));
    assert_eq!(preserved_mail_box.focus, settings_id);
    for (id, kind) in [
        (unknown_id, unknown_kind),
        (settings_id, settings_kind),
        (disabled_id, disabled_kind),
    ] {
        let record = captured
            .panes
            .iter()
            .find(|record| record.id == id)
            .unwrap();
        assert_eq!(record.kind, kind);
        assert!(record.has_opaque_json());
    }
    let output = serde_json::to_string(&captured).unwrap();
    for raw in [
        unknown_state,
        settings_state,
        disabled_state,
        pane_future,
        box_future,
        mail_box_future,
    ] {
        assert!(output.contains(raw), "missing {raw} in {output}");
    }
    let repeated = App::from_session(
        serde_json::from_str(&output).unwrap(),
        "future-repeated",
        Keymap::defaults(),
    )
    .capture();
    let repeated_output = serde_json::to_string(&repeated).unwrap();
    for raw in [settings_state, disabled_state, pane_future, mail_box_future] {
        assert!(
            repeated_output.contains(raw),
            "missing {raw} after repeated capture in {repeated_output}"
        );
    }
    let repeated_mail = repeated
        .boxes
        .iter()
        .find(|record| record.name == "mail")
        .unwrap();
    assert!(repeated_mail.layout.contains(settings_id));
    assert!(repeated_mail.layout.contains(disabled_id));
    assert_eq!(repeated_mail.focus, settings_id);
    #[cfg(feature = "mail")]
    crate::addons::set_runtime_enabled("mail", true).unwrap();
}

#[test]
fn unavailable_view_only_inside_mail_box_survives_repeated_capture() {
    let mut file = App::new_default().capture();
    file.boxes.retain(|record| record.name != "mail");
    let settings_id = robotou_core::PaneId(file.next_pane + 200);
    file.panes.push(robotou_core::session::PaneRecord::new(
        settings_id,
        crate::addons::mail_kind("settings"),
        serde_json::json!({"marker":"MAIL_BOX_ONLY"}),
    ));
    let record = robotou_core::session::BoxRecord::new(
        "mail".into(),
        robotou_core::layout::Layout::leaf(settings_id),
        settings_id,
    );
    let box_json = serde_json::to_string(&record).unwrap();
    file.boxes.push(record);
    let canonical = serde_json::to_string(&file).unwrap();
    let raw_state = r#"{ "only":true, "number":8e-01 }"#;
    let raw_box = r#"{ "future":"kept", "n":6e+00 }"#;
    let input = canonical
        .replace(
            r#""state":{"marker":"MAIL_BOX_ONLY"}"#,
            &format!(r#""state":{raw_state}"#),
        )
        .replace(
            &box_json,
            &format!(
                "{},\"mail_only_future\":{raw_box}}}",
                box_json.strip_suffix('}').unwrap()
            ),
        );
    let mut current: robotou_core::session::SessionFile = serde_json::from_str(&input).unwrap();
    for round in 0..2 {
        current = App::from_session(current, "mail-box-only", Keymap::defaults()).capture();
        let saved = current
            .boxes
            .iter()
            .find(|record| record.name == "mail")
            .unwrap();
        assert!(saved.layout.contains(settings_id), "round {round}");
        assert_eq!(saved.focus, settings_id, "round {round}");
        let output = serde_json::to_string(&current).unwrap();
        assert!(output.contains(raw_state), "round {round}: {output}");
        assert!(output.contains(raw_box), "round {round}: {output}");
    }
}

#[cfg(feature = "mail")]
#[test]
fn recognized_boxes_reconcile_placeholders_without_duplicates_or_layout_loss() {
    crate::addons::set_runtime_enabled("mail", false).unwrap();
    let mut file = App::new_default().capture();
    file.boxes.retain(|record| record.name != "mail");
    let panel = file
        .panes
        .iter()
        .find(|record| record.kind == crate::addons::mail_kind("panel"))
        .unwrap()
        .id;
    let main = robotou_core::PaneId(file.next_pane + 300);
    let state = serde_json::json!({"account":"saved@example.test","folder":"Archive"});
    file.panes.push(robotou_core::session::PaneRecord::new(
        main,
        crate::addons::mail_kind("main"),
        state.clone(),
    ));
    let mut layout = robotou_core::layout::Layout::leaf(panel);
    assert!(layout.split(panel, robotou_core::layout::SplitDir::Right, main));
    layout.set_ratio_at(&[], 0.37);
    file.boxes.push(robotou_core::session::BoxRecord::new(
        "mail".into(),
        layout.clone(),
        main,
    ));
    let opaque = robotou_core::PaneId(file.next_pane + 301);
    let opaque_kind = PaneKind::Addon {
        addon: robotou_addon_api::AddonId::new("future-addon").unwrap(),
        view: robotou_addon_api::ViewId::new("opaque").unwrap(),
    };
    file.panes.push(robotou_core::session::PaneRecord::new(
        opaque,
        opaque_kind,
        serde_json::json!({"opaque":"survives-close"}),
    ));
    file.boxes.push(robotou_core::session::BoxRecord::new(
        "future-launcher".into(),
        robotou_core::layout::Layout::leaf(opaque),
        opaque,
    ));

    let mut disabled = App::from_session(file, "disabled-mail-box", Keymap::defaults());
    assert_eq!(disabled.boxes[&Launcher::Mail].layout, layout);
    assert_eq!(disabled.boxes[&Launcher::Mail].focus, main);
    assert_eq!(disabled.panes[&main].save_state(), state);
    disabled
        .execute(
            "addons.configure",
            vec!["[addons.mail]\nenabled = true\n".into()],
        )
        .unwrap();
    disabled.open_modal(Launcher::Mail);
    let enabled_capture = disabled.capture();
    assert_eq!(
        enabled_capture
            .boxes
            .iter()
            .filter(|record| record.name == "mail")
            .count(),
        1
    );
    let enabled_box = enabled_capture
        .boxes
        .iter()
        .find(|record| record.name == "mail")
        .unwrap();
    assert_eq!(enabled_box.layout, layout);
    assert_eq!(enabled_box.focus, main);
    let enabled_main = enabled_capture
        .panes
        .iter()
        .find(|record| record.id == main)
        .unwrap();
    assert_eq!(enabled_main.state["account"], "saved@example.test");
    assert_eq!(enabled_main.state["folder"], "Archive");

    // Close the original reconciled instance too: this is the instance that still held the
    // disabled placeholder's preserved record before add-on reconciliation.
    disabled.focus_pane(main);
    disabled.execute("pane.close", Vec::new()).unwrap();
    let original_closed = disabled.capture();
    assert!(!original_closed.panes.iter().any(|record| record.id == main));

    let restarted =
        App::from_session(enabled_capture, "enabled-mail-box", Keymap::defaults()).capture();
    assert_eq!(
        restarted
            .boxes
            .iter()
            .filter(|record| record.name == "mail")
            .count(),
        1
    );
    assert_eq!(
        restarted
            .boxes
            .iter()
            .find(|record| record.name == "mail")
            .unwrap()
            .layout,
        layout
    );
    assert_eq!(
        restarted
            .panes
            .iter()
            .find(|record| record.id == main)
            .unwrap()
            .state["folder"],
        "Archive"
    );

    let mut enabled = App::from_session(restarted, "enabled-close", Keymap::defaults());
    enabled.focus_pane(main);
    enabled.execute("pane.close", Vec::new()).unwrap();
    let closed = enabled.capture();
    assert!(!closed.panes.iter().any(|record| record.id == main));
    assert!(closed.panes.iter().any(|record| record.id == opaque));
    crate::addons::set_runtime_enabled("mail", false).unwrap();
    let disabled_again =
        App::from_session(closed, "disabled-after-close", Keymap::defaults()).capture();
    assert!(!disabled_again.panes.iter().any(|record| record.id == main));
    assert_eq!(
        disabled_again
            .panes
            .iter()
            .find(|record| record.id == opaque)
            .unwrap()
            .state["opaque"],
        "survives-close"
    );
    crate::addons::set_runtime_enabled("mail", true).unwrap();
}

#[cfg(feature = "mail")]
#[test]
fn closing_live_mail_main_keeps_a_shared_opaque_box_record_and_raw_extensions() {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    let mut file = App::new_default().capture();
    file.boxes.retain(|record| record.name != "mail");
    let panel = file
        .panes
        .iter()
        .find(|record| record.kind == crate::addons::mail_kind("panel"))
        .unwrap()
        .id;
    let main = robotou_core::PaneId(file.next_pane + 350);
    let raw = format!(
        r#"{{"id":{},"kind":{{"addon":{{"addon":"mail","view":"main"}}}},"state":{{ "folder" : "Raw Archive" }},"future":{{ "bytes" : [1, 2, 3] }} }}"#,
        main.0
    );
    let record: robotou_core::session::PaneRecord = serde_json::from_str(&raw).unwrap();
    assert!(record.has_opaque_json());
    file.panes.push(record);
    let mut mail_layout = robotou_core::layout::Layout::leaf(panel);
    assert!(mail_layout.split(panel, robotou_core::layout::SplitDir::Right, main));
    file.boxes.push(robotou_core::session::BoxRecord::new(
        "mail".into(),
        mail_layout,
        main,
    ));
    file.boxes.push(robotou_core::session::BoxRecord::new(
        "future-launcher".into(),
        robotou_core::layout::Layout::leaf(main),
        main,
    ));

    let mut app = App::from_session(file, "shared-main", Keymap::defaults());
    app.open_modal(Launcher::Mail);
    app.focus_pane(main);
    app.execute("pane.close", Vec::new()).unwrap();
    assert!(!app.boxes[&Launcher::Mail].layout.contains(main));
    let captured = app.capture();
    let captured_record = captured
        .panes
        .iter()
        .find(|record| record.id == main)
        .unwrap();
    assert!(captured_record.has_opaque_json());
    let captured_text = serde_json::to_string(&captured).unwrap();
    assert!(
        captured_text.contains(r#"{ "folder" : "Raw Archive" }"#),
        "{captured_text}"
    );
    assert!(
        captured_text.contains(r#"{ "bytes" : [1, 2, 3] }"#),
        "{captured_text}"
    );

    let restored = App::from_session(captured, "shared-main-restored", Keymap::defaults());
    assert!(!restored.boxes[&Launcher::Mail].layout.contains(main));
    let round_trip = restored.capture();
    let restored_record = round_trip
        .panes
        .iter()
        .find(|record| record.id == main)
        .unwrap();
    assert!(restored_record.has_opaque_json());
    let round_trip_text = serde_json::to_string(&round_trip).unwrap();
    assert!(
        round_trip_text.contains(r#"{ "folder" : "Raw Archive" }"#),
        "{round_trip_text}"
    );
    assert!(
        round_trip_text.contains(r#"{ "bytes" : [1, 2, 3] }"#),
        "{round_trip_text}"
    );
}

#[cfg(feature = "mail")]
#[test]
fn arbitrary_and_duplicate_recognized_box_layouts_accept_new_mail_and_db_panes() {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    for stacked_panel in [false, true] {
        for launcher in [Launcher::Mail, Launcher::Db] {
            let mut file = App::new_default().capture();
            file.boxes.retain(|record| record.name != launcher.label());
            let panel = file
                .panes
                .iter()
                .find(|record| {
                    record.kind
                        == if launcher == Launcher::Mail {
                            crate::addons::mail_kind("panel")
                        } else {
                            PaneKind::SqlPanel
                        }
                })
                .unwrap()
                .id;
            let opaque_kind = PaneKind::Addon {
                addon: robotou_addon_api::AddonId::new(if launcher == Launcher::Mail {
                    "mail"
                } else {
                    "db"
                })
                .unwrap(),
                view: robotou_addon_api::ViewId::new("future-layout").unwrap(),
            };
            let opaque = robotou_core::PaneId(file.next_pane + 400);
            let duplicate_a = robotou_core::PaneId(file.next_pane + 401);
            let duplicate_b = robotou_core::PaneId(file.next_pane + 402);
            for (id, marker) in [
                (opaque, "primary"),
                (duplicate_a, "duplicate-a"),
                (duplicate_b, "duplicate-b"),
            ] {
                file.panes.push(robotou_core::session::PaneRecord::new(
                    id,
                    opaque_kind.clone(),
                    serde_json::json!({"opaque": marker}),
                ));
            }
            let mut layout = if stacked_panel {
                let mut layout = robotou_core::layout::Layout::leaf(panel);
                assert!(layout.stack_onto(panel, opaque));
                layout
            } else {
                robotou_core::layout::Layout::leaf(opaque)
            };
            assert!(layout.show(opaque));
            file.boxes.push(robotou_core::session::BoxRecord::new(
                launcher.label().into(),
                layout,
                opaque,
            ));
            let mut duplicate = robotou_core::layout::Layout::leaf(duplicate_a);
            assert!(duplicate.stack_onto(duplicate_a, duplicate_b));
            file.boxes.push(robotou_core::session::BoxRecord::new(
                launcher.label().into(),
                duplicate,
                duplicate_b,
            ));

            let mut app = App::from_session(file, "arbitrary-box-layout", Keymap::defaults());
            app.open_modal(launcher);
            match launcher {
                Launcher::Mail => app
                    .execute(
                        "mail.open_folder",
                        vec!["saved@example.test".into(), "INBOX".into()],
                    )
                    .unwrap(),
                Launcher::Db => app
                    .execute("sql.open_console", vec!["--new".into()])
                    .unwrap(),
                _ => unreachable!(),
            }
            let live = app.focused_id();
            let expected_kind = if launcher == Launcher::Mail {
                crate::addons::mail_kind("main")
            } else {
                PaneKind::Sql
            };
            assert_eq!(
                crate::addons::canonical_kind(app.panes[&live].kind()),
                expected_kind
            );
            let captured = app.capture();
            assert_eq!(
                captured
                    .boxes
                    .iter()
                    .filter(|record| record.name == launcher.label())
                    .count(),
                1
            );
            let saved = captured
                .boxes
                .iter()
                .find(|record| record.name == launcher.label())
                .unwrap();
            for id in [opaque, duplicate_a, duplicate_b, live] {
                assert!(saved.layout.contains(id), "missing {id:?} from {saved:?}");
            }
            assert_eq!(saved.focus, live);
            for (id, marker) in [
                (opaque, "primary"),
                (duplicate_a, "duplicate-a"),
                (duplicate_b, "duplicate-b"),
            ] {
                assert_eq!(
                    captured
                        .panes
                        .iter()
                        .find(|record| record.id == id)
                        .unwrap()
                        .state["opaque"],
                    marker
                );
            }
            let restored = App::from_session(captured, "arbitrary-restored", Keymap::defaults());
            let area = &restored.boxes[&launcher];
            assert_eq!(area.focus, live);
            for id in [opaque, duplicate_a, duplicate_b, live] {
                assert!(area.layout.contains(id));
            }
        }
    }
}

#[cfg(feature = "mail")]
#[test]
fn main_only_mail_box_closes_cleanly() {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    let mut file = App::new_default().capture();
    file.boxes.retain(|record| record.name != "mail");
    let main = robotou_core::PaneId(file.next_pane + 450);
    file.panes.push(robotou_core::session::PaneRecord::new(
        main,
        crate::addons::mail_kind("main"),
        serde_json::json!({"folder":"INBOX"}),
    ));
    file.boxes.push(robotou_core::session::BoxRecord::new(
        "mail".into(),
        robotou_core::layout::Layout::leaf(main),
        main,
    ));
    let mut app = App::from_session(file, "main-only-mail", Keymap::defaults());
    app.open_modal(Launcher::Mail);
    app.execute("pane.close", Vec::new()).unwrap();
    assert!(!app.boxes.contains_key(&Launcher::Mail));
    assert!(!app.panes.contains_key(&main));
    assert_ne!(app.focus, Focus::Modal);
    let captured = app.capture();
    assert!(!captured.panes.iter().any(|record| record.id == main));
    assert!(!captured.boxes.iter().any(|record| record.name == "mail"));
}

#[cfg(feature = "mail")]
#[test]
fn unavailable_views_share_one_live_mail_and_db_box_with_new_panes() {
    crate::addons::set_runtime_enabled("mail", true).unwrap();
    let mut file = App::new_default().capture();
    file.boxes
        .retain(|record| !matches!(record.name.as_str(), "mail" | "db"));
    let mail_panel = file
        .panes
        .iter()
        .find(|record| record.kind == crate::addons::mail_kind("panel"))
        .unwrap()
        .id;
    let db_panel = file
        .panes
        .iter()
        .find(|record| record.kind == PaneKind::SqlPanel)
        .unwrap()
        .id;
    let mail_unknown = robotou_core::PaneId(file.next_pane + 310);
    let db_unknown = robotou_core::PaneId(file.next_pane + 311);
    let mail_unknown_kind = crate::addons::mail_kind("settings");
    let db_unknown_kind = PaneKind::Addon {
        addon: robotou_addon_api::AddonId::new("db").unwrap(),
        view: robotou_addon_api::ViewId::new("settings").unwrap(),
    };
    file.panes.push(robotou_core::session::PaneRecord::new(
        mail_unknown,
        mail_unknown_kind.clone(),
        serde_json::json!({"opaque":"mail-kept"}),
    ));
    file.panes.push(robotou_core::session::PaneRecord::new(
        db_unknown,
        db_unknown_kind.clone(),
        serde_json::json!({"opaque":"db-kept"}),
    ));
    for (name, panel, unknown) in [
        ("mail", mail_panel, mail_unknown),
        ("db", db_panel, db_unknown),
    ] {
        let mut layout = robotou_core::layout::Layout::leaf(panel);
        assert!(layout.split(panel, robotou_core::layout::SplitDir::Right, unknown));
        file.boxes.push(robotou_core::session::BoxRecord::new(
            name.into(),
            layout,
            unknown,
        ));
    }

    let mut app = App::from_session(file, "recognized-unknown-views", Keymap::defaults());
    app.open_modal(Launcher::Mail);
    app.execute(
        "mail.open_folder",
        vec!["saved@example.test".into(), "INBOX".into()],
    )
    .unwrap();
    let mail_main = app.boxes[&Launcher::Mail]
        .pane_ids()
        .into_iter()
        .find(|id| {
            app.panes.get(id).is_some_and(|pane| {
                crate::addons::canonical_kind(pane.kind()) == crate::addons::mail_kind("main")
            })
        })
        .unwrap();
    app.open_modal(Launcher::Db);
    app.execute("sql.open_console", vec!["--new".into()])
        .unwrap();
    let sql = app.boxes[&Launcher::Db]
        .pane_ids()
        .into_iter()
        .find(|id| {
            app.panes
                .get(id)
                .is_some_and(|pane| pane.kind() == PaneKind::Sql)
        })
        .unwrap();

    let mut current = app.capture();
    for round in 0..2 {
        for name in ["mail", "db"] {
            assert_eq!(
                current
                    .boxes
                    .iter()
                    .filter(|record| record.name == name)
                    .count(),
                1,
                "round {round}: {name}"
            );
        }
        let mail_box = current
            .boxes
            .iter()
            .find(|record| record.name == "mail")
            .unwrap();
        assert!(mail_box.layout.contains(mail_unknown));
        assert!(mail_box.layout.contains(mail_main));
        let db_box = current
            .boxes
            .iter()
            .find(|record| record.name == "db")
            .unwrap();
        assert!(db_box.layout.contains(db_unknown));
        assert!(db_box.layout.contains(sql));
        for (id, kind, opaque) in [
            (mail_unknown, mail_unknown_kind.clone(), "mail-kept"),
            (db_unknown, db_unknown_kind.clone(), "db-kept"),
        ] {
            let record = current.panes.iter().find(|record| record.id == id).unwrap();
            assert_eq!(record.kind, kind);
            assert_eq!(record.state["opaque"], opaque);
        }
        current = App::from_session(current, "recognized-repeat", Keymap::defaults()).capture();
    }
}

#[cfg(not(feature = "mail"))]
#[test]
fn missing_mail_build_restores_legacy_records_as_inert_opaque_panes() {
    let state = serde_json::json!({"account":"kept","folder":"Archive"});
    let pane = crate::panes::make_pane(&PaneKind::Mail, &state);
    assert_eq!(pane.kind(), crate::addons::mail_kind("main"));
    assert_eq!(pane.save_state(), state);

    let app = App::new_default();
    let id = app.focused_id();
    let mut file = app.capture();
    let record = file
        .panes
        .iter_mut()
        .find(|record| record.id == id)
        .unwrap();
    record.kind = PaneKind::MailPanel;
    record.state = serde_json::json!({"legacy": ["unchanged", 7]});
    let saved = App::from_session(file, "missing-mail", Keymap::defaults()).capture();
    let record = saved.panes.iter().find(|record| record.id == id).unwrap();
    assert_eq!(record.kind, crate::addons::mail_kind("panel"));
    assert_eq!(
        record.state,
        serde_json::json!({"legacy": ["unchanged", 7]})
    );
}

const MAIL_COMPOSITION_CALL: &str =
    "robotou_mail_addon::register(&mut registry).expect(\"Mail is registered once\");";

fn cfg_requires_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|items| items.iter().any(cfg_requires_test)),
        _ => false,
    }
}

fn cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let syn::Meta::List(cfg) = &attr.meta else {
            return false;
        };
        cfg.path.is_ident("cfg")
            && cfg
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| cfg_requires_test(&meta))
    })
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        syn::Item::Verbatim(_) => &[],
        _ => &[],
    }
}

#[derive(Default)]
struct MailReferenceVisitor {
    found: Vec<String>,
}

impl MailReferenceVisitor {
    fn note(&mut self, ident: &syn::Ident) {
        let displayed = ident.to_string();
        let normalized = displayed.strip_prefix("r#").unwrap_or(&displayed);
        if matches!(normalized, "robotou_mail_addon" | "robotou_mail") {
            self.found.push(displayed);
        }
    }
}

fn impl_item_attrs(item: &syn::ImplItem) -> &[syn::Attribute] {
    match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        syn::ImplItem::Verbatim(_) => &[],
        _ => &[],
    }
}

fn trait_item_attrs(item: &syn::TraitItem) -> &[syn::Attribute] {
    match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        syn::TraitItem::Verbatim(_) => &[],
        _ => &[],
    }
}

impl<'ast> syn::visit::Visit<'ast> for MailReferenceVisitor {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !cfg_test(item_attrs(item)) {
            syn::visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !cfg_test(impl_item_attrs(item)) {
            syn::visit::visit_impl_item(self, item);
        }
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !cfg_test(trait_item_attrs(item)) {
            syn::visit::visit_trait_item(self, item);
        }
    }

    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        self.note(ident);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        for segment in &mac.path.segments {
            self.note(&segment.ident);
        }
        if let Ok(tokens) = syn::parse2::<TokenIdentifiers>(mac.tokens.clone()) {
            for ident in tokens.0 {
                self.note(&ident);
            }
        }
    }
}

struct TokenIdentifiers(Vec<syn::Ident>);

impl syn::parse::Parse for TokenIdentifiers {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        use syn::ext::IdentExt as _;

        let mut identifiers = Vec::new();
        while !input.is_empty() {
            if input.peek(syn::Ident::peek_any) {
                identifiers.push(syn::Ident::parse_any(input)?);
            } else if input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in input);
                identifiers.extend(content.parse::<Self>()?.0);
            } else if input.peek(syn::token::Bracket) {
                let content;
                syn::bracketed!(content in input);
                identifiers.extend(content.parse::<Self>()?.0);
            } else if input.peek(syn::token::Brace) {
                let content;
                syn::braced!(content in input);
                identifiers.extend(content.parse::<Self>()?.0);
            } else {
                input.step(|cursor| {
                    cursor
                        .token_tree()
                        .map(|(_, next)| ((), next))
                        .ok_or_else(|| cursor.error("expected token"))
                })?;
            }
        }
        Ok(Self(identifiers))
    }
}

// This guard intentionally is not a complete Rust resolver: it does not expand macros, generated
// sources, `include!`, or arbitrary cfg expressions. It follows ordinary `mod`/`#[path]` trees and
// rejects syntactic Mail crate identifiers in every source file reachable by production.
fn audit_mail_references(relative: &str, source: &str, test_only: bool) -> Result<(), String> {
    if test_only {
        return Ok(());
    }
    let source = if relative == "addons.rs" {
        if source.matches(MAIL_COMPOSITION_CALL).count() != 1 {
            return Err("composition call count is not exactly one".into());
        }
        source.replacen(MAIL_COMPOSITION_CALL, "();", 1)
    } else {
        source.to_string()
    };
    let file =
        syn::parse_file(&source).map_err(|error| format!("cannot parse {relative}: {error}"))?;
    let mut visitor = MailReferenceVisitor::default();
    use syn::visit::Visit as _;
    visitor.visit_file(&file);
    if visitor.found.is_empty() {
        Ok(())
    } else {
        Err(format!("Mail crate reference in {relative}"))
    }
}

fn test_only_module_files(root: &std::path::Path) -> std::collections::BTreeSet<PathBuf> {
    fn visit_items(
        root: &std::path::Path,
        directory: &std::path::Path,
        module_dir: &std::path::Path,
        items: Vec<syn::Item>,
        inherited: bool,
        reachability: &mut std::collections::BTreeMap<PathBuf, (bool, bool)>,
        seen: &mut std::collections::BTreeSet<(PathBuf, bool)>,
    ) {
        for item in items {
            let syn::Item::Mod(module) = item else {
                continue;
            };
            let child_test_only = inherited || cfg_test(&module.attrs);
            let name = module.ident.to_string();
            if let Some((_, items)) = module.content {
                visit_items(
                    root,
                    directory,
                    &module_dir.join(name),
                    items,
                    child_test_only,
                    reachability,
                    seen,
                );
                continue;
            }
            let explicit = module.attrs.iter().find_map(|attr| {
                if !attr.path().is_ident("path") {
                    return None;
                }
                let syn::Meta::NameValue(value) = &attr.meta else {
                    return None;
                };
                let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(path),
                    ..
                }) = &value.value
                else {
                    return None;
                };
                // Windows canonical paths are verbatim (`\\?\C:\...`), where `/` is not
                // a separator, so join the attribute's components one by one.
                Some(
                    path.value()
                        .split(['/', '\\'])
                        .filter(|part| !part.is_empty())
                        .fold(directory.to_path_buf(), |path, part| path.join(part)),
                )
            });
            let child = explicit.unwrap_or_else(|| {
                let flat = module_dir.join(format!("{name}.rs"));
                if flat.exists() {
                    flat
                } else {
                    module_dir.join(name).join("mod.rs")
                }
            });
            if child.starts_with(root) {
                visit_file(root, child, child_test_only, reachability, seen);
            }
        }
    }

    fn visit_file(
        root: &std::path::Path,
        file: PathBuf,
        inherited: bool,
        reachability: &mut std::collections::BTreeMap<PathBuf, (bool, bool)>,
        seen: &mut std::collections::BTreeSet<(PathBuf, bool)>,
    ) {
        let Ok(file) = file.canonicalize() else {
            return;
        };
        let reached = reachability.entry(file.clone()).or_default();
        if inherited {
            reached.1 = true;
        } else {
            reached.0 = true;
        }
        if !seen.insert((file.clone(), inherited)) {
            return;
        }
        let Ok(source) = std::fs::read_to_string(&file) else {
            return;
        };
        let Ok(parsed) = syn::parse_file(&source) else {
            return;
        };
        let directory = file.parent().unwrap_or(root);
        let stem = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        let module_dir = if matches!(stem, "main" | "lib" | "mod") {
            directory.to_path_buf()
        } else {
            directory.join(stem)
        };
        visit_items(
            root,
            directory,
            &module_dir,
            parsed.items,
            inherited,
            reachability,
            seen,
        );
    }

    // Visited files are canonicalized, so the root must be too, or `starts_with`
    // never matches on Windows, where canonical paths are verbatim.
    let root = &root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut reachability = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    visit_file(
        root,
        root.join("main.rs"),
        false,
        &mut reachability,
        &mut seen,
    );
    reachability
        .into_iter()
        .filter_map(|(file, (production, test))| (test && !production).then_some(file))
        .collect()
}

/// Windows canonical paths differ from the plain source path; a symlinked root shows the
/// same mismatch here. The test-only modules must still be found through it.
#[cfg(unix)]
#[test]
fn the_reference_audit_finds_test_modules_through_a_non_canonical_root() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let link_parent = tempfile::tempdir().unwrap();
    let link = link_parent.path().join("src");
    std::os::unix::fs::symlink(&src, &link).unwrap();
    let test_only = test_only_module_files(&link);
    for name in [
        "tests.rs",
        "otp_tests.rs",
        "i18n_tests.rs",
        "file_web/wiring_tests.rs",
    ] {
        let file = src.join(name).canonicalize().unwrap();
        assert!(test_only.contains(&file), "{name} not found as test-only");
    }
    assert!(!test_only.contains(&src.join("app.rs").canonicalize().unwrap()));
}

#[test]
fn mail_crate_references_stay_at_composition_and_integration_tests() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let test_only = test_only_module_files(&src);
    let mut violations = Vec::new();
    for entry in walkdir_for_audit(&src) {
        let relative = entry
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(&entry).unwrap();
        let is_test_only = entry
            .canonicalize()
            .is_ok_and(|entry| test_only.contains(&entry));
        if let Err(error) = audit_mail_references(&relative, &text, is_test_only) {
            violations.push(error);
        }
    }
    assert!(violations.is_empty(), "{violations:?}");

    let composition = format!("fn register() {{ {MAIL_COMPOSITION_CALL} }}");
    for (path, source) in [
        (
            "addons.rs",
            format!("{composition}\n{MAIL_COMPOSITION_CALL}"),
        ),
        ("app.rs", "use robotou_mail as m;".into()),
        ("app.rs", "extern crate robotou_mail;".into()),
        ("app.rs", "some_macro!(robotou_mail :: Account);".into()),
        (
            "panes/otp.rs",
            "let _ = robotou_mail_addon :: register;".into(),
        ),
        (
            "app.rs",
            "const TEXT: &[u8] = br#\"a\"b\"#; use robotou_mail as m;".into(),
        ),
        ("ordinary_tests.rs", "use robotou_mail as m;".into()),
        ("app.rs", "use r#robotou_mail_addon as mail_addon;".into()),
    ] {
        assert!(
            audit_mail_references(path, &source, false).is_err(),
            "fixture unexpectedly passed: {path}: {source}"
        );
    }
    for source in [
        "const TEXT: &[u8] = br#\"\"robotou_mail\"\"#;",
        "const TEXT: &core::ffi::CStr = c\"robotou_mail\";",
        "#[cfg(test)] mod t { use robotou_mail as m; }",
        "struct X; impl X { #[cfg(test)] fn fixture() { use robotou_mail as m; } }",
        "trait X { #[cfg(test)] fn fixture() { use robotou_mail_addon as m; } }",
        "// robotou_mail\n/* robotou_mail_addon */",
    ] {
        assert!(
            audit_mail_references("app.rs", source, false).is_ok(),
            "fixture unexpectedly failed: {source}"
        );
    }

    let fixture = tempfile::tempdir().unwrap();
    let mixed = fixture.path().join("mixed");
    std::fs::create_dir_all(&mixed).unwrap();
    std::fs::write(
        mixed.join("main.rs"),
        "#[path = \"shared.rs\"] mod production;\n#[cfg(test)] #[path = \"shared.rs\"] mod tests;\n",
    )
    .unwrap();
    std::fs::write(mixed.join("shared.rs"), "use robotou_mail as mail;\n").unwrap();
    let mixed_test_only = test_only_module_files(&mixed);
    let shared = mixed.join("shared.rs").canonicalize().unwrap();
    assert!(!mixed_test_only.contains(&shared));
    assert!(audit_mail_references("shared.rs", "use robotou_mail as mail;", false).is_err());

    let nested = fixture.path().join("nested");
    std::fs::create_dir_all(nested.join("tests")).unwrap();
    std::fs::write(
        nested.join("main.rs"),
        "#[cfg(test)] mod tests { mod child; }\n",
    )
    .unwrap();
    std::fs::write(
        nested.join("tests/child.rs"),
        "use robotou_mail_addon as mail;\n",
    )
    .unwrap();
    let nested_test_only = test_only_module_files(&nested);
    let child = nested.join("tests/child.rs").canonicalize().unwrap();
    assert!(nested_test_only.contains(&child));
    assert!(
        audit_mail_references("tests/child.rs", "use robotou_mail_addon as mail;", true).is_ok()
    );
}

fn walkdir_for_audit(root: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().and_then(|value| value.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }
    files
}

#[cfg(not(feature = "mail"))]
#[test]
fn missing_mail_commands_report_not_included_and_contributions_are_absent() {
    let mut app = App::new_default();
    for (command, args) in [("mail.open", Vec::new()), ("tab.goto", vec!["mail".into()])] {
        let error = app.execute(command, args).unwrap_err().to_string();
        assert!(error.contains("not included in this build"), "{error}");
    }
    press(&mut app, KeyCode::Char('7'), KeyModifiers::ALT);
    assert!(status_text(&app).is_some_and(|text| text.contains("not included in this build")));
    assert!(crate::addons::launcher_for_alias("mail").is_none());
    assert!(crate::addons::launcher_for_alias("otp").is_some());
    let form = crate::panes::settings::form::Form::new("[addons.mail]\nenabled = true\n");
    assert!(!form.rows.iter().any(|row| match row {
        crate::panes::settings::form::Row::Field(field) => field.label == "Mail",
        crate::panes::settings::form::Row::Button(title, _, _) => title.contains("Mail"),
        _ => false,
    }));
    app.open_menu(2);
    let Mode::Context(menu) = &app.mode else {
        panic!("View menu did not open")
    };
    assert!(!menu.items.iter().any(|item| item.label.contains("Mail")));
}

#[cfg(feature = "mail")]
#[test]
fn mail_modal_dispatches_f6_to_its_measured_regions_without_claiming_shift_f6() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["me@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
            "reader body remains visible".into(),
        )),
    );

    let wide = screen_sized(&mut app, 180, 50);
    assert!(wide.contains("Message list"), "{wide}");
    assert!(wide.contains("reader body remains visible"), "{wide}");
    assert!(wide.contains("Mail Agent"), "{wide}");

    // Actual App keymap dispatch leaves F6 to the Mail pane.
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    type_text(&mut app, "agent-focus-proof");
    let focused_agent = screen_sized(&mut app, 180, 50);
    assert!(
        focused_agent.contains("agent-focus-proof"),
        "{focused_agent}"
    );
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    let focused_list = screen_sized(&mut app, 180, 50);
    assert!(
        focused_list.contains("Message list [focused]"),
        "{focused_list}"
    );
}

#[cfg(feature = "mail")]
#[test]
fn mail_app_routes_paste_to_agent_without_touching_composer_or_reader() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["fixture@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::composing_for_test()),
    );
    let before = screen_sized(&mut app, 180, 50);
    assert!(before.contains("Composer remains unchanged"), "{before}");
    assert!(before.contains("kept@example.com"), "{before}");
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    app.handle_paste("pasted to Agent");
    let after = screen_sized(&mut app, 180, 50);
    assert!(after.contains("pasted to Agent"), "{after}");
    assert!(after.contains("Composer remains unchanged"), "{after}");
    assert!(after.contains("kept@example.com"), "{after}");

    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
            "reader remains".into(),
        )),
    );
    screen_sized(&mut app, 180, 50);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    app.handle_paste("reader Agent paste");
    let reader = screen_sized(&mut app, 180, 50);
    assert!(reader.contains("reader Agent paste"), "{reader}");
    assert!(reader.contains("reader remains"), "{reader}");
}

#[cfg(feature = "mail")]
#[test]
fn mail_app_field_suggestions_use_pane_local_clicks() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["fixture@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::composing_for_test()),
    );
    let base = draw_sized(&mut app, 180, 50);
    let min_x = app.pane_inner(mail).unwrap().x + 40;
    let (_, field_y) = find_text_from(&base, "kept@example.com", min_x).unwrap();
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    draw_sized(&mut app, 180, 50);
    let suggestions = draw_sized(&mut app, 180, 50);
    let (x, y) = find_text_after(
        &suggestions,
        "fixture@example.com",
        min_x,
        field_y.saturating_add(1),
    )
    .expect("mail suggestion in the composer region");
    click(&mut app, x + 2, y);
    let accepted = screen_sized(&mut app, 180, 50);
    assert!(accepted.contains("fixture@example.com"), "{accepted}");
    assert!(!accepted.contains("kept@example.com"), "{accepted}");
}

#[cfg(feature = "mail")]
#[test]
fn mail_app_mouse_suggestion_does_not_edit_sending_composer() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["fixture@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::sending_composer_for_test()),
    );
    let shown = draw_sized(&mut app, 180, 50);
    let min_x = app.pane_inner(mail).unwrap().x + 40;
    let (field_x, field_y) = find_text_from(&shown, "kept@example.com", min_x)
        .expect("composer recipient field while sending");
    let (x, y) = find_text_after(
        &shown,
        "kept@example.com-extra",
        min_x,
        field_y.saturating_add(1),
    )
    .expect("real open suggestion hit target while sending");
    click(&mut app, x + 2, y);
    let after = draw_sized(&mut app, 180, 50);
    assert_eq!(
        after[(field_x + "kept@example.com".len() as u16, field_y)].symbol(),
        " ",
        "the sending recipient field must remain unchanged"
    );
}

#[cfg(feature = "mail")]
#[test]
fn mail_modal_mouse_uses_pane_local_geometry_before_and_after_resize() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["fixture@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
            "reader".into(),
        )),
    );

    let buffer = draw_sized(&mut app, 180, 50);
    let inner = app.pane_inner(mail).unwrap();
    assert!(
        inner.x > 0 && inner.y > 0,
        "modal pane must have a nonzero origin: {inner:?}"
    );
    let (x, y) = find_text(&buffer, "fixture message 11").expect("second message card");
    click(&mut app, x + 2, y);
    let selected = draw_sized(&mut app, 180, 50);
    let (selected_x, selected_y) = find_text(&selected, "fixture message 11").unwrap();
    assert!(selected[(selected_x, selected_y)]
        .style()
        .add_modifier
        .contains(ratatui::style::Modifier::REVERSED));

    let resized = draw_sized(&mut app, 132, 36);
    let (wheel_x, wheel_y) =
        find_text(&resized, "fixture message 11").expect("list card after resize");
    for _ in 0..3 {
        app.handle_mouse_at(
            mouse(MouseEventKind::ScrollDown, wheel_x + 2, wheel_y),
            Instant::now(),
        );
    }
    let wheeled = draw_sized(&mut app, 132, 36);
    assert!(find_text(&wheeled, "fixture message 12").is_none());

    let (x, y) = find_text(&wheeled, "fixture message 7").expect("visible card after resize");
    click(&mut app, x + 1, y);
    let selected = draw_sized(&mut app, 132, 36);
    let (selected_x, selected_y) = find_text(&selected, "fixture message 7").unwrap();
    assert!(selected[(selected_x, selected_y)]
        .style()
        .add_modifier
        .contains(ratatui::style::Modifier::REVERSED));
}

#[cfg(feature = "mail")]
#[test]
fn mail_app_cjk_agent_controls_click_their_visible_display_cells() {
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        let make_app = || {
            let mut app = App::new_default();
            app.execute(
                "mail.open_folder",
                vec!["fixture@example.com".into(), "INBOX".into()],
            )
            .unwrap();
            let mail = app.focused_id();
            app.panes.insert(
                mail,
                Box::new(robotou_mail_addon::tui::MailPane::agent_controls_for_test()),
            );
            app
        };

        let mut draft_app = make_app();
        draw_sized(&mut draft_app, 240, 60);
        let buffer = draw_sized(&mut draft_app, 240, 60);
        let label = "[Ctrl+O] 加载草稿";
        assert!(screen_sized(&mut draft_app, 240, 60).contains(label));
        let (x, y) = find_text(&buffer, "[Ctrl+O]").expect("CJK load-draft control");
        let last_cell = x + robotou_core::cells::width(label) as u16 - 1;
        click(&mut draft_app, last_cell, y);
        let loaded = screen_sized(&mut draft_app, 240, 60);
        assert!(loaded.contains("代理草稿"), "{loaded}");

        let mut reject_app = make_app();
        draw_sized(&mut reject_app, 240, 60);
        let buffer = draw_sized(&mut reject_app, 240, 60);
        assert!(screen_sized(&mut reject_app, 240, 60).contains("[y] 批准"));
        let label = "[n] 拒绝";
        let (x, y) = find_text(&buffer, "[n]").expect("CJK reject control");
        let last_cell = x + robotou_core::cells::width(label) as u16 - 1;
        click(&mut reject_app, last_cell, y);
        let rejected = screen_sized(&mut reject_app, 240, 60);
        assert!(!rejected.contains("等待确认"), "{rejected}");
    });
}

#[cfg(feature = "mail")]
#[test]
fn mail_app_context_menu_executes_reader_commands() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["fixture@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
            "reader".into(),
        )),
    );
    draw_sized(&mut app, 80, 24);
    press(&mut app, KeyCode::F(10), KeyModifiers::SHIFT);
    let Mode::Context(menu) = &mut app.mode else {
        panic!("missing message menu")
    };
    assert!(menu
        .items
        .iter()
        .any(|i| i.command.as_str() == "mail.export 1"));
    assert_eq!(menu.items.len(), 6);
    assert_eq!(menu.items.last().unwrap().command.as_str(), "context.more");
    let main = menu.items.clone();
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    for (enter, back) in [
        (KeyCode::Right, KeyCode::Left),
        (KeyCode::Enter, KeyCode::Esc),
    ] {
        press(&mut app, enter, KeyModifiers::NONE);
        let Mode::Context(menu) = &app.mode else {
            panic!("missing secondary actions")
        };
        assert!(menu
            .items
            .iter()
            .any(|i| i.command.as_str() == "mail.categories"));
        assert_eq!(menu.items.last().unwrap().command.as_str(), "context.back");
        press(&mut app, back, KeyModifiers::NONE);
        let Mode::Context(menu) = &app.mode else {
            panic!("missing parent menu")
        };
        assert_eq!(menu.items, main);
        assert_eq!(menu.selected, main.len() - 1);
    }
    let Mode::Context(menu) = &mut app.mode else {
        unreachable!()
    };
    menu.selected = menu
        .items
        .iter()
        .position(|i| i.command.as_str() == "mail.delete")
        .unwrap();
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(screen_sized(&mut app, 80, 24).contains("Delete this message"));
}

#[cfg(feature = "mail")]
#[test]
fn mail_app_compact_selector_and_hidden_hints_keep_questions_visible() {
    let mut app = App::new_default();
    app.hint_learning.mode = crate::hintbar::HintsMode::Off;
    app.execute(
        "mail.open_folder",
        vec!["fixture@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    let mail = app.focused_id();
    app.panes.insert(
        mail,
        Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
            "reader".into(),
        )),
    );
    screen_sized(&mut app, 80, 24);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    press(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    let asked = screen_sized(&mut app, 80, 24);
    assert!(
        asked.contains("Delete this message from fixture@example.com?"),
        "{asked}"
    );
    press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
    assert!(screen_sized(&mut app, 80, 24).contains("kept"));

    press(&mut app, KeyCode::Char('F'), KeyModifiers::NONE);
    for _ in 0..35 {
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    }
    let folders = draw_sized(&mut app, 80, 24);
    let (x, y) = find_text(&folders, "Folder 35").expect("scrolled compact folder selector");
    assert!(folders[(x, y)]
        .style()
        .add_modifier
        .contains(ratatui::style::Modifier::REVERSED));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.execute("mail.move", vec![]).unwrap();
    for _ in 0..40 {
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    }
    let wide_moves = draw_sized(&mut app, 180, 50);
    let (x, y) = find_text(&wide_moves, "Folder 40").expect("wide move selection");
    assert!(wide_moves[(x, y)]
        .style()
        .add_modifier
        .contains(ratatui::style::Modifier::REVERSED));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
}

/// The Mail box: the accounts and folders beside the folder that is open.
#[cfg(feature = "mail")]
#[test]
fn the_mail_box_screen() {
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["me@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    insta::assert_snapshot!(screen(&mut app));
}

#[test]
fn otp_legacy_tile_cannot_keep_codes_visible_after_disable() {
    let (_dir, mut source, _path) = app_with_synthetic_otp();
    let otp = source.focused_id();
    let base = App::new_default();
    let tile = base.focused_id();
    let mut session = base.capture();
    let record = session.panes.iter_mut().find(|p| p.id == tile).unwrap();
    record.kind = PaneKind::Otp;
    record.state = serde_json::Value::Null;
    let mut restored = App::from_session(session, "legacy-otp", Keymap::defaults());
    assert_eq!(restored.focused_id(), tile);
    assert!(!restored.boxes.contains_key(&Launcher::Otp));
    assert_eq!(
        restored.panes[&tile].kind(),
        crate::addons::canonical_kind(PaneKind::Otp)
    );
    assert!(screen(&mut restored).contains("Open OTP from the launcher."));
    // Stand in for an already unlocked legacy tile without opening a real vault.
    restored
        .panes
        .insert(tile, source.panes.remove(&otp).unwrap());
    assert!(screen(&mut restored).contains("Example (alice)"));
    restored
        .execute(
            "addons.configure",
            vec!["[addons.otp]\nenabled = false\n".into()],
        )
        .unwrap();
    assert!(!screen(&mut restored).contains("Example (alice)"));
    assert_ne!(restored.panes[&tile].kind(), PaneKind::Otp);
    restored
        .execute(
            "addons.configure",
            vec!["[addons.otp]\nenabled = true\n".into()],
        )
        .unwrap();
    assert_ne!(restored.panes[&tile].kind(), PaneKind::Otp);
    restored.execute("otp.open", vec![]).unwrap();
    assert_ne!(restored.focused_id(), tile);
    assert_eq!(restored.focused_kind(), PaneKind::Otp);
}

#[test]
fn otp_live_disable_drops_open_codes_without_touching_the_vault_or_mail() {
    let (_dir, mut app, path) = app_with_synthetic_otp();
    let before = std::fs::read(&path).unwrap();
    let mail = crate::addons::is_enabled("mail");
    let otp = app.focused_id();
    app.execute(
        "addons.configure",
        vec!["[addons.otp]\nenabled = false\n".into()],
    )
    .unwrap();
    assert!(!crate::addons::is_enabled("otp"));
    assert_eq!(crate::addons::is_enabled("mail"), mail);
    assert_ne!(app.modal, Some(Launcher::Otp));
    assert!(!app.panes.contains_key(&otp));
    assert!(!app.boxes.contains_key(&Launcher::Otp));
    assert!(!screen(&mut app).contains("Example (alice)"));
    app.execute("otp.open", vec![]).unwrap();
    assert!(matches!(app.mode, Mode::Confirm(_)));
    assert!(!app.boxes.contains_key(&Launcher::Otp));
    app.mode = Mode::Normal;
    app.execute(
        "addons.configure",
        vec!["[addons.otp]\nenabled = true\n".into()],
    )
    .unwrap();
    assert!(crate::addons::is_enabled("otp"));
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn otp_addon_disabled_is_inert_and_enabling_restores_the_legacy_pane() {
    crate::addons::set_runtime_enabled("otp", false).unwrap();
    let mut app = App::new_default();
    app.execute("otp.open", vec![]).unwrap();
    assert!(matches!(app.mode, Mode::Confirm(_)));
    assert!(!app.boxes.contains_key(&Launcher::Otp));
    let placeholder = crate::panes::make_pane(&PaneKind::Otp, &serde_json::Value::Null);
    assert_eq!(
        placeholder.kind(),
        crate::addons::canonical_kind(PaneKind::Otp)
    );
    app.mode = Mode::Normal;
    app.execute(
        "addons.configure",
        vec!["[addons.otp]\nenabled = true\n".into()],
    )
    .unwrap();
    app.execute("otp.open", vec![]).unwrap();
    assert_eq!(app.focused_kind(), PaneKind::Otp);
    assert!(!app.can_close(app.focused_id()));
    let saved = app.capture();
    let record = saved
        .panes
        .iter()
        .find(|item| item.id == app.focused_id())
        .unwrap();
    assert_eq!(record.kind, crate::addons::canonical_kind(PaneKind::Otp));
    assert!(record.state.is_null());
}

#[test]
fn the_otp_box_screen() {
    // The snapshot always shows a new vault, even when the developer has one.
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_test_otp(dir.path().join("otp/codes.json"));
    let name = if cfg!(feature = "desktop") != cfg!(feature = "mail") {
        "the_otp_box_screen_alternate"
    } else {
        "the_otp_box_screen"
    };
    assert_build_snapshot(name, screen(&mut app));
}

fn open_test_otp(path: PathBuf) -> App {
    let mut app = App::new_default();
    let otp = app.ws.alloc_pane_id();
    app.panes.insert(
        otp,
        Box::new(robotou_otp_addon::tui::OtpPane::with(
            Some(path),
            robotou_otp::Cost::MIN,
            robotou_core::clipboard::Clipboard::internal_only(),
        )),
    );
    app.boxes.insert(Launcher::Otp, BoxArea::leaf(otp));
    app.execute("otp.open", Vec::new()).unwrap();
    app
}

fn app_with_synthetic_otp() -> (tempfile::TempDir, App, PathBuf) {
    app_with_synthetic_otp_groups(["work", "cloud"])
}

fn app_with_synthetic_otp_groups<I, S>(groups: I) -> (tempfile::TempDir, App, PathBuf)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("otp/codes.json");
    let mut vault =
        robotou_otp::Vault::create(&path, "long passphrase", robotou_otp::Cost::MIN).unwrap();
    let mut entry = robotou_otp::Entry::parse(
        "otpauth://totp/Example:alice?secret=JBSWY3DPEHPK3PXP&issuer=Example",
    )
    .unwrap();
    entry.set_tags(groups);
    vault.entries.push(entry);
    vault.save().unwrap();

    let mut app = open_test_otp(path.clone());
    type_text(&mut app, "long passphrase");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| screen(app).contains("Example (alice)"));
    (dir, app, path)
}

#[test]
fn otp_double_click_copies_from_the_visible_row_in_the_modal() {
    let (_dir, mut app, _) = app_with_synthetic_otp();
    let buffer = draw(&mut app);
    let (_, header) = find_text(&buffer, "Copy code").unwrap();
    let (x, y) = find_text_after(&buffer, "Example (alice)", 0, header + 1).unwrap();
    let now = Instant::now();
    press_at(&mut app, x, y, now);
    app.handle_mouse_at(mouse(MouseEventKind::Up(MouseButton::Left), x, y), now);
    assert!(!screen(&mut app).contains("copied the code"));
    press_at(&mut app, x, y, now + Duration::from_millis(120));
    assert!(screen(&mut app).contains("copied the code of Example (alice)"));
}

#[test]
fn otp_group_editor_keyboard_runs_through_the_actual_app_modal() {
    let (_dir, mut app, path) = app_with_synthetic_otp();
    let list = screen(&mut app);
    assert!(
        list.contains("Edit groups") && list.contains("Copy code"),
        "{list}"
    );

    // Only a menu action opens the form. Its text fields still accept t.
    press(&mut app, KeyCode::Char('t'), KeyModifiers::NONE);
    assert!(!screen(&mut app).contains("Edit groups · Example"));
    app.execute("otp.groups", vec![]).unwrap();
    assert!(screen(&mut app).contains("Edit groups · Example (alice)"));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    type_text(&mut app, "team");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let candidates = screen(&mut app);
    assert!(candidates.contains("#team"), "{candidates}");
    assert!(
        !candidates.contains("Groups saved for"),
        "Enter must only add"
    );
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert!(screen(&mut app).contains("Groups saved for Example (alice)"));
    let (vault, errors) = robotou_otp::Vault::open(&path, "long passphrase").unwrap();
    assert!(errors.is_empty());
    assert_eq!(vault.entries[0].tags(), vec!["work", "cloud", "team"]);

    // Dirty Esc is resolved inside the editor; only a later Esc closes the outer modal.
    app.execute("otp.groups", vec![]).unwrap();
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    type_text(&mut app, "discard-me");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, Some(Launcher::Otp));
    assert!(screen(&mut app).contains("Discard unsaved group changes?"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        app.modal,
        Some(Launcher::Otp),
        "inner editor cancelled first"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, None);
}

#[test]
fn otp_group_editor_mouse_save_preserves_pending_text_until_explicit_resolution() {
    let (_dir, mut app, path) = app_with_synthetic_otp();
    let buffer = draw(&mut app);
    let (x, y) = find_text(&buffer, "Edit groups").expect("visible group action");
    click(&mut app, x + 2, y);

    let buffer = draw(&mut app);
    let (cloud_x, cloud_y) = find_text(&buffer, "#cloud").expect("cloud checkbox");
    click(&mut app, cloud_x, cloud_y);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    type_text(&mut app, "pending-mouse");

    let buffer = draw(&mut app);
    let (save_x, save_y) = find_text(&buffer, "Save").expect("visible Save");
    click(&mut app, save_x, save_y);
    let blocked = screen(&mut app);
    assert!(blocked.contains("pending-mouse"), "{blocked}");
    assert!(
        blocked.contains("Add the typed groups or clear the field before saving"),
        "{blocked}"
    );
    let (vault, _) = robotou_otp::Vault::open(&path, "long passphrase").unwrap();
    assert_eq!(vault.entries[0].tags(), vec!["work", "cloud"]);

    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    let buffer = draw(&mut app);
    let (save_x, save_y) = find_text(&buffer, "Save").expect("visible Save after clear");
    click(&mut app, save_x, save_y);
    let (vault, _) = robotou_otp::Vault::open(&path, "long passphrase").unwrap();
    assert_eq!(vault.entries[0].tags(), vec!["work"]);
}

#[test]
fn otp_scrolled_group_hits_follow_the_redrawn_viewport_after_focus_and_resize() {
    use robotou_core::i18n::{with_lang, Lang};

    for lang in Lang::ALL {
        with_lang(lang, || {
            let groups = (0..36).map(|n| format!("history-{n:02}"));
            let (_dir, mut app, path) = app_with_synthetic_otp_groups(groups);
            draw_sized(&mut app, 80, 20);
            app.execute("otp.groups", vec![]).unwrap();

            press(&mut app, KeyCode::End, KeyModifiers::NONE);
            let scrolled = draw_sized(&mut app, 80, 20);
            assert!(find_text(&scrolled, "#history-35").is_some());
            press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
            let unfocused = draw_sized(&mut app, 72, 18);
            let (visible_group, x, y) = (0..36)
                .rev()
                .find_map(|n| {
                    let group = format!("history-{n:02}");
                    find_text(&unfocused, &format!("#{group}")).map(|(x, y)| (group, x, y))
                })
                .expect("a scrolled group cell remains visible after focus and resize");
            click(&mut app, x, y);

            draw_sized(&mut app, 72, 18);
            press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
            let (vault, _) = robotou_otp::Vault::open(&path, "long passphrase").unwrap();
            assert!(
                !vault.entries[0]
                    .tags()
                    .iter()
                    .any(|tag| tag == &visible_group),
                "the visible {visible_group} cell must toggle its own logical row in {lang:?}"
            );
        });
    }
}

#[test]
fn otp_group_editor_mouse_entry_save_and_backdrop_guard_use_the_app_path() {
    let (_dir, mut app, path) = app_with_synthetic_otp();
    let buffer = draw(&mut app);
    let (x, y) = find_text(&buffer, "Edit groups").expect("visible group action");
    click(&mut app, x + 2, y);
    assert!(screen(&mut app).contains("Edit groups · Example (alice)"));

    // Click the cloud checkbox and the visible Save button.
    let buffer = draw(&mut app);
    let (cloud_x, cloud_y) = find_text(&buffer, "#cloud").expect("cloud checkbox");
    click(&mut app, cloud_x, cloud_y);
    let buffer = draw(&mut app);
    let (save_x, save_y) = find_text(&buffer, "Save").expect("visible Save");
    click(&mut app, save_x, save_y);
    let (vault, _) = robotou_otp::Vault::open(&path, "long passphrase").unwrap();
    assert_eq!(vault.entries[0].tags(), vec!["work"]);

    // A click around the modal cannot silently discard dirty group candidates.
    let buffer = draw(&mut app);
    let (x, y) = find_text(&buffer, "Edit groups").unwrap();
    click(&mut app, x + 2, y);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    type_text(&mut app, "candidate");
    draw(&mut app);
    let body = crate::ui::regions(app.screen, app.hint_row()).body;
    click(&mut app, body.x, body.y);
    assert_eq!(app.modal, Some(Launcher::Otp));
    assert!(screen(&mut app).contains("Discard unsaved group changes?"));

    let buffer = draw(&mut app);
    let (discard_x, discard_y) = find_text(&buffer, "Discard changes").expect("explicit discard");
    click(&mut app, discard_x, discard_y);
    assert_eq!(app.modal, Some(Launcher::Otp));
    draw(&mut app);
    click(&mut app, body.x, body.y);
    assert_eq!(app.modal, None);
}

#[test]
fn another_session_starts_with_no_box_and_new_box_panes() {
    let mut app = App::new_default();
    app.execute("otp.open", Vec::new()).unwrap();
    let saved = App::new_default().capture();
    app.apply_session(saved);
    assert_eq!(app.modal, None);
    assert_eq!(app.focus, Focus::Center);
    app.execute("otp.open", Vec::new()).unwrap();
    assert_eq!(app.focused_kind(), PaneKind::Otp);
}

#[test]
fn otp_opens_in_a_box_that_esc_closes_and_keeps() {
    let mut app = App::new_default();
    let editor = app.focused_id();
    app.execute("otp.open", Vec::new()).unwrap();
    assert_eq!(active_name(&app), "code");
    assert_eq!(app.focus, Focus::Modal);
    let otp = app.focused_id();
    assert_eq!(app.panes[&otp].kind(), PaneKind::Otp);
    assert!(screen(&mut app).contains("Esc closes"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.modal, None);
    assert_eq!(app.focused_id(), editor, "the focus goes back");
    assert!(!screen(&mut app).contains("Esc closes"));
    // The launcher opens the same pane again, and closes it.
    draw(&mut app);
    let launcher = rect_of(
        &app,
        &Hit::AddonLauncher {
            addon: "otp".into(),
            launcher: "otp".into(),
        },
    );
    click(&mut app, launcher.x + 1, launcher.y);
    assert_eq!(app.focused_id(), otp, "kept while closed");
    draw(&mut app);
    click(&mut app, launcher.x + 1, launcher.y);
    assert_eq!(app.modal, None);
    // Around the box, a click closes it.
    app.execute("tab.goto", vec!["otp".into()]).unwrap();
    draw(&mut app);
    let body = crate::ui::regions(app.screen, app.hint_row()).body;
    click(&mut app, body.x, body.y);
    assert_eq!(app.modal, None);
    assert_eq!(app.focused_id(), editor);
    app.execute("otp.lock", Vec::new()).unwrap();
}

#[test]
fn files_keys_and_context_menu_open_project_search_and_replace() {
    let mut app = App::new_default();
    press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
    for (key, prefix) in [('f', "project find "), ('R', "project replace ")] {
        for menu in [false, true] {
            assert_eq!(app.focus, Focus::Dock(DockKind::Files));
            if menu {
                app.open_context_menu_by_key();
                assert!(
                    matches!(&app.mode, Mode::Context(m) if m.items.iter().any(|item| item.key == if key == 'R' {"Alt+Shift+R"} else {"Ctrl+Shift+F"}))
                );
            }
            let mods = if key == 'R' {
                KeyModifiers::ALT | KeyModifiers::SHIFT
            } else {
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            };
            press(&mut app, KeyCode::Char(key), mods);
            assert_eq!(palette(&app).query(), prefix);
            let hint = palette(&app).signature.as_deref().unwrap();
            assert!(
                hint.contains(if key == 'R' {
                    "--with new, then press Enter to preview"
                } else {
                    "text to find"
                }),
                "{hint}"
            );
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        }
    }
}

#[test]
fn batch_cut_reviews_the_destination_and_keeps_only_conflicts_marked() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let into = root.join("target");
    std::fs::create_dir(&into).unwrap();
    std::fs::write(root.join("--into"), "option name").unwrap();
    let conflict = root.join("two words.txt");
    std::fs::write(&conflict, "mine").unwrap();
    let mut app = App::new_with_root(root);
    app.focus_pane(app.docks.files);
    for code in [
        KeyCode::End,
        KeyCode::Up,
        KeyCode::Char(' '),
        KeyCode::Char(' '),
    ] {
        press(&mut app, code, KeyModifiers::NONE);
    }
    let files = app.docks.files;
    assert_eq!(app.panes[&files].file_selection().len(), 2);
    assert!(app.panes[&files]
        .menu()
        .iter()
        .any(|entry| entry.command.as_str() == "files.cut"));
    press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert!(app.can_paste_files());
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(
        app.panes[&files].file_selection(),
        std::slice::from_ref(&into)
    );
    press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
    let review = crate::confirm::asked(&app);
    for name in ["Move 2 entries?", "--into", "two words.txt", "target"] {
        assert!(review.contains(name), "{review}");
    }
    app.answer_confirm(false);
    assert!(app.can_paste_files());
    assert!(!into.join("--into").exists());
    app.execute("files.paste", vec![]).unwrap();
    // A late collision must fail just this entry, not replace its contents.
    std::fs::write(into.join("two words.txt"), "theirs").unwrap();
    app.answer_confirm(true);
    assert!(!app.can_paste_files());
    wait_for(&mut app, |app| {
        status_text(app).is_some_and(|s| s.contains("1 done, 1 not done"))
    });
    assert_eq!(
        std::fs::read_to_string(into.join("--into")).unwrap(),
        "option name"
    );
    assert!(!root.join("--into").exists());
    assert_eq!(
        std::fs::read_to_string(into.join("two words.txt")).unwrap(),
        "theirs"
    );
    assert_eq!(std::fs::read_to_string(&conflict).unwrap(), "mine");
    assert_eq!(app.panes[&files].file_selection(), [conflict]);
}

#[test]
fn batch_cut_rechecks_the_workspace_generation_before_starting() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("target")).unwrap();
    for name in ["one", "two"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    let mut app = App::new_with_root(dir.path());
    app.focus_pane(app.docks.files);
    for code in [
        KeyCode::End,
        KeyCode::Up,
        KeyCode::Char(' '),
        KeyCode::Char(' '),
    ] {
        press(&mut app, code, KeyModifiers::NONE);
    }
    app.execute("files.cut", vec![]).unwrap();
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert!(
        app.execute("files.paste", vec![]).is_err(),
        "already in the root"
    );
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    app.execute("files.paste", vec![]).unwrap();
    assert!(matches!(app.mode, Mode::Confirm(_)));
    app.workspace_generation += 1;
    app.answer_confirm(true);
    assert!(!app.can_paste_files());
    assert!(
        app.desk.clipboard.is_some(),
        "a rejected move did not consume the clipboard"
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("target"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn files_clipboard_moves_only_within_the_source_and_copies_across_slots() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let name = "it's 一.txt";
    let original = source.path().join(name);
    std::fs::write(&original, "exact").unwrap();
    let mut first = App::new_with_root(source.path());
    let mut second = App::new_with_root(destination.path());
    first.desk.id = 1;
    second.desk.id = 2;
    first.focus_pane(first.docks.files);
    second.focus_pane(second.docks.files);
    press(&mut first, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(
        first.panes[&first.docks.files].file_selection(),
        std::slice::from_ref(&original)
    );
    press(&mut first, KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert!(first.can_paste_files());
    second.desk.clipboard = first.desk.clipboard.take();
    assert!(!second.can_paste_files());
    assert!(second.execute("files.paste", vec![]).is_err());
    press(&mut first, KeyCode::Char('c'), KeyModifiers::CONTROL);
    second.desk.clipboard = first.desk.clipboard.take();
    assert!(second.can_paste_files());
    press(&mut second, KeyCode::Char('v'), KeyModifiers::CONTROL);
    let start = Instant::now();
    while second.transfer_running() {
        second.tick();
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read_to_string(destination.path().join(name)).unwrap(),
        "exact"
    );
    assert_eq!(std::fs::read_to_string(original).unwrap(), "exact");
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
    assert_eq!(palette(&app).text(), ">upload ");
    type_text(&mut app, &source.display().to_string());
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let uploaded = project.path().join("data.csv");
    let start = Instant::now();
    while !status_text(&app).is_some_and(|s| s.contains("1 copied, 0 skipped")) {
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

#[test]
fn settings_are_found_in_the_palette_and_open_the_settings_box() {
    let mut app = App::new_default();
    app.execute("goto.file", Vec::new()).unwrap();
    type_text(&mut app, "keep running");
    let rows = palette(&app).rows.clone();
    let at = rows
        .iter()
        .position(|r| r.label == "terminal.keep_running")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!(rows[at].group, crate::palette::Group::Settings);
    draw(&mut app);
    assert!(screen(&mut app).contains("Settings"), "the heading");
    for _ in 0..at {
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    }
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(app.modal, Some(crate::app::Launcher::Settings));
    assert_eq!(app.focused_kind(), PaneKind::Settings);
}

#[test]
fn keys_preset_vscode_comes_from_config_and_the_shell_keeps_ctrl_b() {
    let contributed_defaults = || {
        let mut keymap = Keymap::defaults();
        crate::addons::apply_default_keys(&mut keymap);
        keymap
    };
    let (keymap, notice) = crate::persist::preset_keymap("[keys]\npreset = \"vscode\"\n");
    assert_eq!(
        keymap,
        Keymap::preset_from("vscode", contributed_defaults()).unwrap()
    );
    assert!(notice.is_none());
    let (keymap, notice) = crate::persist::preset_keymap("");
    assert_eq!(keymap, contributed_defaults());
    assert!(notice.is_none());
    let (keymap, notice) = crate::persist::preset_keymap("[keys]\npreset = \"emacs\"\n");
    assert_eq!(keymap, contributed_defaults());
    assert!(notice.unwrap().contains("emacs"));
    use crate::panes::settings::storage_kind_config_validates as validates;
    assert!(validates("[keys]\npreset = \"vscode\"\n").is_ok());
    assert!(validates("[keys]\npreset = \"emacs\"\n").is_err());

    let mut app = App::new_default();
    app.keymap = Keymap::vscode();
    // Outside the terminal Ctrl+B is the files panel, as in VS Code: it is focused.
    press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(app.focus, Focus::Dock(DockKind::Files));
    // In the terminal it is the shell's.
    app.execute("panel.toggle_terminal", Vec::new()).unwrap();
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
    let files = DockKind::Files.visible(app.ws.active_tab());
    press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(DockKind::Files.visible(app.ws.active_tab()), files);
    assert_eq!(app.focus, Focus::Dock(DockKind::Terminal));
}

#[test]
fn addon_default_keys_precede_preset_adjustments_and_user_overrides() {
    let event = KeyEvent::new(KeyCode::Char('7'), KeyModifiers::ALT);
    let command = |keymap: &Keymap, context: Option<&str>| {
        keymap
            .lookup(&event, context)
            .map(|binding| binding.command.as_str().to_string())
    };

    let (defaults, _) = crate::persist::preset_keymap("");
    assert_eq!(
        command(&defaults, None).as_deref(),
        Some("panel.toggle_mail")
    );
    let (vscode, _) = crate::persist::preset_keymap("[keys]\npreset='vscode'");
    assert_eq!(command(&vscode, None), None);

    let mut global_rebind = defaults.clone();
    global_rebind
        .merge_toml("[[bind]]\nkey='alt+7'\ncommand='palette.open'")
        .unwrap();
    assert_eq!(
        command(&global_rebind, None).as_deref(),
        Some("palette.open")
    );

    let mut unbound = defaults.clone();
    unbound
        .merge_toml("[[bind]]\nkey='alt+7'\ncommand=''")
        .unwrap();
    assert_eq!(command(&unbound, None), None);

    let mut scoped = defaults.clone();
    scoped
        .merge_toml("[[bind]]\nkey='alt+7'\ncommand='editor.find'\nwhen='editor'")
        .unwrap();
    assert_eq!(
        command(&scoped, Some("editor")).as_deref(),
        Some("editor.find")
    );
    assert_eq!(
        command(&scoped, Some("terminal")).as_deref(),
        Some("panel.toggle_mail")
    );

    let other = KeyEvent::new(
        KeyCode::Char('m'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    );
    let mut another_key = defaults;
    another_key
        .merge_toml("[[bind]]\nkey='ctrl+alt+m'\ncommand='mail.open'")
        .unwrap();
    assert_eq!(
        another_key
            .lookup(&other, None)
            .map(|binding| binding.command.as_str()),
        Some("mail.open")
    );
    assert_eq!(
        command(&another_key, None).as_deref(),
        Some("panel.toggle_mail")
    );
}

#[test]
fn status_items_are_clickable_and_messages_are_kept() {
    use crate::statusbar::StatusItem;
    let target = |app: &App, wanted: StatusItem| {
        app.status_targets
            .iter()
            .find(|(_, item)| *item == wanted)
            .map(|(rect, _)| *rect)
            .unwrap_or_else(|| panic!("no {wanted:?} in {:?}", app.status_targets))
    };
    let mut app = App::new_default();
    app.notify("first");
    app.notify("second");
    assert_eq!(app.notices.history().count(), 2);
    draw(&mut app);
    // The message is an item; a click opens the upward notifications popover, newest first.
    let message = target(&app, StatusItem::Message);
    click(&mut app, message.x + 1, message.y);
    assert!(matches!(app.mode, Mode::Context(_)));
    let (rows, _) = screen_rows(&mut app);
    let text = rows.join("\n");
    let (second, first) = (text.find("second").unwrap(), text.find("first").unwrap());
    assert!(second < first, "{text}");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Normal));

    // Problems toggle the Problems pane directly.
    app.status = None;
    draw(&mut app);
    let problems = target(&app, StatusItem::Problems);
    click(&mut app, problems.x + 1, problems.y);
    assert_eq!(app.focused_kind(), PaneKind::Problems);

    // In an editor, the cursor item goes to a line.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    app.execute("editor.open", vec![file.to_string_lossy().into_owned()])
        .unwrap();
    app.status = None;
    draw(&mut app);
    let cursor = target(&app, StatusItem::Cursor);
    click(&mut app, cursor.x + 1, cursor.y);
    assert_eq!(palette(&app).text(), ":");
    let (rows, _) = screen_rows(&mut app);
    assert!(
        rows[28].contains("Ln 1, Col 1") && rows[28].contains("Rust"),
        "{}",
        rows[28]
    );
}

#[test]
fn the_git_item_names_the_branch() {
    if !robotou_git::git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    git(&["init", "-q", "-b", "topic"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    let mut app = App::new_with_root(dir.path());
    let start = std::time::Instant::now();
    while app.git_badge.badge.is_none() {
        app.tick();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "no badge"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (rows, _) = screen_rows(&mut app);
    assert!(rows[28].contains(" topic"), "{}", rows[28]);
}

#[test]
fn resize_action_lists_only_possible_moves_and_honors_custom_shortcuts() {
    let mut app = App::new_default();
    app.focus_pane(app.docks.files);
    app.keymap
        .merge_toml("[[bind]]\nkey='alt+7'\ncommand='pane.resize right'")
        .unwrap();
    let initial = app.ws.docks;
    app.execute("pane.resize", vec![]).unwrap();
    let Mode::Context(menu) = &app.mode else {
        panic!()
    };
    assert_eq!(menu.items.len(), 2);
    assert_eq!(menu.keys, ["Ctrl+Alt+Shift+Left", "Alt+7"]);
    assert_eq!(app.ws.docks, initial);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.ws.docks, initial);
    app.execute("pane.resize", vec![]).unwrap();
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let resized = app.ws.docks;
    assert!(resized.left_width > initial.left_width);
    app.ws.docks = initial;
    press(&mut app, KeyCode::Char('7'), KeyModifiers::ALT);
    assert_eq!(app.ws.docks, resized);
    app.ws.docks.left_width = 120;
    app.execute("pane.resize", vec![]).unwrap();
    assert!(
        matches!(&app.mode,Mode::Context(menu) if menu.items.len()==1 && menu.items[0].command.as_str()=="pane.resize left")
    );
}

#[test]
fn unbound_shortcuts_never_borrow_a_different_palette_mode() {
    for (preset, search, actions, symbol) in [
        ("jetbrains", "alt+n", "alt+a", "Alt+Shift+N"),
        ("vscode", "ctrl+p", "ctrl+shift+p", "Ctrl+Shift+O"),
    ] {
        let mut app = App::new_default();
        app.keymap = Keymap::preset(preset).unwrap();
        app.keymap.unbind(search, None);
        app.keymap.unbind(actions, None);
        assert_eq!(app.chord_of("palette.open"), "");
        assert_eq!(app.chord_of("palette.open @"), symbol);
        assert_eq!(app.chord_of("project.find"), "Ctrl+Shift+F");
        let (hints, keep) = crate::hintbar::english(&app);
        assert_eq!(keep, 0);
        assert!(hints
            .iter()
            .all(|h| !matches!(h.label.as_str(), "search" | "all actions")));
        app.open_menu(3);
        let Mode::Context(menu) = &app.mode else {
            panic!()
        };
        assert_eq!(&menu.keys[..3], &["", "", symbol]);
    }
}

#[test]
fn preferred_shortcuts_agree_in_the_menu_hints_and_dispatch() {
    let mut app = App::new_default();
    app.execute("subtab.new", vec![]).unwrap();
    app.keymap
        .merge_toml(
            r#"
        [[bind]]
        key = "alt+9"
        command = "goto.file"
        [[bind]]
        key = "alt+8"
        command = "goto.file"
        when = "editor"
        [[bind]]
        key = "ctrl+z"
        command = "keys.show"
        [[bind]]
        key = "alt+right"
        command = "sync.now"
        [[bind]]
        key = "alt+7"
        command = "subtab.next"
    "#,
        )
        .unwrap();
    let (hints, _) = crate::hintbar::english(&app);
    assert!(hints
        .iter()
        .any(|h| h.key == "Alt+8" && h.label == "search"));
    assert!(hints.iter().any(|h| h.key == "Alt+Left/Alt+7"));
    assert!(hints.iter().all(|h| h.label != "undo"));
    app.open_menu(3);
    let Mode::Context(menu) = &app.mode else {
        panic!()
    };
    assert_eq!(menu.keys[0], "Alt+8");
    press(&mut app, KeyCode::Char('8'), KeyModifiers::ALT);
    assert_eq!(palette(&app).text(), "");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.focus_pane(app.docks.files);
    assert_eq!(app.chord_of("goto.file"), "Alt+9");
}

#[test]
fn shortcuts_reveal_hidden_pane_actions_without_saving_the_live_filter() {
    let mut app = App::new_default();
    app.execute("subtab.new", vec![]).unwrap();
    app.hint_learning.mode = crate::hintbar::HintsMode::Off;
    let show = |app: &mut App| press(app, KeyCode::Char('k'), KeyModifiers::ALT);
    show(&mut app);
    assert!(screen(&mut app).contains("Shortcuts for this pane"));
    press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    app.handle_paste("undo");
    show(&mut app);
    let pane = &app.panes[&app.focused_id()];
    assert!(pane.wants_esc());
    let saved = pane.save_state();
    assert!(saved.get("current").is_none() && saved.get("query").is_none());
    assert!(!saved.to_string().contains("Shortcuts for this pane"));
    assert!(screen(&mut app).contains("Ctrl+Z"));
}

#[test]
fn hints_show_the_bound_key_and_known_ones_give_their_place() {
    use crate::hintbar::{english, HintAction, KNOWN, KNOWN_GLOBAL};
    let file = TempFile::new("hint.rs", "fn main() {}\n");
    let mut app = App::new_default();
    open_actions(&mut app);
    type_text(&mut app, &format!("open {}", file.path.display()));
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let find = |app: &App, label: &str| english(app).0.into_iter().find(|hint| hint.label == label);
    // `>editor.save` shows the key the preset binds, and a click runs the command.
    // On a name, `>lsp.goto_definition` shows the key the preset binds; a click runs it.
    let definition = find(&app, "definition").expect("definition is hinted on a name");
    assert_eq!(definition.key, "Ctrl+B");
    assert_eq!(
        definition.action,
        HintAction::Command("lsp.goto_definition".into())
    );
    // Pressing a hint's key counts; after KNOWN uses it leaves the row.
    for _ in 0..KNOWN {
        assert!(find(&app, "undo").is_some());
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    }
    assert!(find(&app, "undo").is_none(), "a known key leaves the row");
    assert_eq!(app.hint_learning.count("undo"), KNOWN);
    // Search leaves after KNOWN_GLOBAL uses of its key.
    for _ in 0..KNOWN_GLOBAL {
        assert!(find(&app, "search").is_some());
        press(&mut app, KeyCode::Char('n'), KeyModifiers::ALT);
        app.mode = Mode::Normal;
    }
    assert!(find(&app, "search").is_none());
    // "always" keeps every hint and learns nothing.
    app.hint_learning.mode = crate::hintbar::HintsMode::Always;
    assert!(find(&app, "undo").is_some() && find(&app, "search").is_some());
}

#[test]
fn scrollbars_are_auto_by_default_and_can_be_turned_off() {
    use crate::persist::ui_scrollbars;
    assert_eq!(ui_scrollbars(""), Ok(true));
    assert_eq!(ui_scrollbars("[ui]\nscrollbars = \"auto\"\n"), Ok(true));
    assert_eq!(ui_scrollbars("[ui]\nscrollbars = \"off\"\n"), Ok(false));
    assert!(ui_scrollbars("[ui]\nscrollbars = true\n").is_err());
    assert!(ui_scrollbars("[ui]\nscrollbars = \"always\"\n").is_err());
}

#[test]
fn ui_hints_off_gives_the_hint_row_to_the_panes() {
    use crate::hintbar::HintsMode;
    use crate::persist::ui_hints;
    assert_eq!(ui_hints(""), Ok(HintsMode::Smart));
    assert_eq!(ui_hints("[ui]\nhints = \"off\"\n"), Ok(HintsMode::Off));
    assert_eq!(
        ui_hints("[ui]\nhints = \"always\"\n"),
        Ok(HintsMode::Always)
    );
    assert!(ui_hints("[ui]\nhints = \"loud\"\n").is_err());
    let area = Rect::new(0, 0, 100, 30);
    let with = crate::ui::regions(area, true);
    let without = crate::ui::regions(area, false);
    assert_eq!(with.hint.height, 1);
    assert_eq!(without.hint.height, 0);
    assert_eq!(without.body.height, with.body.height + 1);
}

#[test]
fn a_stack_of_panes_shows_tabs_that_keys_clicks_and_sessions_follow() {
    let mut app = App::new_default();
    let first = app.focused_id();
    app.execute("stack.new", Vec::new()).unwrap();
    let second = app.focused_id();
    assert_ne!(first, second);
    assert_eq!(app.ws.active_tab().layout.stack_of(first), [first, second]);
    // The header lists both panes; the new one is shown, the first is a tab to click.
    draw(&mut app);
    let tab_of = |app: &App, id: robotou_core::PaneId| {
        app.hitmap
            .entries
            .iter()
            .find(|(_, hit)| *hit == Hit::StackTab(id))
            .map(|(rect, _)| *rect)
            .expect("a tab for the pane")
    };
    let at = tab_of(&app, first);
    click(&mut app, at.x + 1, at.y);
    assert_eq!(app.focused_id(), first);
    // Alt+→ past the pane's last file goes to the next pane, and round.
    app.execute("subtab.next", Vec::new()).unwrap();
    assert_eq!(app.focused_id(), second);
    app.execute("subtab.next", Vec::new()).unwrap();
    assert_eq!(app.focused_id(), first);
    app.execute("stack.prev", Vec::new()).unwrap();
    assert_eq!(app.focused_id(), second);

    // The stack survives a session.
    let dir = crate::test_temp::dir("stack");
    let path = dir.join("stack.json");
    save_session(&path, &app.capture()).expect("save");
    let loaded = load_session(&path).expect("load");
    let _ = std::fs::remove_dir_all(&dir);
    let back = App::from_session(loaded, "stack", Keymap::defaults());
    assert_eq!(back.ws.tabs[0].layout, app.ws.tabs[0].layout);

    // A middle click on a tab closes that pane; one left ends the stack.
    draw(&mut app);
    let at = tab_of(&app, second);
    app.handle_mouse_at(
        mouse(MouseEventKind::Down(MouseButton::Middle), at.x + 1, at.y),
        Instant::now(),
    );
    assert_eq!(app.ws.active_tab().layout.stack_of(first), [first]);
    assert_eq!(app.focused_id(), first);
    assert!(!app.panes.contains_key(&second));
}

/// The left column with its panels and the code tab's stack of two editors, under the DB box:
/// the databases beside a SQL console, at 100 and 200 columns.
#[test]
fn panels_and_stacked_tabs_screen() {
    let mut app = App::new_default();
    app.execute("stack.new", Vec::new()).unwrap();
    app.execute("panel.toggle_git", Vec::new()).unwrap();
    app.execute("sql.focus", Vec::new()).unwrap();
    assert_build_snapshot("panels_and_stacked_tabs_100", screen_at(&mut app, 100));
    assert_build_snapshot("panels_and_stacked_tabs_200", screen_at(&mut app, 200));
}

fn drag_to(app: &mut App, from: Rect, to: Rect) {
    press_at(app, from.x + 1, from.y, Instant::now());
    app.handle_mouse_at(
        mouse(MouseEventKind::Drag(MouseButton::Left), to.x + 1, to.y),
        Instant::now(),
    );
    app.handle_mouse_at(
        mouse(MouseEventKind::Up(MouseButton::Left), to.x + 1, to.y),
        Instant::now(),
    );
    draw(app);
}

#[test]
fn tabs_are_dragged_to_other_places() {
    let mut app = app_with_user_tabs();
    draw(&mut app);
    // A top-row tab onto another.
    let (web, settings) = (rect_of(&app, &Hit::Tab(1)), rect_of(&app, &Hit::Tab(3)));
    drag_to(&mut app, web, settings);
    let names: Vec<&str> = app.ws.tabs.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["code", "logs", "extra", "notes"]);
    assert_eq!(active_name(&app), "notes");

    // A stack's tab onto another: the new editor goes before the first.
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    let editor = app.focused_id();
    app.execute("stack.new", Vec::new()).unwrap();
    let second = app.focused_id();
    draw(&mut app);
    let (from, to) = (
        rect_of(&app, &Hit::StackTab(second)),
        rect_of(&app, &Hit::StackTab(editor)),
    );
    drag_to(&mut app, from, to);
    assert_eq!(
        app.ws.active_tab().layout.stack_of(editor),
        [second, editor]
    );
    assert_eq!(app.focused_id(), second);

    // In the DB box too: its consoles are tabs.
    app.execute("sql.open_console", vec!["a.db".into()])
        .unwrap();
    let first = app.focused_id();
    app.execute("sql.open_console", vec!["b.db".into()])
        .unwrap();
    let other = app.focused_id();
    assert_eq!(app.box_of(other), Some(crate::app::Launcher::Db));
    draw(&mut app);
    let (from, to) = (
        rect_of(&app, &Hit::StackTab(other)),
        rect_of(&app, &Hit::StackTab(first)),
    );
    drag_to(&mut app, from, to);
    assert_eq!(
        app.boxes[&crate::app::Launcher::Db].layout.stack_of(first),
        [other, first]
    );
    // Its `×` closes a console; the box stays open on the other.
    draw(&mut app);
    let at = rect_of(&app, &Hit::StackClose(other));
    click(&mut app, at.x, at.y);
    assert!(!app.panes.contains_key(&other));
    assert_eq!(app.modal, Some(crate::app::Launcher::Db));
    assert_eq!(app.focused_id(), first);
}

#[test]
fn a_toolbar_button_runs_its_command_in_its_pane() {
    let mut app = App::new_default();
    let files = app.docks.files;
    assert_eq!(app.panes[&files].save_state()["show_hidden"], false);
    draw(&mut app);
    // `.*` in the files panel's title row shows hidden files.
    let button = rect_of(&app, &Hit::Tool(files, 3));
    click(&mut app, button.x + 1, button.y);
    assert_eq!(app.focus, Focus::Dock(DockKind::Files));
    assert_eq!(app.panes[&files].save_state()["show_hidden"], true);
    // A console's stop button does nothing while nothing runs.
    app.execute("sql.focus", Vec::new()).unwrap();
    let console = app.focused_id();
    let tools = app.panes[&console].toolbar();
    assert_eq!(tools.len(), 3);
    assert!(
        tools.iter().all(|t| !t.enabled),
        "no database, nothing running"
    );
}

#[test]
fn git_toolbar_tooltips_show_the_effective_safe_shortcuts() {
    let mut app = App::new_default();
    app.execute("panel.toggle_git", Vec::new()).unwrap();
    draw(&mut app);
    let git = app.docks.git;
    for (index, key) in [(1, "Ctrl+K"), (2, "Ctrl+Shift+K")] {
        let button = rect_of(&app, &Hit::Tool(git, index));
        let tip = app.tooltip_at((button.x, button.y)).unwrap().join(" ");
        assert!(tip.contains(key), "{tip}");
    }
}

#[test]
fn resting_the_pointer_shows_a_tooltip_that_a_move_or_a_key_takes_away() {
    let mut app = app_with_user_tabs();
    draw(&mut app);
    let files = app.docks.files;
    let button = rect_of(&app, &Hit::Tool(files, 3));
    let start = Instant::now();
    let moved = |app: &mut App, x: u16, y: u16, at: Instant| {
        app.handle_mouse_at(mouse(MouseEventKind::Moved, x, y), at);
    };
    moved(&mut app, button.x, button.y, start);
    assert!(
        !app.hover_tick(start + Duration::from_millis(300)),
        "not yet"
    );
    assert!(app.hover_tick(start + Duration::from_millis(700)));
    let shown = screen(&mut app);
    assert!(shown.contains("Show or hide hidden files"), "{shown}");
    // Another cell: it goes, and comes back only after resting again.
    moved(
        &mut app,
        button.x + 1,
        button.y,
        start + Duration::from_millis(800),
    );
    assert!(app.redraw);
    assert!(!screen(&mut app).contains("Show or hide hidden files"));
    assert!(app.hover_tick(start + Duration::from_millis(1500)));
    // A key takes it away.
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert!(!screen(&mut app).contains("Show or hide hidden files"));

    // A tab says how to use it; a disabled button says so.
    let web = rect_of(&app, &Hit::Tab(1));
    assert_eq!(
        app.tooltip_at((web.x + 1, web.y)).unwrap(),
        ["notes", "Click shows it; drag it to move it"]
    );
    let toggle = app
        .hitmap
        .entries
        .iter()
        .find(|(_, h)| *h == Hit::DockToggle("git"))
        .map(|(r, _)| *r)
        .unwrap();
    assert_eq!(
        app.tooltip_at((toggle.x, toggle.y)).unwrap(),
        ["Toggle git panel  (Alt+9)"]
    );

    // `[ui] tooltips = false`: none.
    app.tooltips = false;
    moved(&mut app, button.x, button.y, start);
    assert!(!app.hover_tick(start + Duration::from_secs(5)));
    assert!(crate::persist::ui_tooltips("[ui]\ntooltips = false\n") == Ok(false));
    assert!(crate::persist::ui_tooltips("[ui]\ntooltips = 1\n").is_err());
}

#[test]
fn every_pane_has_a_right_click_menu() {
    let mut app = App::new_default();
    // The debug panel has no entries of its own: its toolbar's actions, dimmed while nothing
    // runs.
    app.execute("debug.open", Vec::new()).unwrap();
    app.open_context_menu((5, 5));
    let Mode::Context(menu) = &app.mode else {
        panic!("no menu: {:?}", app.mode)
    };
    let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels[0], "Continue");
    assert_eq!(menu.items.last().unwrap().label, "Stop debugging");
    assert!(menu.dimmed.iter().all(|d| *d));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    // The problems list only opens the selected problem.
    app.execute("problems.open", Vec::new()).unwrap();
    app.open_context_menu((5, 5));
    let Mode::Context(menu) = &app.mode else {
        panic!("no menu")
    };
    let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, ["open"]);
    assert_eq!(menu.count(), 1);
}

#[test]
fn a_pane_gives_the_tooltip_for_the_cell_under_the_pointer() {
    let mut app = App::new_default();
    draw(&mut app);
    let files = app.docks.files;
    let inner = app.pane_inner(files).unwrap();
    let tip = app.tooltip_at((inner.x + 2, inner.y)).unwrap();
    assert_eq!(tip[0], app.files_root().display().to_string());
    // On the border, nothing.
    assert_eq!(app.tooltip_at((inner.x + 2, inner.y - 1)), None);
}

#[test]
fn an_open_file_follows_a_move_and_a_triple_click_selects_its_line() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    let old = project.path().join("a.rs");
    std::fs::write(&old, "fn a() {}\nfn b() {}\n").unwrap();
    let mut app = App::new_default();
    let mut files = robotou_files::FilesPane::new(project.path());
    assert!(files.wait_idle(Duration::from_secs(10)));
    app.panes.insert(app.docks.files, Box::new(files));
    app.execute("editor.open", vec![old.display().to_string()])
        .unwrap();
    app.execute(
        "files.move",
        vec!["a.rs".into(), "--into".into(), "src".into()],
    )
    .unwrap();
    let start = Instant::now();
    while !status_text(&app).is_some_and(|s| s.starts_with("moved")) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            status_text(&app)
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    // Three presses on the first line select it, with its line break; typing replaces it.
    let editor = app.focused_id();
    draw(&mut app);
    let inner = app.pane_inner(editor).unwrap();
    let at = Instant::now();
    for i in 0..3 {
        let down = mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 6,
            inner.y + 1,
        );
        app.handle_mouse_at(down, at + Duration::from_millis(100 * i));
        let up = mouse(
            MouseEventKind::Up(MouseButton::Left),
            inner.x + 6,
            inner.y + 1,
        );
        app.handle_mouse_at(up, at + Duration::from_millis(100 * i + 50));
    }
    type_text(&mut app, "x");
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    let moved = project.path().join("src").join("a.rs");
    assert_eq!(std::fs::read_to_string(&moved).unwrap(), "xfn b() {}\n");
    assert!(!old.exists(), "the save went to the new place");
}

#[test]
fn after_a_longer_rest_the_pane_under_the_pointer_is_told_once() {
    let file = TempFile::new("rest.rs", "fn main() {}\n");
    let mut app = App::new_default();
    app.execute(
        "editor.open",
        vec![file.path.to_string_lossy().into_owned()],
    )
    .unwrap();
    let editor = app.focused_id();
    draw(&mut app);
    let inner = app.pane_inner(editor).unwrap();
    let start = Instant::now();
    let at = (inner.x + 5, inner.y + 1);
    app.handle_mouse_at(mouse(MouseEventKind::Moved, at.0, at.1), start);
    assert!(
        !app.hover_tick(start + Duration::from_millis(650)),
        "no tooltip in the text"
    );
    assert_eq!(app.hover.as_ref().and_then(|h| h.rested), None, "not yet");
    app.hover_tick(start + Duration::from_millis(850));
    assert_eq!(app.hover.as_ref().and_then(|h| h.rested), Some(editor));
    assert!(app.hover.as_ref().is_some_and(|h| h.asked));
    // A key: the pane is told the pointer left, and nothing more is asked until it moves.
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    assert!(app.hover.is_none());
}

#[test]
fn a_place_from_the_terminal_opens_from_the_workspace_root_or_says_it_is_missing() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src/lib.rs"), "one\ntwo\nthree\n").unwrap();
    let mut app = App::new_with_root(project.path());
    app.process_requests(vec![robotou_core::Request::OpenAt {
        path: "src/lib.rs".into(),
        line: 2,
        col: 1,
    }]);
    assert!(screen(&mut app).contains("lib.rs"));
    assert!(status_text(&app).is_none_or(|s| !s.contains("no such file")));
    app.process_requests(vec![robotou_core::Request::OpenAt {
        path: "src/gone.rs".into(),
        line: 0,
        col: 0,
    }]);
    let said = status_text(&app).unwrap_or_default();
    assert!(
        said.starts_with("no such file") && said.ends_with("gone.rs"),
        "{said}"
    );
}

#[test]
fn a_server_on_a_thread_is_told_once() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    assert!(!app.tell_on_a_thread(None));
    assert!(app.tell_on_a_thread(Some("read-only")));
    let (text, _) = app.status.clone().unwrap();
    assert!(text.contains("end with robotou") && text.contains("read-only"));
    assert!(!app.tell_on_a_thread(Some("read-only")));
}

/// Every cell of every clickable thing is its own: nothing drawn later, such as a divider, covers it.
fn assert_all_clickable(app: &App, when: &str) {
    // Under an open box's backdrop nothing is meant to be clicked: only what is drawn over it.
    let over_backdrop = app
        .hitmap
        .entries
        .iter()
        .rposition(|(_, hit)| *hit == Hit::Backdrop)
        .map_or(0, |at| at + 1);
    for (rect, hit) in &app.hitmap.entries[over_backdrop..] {
        if matches!(hit, Hit::Pane(_) | Hit::Divider(_)) {
            continue;
        }
        for x in rect.left()..rect.right() {
            let found = app.hitmap.hit(x, rect.y);
            assert_eq!(found, Some(hit), "{when}: at {x},{}", rect.y);
        }
    }
}

#[test]
fn crowded_title_keeps_hit_targets_clear_of_drag_and_window_buttons() {
    let mut app = app_with_user_tabs();
    app.ws.tabs[0].name = "长标签占用更多空间".repeat(3);
    for height in [10, 16] {
        for width in [21, 22, 23, 24, 25, 26, 27, 28, 29, 32, 44, 55, 72, 100, 144] {
            let mut title = ui::WindowTitle {
                name: "工作区与远程主机的名字很长很长",
                buttons: 21,
                drag: 0..0,
            };
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|f| ui::render_window(f, &mut app, Some(&mut title)))
                .unwrap();
            let available = width - title.buttons;
            assert!(
                title.drag.end <= available,
                "{width}x{height}: {:?}",
                title.drag
            );
            let rows = ui::regions(app.screen, true).tabs;
            for (rect, hit) in &app.hitmap.entries {
                if rect.y >= rows.bottom() {
                    continue;
                }
                assert!(
                    !rect.is_empty() && rect.right() <= width,
                    "{width}: {hit:?} {rect:?}"
                );
                if rect.y == 0 {
                    assert!(rect.right() <= available, "{width}: {hit:?} {rect:?}");
                    assert!(!(rect.x..rect.right()).any(|x| title.drag.contains(&x)));
                }
            }
        }
    }
}

#[test]
fn palette_preserves_launcher_row_and_bottom_bars_when_resizing() {
    let mut app = App::new_default();
    open_actions(&mut app);
    for (width, height) in [(44, 22), (25, 12), (50, 11), (95, 24)] {
        draw_sized(&mut app, width, height);
        let popup = app.palette_targets.0;
        let body = ui::regions(app.screen, true).body;
        assert!(!popup.is_empty());
        assert_eq!(popup.intersection(body), popup);
        assert!(app
            .palette_targets
            .1
            .iter()
            .all(|(r, _)| r.intersection(popup) == *r));
    }
}

#[test]
fn buttons_and_tabs_are_not_covered_by_dividers() {
    let mut app = App::new_default();
    app.execute("pane.split_down", Vec::new()).unwrap();
    app.execute("stack.new", Vec::new()).unwrap();
    #[cfg_attr(not(feature = "mail"), allow(unused_mut))]
    let mut panels = vec!["git", "db", "terminal", "agent"];
    #[cfg(feature = "mail")]
    panels.insert(2, "mail");
    for panel in panels {
        app.execute(&format!("panel.toggle_{panel}"), Vec::new())
            .unwrap();
    }
    for width in [100, 160, 200] {
        screen_at(&mut app, width);
        assert_all_clickable(&app, &format!("{width} columns"));
    }
}

/// What is drawn in each part of the top row is what a click there gets, also with characters two
/// cells wide, and there is no gap between two menus.
#[test]
fn the_top_row_is_clicked_where_it_is_drawn() {
    let mut app = app_with_user_tabs();
    app.ws.tabs[0].name = "代码".into();
    app.ws.tabs[1].name = "笔记".into();
    for width in [60, 80, 95, 120, 200] {
        let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text = |rect: Rect| -> String {
            (rect.left()..rect.right())
                .map(|x| buffer[(x, rect.y)].symbol())
                .collect()
        };
        for (rect, hit) in app.hitmap.entries.iter().filter(|(r, _)| r.y == 0) {
            let shown = text(*rect).replace(' ', "");
            let expected = match hit {
                Hit::Menu(index) => crate::menubar::MENUS[*index].0.to_string(),
                Hit::MainMenu => "≡".to_string(),
                Hit::Tab(index) => {
                    let number = app.ws.tab_number(*index).unwrap().to_string();
                    let full = format!("{number}{}", app.ws.tabs[*index].name);
                    if shown == number {
                        number
                    } else {
                        full
                    }
                }
                Hit::Launcher(name) => {
                    let launcher = crate::app::Launcher::from_label(name).unwrap();
                    if shown == launcher.symbol() {
                        shown.clone()
                    } else {
                        format!("{}{}", launcher.symbol(), launcher.word())
                    }
                }
                Hit::AddonLauncher { addon, launcher } => {
                    let descriptor = crate::addons::descriptors()
                        .into_iter()
                        .find(|descriptor| descriptor.id.as_str() == addon)
                        .unwrap();
                    let contribution = descriptor
                        .launchers
                        .iter()
                        .find(|item| item.id.as_str() == launcher)
                        .unwrap();
                    if shown == descriptor.icon {
                        shown.clone()
                    } else {
                        format!("{}{}", descriptor.icon, contribution.title)
                    }
                }
                Hit::DockToggle(name) if shown.len() == 1 => name[..1].to_string(),
                Hit::DockToggle(name) => name.to_string(),
                other => panic!("{other:?} in the top row"),
            };
            assert_eq!(shown, expected, "{hit:?} at {width} columns");
        }
        let menus: Vec<Rect> = crate::menubar::ORDER
            .into_iter()
            .filter(|_| width >= crate::menubar::WORDS_FROM)
            .map(|i| rect_of(&app, &Hit::Menu(i)))
            .collect();
        for pair in menus.windows(2) {
            assert_eq!(pair[0].right(), pair[1].left(), "no gap");
        }
    }
}

/// Problems, a preview and the like are closed with the `×` of their tab, Alt+W, or the tab's menu; the
/// last one leaves an empty editor.
#[test]
fn tabs_opened_into_the_main_area_can_be_closed() {
    for how in ["x", "alt+w", "menu", "ctrl+f4"] {
        let mut app = App::new_default();
        let editor = app.focused_id();
        app.execute("problems.open", Vec::new()).unwrap();
        let opened = app.focused_id();
        let close = |app: &mut App, id| {
            draw(app);
            match how {
                "x" => {
                    let at = rect_of(app, &Hit::StackClose(id));
                    click(app, at.x, at.y);
                }
                "alt+w" => press(app, KeyCode::Char('w'), KeyModifiers::ALT),
                "ctrl+f4" => press(app, KeyCode::F(4), KeyModifiers::CONTROL),
                _ => {
                    let at = rect_of(app, &Hit::StackTab(id));
                    let right = MouseEventKind::Down(MouseButton::Right);
                    app.handle_mouse_at(mouse(right, at.x + 1, at.y), Instant::now());
                    press(app, KeyCode::Char('c'), KeyModifiers::NONE);
                }
            }
        };
        close(&mut app, opened);
        assert!(!app.panes.contains_key(&opened), "{how}");
        assert_eq!(app.focused_id(), editor, "{how}");

        // Alone in the main area: an empty editor takes its place.
        app.execute("problems.open", Vec::new()).unwrap();
        let opened = app.focused_id();
        app.focus_pane(editor);
        app.execute("pane.close", Vec::new()).unwrap();
        assert_eq!(app.ws.active_tab().layout.pane_ids(), [opened], "{how}");
        close(&mut app, opened);
        assert!(!app.panes.contains_key(&opened), "{how}");
        assert_eq!(app.focused_kind(), PaneKind::Editor, "{how}");
        draw(&mut app);
        assert!(app.execute("pane.close", Vec::new()).is_err(), "{how}");
    }
}

#[test]
fn closing_a_pane_with_unsaved_text_asks_first() {
    let file = TempFile::new("closed.txt", "x\n");
    let mut app = App::new_default();
    app.execute("stack.new", Vec::new()).unwrap();
    let path = file.path.to_string_lossy().into_owned();
    app.execute("editor.open", vec![path]).unwrap();
    let id = app.focused_id();
    press(&mut app, KeyCode::Char('!'), KeyModifiers::NONE);
    draw(&mut app);
    let at = rect_of(&app, &Hit::StackClose(id));
    click(&mut app, at.x, at.y);
    assert!(app.panes.contains_key(&id));
    assert!(crate::confirm::asked(&app).contains("closed.txt"));
    draw(&mut app);
    let (x, y) = crate::confirm::yes_button(&app);
    click(&mut app, x, y);
    assert!(!app.panes.contains_key(&id));
}

/// With more tabs than fit, the one shown is always there, and `‹` and `›` go to the others.
#[test]
fn every_tab_of_a_full_row_can_be_reached() {
    let mut app = App::new_default();
    for n in 0..12 {
        let name = format!("数据库 {n}.db");
        app.execute("sql.open_console", vec![name]).unwrap();
    }
    // The consoles are tabs of the DB box, the first in place of the blank one.
    let stack = app.boxes[&crate::app::Launcher::Db]
        .layout
        .stack_of(app.focused_id());
    assert_eq!(stack.len(), 12);
    for step in (0..11).rev() {
        draw(&mut app);
        assert_all_clickable(&app, "a full row");
        rect_of(&app, &Hit::StackClose(app.focused_id()));
        let at = rect_of(&app, &Hit::StackTab(stack[step]));
        click(&mut app, at.x, at.y);
        assert_eq!(app.focused_id(), stack[step]);
    }
}

/// Where something is typed, the terminal's own cursor is there; a pane without the focus and a
/// menu show none.
#[test]
fn inputs_have_the_terminals_cursor() {
    let cursor = |app: &mut App, height: u16| {
        let mut terminal = Terminal::new(TestBackend::new(100, height)).unwrap();
        let mut at = None;
        let done = terminal.draw(|frame| {
            ui::render(frame, app);
        });
        done.unwrap();
        if terminal.backend().cursor_visible() {
            at = Some(terminal.backend().cursor_position());
        }
        at
    };
    let mut app = App::new_default();
    assert_eq!(cursor(&mut app, 30), None, "the welcome screen");
    let file = TempFile::new("cursor.txt", "x\n");
    let path = file.path.to_string_lossy().into_owned();
    app.execute("editor.open", vec![path]).unwrap();
    let start = cursor(&mut app, 30).expect("the editor");
    press(&mut app, KeyCode::Char('中'), KeyModifiers::NONE);
    let after = cursor(&mut app, 30).expect("the editor");
    assert_eq!((after.x, after.y), (start.x + 2, start.y));

    press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    let find = cursor(&mut app, 30).expect("the find bar");
    assert!(find.y < start.y + 1 && find.x != after.x, "{find:?}");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    app.execute("panel.toggle_agent", Vec::new()).unwrap();
    let agent = cursor(&mut app, 30).expect("the agent's input");
    assert!(agent.y > 20, "{agent:?}");
    app.execute("remote.open", Vec::new()).unwrap();
    assert!(matches!(app.mode, Mode::HostPicker(_)));
    let empty = cursor(&mut app, 30).expect("the host picker");
    press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE);
    assert_eq!(cursor(&mut app, 30).unwrap().x, empty.x + 1);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('f'), KeyModifiers::ALT);
    assert!(matches!(app.mode, Mode::Context(_)));
    assert_eq!(cursor(&mut app, 30), None, "a menu");
}

#[test]
fn newly_split_editor_is_attached_to_the_app_publication_gate() {
    let project = Fixture::new();
    let file = project.root().join("new-pane.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&project.root());
    app.split_focused(robotou_core::SplitDir::Right).unwrap();
    app.open_file(file.clone());
    app.execute("editor.insert_text", vec!["dirty ".into()])
        .unwrap();
    assert!(app.local_publication_gate.is_dirty(&file));
    assert!(app.local_publication_gate.admit(&file).is_none());
}

#[test]
fn workspace_edit_across_panes_is_admitted_before_either_pane_changes() {
    let project = Fixture::new();
    let first = project.root().join("first.txt");
    let second = project.root().join("second.txt");
    std::fs::write(&first, "first\n").unwrap();
    std::fs::write(&second, "second\n").unwrap();
    let mut app = App::new_with_root(&project.root());
    app.open_file(first.clone());
    app.split_focused(robotou_core::SplitDir::Right).unwrap();
    app.open_file(second.clone());
    let edit = |path: &std::path::Path, text: &str| {
        (
            path.to_path_buf(),
            vec![robotou_core::TextEditC {
                range: robotou_core::LspRange::new(
                    robotou_core::LspPos::new(0, 0),
                    robotou_core::LspPos::new(0, 0),
                ),
                text: text.into(),
            }],
        )
    };
    let first_epoch = app
        .panes
        .values()
        .find_map(|pane| pane.open_file_edit_epoch(&first))
        .unwrap();
    let second_epoch = app
        .panes
        .values()
        .find_map(|pane| pane.open_file_edit_epoch(&second))
        .unwrap();
    let locations: Vec<_> = app
        .panes
        .iter()
        .filter(|(_, pane)| pane.kind() == PaneKind::Editor)
        .map(|(id, pane)| (*id, pane.location()))
        .collect();
    let publication = app
        .local_publication_gate
        .admit(&second)
        .expect("the clean second file can be published");
    app.apply_workspace_edit(vec![edit(&first, "A "), edit(&second, "B ")]);
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_text(&first)),
        Some("first\n".into())
    );
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_text(&second)),
        Some("second\n".into())
    );
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_edit_epoch(&first)),
        Some(first_epoch)
    );
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_edit_epoch(&second)),
        Some(second_epoch)
    );
    for (id, location) in locations {
        assert_eq!(app.panes[&id].location(), location);
    }
    assert!(!app.local_publication_gate.is_dirty(&first));
    assert!(!app.local_publication_gate.is_dirty(&second));

    drop(publication);
    app.apply_workspace_edit(vec![edit(&first, "A "), edit(&second, "B ")]);
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_text(&first)),
        Some("A first\n".into())
    );
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_text(&second)),
        Some("B second\n".into())
    );
    assert_eq!(
        app.panes
            .values()
            .filter(|pane| pane.open_file_text(&first).is_some())
            .count(),
        1
    );
    assert_eq!(
        app.panes
            .values()
            .filter(|pane| pane.open_file_text(&second).is_some())
            .count(),
        1
    );
}

#[test]
fn workspace_edit_drops_earlier_admission_when_a_later_target_is_refused() {
    let project = Fixture::new();
    let first = project.root().join("first.txt");
    let second = project.root().join("second.txt");
    std::fs::write(&first, "first\n").unwrap();
    std::fs::write(&second, "second\n").unwrap();
    let mut app = App::new_with_root(&project.root());
    app.open_file(first.clone());
    app.open_file(second.clone());
    let edit = |path: &std::path::Path, text: &str| {
        (
            path.to_path_buf(),
            vec![robotou_core::TextEditC {
                range: robotou_core::LspRange::new(
                    robotou_core::LspPos::new(0, 0),
                    robotou_core::LspPos::new(0, 0),
                ),
                text: text.into(),
            }],
        )
    };
    let first_epoch = app
        .panes
        .values()
        .find_map(|pane| pane.open_file_edit_epoch(&first))
        .unwrap();
    let publication = app.local_publication_gate.admit(&second).unwrap();
    app.apply_workspace_edit(vec![edit(&first, "A "), edit(&second, "B ")]);
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_text(&first)),
        Some("first\n".into())
    );
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_edit_epoch(&first)),
        Some(first_epoch)
    );
    assert!(!app.local_publication_gate.is_dirty(&first));
    drop(publication);
    app.apply_workspace_edit(vec![edit(&first, "A "), edit(&second, "B ")]);
    assert_eq!(
        app.panes
            .values()
            .find_map(|pane| pane.open_file_text(&first)),
        Some("A first\n".into())
    );
}

#[test]
fn workspace_edit_staging_failure_changes_nothing_and_can_retry() {
    let project = Fixture::new();
    let open = project.root().join("open.txt");
    let staged = project.root().join("staged.txt");
    let missing = project.root().join("missing.txt");
    std::fs::write(&open, "open\n").unwrap();
    std::fs::write(&staged, "staged\n").unwrap();
    let mut app = App::new_with_root(&project.root());
    app.open_file(open.clone());
    let origin = app
        .panes
        .iter()
        .find_map(|(id, pane)| pane.open_file_text(&open).is_some().then_some(*id))
        .unwrap();
    let location = app.panes[&origin].location();
    let epoch = app.panes[&origin].open_file_edit_epoch(&open).unwrap();
    let edit = |path: &std::path::Path, text: &str| {
        (
            path.to_path_buf(),
            vec![robotou_core::TextEditC {
                range: robotou_core::LspRange::new(
                    robotou_core::LspPos::new(0, 0),
                    robotou_core::LspPos::new(0, 0),
                ),
                text: text.into(),
            }],
        )
    };
    let edits = vec![edit(&open, "A "), edit(&staged, "B "), edit(&missing, "C ")];
    app.apply_workspace_edit(edits.clone());
    assert_eq!(app.panes[&origin].location(), location);
    assert_eq!(app.panes[&origin].open_file_edit_epoch(&open), Some(epoch));
    assert_eq!(
        app.panes[&origin].open_file_text(&open),
        Some("open\n".into())
    );
    assert!(app.panes[&origin].open_file_text(&staged).is_none());
    assert!(app.panes[&origin].open_file_text(&missing).is_none());
    assert!(!app.local_publication_gate.is_dirty(&open));
    assert!(!app.local_publication_gate.is_dirty(&staged));
    assert!(!app.local_publication_gate.is_dirty(&missing));
    let message = status_text(&app).unwrap();
    assert!(
        message.contains(&missing.display().to_string()),
        "{message}"
    );
    assert!(!message.contains("edited 3 files"), "{message}");

    std::fs::write(&missing, "missing\n").unwrap();
    app.apply_workspace_edit(edits);
    assert_eq!(
        status_text(&app),
        Some("edited 3 files — Ctrl+S to save each")
    );
    assert_eq!(
        app.panes[&origin].open_file_text(&open),
        Some("A open\n".into())
    );
    assert_eq!(
        app.panes[&origin].open_file_text(&staged),
        Some("B staged\n".into())
    );
    assert_eq!(
        app.panes[&origin].open_file_text(&missing),
        Some("C missing\n".into())
    );
}

#[test]
fn editor_opened_into_a_stack_is_attached_to_the_app_publication_gate() {
    let project = Fixture::new();
    let file = project.root().join("stack-pane.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&project.root());
    app.open_in_stack(crate::panes::make_pane(
        &PaneKind::Editor,
        &serde_json::Value::Null,
    ));
    app.open_file(file.clone());
    app.execute("editor.insert_text", vec!["dirty ".into()])
        .unwrap();
    assert!(app.local_publication_gate.is_dirty(&file));
    assert!(app.local_publication_gate.admit(&file).is_none());
}

#[test]
fn restored_session_editor_refuses_a_clean_edit_during_publication_before_poll() {
    let project = Fixture::new();
    let file = project.root().join("restored.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut saved = App::new_with_root(&project.root());
    saved.open_file(file.clone());
    let session = saved.capture();

    let mut app = App::new_with_root(&project.root());
    app.apply_session(session);
    let publication = app
        .local_publication_gate
        .admit(&file)
        .expect("clean restored file can be published");
    let started = Instant::now();
    app.execute("editor.insert_text", vec!["blocked ".into()])
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        status_text(&app),
        Some("file publication is finishing; try editing again")
    );
    assert!(!app.local_publication_gate.is_dirty(&file));

    drop(publication);
    app.execute("editor.insert_text", vec!["dirty ".into()])
        .unwrap();
    assert!(app.local_publication_gate.is_dirty(&file));
}

#[test]
fn fallback_editor_refuses_a_clean_edit_during_publication_before_poll() {
    let project = Fixture::new();
    let file = project.root().join("fallback.txt");
    std::fs::write(&file, "saved\n").unwrap();
    let mut app = App::new_with_root(&project.root());
    let old = app.focused_id();
    app.panes.insert(
        old,
        crate::panes::make_pane(&PaneKind::GitHistory, &serde_json::Value::Null),
    );
    app.execute("pane.close", Vec::new()).unwrap();
    assert_eq!(app.focused_kind(), PaneKind::Editor);
    app.open_file(file.clone());

    let publication = app
        .local_publication_gate
        .admit(&file)
        .expect("clean fallback file can be published");
    let started = Instant::now();
    app.execute("editor.insert_text", vec!["blocked ".into()])
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        status_text(&app),
        Some("file publication is finishing; try editing again")
    );
    assert!(!app.local_publication_gate.is_dirty(&file));

    drop(publication);
    app.execute("editor.insert_text", vec!["dirty ".into()])
        .unwrap();
    assert!(app.local_publication_gate.is_dirty(&file));
}

#[test]
fn transfer_reservation_blocks_other_pane_save_and_unmarked_subtree_move_delete() {
    use robotou_core::workspace_fs::RelPath;
    use robotou_core::{
        Request, TransferCollisionPolicy, TransferDestinationIntent, TransferOperation,
        TransferRequest, TransferRequestId,
    };

    let project = Fixture::new();
    let root = project.root();
    let main = root.join("src/main.rs");
    let original = std::fs::read_to_string(&main).unwrap();
    let mut app = App::new_with_root(&root);
    app.open_file(main.clone());
    app.execute("editor.insert_text", vec!["// blocked save\n".into()])
        .unwrap();
    app.process_requests(vec![Request::StartTransfer(TransferRequest {
        id: TransferRequestId(90),
        workspace_generation: app.workspace_generation,
        mark_generation: None,
        collision_policy: TransferCollisionPolicy::Ask,
        operation: TransferOperation::Download {
            sources: vec![RelPath::parse("README.md").unwrap()],
            destination: main.clone(),
            intent: TransferDestinationIntent::ExactFile,
        },
    })]);
    let started = Instant::now();
    while !matches!(app.mode, Mode::TransferConfirm(_)) {
        app.tick();
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    let Mode::TransferConfirm(conflict) = &app.mode else {
        unreachable!()
    };
    assert!(
        !conflict.overwrite_allowed(),
        "the typed nested editor path must disable overwrite of that exact destination"
    );
    assert!(app.transfer_reserves_local_path(&main));
    assert!(app.transfer_reserves_local_path(&root.join("src")));

    app.execute("editor.save", Vec::new()).unwrap();
    assert_eq!(status_text(&app), Some("wait for the transfer to finish"));
    assert_eq!(std::fs::read_to_string(&main).unwrap(), original);

    app.execute(
        "files.move",
        vec!["src".into(), "--into".into(), "target".into()],
    )
    .unwrap();
    assert_eq!(status_text(&app), Some("wait for the transfer to finish"));
    assert!(root.join("src").is_dir());
    assert!(!root.join("target/src").exists());

    app.execute(
        "files.delete_now",
        vec![root.join("src").display().to_string()],
    )
    .unwrap();
    assert_eq!(status_text(&app), Some("wait for the transfer to finish"));
    assert!(main.is_file());

    let mut files = robotou_files::FilesPane::new(&root);
    assert!(files.wait_idle(Duration::from_secs(10)));
    files.reveal(root.join("src"));
    assert!(files.wait_idle(Duration::from_secs(10)));
    let mut ctx = robotou_core::Ctx::new();
    robotou_core::Pane::handle_key(
        &mut files,
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        &mut ctx,
    );
    app.process_requests(ctx.take_requests());
    app.panes.insert(app.docks.files, Box::new(files));
    app.execute("files.move_prompt", Vec::new()).unwrap();
    app.execute("files.move_marked", vec!["target".into()])
        .unwrap();
    assert_eq!(status_text(&app), Some("wait for the transfer to finish"));
    assert!(root.join("src").is_dir());
    assert!(!root.join("target/src").exists());

    app.stop_active_transfer();
    let started = Instant::now();
    while app.transfer_running() {
        app.tick();
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(unix)]
#[test]
fn app_folder_transfer_conflicts_apply_all_cancel_and_summary_are_exact() {
    use robotou_core::workspace_fs::RelPath;
    use robotou_core::{
        Request, TransferCollisionPolicy, TransferOperation, TransferRequest, TransferRequestId,
    };
    use std::os::unix::fs::symlink;

    fn start(app: &mut App, source: PathBuf) {
        app.process_requests(vec![Request::StartTransfer(TransferRequest {
            id: TransferRequestId(1),
            workspace_generation: app.workspace_generation,
            mark_generation: None,
            collision_policy: TransferCollisionPolicy::Ask,
            operation: TransferOperation::Upload {
                sources: vec![source],
                destination: RelPath::root(),
            },
        })]);
    }

    fn wait_for_conflict(app: &mut App) {
        let start = Instant::now();
        while !matches!(app.mode, Mode::TransferConfirm(_)) {
            app.tick();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "conflict did not appear"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let Mode::TransferConfirm(state) = &app.mode else {
            unreachable!()
        };
        assert_eq!(
            state.focus(),
            crate::transfer_confirm::TransferConfirmFocus::Cancel
        );
        assert!(!state.apply_to_all());
    }

    fn wait_done(app: &mut App) -> Arc<robotou_core::TransferStatus> {
        let start = Instant::now();
        loop {
            app.tick();
            if let Some(status) = app.last_transfer_status() {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "transfer did not finish"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn fixture(two_conflicts: bool) -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
        let source_parent = tempfile::tempdir().unwrap();
        let source = source_parent.path().join("tree");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir_all(source.join(".git")).unwrap();
        std::fs::write(source.join("a.txt"), "new-a").unwrap();
        if two_conflicts {
            std::fs::write(source.join("b.txt"), "new-b").unwrap();
        }
        std::fs::write(source.join("nested/z.txt"), "nested").unwrap();
        std::fs::write(source.join(".git/config"), "secret").unwrap();
        symlink("a.txt", source.join("link.txt")).unwrap();

        let destination = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(destination.path().join("tree")).unwrap();
        std::fs::write(destination.path().join("tree/a.txt"), "old-a").unwrap();
        if two_conflicts {
            std::fs::write(destination.path().join("tree/b.txt"), "old-b").unwrap();
        }
        (source_parent, destination, source)
    }

    // Skip leaves the conflict untouched and copies the independent nested file.
    {
        let (_source_parent, destination, source) = fixture(false);
        let mut app = App::new_with_root(destination.path());
        start(&mut app, source);
        wait_for_conflict(&mut app);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let status = wait_done(&mut app);
        assert_eq!((status.counts.copied, status.counts.skipped), (1, 1));
        assert_eq!(
            std::fs::read_to_string(destination.path().join("tree/a.txt")).unwrap(),
            "old-a"
        );
        assert_eq!(
            std::fs::read_to_string(destination.path().join("tree/nested/z.txt")).unwrap(),
            "nested"
        );
        assert!(!destination.path().join("tree/.git").exists());
        assert!(!destination.path().join("tree/link.txt").exists());
        let details = status.message.as_deref().unwrap_or_default();
        assert!(
            details.contains("1 .git") && details.contains("1 link/junction"),
            "{details}"
        );
    }

    // Overwrite once replaces the shown version.
    {
        let (_source_parent, destination, source) = fixture(false);
        let mut app = App::new_with_root(destination.path());
        start(&mut app, source);
        wait_for_conflict(&mut app);
        press(&mut app, KeyCode::BackTab, KeyModifiers::NONE);
        press(&mut app, KeyCode::BackTab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let status = wait_done(&mut app);
        assert_eq!((status.counts.copied, status.counts.skipped), (2, 0));
        assert_eq!(
            std::fs::read_to_string(destination.path().join("tree/a.txt")).unwrap(),
            "new-a"
        );
    }

    // Apply-to-all overwrite resolves both conflicts without opening a second box.
    {
        let (_source_parent, destination, source) = fixture(true);
        let mut app = App::new_with_root(destination.path());
        start(&mut app, source);
        wait_for_conflict(&mut app);
        press(&mut app, KeyCode::BackTab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        press(&mut app, KeyCode::BackTab, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let status = wait_done(&mut app);
        assert_eq!((status.counts.copied, status.counts.skipped), (3, 0));
        assert_eq!(
            std::fs::read_to_string(destination.path().join("tree/a.txt")).unwrap(),
            "new-a"
        );
        assert_eq!(
            std::fs::read_to_string(destination.path().join("tree/b.txt")).unwrap(),
            "new-b"
        );
    }

    // Cancel is initially focused, starts no conflicting file, and accounts all files.
    {
        let (_source_parent, destination, source) = fixture(false);
        let mut app = App::new_with_root(destination.path());
        start(&mut app, source);
        wait_for_conflict(&mut app);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let status = wait_done(&mut app);
        assert_eq!(
            (
                status.counts.total,
                status.counts.copied,
                status.counts.skipped,
                status.counts.failed,
                status.counts.not_started,
            ),
            (2, 0, 0, 0, 2)
        );
        assert!(status.counts.is_complete());
        assert_eq!(
            std::fs::read_to_string(destination.path().join("tree/a.txt")).unwrap(),
            "old-a"
        );
        assert!(!destination.path().join("tree/nested/z.txt").exists());
    }

    // The same App path also downloads a whole workspace folder into a local container.
    {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join("from/nested")).unwrap();
        std::fs::write(workspace.path().join("from/nested/file.txt"), "downloaded").unwrap();
        let destination = tempfile::tempdir().unwrap();
        let mut app = App::new_with_root(workspace.path());
        app.process_requests(vec![Request::StartTransfer(TransferRequest {
            id: TransferRequestId(2),
            workspace_generation: app.workspace_generation,
            mark_generation: None,
            collision_policy: TransferCollisionPolicy::Ask,
            operation: TransferOperation::Download {
                sources: vec![RelPath::parse("from").unwrap()],
                destination: destination.path().to_path_buf(),
                intent: robotou_core::TransferDestinationIntent::Container,
            },
        })]);
        let status = wait_done(&mut app);
        assert_eq!((status.counts.copied, status.counts.failed), (1, 0));
        assert_eq!(
            std::fs::read_to_string(destination.path().join("from/nested/file.txt")).unwrap(),
            "downloaded"
        );
    }

    // Quitting while a conflict is open asks first, requests a boundary stop, and does not exit
    // until the transfer has settled.
    {
        let (_source_parent, destination, source) = fixture(false);
        let mut app = App::new_with_root(destination.path());
        start(&mut app, source);
        wait_for_conflict(&mut app);
        app.execute("app.quit", Vec::new()).unwrap();
        assert!(matches!(app.mode, Mode::Confirm(_)));
        assert!(!app.quit);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(!app.quit);
        let status = wait_done(&mut app);
        assert_eq!(status.counts.not_started, 2);
        app.execute("app.quit", Vec::new()).unwrap();
        app.answer_confirm(true);
        assert!(app.quit);
    }
}

#[test]
fn file_tab_context_uses_clicked_file_and_keyboard_uses_active_file() {
    let a = TempFile::new("tabs-a", "alpha");
    let b = TempFile::new("tabs-b", "beta");
    let mut app = App::new_default();
    for file in [&a, &b] {
        app.execute(
            "editor.open",
            vec![file.path.to_string_lossy().into_owned()],
        )
        .unwrap();
    }
    type_text(&mut app, "changed");
    let (x, y) = find_text(&draw(&mut app), "tabs-a").unwrap();
    right_click(&mut app, x, y);
    let Mode::Context(menu) = &app.mode else {
        panic!("no file menu")
    };
    assert_eq!(menu.dimmed, [false, false, true, false, false]);
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
    let question = crate::confirm::asked(&app);
    assert!(question.contains("tabs-b") && !question.contains("tabs-a"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.focused_sub_tab_count(), 2);
    draw_sized(&mut app, 50, 14);
    press(&mut app, KeyCode::F(10), KeyModifiers::SHIFT);
    press(&mut app, KeyCode::Char('t'), KeyModifiers::NONE);
    let Mode::Context(menu) = &app.mode else {
        panic!("no file menu")
    };
    assert_eq!(menu.dimmed, [false, false, false, true, false]);
    press(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
    let question = crate::confirm::asked(&app);
    assert!(question.contains("tabs-a") && !question.contains("tabs-b"));
    draw(&mut app);
    let (x, y) = crate::confirm::yes_button(&app);
    click(&mut app, x, y);
    assert_eq!(app.focused_sub_tab_count(), 1);
    assert!(screen(&mut app).contains("changed"));
}

#[test]
fn terminal_right_click_closes_only_the_clicked_tab() {
    let mut app = App::new_default();
    for name in ["first-job", "second-job"] {
        app.execute("term.new", vec![name.into()]).unwrap();
    }
    let (x, y) = find_text(&draw(&mut app), "first-job").unwrap();
    right_click(&mut app, x, y);
    let Mode::Context(menu) = &app.mode else {
        panic!("no terminal tab menu")
    };
    assert!(menu.items[0]
        .command
        .as_str()
        .starts_with("term.close_tab "));
    assert!(menu.keys.is_empty());
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.focused_sub_tab_count(), 2);
    draw(&mut app);
    right_click(&mut app, x, y);
    let (mx, my) = find_text(&draw(&mut app), "Close terminal session").unwrap();
    click(&mut app, mx, my);
    assert_eq!(app.focused_sub_tab_count(), 1);
    assert!(screen(&mut app).contains("second-job"));
}

#[test]
fn launcher_order_changes_live_with_settings_last_and_menu_arrows_in_visual_order() {
    let mut app = App::new_default();
    let top = screen(&mut app);
    let plugins = top.lines().nth(1).unwrap();
    let top = top.lines().next().unwrap();
    assert!(top.contains("File Edit Sessions View Go Run Help"), "{top}");
    assert!(plugins.find("DB").unwrap() < plugins.find("OTP").unwrap());
    assert!(top.trim_matches('"').trim_end().ends_with("Settings"));
    app.execute(
        "ui.reload_status_metrics",
        vec!["[ui]\nlauncher_order='otp db mail'".into()],
    )
    .unwrap();
    let top = screen(&mut app);
    let plugins = top.lines().nth(1).unwrap();
    let top = top.lines().next().unwrap();
    assert!(plugins.find("OTP").unwrap() < plugins.find("DB").unwrap());
    assert!(top.trim_matches('"').trim_end().ends_with("Settings"));
    for bad in ["otp OTP", "settings", "db,mail"] {
        assert!(
            crate::persist::ui_launcher_order(&format!("[ui]\nlauncher_order='{bad}'")).is_err()
        );
    }
    app.open_menu(1);
    for i in [6, 2, 3, 4, 5, 0] {
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        assert!(
            matches!(&app.mode,Mode::Context(menu) if menu.bar==Some(i) && menu.at.0==rect_of(&app,&Hit::Menu(i)).x)
        );
    }
}

#[test]
fn kitty_addon_badge_tracks_the_modal_and_falls_back_to_text() {
    use crate::preview::inline::graphics::{Display, Protocol};
    let mut app = App::new_default();
    app.execute("otp.open", Vec::new()).unwrap();
    draw(&mut app);
    assert!(app.image_paint(100, 30).is_none());
    app.image_display = Display {
        protocol: Protocol::Kitty,
        cell: (9, 18),
    };
    let tile = app.image_paint(100, 30).unwrap();
    assert_eq!((tile.placement.width, tile.placement.height), (18, 18));
    assert!(tile.data.starts_with("iVBOR"));
    assert!(app.image_paint(20, 5).is_none());
    app.close_modal();
    assert!(app.image_paint(100, 30).is_none());
}

#[test]
fn root_creation_from_the_files_prompt_writes_the_typed_name() {
    for (command, name, folder) in [
        ("files.new_folder_prompt", "新目录", true),
        ("files.new_file_prompt", "new note.txt", false),
    ] {
        let project = tempfile::tempdir().unwrap();
        let mut app = App::new_with_root(project.path());
        app.execute(command, vec![]).unwrap();
        assert!(matches!(app.mode, Mode::Palette(_)));
        for ch in name.chars() {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let path = project.path().join(name);
        let start = Instant::now();
        while !path.exists() {
            app.tick();
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{}",
                screen(&mut app)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(path.is_dir(), folder);
        assert_eq!(path.is_file(), !folder);
    }
}

#[test]
fn desktop_paste_copies_files_and_folders_and_keeps_local_sources() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let tree = from.path().join("资料");
    let note = from.path().join("new note.txt");
    std::fs::create_dir_all(tree.join("nested")).unwrap();
    std::fs::write(tree.join("nested/data"), "nested").unwrap();
    std::fs::write(&note, "original").unwrap();
    for terminal in [false, true] {
        let out = to
            .path()
            .join(if terminal { "terminal" } else { "desktop" });
        std::fs::create_dir(&out).unwrap();
        let mut app = App::new_with_root(&out);
        app.focus_pane(app.docks.files);
        if terminal {
            let uri = url::Url::from_file_path(&note).unwrap();
            app.handle_paste(&format!("copy\r\n{uri}\r\n{}\r\n", tree.display()));
        } else {
            app.open_context_menu((1, 1));
            let Mode::Context(menu) = &app.mode else {
                panic!()
            };
            let at = menu
                .items
                .iter()
                .position(|item| item.command.as_str() == "files.paste")
                .unwrap();
            assert!(!menu.dimmed[at]);
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            crate::file_actions::paste::fixture::FILES.set(vec![note.clone(), tree.clone()]);
            press(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        }
        let start = Instant::now();
        while app.transfer_running() {
            app.tick();
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            std::fs::read_to_string(out.join("new note.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("资料/nested/data")).unwrap(),
            "nested"
        );
        assert!(note.exists() && tree.exists());
        for invalid in [
            "--overwrite",
            "file://remote/share/name",
            "../bad",
            "https://example.com",
            "",
        ] {
            assert!(app.paste_file_text(invalid).is_err());
        }
    }
}

#[test]
fn mac_prefix_uses_active_bindings_in_menus_and_keyboard_and_mouse_dispatch() {
    let mut app = app_with_user_tabs();
    app.keymap = crate::persist::preset_keymap("[keys]\npreset = 'mac'").0;
    assert_eq!(app.chord_of("goto.file"), "F12 N");
    assert_eq!(app.chord_of("keys.show"), "F12 K");
    assert_eq!(app.chord_of("sync.now"), "F12 S");
    app.open_menu(3);
    let Mode::Context(menu) = &app.mode else {
        panic!()
    };
    assert_eq!(&menu.keys[..3], &["F12 N", "F12 A", "F12 Shift+N"]);
    app.handle_key(KeyCode::Esc.into());
    app.handle_key(KeyCode::F(12).into());
    assert!(screen_sized(&mut app, 36, 12).contains("Cancel shortcut"));
    app.handle_key(KeyCode::Esc.into());
    assert!(!app.prefix.pending);
    app.handle_key(KeyCode::F(12).into());
    type_text(&mut app, "]");
    assert_eq!(active_name(&app), "notes");
    app.handle_key(KeyCode::F(12).into());
    screen_sized(&mut app, 120, 24);
    let rect = app.hint_targets.iter().find(|(_, action)| {
        matches!(action, crate::hintbar::HintAction::Keys(keys) if keys[0].code == KeyCode::Char('['))
    }).unwrap().0;
    click(&mut app, rect.x, rect.y);
    assert_eq!(active_name(&app), "code");
    app.handle_key(KeyCode::F(12).into());
    type_text(&mut app, "a");
    assert_eq!(palette(&app).text(), ">");
}

#[test]
fn mac_prefix_respects_overrides_focus_and_literal_input() {
    let mut app = App::new_default();
    app.keymap = Keymap::preset("mac").unwrap();
    app.keymap.merge_toml("[[bind]]\nkey='f12'\ncommand='goto.file'\n[[bind]]\nkey='f7'\ncommand='keys.prefix'\n[[bind]]\nkey='alt+n'\ncommand='palette.open'").unwrap();
    assert_eq!(app.chord_of("goto.file"), "F12");
    assert_eq!(app.chord_of("palette.open"), "F7 N");
    app.handle_key(KeyCode::F(7).into());
    app.set_application_focused(false);
    assert!(!app.prefix.pending);
    app.set_application_focused(true);
    app.handle_key(KeyCode::F(7).into());
    type_text(&mut app, "n");
    assert_eq!(palette(&app).text(), ">");
    type_text(&mut app, "å");
    app.handle_key(KeyCode::F(7).into());
    app.handle_paste("中文");
    assert!(!app.prefix.pending);
    assert_eq!(palette(&app).text(), ">å中文");
}

#[cfg(feature = "desktop")]
#[test]
fn git_dock_drag_tracks_pixels_across_redraw_and_stops_on_release() {
    let mut app = App::new_default();
    let id = app.docks.git;
    app.ws.active_tab_mut().docks.git = true;
    let commits = (0..500)
        .map(|i| robotou_git::Commit {
            hash: format!("{i:040}"),
            subject: format!("entry {i}"),
            time: i,
            refs: vec![],
            parents: vec![],
            author: "test".into(),
        })
        .collect();
    app.panes.insert(
        id,
        Box::new(robotou_git::GitPane::preloaded(
            std::path::Path::new("/repo"),
            commits,
            vec![],
        )),
    );
    let bar = |app: &mut App| {
        draw_sized(app, 114, 33);
        app.scrollbars_drawn
            .iter()
            .find(|(pane, _)| *pane == id)
            .unwrap()
            .1
            .bar
    };
    let press = |app: &mut App, b: robotou_core::Scrollbar, y: usize| {
        app.scrollbar_press = Some((y, 18));
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            b.track.x,
            (y / 18) as u16,
        ));
        app.scrollbar_press = None;
        assert!(app.scrollbar_drag.is_some());
    };
    let b = bar(&mut app);
    let start = b.pixel_thumb(18).start;
    press(&mut app, b, start + 4);
    for dy in [1, 3, 7, 12, 18, 50, 12, 3] {
        assert!(app.drag_git_scrollbar(dy, 18));
        let b = bar(&mut app);
        assert_eq!(b.pixel_thumb(18).start, start + dy as usize);
    }
    let b = bar(&mut app);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 0, 0));
    assert!(!app.drag_git_scrollbar(70, 18));
    // Re-grip the partial cell of the smooth thumb above the grid's rounded row.
    press(&mut app, b, b.pixel_thumb(18).start);
    assert!(app.drag_git_scrollbar(0, 18));
    assert_eq!(bar(&mut app).position.first, b.position.first);
    assert!(app.drag_git_scrollbar(5000, 18));
    assert_eq!(bar(&mut app).position.first, b.position.last());
    assert!(app.drag_git_scrollbar(-5000, 18));
    assert_eq!(bar(&mut app).position.first, 0);
    draw_sized(&mut app, 90, 18);
    assert!(app.drag_git_scrollbar(30, 18));
    assert!(app.scrollbar_drag.is_none());
}

#[test]
fn sponsor_tabs_use_modal_coordinates_after_resize() {
    let mut app = App::new_default();
    app.execute("help.sponsor", vec![]).unwrap();
    for (width, label) in [(140, "Alipay"), (96, "PayPal")] {
        let screen = draw_sized(&mut app, width, 36);
        let (x, y) = find_text(&screen, label).unwrap();
        click(&mut app, x, y);
        let text = screen_sized(&mut app, width, 36);
        assert!(text.contains(&format!("[ {label} ]")), "{text}");
    }
}

#[test]
fn messages_do_not_replace_editor_tabs_and_sqlite_previews_open_db() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(dir.path());
    let editor = app.focused_id();
    let before = app.ws.active_tab().layout.pane_ids();
    app.notify("notice body");
    app.execute("messages.show", vec![]).unwrap();
    assert_eq!(app.modal, Some(Launcher::Messages));
    assert!(screen(&mut app).contains("notice body"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.focused_id(), editor);
    assert_eq!(app.ws.active_tab().layout.pane_ids(), before);
    let path = dir.path().join("example.sqlite3");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE t(x)")
        .unwrap();
    for cmd in [
        "file.preview",
        "file.preview_web",
        "file.preview_window",
        "file.preview_rich",
    ] {
        app.execute(cmd, vec![path.to_string_lossy().into_owned()])
            .unwrap();
        assert_eq!(app.modal, Some(Launcher::Db), "{cmd}");
        app.close_modal();
    }
}

#[test]
fn only_database_content_auto_opens_db() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(dir.path());
    let editor = app.focused_id();
    for (name, body) in [
        ("query.sql", "SELECT 1;"),
        ("empty.sqlite", ""),
        ("not.db", "ordinary document"),
        ("fake.db3", "SQLite format 3\0"),
    ] {
        let file = dir.path().join(name);
        std::fs::write(&file, body).unwrap();
        assert!(!crate::app::is_sqlite(&file));
        app.open_file(file);
        assert_eq!(app.modal, None);
        assert_eq!(app.focused_id(), editor);
    }
    let db = dir.path().join("database.data");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE t(x)")
        .unwrap();
    app.open_file(db);
    assert_eq!(app.modal, Some(Launcher::Db));
}

#[test]
fn preview_and_source_share_one_editor_tab_and_preserve_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("doc.md");
    std::fs::write(&file, "# Hello").unwrap();
    let mut app = App::new_with_root(dir.path());
    let arg = vec![file.to_string_lossy().into_owned()];
    app.execute("file.edit_source", arg.clone()).unwrap();
    let editor = app.focused_id();
    type_text(&mut app, "foo");
    let draft = app.panes[&editor].open_file_text(&file).unwrap();
    assert!(draft.contains("foo"));
    for _ in 0..2 {
        app.execute("file.preview", arg.clone()).unwrap();
        assert_eq!(app.focused_id(), editor);
        assert_eq!(app.panes[&editor].sub_tab_count(), 1);
        assert_eq!(app.panes[&editor].preview_selection(), Some(file.clone()));
        type_text(&mut app, "x");
        app.execute("file.edit_source", arg.clone()).unwrap();
        assert!(app.panes[&editor].preview_selection().is_none());
        assert_eq!(
            app.panes[&editor].open_file_text(&file),
            Some(draft.clone())
        );
    }
}

#[test]
fn editor_toolbar_splits_both_ways_and_keeps_the_original_draft() {
    for (index, dir) in [robotou_core::SplitDir::Right, robotou_core::SplitDir::Down]
        .into_iter()
        .enumerate()
    {
        let mut app = App::new_default();
        let first = app.focused_id();
        let file = TempFile::new("before.txt", "original");
        app.open_file(file.path.clone());
        app.execute("editor.insert_text", vec!["draft before split".into()])
            .unwrap();
        draw_sized(&mut app, 140, 40);
        let tool = rect_of(&app, &Hit::Tool(first, index));
        click(&mut app, tool.x, tool.y);
        let second = app.focused_id();
        assert_ne!(first, second);
        assert_eq!(app.panes[&second].kind(), PaneKind::Editor);
        assert!(
            matches!(app.ws.active_tab().layout, robotou_core::Layout::Split {dir: actual, ..} if actual == dir)
        );
        assert_eq!(
            app.panes[&first].open_file_text(&file.path).as_deref(),
            Some("draft before splitoriginal")
        );
        app.execute("pane.close", vec![]).unwrap();
        assert_eq!(app.focused_id(), first);
    }
}

#[test]
fn terminal_toolbar_opens_both_split_directions() {
    let mut app = App::new_default();
    app.execute("term.new", vec!["first".into()]).unwrap();
    let id = app.docks.terminal;
    for command in ["pane.split_right", "pane.split_down"] {
        draw_sized(&mut app, 140, 40);
        let count = app.panes[&id].sub_tab_count();
        let index = app.panes[&id]
            .toolbar()
            .iter()
            .position(|t| t.command == command)
            .unwrap();
        let area = rect_of(&app, &Hit::Tool(id, index));
        click(&mut app, area.x, area.y);
        assert_eq!(app.panes[&id].sub_tab_count(), count + 1);
    }
}

#[test]
fn following_preview_never_releases_another_tab() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(dir.path());
    for name in ["first.html", "second.html"] {
        std::fs::write(dir.path().join(name), name).unwrap();
        app.execute(
            if name == "first.html" {
                "file.preview_window"
            } else {
                "file.preview"
            },
            vec![name.into()],
        )
        .unwrap();
    }
    let id = app.focused_id();
    app.poll_preview_window();
    assert!(app.preview_window.is_none());
    app.preview_editor_mut(id)
        .unwrap()
        .release_preview(&dir.path().join("first.html"));
    assert_eq!(
        app.panes[&id].preview_selection(),
        Some(dir.path().join("second.html"))
    );
}

#[test]
fn visible_plugin_switches_in_one_click_even_with_actions_open() {
    let mut app = App::new_default();
    for alias in ["memo", "todo"] {
        crate::addons::set_runtime_enabled(alias, true).unwrap();
    }
    let original = app.focused_id();
    let select = |app: &mut App, name: &str| {
        draw_sized(app, 136, 40);
        let r = rect_of(
            app,
            &Hit::AddonLauncher {
                addon: name.into(),
                launcher: name.into(),
            },
        );
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y));
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), r.x + 1, r.y));
    };
    select(&mut app, "memo");
    assert!(app.addon_launcher_open("memo", "memo"));
    let memo = app.focused_id();
    app.open_addon_actions((4, 4));
    assert!(matches!(app.mode, Mode::Context(_)));
    select(&mut app, "todo");
    assert!(app.addon_launcher_open("todo", "todo"));
    select(&mut app, "memo");
    assert_eq!(app.focused_id(), memo);
    select(&mut app, "memo");
    assert_eq!(app.focused_id(), original);
}

#[test]
fn unified_planner_shows_one_launcher_and_switches_in_place_both_ways() {
    let mut app = App::new_default();
    for name in ["calendar", "todo"] {
        crate::addons::set_runtime_enabled(name, true).unwrap();
    }
    let original = app.focused_id();
    let launcher = |name: &str| Hit::AddonLauncher {
        addon: name.into(),
        launcher: name.into(),
    };
    draw_sized(&mut app, 140, 38);
    assert!(!app
        .hitmap
        .entries
        .iter()
        .any(|(_, hit)| *hit == launcher("todo")));
    let button = rect_of(&app, &launcher("calendar"));
    click(&mut app, button.x + 1, button.y);
    assert!(app.addon_launcher_open("calendar", "calendar"));
    let calendar = app.focused_id();
    for (width, name, word) in [(140, "todo", "Todo"), (52, "calendar", "Calendar")] {
        let buf = draw_sized(&mut app, width, 38);
        let label = format!("│ {}", robotou_core::i18n::tr(word));
        let (x, y) = find_text(&buf, &label).expect("sibling tab");
        click(&mut app, x + 2, y);
        assert!(app.addon_launcher_open(name, name));
    }
    assert_eq!(app.focused_id(), calendar);
    app.handle_key(KeyCode::Esc.into());
    assert_eq!(app.focused_id(), original);
}

#[cfg(feature = "desktop")]
#[test]
fn narrow_plugin_toolbar_scrolls_both_directions_and_opens_menu() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = open_test_otp(dir.path().join("otp/codes.json"));
    draw_sized(&mut app, 42, 18);
    let next = rect_of(&app, &Hit::AddonScroll(true));
    click(&mut app, next.x, next.y);
    draw_sized(&mut app, 42, 18);
    assert_eq!(app.addon_offset, 1);
    let prev = rect_of(&app, &Hit::AddonScroll(false));
    click(&mut app, prev.x, prev.y);
    draw_sized(&mut app, 42, 18);
    assert_eq!(app.addon_offset, 0);
    let next = rect_of(&app, &Hit::AddonScroll(true));
    click(&mut app, next.x, next.y);
    draw_sized(&mut app, 220, 30);
    assert_eq!(app.addon_offset, 0);
    assert!(!app
        .hitmap
        .entries
        .iter()
        .any(|(_, hit)| matches!(hit, Hit::AddonScroll(_))));
    draw_sized(&mut app, 42, 18);
    let first = rect_of(&app, &Hit::AddonAction("screen.otp_clipboard".into()));
    right_click(&mut app, first.x, first.y);
    assert!(
        matches!(&app.mode,Mode::Context(menu) if menu.items.iter().any(|i|i.command.as_str()=="screen.otp_file"))
    );
}

#[test]
fn db_right_click_table_and_result_dispatch_through_the_modal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    robotou_sql::Database::create(&path).unwrap();
    let db = robotou_sql::Database::open(&path, robotou_sql::OpenMode::ReadWrite).unwrap();
    for sql in [
        "CREATE TABLE products(id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO products VALUES (1,'raspberry')",
    ] {
        db.execute(sql, Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .unwrap();
    }
    drop(db);
    let mut app = App::new_default();
    app.execute("panel.toggle_db", vec![]).unwrap();
    app.execute("sql.connect", vec![path.display().to_string()])
        .unwrap();
    wait_for(&mut app, |a| screen(a).contains("products"));
    let (x, y) = find_text(&draw(&mut app), "products").unwrap();
    right_click(&mut app, x, y);
    let Mode::Context(menu) = &app.mode else {
        panic!("missing DB menu")
    };
    let area = menu.area(app.screen);
    let (x, y) = find_text_after(&draw(&mut app), "Show table data", area.x, area.y + 1).unwrap();
    assert!(area.contains((x, y).into()));
    click(&mut app, x, y);
    assert_ne!(app.focused_id(), app.docks.db);
    wait_for(&mut app, |a| screen(a).contains("raspberry"));
    let console = app.focused_id();
    assert_eq!(app.panes[&console].title(), "store.db: products");
    let (x, y) = find_text(&draw(&mut app), "raspberry").unwrap();
    right_click(&mut app, x, y);
    assert!(
        matches!(&app.mode, Mode::Context(menu) if menu.items.iter().any(|i|i.command.as_str()=="sql.copy_cell"))
    );
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    assert!(matches!(&app.mode,Mode::Palette(line) if line.text().contains("export")));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.focused_id(), console);
    assert_eq!(app.modal, Some(Launcher::Db));
}

#[cfg(feature = "desktop")]
#[test]
#[ignore = "requires a disposable graphical clipboard under Xvfb"]
fn otp_from_isolated_image_clipboard() {
    let code =
        qrcode::QrCode::new(b"otpauth://totp/ClipboardExample?secret=JBSWY3DPEHPK3PXP").unwrap();
    let modules = code.width() + 8;
    let side = modules * 5;
    let mut image = vec![255; side * side * 4];
    for y in 20..side - 20 {
        for x in 20..side - 20 {
            if code[(x / 5 - 4, y / 5 - 4)] == qrcode::Color::Dark {
                let start = (y * side + x) * 4;
                image[start..start + 3].fill(0);
            }
        }
    }
    let (_dir, mut app, path) = app_with_synthetic_otp();
    let original = std::fs::read(&path).unwrap();
    assert!(robotou_core::clipboard::Clipboard::new().set_image(side, side, &image));
    draw(&mut app);
    let button = rect_of(&app, &Hit::AddonAction("screen.otp_clipboard".into()));
    click(&mut app, button.x, button.y);
    wait_for(&mut app, |a| screen(a).contains("ClipboardExample"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    let (vault, _) = robotou_otp::Vault::open(&path, "long passphrase").unwrap();
    assert_eq!(vault.entries.len(), 2);
    assert_eq!(vault.entries[1].label(), "ClipboardExample");
}

#[test]
fn ipynb_open_confirm_run_and_save_through_the_editor() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("demo.ipynb");
    let original = serde_json::json!({
        "metadata":{"custom":"kept"}, "nbformat":4,"nbformat_minor":5,
        "cells":[{"cell_type":"markdown","source":["# Notebook heading"],"id":"md","metadata":{}},
        {"cell_type":"code","source":["x = 6\n","x * 7"],"id":"code","metadata":{},"execution_count":null,"outputs":[]}]
    });
    std::fs::write(&path, original.to_string()).unwrap();
    let mut app = App::new_with_root(temp.path());
    app.open_file(path.clone());
    let initial = screen(&mut app);
    assert!(
        initial.contains("Notebook heading") && initial.contains("In [ ]"),
        "{initial}"
    );
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
    assert!(matches!(app.mode, Mode::Confirm(_)));
    app.answer_confirm(false);
    assert!(screen(&mut app).contains("In [ ]"));
    app.execute("notebook.all", vec![]).unwrap();
    assert!(matches!(app.mode, Mode::Confirm(_)));
    app.answer_confirm(true);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        app.tick();
        let rendered = screen(&mut app);
        if rendered.contains("Out [1]") {
            break;
        }
        assert!(Instant::now() < until, "{rendered}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original.to_string()
    );
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["metadata"], original["metadata"]);
    assert_eq!(saved["cells"][1]["outputs"][0]["data"]["text/plain"], "42");
}

#[test]
fn ipynb_kernel_keyboard_and_palette_update_metadata_only_after_selection() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("new.ipynb");
    std::fs::write(&path, "").unwrap();
    let mut app = App::new_with_root(temp.path());
    app.open_file(path.clone());
    press(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Right, KeyModifiers::NONE);
    assert!(screen(&mut app).contains("[JX]"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.unsaved_paths().is_empty());
    app.execute("notebook.jx", vec![]).unwrap();
    assert!(screen(&mut app).contains("JX"));
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["metadata"]["kernelspec"]["language"], "jx");
    app.execute("notebook.node", vec![]).unwrap();
    assert!(screen(&mut app).contains("Node.js"));
    assert!(matches!(app.mode, Mode::Normal));
}
