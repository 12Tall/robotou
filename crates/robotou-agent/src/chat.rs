//! One chat of the agent pane: its provider and model, the history sent to the provider, what is
//! on screen, the tool calls of the turn in progress and the action log, and the rules that turn
//! provider events and finished turns into all of them.
//!
//! The history follows the spec's Claude rules: a finished assistant turn is kept exactly as the
//! provider returned it (`provider_raw`), except when the turn was cut short, refused, cancelled or
//! ran out of tool rounds. Those turns keep only their text, so no thinking block without its
//! signature and no `tool_use` without a result ever reaches the next request.
//!
//! A turn that stops with `tool_use` keeps its calls in [`Run::calls`]. The pane runs the calls
//! (or asks for approval), reports each result back with [`Chat::set_result`], and once every call
//! of the turn has one, [`Chat::finish_round`] adds them all as ONE user message.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use robotou_core::{t, AgentDraftReference};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::schema;
use crate::tools;
use crate::types::{Block, Message, Risk, Role, StopReason, StreamEvent, Turn};

/// Tool rounds per user message when the config does not say otherwise.
pub const DEFAULT_MAX_TOOL_ROUNDS: u32 = 25;
/// The error for a tool call whose input the model sent as invalid JSON.
pub const INVALID_JSON: &str =
    "INVALID_JSON: the tool input was not valid JSON; send the call again";
/// The error for a rejected call. The user's reason, when given, follows it.
pub const REJECTED: &str = "the user rejected this call";
/// Messages kept in a saved chat.
pub const SAVED_MESSAGES: usize = 200;
/// View items kept in a saved chat.
pub const SAVED_VIEW: usize = 400;
/// Characters of the first message that become the chat title.
pub const TITLE_CHARS: usize = 30;
/// Log entries kept per chat.
pub const LOG_KEEP: usize = 500;

/// What a worker thread sends back.
pub enum Event {
    /// Progress of the stream.
    Stream(StreamEvent),
    /// The stream ended: the turn, or the error text.
    Done(Result<Turn, String>),
}

/// Whether an approval card is still open, and how it was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardState {
    Pending,
    Approved,
    ApprovedAll,
    Rejected,
    Failed,
    CommandExit(i32),
    CommandUnconfirmed,
}

/// One thing on screen. The view is what the user sees; the history is what the model sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewItem {
    /// A message the user sent, with the labels of the attachments shown as chips.
    User { text: String, chips: Vec<String> },
    /// A reply (possibly still streaming).
    Assistant { text: String },
    /// A tool call the model made. `done` is `(ok, summary)` once its result is in.
    Tool {
        call_id: String,
        label: String,
        done: Option<(bool, String)>,
    },
    /// The approval card of a write or command call. `lines` is the preview (a diff, or the command
    /// with its directory); it stays empty until the preview arrives.
    Approval {
        call_id: String,
        label: String,
        lines: Vec<String>,
        state: CardState,
    },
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

/// How a tool call was allowed to run, as the action log names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// A read-only tool: runs without asking.
    Auto,
    /// The user approved this call.
    Approved,
    /// The user approved this tool for the rest of the chat (`a` on a card).
    ApprovedAll,
    /// The user rejected this call.
    Rejected,
    /// The call was not run: invalid JSON, an unknown tool or an input that fails its schema.
    Invalid,
}

impl Decision {
    /// The word the action log shows.
    pub fn label(self) -> &'static str {
        match self {
            Decision::Auto => "auto",
            Decision::Approved => "approved",
            Decision::ApprovedAll => "approved-all",
            Decision::Rejected => "rejected",
            Decision::Invalid => "invalid",
        }
    }
}

/// A tool call of the turn in progress.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingCall {
    /// The id the model gave the call; its result must carry the same id.
    pub id: String,
    pub name: String,
    pub input: Value,
    /// `None` while the call waits for the user's answer on its card.
    pub decision: Option<Decision>,
    /// `(ok, content)` once the call has an answer.
    pub result: Option<(bool, String)>,
    /// The pane has already asked the app to run the call.
    pub sent: bool,
    /// The pane has already asked the app for the preview of the card.
    pub previewed: bool,
    /// Revoking a grant also invalidates unfinished calls if access is later re-enabled.
    pub(crate) revoked: bool,
    pub review: Option<robotou_core::pane::AgentFileReview>,
    approved_at: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewAction {
    Run,
    ChooseFolder,
    Retry,
    Waiting,
    Revoked,
}

#[derive(Clone, Copy)]
pub(crate) struct AutoApproval {
    pub scope: [u8; 32],
    pub all_tools: bool,
}

