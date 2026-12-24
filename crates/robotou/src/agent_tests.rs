//! App-level tests of the agent dock: sends with mentions, the `agent.*` commands, and the dock's
//! screen. The agent answers from a scripted fake, and the terminal is detached, so nothing reaches
//! a provider or a shell.

use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_agent::testing::{turn, Fake, Reply};
use robotou_agent::types::{Block, StopReason};
use serde_json::{json, Value};

use crate::app::{App, DockKind, Focus};
use crate::tests::Fixture;
use crate::ui;

fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    app.handle_key(KeyEvent::new(code, mods));
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

/// Renders the app into a `w` by `h` test buffer and returns its text.
fn screen_of(app: &mut App, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test backend");
    terminal.draw(|frame| ui::render(frame, app)).expect("draw");
    format!("{}", terminal.backend())
}

fn screen(app: &mut App) -> String {
    screen_of(app, 100, 30)
}

/// Ticks the app until the agent has no reply running and no tool call waits, for up to ten
/// seconds. The status line says `streaming` or `running tools` while that is the case.
pub(crate) fn wait_idle(app: &mut App) {
    let start = Instant::now();
    loop {
        app.tick();
        let shown = screen(app);
        if !shown.contains("· streaming") && !shown.contains("· running tools") {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the reply did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// An app over `fixture` whose agent answers from `fake`, with the agent dock focused and shown.
fn agent_app(fixture: &Fixture, fake: &Fake) -> App {
    let mut app = App::new_with_agent(&fixture.root(), fake);
    app.ws.active_tab_mut().docks.agent = true;
    app.focus = Focus::Dock(DockKind::Agent);
    app
}

#[test]
fn agent_file_versions_keep_exact_text_and_replace_the_previous_choice() {
    for use_editor in [true, false] {
        let fixture = Fixture::new();
        let fake = Fake::new();
        fake.push(Reply::text(&["done"]));
        let mut app = agent_app(&fixture, &fake);
        let main = fixture.root().join("src/main.rs");
        let unchanged = fixture.root().join("readme.txt");
        std::fs::write(&unchanged, "also included").unwrap();
        type_text(&mut app, "explain these");
        app.open_file(main.clone());
        press(&mut app, KeyCode::End, KeyModifiers::NONE);
        type_text(&mut app, " // editor-only");
        let paths = [main.clone(), unchanged];
        for editor in [!use_editor, use_editor] {
            app.add_paths_to_agent_draft(&paths).unwrap();
            let dialog = screen(&mut app);
            assert!(
                dialog.contains("1 of 2") && dialog.contains("main.rs"),
                "{dialog}"
            );
            press(
                &mut app,
                KeyCode::Char(if editor { 'e' } else { 's' }),
                KeyModifiers::NONE,
            );
            assert!(matches!(app.mode, crate::modes::Mode::Normal));
        }
        assert!(fake.requests().is_empty());
        assert_eq!(std::fs::read_to_string(&main).unwrap(), "fn main() {}\n");
        app.focus = Focus::Center;
        type_text(&mut app, " later-edit");
        assert!(app.current_text(&main).unwrap().contains("later-edit"));
        if use_editor {
            press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
            assert!(std::fs::read_to_string(&main)
                .unwrap()
                .contains("later-edit"));
        }
        app.focus = Focus::Dock(DockKind::Agent);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait_idle(&mut app);
        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        let blocks = &requests[0].messages[0].blocks;
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0], Block::Text("explain these".into()));
        let Block::Text(first) = &blocks[1] else {
            panic!()
        };
        assert_eq!(first.contains("editor-only"), use_editor, "{first}");
        assert!(!first.contains("later-edit"), "{first}");
        assert!(matches!(&blocks[2], Block::Text(t) if t.contains("also included")));
    }
}

#[test]
fn agent_file_versions_refuse_large_text_and_stale_batches() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let big = fixture.root().join("big.txt");
    std::fs::write(&big, "x".repeat(crate::mentions::MAX_FILE_BYTES as usize)).unwrap();
    let main = fixture.root().join("src/main.rs");
    app.open_file(big.clone());
    type_text(&mut app, "extra");
    let paths = [main.clone(), big];
    app.add_paths_to_agent_draft(&paths).unwrap();
    screen(&mut app);
    press(&mut app, KeyCode::Char('e'), KeyModifiers::NONE);
    assert!(matches!(app.focus, Focus::Center));
    assert!(screen(&mut app).contains("200 KB"));
    app.add_paths_to_agent_draft(&paths).unwrap();
    std::fs::write(&main, "changed outside").unwrap();
    press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
    assert!(matches!(app.focus, Focus::Center));
    let (message, _) = app.status.as_ref().unwrap();
    assert_eq!(
        message,
        "Files or chat changed. Review the selection again."
    );
    assert!(screen_of(&mut app, 160, 30).contains("Files or chat changed"));
    assert!(fake.requests().is_empty());
}

#[test]
fn agent_draft_diff_respects_selection_and_never_sends_on_add() {
    for selected in [true, false] {
        let fixture = Fixture::new();
        let fake = Fake::new();
        fake.push(Reply::text(&["ok"]));
        let mut app = agent_app(&fixture, &fake);
        type_text(&mut app, "review this");
        let text = "+changed line\n-kept outside the selection\n";
        app.show_in_editor(
            "editor.open_scratch",
            vec!["diff: app.rs".into(), "diff".into(), text.into()],
        );
        if selected {
            press(&mut app, KeyCode::End, KeyModifiers::SHIFT);
        }
        let id = app.focused_id();
        let selection = app.panes[&id].selection_text();
        assert_eq!(selection.as_deref(), selected.then_some("+changed line"));
        let menu = app.panes[&id].context_menu();
        assert!(menu
            .iter()
            .any(|item| item.command.as_str() == "agent.add_diff"));
        assert!(!menu
            .iter()
            .any(|item| item.command.as_str() == "editor.cut"));
        for _ in 0..2 {
            app.focus_pane(id);
            press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
            assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
        }
        assert_eq!(app.panes[&id].selection_text(), selection);
        assert!(fake.requests().is_empty());
        assert!(screen_of(&mut app, 150, 40).contains("@diff app.rs"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait_idle(&mut app);
        let requests = fake.requests();
        let blocks = &requests[0].messages[0].blocks;
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], Block::Text("review this".into()));
        let Block::Text(body) = &blocks[1] else {
            panic!()
        };
        assert!(
            body.contains("@diff app.rs") && body.contains("+changed line"),
            "{body}"
        );
        assert_eq!(body.contains("kept outside"), !selected);
    }
}

#[test]
fn agent_draft_diff_size_limit_does_not_prevent_a_small_quote_or_editable_patch_input() {
    let fixture = Fixture::new();
    let mut app = App::new_with_root(&fixture.root());
    let path = fixture.root().join("editable.diff");
    std::fs::write(&path, "patch").unwrap();
    app.open_file(path.clone());
    type_text(&mut app, "a");
    assert_eq!(app.current_text(&path).as_deref(), Some("apatch"));
    assert!(!app.command_visible("agent.add_diff"));
    let huge = format!("+first\n{}", "-next\n".repeat(35000));
    app.show_in_editor(
        "editor.open_scratch",
        vec!["full".into(), "diff".into(), huge],
    );
    assert!(app.execute("agent.add_diff", vec![]).is_err());
    press(&mut app, KeyCode::End, KeyModifiers::SHIFT);
    app.execute("agent.add_diff", vec![]).unwrap();
    app.execute("agent.preview_last_reference", vec![]).unwrap();
    let editor = app
        .active_diff_editor()
        .expect("quoted diff retains syntax highlighting");
    assert_eq!(editor.diff_for_agent(20).unwrap().1, "+first");
}

