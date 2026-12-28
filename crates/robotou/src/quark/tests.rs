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
    assert!(!crate::addons::default_enabled("quark"));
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
fn quark_welcome_never_opens_or_copies_the_public_website() {
    use setup::Action;
    let mut page = setup::Welcome::default();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(page.key(enter), Some(Action::Advanced)));
    page.choose(1);
    assert!(matches!(page.key(enter), Some(Action::RegisterQr)));
    page.choose(2);
    assert!(matches!(page.key(enter), Some(Action::Login)));
    let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    assert!(matches!(page.key(ctrl('l')), Some(Action::Login)));
    assert!(page.key(ctrl('c')).is_none());
    assert!(!page.rows().join(" ").contains("https://"));
    for key in [enter, ctrl('l'), ctrl('c')] {
        let mut repeated = key;
        repeated.kind = KeyEventKind::Repeat;
        assert!(page.key(repeated).is_none());
    }
}

#[test]
fn quark_welcome_hides_fields_and_returns_from_advanced_setup() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, Terminal};
    let mut app = App::new_default();
    let (tx, rx) = mpsc::channel();
    tx.send(Ok(Response::Setup(Error::Missing))).unwrap();
    app.mode = Mode::Quark(Box::new(Picker {
        worker: Some(Worker {
            cancel: Arc::default(),
            rx,
            title: "test",
            restore_count: 0,
        }),
        ..Default::default()
    }));
    assert!(app.poll_quark());
    let Mode::Quark(state) = &mut app.mode else {
        panic!()
    };
    assert!(state.welcome.is_some() && state.setup.is_none());
    state.paste("ignored-paste");
    assert!(state.query.is_empty() && !state.can_delete(0));
    assert_eq!(state.setup_click(2, 2), Some(false));
    assert_eq!(state.setup_click(4, 1), Some(false));
    assert_eq!(state.cursor(), 0);
    let mut term = Terminal::new(TestBackend::new(34, 11)).unwrap();
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let screen = term.backend().to_string();
        assert!(screen.contains("配置浏览器授权"));
        assert!(screen.contains("扫码应用设置"));
        assert!(!screen.contains("https://pan.quark.cn/"));
        assert!(screen.contains("官网登录无法连接"));
        assert!(!screen.contains("签名密钥"));
    });
    app.handle_mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 2,
            modifiers: KeyModifiers::NONE,
        },
        Instant::now(),
    );
    let Mode::Quark(state) = &mut app.mode else {
        panic!()
    };
    let form = state
        .setup
        .as_mut()
        .expect("single click opens advanced setup");
    form.choose(1);
    state.paste("fixture-signing");
    app.handle_quark_key(KeyCode::Esc.into());
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert!(state.setup.is_none() && state.worker.is_none());
    assert_eq!(state.cursor(), 0);
    app.handle_quark_key(KeyCode::Enter.into());
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert!(state.setup.as_ref().unwrap().signing.is_empty());
    app.handle_quark_key(KeyCode::Esc.into());
    app.handle_quark_key(KeyCode::Esc.into());
    assert!(matches!(app.mode, Mode::Normal));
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

#[test]
fn quark_backend_selection_fails_closed() {
    assert_eq!(backend(""), Ok(Backend::Native));
    assert_eq!(
        backend("[addons.quark]\nbackend='native'"),
        Ok(Backend::Native)
    );
    assert_eq!(
        backend("[addons.quark]\nbackend='sandbox'"),
        Ok(Backend::Sandbox)
    );
    let mut app = App::new_default();
    for config in [
        "[addons.quark]\nbackend='unknown'",
        "[addons.quark]\nbackend=false",
        "[addons]\nquark='sandbox'",
        "[malformed",
    ] {
        let mut picker = Picker::configured(config);
        assert_eq!(picker.error, Some(Error::Backend));
        assert!(!picker.key(KeyCode::F(5).into(), &mut app));
        assert!(!picker.key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &mut app
        ));
        assert!(picker.worker.is_none());
        assert!(picker.key(KeyCode::Esc.into(), &mut app));
    }
    let picker = Picker::configured("[addons.quark]\nbackend='sandbox'");
    assert!(picker.worker.is_none());
    #[cfg(not(feature = "quark-sandbox"))]
    assert_eq!(picker.error, Some(Error::Backend));
    #[cfg(feature = "quark-sandbox")]
    assert!(picker.demo.is_some());
}