impl PendingCall {
    pub(crate) fn ready_for_auto(&self, workspace_remote: bool, all_tools: bool) -> bool {
        use robotou_core::pane::AgentFileReview as Review;

        if self.revoked
            || self.sent
            || self.decision.is_some()
            || self.result.is_some()
            || self.approved_at.is_some()
        {
            return false;
        }
        if !all_tools && self.name != "run_command" {
            return false;
        }
        if let Some(ready) = self.once_ready(workspace_remote) {
            return ready;
        }
        if matches!(self.name.as_str(), "edit_file" | "write_file") {
            return !workspace_remote && matches!(self.review, Some(Review::Local { .. }));
        }
        if tools::personal_review(&self.name) {
            return matches!(self.review, Some(Review::Personal(_)));
        }
        if self.name == "web_search"
            || self.name == "read_page"
            || self.name.starts_with("plugin__")
            || self.name.starts_with("mcp__")
        {
            return self.previewed && self.review.is_none();
        }
        false
    }

    pub(crate) fn command_action(&self) -> ReviewAction {
        use robotou_core::pane::AgentFileReview as Review;
        if self.revoked {
            return ReviewAction::Revoked;
        }
        match self.review {
            Some(Review::Command(_)) => ReviewAction::Run,
            Some(Review::ChooseLocalFolder) => ReviewAction::ChooseFolder,
            Some(Review::Unavailable(_)) => ReviewAction::Retry,
            _ => ReviewAction::Waiting,
        }
    }

    /// Some actions require a single-use approval tied to a target.
    pub(crate) fn once_ready(&self, remote: bool) -> Option<bool> {
        use robotou_core::pane::AgentFileReview as Review;
        if self.name == "run_command" {
            return Some(self.command_action() == ReviewAction::Run);
        }
        if !matches!(self.name.as_str(), "edit_file" | "write_file") {
            return None;
        }
        match &self.review {
            Some(Review::Remote { .. }) => Some(remote),
            Some(Review::Fetching) => Some(false),
            _ if remote => Some(false),
            _ => None,
        }
    }
}

/// One line of the action log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// `HH:MM:SS` in UTC.
    pub time: String,
    pub tool: String,
    /// A bounded command excerpt or compact JSON for other tools.
    pub args: String,
    /// `auto`, `approved`, `approved-all`, `rejected` or `invalid`.
    pub decision: String,
    pub ok: bool,
    /// The first line of the result, with the number of lines that follow.
    pub result: String,
    /// Only the reviewed destination and timing, no extra copy of command output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandLog>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandLog {
    pub context: Vec<String>,
    pub elapsed_ms: Option<u64>,
    pub state: CardState,
}

impl CommandLog {
    fn from_call(call: &PendingCall, view: &[ViewItem], ok: bool, content: &str) -> Option<Self> {
        if call.name != "run_command" || call.decision == Some(Decision::Invalid) {
            return None;
        }
        // Only inspect the server-generated status line, never the command's own output.
        let status = content.lines().next().unwrap_or_default();
        let state = if call.decision == Some(Decision::Rejected) {
            CardState::Rejected
        } else if ok {
            status
                .strip_prefix("exit code ")
                .and_then(|s| s.parse().ok())
                .map_or(CardState::Failed, CardState::CommandExit)
        } else if status.starts_with("started as job ")
            || status.starts_with("the connection broke; job ")
        {
            CardState::CommandUnconfirmed
        } else {
            CardState::Failed
        };
        let context = view
            .iter()
            .rev()
            .find_map(|item| match item {
                ViewItem::Approval { call_id, lines, .. } if call_id == &call.id => {
                    // Server, working directory and effective timeout precede the script.
                    Some(lines.iter().take(3).cloned().collect())
                }
                _ => None,
            })
            .unwrap_or_default();
        Some(Self {
            context,
            state,
            elapsed_ms: call.approved_at.map(|t| t.elapsed().as_millis() as u64),
        })
    }
}

/// Marks belong to one fully previewed local round, never to a saved session.
#[derive(Debug, Default)]
pub(crate) struct FileBatch {
    pub cursor: usize,
    pub marked: BTreeSet<usize>,
    pub undo: Vec<usize>,
    pub confirming: bool,
    /// Present only for file history. Cache the current diff while navigating.
    pub history_preview: Option<Vec<String>>,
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
    /// Tool rounds completed for the current user message.
    pub continuations: u32,
    /// Length of the history before the current user message, to roll back to on failure.
    pub turn_start: usize,
    /// The calls of the turn in progress; empty when no tool is pending.
    pub calls: Vec<PendingCall>,
    pub(crate) batch: Option<FileBatch>,
    /// The call whose card is taking a reason (`r`): the next Enter rejects it with the input.
    pub reason_for: Option<String>,
}

/// A chat with one provider and model.
pub struct Chat {
    /// Stable identifier, used to route tool results to the chat. Not saved.
    pub id: u64,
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
    pub(crate) queue: std::collections::VecDeque<(String, Vec<AgentDraftReference>)>,
    pub(crate) queue_scope: Option<[u8; 32]>,
    pub(crate) sending_queued: bool,
    /// Structured file and editor references waiting with this draft.
    pub draft_references: Vec<AgentDraftReference>,
    /// First reference on screen and the last rendered page size. Local to this chat.
    pub(crate) reference_first: usize,
    pub(crate) reference_rows: usize,
    /// Lines scrolled up from the bottom of the view; 0 follows the newest output.
    pub scroll: usize,
    /// The model that served the last turn, when it differs from the requested one.
    pub served_by: Option<String>,
    pub run: Run,
    /// Tools the user approved for the whole chat (`a` on a card).
    pub approve_all: BTreeSet<String>,