#[test]
fn agent_draft_image_preview_is_local_and_sends_metadata_only() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(Reply::text(&["ok"]));
    let mut app = agent_app(&fixture, &fake);
    let path = fixture.root().join("图 片.png");
    let bytes = robotou_server::pixels::png(&image::RgbImage::new(17, 9)).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    app.add_paths_to_agent_draft(std::slice::from_ref(&path))
        .unwrap();
    app.execute("agent.preview_last_reference", vec![]).unwrap();
    assert!(app.inline_image.is_some());
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.inline_image.is_none() && fake.requests().is_empty());
    type_text(&mut app, "inspect");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let requests = fake.requests();
    let blocks = &requests[0].messages[0].blocks;
    assert_eq!(blocks.len(), 2);
    let Block::Text(body) = &blocks[1] else {
        panic!()
    };
    assert!(
        body.contains("Image metadata only") && body.contains("17×9"),
        "{body}"
    );
    assert!(!body.contains("base64") && !body.contains("iVBOR"));
    app.add_paths_to_agent_draft(std::slice::from_ref(&path))
        .unwrap();
    std::fs::write(path, "changed").unwrap();
    app.execute("agent.preview_last_reference", vec![]).unwrap();
    assert!(app.inline_image.is_none());
    assert!(app.status.as_ref().unwrap().0.contains("Image changed"));
}

#[test]
fn a_file_mention_is_sent_as_an_attachment_and_shown_as_a_chip() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(Reply::text(&["It prints hello."]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "explain @file src/main.rs");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);

    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    let message = &requests[0].messages[0];
    assert_eq!(
        message.blocks[0],
        Block::Text("explain @file src/main.rs".into())
    );
    match &message.blocks[1] {
        Block::Text(text) => {
            assert!(
                text.starts_with("<attachment name=\"@file src/main.rs\">"),
                "{text}"
            );
            assert!(text.contains("fn main() {}"), "{text}");
        }
        other => panic!("expected the attachment text, got {other:?}"),
    }
    let shown = screen(&mut app);
    assert!(shown.contains("[@file src/main.rs · 1 line]"), "{shown}");
    assert!(shown.contains("It prints hello."), "{shown}");
}

#[test]
fn a_terminal_mention_carries_the_terminal_output() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(Reply::text(&["ok"]));
    let mut app = agent_app(&fixture, &fake);
    // The detached terminal echoes what it is sent, so its screen shows the command.
    app.run_command("term.run", vec!["echo robotou-mention".into()]);
    app.focus = Focus::Dock(DockKind::Agent);
    type_text(&mut app, "what happened @terminal");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);

    let requests = fake.requests();
    let attached = match &requests[0].messages[0].blocks[1] {
        Block::Text(text) => text.clone(),
        other => panic!("expected the attachment, got {other:?}"),
    };
    assert!(
        attached.starts_with("<attachment name=\"@terminal\">"),
        "{attached}"
    );
    assert!(attached.contains("echo robotou-mention"), "{attached}");
    assert!(
        screen(&mut app).contains("[@terminal · "),
        "the chip is shown"
    );
}

#[test]
fn a_mention_that_cannot_be_read_sends_nothing_and_says_why() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "look @file missing.rs");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(fake.requests().is_empty());
    let (message, _) = app.status.clone().expect("a status message");
    assert!(message.contains("cannot read missing.rs"), "{message}");
    // The text stays in the box so it can be fixed.
    assert!(screen(&mut app).contains("look @file missing.rs"));
}

#[test]
fn ask_shows_the_dock_and_sends_to_the_current_chat() {
    let fake = Fake::new();
    fake.push(Reply::text(&["hi there"]));
    let fixture = Fixture::new();
    let mut app = App::new_with_agent(&fixture.root(), &fake);
    app.ws.active_tab_mut().docks.agent = false;
    app.run_command("agent.ask", vec!["hello".into(), "agent".into()]);
    assert!(app.ws.active_tab().docks.agent, "ask shows the dock");
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    wait_idle(&mut app);
    assert_eq!(
        fake.requests()[0].messages[0].blocks,
        vec![Block::Text("hello agent".into())]
    );
    assert!(screen(&mut app).contains("hi there"));
}

#[test]
fn agent_new_from_elsewhere_shows_the_dock_with_the_new_chat_focused() {
    let fake = Fake::new();
    let fixture = Fixture::new();
    let mut app = App::new_with_agent(&fixture.root(), &fake);
    app.ws.active_tab_mut().docks.agent = false;
    app.focus = Focus::Center;
    app.run_command("agent.new_chat", Vec::new());
    assert!(app.ws.active_tab().docks.agent, "shown");
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    assert!(screen(&mut app).contains("chat 2"), "{}", screen(&mut app));
}

#[test]
fn provider_and_model_commands_change_the_model_row_from_anywhere() {
    let fake = Fake::new();
    let fixture = Fixture::new();
    let mut app = App::new_with_agent(&fixture.root(), &fake);
    app.ws.active_tab_mut().docks.agent = true;
    // Focus is on the editor, not the agent: the commands still reach the agent.
    app.focus = Focus::Center;
    app.run_command("agent.provider", vec!["openai".into()]);
    app.run_command("agent.model", vec!["gpt-5".into()]);
    app.run_command("agent.effort", vec!["high".into()]);
    let shown = screen(&mut app);
    assert!(shown.contains("openai · gpt-5 · effort high"), "{shown}");
    app.run_command("agent.effort", vec!["turbo".into()]);
    let (message, _) = app.status.clone().expect("a status message");
    assert!(message.contains("effort must be one of"), "{message}");
}

#[test]
fn agent_model_picker_switches_the_provider_and_accepts_a_custom_model() {
    use crate::modes::Mode;
    let fake = Fake::new();
    let fixture = Fixture::new();
    let mut app = agent_app(&fixture, &fake);
    app.execute("agent.choose_model", vec![]).unwrap();
    assert!(matches!(app.mode, Mode::Palette(_)));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.shell_pane().unwrap().chats()[0].provider, "claude");
    app.execute("agent.choose_model", vec![]).unwrap();
    let Mode::Palette(state) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        panic!()
    };
    let index = state
        .rows
        .iter()
        .position(|row| row.label == "gpt-4.1 · openai")
        .unwrap();
    app.click_palette_row(state, index, false, KeyModifiers::NONE);
    assert_eq!(app.shell_pane().unwrap().chats()[0].provider, "openai");
    app.execute("agent.choose_model", vec![]).unwrap();
    type_text(&mut app, "gpt-4");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let chat = &app.shell_pane().unwrap().chats()[0];
    assert_eq!(chat.provider, "openai");
    assert_eq!(chat.model, "gpt-4");
    assert!(fake.requests().is_empty());
    fake.push(Reply::text(&["ok"]));
    app.execute("agent.ask", vec!["hi".into()]).unwrap();
    wait_idle(&mut app);
    assert_eq!(fake.requests()[0].model, "gpt-4");
}

