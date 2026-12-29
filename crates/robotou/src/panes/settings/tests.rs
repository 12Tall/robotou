use super::*;
use ratatui::{
    backend::TestBackend,
    crossterm::event::{MouseButton, MouseEventKind},
    Terminal,
};
use robotou_core::{Hit, PaneKind};
use std::fs;
use tempfile::TempDir;

fn draft(p: &mut SettingsPane, text: &str) {
    p.editor = EditorPane::draft("settings", text);
}
fn key(p: &mut SettingsPane, code: KeyCode) {
    p.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut Ctx::new());
}
fn screen(p: &mut SettingsPane) -> String {
    // Wide enough for a long temporary folder (Windows), which is then replaced.
    let area = Rect::new(0, 0, 140, 24);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut Vec::new());
    let text = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    p.dir.as_ref().map_or(text.clone(), |d| {
        normalize_config_paths(&text, &d.display().to_string())
    })
}

// Normalize only the fixture path, not backslashes in the edited TOML or help text.
fn normalize_config_paths(text: &str, directory: &str) -> String {
    text.replace(directory, "<CONFIG>")
        .replace("<CONFIG>\\", "<CONFIG>/")
}

#[test]
fn snapshot_paths_are_portable_without_rewriting_toml_backslashes() {
    let expected =
        "<CONFIG>\nConfig: <CONFIG>/config.toml\nKeys: <CONFIG>/keymap.toml\npattern = 'a\\b'";
    for (directory, separator) in [("/tmp/fixture", "/"), (r"C:\Temp\fixture", "\\")] {
        let input = format!("{directory}\nConfig: {directory}{separator}config.toml\nKeys: {directory}{separator}keymap.toml\npattern = 'a\\b'");
        assert_eq!(normalize_config_paths(&input, directory), expected);
    }
}

#[test]
fn pure_validators_reject_component_errors_and_keep_unrelated_sections() {
    for text in [
        "[broken",
        "[lsp.rust]\ncommand=[]",
        "[providers.custom]\nmodel='x'",
        "[providers.openai]\nbase_url='not a URL'",
        "[providers.openai]\nbase_url='file:///tmp/provider'",
        "[providers.openai]\nmodel=' '",
        "[providers.openai]\napi_key_command=['pass', ' ']",
        "[providers.openai]\napi_key_command='pass show openai'",
        "[agent]\nprovider='missing'",
        "[agent]\nmax_tool_rounds=200",
        "[agent]\nshow_pages='yes'",
        "browser=1",
        "[browser]\nsearch_url=12",
        "[browser]\nsearch_url='file:///tmp/{}'",
        "[browser]\nhome='not a URL'",
        "[browser]\nhome='file:///tmp/page'",
        "[[remote.hosts]]\nid='dev'\ndestination='dev'\nroot='relative'",
        "[[remote.hosts]]\nid='dev'\ndestination='-oProxyCommand=x'\nroot='/srv'",
    ] {
        assert!(FileKind::Config.validate(text).is_err(), "{text}");
    }
    assert!(FileKind::Config
        .validate("[providers.openai]\napi_key_command=['pass', 'show', 'openai']\n")
        .is_ok());
    assert!(FileKind::Config
        .validate("# untouched\n[future]\nvalue=123\n")
        .is_ok());
    assert!(FileKind::Config
        .validate("[[remote.hosts]]\nid='dev'\ndestination='deb@dev'\nroot='/home/deb/p'\n")
        .is_ok());
    for text in [
        "bind=1",
        "[[bind]]\nkey='invalid-key'\ncommand='app.quit'",
        "[[bind]]\nkey='ctrl+s'\ncommand=3",
    ] {
        assert!(FileKind::Keymap.validate(text).is_err(), "{text}");
    }
    FileKind::Keymap
        .validate("[[bind]]\nkey='ctrl+s'\ncommand=''\nwhen='settings'")
        .unwrap();
}

#[test]
fn save_creates_only_on_request_and_preserves_exact_text() {
    let dir = TempDir::new().unwrap();
    let nested = dir.path().join("config");
    let (mut document, text) = Document::load(&nested, FileKind::Config).unwrap();
    assert!(text.is_empty());
    assert!(!nested.exists());
    let text = "# comment remains\n[future]\nkey = 'untouched'\n[agent]\nprovider='ollama'\n";
    document.save(text).unwrap();
    assert_eq!(fs::read_to_string(&document.path).unwrap(), text);
    assert!(!document.changed(text));
    assert!(!document.missing());
    assert_eq!(fs::read_dir(&nested).unwrap().count(), 1);
    let before = fs::read(&document.path).unwrap();
    assert!(document.save("[agent]\neffort='nonsense'").is_err());
    assert_eq!(fs::read(&document.path).unwrap(), before);
    assert_eq!(fs::read_dir(&nested).unwrap().count(), 1);
}

