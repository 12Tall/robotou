use super::*;
use robotou_core::{Layout, SplitDir};
use robotou_editor::EditorPane;

fn device(name: &str, project: &std::path::Path, link: Arc<robotou_remote::HostLink>) -> App {
    // Real workspaces get an established connection from the SSH handshake.
    // The mock connection takes ownership on the first tick and cannot reconnect.
    link.client().unwrap();
    let (_, mut app) = test_workspace(name);
    let cache = app.files_root();
    let ws = app.remote.workspace.as_mut().unwrap();
    ws.root = project.to_str().unwrap().into();
    ws.file_ops = crate::remote_file_ops::RemoteFileOps::new(
        Arc::new(robotou_remote::ServerFiles::on(link, &ws.root)),
        cache,
    );
    app
}

fn server_link(server: &InProcessServer) -> Arc<robotou_remote::HostLink> {
    let place = server.place.clone();
    Arc::new(robotou_remote::HostLink::new(move || {
        robotou_server::Client::connect(&place).map(robotou_remote::server_files::Link::client)
    }))
}

fn finish(app: &mut App) {
    wait_until(app, "layout did not finish", |app| {
        app.remote.workspace.as_ref().unwrap().layout_job.is_none()
    });
}

fn restore(app: &mut App) {
    app.execute("remote.layout_restore", vec![]).unwrap();
    assert!(app.execute("remote.layout_restore", vec![]).is_err());
    finish(app);
}

fn round_trip(project: &std::path::Path, connect: impl Fn() -> Arc<robotou_remote::HostLink>) {
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("其他.txt"), "你好\n").unwrap();
    std::fs::write(project.join("more.txt"), "first\nsecond\n").unwrap();
    let mut first = device("layout-first", project, connect());
    let cache = first.files_root();
    open_main(&mut first);
    open_copy(&mut first, &cache.join("其他.txt"));
    press(&mut first, KeyCode::Right);
    first.split_focused(SplitDir::Down).unwrap();
    open_copy(&mut first, &cache.join("more.txt"));
    press(&mut first, KeyCode::Down);
    press(&mut first, KeyCode::Right);
    if let Layout::Split { ratio, .. } = &mut first.ws.active_tab_mut().layout {
        *ratio = 0.65;
    }
    first.execute("remote.layout_save", vec![]).unwrap();
    assert!(matches!(first.mode, Mode::Confirm(_)));
    let _ = screen_text_sized(&mut first, 42, 12);
    assert!(screen_text_sized(&mut first, 110, 28).contains("src/main.rs"));
    press(&mut first, KeyCode::Esc);
    assert!(connect()
        .with_once(|c| c.workspace_layout(project.to_str().unwrap(), None))
        .unwrap()
        .is_none());
    first.execute("remote.layout_save", vec![]).unwrap();
    first.answer_confirm(true);
    finish(&mut first);
    let state = connect()
        .with_once(|c| c.workspace_layout(project.to_str().unwrap(), None))
        .unwrap()
        .expect("saved layout");
    let history = connect()
        .with_once(|c| c.workspace_layout_history(project.to_str().unwrap()))
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].snapshot, state);
    let json = serde_json::to_string(&state).unwrap();
    assert!(
        !json.contains("fn main")
            && !json.contains("second")
            && !json.contains(cache.to_str().unwrap())
    );
    assert_eq!(
        state.paths().unwrap(),
        ["src/main.rs", "其他.txt", "more.txt"]
    );
    drop(first);
    let mut other = device("layout-next", project, connect());
    assert_ne!(cache, other.files_root());
    other.focus_pane(other.ws.active_tab().focus);
    other.split_focused(SplitDir::Right).unwrap();
    restore(&mut other);
    let tab = other.ws.active_tab();
    let Layout::Split { dir, ratio, a, b } = &tab.layout else {
        panic!("layout missing: {}", message(&other))
    };
    assert_eq!((*dir, *ratio), (SplitDir::Down, 0.65));
    let editor = |id| {
        (other.panes[&id].as_ref() as &dyn std::any::Any)
            .downcast_ref::<EditorPane>()
            .unwrap()
    };
    let top = editor(a.pane_ids()[0]);
    assert_eq!(top.buffers().len(), 2);
    let current = top.active_buffer().unwrap();
    assert_eq!(
        current.path.as_ref().unwrap(),
        &other.files_root().join("其他.txt")
    );
    assert_eq!(current.cursor, (0, 1));
    assert_eq!(other.focused_id(), b.pane_ids()[0]);
    let bottom = editor(other.focused_id()).active_buffer().unwrap();
    assert_eq!(bottom.cursor, (1, 1));
    assert!(bottom.remote_copy);
    let _ = screen_text_sized(&mut other, 40, 12);
    let before = other.ws.active_tab().layout.clone();
    press(&mut other, KeyCode::Char('x'));
    assert!(!other.unsaved_files().is_empty());
    restore(&mut other);
    assert_eq!(other.ws.active_tab().layout, before);
    assert!(other
        .current_text(&other.files_root().join("more.txt"))
        .unwrap()
        .contains("sxecond"));
}

