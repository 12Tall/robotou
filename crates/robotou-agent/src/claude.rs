//! Claude Messages API provider: `POST {base}/v1/messages` with `stream: true`, SSE parsed into
//! [`StreamEvent`]s and a [`Turn`] whose `provider_raw` is the content array as the API returns it
//! non-streamed, so the next request can send it back unchanged.

use std::collections::BTreeMap;
use std::fmt;
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::credential::{KeyCommand, Secret};
use crate::provider::{
    cancelled_turn, http_agent, post_with_retry, Provider, ProviderConfig, ProviderError,
    RetryPolicy,
};
use crate::sse::SseReader;
use crate::types::{Block, ChatRequest, Message, Role, StopReason, StreamEvent, Turn};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const API_VERSION: &str = "2026-10-21";
pub const OAUTH_BETA: &str = "oauth-2025-04-20";
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// How the key is sent.
#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    /// `x-api-key` header.
    ApiKey(Secret),
    /// `Authorization: Bearer` header plus the OAuth beta.
    Bearer(Secret),
    /// An `x-api-key` from the provider's `api_key_command`, run when a request needs it.
    Command(KeyCommand),
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
            Auth::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Auth::Command(c) => write!(f, "Command({:?})", c.source),
        }
    }
}

pub struct ClaudeProvider {
    pub base_url: String,
    pub auth: Auth,
    /// Opt into server-side fallbacks (`fallbacks: "default"` and the beta header).
    pub fallbacks: bool,
    pub http: ureq::Agent,
    /// Backoff for 429, 5xx and connection errors.
    pub retry: RetryPolicy,
}

impl ClaudeProvider {
    /// Reads credentials and the base URL from the process environment.
    pub fn from_env(cfg: &ProviderConfig) -> Result<Self> {
        Self::from_lookup(cfg, |k| std::env::var(k).ok())
    }

    /// Credentials: `ANTHROPIC_API_KEY`, else `ANTHROPIC_AUTH_TOKEN` (Bearer), else the variable
    /// named in the config. `ANTHROPIC_BASE_URL` overrides the configured base URL.
    pub fn from_lookup(cfg: &ProviderConfig, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
        let auth = if let Some(k) = get("ANTHROPIC_API_KEY") {
            Auth::ApiKey(k.into())
        } else if let Some(t) = get("ANTHROPIC_AUTH_TOKEN") {
            Auth::Bearer(t.into())
        } else if let Some(k) = cfg.api_key_env.as_deref().and_then(get) {
            Auth::ApiKey(k.into())
        } else if let Some(command) = crate::provider::key_command(cfg) {
            Auth::Command(command)
        } else {
            return Err(ProviderError::MissingKey {
                provider: cfg.name.clone(),
                vars:
                    "ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN, api_key_file or api_key_command)"
                        .to_string(),
            }
            .into());
        };
        let base_url = get("ANTHROPIC_BASE_URL").unwrap_or_else(|| cfg.base_url.clone());
        Ok(Self {
            base_url,
            auth,
            fallbacks: cfg.fallbacks,
            http: http_agent(),
            retry: RetryPolicy::default(),
        })
    }

    /// The messages endpoint.
    pub fn url(&self) -> String {
        format!("{}/v1/messages", self.base_url.trim_end_matches('/'))
    }

    /// Request headers, in a fixed order. Betas are combined in one `anthropic-beta` header.
    /// With [`Auth::Command`] the key header is left out: it is only known at request time.
    pub fn headers(&self) -> Vec<(String, String)> {
        self.headers_with(None)
    }

