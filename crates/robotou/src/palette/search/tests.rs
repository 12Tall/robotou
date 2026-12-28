use super::*;
use crate::modes::FileListing;
use crate::palette::{PaletteState, Recent};
use robotou_core::i18n::with_lang;
use robotou_core::PaneKind;

fn search(app: &mut App, query: &str) -> PaletteState {
    app.palette_files.get_or_insert_with(FileListing::default);
    app.palette_recent.get_or_insert_with(Vec::new);
    let mut state = PaletteState::with_text(query);
    app.refresh_palette(&mut state);
    state
}

#[test]
fn chinese_and_english_actions_share_one_result_and_keep_the_command_id() {
    let mut app = App::new_default();
    for lang in Lang::ALL {
        with_lang(lang, || {
            for (title, command) in [
                ("立即同步", "sync.now"),
                ("重试失败项", "sync.retry"),
                ("全局替换", "project.replace"),
                ("向右拆分", "pane.split_right"),
                ("Split right", "pane.split_right"),
            ] {
                for prefix in ["", ">"] {
                    let state = search(&mut app, &format!("{prefix}{title}"));
                    let is_match = |row: &Row| matches!(&row.action, Action::Command { id, .. } if id == command);
                    assert!(is_match(&state.rows[0]), "{title} {:?}", state.rows[0]);
                    assert_eq!(state.rows.iter().filter(|row| is_match(row)).count(), 1);
                }
            }
        });
    }
}

#[test]
fn every_indexed_setting_is_unique_and_opens_a_real_row() {
    let mut paths = std::collections::HashSet::new();
    let mut form = form::Form::new("");
    for setting in settings() {
        assert!(paths.insert(setting.path.as_str()));
        assert!(form.select(&setting.path), "{}", setting.path);
    }
    for path in [
        "sync.calendar",
        "sync.todo",
        "terminal.suggestions",
        "ui.scrollbars",
        "addons.calendar.enabled",
        "addons.todo.enabled",
        "update.server",
    ] {
        assert!(paths.contains(path), "{path}");
    }
    assert_eq!(
        paths.contains("addons.mail.enabled"),
        cfg!(feature = "mail")
    );
}

#[test]
fn settings_accept_reordered_words_and_exact_paths_before_fuzzy_files() {
    let mut app = App::new_default();
    app.palette_recent = Some(vec![Recent::File("sync.calendar.rs".into())]);
    for query in ["日历 同步", "同步日历", "日历同步", "calendar sync"] {
        let state = search(&mut app, query);
        let first = state
            .rows
            .iter()
            .find(|row| row.group == Group::Settings)
            .unwrap();
        assert_eq!(first.label, "sync.calendar", "{query}");
    }
    let state = search(&mut app, "sync.calendar");
    assert_eq!(
        state.rows[0].action,
        Action::Setting("sync.calendar".into())
    );
    app.run_palette_row(state, 0);
    assert_eq!(app.focused_kind(), PaneKind::Settings);
    assert!(!app.sync_view.reload);
}

#[test]
fn shortcut_search_honors_overrides_arguments_and_pane_owned_keys() {
    let mut app = App::new_default();
    for query in ["alt+s", ">Alt+S"] {
        let state = search(&mut app, query);
        assert_eq!(state.rows[0].label, tr("Sync selected modules now"));
        assert_eq!(state.rows[0].key, "Alt+S");
    }
    app.keymap
        .merge_toml("[[bind]]\nkey='alt+s'\ncommand='palette.open @'")
        .unwrap();
    let state = search(&mut app, ">Alt+S");
    assert!(matches!(state.rows[0].action, Action::Shortcut(_)));
    app.run_palette_row(state, 0);
    assert!(matches!(&app.mode, crate::modes::Mode::Palette(st) if st.text() == "@"));
    app.keymap
        .merge_toml("[[bind]]\nkey='alt+s'\ncommand='pane.key'")
        .unwrap();
    assert!(search(&mut app, "alt+s")
        .rows
        .iter()
        .all(|row| !matches!(row.action, Action::Shortcut(_))));
}

#[test]
fn matching_file_keeps_priority_over_command_setting_and_shortcut() {
    let mut app = App::new_default();
    for name in ["sync.now", "sync.calendar", "Alt+S"] {
        app.palette_recent = Some(vec![Recent::File(name.into())]);
        let state = search(&mut app, name);
        assert_eq!(state.rows[0].action, Action::File(name.into()));
    }
}

#[test]
fn a_late_file_listing_keeps_the_chosen_setting_and_shows_recent_actions_once() {
    let mut app = App::new_default();
    app.palette_recent = Some(vec![Recent::Command {
        id: "sync.now".into(),
        line: String::new(),
    }]);
    app.palette_files = Some(FileListing::loading(|| vec!["sync.rs".into()]));
    let mut state = search(&mut app, "sync");
    let chosen = Action::Setting("sync.todo".into());
    state.selected = state
        .rows
        .iter()
        .position(|row| row.action == chosen)
        .unwrap();
    state.arrowed = true;
    let before = state.selected;
    app.mode = crate::modes::Mode::Palette(state);
    let start = std::time::Instant::now();
    while !app.poll_palette() {
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        std::thread::yield_now();
    }
    let crate::modes::Mode::Palette(state) = &app.mode else {
        panic!("palette closed")
    };
    assert_eq!(state.selected, before + 1);
    assert_eq!(state.rows[state.selected].action, chosen);
    assert_eq!(
        state
            .rows
            .iter()
            .filter(|row| matches!(&row.action, Action::Command {id,..} if id == "sync.now"))
            .count(),
        1
    );
}

#[test]
fn advanced_commands_stay_hidden_in_search_and_custom_shortcuts_until_enabled() {
    let mut app = App::new_default();
    for (id, query, config) in [
        ("remote.usb", "usb", "[advanced]\nusb_mapping=true"),
        ("drive.quark", "quark", "[addons.quark]\nenabled=true"),
    ] {
        app.execute("addons.configure", vec![String::new()])
            .unwrap();
        app.keymap
            .merge_toml(&format!("[[bind]]\nkey='alt+s'\ncommand='{id}'"))
            .unwrap();
        let results = search(&mut app, query);
        assert!(!results
            .rows
            .iter()
            .any(|row| matches!(&row.action,Action::Command{id: name,..} if name==id)));
        // A disabled bundled plugin can still be found and enabled in Settings.
        assert_eq!(
            results
                .rows
                .iter()
                .any(|row| matches!(&row.action,Action::Setting(path) if path.contains(query))),
            query == "quark"
        );
        for (text, expected) in [("", false), (config, true), ("", false)] {
            app.execute("addons.configure", vec![text.into()]).unwrap();
            assert_eq!(
                search(&mut app, "alt+s")
                    .rows
                    .iter()
                    .any(|row| matches!(row.action, Action::Shortcut(_))),
                expected
            );
        }
    }
}