#[test]
fn host_form_edit_save_and_reload_preserves_usb_presence() {
    use super::form::{apply, Change, Seg};
    use toml_edit::Value;

    for (source, expected_usb) in [
        (
            "[[remote.hosts]]\nid='dev'\ndestination='me@box'\nroot='/srv/p'\n",
            Vec::<String>::new(),
        ),
        (
            "[[remote.hosts]]\nid='dev'\ndestination='me@box'\nroot='/srv/p'\nusb=['0483:374b']\n",
            vec!["0483:374b".to_owned()],
        ),
    ] {
        let edited = apply(
            source,
            &Change::Set(
                vec![
                    Seg::Key("remote".into()),
                    Seg::Key("hosts".into()),
                    Seg::Index(0),
                    Seg::Key("root".into()),
                ],
                Value::from("/srv/q"),
            ),
        )
        .unwrap();
        let dir = TempDir::new().unwrap();
        let (mut document, _) = Document::load(dir.path(), FileKind::Config).unwrap();
        document.save(&edited).unwrap();
        let (_, reloaded) = Document::load(dir.path(), FileKind::Config).unwrap();
        assert_eq!(reloaded, edited);
        let profiles = robotou_remote::hosts::profiles_from_toml(&reloaded).unwrap();
        assert_eq!(profiles[0].root, "/srv/q");
        assert_eq!(profiles[0].usb, expected_usb);
        assert_eq!(reloaded.contains("usb"), !profiles[0].usb.is_empty());
    }
}

#[test]
fn external_creation_modification_and_deletion_all_conflict() {
    let dir = TempDir::new().unwrap();
    let (mut document, _) = Document::load(dir.path(), FileKind::Config).unwrap();
    fs::write(&document.path, "# external").unwrap();
    assert!(document
        .save("# mine")
        .unwrap_err()
        .to_string()
        .contains("externally"));
    let (mut document, _) = Document::load(dir.path(), FileKind::Config).unwrap();
    fs::write(&document.path, "# changed again").unwrap();
    assert!(document.save("# mine").is_err());
    assert_eq!(
        fs::read_to_string(&document.path).unwrap(),
        "# changed again"
    );
    fs::remove_file(&document.path).unwrap();
    assert!(document.save("# mine").is_err());
    assert!(!document.path.exists());
}

#[test]
fn read_only_and_invalid_file_failures_do_not_destroy_previous_content() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# original").unwrap();
    let (mut document, _) = Document::load(dir.path(), FileKind::Config).unwrap();
    let original_permissions = fs::metadata(&path).unwrap().permissions();
    let mut permissions = original_permissions.clone();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    assert!(document.save("# modified").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "# original");
    fs::set_permissions(&path, original_permissions).unwrap();
    fs::write(&path, [0xff, 0xfe]).unwrap();
    assert!(Document::load(dir.path(), FileKind::Config).is_err());
    assert!(document.save("# mine").is_err());
    assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe]);
    fs::write(&path, vec![b' '; storage::MAX_CONFIG_BYTES + 1]).unwrap();
    assert!(Document::load(dir.path(), FileKind::Config).is_err());
}

#[test]
fn unavailable_directory_does_not_create_partial_files() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("parent");
    let (mut document, _) = Document::load(&path, FileKind::Config).unwrap();
    fs::write(&path, "blocking file").unwrap();
    assert!(document.save("# value").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "blocking file");
}

#[cfg(unix)]
#[test]
fn symlinks_are_refused_and_regular_file_permissions_are_preserved() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    let target = dir.path().join("target");
    fs::write(&target, "# target").unwrap();
    symlink(&target, &path).unwrap();
    assert!(Document::load(dir.path(), FileKind::Config).is_err());
    fs::remove_file(&path).unwrap();
    fs::write(&path, "# before").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let (mut document, _) = Document::load(dir.path(), FileKind::Config).unwrap();
    document.save("# after").unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    fs::remove_file(&path).unwrap();
    symlink(&target, &path).unwrap();
    assert!(document.save("# should not write").is_err());
    assert_eq!(fs::read_to_string(target).unwrap(), "# target");
}

#[test]
fn save_live_commits_an_open_history_exclusion_edit_once() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    assert!(pane.form.select("terminal.history_exclude"));
    pane.form.handle_key(&KeyEvent::from(KeyCode::Enter));
    pane.form.paste(" exact pattern ");

    pane.save_live(&mut Ctx::new()).unwrap();

    let text = fs::read_to_string(dir.path().join("config.toml")).unwrap();
    let table: toml::Table = text.parse().unwrap();
    let values = table["terminal"]["history_exclude"].as_array().unwrap();
    assert_eq!(values.len(), 1);
    assert_eq!(values[0].as_str(), Some(" exact pattern "));
}

#[test]
fn settings_show_commits_exclusion_and_emits_live_policy_before_navigation() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    assert!(pane.form.select("terminal.history_exclude"));
    pane.form.handle_key(&KeyEvent::from(KeyCode::Enter));
    pane.form.paste("palette pattern ");
    let mut ctx = Ctx::new();

    pane.run_command("settings.show", &["ui.language".into()], &mut ctx);

    let text = fs::read_to_string(dir.path().join("config.toml")).unwrap();
    let table: toml::Table = text.parse().unwrap();
    assert_eq!(
        table["terminal"]["history_exclude"].as_array().unwrap()[0].as_str(),
        Some("palette pattern ")
    );
    assert_eq!(
        pane.form
            .selected_field()
            .and_then(|field| field.path.last())
            .and_then(|segment| match segment {
                form::Seg::Key(key) => Some(key.as_str()),
                form::Seg::Index(_) => None,
            }),
        Some("language")
    );
    assert!(ctx.take_requests().iter().any(|request| matches!(
        request,
        robotou_core::Request::Run { command, args }
            if command.as_str() == "term.configure_suggestions"
                && args.iter().any(|arg| arg == "palette pattern ")
    )));
}

