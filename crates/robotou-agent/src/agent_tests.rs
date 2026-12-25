//! Tests of the agent pane, run against the scripted [`Fake`] provider. Nothing here reads
//! the environment or the network.

use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use robotou_core::{Ctx, Pane, PaneEvent, Request};
use serde_json::{json, Value};

use crate::chat::{ChatState, ViewItem};
use crate::pane::AgentPane;
use crate::testing::{turn, Fake, Reply, Step};
use crate::types::{Block, Role, StopReason, StreamEvent};

fn press(pane: &mut AgentPane, code: KeyCode, mods: KeyModifiers) -> Ctx {
    let mut ctx = Ctx::new();
    pane.handle_key(KeyEvent::new(code, mods), &mut ctx);
    ctx
}

fn type_text(pane: &mut AgentPane, text: &str) {
    for c in text.chars() {
        let mut ctx = Ctx::new();
        pane.handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut ctx,
        );
    }
}

/// Plays the app's part of a send: takes the request, expands with no attachments, and delivers
/// `AgentSendExpanded` back to the pane.
fn send(pane: &mut AgentPane, text: &str) -> Ctx {
    type_text(pane, text);
    let mut ctx = press(pane, KeyCode::Enter, KeyModifiers::NONE);
    let requests = ctx.take_requests();
    assert!(
        requests.contains(&Request::AgentSend {
            text: text.to_string()
        }),
        "Enter asks the app to send: {requests:?}"
    );
    deliver(pane, text, &[])
}

/// Delivers an expanded message to the pane, as the app does.
fn deliver(pane: &mut AgentPane, display: &str, attachments: &[(&str, &str)]) -> Ctx {
    let mut ctx = Ctx::new();
    pane.handle_event(
        &PaneEvent::AgentSendExpanded {
            display: display.to_string(),
            attachments: attachments
                .iter()
                .map(|(l, t)| ((*l).to_string(), (*t).to_string()))
                .collect(),
        },
        &mut ctx,
    );
    ctx
}

