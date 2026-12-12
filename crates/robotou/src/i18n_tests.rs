//! Every piece of robotou's chrome has a Chinese and a Japanese translation: command titles,
//! hints, menus, mode names and keys, and every literal the code passes to `tr`/`trf`/`t!`.

use std::collections::BTreeSet;
use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::i18n::{catalog, with_lang, Lang};
use robotou_core::PaneKind;
use serde_json::Value;

use crate::app::App;
use crate::modes::{HostPickerState, Mode};

const KINDS: [PaneKind; 17] = [
    PaneKind::Editor,
    PaneKind::Files,
    PaneKind::Git,
    PaneKind::Terminal,
    PaneKind::Agent,
    PaneKind::Problems,
    PaneKind::Usages,
    PaneKind::Replace,
    PaneKind::Browser,
    PaneKind::Sql,
    PaneKind::Settings,
    PaneKind::Debug,
    PaneKind::Sessions,
    PaneKind::Otp,
    PaneKind::Mail,
    PaneKind::SqlPanel,
    PaneKind::MailPanel,
];

/// Whether `text` is a word to translate rather than a key, a name or a symbol.
fn is_text(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_lowercase())
}

/// The chrome text robotou shows, as the code writes it.
fn chrome() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    // Mode names are capitals ("WORK"), which `is_text` would leave out.
    let mut labels = Vec::new();
    let mut add = |text: &str| {
        if is_text(text) {
            out.insert(text.to_string());
        }
    };
    let mut app = App::new_default();
    for spec in app.palette_items("") {
        add(&spec.title);
    }
    for kind in &KINDS {
        let pane = crate::panes::make_pane(kind, &Value::Null);
        for spec in pane.commands() {
            add(&spec.title);
        }
        for (key, label) in pane.hints() {
            add(&label);
            if crate::hintbar::is_key_word(&key) {
                add(&key);
            }
        }
        for item in pane.menu().into_iter().chain(pane.context_menu()) {
            add(&item.label);
        }
        for tool in pane.toolbar() {
            add(&tool.tip);
        }
        add(&pane.esc_hint());
    }
    // The boxes' names, the history's too though the top row does not show it.
    for launcher in crate::app::Launcher::ALL
        .into_iter()
        .chain([crate::app::Launcher::History])
    {
        if let crate::app::Launcher::Addon(alias) = launcher {
            if crate::addons::launcher_for_alias(alias).is_none() {
                continue;
            }
        }
        add(launcher.word());
    }
    for scope in [
        crate::palette::Scope::Everything,
        crate::palette::Scope::Commands,
        crate::palette::Scope::Line,
        crate::palette::Scope::Help,
        crate::palette::Scope::Symbols,
    ] {
        add(scope.title());
    }
    for (_, _, what) in crate::palette::SETTINGS {
        add(what);
    }
    // Add-on descriptors are localization source keys even when a contribution is not currently
    // rendered by a particular surface.
    for descriptor in crate::addons::descriptors() {
        add(descriptor.title);
        for launcher in descriptor.launchers {
            add(launcher.title);
            add(launcher.description);
        }
        for settings in descriptor.settings {
            add(settings.title);
        }
    }
    for text in crate::panes::settings::form::chrome() {
        add(text);
    }
    for text in crate::menubar::chrome(&crate::app::App::new_default()) {
        add(text);
    }
    for group in [
        crate::palette::Group::Recent,
        crate::palette::Group::Files,
        crate::palette::Group::Commands,
        crate::palette::Group::Settings,
        crate::palette::Group::Values,
    ] {
        add(group.heading());
    }
    let mut modes = vec![
        Mode::Normal,
        Mode::Palette(crate::palette::PaletteState::default()),
        Mode::HostPicker(HostPickerState::default()),
        Mode::HostPicker(HostPickerState {
            open_workspace: true,
            ..HostPickerState::default()
        }),
        Mode::Ports(crate::ports::PortsState::default()),
        Mode::Ports(crate::ports::PortsState::choosing(
            robotou_remote::forward::ForwardRule::parse("8080").unwrap(),
        )),
        Mode::Password(crate::ssh_password::PasswordState::new(
            "dev",
            robotou_remote::Wanted {
                who: "deb@dev".into(),
                ..Default::default()
            },
        )),
        Mode::HostKey(crate::ssh_password::HostKeyState::new(
            "dev",
            robotou_remote::NewKey {
                host: "dev".into(),
                kind: "ED25519".into(),
                fingerprint: "SHA256:x".into(),
            },
        )),
    ];
    modes.push(Mode::Confirm(crate::confirm::ConfirmState::new(
        robotou_core::Confirm {
            title: String::new(),
            message: String::new(),
            items: Vec::new(),
            yes: String::new(),
            command: "app.quit".into(),
            args: Vec::new(),
        },
    )));
    modes.push(Mode::Jobs(crate::jobs::JobsState::default()));
    modes.push(Mode::Metrics(
        crate::host_metrics::MetricsCardState::default(),
    ));
    app.open_main_menu((0, 0));
    modes.push(std::mem::take(&mut app.mode));
    app.execute("workspace.pick", Vec::new()).unwrap();
    modes.push(std::mem::take(&mut app.mode));
    for mode in &modes {
        labels.push(mode.label().to_string());
        for (key, label) in mode.keys() {
            add(label);
            if crate::hintbar::is_key_word(key) {
                add(key);
            }
        }
        if let Mode::Context(menu) = mode {
            for item in &menu.items {
                add(&item.label);
            }
        }
    }
    // The hints of the work mode, which the app adds.
    app.mode = Mode::Normal;
    for hint in crate::hintbar::english(&app).0 {
        add(&hint.label);
    }
    for literal in literals() {
        add(&literal);
    }
    // The mail tab's form labels, drawn through `tr` from constants.
    #[cfg(feature = "mail")]
    for text in robotou_mail_addon::tui::texts() {
        add(text);
    }
    out.extend(labels);
    out
}

