//! Agent core of robotou: provider-neutral chat types, streaming providers for the Claude
//! Messages API and OpenAI-compatible `/chat/completions` endpoints, tool schemas and a small
//! schema validator for tool input. No UI and no network in tests.

pub mod chat;
pub mod claude;
pub mod config;
pub mod credential;
pub mod diff;
pub mod markdown;
pub mod openai;
pub mod pane;
pub mod provider;
pub mod schema;
pub mod sse;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tools;
pub mod types;

pub use pane::AgentPane;
pub use provider::{build, build_with_key, check, presets, Provider, ProviderConfig, ProviderKind};
pub use types::{
    Block, ChatRequest, Message, Risk, Role, StopReason, StreamEvent, ToolDef, Turn,
    DEFAULT_MAX_TOKENS,
};

#[cfg(test)]
mod agent_tests;