/// Ticks the pane until `done` holds, failing after a few seconds.
fn wait_until(pane: &mut AgentPane, what: &str, done: impl Fn(&AgentPane) -> bool) {
    let start = Instant::now();
    loop {
        pane.tick();
        if done(pane) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn idle(pane: &AgentPane) -> bool {
    !pane.chats()[pane.active_index()].is_streaming()
}

fn wait_idle(pane: &mut AgentPane) {
    wait_until(pane, "the reply finishes", idle);
}

/// The text of the screen after drawing the pane into a `w` by `h` area.
fn screen(pane: &mut AgentPane, w: u16, h: u16) -> String {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    pane.render(area, &mut buf, true, &mut Vec::new());
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fake_pane(fake: &Fake) -> AgentPane {
    AgentPane::with_factory(fake.factory(&[]))
}

#[test]
fn memo_draft_appends_once_without_sending() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    assert!(pane.run_command("agent.prefill", &["已有输入".into()], &mut ctx));
    for _ in 0..2 {
        assert!(pane.run_command("agent.memo_draft", &["42".into()], &mut ctx));
    }
    let chat = &pane.chats()[0];
    assert!(chat.input.starts_with("已有输入\n"));
    assert_eq!(chat.input.matches("#42").count(), 1);
    assert_eq!(chat.cursor, chat.input.chars().count());
    assert!(ctx.take_requests().is_empty());
    assert!(idle(&pane));
}

/// The assistant texts in the view, in order.
fn replies(pane: &AgentPane) -> Vec<String> {
    pane.chats()[pane.active_index()]
        .view
        .iter()
        .filter_map(|item| match item {
            ViewItem::Assistant { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn has_notice(pane: &AgentPane, needle: &str) -> bool {
    pane.chats()[pane.active_index()]
        .view
        .iter()
        .any(|item| matches!(item, ViewItem::Notice { text, .. } if text.contains(needle)))
}

#[test]
fn send_streams_text_incrementally_then_finishes() {
    let fake = Fake::new();
    let (gate_tx, gate_rx) = channel::<()>();
    fake.push(Reply {
        steps: vec![
            Step::Emit(StreamEvent::TextDelta("Hel".into())),
            Step::Wait(gate_rx),
            Step::Emit(StreamEvent::TextDelta("lo".into())),
        ],
        turn: turn(
            vec![Block::Text("Hello".into())],
            StopReason::EndTurn,
            Some(json!([{"type": "text", "text": "Hello"}])),
        ),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "hi");
    wait_until(&mut pane, "first delta", |p| replies(p) == ["Hel"]);
    assert!(!idle(&pane), "still streaming while waiting");
    let shown = screen(&mut pane, 40, 8);
    assert!(shown.contains("Hel"), "partial text is drawn:\n{shown}");
    gate_tx.send(()).unwrap();
    let notices = collect_until(&mut pane, "reply", idle);
    assert!(
        matches!(notices.as_slice(), [Request::Notify(text)] if text == "Agent replied in chat 1")
    );
    assert_eq!(replies(&pane), ["Hello"]);
    assert!(matches!(pane.chats()[0].state, ChatState::Idle));
}

#[test]
fn spinner_shows_until_the_first_token_and_thinking_is_dim_text() {
    let fake = Fake::new();
    let (gate_tx, gate_rx) = channel::<()>();
    fake.push(Reply {
        steps: vec![
            Step::Emit(StreamEvent::ThinkingDelta("hmm".into())),
            Step::Wait(gate_rx),
            Step::Emit(StreamEvent::TextDelta("ok".into())),
        ],
        turn: turn(vec![Block::Text("ok".into())], StopReason::EndTurn, None),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "think");
    wait_until(&mut pane, "thinking", |p| p.chats()[0].run.thinking);
    let shown = screen(&mut pane, 50, 8);
    assert!(shown.contains("thinking…"), "thinking is shown:\n{shown}");
    assert!(
        ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
            .iter()
            .any(|f| shown.contains(f)),
        "a spinner frame is drawn:\n{shown}"
    );
    assert!(!shown.contains("hmm"), "thinking text is hidden");
    gate_tx.send(()).unwrap();
    wait_idle(&mut pane);
    assert_eq!(replies(&pane), ["ok"]);
}

#[test]
fn spinner_frame_changes_with_ticks() {
    let fake = Fake::new();
    let (gate_tx, gate_rx) = channel::<()>();
    fake.push(Reply {
        steps: vec![Step::Wait(gate_rx)],
        turn: turn(vec![Block::Text("x".into())], StopReason::EndTurn, None),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "go");
    let first = screen(&mut pane, 50, 6);
    for _ in 0..3 {
        pane.tick();
    }
    let later = screen(&mut pane, 50, 6);
    assert_ne!(first, later, "the spinner moves");
    drop(gate_tx);
    wait_idle(&mut pane);
}

#[test]
fn cancel_marks_the_reply_stopped_and_the_next_request_is_clean() {
    let fake = Fake::new();
    let (gate_tx, gate_rx) = channel::<()>();
    let raw = json!([
        {"type": "thinking", "thinking": "hmm", "signature": "sig"},
        {"type": "text", "text": "Partial"},
        {"type": "tool_use", "id": "t1", "name": "read_file", "input": {}}
    ]);
    fake.push(Reply {
        steps: vec![
            Step::Emit(StreamEvent::ThinkingDelta("hmm".into())),
            Step::Emit(StreamEvent::TextDelta("Partial".into())),
            Step::Wait(gate_rx),
        ],
        turn: turn(
            vec![
                Block::Thinking {
                    text: "hmm".into(),
                    raw: json!({"type": "thinking", "thinking": "hmm", "signature": "sig"}),
                },
                Block::Text("Partial".into()),
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: json!({}),
                },
            ],
            StopReason::EndTurn,
            Some(raw),
        ),
    });
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "first");
    wait_until(&mut pane, "partial text", |p| replies(p) == ["Partial"]);
    let ctx = press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    assert!(ctx.is_empty());
    wait_idle(&mut pane);
    assert_eq!(replies(&pane), ["Partial"]);
    assert!(has_notice(&pane, "(stopped)"));

    send(&mut pane, "second");
    wait_idle(&mut pane);
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    let sent = &requests[1].messages;
    let texts: Vec<Role> = sent.iter().map(|m| m.role).collect();
    assert_eq!(texts, [Role::User, Role::Assistant, Role::User]);
    assert_eq!(
        sent[1].provider_raw, None,
        "the cancelled turn keeps no raw content"
    );
    assert_eq!(sent[1].blocks, vec![Block::Text("Partial".into())]);
    let body = serde_json::to_string(sent).unwrap();
    assert!(
        !body.contains("thinking"),
        "no thinking block is sent: {body}"
    );
    assert!(
        !body.contains("tool_use"),
        "no dangling tool_use is sent: {body}"
    );
    drop(gate_tx);
}

#[test]
fn refusal_and_max_tokens_show_notices() {
    let fake = Fake::new();
    fake.push(Reply::turn(turn(
        vec![],
        StopReason::Refusal {
            category: Some("cyber".into()),
            explanation: None,
        },
        None,
    )));
    fake.push(Reply::turn(turn(
        vec![Block::Text("half a sen".into())],
        StopReason::MaxTokens,
        Some(json!([{"type": "text", "text": "half a sen"}])),
    )));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "bad");
    wait_idle(&mut pane);
    assert!(has_notice(&pane, "refused by the model (cyber)"));
    send(&mut pane, "long");
    wait_idle(&mut pane);
    assert!(has_notice(&pane, "reply cut off"));
    assert_eq!(
        pane.chats()[0].messages.last().unwrap().provider_raw,
        None,
        "a cut-off turn keeps text only"
    );
}

#[test]
fn provider_without_a_key_shows_a_red_note_and_sending_reports_it() {
    let fake = Fake::new();
    let mut pane = AgentPane::with_factory(fake.factory(&["claude"]));
    let shown = screen(&mut pane, 80, 6);
    assert!(
        shown.contains("no key: set ANTHROPIC_API_KEY"),
        "model row names the variable:\n{shown}"
    );
    send(&mut pane, "hello");
    let chat = &pane.chats()[0];
    assert!(matches!(&chat.state, ChatState::Error(e) if e.contains("ANTHROPIC_API_KEY")));
    assert!(has_notice(&pane, "ANTHROPIC_API_KEY"));
    assert!(chat.messages.is_empty(), "nothing is sent");
    assert!(fake.requests().is_empty());
}

#[test]
fn a_failed_request_is_rolled_back_and_reported() {
    let fake = Fake::new();
    fake.push(Reply {
        steps: vec![Step::Fail("HTTP 400: bad model".into())],
        turn: turn(vec![], StopReason::EndTurn, None),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "first");
    wait_until(&mut pane, "error", |p| {
        matches!(p.chats()[0].state, ChatState::Error(_))
    });
    assert!(pane.chats()[0].messages.is_empty());
    assert!(has_notice(&pane, "HTTP 400"));
}

#[test]
fn commands_change_the_model_row() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    assert!(pane.run_command("agent.provider", &["openai".into()], &mut ctx));
    let shown = screen(&mut pane, 80, 6);
    assert!(shown.contains("openai · gpt-4.1"), "{shown}");
    assert!(pane.run_command("agent.model", &["gpt-5".into()], &mut ctx));
    let shown = screen(&mut pane, 80, 6);
    assert!(shown.contains("openai · gpt-5"), "{shown}");
    assert!(!pane.run_command("agent.nope", &[], &mut ctx));
    assert!(ctx.is_empty());
}

#[test]
fn effort_is_validated_and_shown() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    pane.run_command("agent.effort", &["huge".into()], &mut ctx);
    let notes: Vec<Request> = ctx.take_requests();
    assert!(
        matches!(&notes[0], Request::Notify(m) if m.contains("low, medium, high, xhigh, max")),
        "{notes:?}"
    );
    assert!(screen(&mut pane, 80, 6).contains("effort medium"));
    pane.run_command("agent.effort", &["xhigh".into()], &mut ctx);
    assert!(screen(&mut pane, 80, 6).contains("effort xhigh"));
}

#[test]
fn new_chat_switch_close_and_strip_clicks() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert_eq!(pane.chats().len(), 3);
    assert_eq!(pane.active_index(), 2);
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    assert_eq!(pane.active_index(), 1);
    pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
    assert_eq!(pane.chats().len(), 2);

    let shown = screen(&mut pane, 60, 4);
    assert!(shown.lines().next().unwrap().contains("chat 1"), "{shown}");
    let click = |pane: &mut AgentPane, column: u16| {
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        pane.handle_mouse(ev, &mut Ctx::new());
    };
    click(&mut pane, 1);
    assert_eq!(pane.active_index(), 0, "a click on the name switches");
    // " chat 1 × " is 10 cells; the last three are the close target.
    click(&mut pane, 8);
    assert_eq!(pane.chats().len(), 1, "a click on × closes the chat");
}

#[test]
fn mention_attachments_are_chips_and_extra_text_blocks() {
    let fake = Fake::new();
    fake.push(Reply::text(&["seen"]));
    let mut pane = fake_pane(&fake);
    deliver(
        &mut pane,
        "explain @file src/main.rs",
        &[("@file src/main.rs · 2 lines", "fn main() {}\n// end\n")],
    );
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 70, 10);
    assert!(
        shown.contains("[@file src/main.rs · 2 lines]"),
        "the chip is shown:\n{shown}"
    );
    let sent = &fake.requests()[0].messages[0];
    assert_eq!(sent.blocks.len(), 2);
    match &sent.blocks[1] {
        Block::Text(t) => {
            assert!(
                t.starts_with("<attachment name=\"@file src/main.rs\">"),
                "{t}"
            );
            assert!(t.contains("fn main() {}"));
            assert!(t.ends_with("</attachment>"));
        }
        other => panic!("expected text, got {other:?}"),
    }
}

#[test]
fn enter_while_streaming_is_refused_and_esc_clears_the_input() {
    let fake = Fake::new();
    let (gate_tx, gate_rx) = channel::<()>();
    fake.push(Reply {
        steps: vec![Step::Wait(gate_rx)],
        turn: turn(vec![Block::Text("x".into())], StopReason::EndTurn, None),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "one");
    type_text(&mut pane, "two");
    let mut ctx = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        ctx.take_requests()
            .iter()
            .all(|r| !matches!(r, Request::AgentSend { .. })),
        "nothing is sent while a reply runs"
    );
    assert_eq!(pane.chats()[0].input, "two");
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    drop(gate_tx);
    wait_idle(&mut pane);
    assert!(
        !pane.chats()[0].input.is_empty(),
        "Esc during a reply stops it, not the typing"
    );
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    assert!(pane.chats()[0].input.is_empty(), "Esc clears typed text");
}

#[test]
fn shift_enter_adds_a_line_and_up_recalls_the_last_message() {
    let fake = Fake::new();
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "first question");
    wait_idle(&mut pane);
    type_text(&mut pane, "a");
    press(&mut pane, KeyCode::Enter, KeyModifiers::SHIFT);
    type_text(&mut pane, "b");
    assert_eq!(pane.chats()[0].input, "a\nb");
    press(&mut pane, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(pane.chats()[0].cursor, 1, "Up moves to the line above");
    press(&mut pane, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(pane.chats()[0].cursor, 0, "then to the start");
    press(&mut pane, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(
        pane.chats()[0].input,
        "first question",
        "Up at the start recalls the last message"
    );
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut pane, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(pane.chats()[0].input, "first question");
}

#[test]
fn the_title_is_the_first_thirty_characters_of_the_first_message() {
    let fake = Fake::new();
    fake.push(Reply::text(&["a"]));
    fake.push(Reply::text(&["b"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "a very long first message that goes past thirty");
    wait_idle(&mut pane);
    send(&mut pane, "second");
    wait_idle(&mut pane);
    assert_eq!(pane.chats()[0].title, "a very long first message that");
}

#[test]
fn markdown_replies_are_drawn() {
    let fake = Fake::new();
    fake.push(Reply::text(&["# Plan\n\n- one\n```\nlet x = 1;\n```"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "plan");
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 40, 12);
    assert!(shown.contains("Plan") && !shown.contains('#'), "{shown}");
    assert!(shown.contains("• one"), "{shown}");
    assert!(shown.contains("let x = 1;"), "{shown}");
}

#[test]
fn a_session_round_trip_keeps_provider_raw_and_caps_messages() {
    let fake = Fake::new();
    fake.push(Reply {
        steps: vec![Step::Emit(StreamEvent::TextDelta("hi".into()))],
        turn: turn(
            vec![
                Block::Thinking {
                    text: "t".into(),
                    raw: json!({"type": "thinking", "thinking": "t", "signature": "s"}),
                },
                Block::Text("hi".into()),
            ],
            StopReason::EndTurn,
            Some(json!([
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "text", "text": "hi"}
            ])),
        ),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "hello");
    wait_idle(&mut pane);
    let saved: Value = pane.save_state();
    let text = saved.to_string();
    assert!(
        !text.contains("api_key") && !text.contains("ANTHROPIC"),
        "no keys saved"
    );

    let restored = AgentPane::restore(&saved, fake.factory(&[]));
    let (before, after) = (&pane.chats()[0], &restored.chats()[0]);
    assert_eq!(after.messages, before.messages);
    assert_eq!(after.view, before.view);
    assert_eq!(after.provider, before.provider);
    assert_eq!(after.model, before.model);
    assert_eq!(after.effort, before.effort);
    assert_eq!(after.title, before.title);
    assert_eq!(
        after.messages[1].provider_raw, before.messages[1].provider_raw,
        "raw content round-trips"
    );

    // Long histories are capped to the last 200 messages, starting at a user message.
    let mut long = AgentPane::with_factory(fake.factory(&[]));
    for i in 0..150 {
        let chat = &mut long.chats_mut()[0];
        chat.messages
            .push(crate::types::Message::user_text(format!("q{i}")));
        chat.messages.push(crate::types::Message {
            role: Role::Assistant,
            blocks: vec![Block::Text("a".into())],
            provider_raw: None,
        });
    }
    let again = AgentPane::restore(&long.save_state(), fake.factory(&[]));
    let kept = &again.chats()[0].messages;
    assert!(kept.len() <= 200);
    assert_eq!(kept[0].role, Role::User);
}

#[test]
fn chat_is_restored_with_its_active_tab() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    pane.run_command("agent.new_chat", &["openai".into()], &mut ctx);
    pane.run_command("agent.new_chat", &[], &mut ctx);
    assert_eq!(pane.chats().len(), 3);
    let restored = AgentPane::restore(&pane.save_state(), fake.factory(&[]));
    assert_eq!(restored.chats().len(), 3);
    assert_eq!(restored.active_index(), 2);
    assert_eq!(restored.chats()[1].provider, "openai");
}

#[test]
fn unknown_provider_names_are_reported() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    pane.run_command("agent.new_chat", &["nosuch".into()], &mut ctx);
    let notes = ctx.take_requests();
    assert!(matches!(&notes[0], Request::Notify(m) if m.contains("no provider named nosuch")));
    assert_eq!(pane.chats().len(), 1);
}

#[test]
fn configure_takes_the_default_provider_and_effort_from_config() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let root = std::path::Path::new("/work/project");
    pane.configure("[agent]\nprovider = \"openai\"\neffort = \"high\"\n", root)
        .unwrap();
    assert_eq!(pane.chats()[0].provider, "openai");
    assert_eq!(pane.chats()[0].model, "gpt-4.1");
    assert_eq!(pane.chats()[0].effort.as_deref(), Some("high"));
    let mut restored = AgentPane::restore(&pane.save_state(), fake.factory(&[]));
    restored
        .configure("[agent]\nprovider = \"claude\"\n", root)
        .unwrap();
    assert_eq!(restored.chats()[0].provider, "openai");
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    let chat = &pane.chats()[1];
    assert_eq!(chat.provider, "openai");
    assert_eq!(chat.model, "gpt-4.1");
    assert_eq!(chat.effort.as_deref(), Some("high"));

    let err = pane
        .configure("[agent]\nprovider = \"nosuch\"\n", root)
        .unwrap_err();
    assert!(err.contains("'nosuch' is not configured"), "{err}");
    assert!(pane
        .configure("[agent]\neffort = \"huge\"\n", root)
        .is_err());
    assert!(pane
        .configure("[providers.mine]\nmodel = \"x\"\n", root)
        .is_err());
}

#[test]
fn configured_choices_skip_missing_keys_and_unconfigured_local_servers() {
    let fake = Fake::new();
    let mut pane = AgentPane::restore(
        &serde_json::Value::Null,
        fake.factory(&["claude", "openrouter", "gemini"]),
    );
    let root = std::path::Path::new("/work");
    pane.configure("", root).unwrap();
    assert_eq!(pane.palette_values("agent.provider"), ["openai"]);
    assert_eq!(pane.model_choices(), [("openai".into(), "gpt-4.1".into())]);
    let mut ctx = Ctx::new();
    pane.run_command("agent.cycle_provider", &[], &mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(), [Request::Run { command, .. }] if command.as_str() == "agent.choose_model")
    );
    assert_eq!(pane.chats()[0].provider, "openai");
    assert!(pane.new_chat(Some("claude")).is_err());
    pane.run_command("agent.provider", &["gemini".into()], &mut Ctx::new());
    assert_eq!(pane.chats()[0].provider, "openai");
    pane.configure("[providers.ollama]\nmodel='demo'", root)
        .unwrap();
    assert_eq!(pane.palette_values("agent.new_chat"), ["openai", "ollama"]);
    pane.run_command("agent.cycle_provider", &[], &mut Ctx::new());
    assert_eq!(pane.chats()[0].provider, "ollama");
    pane.run_command("agent.cycle_provider", &[], &mut Ctx::new());
    assert_eq!(pane.chats()[0].provider, "openai");
    assert!(fake.requests().is_empty());
}

#[test]
fn clicking_the_model_row_requests_a_picker_without_changing_provider() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 1,
        modifiers: KeyModifiers::NONE,
    };
    let mut ctx = Ctx::new();
    pane.handle_mouse(click, &mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(), [Request::Run { command, .. }] if command.as_str() == "agent.choose_model")
    );
    assert_eq!(pane.chats()[0].provider, "claude");
    pane.enter_global("dev".into(), &[]).unwrap();
    assert!(screen(&mut pane, 32, 8).contains("Local ▾"));
    for (column, expected) in [(1, "agent.workspace"), (15, "agent.choose_model")] {
        let mut ctx = Ctx::new();
        pane.handle_mouse(MouseEvent { column, ..click }, &mut ctx);
        assert!(
            matches!(ctx.take_requests().as_slice(), [Request::Run { command, .. }] if command.as_str() == expected)
        );
    }
}

#[test]
fn usage_is_shown_dim_after_the_reply() {
    let fake = Fake::new();
    fake.push(Reply {
        steps: vec![
            Step::Emit(StreamEvent::Usage {
                input: 1200,
                output: 340,
                cache_read: 1000,
            }),
            Step::Emit(StreamEvent::TextDelta("answer".into())),
        ],
        turn: turn(
            vec![Block::Text("answer".into())],
            StopReason::EndTurn,
            None,
        ),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "q");
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 60, 10);
    assert!(
        shown.contains("1.2k in · 340 out · 1.0k cached"),
        "usage line:\n{shown}"
    );
}

#[test]
fn a_fallback_model_is_named_in_the_model_row() {
    let fake = Fake::new();
    fake.push(Reply::turn(turn(
        vec![Block::Text("ok".into())],
        StopReason::EndTurn,
        None,
    )));
    // `turn` serves every reply with the same model; use a turn of another model.
    let mut other = turn(vec![Block::Text("ok".into())], StopReason::EndTurn, None);
    other.served_by = "claude-haiku-5-5".into();
    fake.push(Reply::turn(other));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "one");
    wait_idle(&mut pane);
    send(&mut pane, "two");
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 80, 4);
    assert!(shown.contains("served by claude-haiku-5-5"), "{shown}");
}

