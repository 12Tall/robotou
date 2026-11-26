//! Provider-neutral chat types. Each provider converts these to its wire format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default `max_tokens` for a request (the Claude API is always streamed with this value).
pub const DEFAULT_MAX_TOKENS: u32 = 64000;

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
}

/// One message of the history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
    /// The assistant content exactly as the provider returned it (Claude: the full content array,
    /// thinking signatures included). When present, providers that can use it send it unchanged.
    pub provider_raw: Option<Value>,
}

impl Message {
    /// A user message with one text block.
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            blocks: vec![Block::Text(text.into())],
            provider_raw: None,
        }
    }
}

/// One block of a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Block {
    Text(String),
    /// A tool call. `input` is [`Value::Null`] when the model's JSON could not be parsed; such a
    /// call must be answered with an `INVALID_JSON` error result and never run.
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
    /// Model reasoning. `raw` is the block as the provider sent it (Claude: with its signature),
    /// kept so it can be sent back unchanged.
    Thinking {
        text: String,
        raw: Value,
    },
}

/// Risk level of a tool. Read-only tools run automatically; the rest need approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    ReadOnly,
    Write,
    Exec,
    /// Sends requests to the web (search, page reads): needs approval like the others.
    Network,
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the input (object, see [`crate::schema`] for the subset we validate).
    pub schema: Value,
    pub risk: Risk,
}

/// A request to a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    /// Claude `output_config.effort` (`low`, `medium`, `high`, `xhigh`, `max`). Ignored by providers
    /// that have no such setting.
    pub effort: Option<String>,
    pub max_tokens: u32,
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal {
        category: Option<String>,
        explanation: Option<String>,
    },
    /// Anything else, including `"cancelled"` when the caller cancelled the stream.
    Other(String),
}

/// One finished assistant turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// The assistant message (role `Assistant`). `provider_raw` is set for Claude.
    pub message: Message,
    pub stop: StopReason,
    /// The model id the provider reports as having served the turn (may differ from the requested
    /// one when a server-side fallback was used).
    pub served_by: String,
}

/// Progress reported while a turn streams.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Started {
        model: String,
    },
    TextDelta(String),
    ThinkingDelta(String),
    ToolUseStart {
        id: String,
        name: String,
    },
    ToolInputDelta {
        id: String,
        partial: String,
    },
    Usage {
        input: u64,
        output: u64,
        cache_read: u64,
    },
    Retrying {
        attempt: u32,
        wait_ms: u64,
        reason: String,
    },
}
