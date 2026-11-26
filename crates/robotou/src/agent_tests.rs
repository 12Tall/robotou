//! App-level tests of the agent dock: sends with mentions, the `agent.*` commands, and the dock's
//! screen. The agent answers from a scripted fake, and the terminal is detached, so nothing reaches
//! a provider or a shell.

use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_agent::testing::{Fake, Reply};
use robotou_agent::types::Block;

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

/// Ticks the app until the agent has no reply running, for up to ten seconds. The status line
/// says `streaming` until the stream has ended and its turn is in the chat.
fn wait_idle(app: &mut App) {
    let start = Instant::now();
    loop {
        app.tick();
        if !screen(app).contains("· streaming") {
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
    assert!(app.ws.active_tab().docks.agent, "/ask shows the dock");
    assert_eq!(app.focus, Focus::Dock(DockKind::Agent));
    wait_idle(&mut app);
    assert_eq!(
        fake.requests()[0].messages[0].blocks,
        vec![Block::Text("hello agent".into())]
    );
    assert!(screen(&mut app).contains("hi there"));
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
fn slash_commands_are_registered_with_their_names() {
    let app = App::new_default();
    for slash in ["ask", "new-chat", "provider", "model", "effort"] {
        assert!(
            app.registry
                .list()
                .iter()
                .any(|spec| spec.slash.as_deref() == Some(slash)),
            "/{slash} is a registered command"
        );
    }
}

#[test]
fn esc_menu_context_keys_of_the_agent_do_not_shadow_globals() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let app = agent_app(&fixture, &fake);
    let keys: Vec<String> = app
        .menu_context()
        .into_iter()
        .map(|item| item.key)
        .collect();
    assert!(!keys.is_empty());
    for key in keys {
        assert!(
            "bcdeimruxy".contains(&key),
            "agent menu key {key} must come from b c d e i m r u x y"
        );
        assert!(
            !"/fgtae1234567890hjklsvewz[]?q".contains(&key),
            "{key} is global"
        );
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
    type_text(&mut app, "What is robotou?");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut app);
    insta::assert_snapshot!(screen(&mut app));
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
fn esc_with_an_empty_input_opens_the_menu_and_with_text_clears_it() {
    let fixture = Fixture::new();
    let fake = Fake::new();
    let mut app = agent_app(&fixture, &fake);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(app.mode, crate::modes::Mode::Menu),
        "Esc opens the menu"
    );
    app.mode = crate::modes::Mode::Normal;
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