#[test]
fn page_keys_and_the_wheel_scroll_the_view_back_and_forth() {
    let fake = Fake::new();
    let text: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
    fake.push(Reply::text(&[text.as_str()]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "long");
    wait_idle(&mut pane);
    let bottom = screen(&mut pane, 40, 8);
    assert!(
        bottom.contains("line 40"),
        "the newest lines are shown:\n{bottom}"
    );
    assert!(!bottom.contains("line 5\n"), "old lines are above");
    let _ = press(&mut pane, KeyCode::PageUp, KeyModifiers::NONE);
    let up = screen(&mut pane, 40, 8);
    assert!(!up.contains("line 40"), "PgUp scrolls up:\n{up}");
    let wheel_down = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 5,
        row: 4,
        modifiers: KeyModifiers::NONE,
    };
    for _ in 0..40 {
        pane.handle_mouse(wheel_down, &mut Ctx::new());
    }
    let back = screen(&mut pane, 40, 8);
    assert!(
        back.contains("line 40"),
        "the wheel back down reaches the end:\n{back}"
    );
}

#[test]
fn esc_with_nothing_typed_is_not_the_panes_to_take() {
    let fake = Fake::new();
    let pane = fake_pane(&fake);
    assert!(
        !pane.wants_esc(),
        "Esc goes to the robotou menu when idle and empty"
    );
}

/// The chat id of the active chat.
fn active_id(pane: &AgentPane) -> u64 {
    pane.chats()[pane.active_index()].id
}