#[test]
fn settings_show_keeps_invalid_exclusion_draft_on_its_field() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    assert!(pane.form.select("terminal.history_exclude"));
    pane.form.handle_key(&KeyEvent::from(KeyCode::Enter));
    pane.form.paste("[");

    pane.run_command("settings.show", &["ui.language".into()], &mut Ctx::new());

    assert_eq!(
        pane.form
            .selected_field()
            .and_then(|field| field.path.last())
            .and_then(|segment| match segment {
                form::Seg::Key(key) => Some(key.as_str()),
                form::Seg::Index(_) => None,
            }),
        Some("history_exclude")
    );
    assert_eq!(
        pane.form
            .editing
            .as_ref()
            .map(|input| input.text.iter().collect::<String>())
            .as_deref(),
        Some("[")
    );
    assert!(pane.error.is_some());
}

#[test]
fn switching_and_closing_dirty_drafts_requires_save_discard_or_cancel() {
    let dir = TempDir::new().unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().into()));
    p.open(FileKind::Config).unwrap();
    draft(&mut p, "[agent]\nprovider='ollama'");
    p.request(Pending::Open(FileKind::Keymap)).unwrap();
    assert!(p.pending.is_some());
    key(&mut p, KeyCode::Esc);
    assert!(p.dirty());
    assert!(p.pending.is_none());
    p.request(Pending::Open(FileKind::Keymap)).unwrap();
    key(&mut p, KeyCode::Char('s'));
    assert!(p.restart_required);
    assert_eq!(p.document.as_ref().unwrap().kind, FileKind::Keymap);
    assert!(fs::read_to_string(dir.path().join("config.toml"))
        .unwrap()
        .contains("ollama"));
    draft(&mut p, "[[bind]]\nkey='ctrl+s'\ncommand='settings.save'");
    p.request(Pending::Close).unwrap();
    assert!(p.pending.is_some());
    key(&mut p, KeyCode::Char('d'));
    assert!(p.document.is_none());
    assert!(!dir.path().join("keymap.toml").exists());
    assert_eq!(p.save_state(), serde_json::Value::Null);
}

#[test]
fn failed_save_keeps_draft_and_conflict_requires_explicit_reload() {
    let dir = TempDir::new().unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().into()));
    p.open(FileKind::Config).unwrap();
    draft(&mut p, "# my draft");
    fs::write(dir.path().join("config.toml"), "# external").unwrap();
    p.run_command("settings.save", &[], &mut Ctx::new());
    assert!(p.error.as_ref().unwrap().contains("externally"));
    assert_eq!(p.text(), "# my draft");
    key(&mut p, KeyCode::Esc);
    key(&mut p, KeyCode::F(5));
    assert!(p.pending.is_some());
    key(&mut p, KeyCode::Char('d'));
    assert_eq!(p.text(), "# external");
    assert!(!p.dirty());
    draft(&mut p, "agent = 3");
    assert!(p.save().is_err());
    assert!(p.dirty());
    assert_eq!(
        fs::read_to_string(dir.path().join("config.toml")).unwrap(),
        "# external"
    );
}

#[test]
fn invalid_save_during_navigation_returns_to_the_original_draft() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    pane.open(FileKind::Config).unwrap();
    draft(&mut pane, "[agent]\nmax_tool_rounds=999");
    pane.request(Pending::Open(FileKind::Keymap)).unwrap();
    key(&mut pane, KeyCode::Char('s'));
    assert!(pane.error.is_some());
    assert!(pane.pending.is_none());
    key(&mut pane, KeyCode::Esc);
    assert!(pane.dirty());
    assert_eq!(pane.document.as_ref().unwrap().kind, FileKind::Config);
    assert!(pane.text().contains("999"));
    assert!(!dir.path().join("config.toml").exists());
}

#[test]
fn settings_screen_states() {
    let dir = TempDir::new().unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().into()));
    // The contribution count can change the scrollbar thumb in a no-Mail build.
    let help = if cfg!(feature = "mail") {
        "settings_help"
    } else {
        "settings_help_without_mail"
    };
    insta::assert_snapshot!(help, screen(&mut p));
    p.open(FileKind::Config).unwrap();
    draft(&mut p, "[agent]\nprovider = 'ollama'\n");
    insta::assert_snapshot!("settings_dirty", screen(&mut p));
    p.request(Pending::Leave).unwrap();
    insta::assert_snapshot!("settings_leave_prompt", screen(&mut p));
    key(&mut p, KeyCode::Char('s'));
    insta::assert_snapshot!("settings_restart_required", screen(&mut p));
    draft(&mut p, "[agent]\nmax_tool_rounds=0");
    p.run_command("settings.save", &[], &mut Ctx::new());
    insta::assert_snapshot!("settings_validation_error", screen(&mut p));
    for width in 0..4 {
        for height in 0..4 {
            let area = Rect::new(0, 0, width, height);
            p.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        }
    }
}

