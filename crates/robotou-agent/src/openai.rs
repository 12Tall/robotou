//! OpenAI-compatible `POST {base}/chat/completions` provider. Covers OpenAI, OpenRouter, LM Studio,
//! vLLM, Ollama (`http://localhost:11434/v1`) and Gemini (`.../v1beta/openai`).

use std::collections::BTreeMap;
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::provider::{cancelled_turn, http_agent, post_with_retry, Provider, RetryPolicy};
use crate::sse::SseReader;
use crate::types::{Block, ChatRequest, Message, Role, StopReason, StreamEvent, Turn};

pub struct OpenAiProvider {
    /// The provider name from the config (`openai`, `ollama`, ...).
    pub name: String,
    pub base_url: String,
    /// Sent as `Authorization: Bearer`. `None` for keyless servers.
    pub api_key: Option<crate::credential::Secret>,
    /// Where the key comes from when there is no `api_key` (ADR 0002).
    pub key_command: Option<crate::credential::KeyCommand>,
    /// Extra headers, for example routing headers some gateways want.
    pub extra_headers: Vec<(String, String)>,
    pub http: ureq::Agent,
    pub retry: RetryPolicy,
}

impl OpenAiProvider {
    pub fn new(name: String, base_url: String, api_key: Option<String>) -> Self {
        Self {
            name,
            base_url,
            api_key: api_key.map(crate::credential::Secret::from),
            key_command: None,
            extra_headers: Vec::new(),
            http: http_agent(),
            retry: RetryPolicy::default(),
        }
    }

    pub fn url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    pub fn headers(&self) -> Vec<(String, String)> {
        self.headers_with(self.api_key.as_ref())
    }

    /// The headers, with `key` as the bearer token.
    fn headers_with(&self, key: Option<&crate::credential::Secret>) -> Vec<(String, String)> {
        let mut h = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(key) = key {
            h.push((
                "authorization".to_string(),
                format!("Bearer {}", key.expose()),
            ));
        }
        h.extend(self.extra_headers.iter().cloned());
        h
    }

    /// The chat completions body. `max_tokens` and `reasoning_effort` are not sent: several
    /// OpenAI models reject the first, and most servers reject the second.
    pub fn request_body(&self, req: &ChatRequest) -> Value {
        let mut messages = Vec::new();
        if !req.system.is_empty() {
            messages.push(json!({"role": "system", "content": req.system}));
        }
        for m in &req.messages {
            convert_message(m, &mut messages);
        }
        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.schema
                            }
                        })
                    })
                    .collect(),
            );
        }
        body
    }
}