/// Ticks the pane with a context and returns the requests it made, until `done` holds.
fn collect_until(
    pane: &mut AgentPane,
    what: &str,
    done: impl Fn(&AgentPane) -> bool,
) -> Vec<Request> {
    let start = Instant::now();
    let mut all = Vec::new();
    loop {
        let mut ctx = Ctx::new();
        pane.tick_ctx(&mut ctx);
        all.extend(ctx.take_requests());
        if done(pane) {
            return all;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The app's part of a tool call: answers `call_id` of the chat `chat_id`.
fn answer(pane: &mut AgentPane, chat_id: u64, call_id: &str, ok: bool, content: &str) {
    pane.handle_event(
        &PaneEvent::AgentToolResult {
            chat_id,
            call_id: call_id.to_string(),
            ok,
            content: content.to_string(),
        },
        &mut Ctx::new(),
    );
}

/// Runs the tool requests among `requests` the way the app does, answering each with
/// `answer_with(name, input)`. Returns how many there were.
fn serve(
    pane: &mut AgentPane,
    requests: Vec<Request>,
    answer_with: &mut impl FnMut(&str, &Value) -> (bool, String),
) -> usize {
    let mut served = 0;
    for request in requests {
        if let Request::AgentTool {
            chat_id,
            call_id,
            name,
            input,
            ..
        } = request
        {
            let (ok, content) = answer_with(&name, &input);
            answer(pane, chat_id, &call_id, ok, &content);
            served += 1;
        }
    }
    served
}

/// Answers every tool request of the pane with `answer_with(name, input)` until the chat is no
/// longer busy: streams, calls and their results all happen in between.
fn serve_tools(pane: &mut AgentPane, mut answer_with: impl FnMut(&str, &Value) -> (bool, String)) {
    let start = Instant::now();
    loop {
        let mut ctx = Ctx::new();
        pane.tick_ctx(&mut ctx);
        let served = serve(pane, ctx.take_requests(), &mut answer_with);
        let busy = pane.chats()[pane.active_index()].is_busy();
        if !busy && served == 0 {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "tools did not finish"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The tool results of the user message at `index` of a request: `(id, content, is_error)`.
fn results_of(message: &crate::types::Message) -> Vec<(String, String, bool)> {
    message
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((tool_use_id.clone(), content.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

fn tool_turn(calls: Vec<(&str, &str, Value)>) -> Reply {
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

#[test]
fn read_only_tool_results_go_back_in_one_user_message_in_order() {
    let fake = Fake::new();
    let raw = json!([
        {"type": "text", "text": "let me check"},
        {"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "a"}},
        {"type": "tool_use", "id": "t2", "name": "list_dir", "input": {"path": "."}}
    ]);
    fake.push(Reply {
        steps: vec![Step::Emit(StreamEvent::TextDelta("let me check".into()))],
        turn: turn(
            vec![
                Block::Text("let me check".into()),
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: json!({"path": "a"}),
                },
                Block::ToolUse {
                    id: "t2".into(),
                    name: "list_dir".into(),
                    input: json!({"path": "."}),
                },
            ],
            StopReason::ToolUse,
            Some(raw.clone()),
        ),
    });
    fake.push(Reply::text(&["done"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "look");
    // Answer the second call first: the results still go back in call order.
    let requests = collect_until(&mut pane, "both calls", |p| {
        p.chats()[0].run.calls.len() == 2
    });
    let names: Vec<&str> = requests
        .iter()
        .filter_map(|r| match r {
            Request::AgentTool { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        ["read_file", "list_dir"],
        "read-only calls run at once"
    );
    let id = active_id(&pane);
    answer(&mut pane, id, "t2", true, "a/\nb.rs");
    assert_eq!(fake.requests().len(), 1, "one call is still open");
    answer(&mut pane, id, "t1", true, "fn main() {}");
    wait_idle(&mut pane);

    let requests = fake.requests();
    assert_eq!(requests.len(), 2, "the loop continued once");
    let sent = &requests[1].messages;
    assert_eq!(sent.len(), 3);
    assert_eq!(
        sent[1].provider_raw,
        Some(raw),
        "the assistant turn is sent unchanged"
    );
    assert_eq!(sent[2].role, Role::User);
    assert_eq!(
        results_of(&sent[2]),
        vec![
            ("t1".to_string(), "fn main() {}".to_string(), false),
            ("t2".to_string(), "a/\nb.rs".to_string(), false),
        ],
        "every call answered in one user message, in order"
    );
    assert_eq!(replies(&pane), ["let me check", "done"]);
    let tools: Vec<String> = pane.chats()[0]
        .view
        .iter()
        .filter_map(|i| match i {
            ViewItem::Tool { label, .. } => Some(label.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["read_file a", "list_dir ."]);
    assert_eq!(pane.chats()[0].log.len(), 2, "both calls are logged");
}

#[test]
fn error_results_are_marked_as_errors() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "read_file",
        json!({"path": "nope"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "read it");
    serve_tools(&mut pane, |_, _| {
        (false, "cannot read nope: not found".into())
    });
    let sent = &fake.requests()[1].messages;
    let results = results_of(&sent[2]);
    assert!(results[0].2, "is_error is set");
    assert_eq!(results[0].1, "cannot read nope: not found");
}

#[test]
fn invalid_json_and_schema_mismatch_are_errors_and_never_run() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![
        ("t1", "read_file", Value::Null),
        ("t2", "read_file", json!({"path": 7})),
        ("t3", "read_file", json!({"path": "a.rs"})),
    ]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "go");
    let mut ran = Vec::new();
    serve_tools(&mut pane, |name, input| {
        ran.push(input.clone());
        (true, format!("{name} ran"))
    });
    assert_eq!(
        ran,
        vec![json!({"path": "a.rs"})],
        "only the valid call runs"
    );
    let results = results_of(&fake.requests()[1].messages[2]);
    assert_eq!(results.len(), 3, "every call got a result");
    assert_eq!(
        results[0],
        ("t1".into(), crate::chat::INVALID_JSON.into(), true)
    );
    assert!(results[1].1.contains("input.path"), "{:?}", results[1]);
    assert!(results[1].2);
    assert_eq!(results[2].1, "read_file ran");
    assert!(!results[2].2);
    assert_eq!(pane.chats()[0].log.len(), 3);
}

#[test]
fn a_refusal_or_cut_off_turn_with_tool_calls_runs_nothing() {
    let fake = Fake::new();
    fake.push(Reply::turn(turn(
        vec![
            Block::Text("I will delete it".into()),
            Block::ToolUse {
                id: "t1".into(),
                name: "run_command".into(),
                input: json!({"command": "rm -rf ."}),
            },
        ],
        StopReason::Refusal {
            category: None,
            explanation: None,
        },
        None,
    )));
    fake.push(Reply::turn(turn(
        vec![Block::ToolUse {
            id: "t2".into(),
            name: "read_file".into(),
            input: json!({"path": "a"}),
        }],
        StopReason::MaxTokens,
        None,
    )));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "bad");
    let requests = collect_until(&mut pane, "refusal", idle);
    assert!(
        requests
            .iter()
            .all(|r| !matches!(r, Request::AgentTool { .. } | Request::AgentPreview { .. })),
        "{requests:?}"
    );
    assert!(pane.chats()[0].run.calls.is_empty());
    send(&mut pane, "long");
    let requests = collect_until(&mut pane, "cut off", idle);
    assert!(requests
        .iter()
        .all(|r| !matches!(r, Request::AgentTool { .. })));
    assert!(has_notice(&pane, "reply cut off"));
}

#[test]
fn the_round_cap_is_configurable_and_stops_with_a_note() {
    let fake = Fake::new();
    for _ in 0..4 {
        fake.push(tool_turn(vec![("t", "read_file", json!({"path": "a"}))]));
    }
    let mut pane = fake_pane(&fake);
    pane.configure("[agent]\nmax_tool_rounds = 3\n", std::path::Path::new("/w"))
        .unwrap();
    send(&mut pane, "loop");
    serve_tools(&mut pane, |_, _| (true, "x".into()));
    assert_eq!(fake.requests().len(), 4, "three rounds, then the stop");
    let last = pane.chats()[0].messages.last().unwrap();
    assert_eq!(last.provider_raw, None);
    assert!(has_notice(&pane, "more than 3 tool rounds"));
    assert!(pane
        .configure("[agent]\nmax_tool_rounds = 0\n", std::path::Path::new("/w"))
        .is_err());
}

#[test]
fn a_long_result_reaches_the_model_cut_with_a_note() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![("t1", "read_file", json!({"path": "big"}))]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "big");
    serve_tools(&mut pane, |_, _| (true, "x".repeat(31_000)));
    let content = &results_of(&fake.requests()[1].messages[2])[0].1;
    assert!(
        content.ends_with("… truncated, 1000 more chars"),
        "{}",
        &content[content.len() - 60..]
    );
}

#[test]
fn consecutive_user_messages_are_merged_in_the_request() {
    let fake = Fake::new();
    let (gate_tx, gate_rx) = channel::<()>();
    fake.push(Reply {
        steps: vec![
            Step::Emit(StreamEvent::ThinkingDelta("hmm".into())),
            Step::Wait(gate_rx),
        ],
        turn: turn(
            vec![Block::Thinking {
                text: "hmm".into(),
                raw: json!({"type": "thinking", "thinking": "hmm", "signature": "s"}),
            }],
            StopReason::EndTurn,
            None,
        ),
    });
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "first");
    wait_until(&mut pane, "thinking", |p| p.chats()[0].run.thinking);
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    wait_idle(&mut pane);
    drop(gate_tx);
    send(&mut pane, "second");
    wait_idle(&mut pane);
    let sent = &fake.requests()[1].messages;
    assert_eq!(sent.len(), 1, "the two user messages are one: {sent:?}");
    assert_eq!(sent[0].blocks.len(), 2);
}

#[test]
fn a_write_call_waits_for_enter_and_the_preview_fills_its_card() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "edit_file",
        json!({"path": "a.rs", "old_text": "x", "new_text": "y"}),
    )]));
    fake.push(Reply::text(&["done"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "edit");
    let requests = collect_until(&mut pane, "the card", |p| p.chats()[0].awaiting().is_some());
    let id = active_id(&pane);
    assert!(
        requests
            .iter()
            .any(|r| matches!(r, Request::AgentPreview { name, .. } if name == "edit_file")),
        "the app is asked for the preview: {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|r| matches!(r, Request::AgentTool { .. })),
        "nothing runs yet"
    );
    assert!(pane.wants_esc(), "a card takes Esc");
    let mut ctx = Ctx::new();
    pane.handle_event(
        &PaneEvent::AgentPreview {
            review: None,
            chat_id: id,
            call_id: "t1".into(),
            lines: vec!["@@ line 1 @@".into(), "-x".into(), "+y".into()],
        },
        &mut ctx,
    );
    let shown = screen(&mut pane, 60, 14);
    assert!(
        shown.contains("╭─ edit_file a.rs"),
        "the card is drawn:\n{shown}"
    );
    assert!(shown.contains("-x") && shown.contains("+y"), "{shown}");
    assert!(
        shown.contains("[Approve]")
            && shown.contains("[Reject]")
            && shown.contains("[Approve all]")
    );

    let mut ctx = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
    let requests = ctx.take_requests();
    assert!(
        requests
            .iter()
            .any(|r| matches!(r, Request::AgentTool { call_id, .. } if call_id == "t1")),
        "Enter approves and asks the app to run it: {requests:?}"
    );
    assert!(screen(&mut pane, 60, 14).contains("✓ edit_file a.rs (approved)"));
}

#[test]
fn esc_rejects_the_card_and_the_model_gets_an_error() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "write_file",
        json!({"path": "a.rs", "content": "x"}),
    )]));
    fake.push(Reply::text(&["ok, I will not"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "write");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    let ctx = press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        ctx.is_empty(),
        "Esc rejects the card, it does not reach the menu"
    );
    wait_idle(&mut pane);
    let results = results_of(&fake.requests()[1].messages[2]);
    assert_eq!(
        results,
        vec![("t1".into(), "the user rejected this call".into(), true)]
    );
    assert!(screen(&mut pane, 60, 14).contains("✗ write_file a.rs (rejected)"));
    assert_eq!(pane.chats()[0].log.last().unwrap().decision, "rejected");
}

#[test]
fn r_takes_a_reason_that_enter_sends_with_the_rejection() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "run_command",
        json!({"command": "cargo test"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "test");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    press(&mut pane, KeyCode::Char('r'), KeyModifiers::NONE);
    type_text(&mut pane, "run only the parser tests");
    press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut pane);
    let results = results_of(&fake.requests()[1].messages[2]);
    assert_eq!(
        results[0].1,
        "the user rejected this call: run only the parser tests"
    );
    assert!(results[0].2);
}

#[test]
fn a_approves_the_tool_for_the_chat_and_later_calls_skip_the_card() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "edit_file",
        json!({"path": "a.rs", "old_text": "x", "new_text": "y"}),
    )]));
    fake.push(tool_turn(vec![(
        "t2",
        "edit_file",
        json!({"path": "b.rs", "old_text": "x", "new_text": "y"}),
    )]));
    fake.push(Reply::text(&["done"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "two edits");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    let mut ctx = press(&mut pane, KeyCode::Char('a'), KeyModifiers::NONE);
    let mut served = Vec::new();
    let mut answer_with = |name: &str, input: &Value| {
        served.push(format!("{name} {}", input["path"]));
        (true, "ok".to_string())
    };
    serve(&mut pane, ctx.take_requests(), &mut answer_with);
    serve_tools(&mut pane, &mut answer_with);
    assert_eq!(served, [r#"edit_file "a.rs""#, r#"edit_file "b.rs""#]);
    assert!(pane.chats()[0].approve_all.contains("edit_file"));
    let shown = screen(&mut pane, 60, 20);
    assert!(shown.contains("(approved all)"), "{shown}");
}

#[test]
fn clicking_the_reject_button_rejects_the_call() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "write_file",
        json!({"path": "a.rs", "content": "x"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "write");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    let shown = screen(&mut pane, 60, 14);
    let (row, column) = shown
        .lines()
        .enumerate()
        .find_map(|(y, line)| line.find("[Reject]").map(|x| (y as u16, x as u16 + 1)))
        .expect("the Reject button is drawn");
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    pane.handle_mouse(click, &mut Ctx::new());
    wait_idle(&mut pane);
    assert!(results_of(&fake.requests()[1].messages[2])[0].2);
}

#[test]
fn agent_log_opens_the_decisions_of_the_chat() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "read_file",
        json!({"path": "a.rs"}),
    )]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "look");
    serve_tools(&mut pane, |_, _| (true, "fn main() {}".into()));
    let mut ctx = Ctx::new();
    assert!(pane.run_command("agent.log", &[], &mut ctx));
    let requests = ctx.take_requests();
    let text = requests
        .iter()
        .find_map(|r| match r {
            Request::OpenScratch { text, .. } => Some(text.clone()),
            _ => None,
        })
        .expect("a scratch buffer");
    assert!(text.contains("read_file"), "{text}");
    assert!(
        text.contains("auto") && text.contains("fn main() {}"),
        "{text}"
    );
}

