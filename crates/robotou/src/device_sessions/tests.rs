use super::*;
use ratatui::{
    backend::TestBackend,
    crossterm::event::{MouseButton, MouseEvent, MouseEventKind},
    Terminal,
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}
fn act(p: &mut Picker, code: KeyCode) {
    p.input(key(code), false).unwrap();
}
fn fixture(dir: &tempfile::TempDir) -> Picker {
    Picker::open(dir.path().join("profiles.json"), Vec::new()).unwrap()
}
fn add(p: &mut Picker, name: &str) {
    p.choose(0);
    act(p, KeyCode::Enter);
    p.paste(name);
    act(p, KeyCode::Tab);
    p.paste("router.local");
    assert!(matches!(p.input(ctrl('s'), false), Ok(Action::Stay)));
}
#[test]
fn saved_profile_can_be_edited_and_deleted_but_cancel_is_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = fixture(&dir);
    add(&mut p, "Lab");
    let mut p = fixture(&dir);
    assert!(p.rows()[2].contains("router.local:23"));
    p.choose(2);
    assert!(matches!(
        p.input(key(KeyCode::Enter), false),
        Ok(Action::Open(_))
    ));
    act(&mut p, KeyCode::F(2));
    p.paste("二");
    p.input(ctrl('s'), false).unwrap();
    assert_eq!(fixture(&dir).profiles[0].name, "Lab二");
    act(&mut p, KeyCode::Delete);
    act(&mut p, KeyCode::Enter);
    assert_eq!(p.profiles.len(), 1);
    act(&mut p, KeyCode::Delete);
    act(&mut p, KeyCode::Down);
    act(&mut p, KeyCode::Enter);
    assert!(fixture(&dir).profiles.is_empty());
}

#[test]
fn invalid_edit_or_parallel_save_preserves_the_form() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = fixture(&dir);
    let mut other = fixture(&dir);
    add(&mut other, "other");
    act(&mut p, KeyCode::Enter);
    p.paste("lab");
    act(&mut p, KeyCode::Tab);
    p.paste("not valid");
    act(&mut p, KeyCode::Left);
    assert!(p.input(ctrl('s'), false).is_err());
    assert_eq!(p.selected, 1);
    assert!(p.rows()[0].contains("lab"));
    p.input(ctrl('u'), false).unwrap();
    p.paste("::1");
    assert!(p.input(ctrl('s'), false).is_err());
    assert!(matches!(p.page, Page::Edit(_)));
    assert_eq!(fixture(&dir).profiles[0].name, "other");
    act(&mut p, KeyCode::Esc);
    assert!(matches!(p.page, Page::List));
}

#[test]
fn serial_settings_roundtrip_tab_order_and_chooser_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = fixture(&dir);
    p.choose(1);
    act(&mut p, KeyCode::Enter);
    p.paste("Console");
    act(&mut p, KeyCode::Tab);
    let port = if cfg!(windows) {
        "COM7"
    } else {
        "/dev/ttyUSB0"
    };
    p.paste(port);
    for _ in 0..3 {
        act(&mut p, KeyCode::Tab);
    }
    assert_eq!(p.selected, 4);
    act(&mut p, KeyCode::Right);
    act(&mut p, KeyCode::BackTab);
    act(&mut p, KeyCode::Left);
    p.input(ctrl('s'), false).unwrap();
    let copy = fixture(&dir);
    assert!(
        matches!(&copy.profiles[0].endpoint,Endpoint::Serial{bits:7,baud:115200,parity,stop:1,..} if parity=="odd")
    );
    act(&mut p, KeyCode::F(2));
    p.tabs.push((copy.profiles[0].tab(), true));
    act(&mut p, KeyCode::Esc);
    assert!(p.input(key(KeyCode::Delete), false).is_err());
    act(&mut p, KeyCode::Char('x'));
    act(&mut p, KeyCode::Down);
    assert!(matches!(
        p.input(key(KeyCode::Enter), false),
        Ok(Action::Close(_))
    ));
    assert_eq!(fixture(&dir).profiles.len(), 1);
}

#[test]
fn keyboard_mouse_and_narrow_render_use_the_same_form() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new_default();
    app.mode = Mode::Devices(Box::new(fixture(&dir)));
    let mut screen = Terminal::new(TestBackend::new(36, 10)).unwrap();
    screen.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let area = crate::ui::popup_area(app.screen);
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: area.x + 3,
        row: area.y + 3,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(&app.mode,Mode::Devices(p) if matches!(&p.page,Page::Edit(f) if f.serial)));
    app.handle_paste("串口一");
    app.handle_key(key(KeyCode::Tab));
    screen.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(format!("{}", screen.backend()).contains("串口一"));
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Esc));
    assert!(matches!(app.mode, Mode::Normal));
    assert!(fixture(&dir).profiles.is_empty());
}

#[test]
fn serial_device_chooser_consumes_tab_and_escape_before_form() {
    let mut form = Form::new(true);
    let mut row = 0;
    form.choices = Some(vec!["first".into(), "second".into()]);
    form.input(&mut row, key(KeyCode::Down), false).unwrap();
    form.input(&mut row, key(KeyCode::Tab), false).unwrap();
    assert_eq!(form.values[1], "second");
    assert_eq!(row, 1);
    form.choices = Some(vec!["ignored".into()]);
    row = 0;
    form.input(&mut row, key(KeyCode::Esc), false).unwrap();
    assert_eq!(form.values[1], "second");
    assert!(form.choices.is_none());
}

#[test]
fn opening_a_saved_profile_routes_terminal_keys_to_the_selected_device() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Duration,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut picker = fixture(&dir);
    let profile = Profile {
        name: "Lab".into(),
        endpoint: Endpoint::Telnet {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        },
    };
    let title = profile.tab();
    picker.store(vec![profile]).unwrap();
    picker.choose(2);
    let mut app = App::new_default();
    app.mode = Mode::Devices(Box::new(picker));
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.mode, Mode::Normal));
    assert!(matches!(app.focus, Focus::Dock(DockKind::Terminal)));
    assert!(app.attached_rows().iter().any(|r| r.what == title));
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    peer.write_all(&[255, 251, 1]).unwrap();
    let mut buf = [0; 3];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(buf, [255, 253, 1]);
    app.handle_key(key(KeyCode::Char('z')));
    app.handle_key(key(KeyCode::Enter));
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"z\r\n");
    app.execute("sessions.device_close", vec![title.clone()])
        .unwrap();
    assert!(!app.attached_rows().iter().any(|r| r.what == title));
    assert_eq!(fixture(&dir).profiles.len(), 1);
}