#[test]
fn an_open_settings_field_dispatches_bindings_before_form_keys() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    pane.form.selected = pane
        .form
        .rows
        .iter()
        .position(|row| matches!(row, form::Row::Field(field) if field.label == "max_tool_rounds"))
        .unwrap();
    pane.form
        .handle_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut ctx = Ctx::new();
    assert_eq!(
        pane.popup_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut ctx
        ),
        Handled::No
    );
    assert!(pane.form.editing.as_ref().unwrap().text.is_empty());
    assert_eq!(
        pane.popup_key(
            KeyEvent::new(KeyCode::Char('7'), KeyModifiers::NONE),
            &mut ctx
        ),
        Handled::Yes
    );
    assert_eq!(pane.form.editing.as_ref().unwrap().text, ['7']);

    let mut app = crate::app::App::new_default();
    app.execute("tab.goto", vec!["settings".into()]).unwrap();
    let id = app.focused_id();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    pane.form.selected = pane
        .form
        .rows
        .iter()
        .position(|row| matches!(row, form::Row::Field(field) if field.label == "max_tool_rounds"))
        .unwrap();
    pane.form
        .handle_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.panes.insert(id, Box::new(pane));
    app.keymap
        .merge_toml("[[bind]]\nkey='ctrl+y'\ncommand='palette.open'")
        .unwrap();

    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
    assert!(matches!(app.mode, crate::modes::Mode::Palette(_)));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert!(matches!(app.mode, crate::modes::Mode::Palette(_)));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let before = app_screen(&mut app);
    assert!(!before.contains("max_tool_rounds        7"));
    app.handle_key(KeyEvent::new(KeyCode::Char('7'), KeyModifiers::NONE));
    assert!(app_screen(&mut app).contains("max_tool_rounds        7"));
}

#[test]
fn closing_a_settings_pane_in_a_split_requires_resolving_the_draft() {
    let dir = TempDir::new().unwrap();
    // A settings pane in a split, as a hand-made layout may have it.
    let mut app = crate::app::App::new_default();
    let id = app.focused_id();
    app.execute("pane.split_right", vec![]).unwrap();
    app.focus_pane(id);
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    pane.open(FileKind::Config).unwrap();
    draft(&mut pane, "# unsaved");
    app.panes.insert(id, Box::new(pane));
    app.execute("pane.close", vec![]).unwrap();
    assert!(app.panes.contains_key(&id));
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    app.execute("pane.close", vec![]).unwrap();
    assert!(!app.panes.contains_key(&id));
    assert!(!dir.path().join("config.toml").exists());
}

#[test]
fn legacy_settings_placeholder_upgrade_does_not_restore_drafts() {
    let mut app = crate::app::App::new_default();
    app.execute("pane.split_right", vec![]).unwrap();
    let id = app.focused_id();
    app.panes.insert(
        id,
        crate::panes::make_pane(&PaneKind::Settings, &serde_json::Value::Null),
    );
    let mut saved = app.capture();
    let pane = saved
        .panes
        .iter_mut()
        .find(|p| p.kind == PaneKind::Settings)
        .unwrap();
    pane.kind = PaneKind::Placeholder("settings".into());
    pane.state = serde_json::json!({"draft":"do not restore this","path":"/untrusted/settings"});
    app.apply_session(saved);
    let pane = app
        .panes
        .values()
        .find(|p| p.kind() == PaneKind::Settings)
        .unwrap();
    assert_eq!(pane.save_state(), serde_json::Value::Null);
    assert!(pane.unsaved_files().is_empty());
}

fn app_screen(app: &mut crate::app::App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal.draw(|f| crate::ui::render(f, app)).unwrap();
    format!("{}", terminal.backend())
}