#[test]
fn compare_skips_missing_deferred_credentials_without_abandoning_other_chats() {
    let fake = Fake::new();
    fake.push(Reply::text(&["ok"]));
    let mut pane = AgentPane::with_factory(fake.factory(&["claude", "gemini", "openrouter"]));
    pane.configure(
        "[providers.missing]\nkind='openai'\nbase_url='https://example.org'\nmodel='demo'\napi_key_command=['robotou-no-such-test-command']",
        std::path::Path::new("/work"),
    ).unwrap();
    assert_eq!(pane.palette_values("agent.provider"), ["openai"]);
    let mut ctx = Ctx::new();
    assert!(pane.run_command("agent.compare", &["hello".into()], &mut ctx));
    assert_eq!(pane.chats().len(), 2);
    assert_eq!(pane.active_index(), 1);
    wait_idle(&mut pane);
    assert_eq!(fake.requests().len(), 1);
    assert!(ctx
        .take_requests()
        .iter()
        .any(|request| matches!(request, Request::Notify(m) if m.contains("missing"))));
}

#[test]
fn compare_opens_a_chat_for_each_buildable_provider() {
    let fake = Fake::new();
    let mut pane = AgentPane::with_factory(fake.factory(&["openai"]));
    let mut ctx = Ctx::new();
    assert!(pane.run_command(
        "agent.remote_mode",
        &["dev:/private".into(), "unix".into()],
        &mut ctx
    ));
    assert!(pane.run_command("agent.remote_on", &[], &mut ctx));
    for _ in 0..4 {
        fake.push(Reply::text(&["ok"]));
    }
    assert!(pane.run_command(
        "agent.compare",
        &["explain".into(), "this".into()],
        &mut ctx
    ));
    let notes = ctx.take_requests();
    let message = match &notes[0] {
        Request::Notify(m) => m.clone(),
        other => panic!("expected a status line, got {other:?}"),
    };
    assert!(message.contains("skipped: openai"), "{message}");
    let providers: Vec<&str> = pane.chats().iter().map(|c| c.provider.as_str()).collect();
    assert_eq!(
        providers,
        ["claude", "claude", "ollama", "gemini", "openrouter"]
    );
    assert!(!providers.contains(&"openai"));
    assert!(pane.chats()[1..].iter().all(|c| c
        .view
        .iter()
        .any(|i| matches!(i, ViewItem::User { text, .. } if text == "explain this"))));
    wait_until(&mut pane, "all compared requests finish", |p| {
        p.chats().iter().all(|chat| !chat.is_busy())
    });
    assert_eq!(fake.requests().len(), 4);
    for req in fake.requests() {
        assert!(!req.system.contains("dev:/private"));
        assert!(!req.tools.iter().any(|t| t.name == "read_file"));
    }
    let mut ctx = Ctx::new();
    assert!(pane.run_command("agent.compare", &[], &mut ctx));
    assert!(matches!(ctx.take_requests()[0], Request::Notify(ref m) if m.contains("usage")));
}

#[test]
fn the_model_row_is_compact_in_a_narrow_dock() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let shown = screen(&mut pane, 30, 4);
    let row = shown.lines().nth(1).unwrap();
    assert!(row.starts_with("◆ claude-opus-5-5 · med"), "{row}");
    insta::assert_snapshot!(screen(&mut pane, 30, 4));
}

#[test]
fn the_approval_card_snapshot() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "edit_file",
        json!({"path": "src/main.rs", "old_text": "old", "new_text": "new"}),
    )]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "edit");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    let mut ctx = Ctx::new();
    pane.handle_event(
        &PaneEvent::AgentPreview {
            review: None,
            chat_id: active_id(&pane),
            call_id: "t1".into(),
            lines: vec![
                "@@ line 3 @@".into(),
                " fn main() {".into(),
                "-    old();".into(),
                "+    new();".into(),
                " }".into(),
            ],
        },
        &mut ctx,
    );
    insta::assert_snapshot!(screen(&mut pane, 60, 12));
}

