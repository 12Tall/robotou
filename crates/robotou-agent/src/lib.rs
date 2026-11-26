//! Agent core of robotou: provider-neutral chat types, streaming providers for the Claude
//! Messages API and OpenAI-compatible `/chat/completions` endpoints, tool schemas and a small
//! schema validator for tool input. No UI and no network in tests.

pub mod claude;
pub mod openai;
pub mod provider;
pub mod schema;
pub mod sse;
pub mod tools;
pub mod types;

pub use provider::{build, presets, Provider, ProviderConfig, ProviderKind};
pub use types::{
    Block, ChatRequest, Message, Risk, Role, StopReason, StreamEvent, ToolDef, Turn,
    DEFAULT_MAX_TOKENS,
};