    pub(crate) remote_access: bool,
    pub(crate) restrict_workspace: bool,
    pub(crate) restrict_shell: bool,
    pub(crate) auto_approval: Option<AutoApproval>,
    /// What the tools did, oldest first.
    pub log: Vec<LogEntry>,
    pub(crate) changes: Vec<robotou_core::pane::AgentFileChange>,
    pub(crate) restoring: usize,
    pub(crate) confirmed_changes: Vec<robotou_core::pane::AgentFileChange>,
}

impl Chat {
    /// An empty idle chat. Its id is 0 until the pane gives it one.
    pub fn new(title: String, provider: String, model: String, effort: Option<String>) -> Chat {
        Chat {
            id: 0,
            title,
            provider,
            model,
            effort,
            messages: Vec::new(),
            view: Vec::new(),
            state: ChatState::Idle,
            input: String::new(),
            cursor: 0,
            queue: Default::default(),
            queue_scope: None,
            sending_queued: false,
            draft_references: Vec::new(),
            reference_first: 0,
            reference_rows: 0,
            scroll: 0,
            served_by: None,
            run: Run::default(),
            approve_all: BTreeSet::new(),
            auto_approval: None,
            remote_access: false,
            restrict_workspace: false,
            restrict_shell: false,
            log: Vec::new(),
            changes: Vec::new(),
            restoring: 0,
            confirmed_changes: Vec::new(),
        }
    }

    /// True while a worker thread is streaming for this chat.
    pub fn is_streaming(&self) -> bool {
        matches!(self.state, ChatState::Streaming { .. })
    }

    /// True while the chat has a reply streaming or tool calls unanswered. Sends wait for this.
    pub fn is_busy(&self) -> bool {
        self.is_streaming() || !self.run.calls.is_empty()
    }