#[test]
fn two_clients_restore_tabs_splits_focus_and_unicode_cursor_without_replacing_edits() {
    let server = InProcessServer::start("layout");
    let project = tempfile::tempdir().unwrap();
    round_trip(project.path(), || server_link(&server));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires isolated loopback sshd and a built robotou"]
fn remote_layout_over_two_independent_ssh_links() {
    let fixture = OutageSshd::start();
    round_trip(&fixture.project, || {
        robotou_remote::connection::link_once(&fixture.ssh(), "outage-host")
            .unwrap()
            .0
    });
}

#[test]
fn missing_files_collapse_splits_and_a_changed_workspace_cancels_publication() {
    let server = InProcessServer::start("layout-skip");
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.path().join("gone.txt"), "x").unwrap();
    let mut first = device("layout-save", project.path(), server_link(&server));
    open_main(&mut first);
    first.split_focused(SplitDir::Right).unwrap();
    let gone = first.files_root().join("gone.txt");
    open_copy(&mut first, &gone);
    first.execute("remote.layout_save", vec![]).unwrap();
    first.workspace_generation += 1;
    first.answer_confirm(true);
    assert!(first
        .remote
        .workspace
        .as_ref()
        .unwrap()
        .layout_job
        .is_none());
    first.execute("remote.layout_save", vec![]).unwrap();
    first.answer_confirm(true);
    finish(&mut first);
    std::fs::remove_file(project.path().join("gone.txt")).unwrap();
    let mut other = device("layout-load", project.path(), server_link(&server));
    restore(&mut other);
    assert!(matches!(other.ws.active_tab().layout, Layout::Leaf { .. }));
    assert_eq!(
        other
            .current_text(&other.files_root().join("src/main.rs"))
            .unwrap(),
        "fn main() {}\n"
    );
    assert!(!other.files_root().join("gone.txt").exists());
}