#[test]
fn the_action_log_is_saved_with_the_chat() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![("t1", "list_dir", json!({"path": "."}))]));
    fake.push(Reply::text(&["ok"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "dir");
    serve_tools(&mut pane, |_, _| (true, "a/".into()));
    let saved = pane.save_state();
    let back = AgentPane::restore(&saved, fake.factory(&[]));
    assert_eq!(back.chats()[0].log, pane.chats()[0].log);
    assert_eq!(back.chats()[0].log[0].tool, "list_dir");
}

#[test]
fn web_calls_wait_for_approval_and_the_card_names_the_query() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "web_search",
        json!({"query": "rust tui"}),
    )]));
    fake.push(Reply::text(&["ok, I will not search"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "search");
    let requests = collect_until(&mut pane, "the card", |p| p.chats()[0].awaiting().is_some());
    assert!(
        !requests
            .iter()
            .any(|r| matches!(r, Request::AgentTool { .. })),
        "nothing runs before approval"
    );
    let shown = screen(&mut pane, 60, 14);
    assert!(shown.contains("web_search: rust tui"), "{shown}");
    let ctx = press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    assert!(ctx.is_empty(), "Esc rejects the card");
    wait_idle(&mut pane);
    let results = results_of(&fake.requests()[1].messages[2]);
    assert_eq!(
        results,
        vec![("t1".into(), "the user rejected this call".into(), true)]
    );
}

#[test]
fn approve_all_lets_later_read_page_calls_skip_the_card() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "read_page",
        json!({"url": "https://a.test/one"}),
    )]));
    fake.push(tool_turn(vec![(
        "t2",
        "read_page",
        json!({"url": "https://a.test/two"}),
    )]));
    fake.push(Reply::text(&["done"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "two pages");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    let mut ctx = press(&mut pane, KeyCode::Char('a'), KeyModifiers::NONE);
    let mut served = Vec::new();
    let mut answer_with = |name: &str, input: &Value| {
        served.push(format!("{name} {}", input["url"]));
        (true, "page".to_string())
    };
    serve(&mut pane, ctx.take_requests(), &mut answer_with);
    serve_tools(&mut pane, &mut answer_with);
    assert_eq!(
        served,
        [
            r#"read_page "https://a.test/one""#,
            r#"read_page "https://a.test/two""#
        ]
    );
    assert!(pane.chats()[0].approve_all.contains("read_page"));
}

/// A mouse event at `(column, row)` of the pane; `triple` marks a third press in a row.
fn mouse(pane: &mut AgentPane, kind: MouseEventKind, column: u16, row: u16, triple: bool) -> Ctx {
    let mut ctx = Ctx::new();
    ctx.set_triple_click(triple);
    pane.handle_mouse(
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
        &mut ctx,
    );
    ctx
}

/// The row of the first screen line containing `needle`.
fn row_of(shown: &str, needle: &str) -> u16 {
    shown
        .lines()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{shown}")) as u16
}

#[test]
fn a_tool_line_shows_its_arguments_and_result_on_a_click() {
    let fake = Fake::new();
    fake.push(tool_turn(vec![(
        "t1",
        "read_file",
        json!({"path": "a.rs"}),
    )]));
    fake.push(Reply::text(&["done"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "read");
    serve_tools(&mut pane, |_, _| (true, "fn main() {}\nsecond line".into()));
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 60, 16);
    assert!(!shown.contains("path: a.rs"), "folded at first:\n{shown}");
    let row = row_of(&shown, "read_file");
    let left = MouseEventKind::Down(MouseButton::Left);
    assert!(pane.tooltip(4, row).unwrap()[0].contains("shows"));

    mouse(&mut pane, left, 4, row, false);
    mouse(
        &mut pane,
        MouseEventKind::Up(MouseButton::Left),
        4,
        row,
        false,
    );
    let shown = screen(&mut pane, 60, 16);
    assert!(
        shown.contains("    path: a.rs")
            && shown.contains("    → fn main() {}")
            && shown.contains("      second line"),
        "the arguments, then the result:\n{shown}"
    );
    assert!(pane.selection_text().is_none(), "a click selects nothing");
    assert!(pane.tooltip(4, row).unwrap()[0].contains("hides"));
    mouse(&mut pane, left, 4, row, false);
    assert!(
        !screen(&mut pane, 60, 16).contains("path: a.rs"),
        "a second click folds it"
    );
}

#[test]
fn dragging_over_the_messages_selects_text_that_ctrl_c_copies() {
    let fake = Fake::new();
    fake.push(Reply::text(&["first line of the reply"]));
    let mut pane = fake_pane(&fake);
    send(&mut pane, "hello there");
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 60, 14);
    let you = row_of(&shown, "╭ you") + 1;
    assert!(shown.contains("╭ you") && shown.contains("◆ Assistant"));
    let reply = row_of(&shown, "first line");
    let left = MouseEventKind::Down(MouseButton::Left);
    let drag = MouseEventKind::Drag(MouseButton::Left);

    // From "hello" to the end of "first", across lines.
    let x = 0;
    mouse(&mut pane, left, x, you, false);
    mouse(&mut pane, drag, 5, reply, false);
    mouse(
        &mut pane,
        MouseEventKind::Up(MouseButton::Left),
        5,
        reply,
        false,
    );
    let text = pane
        .selection_text()
        .unwrap_or_else(|| panic!("nothing selected from ({x}, {you}) to (7, {reply}):\n{shown}"));
    assert!(
        text.starts_with("hello there") && text.ends_with("first"),
        "{text:?}"
    );
    let shown_after = {
        let area = Rect::new(0, 0, 60, 14);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        buf
    };
    assert!(
        shown_after[(x, you)]
            .style()
            .add_modifier
            .contains(ratatui::style::Modifier::REVERSED),
        "the selection is drawn reversed"
    );
    assert_eq!(pane.context_menu()[0].command, "agent.copy".into());
    let mut ctx = press(&mut pane, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(
        ctx.take_requests()
            .iter()
            .any(|r| matches!(r, Request::Notify(m) if m.starts_with("Copied"))),
        "Ctrl+C copies"
    );

    // A triple click takes a whole line; a plain click drops the selection.
    mouse(&mut pane, left, 2, reply, true);
    assert_eq!(pane.selection_text().unwrap(), "first line of the reply");
    mouse(&mut pane, left, 2, reply, false);
    mouse(
        &mut pane,
        MouseEventKind::Up(MouseButton::Left),
        2,
        reply,
        false,
    );
    assert!(pane.selection_text().is_none());
    assert_eq!(pane.context_menu()[0].label, "Copy last reply");
    press(&mut pane, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(
        pane.copied_text().as_deref(),
        Some("first line of the reply")
    );
}

#[test]
fn copy_buttons_keep_markdown_and_chat_copy_excludes_attachments_and_other_chats() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let reply = "**你好**\n```rust\nlet long_name = 123456789;\n```";
    fake.push(Reply::text(&[reply]));
    deliver(&mut pane, "a question", &[("a.rs", "private attachment")]);
    wait_idle(&mut pane);
    let shown = screen(&mut pane, 24, 24);
    for (header, expected) in [("╭ you", "a question"), ("◆ Assistant", reply)] {
        let row = row_of(&shown, header);
        let x = shown
            .lines()
            .nth(row as usize)
            .unwrap()
            .chars()
            .position(|c| c == '[')
            .unwrap();
        mouse(
            &mut pane,
            MouseEventKind::Down(MouseButton::Left),
            x as u16 + 1,
            row,
            false,
        );
        assert_eq!(pane.copied_text().as_deref(), Some(expected));
    }
    pane.run_command("agent.copy_chat", &[], &mut Ctx::new());
    let text = pane.copied_text().unwrap();
    assert!(
        text.contains("a question") && text.contains(reply) && !text.contains("private attachment")
    );
    pane.new_chat(None).unwrap();
    let mut ctx = Ctx::new();
    pane.run_command("agent.copy_chat", &[], &mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(), [Request::Notify(m)] if m == "No messages to copy")
    );
}

#[test]
fn in_a_remote_workspace_the_prompt_names_the_host_and_its_shell() {
    let fake = Fake::new();
    let reply = || Reply::text(&["ok"]);
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    let windows = ["dev:/C:/work/app".to_string(), "windows".to_string()];
    assert!(pane.run_command("agent.remote_mode", &windows, &mut ctx));
    fake.push(reply());
    send(&mut pane, "where am I");
    wait_idle(&mut pane);
    assert!(fake.requests()[0]
        .system
        .contains("run_command and job_output use the local machine"));
    assert!(!fake.requests()[0].system.contains("dev:/"));
    assert!(!fake.requests()[0]
        .tools
        .iter()
        .any(|t| t.name == "read_file"));
    assert!(pane.run_command("agent.remote_on", &[], &mut ctx));
    assert!(pane.run_command("agent.command_mode", &["workspace".into()], &mut ctx));
    fake.push(reply());
    send(&mut pane, "where now");
    wait_idle(&mut pane);
    let system = fake.requests()[1].system.clone();
    assert!(
        system.contains("Project root: dev:/C:/work/app (a remote workspace"),
        "{system}"
    );
    assert!(
        system.contains("Windows (run_command runs in cmd)"),
        "{system}"
    );

    fake.push(reply());
    send(&mut pane, "next task");
    wait_idle(&mut pane);
    assert!(fake.requests()[2]
        .tools
        .iter()
        .any(|t| t.name == "read_file"));
    pane.new_chat(None).unwrap();
    assert!(!pane.remote_access());
    fake.push(reply());
    send(&mut pane, "new chat");
    wait_idle(&mut pane);
    assert!(!fake.requests()[3]
        .tools
        .iter()
        .any(|t| matches!(t.name.as_str(), "read_file" | "run_command")));
    assert!(!fake.requests()[3].system.contains("dev:/"));
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    assert!(pane.remote_access());
    let granted = pane.shell_chat();
    pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
    assert!(!pane.remote_allowed(granted));
    assert!(!pane.remote_access());
    assert!(pane.run_command("agent.remote_on", &[], &mut ctx));
    assert!(pane.run_command("agent.remote_off", &[], &mut ctx));
    assert!(!pane.remote_access());
    fake.push(tool_turn(vec![(
        "unexpected",
        "read_file",
        json!({"path":"README.md"}),
    )]));
    fake.push(reply());
    send(&mut pane, "blocked read");
    wait_idle(&mut pane);
    assert_eq!(fake.requests().len(), 6);
    // Closed: this machine again.
    assert!(pane.run_command("agent.remote_mode", &[], &mut ctx));
    fake.push(reply());
    send(&mut pane, "and now");
    wait_idle(&mut pane);
    let system = fake.requests()[6].system.clone();
    assert!(!system.contains("remote workspace"), "{system}");
    assert!(
        system.contains(&format!("Operating system: {}.", std::env::consts::OS)),
        "{system}"
    );
}

#[test]
fn draft_files_page_and_remove_by_original_index_without_sending() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let refs = (0..13)
        .map(|i| robotou_core::AgentDraftReference::File {
            path: format!("note-{i:02}.md"),
            workspace_generation: 1,
            len: 1,
            modified: None,
            image: false,
        })
        .collect();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::AgentDraftAdd(refs), &mut ctx);
    let first = screen(&mut pane, 60, 18);
    assert!(
        first.contains("1–5/13") && first.contains("note-00.md"),
        "{first}"
    );
    press(&mut pane, KeyCode::F(6), KeyModifiers::SHIFT);
    let last = screen(&mut pane, 60, 18);
    assert!(
        last.contains("11–13/13") && last.contains("note-12.md"),
        "{last}"
    );
    let click = |pane: &mut AgentPane, column: u16, row: u16| {
        pane.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut Ctx::new(),
        );
    };
    let (row, line) = last
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("note-11.md"))
        .unwrap();
    click(
        &mut pane,
        line.chars().position(|c| c == '×').unwrap() as u16,
        row as u16,
    );
    let after = screen(&mut pane, 60, 18);
    assert!(
        !after.contains("note-11.md") && after.contains("note-12.md"),
        "{after}"
    );
    let row = after.lines().position(|l| l.contains("11–12/12")).unwrap();
    click(&mut pane, 1, row as u16);
    assert!(screen(&mut pane, 60, 18).contains("6–10/12"));
    press(&mut pane, KeyCode::F(6), KeyModifiers::NONE);
    assert!(screen(&mut pane, 60, 18).contains("11–12/12"));
    for (w, h) in [(12, 5), (24, 8), (60, 18)] {
        screen(&mut pane, w, h);
    }
    assert!(fake.requests().is_empty());
    assert!(ctx.take_requests().is_empty());
}

#[test]
fn draft_files_and_page_are_scoped_to_chat_and_removing_last_page_clamps() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let mut ctx = Ctx::new();
    type_text(&mut pane, "first");
    press(&mut pane, KeyCode::Enter, KeyModifiers::SHIFT);
    type_text(&mut pane, "second");
    let refs: Vec<_> = (0..11)
        .map(|index| robotou_core::AgentDraftReference::File {
            path: format!("docs/file-{index}.md"),
            workspace_generation: 7,
            len: 1,
            modified: None,
            image: false,
        })
        .collect();
    for _ in 0..2 {
        pane.handle_event(&PaneEvent::AgentDraftAdd(refs.clone()), &mut ctx);
    }
    assert_eq!(pane.chats()[0].input, "first\nsecond");
    assert_eq!(pane.chats()[0].draft_references, refs);
    screen(&mut pane, 55, 20);
    press(&mut pane, KeyCode::F(6), KeyModifiers::SHIFT);
    assert!(screen(&mut pane, 55, 20).contains("11–11/11"));
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    type_text(&mut pane, "different chat");
    assert!(pane.chats()[1].draft_references.is_empty());
    // The empty chat also explains the @file syntax.
    assert!(!screen(&mut pane, 55, 20).contains("docs/file-"));
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    assert!(screen(&mut pane, 55, 20).contains("11–11/11"));
    assert!(pane.run_command("agent.remove_last_reference", &[], &mut ctx));
    assert!(screen(&mut pane, 55, 20).contains("6–10/10"));
    assert_eq!(pane.chats()[1].input, "different chat");
    assert_eq!(pane.chats()[0].input, "first\nsecond");
    assert!(fake.requests().is_empty());
}