#[test]
fn agent_commands_are_registered_with_their_names() {
    let app = App::new_default();
    for slash in [
        "ask",
        "agent new",
        "agent provider",
        "agent model",
        "agent effort",
    ] {
        assert!(
            app.registry
                .list()
                .iter()
                .any(|spec| spec.slash.as_deref() == Some(slash)),
            "`{slash}` is a registered command"
        );
    }
}

#[test]
fn the_agent_menu_uses_shared_tab_shortcuts() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let app = agent_app(&fixture, &fake);
    let menu = app.panes[&app.focused_id()].menu();
    let entries: Vec<_> = menu
        .iter()
        .map(|item| (item.key.as_str(), item.command.as_str()))
        .collect();
    assert!(entries.contains(&("", "settings.agent")));
    assert!(entries.contains(&("", "agent.log")));
    assert!(entries.contains(&("", "agent.history")));
    assert!(entries.contains(&("", "agent.auto")));
    assert!(entries.contains(&("", "agent.full")));
    for (key, command) in entries {
        if !matches!(
            command,
            "settings.agent"
                | "agent.log"
                | "agent.history"
                | "agent.auto"
                | "agent.full"
                | "agent.copy_chat"
        ) {
            assert!(
                matches!(key, "Alt+T" | "Alt+W" | "b" | "y"),
                "unexpected agent menu key {key}"
            );
        }
    }
}

#[test]
fn the_agent_dock_screen() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(Reply::text(&[
        "# robotou\n\nA **terminal** workspace with an `agent` dock.\n\n- editor\n- terminal",
    ]));
    let mut app = agent_app(&fixture, &fake);
    // Waiting for the reply ticks the app, which also samples this machine's metrics into the
    // status line: the snapshot is of the dock, not of how fast that sample came.
    app.apply_status_metrics_config(crate::host_metrics::StatusMetricsConfig {
        enabled: false,
        ..Default::default()
    });
    type_text(&mut app, "What is robotou?");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    // Verify the notification then dismiss it to inspect the unobstructed chat title.
    assert_eq!(app.notices.active.front().unwrap().module, "Agent");
    assert!(screen(&mut app).contains("Agent replied in chat 1"));
    app.run_command("messages.dismiss", vec![]);
    let name = if cfg!(feature = "mail") {
        "the_agent_dock_screen"
    } else {
        "the_agent_dock_screen_no_mail"
    };
    insta::assert_snapshot!(name, screen(&mut app));
}

#[test]
fn alt_t_and_alt_w_make_and_close_chats_while_the_agent_has_focus() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let alt = |app: &mut App, code: KeyCode| {
        app.handle_key(KeyEvent::new(code, KeyModifiers::ALT));
    };
    alt(&mut app, KeyCode::Char('t'));
    let shown = screen(&mut app);
    assert!(shown.contains("chat 2"), "a second chat tab:\n{shown}");
    alt(&mut app, KeyCode::Char('w'));
    let shown = screen(&mut app);
    assert!(
        !shown.contains("chat 2"),
        "the second chat is closed:\n{shown}"
    );
    assert!(
        shown.contains("chat 1 ×"),
        "the first chat is active again:\n{shown}"
    );
}

#[test]
fn esc_with_text_in_the_input_clears_it() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(app.mode, crate::modes::Mode::Normal),
        "Esc opens nothing"
    );
    type_text(&mut app, "draft");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(app.mode, crate::modes::Mode::Normal));
    assert!(!screen(&mut app).contains("draft"), "Esc cleared the draft");
}

#[test]
fn selection_mention_takes_the_text_selected_in_the_last_editor() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(Reply::text(&["noted"]));
    let mut app = agent_app(&fixture, &fake);
    app.open_file(fixture.root().join("src").join("main.rs"));
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.focus = Focus::Dock(DockKind::Agent);
    type_text(&mut app, "review @selection");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let block = match &fake.requests()[0].messages[0].blocks[1] {
        Block::Text(text) => text.clone(),
        other => panic!("expected the selection, got {other:?}"),
    };
    assert!(block.contains("fn main() {}"), "{block}");
    assert!(screen(&mut app).contains("[@selection · 1 line]"));
}