/// The text literals passed to `tr(`, `trf(` and `t!(` in robotou's sources.
fn literals() -> Vec<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    let mut stack = vec![crates];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if !path.ends_with("target") {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    let mut out = Vec::new();
    for file in files {
        if file
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with("tests.rs"))
        {
            continue;
        }
        // Windows checkouts may have CRLF line endings.
        let text = std::fs::read_to_string(&file)
            .unwrap()
            .replace("\r\n", "\n");
        // Tests pass text of their own.
        let text = text
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default();
        // Examples in comments are not shown.
        let text: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .map(|line| format!("{line}\n"))
            .collect();
        for call in ["tr(", "trf(", "t!("] {
            let mut rest = text.as_str();
            while let Some(at) = rest.find(call) {
                let before = rest[..at].chars().last();
                rest = &rest[at + call.len()..];
                // `tr(` inside another name (`attr(`, `print!(`) is not ours.
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                if let Some(literal) = string_literal(rest.trim_start()) {
                    out.push(literal);
                }
            }
        }
    }
    out
}

/// The Rust string literal `text` starts with, unescaped.
fn string_literal(text: &str) -> Option<String> {
    let mut chars = text.strip_prefix('"')?.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '\n' => {
                    // A line continuation: the next line's leading spaces are skipped.
                    let rest: String = chars.collect();
                    return string_literal(&format!("\"{}", rest.trim_start()))
                        .map(|tail| out + &tail);
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
}

#[test]
fn every_piece_of_chrome_is_translated_into_chinese_and_japanese() {
    let chrome = chrome();
    assert!(chrome.len() > 200, "the chrome was found: {}", chrome.len());
    let mut missing = Vec::new();
    for lang in [Lang::ZhCn, Lang::Ja] {
        for text in &chrome {
            if !catalog(lang).contains_key(text.as_str()) {
                missing.push(format!("{}\t{text:?}", lang.code()));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{} missing:\n{}",
        missing.len(),
        missing.join("\n")
    );
}

#[cfg(feature = "mail")]
#[test]
fn every_web_mail_key_is_translated_with_the_same_placeholders() {
    fn placeholders(text: &str) -> BTreeSet<&str> {
        let mut out = BTreeSet::new();
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            rest = &rest[open + 1..];
            let Some(close) = rest.find('}') else { break };
            out.insert(&rest[..close]);
            rest = &rest[close + 1..];
        }
        out
    }

    let keys = robotou_mail_addon::web::web_i18n::KEYS;
    assert!(
        keys.len() > 150,
        "Web Mail has a substantial restricted dictionary"
    );
    let unique: BTreeSet<&str> = keys.iter().copied().collect();
    assert_eq!(
        unique.len(),
        keys.len(),
        "Web Mail keys must not be duplicated"
    );
    for lang in [Lang::ZhCn, Lang::Ja] {
        let catalog = catalog(lang);
        for key in keys {
            let translated = catalog
                .get(key)
                .unwrap_or_else(|| panic!("{} Web Mail key is missing: {key:?}", lang.code()));
            assert_eq!(
                placeholders(key),
                placeholders(translated),
                "{} placeholders differ for {key:?}",
                lang.code()
            );
        }
    }

    // This sidecar is not scanned by the Rust literal collector above, so independently ensure
    // every literal t('English key') call in the actual shipped HTML belongs to the dictionary.
    let html = include_str!("../../robotou-mail-addon/src/web/app.html");
    for (at, _) in html.match_indices("t('") {
        if at > 0 {
            let previous = html.as_bytes()[at - 1];
            if previous.is_ascii_alphanumeric() || previous == b'_' {
                continue;
            }
        }
        let after = &html[at + 3..];
        let end = after.find('\'').expect("terminated Web translation key");
        let key = &after[..end];
        assert!(
            unique.contains(key),
            "Web Mail key is not exported: {key:?}"
        );
    }
}

#[test]
fn the_screen_is_shown_in_the_chosen_language() {
    let mut app = App::new_default();
    with_lang(Lang::ZhCn, || {
        let screen = crate::tests::screen(&mut app);
        assert!(screen.contains("欢迎使用 robotou"), "{screen}");
        assert!(screen.contains("工作"), "the mode badge: {screen}");
    });
    with_lang(Lang::Ja, || {
        app.execute("palette.open", Vec::new()).unwrap();
        let screen = crate::tests::screen(&mut app);
        assert!(screen.contains("アクション"), "{screen}");
    });
    // Typed command words stay English in every language.
    with_lang(Lang::ZhCn, || {
        app.mode = Mode::Normal;
        app.execute("palette.open", Vec::new()).unwrap();
        for c in "split".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.ws.active_tab().layout.pane_ids().len(), 2);
    });
}

#[test]
fn messages_and_pane_text_are_shown_in_the_chosen_language() {
    let mut app = App::new_default();
    with_lang(Lang::ZhCn, || {
        let err = app.execute("tab.goto", vec!["nope".into()]).unwrap_err();
        assert_eq!(err.to_string(), "没有名为 nope 的标签页");
        // A message from a command line that names no command.
        app.run_cmdline("frobnicate");
        let screen = crate::tests::screen(&mut app);
        assert!(screen.contains("未知的命令：frobnicate"), "{screen}");
    });
    with_lang(Lang::Ja, || {
        let problems = crate::panes::make_pane(&PaneKind::Problems, &Value::Null);
        assert_eq!(problems.title(), "問題（エラー 0 件、警告 0 件）");
    });
    // English stays as the code writes it.
    assert_eq!(
        app.execute("tab.goto", vec!["nope".into()])
            .unwrap_err()
            .to_string(),
        "no tab named nope"
    );
}

#[test]
fn the_pane_crates_speak_the_chosen_language() {
    let gone = robotou_otp::UriError::Migration(robotou_core::t!("no data"));
    with_lang(Lang::ZhCn, || {
        assert_eq!(robotou_otp::UriError::NoSecret.to_string(), "没有密钥");
        assert_eq!(robotou_git::relative_time(0, 7_200), "2 小时前");
    });
    with_lang(Lang::Ja, || {
        assert_eq!(
            robotou_otp::UriError::NoSecret.to_string(),
            "シークレットがありません"
        );
        assert_eq!(robotou_git::relative_time(0, 30), "たった今");
    });
    // A reason made in English stays English inside a translated message.
    with_lang(Lang::ZhCn, || {
        assert_eq!(gone.to_string(), "不是 Google Authenticator 导出：no data");
    });
}