#[test]
fn app_navigation_mouse_and_quit_cannot_bypass_the_prompt() {
    let dir = TempDir::new().unwrap();
    let mut app = crate::app::App::new_default();
    app.execute("tab.goto", vec!["settings".into()]).unwrap();
    let id = app.focused_id();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    pane.open(FileKind::Config).unwrap();
    app.panes.insert(id, Box::new(pane));
    app.handle_paste("[agent]\nprovider='ollama'");
    for command in [
        "tab.next",
        "app.quit",
        "pane.close",
        "sql.tables",
        "editor.open",
    ] {
        app.execute(command, vec![]).unwrap();
        assert_eq!(app.modal, Some(crate::app::Launcher::Settings), "{command}");
        assert!(!app.quit);
        assert!(app_screen(&mut app).contains("Unsaved settings draft"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    }
    app.show_in_editor(
        "editor.open_scratch",
        vec!["preview".into(), "generated text".into()],
    );
    assert_eq!(app.modal, Some(crate::app::Launcher::Settings));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.reveal_editor().is_err());
    assert_eq!(app.modal, Some(crate::app::Launcher::Settings));
    // Neither Esc nor a click around the box or on its launcher closes it.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app_screen(&mut app).contains("Unsaved settings draft"));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.modal, Some(crate::app::Launcher::Settings));
    assert!(app_screen(&mut app).contains("Unsaved settings draft"));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    for target in [Hit::Backdrop, Hit::Launcher("settings")] {
        app_screen(&mut app);
        let rect = app
            .hitmap
            .entries
            .iter()
            .find_map(|(rect, hit)| (*hit == target).then_some(*rect))
            .unwrap();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.modal,
            Some(crate::app::Launcher::Settings),
            "{target:?}"
        );
        assert!(app_screen(&mut app).contains("Unsaved settings draft"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    }
    app.execute("modal.close", vec![]).unwrap();
    assert!(app_screen(&mut app).contains("Unsaved settings draft"));
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    assert!(app_screen(&mut app).contains("RESTART REQUIRED"));
    app.execute("tab.goto", vec!["code".into()]).unwrap();
    assert_eq!(app.modal, None, "saved, the box lets go");
    assert!(app.panes.values().any(|p| p.kind() == PaneKind::Settings));
    // Saving did not apply keymap or provider configuration to the live app.
    assert_eq!(
        app.capture()
            .panes
            .iter()
            .find(|p| p.kind == PaneKind::Settings)
            .unwrap()
            .state,
        serde_json::Value::Null
    );
}

#[test]
fn the_provider_wizard_saves_a_pasted_key_to_a_private_file_and_names_it_in_config() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("config.toml"),
        "# my settings\n[agent]\neffort = 'high'\n",
    )
    .unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().to_path_buf()));
    key(&mut p, KeyCode::Char('p'));
    assert!(screen(&mut p).contains("Which provider?"));
    key(&mut p, KeyCode::Down); // openai
    key(&mut p, KeyCode::Enter);
    key(&mut p, KeyCode::Enter); // model
    key(&mut p, KeyCode::Enter); // paste the key
    p.run_command(
        "editor.insert_text",
        &["sk-wizard-key\n".into()],
        &mut Ctx::new(),
    );
    key(&mut p, KeyCode::Enter);
    // Paths shown with / on every system, for the comparison.
    let review = screen(&mut p).replace('\\', "/");
    assert!(
        review.contains("<CONFIG>/keys/openai.key") && !review.contains("sk-wizard"),
        "{review}"
    );
    key(&mut p, KeyCode::Char('d'));
    key(&mut p, KeyCode::Enter);
    assert!(p.wizard.is_none(), "{:?}", p.error);
    assert!(
        p.message.contains("Saved openai to config.toml"),
        "{}",
        p.message
    );

    let config = fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(config.starts_with("# my settings\n") && config.contains("effort = 'high'"));
    assert!(
        config.contains("provider = \"openai\"") && !config.contains("sk-wizard"),
        "{config}"
    );
    let key_file = dir.path().join("keys/openai.key");
    assert_eq!(fs::read_to_string(&key_file).unwrap(), "sk-wizard-key\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let providers = robotou_agent::provider::configured(&config).unwrap();
    let openai = providers.iter().find(|c| c.name == "openai").unwrap();
    assert_eq!(openai.api_key_file.as_deref(), Some(key_file.as_path()));
}

#[test]
fn the_provider_wizard_waits_for_a_dirty_draft_and_esc_leaves_it() {
    let dir = TempDir::new().unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().to_path_buf()));
    key(&mut p, KeyCode::Char('c'));
    draft(&mut p, "[agent]\n");
    p.run_command("settings.providers", &[], &mut Ctx::new());
    assert!(p.wizard.is_none());
    assert!(p
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("save or discard"));
    key(&mut p, KeyCode::Esc);
    draft(&mut p, "");
    p.run_command("settings.providers", &[], &mut Ctx::new());
    assert!(p.wizard.is_some() && p.wants_esc());
    key(&mut p, KeyCode::Esc);
    assert!(p.wizard.is_none());
    assert!(!dir.path().join("keys").exists());
}

#[test]
fn settings_search_handles_real_app_shortcuts_and_escape_before_modal_close() {
    let dir = TempDir::new().unwrap();
    let mut app = crate::app::App::new_default();
    app.execute("tab.goto", vec!["settings".into()]).unwrap();
    let id = app.focused_id();
    app.panes.insert(
        id,
        Box::new(SettingsPane::with_dir(Some(dir.path().into()))),
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    for c in "files.icons".chars() {
        app.handle_key(KeyEvent::from(KeyCode::Char(c)));
    }
    let shown = app_screen(&mut app);
    assert!(shown.contains("1/1  files.icons"), "{shown}");
    app.handle_key(KeyEvent::from(KeyCode::Esc));
    assert_eq!(app.focused_id(), id);
    assert!(!app_screen(&mut app).contains("1/1  files.icons"));
    assert!(!dir.path().join("config.toml").exists());
}

#[test]
fn active_search_survives_a_live_refresh_without_writing_the_selected_value() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    let config = "[files]\nicons = false\n";
    fs::write(&path, config).unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    assert!(pane.form.select("addons.otp.enabled"));
    pane.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &mut Ctx::new(),
    );
    for c in "files.icons".chars() {
        key(&mut pane, KeyCode::Char(c));
    }
    assert_eq!(pane.form.selected_field().unwrap().label, "icons");
    let refreshed = format!("{config}[lsp.test_language]\nenabled = false\n");
    fs::write(&path, &refreshed).unwrap();
    pane.run_command("settings.refresh_form", &[], &mut Ctx::new());
    key(&mut pane, KeyCode::Backspace);
    assert_eq!(fs::read_to_string(&path).unwrap(), refreshed);
    assert!(screen(&mut pane).contains("1/1  files.icon"));
    key(&mut pane, KeyCode::Esc);
    assert_eq!(pane.form.selected_field().unwrap().label, "OTP");
}