#[test]
fn draft_files_are_deduplicated_and_only_enter_sends_the_structured_request() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let reference = robotou_core::AgentDraftReference::File {
        path: "docs/设计 说明.md".into(),
        workspace_generation: 3,
        len: 32,
        modified: None,
        image: false,
    };
    let mut ctx = Ctx::new();
    pane.handle_event(
        &PaneEvent::AgentDraftAdd(vec![reference.clone(), reference.clone()]),
        &mut ctx,
    );
    assert!(ctx.take_requests().is_empty());
    type_text(&mut pane, "review");
    let requests = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE).take_requests();
    assert_eq!(
        requests,
        [Request::AgentSendWithReferences {
            text: "review".into(),
            references: vec![reference],
        }]
    );
    assert!(pane.run_command("agent.remove_last_reference", &[], &mut ctx));
    let requests = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE).take_requests();
    assert_eq!(
        requests,
        [Request::AgentSend {
            text: "review".into()
        }]
    );
}

#[test]
fn command_review_never_inherits_a_grant_and_waits_for_the_actual_target() {
    use robotou_core::pane::AgentFileReview;
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    pane.chats_mut()[0].approve_all.insert("run_command".into());
    fake.push(tool_turn(vec![(
        "cmd",
        "run_command",
        json!({"command":"pwd"}),
    )]));
    fake.push(Reply::text(&["done"]));
    send(&mut pane, "where");
    let requests = collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    assert!(matches!(
        requests.as_slice(),
        [Request::AgentPreview { .. }]
    ));
    let chat_id = active_id(&pane);
    for review in [None, Some(AgentFileReview::Unavailable("offline".into()))] {
        pane.handle_event(
            &PaneEvent::AgentPreview {
                chat_id,
                call_id: "cmd".into(),
                lines: vec!["offline".into()],
                review,
            },
            &mut Ctx::new(),
        );
        let shown = screen(&mut pane, 32, 20);
        assert!(
            shown.contains("[Reject]") && !shown.contains("[Run once]"),
            "{shown}"
        );
        assert!(!shown.contains("This action only"));
        assert!(!pane.hints().iter().any(|(k, _)| k == "a"));
        let mut ctx = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        if shown.contains("[Retry review]") {
            assert!(matches!(
                ctx.take_requests().as_slice(),
                [Request::AgentPreview { .. }]
            ));
        } else {
            assert!(shown.contains("Preparing review") && ctx.is_empty());
        }
    }
    pane.handle_event(
        &PaneEvent::AgentPreview {
            chat_id,
            call_id: "cmd".into(),
            lines: vec!["offline".into()],
            review: Some(AgentFileReview::Unavailable("offline".into())),
        },
        &mut Ctx::new(),
    );
    let row = row_of(&screen(&mut pane, 24, 20), "[Retry review]");
    let mut ctx = mouse(
        &mut pane,
        MouseEventKind::Down(MouseButton::Left),
        3,
        row,
        false,
    );
    assert!(matches!(
        ctx.take_requests().as_slice(),
        [Request::AgentPreview { .. }]
    ));
    assert!(pane.chats()[0].awaiting().is_some());
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    wait_idle(&mut pane);
    assert_eq!(pane.chats()[0].log[0].decision, "rejected");
}

#[test]
fn command_review_long_details_mouse_once_and_exit_status_survive_restore() {
    use robotou_core::pane::AgentFileReview;
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let command = format!("{}echo tail", "pwd\n".repeat(52));
    fake.push(tool_turn(vec![(
        "cmd",
        "run_command",
        json!({"command":command}),
    )]));
    fake.push(Reply::text(&["done"]));
    send(&mut pane, "check");
    collect_until(&mut pane, "card", |p| p.chats()[0].awaiting().is_some());
    let chat_id = active_id(&pane);
    let mut lines = vec![
        "SSH · dev".into(),
        "Directory · /work".into(),
        "Timeout · 60s".into(),
    ];
    lines.extend(command.lines().map(String::from));
    pane.handle_event(
        &PaneEvent::AgentPreview {
            chat_id,
            call_id: "cmd".into(),
            lines,
            review: Some(AgentFileReview::Command([9; 32])),
        },
        &mut Ctx::new(),
    );
    assert!(press(&mut pane, KeyCode::Char('a'), KeyModifiers::NONE).is_empty());
    let keys = press(&mut pane, KeyCode::Char('d'), KeyModifiers::NONE).take_requests();
    assert!(
        matches!(keys.as_slice(), [Request::OpenScratch { text,.. }] if text.ends_with("echo tail") && text.contains("/work"))
    );
    assert!(pane
        .context_menu()
        .iter()
        .any(|i| i.label == "Command details"));
    assert!(pane
        .menu()
        .iter()
        .any(|i| i.command.as_str() == "agent.log"));
    let shown = screen(&mut pane, 20, 14);
    assert!(
        shown.contains("echo tail") && !shown.contains("Approve all"),
        "{shown}"
    );
    let row = row_of(&shown, "[Run once]");
    let click = MouseEventKind::Down(MouseButton::Left);
    let requests = mouse(&mut pane, click, 4, row, false).take_requests();
    assert!(
        matches!(
            requests.as_slice(),
            [Request::AgentTool {
                review: Some(AgentFileReview::Command(_)),
                ..
            }]
        ),
        "{requests:?}"
    );
    assert!(mouse(&mut pane, click, 4, row, false).is_empty());
    assert!(screen(&mut pane, 48, 14).contains("Awaiting result"));
    let mut interrupted = AgentPane::restore(&pane.save_state(), fake.factory(&[]));
    assert!(screen(&mut interrupted, 48, 14).contains("Status unknown"));
    assert!(interrupted.chats()[0].awaiting().is_none());
    answer(&mut pane, chat_id, "cmd", true, "exit code 7\nexample");
    wait_idle(&mut pane);
    let mut back = AgentPane::restore(&pane.save_state(), fake.factory(&[]));
    assert!(screen(&mut back, 48, 14).contains("Exit code 7"));
    let entry = &back.chats()[0].log[0];
    let command = entry.command.as_ref().unwrap();
    assert!(!entry.ok && command.elapsed_ms.is_some());
    assert_eq!(command.context[0], "SSH · dev");
    let mut ctx = Ctx::new();
    back.run_command("agent.log", &[], &mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(), [Request::OpenScratch { text,.. }]
        if text.contains("Exit code 7") && text.contains("$ pwd") && !text.contains("timeout_secs"))
    );
}

#[test]
fn command_review_two_identical_calls_require_two_decisions_and_log_the_disconnect() {
    use robotou_core::pane::AgentFileReview;
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    fake.push(tool_turn(vec![
        ("one", "run_command", json!({"command":"pwd"})),
        ("two", "run_command", json!({"command":"pwd"})),
    ]));
    fake.push(Reply::text(&["done"]));
    send(&mut pane, "inspect twice");
    collect_until(&mut pane, "cards", |p| p.chats()[0].awaiting().is_some());
    let chat_id = active_id(&pane);
    for id in ["one", "two"] {
        pane.handle_event(
            &PaneEvent::AgentPreview {
                chat_id,
                call_id: id.into(),
                lines: vec![
                    "SSH · dev".into(),
                    "Directory · /work".into(),
                    "Timeout · 60s".into(),
                    "$ pwd".into(),
                ],
                review: Some(AgentFileReview::Command([3; 32])),
            },
            &mut Ctx::new(),
        );
    }
    let first = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE).take_requests();
    assert!(matches!(first.as_slice(), [Request::AgentTool { call_id, .. }] if call_id == "one"));
    let mut repeated = Ctx::new();
    let mut held = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    held.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
    pane.handle_key(held, &mut repeated);
    assert!(repeated.is_empty());
    let mut click = Ctx::new();
    click.set_double_click(true);
    let row = row_of(&screen(&mut pane, 52, 28), "[Run once]");
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row,
            modifiers: KeyModifiers::NONE,
        },
        &mut click,
    );
    assert!(click.is_empty());
    assert_eq!(pane.chats()[0].awaiting(), Some(1));
    answer(
        &mut pane,
        chat_id,
        "one",
        false,
        "the connection broke; job 123 keeps running\nexit code 0",
    );
    assert!(screen(&mut pane, 52, 28).contains("Status unknown"));
    press(&mut pane, KeyCode::Char('r'), KeyModifiers::NONE);
    type_text(&mut pane, "already started");
    press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
    wait_idle(&mut pane);
    let mut ctx = Ctx::new();
    pane.run_command("agent.log", &[], &mut ctx);
    let requests = ctx.take_requests();
    let [Request::OpenScratch { text, .. }] = &requests[..] else {
        panic!("missing log")
    };
    assert!(
        text.contains("already started") && text.contains("job 123"),
        "{text}"
    );
    assert!(text.find("rejected").unwrap() < text.find("Status unknown").unwrap());
    assert!(!text.contains("Exit code 0"));
}

#[test]
fn file_history_is_bounded_private_and_confirmations_are_consumed_once() {
    use robotou_core::pane::AgentFileChange;
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let id = active_id(&pane);
    let change = |i: usize, size: usize| AgentFileChange {
        file: format!("/workspace/{i}").into(),
        path: format!("text-{i}"),
        workspace_generation: 77,
        remote_link: None,
        versions: Ok(("original-private".into(), "x".repeat(size).into())),
        undone: false,
    };
    for i in 0..35 {
        pane.agent_file_changed(id, change(i, 4));
    }
    assert_eq!(pane.chats()[0].changes.len(), 24);
    for i in 0..5 {
        pane.agent_file_changed(id, change(i, 1024 * 1024));
    }
    assert_eq!(pane.chats()[0].changes.len(), 3);
    pane.agent_file_changed(id, change(4, 9));
    assert_eq!(pane.chats()[0].changes.len(), 3);
    type_text(&mut pane, "preserve draft");
    pane.run_command("agent.history", &[], &mut Ctx::new());
    let _ = screen(&mut pane, 1, 1);
    let shown = screen(&mut pane, 30, 24);
    assert!(shown.contains("+original-private"), "{shown}");
    press(&mut pane, KeyCode::Char(' '), KeyModifiers::NONE);
    press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
    let saved = pane.save_state();
    assert!(!saved.to_string().contains("original-private"));
    let restored = AgentPane::restore(&saved, fake.factory(&[]));
    assert!(restored.chats()[0].changes.is_empty());
    let req = press(&mut pane, KeyCode::Char('s'), KeyModifiers::CONTROL).take_requests();
    assert_eq!(req, [Request::AgentRestore { chat_id: id }]);
    assert!(pane.take_agent_restore(id + 1).is_empty());
    let selection = pane.take_agent_restore(id);
    assert_eq!(selection.len(), 1);
    assert_eq!(selection[0].path, "text-4");
    assert!(pane.take_agent_restore(id).is_empty());
    assert_eq!(pane.chats()[0].input, "preserve draft");
    assert!(fake.requests().is_empty());
}

