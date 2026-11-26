//! One chat of the agent pane: its provider and model, the history sent to the provider, what is
//! on screen, and the rules that turn provider events and finished turns into both.
//!
//! The history follows the spec's Claude rules: a finished assistant turn is kept exactly as the
//! provider returned it (`provider_raw`), except when the turn was cut short, refused, cancelled or
//! ran out of tool rounds. Those turns keep only their text, so no thinking block without its
//! signature and no `tool_use` without a result ever reaches the next request.

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::types::{Block, Message, Role, StopReason, StreamEvent, Turn};

/// Automatic continuations per user message when the model asks for tools.
pub const MAX_AUTO_CONTINUATIONS: u32 = 3;
/// The error every tool call gets while tools are not enabled.
pub const TOOLS_DISABLED: &str = "tools are not enabled yet";
/// Messages kept in a saved chat.
pub const SAVED_MESSAGES: usize = 200;
/// View items kept in a saved chat.
pub const SAVED_VIEW: usize = 400;
/// Characters of the first message that become the chat title.
pub const TITLE_CHARS: usize = 30;

/// What a worker thread sends back.
pub enum Event {
    /// Progress of the stream.
    Stream(StreamEvent),
    /// The stream ended: the turn, or the error text.
    Done(Result<Turn, String>),
}

/// One thing on screen. The view is what the user sees; the history is what the model sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewItem {
    /// A message the user sent, with the labels of the attachments shown as chips.
    User { text: String, chips: Vec<String> },
    /// A reply (possibly still streaming).
    Assistant { text: String },
    /// A tool call the model made (never run yet).
    Tool { name: String },
    /// A note: a stop reason, an error, `(stopped)`.
    Notice { text: String, error: bool },
    /// Token usage of a turn, shown dim after the reply.
    Usage { text: String },
}

/// Where a chat is.
pub enum ChatState {
    Idle,
    /// A worker thread is streaming. `cancel` stops it; its final [`Event::Done`] comes on `rx`.
    Streaming {
        cancel: Arc<AtomicBool>,
        rx: Receiver<Event>,
    },
    /// The last send failed with this message. Sending again is allowed.
    Error(String),
}

/// Per-run state that is not saved.
#[derive(Debug, Default)]
pub struct Run {
    /// The model is thinking and has not written text yet.
    pub thinking: bool,
    /// A retry is waiting, shown in place of the spinner text.
    pub retry: Option<String>,
    /// Usage of the turn in progress: input, output, cache read.
    pub usage: Option<(u64, u64, u64)>,
    /// Automatic continuations made for the current user message.
    pub continuations: u32,
    /// Length of the history before the current user message, to roll back to on failure.
    pub turn_start: usize,
}

/// A chat with one provider and model.
pub struct Chat {
    pub title: String,
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    /// The history, sent to the provider.
    pub messages: Vec<Message>,
    /// What is on screen.
    pub view: Vec<ViewItem>,
    pub state: ChatState,
    /// The text being typed. Lines are separated by `\n`.
    pub input: String,
    /// Cursor as a char index into `input`.
    pub cursor: usize,
    /// Lines scrolled up from the bottom of the view; 0 follows the newest output.
    pub scroll: usize,
    /// The model that served the last turn, when it differs from the requested one.
    pub served_by: Option<String>,
    pub run: Run,
}

impl Chat {
    /// An empty idle chat.
    pub fn new(title: String, provider: String, model: String, effort: Option<String>) -> Chat {
        Chat {
            title,
            provider,
            model,
            effort,
            messages: Vec::new(),
            view: Vec::new(),
            state: ChatState::Idle,
            input: String::new(),
            cursor: 0,
            scroll: 0,
            served_by: None,
            run: Run::default(),
        }
    }

    /// True while a worker thread is streaming for this chat.
    pub fn is_streaming(&self) -> bool {
        matches!(self.state, ChatState::Streaming { .. })
    }