#[test]
fn last_section_fills_the_viewport_after_a_jump_and_resize() {
    let mut form = form::Form::new("");
    form.handle_key(&KeyEvent::from(KeyCode::Char('[')));
    for height in [8, 24] {
        let area = Rect::new(0, 0, 110, height);
        let mut buf = Buffer::empty(area);
        form.render(area, (0, 0), &mut buf, true);
        let last_row: String = (28..area.width)
            .map(|x| buf[(x, height - 1)].symbol())
            .collect();
        assert!(last_row.contains("keymap.toml"), "{last_row:?}");
    }
}

#[test]
fn search_navigates_without_editing_and_escape_restores_the_field() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    let start = pane.form.selected;
    pane.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &mut Ctx::new(),
    );
    assert!(pane.wants_esc());
    assert_eq!(
        pane.popup_paste("addons.otp.enabled", &mut Ctx::new()),
        Handled::Yes
    );
    assert!(screen(&mut pane).contains("1/1"));
    assert_eq!(pane.form.selected_field().unwrap().label, "OTP");
    key(&mut pane, KeyCode::Esc);
    assert_eq!(pane.form.selected, start);
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        for c in "语言服务器".chars() {
            key(&mut pane, KeyCode::Char(c));
        }
        assert_eq!(
            pane.form.selected_field().unwrap().label,
            "Install missing servers"
        );
        let first = pane.form.selected;
        key(&mut pane, KeyCode::Down);
        assert_ne!(pane.form.selected, first);
        key(&mut pane, KeyCode::Enter);
        assert!(!pane.form.searching());
        assert!(pane.form.editing.is_none());
    });
    assert!(!dir.path().join("config.toml").exists());
}

#[test]
fn section_clicks_are_pane_relative_and_collapse_on_narrow_screens() {
    let dir = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    let wide = Rect::new(7, 4, 137, 26);
    let mut buf = Buffer::empty(wide);
    pane.render(wide, &mut buf, true, &mut Vec::new());
    let y = (wide.y..wide.bottom())
        .find(|&y| {
            (wide.x..wide.x + 26)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .contains("Language servers")
        })
        .unwrap();
    pane.handle_mouse(
        MouseEvent {
            column: 3,
            row: y - wide.y,
            kind: MouseEventKind::Down(MouseButton::Left),
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );
    assert_eq!(
        pane.form.selected_field().unwrap().label,
        "Install missing servers"
    );
    let index = pane.form.selected;
    key(&mut pane, KeyCode::Char(']'));
    assert!(pane.form.selected > index);
    key(&mut pane, KeyCode::Char('['));
    assert_eq!(pane.form.selected, index);
    let narrow = Rect::new(0, 0, 65, 12);
    let mut buf = Buffer::empty(narrow);
    pane.render(narrow, &mut buf, true, &mut Vec::new());
    assert!((0..narrow.height).all(|y| buf[(26, y)].symbol() != "│"));
    assert_eq!(pane.form.selected, index);
}

#[test]
fn uniform_choice_preview_cancel_and_save() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "[ui]\nlanguage = \"en\"\n").unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().into()));
    let mut ctx = Ctx::new();
    p.run_command("settings.show", &["ui.language".into()], &mut ctx);
    for cancel in [true, false] {
        key(&mut p, KeyCode::Char(' '));
        assert!(p.wants_esc());
        assert_eq!(p.popup_key(KeyCode::Down.into(), &mut ctx), Handled::Yes);
        assert!(!fs::read_to_string(&path).unwrap().contains("zh-CN"));
        let k = if cancel {
            KeyCode::Esc.into()
        } else {
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)
        };
        assert_eq!(p.popup_key(k, &mut ctx), Handled::Yes);
        assert!(!p.wants_esc());
        assert_eq!(
            fs::read_to_string(&path).unwrap().contains("zh-CN"),
            !cancel
        );
    }
}

#[test]
fn the_form_saves_each_change_to_config_toml_keeping_the_rest() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# mine\n[agent]\neffort = \"high\"\n").unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().into()));
    let mut ctx = Ctx::new();
    // As the palette's settings row does.
    p.run_command("settings.show", &["ui.language".into()], &mut ctx);
    key(&mut p, KeyCode::Right);
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("# mine\n[agent]\neffort = \"high\"\n"),
        "{text}"
    );
    assert!(text.contains("[ui]\nlanguage = \"en\""), "{text}");
    assert!(p.restart_required);
    assert!(screen(&mut p).contains("Saved language"));
    // A value that does not pass the checks is not saved, and the pane says why.
    p.run_command("settings.show", &["agent.max_tool_rounds".into()], &mut ctx);
    key(&mut p, KeyCode::Enter);
    for c in "500".chars() {
        key(&mut p, KeyCode::Char(c));
    }
    key(&mut p, KeyCode::Enter);
    assert!(p
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("max_tool_rounds"));
    assert!(!fs::read_to_string(&path).unwrap().contains("500"));
    key(&mut p, KeyCode::Esc);
    // Del puts a setting back to its default.
    p.run_command("settings.show", &["agent.effort".into()], &mut ctx);
    key(&mut p, KeyCode::Delete);
    assert!(!fs::read_to_string(&path).unwrap().contains("effort"));
    // A click on a toggle's value switches it.
    p.run_command("settings.show", &["files.icons".into()], &mut ctx);
    let shown = screen(&mut p);
    let (y, line) = shown
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains(" icons "))
        .unwrap();
    let x = line.find("[x]").unwrap() as u16;
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row: y as u16,
        modifiers: KeyModifiers::NONE,
    };
    p.handle_mouse(click, &mut ctx);
    assert!(fs::read_to_string(&path).unwrap().contains("icons = false"));
}