/// Ticks the app until `text` is on screen, for up to ten seconds.
pub(crate) fn wait_for_text(app: &mut App, text: &str) -> String {
    let start = Instant::now();
    loop {
        app.tick();
        let shown = screen(app);
        if shown.contains(text) {
            return shown;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "never shown: {text}\n{shown}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A reply that asks for the given tool calls, `(id, tool, input)`.
pub(crate) fn tool_reply(calls: Vec<(&str, &str, Value)>) -> Reply {
    let raw = Value::Array(
        calls
            .iter()
            .map(|(id, name, input)| json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            .collect(),
    );
    let blocks = calls
        .iter()
        .map(|(id, name, input)| Block::ToolUse {
            id: (*id).into(),
            name: (*name).into(),
            input: input.clone(),
        })
        .collect();
    Reply::turn(turn(blocks, StopReason::ToolUse, Some(raw)))
}

/// The text of a tool result the model got in request `index`.
pub(crate) fn result_text(fake: &Fake, index: usize) -> Vec<(bool, String)> {
    fake.requests()[index]
        .messages
        .last()
        .unwrap()
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::ToolResult {
                content, is_error, ..
            } => Some((*is_error, content.clone())),
            _ => None,
        })
        .collect()
}

fn propose_batch(fixture: &Fixture, fake: &Fake) -> App {
    fake.push(tool_reply(vec![
        (
            "one",
            "edit_file",
            json!({"path":"src/main.rs", "old_text":"fn main() {}", "new_text":"fn changed() {}"}),
        ),
        (
            "two",
            "write_file",
            json!({"path":"skip.txt","content":"excluded"}),
        ),
        (
            "three",
            "write_file",
            json!({"path":"third.txt","content":"third"}),
        ),
    ]));
    fake.push(Reply::text(&["finished"]));
    let mut app = agent_app(fixture, fake);
    type_text(&mut app, "batch");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let shown = wait_for_text(&mut app, "Review choices");
    assert_eq!(app.panes[&app.docks.agent].esc_hint(), "Individual cards");
    assert!(
        shown.contains("Apply 0") && !shown.contains("Approve all"),
        "{shown}"
    );
    app
}

#[test]
fn agent_review_full_diff_includes_the_tail_without_resolving_or_sending() {
    for batch in [false, true] {
        let fixture = Fixture::new();
        let fake = Fake::new();
        let content = format!("{}final line\n", "long line\n".repeat(85));
        let mut calls = vec![(
            "write",
            "write_file",
            json!({"path":"long.txt","content":content}),
        )];
        if batch {
            calls.push((
                "second",
                "write_file",
                json!({"path":"other.txt","content":"other file"}),
            ));
        }
        fake.push(tool_reply(calls));
        fake.push(Reply::text(&["finished"]));
        let mut app = agent_app(&fixture, &fake);
        type_text(&mut app, "long diff");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait_for_text(&mut app, "more lines");
        assert!(app.panes[&app.docks.agent]
            .context_menu()
            .iter()
            .any(|m| m.command.as_str() == "agent.review_diff"));
        if batch {
            press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
        let editor = app.active_diff_editor().expect("read-only proposal");
        let (_, body) = editor.diff_for_agent(8192).unwrap();
        assert!(body.contains("+final line"), "{body}");
        assert_eq!(fake.requests().len(), 1);
        assert!(!fixture.root().join("long.txt").exists());
        app.focus = Focus::Dock(DockKind::Agent);
        if batch {
            assert!(screen(&mut app).contains("Apply 1 · Reject 1"));
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        if batch {
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        }
        wait_idle(&mut app);
        assert!(result_text(&fake, 1).iter().all(|r| r.0));
    }
}

#[test]
fn agent_batch_review_marks_undo_preview_confirm_and_results_in_request_order() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let fake = Fake::new();
    let mut app = propose_batch(&fixture, &fake);
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert!(screen(&mut app).contains("+excluded"));
    press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    let _ = screen_of(&mut app, 1, 1);
    for _ in 0..2 {
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let shown = screen_of(&mut app, 140, 32);
        assert_eq!(app.panes[&app.docks.agent].esc_hint(), "Back");
        assert!(
            shown.contains("Apply 2 · Reject 1") && shown.contains("Reject skip.txt"),
            "{shown}"
        );
    }
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(screen(&mut app).contains("+third"));
    assert_eq!(fake.requests().len(), 1);
    assert!(!root.join("third.txt").exists());
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    wait_idle(&mut app);
    assert_eq!(
        std::fs::read_to_string(root.join("src/main.rs"))
            .unwrap()
            .trim(),
        "fn changed() {}"
    );
    assert!(!root.join("skip.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("third.txt")).unwrap(),
        "third"
    );
    assert_eq!(fake.requests().len(), 2);
    assert_eq!(
        result_text(&fake, 1)
            .iter()
            .map(|r| r.0)
            .collect::<Vec<_>>(),
        [false, true, false]
    );
    let blocks = fake.requests()[1].messages.last().unwrap().blocks.clone();
    for (block, id) in blocks.iter().zip(["one", "two", "three"]) {
        assert!(matches!(block, Block::ToolResult {tool_use_id,..} if tool_use_id == id));
    }
    app.open_file(root.join("src/main.rs"));
    press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(app
        .current_text(&root.join("src/main.rs"))
        .unwrap()
        .contains("fn main() {}"));
    assert_eq!(
        std::fs::read_to_string(root.join("third.txt")).unwrap(),
        "third"
    );
}

#[test]
fn agent_batch_review_rechecks_each_version_and_keeps_independent_successes() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = propose_batch(&fixture, &fake);
    for _ in 0..3 {
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    }
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let path = fixture.root().join("skip.txt");
    std::fs::write(&path, "external change").unwrap();
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    wait_idle(&mut app);
    let results = result_text(&fake, 1);
    assert!(!results[0].0 && results[1].0 && !results[2].0);
    assert!(results[1].1.contains("fresh review"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "external change");
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("third.txt")).unwrap(),
        "third"
    );
}

#[test]
fn agent_batch_review_is_chat_local_and_held_shortcuts_cannot_commit() {
    use ratatui::crossterm::event::KeyEventKind;
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = propose_batch(&fixture, &fake);
    app.execute("agent.batch_toggle", vec![]).unwrap();
    app.execute("agent.batch_review", vec![]).unwrap();
    assert!(screen(&mut app).contains("Apply 1 · Reject 2"));
    app.execute("agent.new_chat", vec![]).unwrap();
    assert!(!screen(&mut app).contains("Confirm decisions"));
    app.execute("subtab.prev", vec![]).unwrap();
    assert!(screen(&mut app).contains("Apply 1 · Reject 2"));
    app.handle_key(KeyEvent::new_with_kind(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    ));
    assert_eq!(fake.requests().len(), 1);
    assert!(screen(&mut app).contains("Confirm decisions"));
    let saved = app.panes[&app.docks.agent].save_state();
    for item in saved["chats"][0]["view"].as_array().unwrap() {
        assert!(!item.to_string().contains("Pending"));
    }
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    wait_idle(&mut app);
    assert_eq!(
        result_text(&fake, 1)
            .iter()
            .map(|r| r.0)
            .collect::<Vec<_>>(),
        [false, true, true]
    );
}

#[test]
fn agent_batch_review_rejects_all_only_after_explicit_confirmation() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = propose_batch(&fixture, &fake);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    wait_idle(&mut app);
    let results = result_text(&fake, 1);
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|r| r.0));
    assert!(!fixture.root().join("third.txt").exists());
}

#[test]
fn agent_batch_review_escape_restores_original_cards_and_repeated_paths_stay_individual() {
    for same in [false, true] {
        let fixture = Fixture::new();
        let fake = Fake::new();
        let mut app = if same {
            fake.push(tool_reply(vec![
                ("a", "write_file", json!({"path":"same.txt","content":"A"})),
                ("b", "write_file", json!({"path":"same.txt","content":"B"})),
            ]));
            fake.push(Reply::text(&["finished"]));
            let mut app = agent_app(&fixture, &fake);
            type_text(&mut app, "same");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            app
        } else {
            let mut app = propose_batch(&fixture, &fake);
            press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            app
        };
        wait_for_text(&mut app, "[Approve all]");
        assert_eq!(fake.requests().len(), 1);
        for _ in 0..if same { 2 } else { 3 } {
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        }
        wait_idle(&mut app);
        assert!(result_text(&fake, 1).iter().all(|r| r.0));
        assert!(!fixture.root().join("same.txt").exists());
    }
}