    /// The index of the call whose card waits for the user, the first one in order.
    pub fn awaiting(&self) -> Option<usize> {
        self.run
            .calls
            .iter()
            .position(|c| c.decision.is_none() && c.result.is_none())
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
                self.run.retry = Some(t!(
                    "retrying (attempt {attempt}) in {seconds}s: {reason}",
                    attempt,
                    seconds = wait_ms.div_ceil(1000),
                    reason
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
        self.run.batch = None;
        self.run.calls.clear();
        self.run.reason_for = None;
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

    /// Handles the end of a stream. Returns true when the turn asked for tools and its calls are
    /// now in [`Run::calls`]: the caller must run them (or ask for approval). `max_rounds` is the
    /// most tool rounds one user message may take.
    pub fn on_done(&mut self, result: Result<Turn, String>, max_rounds: u32) -> bool {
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
        let tools: Vec<(String, String, Value)> = turn
            .message
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolUse { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect();
        let cancelled = matches!(&turn.stop, StopReason::Other(s) if s == "cancelled");
        let mut calls = false;
        let mut limit_reached = false;
        match &turn.stop {
            StopReason::ToolUse if !tools.is_empty() && self.run.continuations < max_rounds => {
                // Keep the turn exactly as sent; its results follow once every call has one.
                self.push_history(turn.message.clone());
                self.open_calls(tools);
                calls = true;
            }
            StopReason::EndTurn if tools.is_empty() => {
                self.push_history(turn.message.clone());
            }
            StopReason::ToolUse if tools.is_empty() => {
                self.push_history(turn.message.clone());
            }
            _ => {
                // Cut short, refused, cancelled, out of tool rounds or unknown: text only, and no
                // call of this turn runs.
                limit_reached = matches!(turn.stop, StopReason::ToolUse) && !tools.is_empty();
                self.push_history(text_only(&turn.message));
            }
        }
        if let Some((input, output, cache_read)) = self.run.usage.take() {
            self.view.push(ViewItem::Usage {
                text: t!(
                    "{input} in · {output} out · {cached} cached",
                    input = fmt_tokens(input),
                    output = fmt_tokens(output),
                    cached = fmt_tokens(cache_read)
                ),
            });
        }
        if cancelled {
            self.view.push(ViewItem::Notice {
                text: t!("(stopped)"),
                error: false,
            });
        } else if limit_reached {
            self.view.push(ViewItem::Notice {
                text: t!("stopped: more than {max_rounds} tool rounds", max_rounds),
                error: false,
            });
        } else if let Some(note) = stop_note(&turn.stop) {
            self.view.push(ViewItem::Notice {
                text: note,
                error: matches!(turn.stop, StopReason::Refusal { .. }),
            });
        }
        calls
    }

    pub(crate) fn revoke_remote_access(&mut self, workspace_commands: bool) {
        self.queue_scope = None;
        if self.remote_access {
            for call in &mut self.run.calls {
                if call.result.is_none() && tools::uses_workspace(&call.name, workspace_commands) {
                    call.revoked = true;
                }
            }
        }
        self.remote_access = false;
        self.auto_approval = None;
        self.approve_all.remove("edit_file");
        self.approve_all.remove("write_file");
    }

    pub(crate) fn blocks_remote_tool(&self, name: &str) -> bool {
        self.restrict_workspace && tools::uses_workspace(name, self.restrict_shell)
    }

    /// Makes a pending call for each tool call of the turn. Read-only calls are allowed; write and
    /// command calls wait for approval. Commands never inherit standing approvals. Invalid calls
    /// get their error result at once and never run.
    fn open_calls(&mut self, tools: Vec<(String, String, Value)>) {
        let defs = tools::all();
        for (id, name, input) in tools {
            let label = label_for(&name, &input);
            let def = defs.iter().find(|d| d.name == name);
            let mut call = PendingCall {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
                decision: None,
                result: None,
                sent: false,
                previewed: false,
                revoked: false,
                approved_at: None,
                review: None,
            };
            let invalid = if self.blocks_remote_tool(&name) {
                Some(t!(
                    "Remote access is off. Enable it for this chat in Agent."
                ))
            } else if input.is_null() {
                Some(INVALID_JSON.to_string())
            } else {
                match def {
                    None => Some(format!("unknown tool: {name}")),
                    Some(def) => schema::validate(&def.schema, &input)
                        .err()
                        .map(|e| format!("INVALID_INPUT: {e}")),
                }
            };
            if let Some(message) = invalid {
                call.decision = Some(Decision::Invalid);
                self.view.push(ViewItem::Tool {
                    call_id: id.clone(),
                    label,
                    done: None,
                });
                self.run.calls.push(call);
                self.set_result(&id, false, message);
                continue;
            }
            match def.map(|d| d.risk) {
                Some(Risk::ReadOnly) => {
                    call.decision = Some(Decision::Auto);
                    self.view.push(ViewItem::Tool {
                        call_id: id.clone(),
                        label,
                        done: None,
                    });
                }
                _ => {
                    let state = if !tools::single_use(&name) && self.approve_all.contains(&name) {
                        call.decision = Some(Decision::ApprovedAll);
                        CardState::ApprovedAll
                    } else {
                        CardState::Pending
                    };
                    self.view.push(ViewItem::Approval {
                        call_id: id.clone(),
                        label,
                        lines: Vec::new(),
                        state,
                    });
                }
            }
            self.run.calls.push(call);
        }
    }

    /// The index of the pending call with this id.
    pub fn call_index(&self, call_id: &str) -> Option<usize> {
        self.run.calls.iter().position(|c| c.id == call_id)
    }

    /// Records the user's answer to a call's card. The call then runs when the pane sends it.
    /// Returns false when the call has no open card.
    pub fn approve(&mut self, call_id: &str, all: bool) -> bool {
        let Some(index) = self.call_index(call_id) else {
            return false;
        };
        let call = &mut self.run.calls[index];
        if call.decision.is_some()
            || (all && tools::single_use(&call.name))
            || (call.name == "run_command" && call.once_ready(false) != Some(true))
        {
            return false;
        }
        let decision = if all {
            Decision::ApprovedAll
        } else {
            Decision::Approved
        };
        if call.name == "run_command" {
            call.approved_at = Some(std::time::Instant::now());
        }
        call.decision = Some(decision);
        self.set_card_state(
            call_id,
            if all {
                CardState::ApprovedAll
            } else {
                CardState::Approved
            },
        );
        true
    }

    /// Rejects a call: its result is an error that names the user's reason, when there is one.
    /// Returns false when the call has no open card.
    pub fn reject(&mut self, call_id: &str, reason: Option<&str>) -> bool {
        let Some(index) = self.call_index(call_id) else {
            return false;
        };
        if self.run.calls[index].decision.is_some() {
            return false;
        }
        self.run.calls[index].decision = Some(Decision::Rejected);
        self.set_card_state(call_id, CardState::Rejected);
        let message = match reason.map(str::trim).filter(|r| !r.is_empty()) {
            Some(reason) => format!("{REJECTED}: {reason}"),
            None => REJECTED.to_string(),
        };
        self.set_result(call_id, false, message);
        true
    }

    /// Sets the card state of a call's approval item.
    fn set_card_state(&mut self, call_id: &str, state: CardState) {
        for item in self.view.iter_mut().rev() {
            if let ViewItem::Approval {
                call_id: id,
                state: current,
                ..
            } = item
            {
                if id == call_id {
                    *current = state;
                    break;
                }
            }
        }
    }

    pub(crate) fn preview_lines(&self, id: &str) -> Option<&[String]> {
        self.view.iter().rev().find_map(|item| match item {
            ViewItem::Approval {
                call_id,
                lines,
                state: CardState::Pending,
                ..
            } if call_id == id => Some(lines.as_slice()),
            _ => None,
        })
    }

    /// Sets the preview lines of a call's card.
    pub fn set_card_lines(&mut self, call_id: &str, new_lines: Vec<String>) {
        for item in self.view.iter_mut().rev() {
            if let ViewItem::Approval {
                call_id: id, lines, ..
            } = item
            {
                if id == call_id {
                    *lines = new_lines;
                    break;
                }
            }
        }
    }

    /// A tool call's arguments and its result `(ok, content)`, from the turn in progress or
    /// the history; `None` for what is not known (yet).
    pub fn call_record(&self, call_id: &str) -> (Option<Value>, Option<(bool, String)>) {
        if let Some(call) = self.run.calls.iter().find(|c| c.id == call_id) {
            return (Some(call.input.clone()), call.result.clone());
        }
        let mut input = None;
        let mut result = None;
        for block in self.messages.iter().flat_map(|m| &m.blocks) {
            match block {
                Block::ToolUse { id, input: i, .. } if id == call_id => input = Some(i.clone()),
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } if tool_use_id == call_id => result = Some((!is_error, content.clone())),
                _ => {}
            }
        }
        (input, result)
    }

    /// Gives a call its result: `ok` false makes it an error. The content is cut to the result
    /// limit. The call shows in the view and the action log. Returns false when the call is unknown
    /// or already answered.
    pub fn set_result(&mut self, call_id: &str, ok: bool, content: String) -> bool {
        let Some(index) = self.call_index(call_id) else {
            return false;
        };
        if self.run.calls[index].result.is_some() {
            return false;
        }
        let call = &mut self.run.calls[index];
        let (ok, content) = if call.revoked {
            (false, t!("Remote access revoked. Request the task again."))
        } else {
            (ok, tools::truncate_result(&content))
        };
        call.result = Some((ok, content.clone()));
        let decision = call.decision.map_or("pending", Decision::label);
        let command = CommandLog::from_call(call, &self.view, ok, &content);
        let entry = LogEntry {
            time: clock(),
            tool: call.name.clone(),
            args: if command.is_some() {
                cut(call.input["command"].as_str().unwrap_or_default(), 120)
            } else {
                args_summary(&call.input)
            },
            decision: decision.to_string(),
            ok: ok
                && command
                    .as_ref()
                    .is_none_or(|c| c.state == CardState::CommandExit(0)),
            result: one_line(&content),
            command,
        };
        for item in &mut self.view {
            if let ViewItem::Tool {
                call_id: id, done, ..
            } = item
            {
                if id == call_id {
                    *done = Some((ok, one_line(&content)));
                }
            }
        }
        if let Some(command) = &entry.command {
            self.set_card_state(call_id, command.state);
            if !ok && command.state != CardState::Rejected {
                self.view.push(ViewItem::Notice {
                    text: one_line(&content),
                    error: true,
                });
            }
        } else if !ok
            && matches!(
                call.decision,
                Some(Decision::Approved | Decision::ApprovedAll)
            )
            && matches!(call.name.as_str(), "edit_file" | "write_file")
        {
            self.approve_all.remove(&call.name);
            self.set_card_state(call_id, CardState::Failed);
            self.view.push(ViewItem::Notice {
                text: one_line(&content),
                error: true,
            });
        }
        self.log.push(entry);
        if self.log.len() > LOG_KEEP {
            let extra = self.log.len() - LOG_KEEP;
            self.log.drain(..extra);
        }
        true
    }

    /// True when every call of the turn has its result.
    pub fn round_done(&self) -> bool {
        !self.run.calls.is_empty() && self.run.calls.iter().all(|c| c.result.is_some())
    }

    /// Adds the results of the finished round to the history as ONE user message, in the order of
    /// the calls, and clears the calls. The caller then streams the next reply.
    pub fn finish_round(&mut self) {
        let blocks = self
            .run
            .calls
            .iter()
            .map(|call| {
                let (ok, content) = call.result.clone().unwrap_or((false, String::new()));
                Block::ToolResult {
                    tool_use_id: call.id.clone(),
                    content,
                    is_error: !ok,
                }
            })
            .collect();
        self.messages.push(Message {
            role: Role::User,
            blocks,
            provider_raw: None,
        });
        self.run.batch = None;
        self.run.calls.clear();
        self.run.continuations += 1;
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
        StopReason::MaxTokens => Some(t!("reply cut off (max tokens)")),
        StopReason::Refusal {
            category,
            explanation,
        } => {
            let mut note = t!("refused by the model");
            if let Some(category) = category {
                note.push_str(&format!(" ({category})"));
            }
            if let Some(explanation) = explanation {
                note.push_str(&format!(": {explanation}"));
            }
            Some(note)
        }
        StopReason::Other(s) if s == "cancelled" => None,
        StopReason::Other(s) => Some(t!("stopped: {s}", s)),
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

/// The history as a request sends it: consecutive messages of the same role become one, so a
/// cancelled reply that left nothing behind never puts two user messages in a row. Assistant
/// messages with raw content are never merged, because their content must go back unchanged.
pub fn merged_for_request(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    for message in messages {
        if let Some(last) = out.last_mut() {
            let mergeable = last.role == message.role
                && last.provider_raw.is_none()
                && message.provider_raw.is_none();
            if mergeable {
                last.blocks.extend(message.blocks.iter().cloned());
                continue;
            }
        }
        out.push(message.clone());
    }
    out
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

/// `read_file src/main.rs`: the tool name and its main argument, for the view.
pub fn label_for(name: &str, input: &Value) -> String {
    let action = match name {
        "personal_list" => Some("Find titles and dates"),
        "personal_read" => Some("Share one body with this model"),
        "calendar_save" => Some("Save calendar event"),
        "todo_save" => Some("Save task"),
        "todo_complete" => Some("Change task status"),
        "memo_save" => Some("Save memo"),
        "mail_send" => Some("Send email"),
        _ => None,
    };
    if let Some(action) = action {
        return robotou_core::i18n::tr(action).to_owned();
    }
    if let ("run_command", Some(command)) = (name, input["command"].as_str()) {
        return format!("run_command {}", cut(&command.replace('\n', " ↵ "), 60));
    }
    let target = ["path", "command", "pattern", "query", "url"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str));
    match target {
        Some(text) => {
            // The web tools name their target with a colon: `web_search: rust tui`.
            let sep = if matches!(name, "web_search" | "read_page") {
                ": "
            } else {
                " "
            };
            format!("{name}{sep}{}", cut(&one_line(text), 60))
        }
        None => name.to_string(),
    }
}

/// The arguments as compact JSON on one line, cut for the log.
fn args_summary(input: &Value) -> String {
    if input.is_null() {
        return "(invalid JSON)".to_string();
    }
    cut(&one_line(&input.to_string()), 120)
}

/// The first line of `text`, with a count of the lines after it.
pub fn one_line(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let more = lines.count();
    let first = cut(first, 100);
    if more == 0 {
        first
    } else {
        format!("{first} (+{more} lines)")
    }
}

/// `text` cut to `max` chars, with an ellipsis when it was cut.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let head: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// The current time as `HH:MM:SS` (UTC) for the action log.
pub fn clock() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        % 86_400;
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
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

    #[test]
    fn full_access_requires_a_valid_preview_and_rejects_stale_calls() {
        use robotou_core::pane::AgentFileReview as Review;
        let mut c = chat();
        c.open_calls(vec![(
            "mail".into(),
            "mail_send".into(),
            json!({"to":"test@example.org","subject":"test","body":"test"}),
        )]);
        let call = &mut c.run.calls[0];
        call.previewed = true;
        assert!(!call.ready_for_auto(false, true));
        call.review = Some(Review::Personal([1; 32]));
        assert!(call.ready_for_auto(false, true));
        assert!(!call.ready_for_auto(false, false));
        call.review = Some(Review::Unavailable("locked".into()));
        assert!(!call.ready_for_auto(false, true));
        call.name = "write_file".into();
        call.review = Some(Review::Fetching);
        assert!(!call.ready_for_auto(true, true));
        call.review = Some(Review::Remote {
            file: "file".into(),
            workspace_generation: 2,
            stamp: [2; 32],
        });
        assert!(!call.ready_for_auto(false, true));
        assert!(call.ready_for_auto(true, true));
        call.review = None;
        for name in [
            "web_search",
            "read_page",
            "plugin__test__run",
            "mcp__test__run",
        ] {
            call.name = name.into();
            assert!(call.ready_for_auto(false, true));
            assert!(!call.ready_for_auto(false, false));
        }
        call.revoked = true;
        assert!(!call.ready_for_auto(false, true));
    }

    #[test]
    fn saved_approve_all_does_not_auto_approve_mail_send() {
        let mut c = chat();
        c.approve_all.insert("mail_send".into());
        c.open_calls(vec![(
            "one".into(),
            "mail_send".into(),
            json!({"to": "test@example.org", "subject": "Demo", "body": "Line1\nLine2"}),
        )]);

        assert_eq!(c.run.calls[0].decision, None);
    }

    #[test]
    fn saved_approve_all_does_not_auto_approve_personal_read() {
        let mut c = chat();
        c.approve_all.insert("personal_read".into());
        c.open_calls(vec![(
            "one".into(),
            "personal_read".into(),
            json!({"module": "memo", "id": 2}),
        )]);

        assert_eq!(c.run.calls[0].decision, None);
    }

    #[test]
    fn personal_list_is_auto_approved() {
        let mut c = chat();
        c.open_calls(vec![(
            "one".into(),
            "personal_list".into(),
            json!({"module": "memo"}),
        )]);

        assert_eq!(c.run.calls[0].decision, Some(Decision::Auto));
    }

    #[test]
    fn single_use_tools_reject_approve_all_and_allow_single_approve() {
        let mut c = chat();
        c.open_calls(vec![
            (
                "mail".into(),
                "mail_send".into(),
                json!({"to": "test@example.org", "subject": "Demo", "body": "Line1\nLine2"}),
            ),
            (
                "read".into(),
                "personal_read".into(),
                json!({"module": "memo", "id": 2}),
            ),
        ]);

        assert!(!c.approve("mail", true));
        assert!(!c.approve("read", true));
        assert_eq!(c.run.calls[0].decision, None);
        assert_eq!(c.run.calls[1].decision, None);

        assert!(c.approve("mail", false));
        assert!(c.approve("read", false));
        assert_eq!(c.run.calls[0].decision, Some(Decision::Approved));
        assert_eq!(c.run.calls[1].decision, Some(Decision::Approved));
    }

    #[test]
    fn cannot_approve_a_rejected_call() {
        let mut c = chat();
        c.open_calls(vec![(
            "one".into(),
            "mail_send".into(),
            json!({"to": "test@example.org", "subject": "Demo", "body": "Line1\nLine2"}),
        )]);

        assert!(c.reject("one", None));
        assert_eq!(c.run.calls[0].decision, Some(Decision::Rejected));
        assert!(!c.approve("one", false));
        assert_eq!(c.run.calls[0].decision, Some(Decision::Rejected));
    }

    #[test]
    fn mail_send_rejects_bcc_extra_field() {
        let mut c = chat();
        c.open_calls(vec![(
            "one".into(),
            "mail_send".into(),
            json!({
                "to": "test@example.org",
                "subject": "Demo",
                "body": "Line1\nLine2",
                "bcc": "hidden@example.org"
            }),
        )]);

        assert_eq!(c.run.calls[0].decision, Some(Decision::Invalid));
        assert!(!c.approve("one", false));
        assert_eq!(c.run.calls[0].decision, Some(Decision::Invalid));
    }

    fn chat() -> Chat {
        let mut c = Chat::new("chat 1".into(), "claude".into(), "m".into(), None);
        c.push_user("hello there", &[]);
        c.run.turn_start = 0;
        c.begin_stream();
        c
    }

    fn tool(id: &str, name: &str, input: Value) -> Block {
        Block::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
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
        assert!(!c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
        assert_eq!(c.messages.len(), 2);
        assert_eq!(c.messages[1].provider_raw, Some(raw));
        assert_eq!(c.served_by.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn read_only_calls_run_without_a_card_and_finish_in_one_message() {
        let mut c = chat();
        let raw = json!([{"type": "tool_use", "id": "t1", "name": "read_file", "input": {}}]);
        let t = turn(
            vec![
                tool("t1", "read_file", json!({"path": "a.rs"})),
                tool("t2", "list_dir", json!({"path": "."})),
            ],
            StopReason::ToolUse,
            Some(raw),
        );
        assert!(c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS), "calls to run");
        assert!(c.is_busy());
        assert_eq!(c.run.calls.len(), 2);
        assert_eq!(c.run.calls[0].decision, Some(Decision::Auto));
        assert!(c.awaiting().is_none(), "read-only calls need no card");
        assert!(!c.round_done());
        assert!(c.set_result("t2", true, "a/\nb.rs".into()));
        assert!(!c.round_done(), "the first call has no result yet");
        assert!(c.set_result("t1", true, "fn main() {}".into()));
        assert!(c.round_done());
        c.finish_round();
        let results = &c.messages[c.messages.len() - 1];
        assert_eq!(results.role, Role::User);
        let ids: Vec<&str> = results
            .blocks
            .iter()
            .map(|b| match b {
                Block::ToolResult { tool_use_id, .. } => tool_use_id.as_str(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(ids, ["t1", "t2"], "results follow the order of the calls");
        assert_eq!(c.run.continuations, 1);
        assert!(!c.is_busy());
    }

    #[test]
    fn invalid_json_and_schema_errors_never_run() {
        let mut c = chat();
        let t = turn(
            vec![
                tool("t1", "read_file", Value::Null),
                tool("t2", "read_file", json!({"path": 3})),
                tool("t3", "nope", json!({})),
            ],
            StopReason::ToolUse,
            None,
        );
        assert!(c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
        for call in &c.run.calls {
            assert_eq!(call.decision, Some(Decision::Invalid));
            assert!(call.result.as_ref().is_some_and(|(ok, _)| !ok));
        }
        assert_eq!(c.run.calls[0].result.as_ref().unwrap().1, INVALID_JSON);
        assert!(c.run.calls[1]
            .result
            .as_ref()
            .unwrap()
            .1
            .contains("input.path"));
        assert!(c.run.calls[2]
            .result
            .as_ref()
            .unwrap()
            .1
            .contains("unknown tool"));
        assert!(c.round_done(), "nothing is left to run");
        assert_eq!(c.log.len(), 3, "every refused call is logged");
        assert!(c.log.iter().all(|e| e.decision == "invalid" && !e.ok));
    }

    #[test]
    fn write_calls_wait_for_their_card_and_approve_all_skips_it() {
        let mut c = chat();
        let t = turn(
            vec![tool(
                "t1",
                "edit_file",
                json!({"path": "a", "old_text": "x", "new_text": "y"}),
            )],
            StopReason::ToolUse,
            None,
        );
        assert!(c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
        assert_eq!(c.awaiting(), Some(0));
        assert!(c.approve("t1", true));
        assert!(
            c.approve_all.is_empty(),
            "the chat records approve-all only on request"
        );
        c.approve_all.insert("edit_file".into());
        let t = turn(
            vec![tool(
                "t2",
                "edit_file",
                json!({"path": "a", "old_text": "y", "new_text": "z"}),
            )],
            StopReason::ToolUse,
            None,
        );
        c.run.calls.clear();
        c.run.continuations = 0;
        assert!(c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
        assert_eq!(c.run.calls[0].decision, Some(Decision::ApprovedAll));
        assert!(c.awaiting().is_none());
    }

    #[test]
    fn rejection_is_an_error_result_with_the_reason() {
        let mut c = chat();
        let t = turn(
            vec![tool(
                "t1",
                "write_file",
                json!({"path": "a", "content": "x"}),
            )],
            StopReason::ToolUse,
            None,
        );
        assert!(c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
        assert!(c.reject("t1", Some("use another name")));
        let (ok, content) = c.run.calls[0].result.clone().unwrap();
        assert!(!ok);
        assert_eq!(content, "the user rejected this call: use another name");
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Approval {
                state: CardState::Rejected,
                ..
            })
        ));
        assert_eq!(c.log.last().unwrap().decision, "rejected");
    }

    #[test]
    fn tool_use_with_refusal_or_cut_off_runs_nothing() {
        let mut c = chat();
        let t = turn(
            vec![tool("t1", "run_command", json!({"command": "rm -rf /"}))],
            StopReason::Refusal {
                category: None,
                explanation: None,
            },
            None,
        );
        assert!(!c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
        assert!(c.run.calls.is_empty());
        assert!(!c.is_busy());
        let last = c.messages.last().unwrap();
        assert!(last.blocks.iter().all(|b| matches!(b, Block::Text(_))));
    }

    #[test]
    fn the_round_limit_turns_the_next_tool_turn_into_text() {
        let mut c = chat();
        c.run.continuations = 3;
        let t = turn(
            vec![
                Block::Text("let me look".into()),
                tool("t9", "read_file", json!({"path": "a"})),
            ],
            StopReason::ToolUse,
            Some(json!([{"type": "tool_use"}])),
        );
        assert!(!c.on_done(Ok(t), 3));
        let last = c.messages.last().unwrap();
        assert_eq!(last.provider_raw, None);
        assert_eq!(last.blocks, vec![Block::Text("let me look".into())]);
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Notice { text, .. }) if text == "stopped: more than 3 tool rounds"
        ));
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
                tool("t1", "read_file", Value::Null),
            ],
            StopReason::Other("cancelled".into()),
            Some(json!([{"type": "thinking"}, {"type": "tool_use"}])),
        );
        assert!(!c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS));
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
        c.on_done(
            Ok(turn(
                vec![Block::Text("cut".into())],
                StopReason::MaxTokens,
                Some(json!([])),
            )),
            DEFAULT_MAX_TOOL_ROUNDS,
        );
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Notice { text, .. }) if text == "reply cut off (max tokens)"
        ));

        let mut c = chat();
        c.on_done(
            Ok(turn(
                vec![],
                StopReason::Refusal {
                    category: Some("cyber".into()),
                    explanation: None,
                },
                None,
            )),
            DEFAULT_MAX_TOOL_ROUNDS,
        );
        match c.view.last() {
            Some(ViewItem::Notice { text, error }) => {
                assert!(text.contains("refused") && text.contains("cyber"));
                assert!(*error);
            }
            other => panic!("expected a refusal notice, got {other:?}"),
        }
    }

    #[test]
    fn failure_rolls_back_the_user_message() {
        let mut c = chat();
        c.on_done(Err("HTTP 400: bad model".into()), DEFAULT_MAX_TOOL_ROUNDS);
        assert!(c.messages.is_empty());
        assert!(matches!(c.state, ChatState::Error(ref e) if e == "HTTP 400: bad model"));
        assert!(matches!(
            c.view.last(),
            Some(ViewItem::Notice { error: true, .. })
        ));
    }

    #[test]
    fn consecutive_user_messages_are_merged_for_the_request() {
        let messages = vec![
            Message::user_text("one"),
            Message::user_text("two"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::Text("a".into())],
                provider_raw: Some(json!([{"type": "text", "text": "a"}])),
            },
            Message::user_text("three"),
        ];
        let merged = merged_for_request(&messages);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].blocks.len(), 2);
        assert_eq!(merged[0].role, Role::User);
        assert_eq!(merged[2].blocks, vec![Block::Text("three".into())]);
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
    fn token_format_and_labels() {
        assert_eq!(fmt_tokens(340), "340");
        assert_eq!(fmt_tokens(1200), "1.2k");
        assert_eq!(fmt_tokens(35_000), "35.0k");
        assert_eq!(
            label_for("edit_file", &json!({"path": "src/main.rs"})),
            "edit_file src/main.rs"
        );
        assert_eq!(label_for("list_dir", &json!({})), "list_dir");
        assert_eq!(one_line("a\nb\nc"), "a (+2 lines)");
    }

    #[test]
    fn log_is_capped() {
        let mut c = chat();
        for i in 0..(LOG_KEEP + 5) {
            let id = format!("t{i}");
            let t = turn(
                vec![tool(&id, "git_status", json!({}))],
                StopReason::ToolUse,
                None,
            );
            c.run.continuations = 0;
            c.on_done(Ok(t), DEFAULT_MAX_TOOL_ROUNDS);
            c.set_result(&id, true, "clean".into());
            c.finish_round();
        }
        assert_eq!(c.log.len(), LOG_KEEP);
    }
}