#[cfg(feature = "quark-sandbox")]
#[test]
fn quark_sandbox_never_routes_to_native_and_clears_cached_listing_on_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new_default();
    let mut picker = Picker {
        demo: Some(Box::new(sandbox::Screen::new(dir.path().to_owned()))),
        ..Default::default()
    };
    picker.paste("ignored");
    assert!(picker.query.is_empty());
    assert_eq!(picker.setup_click(2, 1), Some(false));
    assert_eq!(picker.setup_click(1, 2), Some(false));
    assert!(!picker.key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        &mut app
    ));
    assert!(!picker.key(KeyCode::F(5).into(), &mut app));
    assert!(picker.worker.is_none());
    app.mode = Mode::Quark(Box::new(picker));
    let mut select = |row| {
        let Mode::Quark(state) = &mut app.mode else {
            panic!()
        };
        assert_eq!(state.setup_click(row, 1), Some(true));
        app.handle_quark_key(KeyCode::Enter.into());
        let limit = Instant::now() + Duration::from_secs(5);
        while !app.poll_quark() {
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(5));
        }
        let Mode::Quark(state) = &app.mode else {
            panic!()
        };
        assert!(state.worker.is_none() && !state.can_delete(0));
        state.rows().join("\n")
    };
    assert!(select(0).contains("welcome.txt"));
    assert!(select(0).contains(tr("Verified welcome.txt and removed the temporary copy")));
    assert!(select(2).contains(&format!("{} 1", tr("Unconfirmed"))));
    assert!(select(3).contains(&format!("{} 0", tr("Unconfirmed"))));
    assert!(select(4).contains("welcome.txt"));
    assert!(select(0).contains(&format!("{} 1", tr("Queued uploads"))));
    assert!(!select(2).contains("welcome.txt"));
    assert!(select(0).contains(tr("Simulated access revoked")));
    app.handle_quark_key(KeyCode::Esc.into());
    assert!(!matches!(app.mode, Mode::Quark(_)));
}

#[test]
fn quark_authorization_link_only_lives_while_the_login_worker_waits() {
    let mut app = App::new_default();
    let url = "https://pan.quark.cn/open/v1/oauth/authorize?client_id=example&state=sample";
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    app.mode = Mode::Quark(Box::new(Picker {
        worker: Some(Worker {
            cancel: cancel.clone(),
            rx,
            title: "login",
            restore_count: 0,
        }),
        ..Default::default()
    }));
    let send_link = || {
        tx.send(Ok(Response::LoginLink(Some(setup::LoginLink::new(
            url, false,
        )))))
        .unwrap()
    };
    send_link();
    assert!(app.poll_quark());
    let Mode::Quark(picker) = &mut app.mode else {
        panic!()
    };
    assert!(picker.worker.is_some());
    assert!(picker.keys().contains(&("Ctrl+C", "copy URL")));
    assert!(!picker.rows().join("").contains("sample"));
    let mut clipboard = robotou_core::clipboard::Clipboard::internal_only();
    picker.link.as_mut().unwrap().copy(&mut clipboard);
    assert_eq!(clipboard.get().as_deref(), Some(url));
    tx.send(Ok(Response::LoginLink(None))).unwrap();
    assert!(app.poll_quark());
    let Mode::Quark(picker) = &app.mode else {
        panic!()
    };
    assert!(picker.link.is_none() && picker.worker.is_some());
    send_link();
    assert!(app.poll_quark());
    app.handle_quark_key(KeyCode::Esc.into());
    assert!(cancel.load(Ordering::Acquire));
    assert!(!matches!(app.mode, Mode::Quark(_)));
}