    /// The headers, with `command_key` as the key of an [`Auth::Command`].
    fn headers_with(&self, command_key: Option<&Secret>) -> Vec<(String, String)> {
        let mut h = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("anthropic-version".to_string(), API_VERSION.to_string()),
        ];
        let mut betas = Vec::new();
        match &self.auth {
            Auth::ApiKey(k) => h.push(("x-api-key".to_string(), k.expose().to_string())),
            Auth::Bearer(t) => {
                h.push((
                    "authorization".to_string(),
                    format!("Bearer {}", t.expose()),
                ));
                betas.push(OAUTH_BETA);
            }
            Auth::Command(_) => {
                if let Some(k) = command_key {
                    h.push(("x-api-key".to_string(), k.expose().to_string()));
                }
            }
        }
        if self.fallbacks {
            betas.push(FALLBACK_BETA);
        }
        if !betas.is_empty() {
            h.push(("anthropic-beta".to_string(), betas.join(",")));
        }
        h
    }

    /// The JSON body for a request.
    pub fn request_body(&self, req: &ChatRequest) -> Value {
        build_body(req, self.fallbacks)
    }
}

/// Builds the Messages API body. Never sends `temperature`, `top_p`, `top_k`, `thinking` or a
/// prefilled assistant turn.
pub fn build_body(req: &ChatRequest, fallbacks: bool) -> Value {
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "system": [{
            "type": "text",
            "text": req.system,
            "cache_control": {"type": "ephemeral"}
        }],
        "messages": req.messages.iter().map(message_json).collect::<Vec<_>>(),
    });
    let obj = body.as_object_mut().expect("object literal");
    if !req.tools.is_empty() {
        let last = req.tools.len() - 1;
        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.schema,
                    "eager_input_streaming": true
                });
                if i == last {
                    tool["cache_control"] = json!({"type": "ephemeral"});
                }
                tool
            })
            .collect();
        obj.insert("tools".to_string(), Value::Array(tools));
    }
    if let Some(effort) = &req.effort {
        obj.insert("output_config".to_string(), json!({"effort": effort}));
    }
    if fallbacks {
        obj.insert("fallbacks".to_string(), json!("default"));
    }
    body
}

fn message_json(m: &Message) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let raw = match (m.role, &m.provider_raw) {
        (Role::Assistant, Some(Value::Array(a))) => Some(a.clone()),
        _ => None,
    };
    let content = match raw {
        Some(a) => a,
        None => m.blocks.iter().map(block_json).collect(),
    };
    json!({"role": role, "content": content})
}

fn block_json(b: &Block) -> Value {
    match b {
        Block::Text(t) => json!({"type": "text", "text": t}),
        Block::ToolUse { id, name, input } => json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": if input.is_null() { json!({}) } else { input.clone() }
        }),
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let mut v = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content
            });
            if *is_error {
                v["is_error"] = json!(true);
            }
            v
        }
        Block::Thinking { raw, .. } => raw.clone(),
    }
}

impl Provider for ClaudeProvider {
    fn name(&self) -> &str {
        "claude"
    }

