//! End-to-end session operations under a disposable profile.
use super::*;
use KeyCode as K;
const PLAIN: KeyModifiers = KeyModifiers::NONE;
const CTRL: KeyModifiers = KeyModifiers::CONTROL;

#[test]
fn edit_filter_rename_cancel_and_delete_the_selected_archive() {
    if rerun_with_isolated_home(
        "tests::session_manager::edit_filter_rename_cancel_and_delete_the_selected_archive",
    ) {
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    let _guard = crate::workspaces::test_data_dir(&data);
    let root = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(root.path());
    app.execute("session.save", vec!["alpha".into()]).unwrap();
    app.execute("session.manage", vec![]).unwrap();
    press(&mut app, K::Char('s'), CTRL);
    app.handle_paste("beta");
    press(&mut app, K::Char('s'), CTRL);
    assert_eq!(app.session_name, "beta");
    assert!(matches!(app.mode, Mode::Workspaces(_)));
    press(&mut app, K::Delete, PLAIN);
    assert!(screen(&mut app).contains("Close the session before deleting it."));
    press(&mut app, K::F(2), PLAIN);
    type_text(&mut app, "current");
    press(&mut app, K::Enter, PLAIN);
    assert_eq!(app.session_name, "current");
    assert!(crate::workspaces::SessionLock::acquire("CURRENT").is_err());

    press(&mut app, K::Char('f'), CTRL);
    type_text(&mut app, "nalpha");
    press(&mut app, K::Home, PLAIN);
    press(&mut app, K::Delete, PLAIN);
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.matches().len()==1));
    press(&mut app, K::Down, PLAIN);
    press(&mut app, K::F(2), PLAIN);
    app.handle_paste("../bad");
    press(&mut app, K::Enter, PLAIN);
    let text = screen(&mut app);
    assert!(
        text.contains("invalid session name") && text.contains("../bad"),
        "{text}"
    );
    press(&mut app, K::Char('a'), CTRL);
    app.handle_paste("alpha2");
    press(&mut app, K::Char('s'), CTRL);
    let exists = |name: &str| {
        crate::workspaces::resolve_session_name(name)
            .unwrap()
            .is_some()
    };
    assert!(exists("alpha2") && !exists("alpha"));
    press(&mut app, K::Delete, PLAIN);
    assert!(crate::confirm::asked(&app).contains("alpha2"));
    press(&mut app, K::Enter, PLAIN); // default Cancel
    assert!(exists("alpha2"));
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.matches().len()==1));
    press(&mut app, K::Delete, PLAIN);
    press(&mut app, K::Char('y'), PLAIN);
    assert!(!exists("alpha2") && exists("current"));
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.matches().is_empty()));
    press(&mut app, K::Esc, PLAIN);
    assert!(matches!(&app.mode,Mode::Workspaces(st) if !st.matches().is_empty()));
    press(&mut app, K::Esc, PLAIN);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn create_switch_and_protect_parked_sessions() {
    if rerun_with_isolated_home("tests::session_manager::create_switch_and_protect_parked_sessions")
    {
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    let _guard = crate::workspaces::test_data_dir(&data);
    let root = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(root.path());
    app.execute("session.save", vec!["existing".into()])
        .unwrap();
    app.execute("session.save", vec!["first".into()]).unwrap();
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);
    app.execute("session.new_prompt", vec![]).unwrap();
    app.handle_paste("EXISTING");
    press(&mut app, K::Enter, PLAIN);
    assert!(screen(&mut app).contains("already exists"));
    assert!(app.switch_to.is_none());
    press(&mut app, K::Char('u'), CTRL);
    type_text(&mut app, "second");
    let mut held = KeyEvent::new(K::Enter, PLAIN);
    held.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
    app.handle_key(held);
    assert!(app.switch_to.is_none());
    press(&mut app, K::Enter, PLAIN);
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, "second");
    app.execute("session.running", vec![]).unwrap();
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.matches().len()==2));
    press(&mut app, K::Down, PLAIN);
    press(&mut app, K::Delete, PLAIN);
    assert!(screen(&mut app).contains("Close the session before deleting it."));
    press(&mut app, K::Enter, PLAIN);
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, "first");
    app.execute("session.delete_prompt", vec![]).unwrap();
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.matches().len()==1));
    assert!(screen(&mut app).contains("existing"));
}

#[test]
fn narrow_buttons_focus_and_escape_return_to_the_list() {
    let mut app = App::new_default();
    app.mode = Mode::Workspaces(Default::default());
    let mut terminal = Terminal::new(TestBackend::new(32, 10)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let area = ui::popup_area(app.screen);
    click(&mut app, area.x + 3, area.bottom() - 3);
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.form.is_some()));
    press(&mut app, K::BackTab, KeyModifiers::SHIFT);
    press(&mut app, K::Enter, PLAIN);
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.form.is_none()));
    press(&mut app, K::Tab, PLAIN);
    press(&mut app, K::Enter, PLAIN);
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.form.is_some()));
    click(&mut app, area.x + 23, area.bottom() - 2);
    assert!(matches!(&app.mode,Mode::Workspaces(st) if st.form.is_none()));
    press(&mut app, K::Esc, PLAIN);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn customized_workspace_binding_matches_the_welcome_page_and_menu() {
    let mut app = App::new_default();
    app.keymap
        .merge_toml("[[bind]]\nkey='alt+7'\ncommand='workspace.pick'")
        .unwrap();
    let text = screen(&mut app);
    let row = text
        .lines()
        .find(|line| line.contains("Manage sessions…"))
        .unwrap();
    assert!(row.contains("Alt+7") && !row.contains("Alt+O"), "{row}");
    app.open_menu(6);
    assert!(
        matches!(&app.mode,Mode::Context(menu) if menu.items.iter().zip(&menu.keys).any(|(entry,key)|entry.command.as_str()=="workspace.pick" && key=="Alt+7"))
    );
    press(&mut app, K::Esc, PLAIN);
    press(&mut app, K::Char('7'), KeyModifiers::ALT);
    assert!(matches!(app.mode, Mode::Workspaces(_)));
}