#[test]
fn quark_terminal_qr_encodes_the_live_link_and_cancels_on_escape() {
    use ratatui::{
        backend::TestBackend,
        style::{Color, Style},
        widgets::Block,
        Terminal,
    };
    for (width, height, background, url) in [
        (
            80,
            35,
            Color::Black,
            "https://pan.quark.cn/approve?ticket=first",
        ),
        (
            110,
            48,
            Color::White,
            "https://pan.quark.cn/approve?ticket=second",
        ),
    ] {
        let mut app = App::new_default();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        app.mode = Mode::Quark(Box::new(Picker {
            qr: Some(web_qr::Login {
                app: None,
                page: None,
                error: None,
            }),
            worker: Some(Worker {
                cancel: cancel.clone(),
                rx,
                title: "qr",
                restore_count: 0,
            }),
            ..Default::default()
        }));
        tx.send(Ok(Response::QrPage(web_qr::Page::new(
            url,
            Instant::now() + Duration::from_secs(60),
        ))))
        .unwrap();
        assert!(app.poll_quark());
        let Mode::Quark(state) = &mut app.mode else {
            panic!()
        };
        let page = state.qr.as_mut().unwrap().page.as_mut().unwrap();
        let mut clipboard = robotou_core::clipboard::Clipboard::internal_only();
        page.copy(&mut clipboard);
        assert_eq!(clipboard.get().as_deref(), Some(url));
        let qr = page
            .area(ratatui::layout::Rect::new(0, 0, width, height))
            .unwrap();
        assert!(page
            .area(ratatui::layout::Rect::new(0, 0, 20, 10))
            .is_none());
        assert!(!state.rows().join("").contains("ticket"));
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|frame| {
            frame.render_widget(
                Block::default().style(Style::default().bg(background)),
                frame.area(),
            );
            crate::ui::render(frame, &mut app);
        })
        .unwrap();
        let cells = term.backend().buffer();
        let scale = 6;
        let mut image = rqrr::PreparedImage::prepare_from_greyscale(
            usize::from(qr.width - 2) * scale,
            usize::from(qr.height - 3) * 2 * scale,
            |x, y| {
                let cell = &cells[(
                    qr.x + 1 + (x / scale) as u16,
                    qr.y + 1 + (y / scale / 2) as u16,
                )];
                assert_eq!(cell.bg, Color::Rgb(255, 255, 255));
                assert_eq!(cell.fg, Color::Rgb(0, 0, 0));
                let dark = match cell.symbol() {
                    " " => false,
                    "█" => true,
                    "▀" => y / scale % 2 == 0,
                    "▄" => y / scale % 2 == 1,
                    _ => panic!("unexpected QR glyph"),
                };
                if dark {
                    0
                } else {
                    255
                }
            },
        );
        let grids = image.detect_grids();
        assert_eq!(grids.len(), 1);
        assert_eq!(grids[0].decode().unwrap().1, url);

        app.handle_quark_key(KeyCode::Esc.into());
        assert!(cancel.load(Ordering::Acquire));
        assert!(tx
            .send(Ok(Response::QrApproved(mpsc::channel().0)))
            .is_err());
        let Mode::Quark(state) = &app.mode else {
            panic!()
        };
        assert!(state.welcome.is_some() && !state.qr_active());
    }
}