#[test]
fn enter_on_an_edit_card_writes_the_file_through_the_editor_and_undo_reverts_it() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let new_text = "fn main() {\n    println!(\"hi\");\n}\n";
    fake.push(tool_reply(vec![(
        "t1",
        "edit_file",
        json!({"path": "src/main.rs", "old_text": "fn main() {}", "new_text": "fn main() {\n    println!(\"hi\");\n}"}),
    )]));
    fake.push(Reply::text(&["done"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "change main");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let card = wait_for_text(&mut app, "[Approve all]");
    assert!(
        card.contains("-fn main() {}"),
        "the diff shows the removed line:\n{card}"
    );
    assert!(card.contains("+    println!"), "and the added one:\n{card}");

    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let on_disk = std::fs::read_to_string(fixture.root().join("src").join("main.rs")).unwrap();
    assert_eq!(on_disk, new_text);
    let results = result_text(&fake, 1);
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "not an error");
    assert!(
        results[0].1.starts_with("edited src/main.rs"),
        "{}",
        results[0].1
    );
    assert!(
        results[0].1.contains("println"),
        "the snippet shows the change: {}",
        results[0].1
    );
    let shown = screen(&mut app);
    assert!(
        shown.contains("✓ edit_file src/main.rs (approved)"),
        "{shown}"
    );

    // One undo step in the editor puts the original text back on screen.
    app.focus = Focus::Center;
    assert!(
        screen(&mut app).contains("println"),
        "the editor shows the change"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    let undone = screen(&mut app);
    assert!(
        !undone.contains("println"),
        "one undo removes the whole change:\n{undone}"
    );
    assert!(undone.contains("fn main() {}"), "{undone}");
}

#[test]
fn esc_on_an_edit_card_rejects_it_and_the_file_stays_as_it_was() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![(
        "t1",
        "edit_file",
        json!({"path": "src/main.rs", "old_text": "fn main() {}", "new_text": "fn main() { 1; }"}),
    )]));
    fake.push(Reply::text(&["understood"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "change main");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for_text(&mut app, "[Approve all]");
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    wait_idle(&mut app);
    let on_disk = std::fs::read_to_string(fixture.root().join("src").join("main.rs")).unwrap();
    assert_eq!(on_disk, "fn main() {}\n", "the file is unchanged");
    let results = result_text(&fake, 1);
    assert_eq!(
        results,
        vec![(true, "the user rejected this call".to_string())]
    );
    assert!(screen(&mut app).contains("✗ edit_file src/main.rs (rejected)"));
}

#[test]
fn a_approves_the_tool_and_the_next_edit_runs_without_a_card() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![(
        "t1",
        "edit_file",
        json!({"path": "src/main.rs", "old_text": "fn main() {}", "new_text": "fn main() { 1; }"}),
    )]));
    fake.push(tool_reply(vec![(
        "t2",
        "edit_file",
        json!({"path": "README.md", "old_text": "# project", "new_text": "# robotou"}),
    )]));
    fake.push(Reply::text(&["both done"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "two edits");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for_text(&mut app, "[Approve all]");
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    wait_idle(&mut app);
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("src").join("main.rs")).unwrap(),
        "fn main() { 1; }\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("README.md")).unwrap(),
        "# robotou\n"
    );
    assert!(
        !screen(&mut app).contains("[Approve all]"),
        "no card is left open"
    );
    let log = agent_log(&mut app);
    assert!(log.contains("approved-all"), "{log}");
}

/// Opens the action log of the agent's active chat (`agent log`) and returns the screen.
fn agent_log(app: &mut App) -> String {
    app.run_cmdline("agent log");
    screen(app)
}

#[test]
fn write_file_creates_a_new_file_through_the_editor() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![(
        "t1",
        "write_file",
        json!({"path": "notes/todo.md", "content": "one\ntwo\n"}),
    )]));
    fake.push(Reply::text(&["written"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "make notes");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for_text(&mut app, "[Approve all]");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let path = fixture.root().join("notes").join("todo.md");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    assert_eq!(
        result_text(&fake, 1),
        vec![(false, "wrote 2 lines to notes/todo.md".to_string())]
    );
}

#[cfg(unix)]
#[test]
fn local_command_recovers_a_missing_handle_before_approval_without_running() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    assert!(app.local_link.is_none());
    fake.push(tool_reply(vec![(
        "run",
        "run_command",
        json!({"command":"echo must-not-run > marker"}),
    )]));
    fake.push(Reply::text(&["cancelled"]));
    app.execute("agent.ask", vec!["check".into()]).unwrap();
    let card = wait_for_text(&mut app, "[Run once]");
    assert!(card.contains("Local") && !card.contains("This action only"));
    assert_eq!(app.local_link.as_ref().unwrap().generation(), 0);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    wait_idle(&mut app);
    assert!(!fixture.root().join("marker").exists());
    assert_eq!(app.local_link.as_ref().unwrap().generation(), 0);
}