    fn stream(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<Turn> {
        let body = serde_json::to_string(&self.request_body(req))?;
        let command = match &self.auth {
            Auth::Command(command) => Some(command),
            _ => None,
        };
        let resp = crate::credential::with_command_key(command, |key| {
            post_with_retry(
                &self.http,
                &self.url(),
                &self.headers_with(key),
                &body,
                &self.retry,
                cancel,
                sink,
            )
        })?;
        let Some(resp) = resp else {
            return Ok(cancelled_turn(String::new()));
        };
        let reader = std::io::BufReader::new(resp.into_body().into_reader());
        parse_stream(reader, cancel, sink)
    }
}

/// One content block while it streams.
struct Acc {
    /// The `content_block` of `content_block_start`, updated with the accumulated deltas.
    raw: Value,
    /// Text or thinking accumulated so far.
    text: String,
    /// Signature of a thinking block.
    sig: Option<String>,
    /// Tool input JSON accumulated from `input_json_delta`.
    json: String,
}

#[derive(Default)]
struct StreamState {
    blocks: BTreeMap<u64, Acc>,
    model: String,
    stop_reason: Option<String>,
    stop_details: Value,
    input: u64,
    cache_read: u64,
    output: u64,
    cancelled: bool,
}

/// Parses a Messages API event stream. `cancel` is checked before each event.
pub fn parse_stream<R: BufRead>(
    reader: R,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(StreamEvent),
) -> Result<Turn> {
    let mut sse = SseReader::new(reader);
    let mut st = StreamState::default();
    loop {
        if cancel.load(Ordering::Relaxed) {
            st.cancelled = true;
            break;
        }
        let Some(ev) = sse.next_event().context("reading Claude stream")? else {
            break;
        };
        let data: Value = serde_json::from_str(&ev.data)
            .with_context(|| format!("invalid JSON in Claude '{}' event", ev.event))?;
        let kind = data["type"].as_str().unwrap_or(&ev.event).to_string();
        if st.apply(&kind, &data, sink)? {
            break;
        }
    }
    Ok(st.finish())
}

impl StreamState {
    /// Applies one event. Returns `true` at `message_stop`.
    fn apply(
        &mut self,
        kind: &str,
        data: &Value,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<bool> {
        match kind {
            "message_start" => {
                let msg = &data["message"];
                self.model = msg["model"].as_str().unwrap_or_default().to_string();
                sink(StreamEvent::Started {
                    model: self.model.clone(),
                });
                self.take_usage(&msg["usage"]);
                self.emit_usage(sink);
            }
            "content_block_start" => {
                let index = data["index"].as_u64().unwrap_or(0);
                let raw = data["content_block"].clone();
                let text = match raw["type"].as_str() {
                    Some("text") => raw["text"].as_str().unwrap_or_default().to_string(),
                    Some("thinking") => raw["thinking"].as_str().unwrap_or_default().to_string(),
                    _ => String::new(),
                };
                match raw["type"].as_str() {
                    Some("tool_use") => sink(StreamEvent::ToolUseStart {
                        id: raw["id"].as_str().unwrap_or_default().to_string(),
                        name: raw["name"].as_str().unwrap_or_default().to_string(),
                    }),
                    Some("text") if !text.is_empty() => sink(StreamEvent::TextDelta(text.clone())),
                    Some("thinking") if !text.is_empty() => {
                        sink(StreamEvent::ThinkingDelta(text.clone()))
                    }
                    _ => {}
                }
                self.blocks.insert(
                    index,
                    Acc {
                        raw,
                        text,
                        sig: None,
                        json: String::new(),
                    },
                );
            }
            "content_block_delta" => {
                let index = data["index"].as_u64().unwrap_or(0);
                let delta = &data["delta"];
                let Some(acc) = self.blocks.get_mut(&index) else {
                    return Ok(false);
                };
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let t = delta["text"].as_str().unwrap_or_default();
                        acc.text.push_str(t);
                        sink(StreamEvent::TextDelta(t.to_string()));
                    }
                    Some("thinking_delta") => {
                        let t = delta["thinking"].as_str().unwrap_or_default();
                        acc.text.push_str(t);
                        sink(StreamEvent::ThinkingDelta(t.to_string()));
                    }
                    Some("signature_delta") => {
                        acc.sig
                            .get_or_insert_with(String::new)
                            .push_str(delta["signature"].as_str().unwrap_or_default());
                    }
                    Some("input_json_delta") => {
                        let partial = delta["partial_json"].as_str().unwrap_or_default();
                        acc.json.push_str(partial);
                        let id = acc.raw["id"].as_str().unwrap_or_default().to_string();
                        sink(StreamEvent::ToolInputDelta {
                            id,
                            partial: partial.to_string(),
                        });
                    }
                    _ => merge_unknown_delta(&mut acc.raw, delta),
                }
            }
            "message_delta" => {
                if let Some(r) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(r.to_string());
                }
                if !data["delta"]["stop_details"].is_null() {
                    self.stop_details = data["delta"]["stop_details"].clone();
                }
                self.take_usage(&data["usage"]);
                self.emit_usage(sink);
            }
            "message_stop" => return Ok(true),
            "error" => {
                let e = &data["error"];
                bail!(
                    "Claude stream error ({}): {}",
                    e["type"].as_str().unwrap_or("unknown"),
                    e["message"].as_str().unwrap_or("no message")
                );
            }
            // "ping" and anything new are ignored.
            _ => {}
        }
        Ok(false)
    }

    fn take_usage(&mut self, u: &Value) {
        if let Some(n) = u["input_tokens"].as_u64() {
            self.input = n;
        }
        if let Some(n) = u["cache_read_input_tokens"].as_u64() {
            self.cache_read = n;
        }
        if let Some(n) = u["output_tokens"].as_u64() {
            self.output = n;
        }
    }

    fn emit_usage(&self, sink: &mut dyn FnMut(StreamEvent)) {
        sink(StreamEvent::Usage {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
        });
    }

    fn finish(self) -> Turn {
        let mut raws = Vec::new();
        let mut blocks = Vec::new();
        for acc in self.blocks.into_values() {
            let (raw, block) = finalize(acc);
            raws.push(raw);
            blocks.extend(block);
        }
        let stop = if self.cancelled {
            StopReason::Other("cancelled".to_string())
        } else {
            match self.stop_reason.as_deref() {
                Some("end_turn") => StopReason::EndTurn,
                Some("tool_use") => StopReason::ToolUse,
                Some("max_tokens") => StopReason::MaxTokens,
                Some("refusal") => StopReason::Refusal {
                    category: self.stop_details["category"].as_str().map(str::to_string),
                    explanation: self.stop_details["explanation"]
                        .as_str()
                        .map(str::to_string),
                },
                Some(other) => StopReason::Other(other.to_string()),
                None => StopReason::Other("no stop_reason".to_string()),
            }
        };
        Turn {
            message: Message {
                role: Role::Assistant,
                blocks,
                provider_raw: Some(Value::Array(raws)),
            },
            stop,
            served_by: self.model,
        }
    }
}