#[test]
fn restore_keeps_unsent_files_and_focus_and_clamps_a_shorter_file() {
    let server = InProcessServer::start("layout-kept");
    let project = tempfile::tempdir().unwrap();
    for name in ["pending.txt", "changed.txt", "editing.txt"] {
        std::fs::write(project.path().join(name), "first\nsecond\n").unwrap();
    }
    let mut first = device("layout-sender", project.path(), server_link(&server));
    for name in ["pending.txt", "changed.txt"] {
        let path = first.files_root().join(name);
        open_copy(&mut first, &path);
    }
    press(&mut first, KeyCode::Down);
    press(&mut first, KeyCode::End);
    first.execute("remote.layout_save", vec![]).unwrap();
    first.answer_confirm(true);
    finish(&mut first);
    std::fs::write(project.path().join("changed.txt"), "a").unwrap();

    let mut other = device("layout-receiver", project.path(), server_link(&server));
    let pending = other.files_root().join("pending.txt");
    std::fs::write(&pending, "local changes").unwrap();
    other.record_new_copy(&pending);
    let editing = other.files_root().join("editing.txt");
    open_copy(&mut other, &editing);
    press(&mut other, KeyCode::Char('x'));
    let original = other.focused_id();
    restore(&mut other);
    assert_eq!(other.focused_id(), original);
    assert_eq!(std::fs::read_to_string(&pending).unwrap(), "local changes");
    assert_eq!(
        std::fs::read_to_string(project.path().join("pending.txt")).unwrap(),
        "first\nsecond\n"
    );
    assert!(other.current_text(&editing).unwrap().starts_with('x'));
    let ids = other.ws.active_tab().layout.pane_ids();
    assert_eq!(ids.len(), 2);
    let fresh = ids.into_iter().find(|id| *id != original).unwrap();
    let editor = (other.panes[&fresh].as_ref() as &dyn std::any::Any)
        .downcast_ref::<EditorPane>()
        .unwrap();
    assert_eq!(editor.buffers().len(), 1);
    assert_eq!(editor.active_buffer().unwrap().cursor, (0, 1));
}

#[test]
fn restore_does_not_follow_a_host_link_outside_the_project() {
    let server = InProcessServer::start("layout-link");
    let project = tempfile::tempdir().unwrap();
    let external = tempfile::NamedTempFile::new().unwrap();
    let path = project.path().join("note.txt");
    std::fs::write(&path, "old").unwrap();
    let mut first = device("layout-path", project.path(), server_link(&server));
    let file = first.files_root().join("note.txt");
    open_copy(&mut first, &file);
    first.execute("remote.layout_save", vec![]).unwrap();
    first.answer_confirm(true);
    finish(&mut first);
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(external.path(), &path).unwrap();
    let mut other = device("layout-link", project.path(), server_link(&server));
    restore(&mut other);
    assert!(!other.files_root().join("note.txt").exists());
}

#[test]
fn automatic_handoff_prompts_without_stealing_focus_and_pauses_on_a_newer_revision() {
    fn status(app: &mut App) -> (bool, bool, bool) {
        app.remote
            .workspace
            .as_mut()
            .unwrap()
            .auto_layout
            .as_mut()
            .unwrap()
            .inspect()
    }
    let server = InProcessServer::start("res");
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src/main.rs"), "abc\n").unwrap();
    let link = server_link(&server);
    let read = || {
        link.with_once(|c| c.workspace_layout(project.path().to_str().unwrap(), None))
            .unwrap()
    };
    assert!(read().is_none());
    let mut first = device("auto-one", project.path(), link.clone());
    open_main(&mut first);
    wait_until(&mut first, "initial layout read", |app| status(app).1);
    wait_until(&mut first, "automatic save", |app| {
        status(app);
        read().is_some()
    });
    let original = read().unwrap();
    let mut other = device("auto-two", project.path(), server_link(&server));
    let focus = other.focused_id();
    wait_until(&mut other, "layout notice", |app| status(app).0);
    assert_eq!(other.focused_id(), focus);
    assert!(matches!(other.mode, Mode::Normal));
    restore(&mut other);
    assert_eq!(status(&mut other), (false, true, false));
    press(&mut other, KeyCode::Right);
    wait_until(&mut other, "auto update", |app| {
        status(app);
        read().unwrap() != original
    });
    let newer = read().unwrap();
    press(&mut first, KeyCode::Right);
    press(&mut first, KeyCode::Right);
    wait_until(&mut first, "pause stale device", |app| status(app).0);
    assert_eq!(read().unwrap(), newer);
}

