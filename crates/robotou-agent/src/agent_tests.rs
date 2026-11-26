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

use crate::chat::{ChatState, ViewItem, MAX_AUTO_CONTINUATIONS, TOOLS_DISABLED};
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
    pane.render(area, &mut buf, true);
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
    wait_idle(&mut pane);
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
fn tool_use_continues_with_one_error_message_and_ends() {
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
    let results = &sent[2];
    assert_eq!(results.role, Role::User);
    assert_eq!(
        results.blocks.len(),
        2,
        "every call answered in one user message"
    );
    for block in &results.blocks {
        match block {
            Block::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, TOOLS_DISABLED);
                assert!(*is_error);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }
    assert_eq!(replies(&pane), ["let me check", "done"]);
    let names: Vec<&str> = pane.chats()[0]
        .view
        .iter()
        .filter_map(|i| match i {
            ViewItem::Tool { name } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["read_file", "list_dir"]);
}

#[test]
fn tool_rounds_stop_after_the_limit_without_a_dangling_call() {
    let fake = Fake::new();
    let tool_turn = || {
        turn(
            vec![
                Block::Text("again".into()),
                Block::ToolUse {
                    id: "t".into(),
                    name: "read_file".into(),
                    input: json!({}),
                },
            ],
            StopReason::ToolUse,
            Some(json!([{"type": "tool_use", "id": "t", "name": "read_file", "input": {}}])),
        )
    };
    for _ in 0..=MAX_AUTO_CONTINUATIONS {
        fake.push(Reply::turn(tool_turn()));
    }
    let mut pane = fake_pane(&fake);
    send(&mut pane, "loop");
    wait_idle(&mut pane);

    assert_eq!(
        fake.requests().len(),
        MAX_AUTO_CONTINUATIONS as usize + 1,
        "one request per round, then the loop stops"
    );
    let chat = &pane.chats()[0];
    let last = chat.messages.last().unwrap();
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.provider_raw, None);
    assert_eq!(last.blocks, vec![Block::Text("again".into())]);
    assert!(has_notice(&pane, "more than 3 tool rounds"));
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
fn clicking_the_model_row_cycles_the_provider() {
    let fake = Fake::new();
    let mut pane = fake_pane(&fake);
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 1,
        modifiers: KeyModifiers::NONE,
    };
    pane.handle_mouse(click, &mut Ctx::new());
    assert_eq!(pane.chats()[0].provider, "openai");
    assert_eq!(pane.chats()[0].model, "gpt-4.1");
    assert!(screen(&mut pane, 60, 4).contains("openai · gpt-4.1"));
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