/// Unknown block types are kept in `provider_raw` only. Their string-valued deltas are appended
/// to the same-named field of the block (for example a `fallback` block's `text`).
fn merge_unknown_delta(raw: &mut Value, delta: &Value) {
    let (Some(obj), Some(target)) = (delta.as_object(), raw.as_object_mut()) else {
        return;
    };
    for (k, v) in obj {
        if k == "type" {
            continue;
        }
        if let Some(s) = v.as_str() {
            let merged = match target.get(k).and_then(Value::as_str) {
                Some(old) => format!("{old}{s}"),
                None => s.to_string(),
            };
            target.insert(k.clone(), Value::String(merged));
        }
    }
}

/// The finished raw block and, for the types robotou acts on, the [`Block`].
fn finalize(acc: Acc) -> (Value, Option<Block>) {
    let mut raw = acc.raw;
    match raw["type"].as_str().unwrap_or_default() {
        "text" => {
            raw["text"] = Value::String(acc.text.clone());
            let block = (!acc.text.is_empty()).then_some(Block::Text(acc.text));
            (raw, block)
        }
        "thinking" => {
            raw["thinking"] = Value::String(acc.text.clone());
            if let Some(sig) = acc.sig {
                raw["signature"] = Value::String(sig);
            }
            let block = Block::Thinking {
                text: acc.text,
                raw: raw.clone(),
            };
            (raw, Some(block))
        }
        "tool_use" => {
            let id = raw["id"].as_str().unwrap_or_default().to_string();
            let name = raw["name"].as_str().unwrap_or_default().to_string();
            let (raw_input, block_input) = if acc.json.trim().is_empty() {
                let input = if raw["input"].is_null() {
                    json!({})
                } else {
                    raw["input"].clone()
                };
                (input.clone(), input)
            } else {
                match serde_json::from_str::<Value>(&acc.json) {
                    Ok(v) => (v.clone(), v),
                    // Keep the turn valid for the API; the app answers the call with INVALID_JSON.
                    Err(_) => (json!({}), Value::Null),
                }
            };
            raw["input"] = raw_input;
            (
                raw,
                Some(Block::ToolUse {
                    id,
                    name,
                    input: block_input,
                }),
            )
        }
        _ => (raw, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_support::{serve, Canned};
    use crate::tools;
    use crate::types::{Risk, ToolDef};
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    /// A full turn: thinking with signature, text, an unknown `fallback` block, and a tool call whose
    /// input arrives in three pieces. Includes a ping, usage and `stop_reason: tool_use`.
    const FIXTURE: &str = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":25,\"cache_read_input_tokens\":10,\"output_tokens\":1}}}

event: ping
data: {\"type\": \"ping\"}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me \"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"think.\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"SIG==\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Reading the file.\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":1}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"fallback\",\"model\":\"claude-sonnet-5\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"fallback_delta\",\"note\":\"served \"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"fallback_delta\",\"note\":\"again\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":2}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\": \\\"src/a\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\".rs\\\"}\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":3}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":42}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

    fn parse(input: &str, cancel: &AtomicBool) -> (Result<Turn>, Vec<StreamEvent>) {
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let turn = parse_stream(Cursor::new(input.as_bytes().to_vec()), cancel, &mut sink);
        (turn, events)
    }

    fn request(messages: Vec<Message>, tools: Vec<ToolDef>) -> ChatRequest {
        ChatRequest {
            model: "claude-opus-5-5".to_string(),
            system: "You are robotou's agent.".to_string(),
            messages,
            tools,
            effort: Some("medium".to_string()),
            max_tokens: crate::types::DEFAULT_MAX_TOKENS,
        }
    }

    fn provider(base_url: &str, auth: Auth, fallbacks: bool) -> ClaudeProvider {
        ClaudeProvider {
            base_url: base_url.to_string(),
            auth,
            fallbacks,
            http: crate::provider::test_support::test_agent(),
            retry: RetryPolicy {
                delays: vec![Duration::ZERO, Duration::ZERO],
            },
        }
    }

    #[test]
    fn request_body_matches_the_spec() {
        let tools = tools::all();
        let last_name = tools.last().unwrap().name.clone();
        let messages = vec![
            Message::user_text("What is in a.rs?"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolUse {
                    id: "toolu_1".into(),
                    name: "read_file".into(),
                    input: json!({"path": "a.rs"}),
                }],
                provider_raw: None,
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    tool_use_id: "toolu_1".into(),
                    content: "missing".into(),
                    is_error: true,
                }],
                provider_raw: None,
            },
        ];
        let req = request(messages, tools);
        let body = build_body(&req, true);

        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["max_tokens"], 64000);
        assert_eq!(body["stream"], true);
        assert_eq!(body["output_config"], json!({"effort": "medium"}));
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("top_k").is_none());
        assert!(body.get("thinking").is_none());
        assert!(body.get("tool_choice").is_none());

        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "You are robotou's agent.",
                "cache_control": {"type": "ephemeral"}
            }])
        );

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 13);
        for (i, t) in tools.iter().enumerate() {
            assert_eq!(t["eager_input_streaming"], true, "tool {i}");
            assert!(t.get("input_schema").is_some());
            assert_eq!(
                t.get("cache_control").is_some(),
                t["name"] == last_name.as_str()
            );
        }
        assert_eq!(
            tools.last().unwrap()["cache_control"],
            json!({"type": "ephemeral"})
        );

        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "What is in a.rs?"}]},
                {"role": "assistant", "content": [{
                    "type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.rs"}
                }]},
                {"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "toolu_1", "content": "missing", "is_error": true
                }]}
            ])
        );
    }

    #[test]
    fn request_body_omits_optional_parts() {
        let mut req = request(vec![Message::user_text("hi")], Vec::new());
        req.effort = None;
        let body = build_body(&req, false);
        assert!(body.get("tools").is_none());
        assert!(body.get("output_config").is_none());
        assert!(body.get("fallbacks").is_none());
    }

    #[test]
    fn headers_for_api_key_and_bearer() {
        let p = provider("https://example.test", Auth::ApiKey("k1".into()), true);
        let h: Vec<(String, String)> = p
            .headers()
            .into_iter()
            .map(|(k, v)| (k.to_lowercase(), v))
            .collect();
        let get = |name: &str| h.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        assert_eq!(get("x-api-key").as_deref(), Some("k1"));
        assert_eq!(get("anthropic-version").as_deref(), Some("2026-10-21"));
        assert_eq!(get("anthropic-beta").as_deref(), Some(FALLBACK_BETA));
        assert_eq!(get("authorization"), None);

        let p = provider("https://example.test", Auth::Bearer("tok".into()), true);
        let h: Vec<(String, String)> = p
            .headers()
            .into_iter()
            .map(|(k, v)| (k.to_lowercase(), v))
            .collect();
        let get = |name: &str| h.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        assert_eq!(get("authorization").as_deref(), Some("Bearer tok"));
        assert_eq!(get("x-api-key"), None);
        assert_eq!(
            get("anthropic-beta").as_deref(),
            Some("oauth-2025-04-20,server-side-fallback-2026-07-01")
        );
        assert_eq!(h.iter().filter(|(k, _)| k == "anthropic-beta").count(), 1);

        let p = provider("https://example.test", Auth::ApiKey("k".into()), false);
        assert!(p
            .headers()
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("anthropic-beta")));
    }

    #[test]
    fn url_joins_base_and_trims_slash() {
        let p = provider("http://127.0.0.1:9/", Auth::ApiKey("k".into()), false);
        assert_eq!(p.url(), "http://127.0.0.1:9/v1/messages");
    }

    #[test]
    fn auth_debug_does_not_print_the_key() {
        let s = format!("{:?}", Auth::ApiKey("sk-secret".into()));
        assert!(!s.contains("sk-secret"));
    }

    fn cfg() -> ProviderConfig {
        crate::provider::presets().remove(0)
    }

    #[test]
    fn credentials_precedence() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let p = ClaudeProvider::from_lookup(
            &cfg(),
            env(&[
                ("ANTHROPIC_API_KEY", "key"),
                ("ANTHROPIC_AUTH_TOKEN", "tok"),
            ]),
        )
        .unwrap();
        assert!(matches!(p.auth, Auth::ApiKey(ref k) if k == "key"));

        let p =
            ClaudeProvider::from_lookup(&cfg(), env(&[("ANTHROPIC_AUTH_TOKEN", "tok")])).unwrap();
        assert!(matches!(p.auth, Auth::Bearer(ref k) if k == "tok"));

        let p = ClaudeProvider::from_lookup(
            &cfg(),
            env(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:1234")]),
        );
        assert!(p.is_err());
    }

    #[test]
    fn missing_key_error_text() {
        let err = ClaudeProvider::from_lookup(&cfg(), |_| None).err().unwrap();
        assert_eq!(
            err.to_string(),
            "set ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN, api_key_file or api_key_command) to use the claude \
             provider"
        );
    }

    #[test]
    fn base_url_from_env_overrides_config() {
        let p = ClaudeProvider::from_lookup(&cfg(), |k| match k {
            "ANTHROPIC_API_KEY" => Some("k".into()),
            "ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:7".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(p.base_url, "http://127.0.0.1:7");
    }

    #[test]
    fn stream_fixture_text_thinking_fallback_and_tool_use() {
        let cancel = AtomicBool::new(false);
        let (turn, events) = parse(FIXTURE, &cancel);
        let turn = turn.unwrap();

        assert_eq!(turn.stop, StopReason::ToolUse);
        assert_eq!(turn.served_by, "claude-opus-5-5");
        assert_eq!(turn.message.role, Role::Assistant);

        assert_eq!(
            turn.message.blocks,
            vec![
                Block::Thinking {
                    text: "Let me think.".into(),
                    raw: json!({"type": "thinking", "thinking": "Let me think.", "signature": "SIG=="}),
                },
                Block::Text("Reading the file.".into()),
                Block::ToolUse {
                    id: "toolu_1".into(),
                    name: "read_file".into(),
                    input: json!({"path": "src/a.rs"}),
                },
            ]
        );

        assert_eq!(
            turn.message.provider_raw,
            Some(json!([
                {"type": "thinking", "thinking": "Let me think.", "signature": "SIG=="},
                {"type": "text", "text": "Reading the file."},
                {"type": "fallback", "model": "claude-sonnet-5", "note": "served again"},
                {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "src/a.rs"}}
            ]))
        );

        assert_eq!(
            events,
            vec![
                StreamEvent::Started {
                    model: "claude-opus-5-5".into()
                },
                StreamEvent::Usage {
                    input: 25,
                    output: 1,
                    cache_read: 10
                },
                StreamEvent::ThinkingDelta("Let me ".into()),
                StreamEvent::ThinkingDelta("think.".into()),
                StreamEvent::TextDelta("Reading the file.".into()),
                StreamEvent::ToolUseStart {
                    id: "toolu_1".into(),
                    name: "read_file".into()
                },
                StreamEvent::ToolInputDelta {
                    id: "toolu_1".into(),
                    partial: "{\"pa".into()
                },
                StreamEvent::ToolInputDelta {
                    id: "toolu_1".into(),
                    partial: "th\": \"src/a".into()
                },
                StreamEvent::ToolInputDelta {
                    id: "toolu_1".into(),
                    partial: ".rs\"}".into()
                },
                StreamEvent::Usage {
                    input: 25,
                    output: 42,
                    cache_read: 10
                },
            ]
        );
    }

    #[test]
    fn provider_raw_round_trips_into_the_next_request() {
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(FIXTURE, &cancel);
        let turn = turn.unwrap();
        let raw = turn.message.provider_raw.clone().unwrap();
        let messages = vec![
            Message::user_text("read it"),
            turn.message.clone(),
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    tool_use_id: "toolu_1".into(),
                    content: "fn main() {}".into(),
                    is_error: false,
                }],
                provider_raw: None,
            },
        ];
        let body = build_body(&request(messages, Vec::new()), false);
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"], raw);
    }

    #[test]
    fn tool_input_that_does_not_parse_is_null_and_empty_in_raw() {
        let input = "\
event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t9\",\"name\":\"run_command\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\": \\\"ls\"}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}

event: message_stop
data: {\"type\":\"message_stop\"}

";
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(input, &cancel);
        let turn = turn.unwrap();
        assert_eq!(
            turn.message.blocks,
            vec![Block::ToolUse {
                id: "t9".into(),
                name: "run_command".into(),
                input: Value::Null
            }]
        );
        assert_eq!(turn.message.provider_raw.unwrap()[0]["input"], json!({}));
    }

    #[test]
    fn refusal_with_stop_details() {
        let input = "\
event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",\"category\":\"cyber\",\"explanation\":\"Not helping with that.\"}},\"usage\":{\"output_tokens\":5}}

event: message_stop
data: {\"type\":\"message_stop\"}

";
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(input, &cancel);
        assert_eq!(
            turn.unwrap().stop,
            StopReason::Refusal {
                category: Some("cyber".into()),
                explanation: Some("Not helping with that.".into())
            }
        );
    }

    #[test]
    fn other_stop_reasons_map() {
        for (reason, expected) in [
            ("end_turn", StopReason::EndTurn),
            ("max_tokens", StopReason::MaxTokens),
            ("pause_turn", StopReason::Other("pause_turn".into())),
        ] {
            let input = format!(
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{\"output_tokens\":1}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            );
            let cancel = AtomicBool::new(false);
            let (turn, _) = parse(&input, &cancel);
            assert_eq!(turn.unwrap().stop, expected, "{reason}");
        }
    }

    #[test]
    fn error_event_is_an_error() {
        let input = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(input, &cancel);
        let err = turn.unwrap_err().to_string();
        assert!(
            err.contains("overloaded_error") && err.contains("Overloaded"),
            "{err}"
        );
    }

    #[test]
    fn cancellation_mid_stream_keeps_the_partial_turn() {
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let mut sink = |e: StreamEvent| {
            if e == StreamEvent::TextDelta("Reading the file.".into()) {
                cancel.store(true, Ordering::Relaxed);
            }
            events.push(e);
        };
        let turn =
            parse_stream(Cursor::new(FIXTURE.as_bytes().to_vec()), &cancel, &mut sink).unwrap();
        assert_eq!(turn.stop, StopReason::Other("cancelled".into()));
        assert_eq!(
            turn.message.blocks,
            vec![
                Block::Thinking {
                    text: "Let me think.".into(),
                    raw: json!({"type": "thinking", "thinking": "Let me think.", "signature": "SIG=="}),
                },
                Block::Text("Reading the file.".into()),
            ]
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolUseStart { .. })));
    }

    #[test]
    fn stream_over_http_with_529_then_success_retries_with_retry_after() {
        let sse = FIXTURE.to_string();
        let (base, requests) = serve(vec![
            Canned::json(
                529,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            )
            .header("retry-after", "0"),
            Canned::sse(sse),
        ]);
        let p = provider(&base, Auth::ApiKey("test-key".into()), true);
        let req = request(vec![Message::user_text("hi")], tools::all());
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let turn = p.stream(&req, &cancel, &mut |e| events.push(e)).unwrap();
        assert_eq!(turn.stop, StopReason::ToolUse);

        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Retrying { attempt: 1, wait_ms: 0, reason } if reason.contains("529") && reason.contains("Overloaded")
        )));

        let first = requests.recv().unwrap();
        let second = requests.recv().unwrap();
        for raw in [&first, &second] {
            let lower = raw.to_lowercase();
            assert!(lower.contains("x-api-key: test-key"), "{raw}");
            assert!(lower.contains("anthropic-version: 2026-10-21"), "{raw}");
            assert!(
                lower.contains("anthropic-beta: server-side-fallback-2026-07-01"),
                "{raw}"
            );
            assert!(raw.contains("\"stream\":true"), "{raw}");
            assert!(raw.contains("\"fallbacks\":\"default\""), "{raw}");
            assert!(raw.starts_with("POST /v1/messages "), "{raw}");
        }
    }

    #[test]
    fn retries_exhausted_reports_the_api_message() {
        let (base, requests) = serve(vec![
            Canned::json(500, r#"{"error":{"message":"boom one"}}"#),
            Canned::json(500, r#"{"error":{"message":"boom two"}}"#),
            Canned::json(503, r#"{"error":{"message":"boom three"}}"#),
        ]);
        let p = provider(&base, Auth::ApiKey("k".into()), false);
        let req = request(vec![Message::user_text("hi")], Vec::new());
        let cancel = AtomicBool::new(false);
        let mut retries = 0;
        let err = p
            .stream(&req, &cancel, &mut |e| {
                if matches!(e, StreamEvent::Retrying { .. }) {
                    retries += 1;
                }
            })
            .unwrap_err()
            .to_string();
        assert_eq!(retries, 2);
        assert_eq!(err, "HTTP 503: boom three");
        assert_eq!(requests.iter().count(), 3);
    }

    #[test]
    fn client_error_is_not_retried() {
        let (base, requests) = serve(vec![Canned::json(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"model: unknown model"}}"#,
        )]);
        let p = provider(&base, Auth::ApiKey("k".into()), false);
        let req = request(vec![Message::user_text("hi")], Vec::new());
        let cancel = AtomicBool::new(false);
        let err = p
            .stream(&req, &cancel, &mut |_| {})
            .unwrap_err()
            .to_string();
        assert_eq!(err, "HTTP 400: model: unknown model");
        assert_eq!(requests.iter().count(), 1);
    }

    #[test]
    fn cancel_during_retry_wait_returns_quickly() {
        let (base, _requests) = serve(vec![Canned::json(529, "{}")]);
        let mut p = provider(&base, Auth::ApiKey("k".into()), false);
        p.retry = RetryPolicy {
            delays: vec![Duration::from_secs(30)],
        };
        let req = request(vec![Message::user_text("hi")], Vec::new());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let turn = p.stream(&req, &cancel, &mut |_| {}).unwrap();
        setter.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(turn.stop, StopReason::Other("cancelled".into()));
    }

    #[test]
    fn tool_schemas_are_sent_verbatim() {
        // Sanity: the request carries every tool with its schema verbatim.
        let t = ToolDef {
            name: "x".into(),
            description: "d".into(),
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            risk: Risk::ReadOnly,
        };
        let body = build_body(&request(vec![], vec![t.clone()]), false);
        assert_eq!(body["tools"][0]["input_schema"], t.schema);
    }
}