#[cfg(feature = "mail")]
#[test]
fn addon_toggle_persists_live_enable_and_restart_deferred_disable() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# profile\n[addons.mail]\nenabled = false\n").unwrap();
    let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
    pane.restart_required = true;
    assert!(pane.form.select("addons.mail.enabled"));
    let mut ctx = Ctx::new();
    pane.handle_key(KeyEvent::from(KeyCode::Enter), &mut ctx);
    let enabled = fs::read_to_string(&path).unwrap();
    assert!(
        enabled.contains("[addons.mail]\nenabled = true"),
        "{enabled}"
    );
    assert!(
        pane.restart_required,
        "an earlier restart notice must survive"
    );
    assert!(ctx.take_requests().iter().any(|request| matches!(
        request,
        robotou_core::Request::Run { command, args }
            if command.as_str() == "addons.configure"
                && args.as_slice() == std::slice::from_ref(&enabled)
    )));

    pane.handle_key(KeyEvent::from(KeyCode::Enter), &mut ctx);
    let disabled = fs::read_to_string(path).unwrap();
    assert!(
        disabled.contains("[addons.mail]\nenabled = false"),
        "{disabled}"
    );
    assert!(pane.restart_required);
    assert!(pane
        .message
        .contains("running panes and services are unchanged"));
    assert!(ctx.take_requests().iter().any(|request| matches!(
        request,
        robotou_core::Request::Run { command, args }
            if command.as_str() == "addons.configure"
                && args.as_slice() == std::slice::from_ref(&disabled)
    )));
}

#[cfg(feature = "mail")]
#[test]
fn addon_descriptor_label_and_deferred_disable_notice_are_localized() {
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "[addons.mail]\nenabled = true\n",
        )
        .unwrap();
        let mut pane = SettingsPane::with_dir(Some(dir.path().into()));
        assert!(pane.form.select("addons.mail.enabled"));
        pane.handle_key(KeyEvent::from(KeyCode::Enter), &mut Ctx::new());
        assert!(pane.message.contains("邮件"), "{}", pane.message);
        assert!(
            pane.message.contains("当前运行的窗格和服务保持不变"),
            "{}",
            pane.message
        );
        assert!(!pane.message.contains("Mail"), "{}", pane.message);
    });
}

#[test]
fn an_mcp_server_is_added_checked_tested_and_removed_in_the_form() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, "# mine\n").unwrap();
    let mut p = SettingsPane::with_dir(Some(dir.path().into()));
    let select = |p: &mut SettingsPane, wanted: form::Button| {
        p.form.selected = p
            .form
            .rows
            .iter()
            .position(|row| matches!(row, form::Row::Button(_, _, b) if *b == wanted))
            .unwrap_or_else(|| panic!("no {wanted:?}"));
    };
    let add = |p: &mut SettingsPane, typed: &str| {
        select(p, form::Button::AddMcp);
        key(p, KeyCode::Enter);
        p.run_command("editor.insert_text", &[typed.into()], &mut Ctx::new());
        key(p, KeyCode::Enter);
    };
    // Refused, and what was typed is there to correct.
    add(&mut p, "Bad_Name x");
    assert!(p.error.as_deref().unwrap_or("").contains("lowercase"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "# mine\n");
    key(&mut p, KeyCode::Esc);
    assert!(screen(&mut p).contains("Bad_Name x"));
    key(&mut p, KeyCode::Esc);

    add(&mut p, "web https://example.com/mcp");
    assert!(p.error.is_none(), "{:?}", p.error);
    assert!(p.message.contains("Added MCP server web"), "{}", p.message);
    assert_eq!(p.form.selected_field().unwrap().label, "MCP web");
    let saved = fs::read_to_string(&file).unwrap();
    assert!(saved.contains("[mcp.web]\nurl = \"https://example.com/mcp\""));

    // Without its address it would keep the other servers from starting.
    key(&mut p, KeyCode::Down);
    key(&mut p, KeyCode::Delete);
    assert!(p.error.is_some());
    key(&mut p, KeyCode::Esc);
    assert_eq!(fs::read_to_string(&file).unwrap(), saved);

    // Enter removes it on the second press only, and moving away starts over.
    select(&mut p, form::Button::RemoveMcp("web".into()));
    key(&mut p, KeyCode::Enter);
    assert!(screen(&mut p).contains("Enter again removes it"));
    key(&mut p, KeyCode::Up);
    key(&mut p, KeyCode::Down);
    key(&mut p, KeyCode::Enter);
    assert_eq!(fs::read_to_string(&file).unwrap(), saved);
    key(&mut p, KeyCode::Enter);
    let left = fs::read_to_string(&file).unwrap();
    assert!(!left.contains("mcp") && left.contains("# mine"), "{left}");
    assert!(p.message.contains("Removed MCP server web"));
}