#[test]
fn global_composer_context_permissions_and_submit_are_local_until_send() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    pane.enter_global("dev".into(), &[]).unwrap();
    let wide = screen(&mut pane, 82, 14);
    let footer = wide.lines().nth(12).unwrap();
    for (label, expected) in [
        ("+", "agent.context"),
        ("Manual", "agent.permissions"),
        ("Local", "agent.workspace"),
    ] {
        let x = footer.split_once(label).unwrap().0.chars().count() as u16;
        let mut ctx = mouse(
            &mut pane,
            MouseEventKind::Down(MouseButton::Left),
            x,
            12,
            false,
        );
        assert!(
            matches!(ctx.take_requests().as_slice(), [Request::Run{command,..}] if command.as_str()==expected)
        );
    }
    for (input, expected) in [
        ("/model", "agent.choose_model"),
        ("/effort", "agent.choose_effort"),
        ("/permissions", "agent.permissions"),
        ("@", "agent.context"),
        ("/", "agent.actions"),
    ] {
        type_text(&mut pane, input);
        let mut ctx = press(&mut pane, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(ctx.take_requests().as_slice(), [Request::Run{command,..}] if command.as_str()==expected)
        );
    }
    type_text(&mut pane, "长图test");
    screen(&mut pane, 30, 12);
    mouse(
        &mut pane,
        MouseEventKind::Down(MouseButton::Left),
        5,
        9,
        false,
    );
    assert_eq!(pane.chats()[0].cursor, 1);
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut pane, "/home/dev");
    let slim = screen(&mut pane, 18, 12);
    assert!(slim.contains("⋯") && slim.contains("↑"), "{slim}");
    let mut ctx = mouse(
        &mut pane,
        MouseEventKind::Down(MouseButton::Left),
        15,
        10,
        false,
    );
    assert!(
        matches!(ctx.take_requests().as_slice(), [Request::AgentSend{text}] if text=="/home/dev")
    );
    assert!(fake.requests().is_empty());
}

#[test]
fn full_access_cannot_follow_a_binding_or_survive_restore() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    pane.enter_global("dev".into(), &[]).unwrap();
    pane.set_auto_approval(Some([1; 32]), true, &mut Ctx::new());
    assert!(screen(&mut pane, 82, 14).contains("Full access"));
    let mut other = fake_pane(&fake);
    other
        .enter_global("dev".into(), &[pane.save_state()])
        .unwrap();
    assert!(!screen(&mut other, 82, 14).contains("Full access"));
    pane.bind_session(Some("dev")).unwrap();
    assert!(!screen(&mut pane, 82, 14).contains("Full access"));
    pane.set_auto_approval(Some([1; 32]), true, &mut Ctx::new());
    pane.check_auto_approval(pane.shell_chat(), "stale", Some([2; 32]), &mut Ctx::new());
    assert!(!screen(&mut pane, 82, 14).contains("Full access"));
}

#[test]
fn queued_turns_restore_only_as_drafts_and_never_cross_targets() {
    let fake = Fake::new();
    let (tx, rx) = channel();
    fake.push(Reply {
        steps: vec![Step::Wait(rx)],
        turn: turn(vec![Block::Text("ok".into())], StopReason::EndTurn, None),
    });
    let mut pane = fake_pane(&fake);
    send(&mut pane, "first");
    for i in 0..5 {
        type_text(&mut pane, &format!("follow {i}"));
        pane.enqueue(Some([1; 32])).unwrap();
    }
    type_text(&mut pane, "草稿");
    assert!(pane.enqueue(Some([1; 32])).is_err());
    let state = pane.save_state();
    let mut other = fake_pane(&fake);
    other.enter_global("other".into(), &[state]).unwrap();
    assert_eq!(other.chats()[0].input, "草稿");
    assert_eq!(other.chats()[0].cursor, 2);
    assert!(other.next_queued(Some([1; 32])).is_none());
    press(&mut other, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut other, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(other.chats()[0].input, "follow 0");
    tx.send(()).unwrap();
    let req = collect_until(&mut pane, "reply", idle);
    assert!(req
        .iter()
        .any(|r| matches!(r,Request::Run{command,..} if command.as_str()=="agent.queue_next")));
    assert!(pane.next_queued(Some([2; 32])).is_none());
    assert!(pane.next_queued(Some([1; 32])).is_none());
    assert_eq!(pane.chats()[0].queue.len(), 5);
    assert_eq!(fake.requests().len(), 1);
}

#[test]
fn composer_suggestions_only_edit_unicode_drafts_on_tab() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    type_text(&mut pane, "/mo");
    assert!(screen(&mut pane, 60, 12).contains("/model"));
    press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(pane.chats()[0].input, "/model");
    press(&mut pane, KeyCode::Esc, KeyModifiers::NONE);
    type_text(&mut pane, "解释 @资料");
    let (tx, rx) = channel();
    pane.suggest_files(rx);
    tx.send(vec!["目录/资料 表.md".into()]).unwrap();
    pane.tick();
    assert!(screen(&mut pane, 60, 12)
        .replace(' ', "")
        .contains("资料表.md"));
    let mut ctx = press(&mut pane, KeyCode::Tab, KeyModifiers::NONE);
    assert!(
        matches!(ctx.take_requests().as_slice(),[Request::Run{command,args}] if command.as_str()=="agent.attach_candidate" && args[0]=="目录/资料 表.md")
    );
    assert_eq!(pane.chats()[0].input, "解释 ");
    assert!(fake.requests().is_empty());
}

#[test]
fn global_panel_keeps_copy_selection_and_draft_targets_aligned_on_resize() {
    use robotou_core::i18n::{with_lang, Lang};
    with_lang(Lang::ZhCn, || {
        let fake = Fake::new();
        let mut pane = fake_pane(&fake);
        pane.enter_global("dev".into(), &[]).unwrap();
        fake.push(Reply::text(&["**结果**"]));
        send(&mut pane, "中文提问");
        wait_idle(&mut pane);
        pane.handle_event(
            &PaneEvent::AgentDraftAdd(vec![robotou_core::AgentDraftReference::File {
                path: "文档/说明.md".into(),
                workspace_generation: 0,
                len: 1,
                modified: None,
                image: false,
            }]),
            &mut Ctx::new(),
        );
        let left = MouseEventKind::Down(MouseButton::Left);
        for width in [84, 30, 42, 41, 72] {
            let area = Rect::new(3, 4, width, 19);
            let mut buf = Buffer::empty(area);
            pane.render(area, &mut buf, true, &mut Vec::new());
            let locate = |symbol: &str| {
                (0..area.height)
                    .rev()
                    .find_map(|y| {
                        (0..width)
                            .find(|x| buf[(x + area.x, y + area.y)].symbol() == symbol)
                            .map(|x| (x, y))
                    })
                    .unwrap_or_else(|| panic!("missing {symbol} at {width}"))
            };
            let (x, y) = locate("[");
            mouse(&mut pane, left, x + 1, y, false);
            assert_eq!(pane.copied_text().as_deref(), Some("**结果**"));
            let (x, y) = locate("中");
            mouse(&mut pane, left, x, y, false);
            mouse(
                &mut pane,
                MouseEventKind::Drag(MouseButton::Left),
                x + 4,
                y,
                false,
            );
            assert_eq!(pane.selection_text().as_deref(), Some("中文"));
            if width == 72 {
                let (x, y) = locate("×");
                mouse(&mut pane, left, x, y, false);
                assert!(pane.chats()[0].draft_references.is_empty());
            }
        }
        assert_eq!(fake.requests().len(), 1);
    });
}

#[test]
fn streaming_panel_keeps_queue_and_stop_separate() {
    let fake = Fake::new();
    let (_tx, rx) = channel();
    let mut reply = Reply::text(&["working"]);
    reply.steps.push(Step::Wait(rx));
    fake.push(reply);
    let mut pane = fake_pane(&fake);
    pane.enter_global("dev".into(), &[]).unwrap();
    send(&mut pane, "first");
    type_text(&mut pane, "follow up");
    let left = MouseEventKind::Down(MouseButton::Left);
    let footer = screen(&mut pane, 80, 20);
    let row = row_of(&footer, "■");
    let x = |symbol| {
        footer
            .lines()
            .nth(row as usize)
            .unwrap()
            .chars()
            .position(|c| c == symbol)
            .unwrap() as u16
    };
    let mut ctx = mouse(&mut pane, left, x('↑'), row, false);
    assert!(
        matches!(ctx.take_requests().as_slice(), [Request::Run{command,..}] if command.as_str()=="agent.enqueue")
    );
    pane.enqueue(Some([1; 32])).unwrap();
    let queued = screen(&mut pane, 80, 20);
    mouse(&mut pane, left, 2, row_of(&queued, "follow up"), false);
    assert_eq!(pane.chats()[0].input, "follow up");
    assert!(pane.chats()[0].queue.is_empty());
    assert!(pane.chats()[0].is_streaming());
    mouse(&mut pane, left, x('■'), row, false);
    wait_idle(&mut pane);
    assert_eq!(fake.requests().len(), 1);
}
