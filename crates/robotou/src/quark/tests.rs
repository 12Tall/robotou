use super::*;
use std::{fs, path::Path};

fn entry(name: &str, id: &str, dir: bool) -> Entry {
    Entry {
        version: String::new(),
        name: name.to_owned(),
        id: id.to_owned(),
        dir,
        size: if dir { 0 } else { 3 },
    }
}
struct Fake(Vec<Entry>);

impl Drive for Fake {
    fn browse(&self, _: &str, _: &AtomicBool, _: Instant) -> Result<Vec<Entry>> {
        Ok(self.0.clone())
    }
    fn download(&self, item: &Entry, path: &Path, _: &AtomicBool, _: Instant) -> Result<()> {
        fs::write(path.join(&item.name), b"abc").unwrap();
        fs::write(path.join("unrelated"), b"private").unwrap();
        Ok(())
    }
}

fn staged() -> Staged {
    drive::stage(
        &Fake(vec![entry("云.txt", "file", false)]),
        entry("docs", "folder", true),
        &AtomicBool::new(false),
    )
    .unwrap()
}

#[test]
fn staging_only_forwards_selected_content_and_rejects_conflicts_and_cycles() {
    let copy = staged();
    assert_eq!(fs::read(copy.source.join("云.txt")).unwrap(), b"abc");
    assert_eq!(fs::read_dir(copy.source).unwrap().count(), 1);
    for files in [
        vec![entry("cycle", "folder", true)],
        vec![entry("a", "1", false), entry("A", "2", false)],
        vec![entry("../escape", "1", false)],
        vec![Entry {
            size: 4,
            ..entry("stale", "1", false)
        }],
        vec![Entry {
            size: u64::MAX,
            ..entry("large", "1", false)
        }],
    ] {
        assert!(drive::stage(
            &Fake(files),
            entry("docs", "folder", true),
            &AtomicBool::new(false)
        )
        .is_err())
    }
}

fn supply(app: &mut App, copy: Staged, target: Target) {
    let (tx, rx) = mpsc::channel();
    assert!(tx.send(Ok(Response::Ready(copy, target))).is_ok());
    app.mode = Mode::Quark(Box::new(Picker {
        worker: Some(Worker {
            cancel: Arc::default(),
            rx,
            title: "test",
            restore_count: 0,
        }),
        ..Picker::default()
    }));
    assert!(app.poll_quark());
}

#[test]
fn staged_tree_copies_to_workspace_and_a_late_result_is_discarded() {
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let target = Target::current(&app).unwrap();
    app.workspace_generation += 1;
    supply(&mut app, staged(), target);
    assert!(!app.transfer_running());
    assert!(!project.path().join("docs").exists());
    let mut app = App::new_with_root(project.path());
    let target = Target::current(&app).unwrap();
    let copy = staged();
    let temp = copy.temp.path().to_owned();
    supply(&mut app, copy, target);
    let until = Instant::now() + Duration::from_secs(5);
    while app.transfer_running() {
        app.tick();
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        fs::read(project.path().join("docs/云.txt")).unwrap(),
        b"abc"
    );
    assert!(!temp.exists());
}

#[test]
fn picker_filters_and_confirms_without_starting_a_transfer_on_first_enter() {
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let mut picker = Picker {
        entries: vec![entry("one.txt", "1", false), entry("two.txt", "2", false)],
        ..Picker::default()
    };
    picker.paste("TWO");
    assert_eq!(picker.rows().len(), 1);
    assert!(picker.rows()[0].contains("two.txt"));
    app.mode = Mode::Quark(Box::new(picker));
    app.handle_quark_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let Mode::Quark(p) = &app.mode else { panic!() };
    assert!(p.confirm.is_some() && p.worker.is_none());
    for _ in 0..3 {
        app.handle_quark_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    }
    assert!(matches!(app.mode, Mode::Normal));
    assert!(!app.transfer_running());
    assert!(app.execute("drive.quark", vec!["delete".into()]).is_err());
}

#[test]
fn cancelling_a_collision_keeps_the_original_and_cleans_up_staging() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("keep.txt");
    fs::write(&file, "original").unwrap();
    let mut app = App::new_with_root(project.path());
    let target = Target::current(&app).unwrap();
    let copy = drive::stage(
        &Fake(vec![]),
        entry("keep.txt", "file", false),
        &AtomicBool::new(false),
    )
    .unwrap();
    let temp = copy.temp.path().to_owned();
    supply(&mut app, copy, target);
    let until = Instant::now() + Duration::from_secs(5);
    while !matches!(app.mode, Mode::TransferConfirm(_)) {
        app.tick();
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(temp.exists());
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    while app.transfer_running() {
        app.tick();
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(fs::read(file).unwrap(), b"original");
    assert!(!temp.exists());
}

#[test]
fn unconfirmed_destination_or_replaced_connection_drops_a_pending_copy() {
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let mut target = Target::current(&app).unwrap();
    target.link_generation = Some(10);
    let copy = staged();
    let cache = copy.temp.path().to_owned();
    supply(&mut app, copy, target);
    assert!(!app.transfer_running());
    assert!(!cache.exists());
    assert!(!project.path().join("docs").exists());
}

#[cfg(unix)]
#[test]
fn a_symlink_cannot_be_imported_as_a_file() {
    struct Link;
    impl Drive for Link {
        fn browse(&self, _: &str, _: &AtomicBool, _: Instant) -> Result<Vec<Entry>> {
            unreachable!()
        }
        fn download(&self, item: &Entry, path: &Path, _: &AtomicBool, _: Instant) -> Result<()> {
            fs::write(path.join("other"), "abc").unwrap();
            std::os::unix::fs::symlink("other", path.join(&item.name)).unwrap();
            Ok(())
        }
    }
    assert!(matches!(
        drive::stage(&Link, entry("test", "file", false), &AtomicBool::new(false)),
        Err(Error::Changed)
    ));
}

#[test]
fn mount_confirms_a_folder_and_rechecks_the_workspace_before_starting() {
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let mut picker = Picker {
        entries: vec![entry("shared", "1", true)],
        ..Picker::default()
    };
    picker.filter();
    app.mode = Mode::Quark(Box::new(picker));
    app.handle_quark_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE));
    let Mode::Quark(p) = &app.mode else { panic!() };
    assert_eq!(p.cursor(), 0);
    assert!(p.rows()[0].contains("~/Robotou-Quark"));
    assert!(p.rows()[1].contains("~/Robotou-Quark"));
    assert!(p.rows()[3].contains("Robotou-Recovery"));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let Mode::Quark(p) = &app.mode else { panic!() };
    assert_eq!(p.cursor(), 1);
    assert!(app.quark_mount.is_none());
    app.workspace_generation += 1;
    app.handle_quark_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.quark_mount.is_none());
    let Mode::Quark(p) = &app.mode else { panic!() };
    assert_eq!(p.error, Some(Error::Destination));
}