#[test]
fn layout_history_preserves_the_host_and_dirty_buffers_and_accepts_keyboard_and_mouse() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    fn history(app: &mut App) {
        app.execute("remote.layout_history", vec![]).unwrap();
        assert!(app.execute("remote.layout_history", vec![]).is_err());
        finish(app);
        assert!(matches!(app.mode, Mode::Context(_)), "{}", message(app));
    }
    fn cursor(app: &App) -> usize {
        (app.panes[&app.focused_id()].as_ref() as &dyn std::any::Any)
            .downcast_ref::<EditorPane>()
            .unwrap()
            .active_buffer()
            .unwrap()
            .cursor
            .1
    }
    let server = InProcessServer::start("history");
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src/main.rs"), "abcdef\n").unwrap();
    let link = server_link(&server);
    let mut first = device("history-origin", project.path(), link.clone());
    open_main(&mut first);
    for _ in 0..2 {
        press(&mut first, KeyCode::Right);
        first.execute("remote.layout_save", vec![]).unwrap();
        first.answer_confirm(true);
        finish(&mut first);
    }
    let read = || {
        link.with_once(|c| c.workspace_layout_history(project.path().to_str().unwrap()))
            .unwrap()
    };
    let before = read();
    assert_eq!(before.len(), 2);
    let mut other = device("history-view", project.path(), server_link(&server));
    history(&mut other);
    assert!(screen_text_sized(&mut other, 44, 10).contains("main.rs"));
    press(&mut other, KeyCode::Esc);
    assert!(matches!(other.mode, Mode::Normal));
    history(&mut other);
    press(&mut other, KeyCode::Enter);
    assert!(
        other
            .remote
            .workspace
            .as_mut()
            .unwrap()
            .auto_layout
            .as_mut()
            .unwrap()
            .inspect()
            .0
    );
    history(&mut other);
    press(&mut other, KeyCode::Down);
    press(&mut other, KeyCode::Down);
    press(&mut other, KeyCode::Enter);
    finish(&mut other);
    assert_eq!(cursor(&other), 1);
    history(&mut other);
    let _ = screen_text_sized(&mut other, 62, 12);
    let Mode::Context(menu) = &other.mode else {
        unreachable!()
    };
    let area = menu.area(other.screen);
    other.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: area.x + 2,
        row: area.y + 2,
        modifiers: KeyModifiers::NONE,
    });
    finish(&mut other);
    assert_eq!(cursor(&other), 2);
    press(&mut other, KeyCode::Char('x'));
    history(&mut other);
    press(&mut other, KeyCode::Down);
    press(&mut other, KeyCode::Down);
    press(&mut other, KeyCode::Enter);
    finish(&mut other);
    assert_eq!(cursor(&other), 3);
    assert!(!other.unsaved_files().is_empty());
    assert_eq!(read(), before);
}

#[test]
fn picking_an_old_split_regroups_existing_tabs_without_fetching_or_replacing_text() {
    let server = InProcessServer::start("groups");
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src/main.rs"), "main\n").unwrap();
    std::fs::write(project.path().join("two.txt"), "second\n").unwrap();
    for split in [true, false] {
        let mut writer = device(
            if split { "groups-split" } else { "groups-flat" },
            project.path(),
            server_link(&server),
        );
        open_main(&mut writer);
        if split {
            writer.split_focused(SplitDir::Right).unwrap();
        }
        let other = writer.files_root().join("two.txt");
        open_copy(&mut writer, &other);
        writer.execute("remote.layout_save", vec![]).unwrap();
        writer.answer_confirm(true);
        finish(&mut writer);
    }
    let mut app = device("groups-read", project.path(), server_link(&server));
    restore(&mut app);
    assert!(matches!(app.ws.active_tab().layout, Layout::Leaf { .. }));
    std::fs::write(project.path().join("two.txt"), "later").unwrap();
    app.execute("remote.layout_history", vec![]).unwrap();
    finish(&mut app);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    finish(&mut app);
    assert!(matches!(
        app.ws.active_tab().layout,
        Layout::Split {
            dir: SplitDir::Right,
            ..
        }
    ));
    assert_eq!(
        app.current_text(&app.files_root().join("two.txt")).unwrap(),
        "second\n"
    );
}