#[test]
fn command_review_checks_the_workspace_and_exact_arguments() {
    use robotou_core::pane::AgentFileReview as Review;
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    let input = json!({"command":"echo first\necho second", "timeout_secs":0});
    let (lines, review) = app.agent_preview("run_command", &input);
    assert!(matches!(review, Some(Review::Command(_))));
    app.local_link.as_ref().unwrap().client().unwrap();
    assert_eq!(app.agent_preview("run_command", &input).1, review);
    assert!(lines[1].contains(&app.files_root().to_string_lossy().to_string()));
    assert_eq!(
        lines[2..],
        ["Timeout · 1s", "$ echo first", "│ echo second"]
    );
    for other in [
        json!({"command":"echo first", "timeout_secs":0}),
        json!({"command":"echo first\necho second", "timeout_secs":900}),
    ] {
        let (lines, stamp) = app.agent_preview("run_command", &other);
        assert_ne!(review, stamp);
        assert_eq!(
            lines[2],
            if other["timeout_secs"] == 0 {
                "Timeout · 1s"
            } else {
                "Timeout · 600s"
            }
        );
    }
    let marker = fixture.root().join("should-not-run");
    fake.push(tool_reply(vec![(
        "run",
        "run_command",
        json!({"command":"echo unexpected > should-not-run"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    type_text(&mut app, "check");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for_text(&mut app, "[Run once]");
    app.workspace_generation += 1;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    assert!(!marker.exists());
    assert!(result_text(&fake, 1)[0].1.contains("fresh review"));
}

#[cfg(unix)]
#[test]
fn run_command_captures_output_and_the_exit_code() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![(
        "t1",
        "run_command",
        json!({"command": "echo agent-says-hi; exit 2"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    let mut app = agent_app(&fixture, &fake);
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    type_text(&mut app, "run it");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let card = wait_for_text(&mut app, "[Run once]");
    assert!(!card.contains("[Approve all]"));
    assert!(
        card.contains("$ echo agent-says-hi; exit 2"),
        "the exact command is shown:\n{card}"
    );
    assert!(card.contains("Timeout · 60s"), "{card}");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let results = result_text(&fake, 1);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].1.starts_with("exit code 2\n"),
        "{:?}",
        results[0]
    );
    assert!(results[0].1.contains("agent-says-hi"), "{:?}", results[0]);
}

#[test]
fn a_read_file_call_sees_unsaved_editor_text() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![(
        "t1",
        "read_file",
        json!({"path": "src/main.rs"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    let mut app = agent_app(&fixture, &fake);
    app.open_file(fixture.root().join("src").join("main.rs"));
    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    for c in " // unsaved".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.focus = Focus::Dock(DockKind::Agent);
    type_text(&mut app, "read it");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let results = result_text(&fake, 1);
    assert!(results[0].1.contains("unsaved"), "{:?}", results[0]);
    assert!(
        results[0].1.starts_with("   1│ fn main() {}"),
        "{:?}",
        results[0]
    );
}

#[test]
fn invalid_arguments_and_paths_outside_the_project_are_refused() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![
        (
            "t1",
            "write_file",
            json!({"path": "../escape.txt", "content": "x"}),
        ),
        ("t2", "read_file", json!({"path": 5})),
    ]));
    fake.push(Reply::text(&["ok"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "bad");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    // A write always asks first; the card already says why the path is refused.
    let card = wait_for_text(&mut app, "[Approve all]");
    assert!(card.contains("outside the proj"), "{card}");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let results = result_text(&fake, 1);
    assert!(results[0].0);
    assert!(
        results[0].1.contains("outside the project"),
        "{:?}",
        results[0]
    );
    assert!(results[1].0);
    assert!(results[1].1.contains("input.path"), "{:?}", results[1]);
    assert!(!fixture.root().parent().unwrap().join("escape.txt").exists());
}

#[test]
fn agent_log_and_compare_run_from_the_command_line() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![("t1", "list_dir", json!({"path": "."}))]));
    fake.push(Reply::text(&["ok"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "list");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    app.run_cmdline("agent log");
    let shown = screen(&mut app);
    assert!(
        shown.contains("agent log"),
        "the scratch buffer is open:\n{shown}"
    );
    assert!(shown.contains("list_dir"), "{shown}");
    assert!(shown.contains("auto"), "{shown}");

    app.run_cmdline("agent compare explain main");
    let (status, _) = app.status.clone().expect("a status line");
    assert!(status.starts_with("compare: 5 chats"), "{status}");
}

// The web tools and `@page`: the engine and the pages are a local test server, never the internet.

const ENGINE_PAGE: &str = "<div class=\"result\"><h2><a class=\"result__a\" \
    href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fratatui.rs%2F\">ratatui</a></h2>\
    <a class=\"result__snippet\">Terminal UIs.</a></div>";

#[test]
fn web_search_waits_for_approval_then_reads_the_configured_engine() {
    robotou_browser::testing::install_test_agent();
    let base = robotou_browser::testing::serve(|req| {
        if req.target.contains("q=rust") {
            robotou_browser::testing::Reply::text(200, ENGINE_PAGE)
        } else {
            robotou_browser::testing::Reply::text(404, "")
        }
    });
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(tool_reply(vec![(
        "t1",
        "web_search",
        json!({"query": "rust"}),
    )]));
    fake.push(Reply::text(&["found it"]));
    let mut app = agent_app(&fixture, &fake);
    app.execute(
        "browser.configure",
        vec![format!("[browser]\nsearch_url = \"{base}/html/?q={{}}\"")],
    )
    .expect("configure");
    type_text(&mut app, "search rust");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for_text(&mut app, "web_search: rust");
    assert!(fake.requests().len() == 1, "nothing ran before approval");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let results = result_text(&fake, 1);
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "{results:?}");
    assert!(
        results[0]
            .1
            .starts_with("1. ratatui\n   https://ratatui.rs/\n   Terminal UIs."),
        "{}",
        results[0].1
    );
}

/// Asks for `read_page` of `url`, approves the card and waits for the answer.
fn read_page_in_app(app: &mut App, fake: &Fake, url: &str) -> String {
    fake.push(tool_reply(vec![("t1", "read_page", json!({ "url": url }))]));
    fake.push(Reply::text(&["ok"]));
    type_text(app, "read it");
    press(app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for_text(app, "read_page: http");
    press(app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(app);
    let results = result_text(fake, 1);
    assert!(!results[0].0, "{results:?}");
    results[0].1.clone()
}

/// The number of page tabs of the browser pane.
fn page_tabs(app: &App) -> usize {
    app.panes
        .values()
        .find(|pane| pane.kind() == robotou_core::PaneKind::Browser)
        .map_or(0, |pane| pane.sub_tab_count())
}

#[test]
fn read_page_answers_with_the_text_and_opens_the_page_in_a_background_tab() {
    robotou_browser::testing::install_test_agent();
    let base = robotou_browser::testing::serve(|req| {
        if req.target == "/docs" {
            robotou_browser::testing::Reply::text(
                200,
                "<title>Docs</title><p>Read me, see <a href=\"/more\">more</a>.</p>",
            )
        } else {
            robotou_browser::testing::Reply::text(404, "")
        }
    });
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let text = read_page_in_app(&mut app, &fake, &format!("{base}/docs"));
    assert!(text.starts_with("Title: Docs\nURL: "), "{text}");
    assert!(
        text.ends_with(&format!("\n\nLinks:\n[1] {base}/more")),
        "{text}"
    );
    assert_eq!(page_tabs(&app), 2, "the page is in a new background tab");
    assert_ne!(
        app.focused_kind(),
        robotou_core::PaneKind::Browser,
        "the browser is not shown"
    );
}

#[test]
fn read_page_skips_the_background_tab_when_show_pages_is_off() {
    robotou_browser::testing::install_test_agent();
    let base = robotou_browser::testing::serve(|_| {
        robotou_browser::testing::Reply::text(200, "<title>Docs</title><p>Text</p>")
    });
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    app.run_command(
        "agent.configure",
        vec![
            fixture.root().to_string_lossy().into_owned(),
            "[agent]\nshow_pages = false".into(),
        ],
    );
    let text = read_page_in_app(&mut app, &fake, &format!("{base}/docs"));
    assert!(text.contains("Text"), "{text}");
    assert_eq!(page_tabs(&app), 0, "no browser pane, so no background tab");
}

#[test]
fn page_mention_attaches_the_text_of_the_web_tabs_page() {
    robotou_browser::testing::install_test_agent();
    let base = robotou_browser::testing::serve(|_| {
        robotou_browser::testing::Reply::text(
            200,
            "<title>Fixture</title><h1>Fixture page</h1><p>Some text.</p>",
        )
    });
    let fixture = Fixture::new();
    let fake = Fake::new();
    fake.push(Reply::text(&["noted"]));
    let mut app = agent_app(&fixture, &fake);
    app.execute("browser.open", vec![format!("{base}/")])
        .expect("browser.open");
    wait_for_text(&mut app, "Fixture page");
    app.execute("tab.goto", vec!["code".into()])
        .expect("code tab");
    app.ws.active_tab_mut().docks.agent = true;
    app.focus = Focus::Dock(DockKind::Agent);
    type_text(&mut app, "summarise @page");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let requests = fake.requests();
    match &requests[0].messages[0].blocks[1] {
        Block::Text(text) => {
            assert!(text.contains("Fixture page"), "{text}");
            assert!(text.contains(&format!("{base}/")), "{text}");
        }
        other => panic!("expected the page text, got {other:?}"),
    }
    let shown = screen(&mut app);
    assert!(shown.contains("[@page Fixture ·"), "{shown}");
}

#[test]
fn shortcut_i_on_the_web_tab_prefills_at_page_in_the_agent_input() {
    robotou_browser::testing::install_test_agent();
    let base = robotou_browser::testing::serve(|_| {
        robotou_browser::testing::Reply::text(200, "<title>Fixture</title><p>Hello</p>")
    });
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = App::new_with_agent(&fixture.root(), &fake);
    app.execute("browser.open", vec![format!("{base}/")])
        .expect("browser.open");
    wait_for_text(&mut app, "Hello");
    // The right-click menu's i.
    let _ = screen(&mut app);
    press(&mut app, KeyCode::F(10), KeyModifiers::SHIFT);
    press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    assert!(screen(&mut app).contains("@page"), "{}", screen(&mut app));
    let shown = screen(&mut app);
    assert!(shown.contains("@page "), "{shown}");
}

#[test]
fn ask_in_the_palette_is_sent_to_the_agent() {
    let fake = Fake::new();
    fake.push(Reply::text(&["noted"]));
    let fixture = Fixture::new();
    let mut app = agent_app(&fixture, &fake);
    app.execute("palette.open", Vec::new()).unwrap();
    type_text(&mut app, "ask look at this");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    assert_eq!(
        fake.requests()[0].messages[0].blocks,
        vec![Block::Text("look at this".into())]
    );
}

/// A command of a local workspace is a kept job: the Sessions tab lists it while it runs, and
/// `job_output` reads it.
#[cfg(unix)]
#[test]
fn a_local_command_is_a_job_of_the_sessions_tab() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link.clone());
    app.run_agent_tool(
        7,
        "c1".into(),
        "run_command".into(),
        json!({"command": "echo listed-here; sleep 30"}),
    );
    app.execute("sessions.open", Vec::new()).unwrap();
    wait_for_text(&mut app, "Jobs");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.sessions.jobs.is_empty() {
        assert!(std::time::Instant::now() < until, "never listed");
        app.tick();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        app.sessions.jobs[0].name,
        "agent: echo listed-here; sleep 30"
    );
    let (client, _) = link.client().unwrap();
    let root = app.files_root().to_string_lossy().into_owned();
    let jobs = client.jobs(Some(&root)).unwrap();
    assert_eq!(jobs.len(), 1, "the workspace's own");
    client
        .job_signal(&jobs[0].id, robotou_server::proto::Signal::Kill)
        .unwrap();
}

/// The agent's search in a local workspace goes through the robotou server, also when the project
/// was opened by a link to it.
#[cfg(unix)]
#[test]
fn a_local_search_goes_through_the_server() {
    let fixture = Fixture::new();
    let links = tempfile::tempdir().unwrap();
    let by_link = links.path().join("project");
    std::os::unix::fs::symlink(fixture.root(), &by_link).unwrap();
    for root in [fixture.root(), by_link] {
        let fake = Fake::new();
        fake.push(tool_reply(vec![(
            "t1",
            "search_text",
            json!({"pattern": "fn main", "path": "src"}),
        )]));
        fake.push(Reply::text(&["ok"]));
        let mut app = App::new_with_agent(&root, &fake);
        app.ws.active_tab_mut().docks.agent = true;
        app.focus = Focus::Dock(DockKind::Agent);
        let (_run, link) = crate::agent_remote::server_for_tests();
        app.local_link = Some(link);
        type_text(&mut app, "find it");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait_idle(&mut app);
        let results = result_text(&fake, 1);
        assert!(results[0].1.contains("src/main.rs:"), "{results:?}");
    }
}

/// The agent lists a folder through the robotou server, writes a file into folders that are not
/// there yet, and is told why a file cannot be read.
#[test]
fn local_files_are_listed_written_and_read_by_the_agent() {
    let fixture = Fixture::new();
    let root = fixture.root();
    std::fs::create_dir_all(root.join("docs/more")).unwrap();
    std::fs::write(root.join("docs/a.txt"), "x").unwrap();
    std::fs::write(root.join("docs/secret.log"), "x").unwrap();
    std::fs::write(root.join("docs/blob"), [0xff, 0xfe]).unwrap();
    std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    let fake = Fake::new();
    fake.push(tool_reply(vec![
        ("t1", "list_dir", json!({"path": "docs"})),
        ("t2", "list_dir", json!({"path": "docs/a.txt"})),
        ("t3", "read_file", json!({"path": "docs/none"})),
        ("t4", "read_file", json!({"path": "docs/blob"})),
    ]));
    fake.push(Reply::text(&["ok"]));
    let mut app = App::new_with_agent(&root, &fake);
    app.ws.active_tab_mut().docks.agent = true;
    app.focus = Focus::Dock(DockKind::Agent);
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    type_text(&mut app, "look");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    let results = format!("{:?}", result_text(&fake, 1));
    for expected in [
        r"a.txt\nblob\nmore/",
        "cannot list docs/a.txt: ",
        "cannot read docs/none: no such file",
        "cannot read docs/blob: not UTF-8 text",
    ] {
        assert!(results.contains(expected), "{expected}: {results}");
    }
    assert!(!results.contains("secret.log"), "{results}");
    let input = json!({"path": "new/deep/b.txt", "content": "hello\n"});
    let written = app.write_tool(&root, &input);
    assert!(written.0, "{written:?}");
    let on_disk = std::fs::read_to_string(root.join("new/deep/b.txt"));
    assert_eq!(on_disk.unwrap(), "hello\n");
}

/// The agent's git tools in a local workspace, also when the project was opened by a link to it.
#[cfg(unix)]
#[test]
fn local_git_tools_take_a_file_also_by_a_link() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@test.invalid"])
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    std::fs::write(root.join("one.txt"), "old\n").unwrap();
    std::fs::write(root.join("two.txt"), "old\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);
    std::fs::write(root.join("one.txt"), "new one\n").unwrap();
    std::fs::write(root.join("two.txt"), "new two\n").unwrap();
    let links = tempfile::tempdir().unwrap();
    let by_link = links.path().join("project");
    std::os::unix::fs::symlink(&root, &by_link).unwrap();
    for root in [root.clone(), by_link] {
        let fake = Fake::new();
        fake.push(tool_reply(vec![
            ("t1", "git_status", json!({})),
            ("t2", "git_diff", json!({"path": "one.txt"})),
            ("t3", "git_diff", json!({"path": "../x"})),
        ]));
        fake.push(Reply::text(&["ok"]));
        let mut app = App::new_with_agent(&root, &fake);
        app.ws.active_tab_mut().docks.agent = true;
        app.focus = Focus::Dock(DockKind::Agent);
        type_text(&mut app, "look");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        wait_idle(&mut app);
        let results = result_text(&fake, 1);
        let all = format!("{results:?}");
        assert!(all.contains("two.txt"), "{all}");
        assert!(all.contains("+new one"), "{all}");
        assert!(!all.contains("+new two"), "{all}");
        assert!(all.contains("outside"), "{all}");
    }
}

mod file_history {
    use super::*;
    use std::fs::{read_to_string, write};

    fn key(app: &mut App, code: KeyCode) {
        press(app, code, KeyModifiers::NONE);
    }

    fn save(app: &mut App) {
        press(app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    }

    fn changed(fixture: &Fixture, fake: &Fake) -> App {
        write(fixture.root().join("skip.txt"), "original\n").unwrap();
        let mut app = propose_batch(fixture, fake);
        for _ in 0..3 {
            key(&mut app, KeyCode::Char(' '));
            key(&mut app, KeyCode::Down);
        }
        key(&mut app, KeyCode::Enter);
        save(&mut app);
        wait_idle(&mut app);
        assert_eq!(
            read_to_string(fixture.root().join("skip.txt")).unwrap(),
            "excluded"
        );
        assert_eq!(fake.requests().len(), 2);
        app
    }

    fn select_both(app: &mut App) {
        app.run_cmdline("agent history");
        let shown = screen_of(app, 140, 36);
        assert!(
            shown.contains("Local file changes") && shown.contains("New file · kept"),
            "{shown}"
        );
        key(app, KeyCode::Char(' ')); // Kept item cannot be marked.
        for _ in 0..2 {
            key(app, KeyCode::Down);
            key(app, KeyCode::Char(' '));
        }
        key(app, KeyCode::Enter);
    }

    #[test]
    fn undo_cancel_reapply_and_preserve_new_files_without_model_calls() {
        let fixture = Fixture::new();
        let fake = Fake::new();
        let root = fixture.root();
        let first = root.join("src/main.rs");
        let second = root.join("skip.txt");
        let before = read_to_string(&first).unwrap();
        let mut app = changed(&fixture, &fake);
        let after = read_to_string(&first).unwrap();
        select_both(&mut app);
        assert!(screen_of(&mut app, 140, 32).contains("Undo 2 · Redo 0 · Keep 1"));
        key(&mut app, KeyCode::Esc);
        assert!(screen(&mut app).contains("+fn main() {}"));
        key(&mut app, KeyCode::Esc);
        assert_eq!(read_to_string(&first).unwrap(), after);
        select_both(&mut app);
        save(&mut app);
        assert_eq!(read_to_string(&first).unwrap(), before);
        assert_eq!(app.current_text(&first).unwrap(), before);
        assert_eq!(read_to_string(&second).unwrap(), "original\n");
        select_both(&mut app);
        assert!(screen_of(&mut app, 140, 32).contains("Undo 0 · Redo 2 · Keep 1"));
        save(&mut app);
        assert_eq!(read_to_string(&first).unwrap(), after);
        assert_eq!(read_to_string(&second).unwrap(), "excluded");
        assert_eq!(read_to_string(root.join("third.txt")).unwrap(), "third");
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn check_each_file_again_after_confirmation_and_preserve_manual_edits() {
        let fixture = Fixture::new();
        let fake = Fake::new();
        let mut app = changed(&fixture, &fake);
        let first = fixture.root().join("src/main.rs");
        let second = fixture.root().join("skip.txt");
        select_both(&mut app);
        write(&first, "updated separately\n").unwrap();
        save(&mut app);
        assert_eq!(read_to_string(&first).unwrap(), "updated separately\n");
        assert_eq!(read_to_string(&second).unwrap(), "original\n");
        assert!(screen(&mut app).contains("skipped"));
        select_both(&mut app);
        write(&second, "manual after undo\n").unwrap();
        save(&mut app);
        assert_eq!(read_to_string(&second).unwrap(), "manual after undo\n");
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn preserve_a_dirty_editor_even_when_disk_matches() {
        let fixture = Fixture::new();
        let fake = Fake::new();
        let mut app = changed(&fixture, &fake);
        let first = fixture.root().join("src/main.rs");
        let written = read_to_string(&first).unwrap();
        app.open_file(first.clone());
        key(&mut app, KeyCode::End);
        type_text(&mut app, " // manual");
        let draft = app.current_text(&first).unwrap();
        assert_ne!(draft, written);
        select_both(&mut app);
        save(&mut app);
        assert_eq!(read_to_string(&first).unwrap(), written);
        assert_eq!(app.current_text(&first).unwrap(), draft);
        assert_eq!(
            read_to_string(fixture.root().join("skip.txt")).unwrap(),
            "original\n"
        );
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn history_is_chat_local_and_cannot_write_into_a_new_workspace() {
        let fixture = Fixture::new();
        let fake = Fake::new();
        let mut app = changed(&fixture, &fake);
        app.run_command("agent.new_chat", Vec::new());
        app.run_cmdline("agent history");
        assert!(!app.panes[&app.docks.agent].wants_esc());
        app.run_command("subtab.prev", Vec::new());
        select_both(&mut app);
        app.workspace_generation += 1;
        save(&mut app);
        assert_eq!(
            read_to_string(fixture.root().join("skip.txt")).unwrap(),
            "excluded"
        );
        assert!(screen(&mut app).contains("skipped"));
        assert_eq!(fake.requests().len(), 2);
    }
}

#[test]
fn auto_shell_requires_consent_and_manual_restores_review() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let (_server, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    app.execute("agent.auto", vec![]).unwrap();
    app.answer_confirm(false);
    fake.push(tool_reply(vec![(
        "a",
        "run_command",
        json!({"command":"echo first"}),
    )]));
    fake.push(tool_reply(vec![(
        "b",
        "run_command",
        json!({"command":"echo second"}),
    )]));
    fake.push(Reply::text(&["done"]));
    app.execute("agent.ask", vec!["run".into()]).unwrap();
    wait_for_text(&mut app, "[Run once]");
    app.execute("agent.auto", vec![]).unwrap();
    app.answer_confirm(true);
    wait_idle(&mut app);
    assert!(result_text(&fake, 1)[0].1.contains("first"));
    assert!(result_text(&fake, 2)[0].1.contains("second"));
    app.execute("agent.manual", vec![]).unwrap();
    fake.push(tool_reply(vec![(
        "c",
        "run_command",
        json!({"command":"echo manual"}),
    )]));
    app.execute("agent.ask", vec!["run".into()]).unwrap();
    wait_for_text(&mut app, "[Run once]");
    assert_eq!(fake.requests().len(), 4);
}

#[test]
fn full_access_handles_pending_files_and_follow_up_commands_after_one_consent() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    let (_server, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    fake.push(tool_reply(vec![(
        "file",
        "write_file",
        json!({"path":"full.txt","content":"first"}),
    )]));
    fake.push(tool_reply(vec![(
        "cmd",
        "run_command",
        json!({"command":"echo second"}),
    )]));
    fake.push(Reply::text(&["done"]));
    app.execute("agent.ask", vec!["edit".into()]).unwrap();
    wait_for_text(&mut app, "[Approve all]");
    type_text(&mut app, "/manual");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(!fixture.root().join("full.txt").exists());
    type_text(&mut app, "/permissions");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let crate::modes::Mode::Palette(state) = std::mem::take(&mut app.mode) else {
        panic!()
    };
    let index = state
        .rows
        .iter()
        .position(|row| row.label == "Allow all tools…")
        .unwrap();
    app.click_palette_row(state, index, false, KeyModifiers::NONE);
    app.answer_confirm(false);
    assert!(!fixture.root().join("full.txt").exists());
    app.execute("agent.full", vec![]).unwrap();
    app.answer_confirm(true);
    wait_idle(&mut app);
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("full.txt")).unwrap(),
        "first"
    );
    assert!(result_text(&fake, 2)[0].1.contains("second"));
    app.execute("agent.manual", vec![]).unwrap();
    fake.push(tool_reply(vec![(
        "later",
        "write_file",
        json!({"path":"later.txt","content":"no"}),
    )]));
    app.execute("agent.ask", vec!["again".into()]).unwrap();
    wait_for_text(&mut app, "[Approve all]");
    assert!(!fixture.root().join("later.txt").exists());
}

#[test]
fn agent_composer_queue_sends_once_after_reply_and_preserves_new_input() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let (tx, rx) = std::sync::mpsc::channel();
    fake.push(Reply {
        steps: vec![robotou_agent::testing::Step::Wait(rx)],
        turn: turn(vec![Block::Text("ok".into())], StopReason::EndTurn, None),
    });
    fake.push(Reply::text(&["second response"]));
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "first");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    type_text(&mut app, "next");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        screen(&mut app).contains("Message queue"),
        "{}",
        screen(&mut app)
    );
    type_text(&mut app, "next");
    tx.send(()).unwrap();
    wait_idle(&mut app);
    assert_eq!(fake.requests().len(), 2);
    assert_eq!(app.agent_pane().unwrap().chats()[0].input, "next");
    assert!(screen(&mut app).contains("second response"));
}

#[test]
fn agent_composer_at_matches_file_and_adds_without_sending() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    type_text(&mut app, "check @main.rs");
    let start = Instant::now();
    while !screen(&mut app).contains("src/main.rs") {
        app.tick();
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    let chat = &app.agent_pane().unwrap().chats()[0];
    assert_eq!(chat.input, "check ");
    assert_eq!(chat.draft_references.len(), 1);
    assert!(fake.requests().is_empty());
}