#[test]
fn quark_qr_refresh_retires_the_old_worker_and_expired_code() {
    let mut app = App::new_default();
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let page = web_qr::Page::new(
        "https://pan.quark.cn/approve?ticket=expired",
        Instant::now(),
    );
    app.mode = Mode::Quark(Box::new(Picker {
        qr: Some(web_qr::Login {
            app: None,
            page: Some(page),
            error: None,
        }),
        worker: Some(Worker {
            cancel: cancel.clone(),
            rx,
            title: "qr",
            restore_count: 0,
        }),
        ..Default::default()
    }));
    let (ack, wait) = mpsc::channel();
    tx.send(Ok(Response::QrApproved(ack))).unwrap();
    assert!(app.poll_quark());
    assert!(wait.recv().is_err());
    let Mode::Quark(p) = &mut app.mode else {
        panic!()
    };
    assert!(p.qr.as_ref().unwrap().page.is_none());
    assert_eq!(p.qr.as_ref().unwrap().error, Some(Error::QrExpired));
    assert!(p.wants_qr_refresh(KeyCode::Char('r').into()));
    assert!(p.worker.is_none());
    assert!(cancel.load(Ordering::Acquire));
    assert!(tx
        .send(Ok(Response::QrApproved(mpsc::channel().0)))
        .is_err());
}

#[test]
fn quark_no_registration_has_no_misleading_login_code() {
    let mut app = App::new_default();
    let (tx, rx) = mpsc::channel();
    tx.send(Err(Error::Missing)).unwrap();
    app.mode = Mode::Quark(Box::new(Picker {
        qr: Some(web_qr::Login {
            app: None,
            page: None,
            error: None,
        }),
        worker: Some(Worker {
            cancel: Arc::default(),
            rx,
            title: "qr",
            restore_count: 0,
        }),
        ..Default::default()
    }));
    assert!(app.poll_quark());
    let Mode::Quark(p) = &app.mode else { panic!() };
    assert!(p.qr.is_none());
    assert!(p.rows().contains(&Error::QrUnavailable.text().to_string()));
}

#[cfg(target_os = "linux")]
#[test]
fn quark_webapi_picker_has_optional_shared_writes_and_rechecks_ssh() {
    use ratatui::{backend::TestBackend, Terminal};
    assert_eq!(
        backend("[addons.quark]\nbackend='webapi'"),
        Ok(Backend::WebApi)
    );
    let mut app = crate::remote_tests::quark_workspace();
    let mut picker = Picker {
        entries: vec![entry("共享", "folder", true)],
        webapi: true,
        ..Picker::default()
    };
    picker.filter();
    assert!(picker.can_delete(0));
    picker.key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        &mut app,
    );
    assert!(picker.worker.is_none());
    assert_eq!(
        mount::Mode::choices(false),
        [mount::Mode::Read, mount::Mode::Write]
    );
    picker.key(KeyCode::F(6).into(), &mut app);
    let rows = picker.rows();
    assert_eq!(rows.len(), 6);
    assert!(rows[3].contains("SSH") && rows[3].contains(tr("Local")));
    assert!(rows[3].contains(tr("Share read-write")));
    assert_eq!(rows[4], tr("Cancel"));
    assert_eq!(picker.setup_click(3, 2), Some(false));
    assert_eq!(picker.cursor(), 0);
    assert_eq!(picker.setup_click(3, 1), Some(true));
    assert_eq!(picker.cursor(), 3);
    picker.key(KeyCode::Esc.into(), &mut app);
    assert!(picker.confirm.is_none() && app.quark_mount.is_none());
    picker.key(KeyCode::F(6).into(), &mut app);
    picker.key(KeyCode::Down.into(), &mut app);
    assert_eq!(picker.cursor(), 1);
    picker.key(
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
        &mut app,
    );
    assert!(picker.confirm.is_some());
    app.mode = Mode::Quark(Box::new(picker));
    let mut term = Terminal::new(TestBackend::new(34, 10)).unwrap();
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(term.backend().to_string().contains("同时只读挂载到"));
    });
    app.workspace_generation += 1;
    app.handle_quark_key(KeyCode::Enter.into());
    assert!(app.quark_mount.is_none());
    let Mode::Quark(p) = &app.mode else { panic!() };
    assert_eq!(p.error, Some(Error::Destination));
}