#[test]
fn quark_addon_respects_the_profile_switch_and_legacy_command() {
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    assert!(crate::addons::default_enabled("quark"));
    let (owner, command) = crate::addons::command("drive.quark").unwrap();
    assert_eq!(owner.as_str(), "quark");
    assert_eq!(command.slash, Some("quark"));
    app.execute(
        "addons.configure",
        vec!["[addons.quark]\nenabled=false".into()],
    )
    .unwrap();
    assert!(!crate::addons::is_enabled("quark"));
    assert!(!app
        .palette_items("quark")
        .iter()
        .any(|s| s.id.as_str() == "drive.quark"));
    assert!(app.execute("drive.quark", vec![]).is_err());
    assert!(!matches!(app.mode, Mode::Quark(_)));
    app.execute(
        "addons.configure",
        vec!["[addons.quark]\nenabled=true".into()],
    )
    .unwrap();
    assert!(crate::addons::is_enabled("quark"));
    assert!(app
        .palette_items("quark")
        .iter()
        .any(|s| s.id.as_str() == "drive.quark"));
}

#[test]
fn quark_delete_defaults_to_cancel_and_rejects_repeat_in_a_narrow_picker() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, Terminal};
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let mut picker = Picker {
        entries: vec![entry("one", "a", false), entry("two", "b", true)],
        ..Picker::default()
    };
    picker.filter();
    picker.choose(1);
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    picker.key(press(KeyCode::Delete), &mut app);
    assert_eq!(picker.cursor(), 0);
    assert_eq!(picker.header(), "two");
    picker.key(press(KeyCode::Enter), &mut app);
    assert!(picker.worker.is_none() && picker.deleting.is_none());
    assert_eq!(picker.cursor(), 1);
    app.mode = Mode::Quark(Box::new(picker));
    let mut term = Terminal::new(TestBackend::new(34, 10)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    app.handle_mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: 4,
            row: 3,
            modifiers: KeyModifiers::NONE,
        },
        Instant::now(),
    );
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.header(), "two");
    assert!(state.confirming_delete());
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(term.backend().to_string().contains("删除文件夹及全部内容"));
    });
    app.handle_quark_key(press(KeyCode::Down));
    app.handle_quark_key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert!(state.confirming_delete() && state.worker.is_none());
    app.handle_quark_key(press(KeyCode::Esc));
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.cursor(), 1);
    assert!(!state.confirming_delete() && state.worker.is_none());
}

#[test]
fn opening_drive_only_requests_browser_for_missing_authorization() {
    struct Offline(Error);
    impl Drive for Offline {
        fn browse(&self, parent: &str, _: &AtomicBool, _: Instant) -> Result<Vec<Entry>> {
            assert_eq!(parent, "0");
            Err(self.0)
        }
        fn download(&self, _: &Entry, _: &Path, _: &AtomicBool, _: Instant) -> Result<()> {
            unreachable!()
        }
    }
    let stop = AtomicBool::new(false);
    assert!(matches!(
        open_drive(&Offline(Error::SignIn), &stop),
        Ok(Response::NeedsLogin)
    ));
    assert!(matches!(
        open_drive(&Offline(Error::Command), &stop),
        Err(Error::Command)
    ));
    assert!(matches!(
        open_drive(&Fake(Vec::new()), &stop),
        Ok(Response::Listed(_, _))
    ));
    stop.store(true, Ordering::Release);
    assert!(open_drive(&Offline(Error::SignIn), &stop).is_err());
}

#[test]
fn setup_validates_masks_and_discards_input_without_saving() {
    let mut picker = Picker {
        setup: Some(setup::Setup::default()),
        ..Default::default()
    };
    let mut app = App::new_default();
    let save = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    picker.paste("fixture-id");
    assert!(!picker.key(save, &mut app));
    assert_eq!(picker.cursor(), 1);
    picker.paste("fixture-signing");
    picker.key(KeyCode::Tab.into(), &mut app);
    picker.paste("fixture-secret");
    let display = format!("{picker:?} {} {:?}", picker.header(), picker.rows());
    assert!(display.contains("fixture-id"));
    assert!(!display.contains("fixture-signing") && !display.contains("fixture-secret"));
    let mut repeated = save;
    repeated.kind = KeyEventKind::Repeat;
    picker.key(repeated, &mut app);
    assert!(picker.worker.is_none());
    picker.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), &mut app);
    assert_eq!(picker.cursor(), 1);
    assert!(picker.key(KeyCode::Esc.into(), &mut app));
}