#[test]
fn sync_settings_save_live_and_reject_out_of_range_values() {
    let temp = TempDir::new().unwrap();
    let mut p = SettingsPane::with_dir(Some(temp.path().into()));
    assert!(p.form.select("sync.enabled"));
    key(&mut p, KeyCode::Char(' '));
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        assert!(p.form.select("sync.mail_desktop"));
        key(&mut p, KeyCode::Char(' '));
        assert!(fs::read_to_string(temp.path().join("config.toml"))
            .unwrap()
            .contains("mail_desktop = true"));
    }
    assert!(!p.restart_required);
    let path = temp.path().join("config.toml");
    let original = fs::read_to_string(&path).unwrap();
    assert!(original.contains("enabled = true"));
    assert!(!screen(&mut p).contains("after restarting"));
    assert!(p.form.select("sync.todo_minutes"));
    key(&mut p, KeyCode::Enter);
    key(&mut p, KeyCode::Char('0'));
    key(&mut p, KeyCode::Enter);
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[test]
fn compact_settings_keeps_the_export_button_and_hints_whole() {
    assert_eq!(fit_hints("保存 · Esc 取消", 12), "保存");
    assert_eq!(fit_hints("保存 · Esc 取消", 15), "保存 · Esc 取消");
    let tmp = TempDir::new().unwrap();
    let mut pane = SettingsPane::with_dir(Some(tmp.path().into()));
    for width in [16, 26, 36, 60] {
        let area = Rect::new(7, 3, width, 14);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        let line = |y| {
            (area.x..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        };
        let heading = line(area.y);
        assert!(heading.starts_with("Settings"));
        if width == 16 {
            assert!(pane.export_button.is_empty());
        } else {
            assert_eq!(pane.export_button.right(), width);
            assert!(heading.ends_with(" ]"));
        }
        assert!(!line(area.bottom() - 1).contains(" · "));
    }
}

#[test]
fn settings_export_button_creates_a_portable_private_profile_without_keys_or_binaries() {
    use std::io::Read;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("plugins/example")).unwrap();
    fs::create_dir_all(dir.join("keys")).unwrap();
    fs::write(dir.join("config.toml"), "[agent]\nprovider='ollama'\n").unwrap();
    for name in [
        "plugins/example/plugin.toml",
        "keymap.toml",
        "connections.toml",
        "terminal-connections.json",
        "outlook-client-id",
        "quark-client-id",
        "keys/test.key",
        "plugins/example/program",
        "accounts.json",
    ] {
        fs::write(dir.join(name), "example").unwrap();
    }
    let mut pane = SettingsPane::with_dir(Some(dir.into()));
    let area = Rect::new(10, 5, 26, 14);
    pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
    let mut event = robotou_core::list::click_at(0);
    event.column = pane.export_button.x;
    pane.handle_mouse(event, &mut Ctx::new());
    assert!(pane.error.is_none(), "{:?}", pane.error);
    let path = fs::read_dir(dir.join("exports"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    }
    let mut zip = zip::ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
    assert_eq!(zip.len(), 7);
    assert!(zip.by_name("config/quark-client-id").is_err());
    assert!(zip.by_name("config/plugins/example/plugin.toml").is_ok());
    assert!(zip.by_name("config/keys/test.key").is_err());
    let mut text = String::new();
    zip.by_name("config/config.toml")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "[agent]\nprovider='ollama'\n");
    pane.open(FileKind::Config).unwrap();
    draft(&mut pane, "# unsaved");
    pane.run_command("settings.export", &[], &mut Ctx::new());
    assert!(pane.error.is_some());
    assert_eq!(fs::read_dir(dir.join("exports")).unwrap().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn autostart_registration_follows_a_validated_settings_save() {
    // Exercise the real XDG backend without touching the user's login items.
    const CHILD: &str = "ROBOTOU_TEST_XDG_LOGIN";
    let Some(root) = std::env::var_os(CHILD) else {
        let root = TempDir::new().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "panes::settings::tests::autostart_registration_follows_a_validated_settings_save",
            ])
            .env(CHILD, root.path())
            .env("XDG_CONFIG_HOME", root.path())
            .env("ROBOTOU_HOME", root.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = std::path::PathBuf::from(root);
    assert_eq!(directories::BaseDirs::new().unwrap().config_dir(), root);
    let startup = root.join("autostart/robotou-login.desktop");
    let (mut config, _) = Document::load(&root.join("config"), FileKind::Config).unwrap();
    assert!(config.save("[desktop]\nautostart=1").is_err());
    assert!(!startup.exists());
    config.save("[desktop]\nautostart=true").unwrap();
    let text = fs::read_to_string(&startup).unwrap();
    assert!(text.contains("Exec=") && text.contains("--wait"));
    config.save("[desktop]\nautostart=false").unwrap();
    assert!(!startup.exists());
}
