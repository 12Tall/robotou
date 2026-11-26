# Milestone 4: AI agent panel

Roadmap item M5 ("Agent v1") plus the multi-provider design from section 12 of the plan.

## Done when

- The agent dock (right) is a real chat pane with sub-tabs: one per chat (Alt+T new, Alt+W close,
  Alt+←/→ switch). Each chat has its own provider and model, shown in a model row under the tabs.
- Replies stream in token by token, with a spinner while waiting. Markdown is rendered lightly (headings
  bold, `code` and fenced blocks in a code colour, lists indented).
- Providers: **Claude** (Anthropic Messages API, default), **OpenAI-compatible** (OpenAI, OpenRouter,
  LM Studio, vLLM… via `base_url`), **Ollama** (its OpenAI-compatible endpoint), **Gemini** (its
  OpenAI-compatible endpoint). Chosen per chat with `/provider <name>` or the model row; `/model <id>`.
- Context mentions: `@file path`, `@selection`, `@problems` and `@terminal` (last 200 lines of the active
  terminal session) attach that text to the message. The user sees exactly what is attached.
- Tools (the agent calls them, robotou runs them):
  - read-only, run automatically: `read_file`, `list_dir`, `search_text` (regex over the project,
    respecting .gitignore), `get_diagnostics`, `git_status`, `git_diff`, `open_in_editor`.
  - need approval: `write_file`, `edit_file` (exact string replace), `run_command` (in a terminal
    session, output captured with a timeout).
  - Approval card in the chat: shows the diff or the exact command. Enter approve, Esc reject,
    `A` approve every call of that tool for this chat. Rejections go back to the model as tool errors.
  - Edits made by the agent go through the editor (opened as buffers, one undo step each, saved by the
    tool so the model sees the result) and are briefly highlighted.
- Action log: `/agent log` opens a read-only buffer listing every tool call, its arguments, result
  summary and approval decision for the current chat.
- `/ask <text>` sends to the current chat from anywhere; `/new-chat [provider]`; `/compare <task>` sends
  the same task to a new chat on each configured provider that has a key.
- Chats are saved in the session (messages, provider, model) and restored.
- No network in tests: providers are tested against recorded SSE fixtures and a local test HTTP server.

## Claude API specifics (from the Claude API reference)

- No official Rust SDK, so robotou calls `POST https://api.anthropic.com/v1/messages` directly with
  headers `x-api-key`, `anthropic-version: 2026-10-21`, `content-type: application/json`.
  Credentials: `ANTHROPIC_API_KEY`; else `ANTHROPIC_AUTH_TOKEN` sent as `Authorization: Bearer` plus
  `anthropic-beta: oauth-2025-04-20`; else the key env var named in config. `ANTHROPIC_BASE_URL`
  overrides the URL.
- Default model `claude-opus-5-5`. Thinking: omit the parameter (adaptive is the default and the only
  mode; `disabled` and `budget_tokens` are rejected). Set `output_config.effort` explicitly (default
  `medium`, configurable; `/effort low|medium|high|xhigh|max`). Never send `temperature`/`top_p`/`top_k`,
  never prefill an assistant turn, `tool_choice` is `auto` only.
- Always stream (`"stream": true`, `max_tokens` 64000). SSE events: `message_start`,
  `content_block_start` (`text`, `thinking`, `tool_use`), `content_block_delta` (`text_delta`,
  `thinking_delta`, `signature_delta`, `input_json_delta`), `content_block_stop`, `message_delta`
  (`stop_reason`, usage), `message_stop`, `ping`, `error`.
- Send `eager_input_streaming: true` on every tool definition; tool input JSON is then accumulated from
  `input_json_delta` and must be parsed and validated against the tool's schema before running. Invalid
  JSON or a schema mismatch goes back as an `is_error` tool result, never run.
- Append the full assistant `content` array (thinking blocks with their signatures, text, tool_use)
  unchanged to the history, so later requests stay valid. Never edit earlier turns.
- All `tool_result` blocks for one assistant turn go back in ONE user message; failed tools use
  `is_error: true`.
- Check `stop_reason` before acting: `tool_use` → run tools and continue; `max_tokens` → show
  "reply cut off"; `refusal` → show the refusal (with `stop_details.category` if present) and do not run
  any tool from that turn; `end_turn` → done.
- Opt into server-side fallbacks by default: header `anthropic-beta: server-side-fallback-2026-07-01`
  and `"fallbacks": "default"` (config `[providers.claude] fallbacks = false` turns it off). Tell the user in the
  model row when a fallback model served the turn (`model` in `message_start` differs).
- Prompt caching: put `cache_control: {"type": "ephemeral"}` on the last tool definition and on the
  system prompt; keep the system prompt and tool list byte-stable within a chat.
- Errors: 429/5xx/overloaded retried twice with backoff honouring `retry-after`; 400/401/403/404 shown
  in the chat with the API's message.

## Design

- New crate `robotou-agent` (deps: robotou-core, serde, serde_json, anyhow, tracing, `ureq` 3 with
  rustls (blocking HTTP, no tokio yet, no OpenSSL so Windows builds simply), `jsonschema`-free: a small
  hand-written validator for the tool schemas we define (object, required, string/integer/boolean)).
- `trait Provider: Send { fn stream(&self, req: &ChatRequest, sink: &mut dyn FnMut(StreamEvent)) -> Result<Turn> }`
  where `ChatRequest` is provider-neutral (system, history of neutral `Message`s, tools) and each
  provider converts to its wire format. Claude keeps the raw assistant content blocks in the neutral
  message (`provider_raw: Option<Value>`) so they round-trip exactly. OpenAI-compatible uses
  `/chat/completions` with `stream: true`, `tools` in function format, `tool_calls` deltas.
- Each chat runs its provider call on a worker thread; events go to the UI over a channel, polled in
  `tick`. Cancel with Esc while streaming (drops the connection; the partial reply stays, marked).
- Tool registry in the agent crate defines schemas and risk levels; execution is done by the app (it owns
  the files root, editors, terminal, LSP and git), via `Request::AgentTool { chat, call_id, name, input }`
  and the reply `PaneEvent::AgentToolResult { chat, call_id, ok, content }`.
- Config `[agent]` in config.toml: `provider`, `effort`, `[providers.<name>] kind = "claude"|"openai",
  base_url, model, api_key_env`. Keys only from env vars in this milestone (keyring later).
  `[agent] max_tool_rounds` (default 25, 1 to 100) caps the tool rounds one user message may take;
  tool results are cut at 30 000 characters with a note.
- System prompt: short, describes robotou, the project root, the OS, the tools, and that edits need
  approval. Stable per chat.

## Build order (one commit each, all checks green)

1. `robotou-agent`: neutral types, SSE parser, Claude provider, OpenAI-compatible provider, retries,
   schema validator, tool definitions. Fixture and local-server tests.
2. Agent pane + app: chats as sub-tabs, streaming render, model row, `/provider` `/model` `/effort`
   `/new-chat` `/ask`, mentions, session save/restore. Tools not executed yet (tool calls are answered
   with "tools not enabled" errors).
3. Tools: app-side execution, approval cards, editor highlighting, action log, `/compare`. Done.