/// Converts one neutral message. A user message with tool results becomes one `tool` message per
/// result, followed by a user message for any text.
fn convert_message(m: &Message, out: &mut Vec<Value>) {
    match m.role {
        Role::User => {
            let mut texts = Vec::new();
            for b in &m.blocks {
                match b {
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => out.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_use_id,
                        "content": content
                    })),
                    Block::Text(t) => texts.push(t.as_str()),
                    _ => {}
                }
            }
            if !texts.is_empty() {
                out.push(json!({"role": "user", "content": texts.join("\n")}));
            }
        }
        Role::Assistant => {
            let mut texts = Vec::new();
            let mut calls = Vec::new();
            for b in &m.blocks {
                match b {
                    Block::Text(t) => texts.push(t.as_str()),
                    Block::ToolUse { id, name, input } => {
                        let args = if input.is_null() {
                            "{}".to_string()
                        } else {
                            input.to_string()
                        };
                        calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": args}
                        }));
                    }
                    _ => {}
                }
            }
            let mut msg = json!({"role": "assistant"});
            if !texts.is_empty() {
                msg["content"] = json!(texts.join("\n"));
            } else if calls.is_empty() {
                msg["content"] = json!("");
            } else {
                msg["content"] = Value::Null;
            }
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            out.push(msg);
        }
    }
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<Turn> {
        let body = serde_json::to_string(&self.request_body(req))?;
        let resp = crate::credential::with_command_key(self.key_command.as_ref(), |key| {
            let headers = self.headers_with(key.or(self.api_key.as_ref()));
            post_with_retry(
                &self.http,
                &self.url(),
                &headers,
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
        parse_stream(reader, &req.model, cancel, sink)
    }
}

#[derive(Default)]
struct ToolAcc {
    id: String,
    name: String,
    args: String,
    started: bool,
}

#[derive(Default)]
struct State {
    text: String,
    tools: BTreeMap<u64, ToolAcc>,
    finish: Option<String>,
    model: Option<String>,
    usage: Option<(u64, u64, u64)>,
    cancelled: bool,
}

/// Parses a chat completions stream. `request_model` is the fallback for `served_by` when the
/// server does not name the model in its chunks.
pub fn parse_stream<R: BufRead>(
    reader: R,
    request_model: &str,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(StreamEvent),
) -> Result<Turn> {
    let mut sse = SseReader::new(reader);
    let mut st = State::default();
    let mut started = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            st.cancelled = true;
            break;
        }
        let Some(ev) = sse
            .next_event()
            .context("reading chat completions stream")?
        else {
            break;
        };
        let data = ev.data.trim();
        if data == "[DONE]" {
            break;
        }
        let chunk: Value =
            serde_json::from_str(data).context("invalid JSON in chat completions stream")?;
        if !chunk["error"].is_null() {
            let msg = chunk["error"]["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| chunk["error"].to_string());
            bail!("stream error: {msg}");
        }
        if !started {
            started = true;
            let model = chunk["model"].as_str().unwrap_or(request_model).to_string();
            st.model = Some(model.clone());
            sink(StreamEvent::Started { model });
        }
        if chunk["usage"].is_object() {
            let u = &chunk["usage"];
            let usage = (
                u["prompt_tokens"].as_u64().unwrap_or(0),
                u["completion_tokens"].as_u64().unwrap_or(0),
                u["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            );
            st.usage = Some(usage);
            sink(StreamEvent::Usage {
                input: usage.0,
                output: usage.1,
                cache_read: usage.2,
            });
        }
        let choice = &chunk["choices"][0];
        if choice.is_null() {
            continue;
        }
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            st.text.push_str(text);
            sink(StreamEvent::TextDelta(text.to_string()));
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (pos, call) in calls.iter().enumerate() {
                let index = call["index"].as_u64().unwrap_or(pos as u64);
                let acc = st.tools.entry(index).or_default();
                if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty()) {
                    acc.id = id.to_string();
                }
                if let Some(name) = call["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                    acc.name = name.to_string();
                }
                if !acc.started && !acc.name.is_empty() {
                    acc.started = true;
                    if acc.id.is_empty() {
                        acc.id = format!("call_{index}");
                    }
                    sink(StreamEvent::ToolUseStart {
                        id: acc.id.clone(),
                        name: acc.name.clone(),
                    });
                }
                let partial = match &call["function"]["arguments"] {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                if !partial.is_empty() {
                    acc.args.push_str(&partial);
                    if acc.started {
                        sink(StreamEvent::ToolInputDelta {
                            id: acc.id.clone(),
                            partial,
                        });
                    }
                }
            }
        }
        if let Some(f) = choice["finish_reason"].as_str() {
            st.finish = Some(f.to_string());
        }
    }
    Ok(st.finish(request_model))
}

impl State {
    fn finish(self, request_model: &str) -> Turn {
        let stop = if self.cancelled {
            StopReason::Other("cancelled".to_string())
        } else {
            match self.finish.as_deref() {
                Some("stop") => StopReason::EndTurn,
                Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
                Some("length") => StopReason::MaxTokens,
                Some("content_filter") => StopReason::Refusal {
                    category: Some("content_filter".to_string()),
                    explanation: None,
                },
                Some(other) => StopReason::Other(other.to_string()),
                None => StopReason::Other("no finish_reason".to_string()),
            }
        };
        let mut blocks = Vec::new();
        if !self.text.is_empty() {
            blocks.push(Block::Text(self.text));
        }
        for (index, acc) in self.tools {
            let id = if acc.id.is_empty() {
                format!("call_{index}")
            } else {
                acc.id
            };
            let input = if acc.args.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&acc.args).unwrap_or(Value::Null)
            };
            blocks.push(Block::ToolUse {
                id,
                name: acc.name,
                input,
            });
        }
        Turn {
            message: Message {
                role: Role::Assistant,
                blocks,
                provider_raw: None,
            },
            stop,
            served_by: self.model.unwrap_or_else(|| request_model.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_support::{serve, Canned};
    use crate::tools;
    use crate::types::DEFAULT_MAX_TOKENS;
    use serde_json::json;
    use std::io::Cursor;
    use std::time::Duration;

    const FIXTURE: &str = r#"data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"},"finish_reason":null}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":""}}]},"finish_reason":null}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]},"finish_reason":null}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]},"finish_reason":null}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: {"id":"c1","object":"chat.completion.chunk","model":"gpt-4.1-2025","choices":[],"usage":{"prompt_tokens":30,"completion_tokens":12,"total_tokens":42,"prompt_tokens_details":{"cached_tokens":4}}}

data: [DONE]

"#;

    fn parse(input: &str, cancel: &AtomicBool) -> (Result<Turn>, Vec<StreamEvent>) {
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let turn = parse_stream(
            Cursor::new(input.as_bytes().to_vec()),
            "gpt-4.1",
            cancel,
            &mut sink,
        );
        (turn, events)
    }

    fn request(messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: "gpt-4.1".into(),
            system: "sys".into(),
            messages,
            tools: tools::all(),
            effort: Some("high".into()),
            max_tokens: DEFAULT_MAX_TOKENS,
        }
    }

    fn provider(base: &str, key: Option<&str>) -> OpenAiProvider {
        let mut p = OpenAiProvider::new("test".into(), base.into(), key.map(str::to_string));
        p.http = crate::provider::test_support::test_agent();
        p.retry = RetryPolicy {
            delays: vec![Duration::ZERO, Duration::ZERO],
        };
        p
    }

    #[test]
    fn request_body_uses_function_tools_and_tool_messages() {
        let p = provider("http://unused", None);
        let messages = vec![
            Message::user_text("list it"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Thinking {
                        text: "hmm".into(),
                        raw: json!({"type": "thinking"}),
                    },
                    Block::Text("Looking.".into()),
                    Block::ToolUse {
                        id: "call_a".into(),
                        name: "read_file".into(),
                        input: json!({"path": "a.rs"}),
                    },
                    Block::ToolUse {
                        id: "call_b".into(),
                        name: "list_dir".into(),
                        input: Value::Null,
                    },
                ],
                provider_raw: None,
            },
            Message {
                role: Role::User,
                blocks: vec![
                    Block::ToolResult {
                        tool_use_id: "call_a".into(),
                        content: "fn main() {}".into(),
                        is_error: false,
                    },
                    Block::ToolResult {
                        tool_use_id: "call_b".into(),
                        content: "INVALID_JSON".into(),
                        is_error: true,
                    },
                    Block::Text("thanks".into()),
                ],
                provider_raw: None,
            },
        ];
        let body = p.request_body(&request(messages));
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("reasoning_effort").is_none());

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 14);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "read_file");
        assert!(tools[0]["function"]["parameters"].is_object());

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "list it"},
                {"role": "assistant", "content": "Looking.", "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "list_dir", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_a", "content": "fn main() {}"},
                {"role": "tool", "tool_call_id": "call_b", "content": "INVALID_JSON"},
                {"role": "user", "content": "thanks"}
            ])
        );
    }

    #[test]
    fn headers_with_and_without_key_and_extra() {
        let mut p = provider("http://x", Some("sk-1"));
        p.extra_headers.push(("x-route".into(), "fast".into()));
        let h = p.headers();
        assert!(h.contains(&("authorization".into(), "Bearer sk-1".into())));
        assert!(h.contains(&("x-route".into(), "fast".into())));

        let keyless = provider("http://x", None);
        assert!(keyless.headers().iter().all(|(k, _)| k != "authorization"));
    }

    #[test]
    fn url_trims_trailing_slash() {
        assert_eq!(
            provider("http://localhost:11434/v1/", None).url(),
            "http://localhost:11434/v1/chat/completions"
        );
    }

    #[test]
    fn stream_fixture_content_and_two_tool_calls() {
        let cancel = AtomicBool::new(false);
        let (turn, events) = parse(FIXTURE, &cancel);
        let turn = turn.unwrap();
        assert_eq!(turn.stop, StopReason::ToolUse);
        assert_eq!(turn.served_by, "gpt-4.1-2025");
        assert_eq!(turn.message.provider_raw, None);
        assert_eq!(
            turn.message.blocks,
            vec![
                Block::Text("Hello".into()),
                Block::ToolUse {
                    id: "call_a".into(),
                    name: "read_file".into(),
                    input: json!({"path": "a.rs"}),
                },
                Block::ToolUse {
                    id: "call_b".into(),
                    name: "list_dir".into(),
                    input: json!({"path": "."}),
                },
            ]
        );
        assert_eq!(
            events,
            vec![
                StreamEvent::Started {
                    model: "gpt-4.1-2025".into()
                },
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::TextDelta("lo".into()),
                StreamEvent::ToolUseStart {
                    id: "call_a".into(),
                    name: "read_file".into()
                },
                StreamEvent::ToolInputDelta {
                    id: "call_a".into(),
                    partial: "{\"path\":".into()
                },
                StreamEvent::ToolInputDelta {
                    id: "call_a".into(),
                    partial: "\"a.rs\"}".into()
                },
                StreamEvent::ToolUseStart {
                    id: "call_b".into(),
                    name: "list_dir".into()
                },
                StreamEvent::ToolInputDelta {
                    id: "call_b".into(),
                    partial: "{\"path\":\".\"}".into()
                },
                StreamEvent::Usage {
                    input: 30,
                    output: 12,
                    cache_read: 4
                },
            ]
        );
    }

    #[test]
    fn check_sends_one_short_request_and_returns_the_reply() {
        let (base, requests) = serve(vec![Canned::sse(
            "data: {\"model\":\"m-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" OK \"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into(),
        )]);
        let p = provider(&base, Some("sk-wizard"));
        let (reply, model) = crate::provider::check(&p, "m").unwrap();
        assert_eq!((reply.as_str(), model.as_str()), ("OK", "m-1"));
        let raw = requests.recv().unwrap().to_lowercase();
        assert!(raw.contains("authorization: bearer sk-wizard"), "{raw}");
    }

    #[test]
    fn finish_reasons_map() {
        let chunk = |reason: &str| {
            format!(
                "data: {{\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"x\"}},\"finish_reason\":\"{reason}\"}}]}}\n\ndata: [DONE]\n\n"
            )
        };
        let cancel = AtomicBool::new(false);
        let cases = [
            ("stop", StopReason::EndTurn),
            ("length", StopReason::MaxTokens),
            (
                "content_filter",
                StopReason::Refusal {
                    category: Some("content_filter".into()),
                    explanation: None,
                },
            ),
            ("weird", StopReason::Other("weird".into())),
        ];
        for (reason, expected) in cases {
            let (turn, _) = parse(&chunk(reason), &cancel);
            assert_eq!(turn.unwrap().stop, expected, "{reason}");
        }
    }

    #[test]
    fn no_finish_reason_is_other() {
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n",
            &cancel,
        );
        assert_eq!(
            turn.unwrap().stop,
            StopReason::Other("no finish_reason".into())
        );
    }

    #[test]
    fn unparseable_arguments_become_null() {
        let input = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\": \"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(input, &cancel);
        assert_eq!(
            turn.unwrap().message.blocks,
            vec![Block::ToolUse {
                id: "c".into(),
                name: "edit_file".into(),
                input: Value::Null
            }]
        );
    }

    #[test]
    fn error_chunk_is_an_error() {
        let cancel = AtomicBool::new(false);
        let (turn, _) = parse(
            "data: {\"error\":{\"message\":\"context too long\"}}\n\n",
            &cancel,
        );
        assert_eq!(
            turn.unwrap_err().to_string(),
            "stream error: context too long"
        );
    }

    #[test]
    fn cancellation_mid_stream_keeps_partial_text() {
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let mut sink = |e: StreamEvent| {
            if e == StreamEvent::TextDelta("Hel".into()) {
                cancel.store(true, Ordering::Relaxed);
            }
            events.push(e);
        };
        let turn = parse_stream(
            Cursor::new(FIXTURE.as_bytes().to_vec()),
            "gpt-4.1",
            &cancel,
            &mut sink,
        )
        .unwrap();
        assert_eq!(turn.stop, StopReason::Other("cancelled".into()));
        assert_eq!(turn.message.blocks, vec![Block::Text("Hel".into())]);
    }

    #[test]
    fn stream_over_http_retries_429_then_reads_stream() {
        let (base, requests) = serve(vec![
            Canned::json(429, r#"{"error":{"message":"slow down"}}"#).header("retry-after", "0"),
            Canned::sse(FIXTURE.to_string()),
        ]);
        let p = provider(&base, Some("sk-test"));
        let req = request(vec![Message::user_text("hi")]);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let turn = p.stream(&req, &cancel, &mut |e| events.push(e)).unwrap();
        assert_eq!(turn.stop, StopReason::ToolUse);
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Retrying { attempt: 1, reason, .. } if reason.contains("slow down")
        )));
        let first = requests.recv().unwrap();
        let second = requests.recv().unwrap();
        for raw in [first, second] {
            assert!(raw.starts_with("POST /chat/completions "), "{raw}");
            assert!(
                raw.to_lowercase().contains("authorization: bearer sk-test"),
                "{raw}"
            );
            assert!(raw.contains("\"stream\":true"), "{raw}");
        }
    }

    #[cfg(unix)]
    thread_local! {
        static COMMAND_ROOT: tempfile::TempDir = tempfile::Builder::new()
            .prefix("robotou-oai-")
            .tempdir()
            .unwrap();
    }

    /// A key command that prints `key1`, then `key2`, … (one more each run).
    #[cfg(unix)]
    fn counting_key_command(name: &str) -> crate::credential::KeyCommand {
        let counter = COMMAND_ROOT.with(|root| root.path().join(name).join("n"));
        std::fs::create_dir_all(counter.parent().unwrap()).unwrap();
        crate::credential::KeyCommand {
            provider: "openai".into(),
            source: crate::credential::KeySource::Command(vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{c}'; echo key$n",
                    c = counter.display()
                ),
            ]),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_key_is_sent_and_a_rejected_one_is_fetched_again_once() {
        let (base, requests) = serve(vec![
            Canned::json(401, r#"{"error":{"message":"key revoked"}}"#),
            Canned::sse(FIXTURE.to_string()),
        ]);
        let mut p = provider(&base, None);
        p.key_command = Some(counting_key_command("retry"));
        let req = request(vec![Message::user_text("hi")]);
        let turn = p
            .stream(&req, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert_eq!(turn.stop, StopReason::ToolUse);
        let first = requests.recv().unwrap().to_lowercase();
        let second = requests.recv().unwrap().to_lowercase();
        assert!(first.contains("authorization: bearer key1"), "{first}");
        assert!(second.contains("authorization: bearer key2"), "{second}");
    }

    #[cfg(unix)]
    #[test]
    fn a_second_rejection_is_reported_not_retried_again() {
        let (base, requests) = serve(vec![
            Canned::json(401, r#"{"error":{"message":"bad key"}}"#),
            Canned::json(401, r#"{"error":{"message":"bad key"}}"#),
        ]);
        let mut p = provider(&base, None);
        p.key_command = Some(counting_key_command("twice"));
        let req = request(vec![Message::user_text("hi")]);
        let err = p
            .stream(&req, &AtomicBool::new(false), &mut |_| {})
            .unwrap_err()
            .to_string();
        assert_eq!(err, "HTTP 401: bad key");
        assert_eq!(requests.iter().count(), 2);
    }

    #[test]
    fn client_error_is_not_retried() {
        let (base, requests) = serve(vec![Canned::json(
            401,
            r#"{"error":{"message":"bad key"}}"#,
        )]);
        let p = provider(&base, None);
        let req = request(vec![Message::user_text("hi")]);
        let cancel = AtomicBool::new(false);
        let err = p
            .stream(&req, &cancel, &mut |_| {})
            .unwrap_err()
            .to_string();
        assert_eq!(err, "HTTP 401: bad key");
        assert_eq!(requests.iter().count(), 1);
    }
}