    /// The text of the last message the user sent, as shown.
    pub fn last_sent(&self) -> Option<&str> {
        self.view.iter().rev().find_map(|item| match item {
            ViewItem::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
    }

    /// Adds the user's message to the history and the view. The chat is titled by its first
    /// message. `attachments` are `(label, text)` pairs; each becomes an extra text block.
    pub fn push_user(&mut self, display: &str, attachments: &[(String, String)]) {
        if !self.view.iter().any(|i| matches!(i, ViewItem::User { .. })) {
            self.title = title_from(display);
        }
        self.run.turn_start = self.messages.len();
        self.run.continuations = 0;
        let mut blocks = vec![Block::Text(display.to_string())];
        for (label, text) in attachments {
            blocks.push(Block::Text(attachment_block(label, text)));
        }
        self.messages.push(Message {
            role: Role::User,
            blocks,
            provider_raw: None,
        });
        self.view.push(ViewItem::User {
            text: display.to_string(),
            chips: attachments.iter().map(|(label, _)| label.clone()).collect(),
        });
        self.scroll = 0;
    }

    /// Marks a stream as started: a new reply bubble, no retry or usage yet.
    pub fn begin_stream(&mut self) {
        self.run.thinking = false;
        self.run.retry = None;
        self.run.usage = None;
        self.view.push(ViewItem::Assistant {
            text: String::new(),
        });
    }

    /// Applies one progress event of the running stream.
    pub fn on_stream(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::TextDelta(text) => {
                self.run.thinking = false;
                self.run.retry = None;
                self.current_reply().push_str(&text);
            }
            StreamEvent::ThinkingDelta(_) => self.run.thinking = true,
            StreamEvent::Usage {
                input,
                output,
                cache_read,
            } => self.run.usage = Some((input, output, cache_read)),
            StreamEvent::Retrying {
                attempt,
                wait_ms,
                reason,
            } => {
                self.run.retry = Some(format!(
                    "retrying (attempt {attempt}) in {}s: {reason}",
                    wait_ms.div_ceil(1000)
                ));
            }
            StreamEvent::Started { .. }
            | StreamEvent::ToolUseStart { .. }
            | StreamEvent::ToolInputDelta { .. } => {}
        }
    }

    /// The text of the reply being streamed, creating the bubble if it is missing.
    fn current_reply(&mut self) -> &mut String {
        if !matches!(self.view.last(), Some(ViewItem::Assistant { .. })) {
            self.view.push(ViewItem::Assistant {
                text: String::new(),
            });
        }
        match self.view.last_mut() {
            Some(ViewItem::Assistant { text }) => text,
            _ => unreachable!("an assistant item was just pushed"),
        }
    }

    /// Ends a failed send: the user's message leaves the history, the error is shown.
    pub fn rollback(&mut self, error: String) {
        self.state = ChatState::Idle;
        self.messages.truncate(self.run.turn_start);
        self.drop_empty_reply();
        self.view.push(ViewItem::Notice {
            text: error.clone(),
            error: true,
        });
        self.state = ChatState::Error(error);
    }

    /// Removes an empty reply bubble at the end of the view (a turn that produced nothing).
    fn drop_empty_reply(&mut self) {
        if matches!(self.view.last(), Some(ViewItem::Assistant { text }) if text.is_empty()) {
            self.view.pop();
        }
    }

    /// Handles the end of a stream. Returns true when the chat must stream again: the model asked
    /// for tools and every call got its error result in one user message.
    pub fn on_done(&mut self, result: Result<Turn, String>) -> bool {
        self.state = ChatState::Idle;
        let turn = match result {
            Ok(turn) => turn,
            Err(error) => {
                self.rollback(error);
                return false;
            }
        };
        self.served_by = Some(turn.served_by.clone()).filter(|s| !s.is_empty());
        let text = text_of(&turn.message);
        if text.is_empty() {
            self.drop_empty_reply();
        } else if let Some(ViewItem::Assistant { text: shown }) = self.view.last_mut() {
            *shown = text.clone();
        } else {
            self.view.push(ViewItem::Assistant { text: text.clone() });
        }
        let tools: Vec<(String, String)> = turn
            .message
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolUse { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect();
        let cancelled = matches!(&turn.stop, StopReason::Other(s) if s == "cancelled");
        let mut relaunch = false;
        let mut limit_reached = false;
        match &turn.stop {
            StopReason::ToolUse
                if !tools.is_empty() && self.run.continuations < MAX_AUTO_CONTINUATIONS =>
            {
                // Keep the turn exactly as sent, then answer every call in one user message.
                self.messages.push(turn.message.clone());
                let results = tools
                    .iter()
                    .map(|(id, _)| Block::ToolResult {
                        tool_use_id: id.clone(),
                        content: TOOLS_DISABLED.to_string(),
                        is_error: true,
                    })
                    .collect();
                self.messages.push(Message {
                    role: Role::User,
                    blocks: results,
                    provider_raw: None,
                });
                self.run.continuations += 1;
                relaunch = true;
            }
            StopReason::EndTurn if tools.is_empty() => {
                self.push_history(turn.message.clone());
            }
            StopReason::ToolUse if tools.is_empty() => {
                self.push_history(turn.message.clone());
            }
            _ => {
                // Cut short, refused, cancelled, out of tool rounds or unknown: text only.
                limit_reached = matches!(turn.stop, StopReason::ToolUse);
                self.push_history(text_only(&turn.message));
            }
        }
        for (_, name) in tools {
            self.view.push(ViewItem::Tool { name });
        }
        if let Some((input, output, cache_read)) = self.run.usage.take() {
            self.view.push(ViewItem::Usage {
                text: format!(
                    "{} in · {} out · {} cached",
                    fmt_tokens(input),
                    fmt_tokens(output),
                    fmt_tokens(cache_read)
                ),
            });
        }
        if cancelled {
            self.view.push(ViewItem::Notice {
                text: "(stopped)".to_string(),
                error: false,
            });
        } else if limit_reached {
            self.view.push(ViewItem::Notice {
                text: format!("stopped: more than {MAX_AUTO_CONTINUATIONS} tool rounds"),
                error: false,
            });
        } else if let Some(note) = stop_note(&turn.stop) {
            self.view.push(ViewItem::Notice {
                text: note,
                error: matches!(turn.stop, StopReason::Refusal { .. }),
            });
        }
        relaunch
    }

    /// Adds an assistant message to the history unless it has no blocks.
    fn push_history(&mut self, message: Message) {
        if !message.blocks.is_empty() {
            self.messages.push(message);
        }
    }
}

/// The note shown for a stop reason that is not a normal end.
fn stop_note(stop: &StopReason) -> Option<String> {
    match stop {
        StopReason::EndTurn | StopReason::ToolUse => None,
        StopReason::MaxTokens => Some("reply cut off (max tokens)".to_string()),
        StopReason::Refusal {
            category,
            explanation,
        } => {
            let mut note = "refused by the model".to_string();
            if let Some(category) = category {
                note.push_str(&format!(" ({category})"));
            }
            if let Some(explanation) = explanation {
                note.push_str(&format!(": {explanation}"));
            }
            Some(note)
        }
        StopReason::Other(s) if s == "cancelled" => None,
        StopReason::Other(s) => Some(format!("stopped: {s}")),
    }
}

/// The text blocks of a message joined in order.
pub fn text_of(message: &Message) -> String {
    message
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// The assistant message with only its text blocks and no raw content.
pub fn text_only(message: &Message) -> Message {
    Message {
        role: Role::Assistant,
        blocks: message
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Text(_)))
            .cloned()
            .collect(),
        provider_raw: None,
    }
}

/// The text of an attachment as the model sees it.
pub fn attachment_block(label: &str, text: &str) -> String {
    let name = label.split(" · ").next().unwrap_or(label);
    format!("<attachment name=\"{name}\">\n{text}\n</attachment>")
}

/// The first [`TITLE_CHARS`] characters of `text`, with its whitespace collapsed.
pub fn title_from(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .take(TITLE_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// Token counts as `950`, `1.2k`, `35.0k`.
pub fn fmt_tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

/// Keeps a saved chat small: the last [`SAVED_MESSAGES`] messages, starting at a user message
/// that is not a tool result, so the history stays valid.
pub fn trim_history(messages: &[Message]) -> Vec<Message> {
    let from = messages.len().saturating_sub(SAVED_MESSAGES);
    let tail = &messages[from..];
    let start = tail
        .iter()
        .position(|m| {
            m.role == Role::User
                && !m
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. }))
        })
        .unwrap_or(tail.len());
    tail[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(blocks: Vec<Block>, stop: StopReason, raw: Option<serde_json::Value>) -> Turn {
        Turn {
            message: Message {
                role: Role::Assistant,
                blocks,
                provider_raw: raw,
            },
            stop,
            served_by: "claude-opus-5-5".into(),
        }
    }

    fn chat() -> Chat {
        let mut c = Chat::new("chat 1".into(), "claude".into(), "m".into(), None);
        c.push_user("hello there", &[]);
        c.run.turn_start = 0;
        c.begin_stream();
        c
    }

    #[test]
    fn title_is_the_first_thirty_characters() {
        assert_eq!(title_from("  one   two\nthree "), "one two three");
        let long = "a".repeat(40);
        assert_eq!(title_from(&long).chars().count(), 30);
    }

    #[test]
    fn end_turn_keeps_provider_raw() {
        let mut c = chat();
        let raw = json!([{"type": "text", "text": "hi"}]);
        let t = turn(
            vec![Block::Text("hi".into())],
            StopReason::EndTurn,
            Some(raw.clone()),
        );
        assert!(!c.on_done(Ok(t)));
        assert_eq!(c.messages.len(), 2);
        assert_eq!(c.messages[1].provider_raw, Some(raw));
        assert_eq!(c.served_by.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn tool_use_continues_with_one_error_result_message() {
        let mut c = chat();
        let raw = json!([{"type": "tool_use", "id": "t1", "name": "read_file", "input": {}}]);
        let t = turn(
            vec![
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: json!({}),
                },
                Block::ToolUse {
                    id: "t2".into(),
                    name: "list_dir".into(),
                    input: json!({}),
                },
            ],
            StopReason::ToolUse,
            Some(raw),
        );
        assert!(c.on_done(Ok(t)), "the chat must stream again");
        let results = &c.messages[c.messages.len() - 1].blocks;
        assert_eq!(c.messages[c.messages.len() - 1].role, Role::User);
        assert_eq!(results.len(), 2, "both calls answered in one message");
        for block in results {
            match block {
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    assert_eq!(content, TOOLS_DISABLED);
                    assert!(is_error);
                }
                other => panic!("unexpected block {other:?}"),
            }
        }
        assert_eq!(c.run.continuations, 1);
    }

    #[test]
    fn fourth_tool_round_is_dropped_to_text() {
        let mut c = chat();
        c.run.continuations = MAX_AUTO_CONTINUATIONS;
        let t = turn(
            vec![
                Block::Text("let me look".into()),
                Block::ToolUse {
                    id: "t9".into(),
                    name: "read_file".into(),
                    input: json!({}),
                },
            ],
            StopReason::ToolUse,
            Some(json!([{"type": "tool_use"}])),
        );
        assert!(!c.on_done(Ok(t)));
        let last = c.messages.last().unwrap();
        assert_eq!(last.provider_raw, None);
        assert_eq!(last.blocks, vec![Block::Text("let me look".into())]);
    }

    #[test]
    fn cancelled_turn_keeps_text_only_and_marks_stopped() {
        let mut c = chat();
        let t = turn(
            vec![
                Block::Thinking {
                    text: "hmm".into(),
                    raw: json!({"type": "thinking", "thinking": "hmm"}),
                },
                Block::Text("Partial".into()),
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: json!(null),
                },
            ],
            StopReason::Other("cancelled".into()),
            Some(json!([{"type": "thinking"}, {"type": "tool_use"}])),
        );
        assert!(!c.on_done(Ok(t)));
        let last = c.messages.last().unwrap();
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(last.provider_raw, None);
        assert_eq!(last.blocks, vec![Block::Text("Partial".into())]);
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Notice { text, .. }) if text == "(stopped)"
        ));
    }

    #[test]
    fn max_tokens_refusal_and_other_stops_show_notes() {
        let mut c = chat();
        c.on_done(Ok(turn(
            vec![Block::Text("cut".into())],
            StopReason::MaxTokens,
            Some(json!([])),
        )));
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Notice { text, .. }) if text == "reply cut off (max tokens)"
        ));

        let mut c = chat();
        c.on_done(Ok(turn(
            vec![],
            StopReason::Refusal {
                category: Some("cyber".into()),
                explanation: None,
            },
            None,
        )));
        match c.view.last() {
            Some(ViewItem::Notice { text, error }) => {
                assert!(text.contains("refused") && text.contains("cyber"));
                assert!(error);
            }
            other => panic!("expected a refusal notice, got {other:?}"),
        }
    }

    #[test]
    fn failure_rolls_back_the_user_message() {
        let mut c = chat();
        c.on_done(Err("HTTP 400: bad model".into()));
        assert!(c.messages.is_empty());
        assert!(matches!(c.state, ChatState::Error(ref e) if e == "HTTP 400: bad model"));
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Notice { error: true, .. })
        ));
    }

    #[test]
    fn trim_keeps_a_valid_start() {
        let user = |t: &str| Message::user_text(t);
        let mut msgs = Vec::new();
        for i in 0..150 {
            msgs.push(user(&format!("q{i}")));
            msgs.push(Message {
                role: Role::Assistant,
                blocks: vec![Block::Text("a".into())],
                provider_raw: None,
            });
        }
        let kept = trim_history(&msgs);
        assert!(kept.len() <= SAVED_MESSAGES);
        assert_eq!(kept[0].role, Role::User);
        assert_eq!(kept.last(), msgs.last());
    }

    #[test]
    fn token_format() {
        assert_eq!(fmt_tokens(340), "340");
        assert_eq!(fmt_tokens(1200), "1.2k");
        assert_eq!(fmt_tokens(35_000), "35.0k");
    }
}
