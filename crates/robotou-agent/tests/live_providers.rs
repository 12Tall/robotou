//! Checks configured providers against their real endpoints. Ignored by default and never run in
//! CI: it needs network access and your credentials.
//!
//! ```sh
//! ROBOTOU_LIVE_PROVIDERS=claude,openai cargo test -p robotou-agent --test live_providers -- --ignored --nocapture
//! ```
//!
//! Providers come from the presets with your `config.toml` applied, so a custom endpoint or model
//! set there is what gets checked. Keys come from the environment or `api_key_command`, as in the
//! app. Only the provider name, the model that answered, token counts and pass/fail are printed;
//! no key and no request is written anywhere.

use std::sync::atomic::AtomicBool;

use robotou_agent::provider::configured;
use robotou_agent::{
    build, Block, ChatRequest, Message, Provider, ProviderConfig, Risk, Role, StopReason,
    StreamEvent, ToolDef, Turn,
};
use serde_json::json;

const MAX_TOKENS: u32 = 1024;

fn providers() -> Vec<ProviderConfig> {
    let wanted = std::env::var("ROBOTOU_LIVE_PROVIDERS").unwrap_or_default();
    let wanted: Vec<&str> = wanted
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    assert!(
        !wanted.is_empty(),
        "set ROBOTOU_LIVE_PROVIDERS to the providers to check, such as claude,openai"
    );
    let config = robotou_core::config::config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let all = configured(&config).expect("config.toml's [providers] tables are valid");
    wanted
        .iter()
        .map(|name| {
            all.iter()
                .find(|c| c.name == *name)
                .cloned()
                .unwrap_or_else(|| panic!("no provider named {name}"))
        })
        .collect()
}

fn request(cfg: &ProviderConfig, messages: Vec<Message>, tools: Vec<ToolDef>) -> ChatRequest {
    ChatRequest {
        model: cfg.model.clone(),
        system: "You are being tested. Follow the instructions exactly and keep replies short."
            .to_string(),
        messages,
        tools,
        effort: None,
        max_tokens: MAX_TOKENS,
    }
}

fn run(provider: &dyn Provider, req: &ChatRequest) -> Result<Turn, String> {
    let cancel = AtomicBool::new(false);
    let mut streamed = String::new();
    let mut usage = (0, 0);
    let turn = provider
        .stream(req, &cancel, &mut |event| match event {
            StreamEvent::TextDelta(t) => streamed.push_str(&t),
            StreamEvent::Usage { input, output, .. } => usage = (input, output),
            _ => {}
        })
        .map_err(|e| e.to_string())?;
    let text = text_of(&turn);
    if text != streamed {
        return Err("the streamed text differs from the finished turn's text".into());
    }
    eprintln!(
        "    served by {}, {} tokens in, {} out",
        turn.served_by, usage.0, usage.1
    );
    Ok(turn)
}

fn text_of(turn: &Turn) -> String {
    turn.message
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

/// A plain reply that ends the turn.
fn text_turn(cfg: &ProviderConfig, provider: &dyn Provider) -> Result<(), String> {
    let req = request(
        cfg,
        vec![Message::user_text("Reply with the single word: pong")],
        vec![],
    );
    let turn = run(provider, &req)?;
    if turn.stop != StopReason::EndTurn {
        return Err(format!("stopped with {:?}, not EndTurn", turn.stop));
    }
    if !text_of(&turn).to_lowercase().contains("pong") {
        return Err("the reply does not say pong".into());
    }
    Ok(())
}

/// A tool call, its result sent back, and a reply that uses the result.
fn tool_round_trip(cfg: &ProviderConfig, provider: &dyn Provider) -> Result<(), String> {
    let tool = ToolDef {
        name: "secret_number".to_string(),
        description: "Returns the secret number for a given label.".to_string(),
        schema: json!({
            "type": "object",
            "properties": {"label": {"type": "string"}},
            "required": ["label"]
        }),
        risk: Risk::ReadOnly,
    };
    let mut messages = vec![Message::user_text(
        "Call the secret_number tool with label \"alpha\", then tell me the number it returns.",
    )];
    let first = run(
        provider,
        &request(cfg, messages.clone(), vec![tool.clone()]),
    )?;
    if first.stop != StopReason::ToolUse {
        return Err(format!("stopped with {:?}, not ToolUse", first.stop));
    }
    let calls: Vec<_> = first
        .message
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::ToolUse { id, name, input } => Some((id.clone(), name.clone(), input.clone())),
            _ => None,
        })
        .collect();
    let Some((id, name, input)) = calls.first() else {
        return Err("ToolUse without a tool call".into());
    };
    if name != "secret_number" || input["label"] != "alpha" {
        return Err(format!("unexpected call {name} with {input}"));
    }
    messages.push(first.message.clone());
    messages.push(Message {
        role: Role::User,
        blocks: calls
            .iter()
            .map(|(call_id, _, _)| Block::ToolResult {
                tool_use_id: call_id.clone(),
                content: if call_id == id { "7319" } else { "unknown" }.to_string(),
                is_error: false,
            })
            .collect(),
        provider_raw: None,
    });
    let second = run(provider, &request(cfg, messages, vec![tool]))?;
    if second.stop != StopReason::EndTurn {
        return Err(format!("stopped with {:?}, not EndTurn", second.stop));
    }
    if !text_of(&second).contains("7319") {
        return Err("the reply does not give the tool's number".into());
    }
    Ok(())
}

#[test]
#[ignore = "talks to real provider endpoints; set ROBOTOU_LIVE_PROVIDERS and run explicitly"]
fn configured_providers_answer_and_call_tools() {
    let mut failures = Vec::new();
    for cfg in providers() {
        eprintln!("{} ({}, {})", cfg.name, cfg.model, cfg.base_url);
        let provider = match build(&cfg) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("  FAIL setup: {e}");
                failures.push(format!("{}: {e}", cfg.name));
                continue;
            }
        };
        for (check, f) in [
            ("text reply", text_turn as fn(&_, &_) -> _),
            ("tool round trip", tool_round_trip),
        ] {
            eprintln!("  {check}");
            match f(&cfg, provider.as_ref()) {
                Ok(()) => eprintln!("  ok"),
                Err(e) => {
                    eprintln!("  FAIL: {e}");
                    failures.push(format!("{} {check}: {e}", cfg.name));
                }
            }
        }
    }
    assert!(failures.is_empty(), "failed:\n{}", failures.join("\n"));
}
