//! The provider trait, provider presets and config overrides, and the HTTP helper shared by the
//! Claude and OpenAI-compatible providers (retries with backoff, cancellable sleeps).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use robotou_core::t;
use serde::Deserialize;

use crate::claude::ClaudeProvider;
use crate::openai::OpenAiProvider;
use crate::types::{ChatRequest, StopReason, StreamEvent, Turn};

/// A streaming chat backend.
///
/// `cancel` is checked between SSE events and during retry waits. When it is set the call returns
/// early with what has been received, stopped as `StopReason::Other("cancelled")`.
pub trait Provider: Send {
    fn name(&self) -> &str;
    fn stream(
        &self,
        req: &ChatRequest,
        cancel: &AtomicBool,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<Turn>;
}

/// Which wire format a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Claude,
    OpenAi,
}

/// A named provider as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    /// Environment variable holding the key. `None` for keyless servers such as Ollama.
    pub api_key_env: Option<String>,
    /// A file holding the key on its first line, used when the variable is not set. On Unix it
    /// must be readable by its owner only (`chmod 600`), as ssh asks of private keys.
    pub api_key_file: Option<std::path::PathBuf>,
    /// A command that prints the key, used when neither the variable nor a file gives one
    /// (ADR 0002).
    pub api_key_command: Option<Vec<String>>,
    /// Claude only: opt into server-side fallbacks.
    pub fallbacks: bool,
}

/// Errors this crate reports with a fixed wording.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{}", t!("set {vars} to use the {provider} provider", vars = .vars, provider = .provider))]
    MissingKey { provider: String, vars: String },
    #[error("{}", t!("the api_key_command of {provider} failed: {message}", provider = .provider, message = .message))]
    KeyCommand { provider: String, message: String },
    #[error("{}", t!("the api_key_file of {provider}: {message}", provider = .provider, message = .message))]
    KeyFile { provider: String, message: String },
    #[error("HTTP {status}: {message}")]
    Api { status: u16, message: String },
}

/// Backoff between retries. One entry per retry: `delays.len()` retries are made after the first
/// attempt. A `retry-after` header from the server replaces the delay for that retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub delays: Vec<Duration>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            delays: vec![Duration::from_secs(1), Duration::from_secs(4)],
        }
    }
}

/// The built-in providers: claude, openai, ollama, gemini and openrouter.
pub fn presets() -> Vec<ProviderConfig> {
    let p =
        |name: &str, kind, base: &str, model: &str, key: Option<&str>, fallbacks| ProviderConfig {
            name: name.to_string(),
            kind,
            base_url: base.to_string(),
            model: model.to_string(),
            api_key_env: key.map(str::to_string),
            api_key_file: None,
            api_key_command: None,
            fallbacks,
        };
    vec![
        p(
            "claude",
            ProviderKind::Claude,
            "https://api.anthropic.com",
            "claude-opus-5-5",
            Some("ANTHROPIC_API_KEY"),
            true,
        ),
        p(
            "openai",
            ProviderKind::OpenAi,
            "https://api.openai.com/v1",
            "gpt-4.1",
            Some("OPENAI_API_KEY"),
            false,
        ),
        p(
            "ollama",
            ProviderKind::OpenAi,
            "http://localhost:11434/v1",
            "llama3.1",
            None,
            false,
        ),
        p(
            "gemini",
            ProviderKind::OpenAi,
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.5-flash",
            Some("GEMINI_API_KEY"),
            false,
        ),
        p(
            "openrouter",
            ProviderKind::OpenAi,
            "https://openrouter.ai/api/v1",
            "openrouter/auto",
            Some("OPENROUTER_API_KEY"),
            false,
        ),
    ]
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    providers: BTreeMap<String, OverrideEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OverrideEntry {
    kind: Option<ProviderKind>,
    base_url: Option<String>,
    model: Option<String>,
    /// Empty string means "no key".
    api_key_env: Option<String>,
    /// Empty string means "no file". `~/` is the home folder.
    api_key_file: Option<String>,
    /// An empty list means "no command".
    api_key_command: Option<Vec<String>>,
    fallbacks: Option<bool>,
}

/// The presets with the `[providers.<name>]` tables of a config file applied. Other tables and
/// keys of the file (such as `[agent]`) are ignored here. A table for a name that is not a preset
/// defines a new provider and must give `kind`, `base_url` and `model`.
pub fn configured(config_toml: &str) -> Result<Vec<ProviderConfig>> {
    let file: ConfigFile = toml::from_str(config_toml)?;
    let mut list = presets();
    for (name, entry) in file.providers {
        let idx = list.iter().position(|c| c.name == name);
        let cfg = match idx {
            Some(i) => &mut list[i],
            None => {
                let (Some(kind), Some(base_url), Some(model)) =
                    (entry.kind, entry.base_url.clone(), entry.model.clone())
                else {
                    anyhow::bail!(
                        "{}",
                        t!(
                            "provider '{name}' is not a preset: give kind, base_url and model",
                            name
                        )
                    );
                };
                list.push(ProviderConfig {
                    name: name.clone(),
                    kind,
                    base_url,
                    model,
                    api_key_env: None,
                    api_key_file: None,
                    api_key_command: None,
                    fallbacks: false,
                });
                list.last_mut().expect("just pushed")
            }
        };
        if let Some(kind) = entry.kind {
            cfg.kind = kind;
        }
        if let Some(base_url) = entry.base_url {
            cfg.base_url = base_url;
        }
        if let Some(model) = entry.model {
            cfg.model = model;
        }
        if let Some(key) = entry.api_key_env {
            cfg.api_key_env = if key.is_empty() { None } else { Some(key) };
        }
        if let Some(file) = entry.api_key_file {
            let file = file.trim();
            cfg.api_key_file = (!file.is_empty()).then(|| crate::credential::expand_home(file));
        }
        if let Some(command) = entry.api_key_command {
            if command.iter().any(|word| word.trim().is_empty()) {
                anyhow::bail!(
                    "{}",
                    t!(
                        "[providers.{name}] api_key_command must not have empty words",
                        name
                    )
                );
            }
            cfg.api_key_command = (!command.is_empty()).then_some(command);
        }
        if let Some(fallbacks) = entry.fallbacks {
            cfg.fallbacks = fallbacks;
        }
    }
    for cfg in &list {
        let url = url::Url::parse(&cfg.base_url).map_err(|_| {
            anyhow::anyhow!(
                "{}",
                t!(
                    "[providers.{name}] base_url must be an absolute HTTP(S) URL",
                    name = cfg.name
                )
            )
        })?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            anyhow::bail!(
                "{}",
                t!(
                    "[providers.{name}] base_url must be an absolute HTTP(S) URL",
                    name = cfg.name
                )
            );
        }
        if cfg.model.trim().is_empty() {
            anyhow::bail!(
                "{}",
                t!(
                    "[providers.{name}] model must not be empty",
                    name = cfg.name
                )
            );
        }
    }
    Ok(list)
}

/// Where the provider's key comes from at request time, when that is configured: its key file,
/// else its key command. Neither is read or run here.
pub(crate) fn key_command(cfg: &ProviderConfig) -> Option<crate::credential::KeyCommand> {
    use crate::credential::{KeyCommand, KeySource};
    let source = match (&cfg.api_key_file, &cfg.api_key_command) {
        (Some(file), _) => KeySource::File(file.clone()),
        (None, Some(argv)) => KeySource::Command(argv.clone()),
        (None, None) => return None,
    };
    Some(KeyCommand {
        provider: cfg.name.clone(),
        source,
    })
}

/// Check deferred credential sources for the provider picker. Do not run helpers
/// or make a network request just to populate a menu.
pub fn source_available(cfg: &ProviderConfig) -> bool {
    let present = |key: &str| std::env::var(key).is_ok_and(|v| !v.trim().is_empty());
    if cfg.api_key_env.as_deref().is_some_and(present)
        || (cfg.kind == ProviderKind::Claude
            && (present("ANTHROPIC_API_KEY") || present("ANTHROPIC_AUTH_TOKEN")))
    {
        return true;
    }
    if let Some(file) = &cfg.api_key_file {
        return crate::credential::check_key_file(file).is_ok();
    }
    let Some(program) = cfg.api_key_command.as_ref().and_then(|args| args.first()) else {
        return cfg.api_key_env.is_none() && cfg.kind == ProviderKind::OpenAi;
    };
    let executable = |path: &std::path::Path| {
        #[cfg(windows)]
        if path.extension().is_none() && path.with_extension("exe").is_file() {
            return true;
        }
        let Ok(meta) = path.metadata() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
        meta.is_file()
    };
    let path = std::path::Path::new(program);
    if path.components().count() > 1 {
        return executable(path);
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| executable(&dir.join(path))))
}

/// Builds the provider for a config with `key` instead of the key its config names: how the
/// provider wizard tries a key before it is saved anywhere.
pub fn build_with_key(cfg: &ProviderConfig, key: &crate::credential::Secret) -> Box<dyn Provider> {
    match cfg.kind {
        ProviderKind::Claude => {
            let claude = ClaudeProvider::from_lookup(cfg, |var| {
                (var == "ANTHROPIC_API_KEY").then(|| key.expose().to_string())
            })
            .expect("a key was given");
            Box::new(claude)
        }
        ProviderKind::OpenAi => Box::new(OpenAiProvider::new(
            cfg.name.clone(),
            cfg.base_url.clone(),
            Some(key.expose().to_string()),
        )),
    }
}

/// Sends `model` one short request, as a check that the endpoint, model and key work. Returns
/// the reply's text and the model that answered.
pub fn check(provider: &dyn Provider, model: &str) -> Result<(String, String)> {
    let request = crate::ChatRequest {
        model: model.to_string(),
        system: "You are being tested. Reply with the single word OK.".into(),
        messages: vec![crate::Message::user_text("Reply with OK.")],
        tools: Vec::new(),
        effort: None,
        max_tokens: 256,
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let turn = provider.stream(&request, &cancel, &mut |_| {})?;
    let text: String = turn
        .message
        .blocks
        .iter()
        .filter_map(|b| match b {
            crate::Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    Ok((text.trim().to_string(), turn.served_by))
}

/// Builds the provider for a config, reading keys from the environment. A key command is only
/// attached: it runs when a request needs the key, on the request's thread.
pub fn build(cfg: &ProviderConfig) -> Result<Box<dyn Provider>> {
    match cfg.kind {
        ProviderKind::Claude => Ok(Box::new(ClaudeProvider::from_env(cfg)?)),
        ProviderKind::OpenAi => {
            let from_env = cfg
                .api_key_env
                .as_deref()
                .and_then(|var| std::env::var(var).ok())
                .filter(|v| !v.trim().is_empty());
            let mut provider =
                OpenAiProvider::new(cfg.name.clone(), cfg.base_url.clone(), from_env.clone());
            if from_env.is_none() {
                match (&cfg.api_key_env, key_command(cfg)) {
                    (_, Some(command)) => provider.key_command = Some(command),
                    (Some(var), None) => {
                        return Err(ProviderError::MissingKey {
                            provider: cfg.name.clone(),
                            vars: t!("{var} (or api_key_file, or api_key_command)", var),
                        }
                        .into())
                    }
                    (None, None) => {}
                }
            }
            Ok(Box::new(provider))
        }
    }
}

/// The HTTP agent used by the providers: no global timeout (streams can be long), a connect and
/// response-header timeout, and proxies taken from the environment. Non-2xx responses are returned
/// to the caller rather than raised as errors.
pub fn http_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .build(),
    )
}

/// Status codes that are retried.
pub(crate) fn is_retryable(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

/// The most useful text of an API error body: `error.message`, else `message`, else the body.
pub(crate) fn api_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        let msg = v
            .pointer("/error/message")
            .or_else(|| v.get("message"))
            .and_then(|m| m.as_str());
        if let Some(m) = msg {
            return m.to_string();
        }
    }
    let t = body.trim();
    if t.is_empty() {
        return t!("(empty error body)");
    }
    t.chars().take(300).collect()
}

/// Sleeps for `d` unless `cancel` is set first. Returns `false` when cancelled.
fn sleep_cancellable(d: Duration, cancel: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(25)));
    }
}

/// `retry-after` in seconds, capped at 60 s so a bad header cannot stall a chat.
fn retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let secs: f64 = headers
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs.min(60.0)))
}

/// POSTs `body` and returns the 2xx response, still unread. Connection errors and retryable
/// statuses are retried per `retry`, emitting [`StreamEvent::Retrying`]. Other non-2xx statuses
/// fail at once with [`ProviderError::Api`]. Returns `Ok(None)` when cancelled.
pub(crate) fn post_with_retry(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    body: &str,
    retry: &RetryPolicy,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(StreamEvent),
) -> Result<Option<ureq::http::Response<ureq::Body>>> {
    let mut attempt = 0usize;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut req = agent.post(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let (reason, after) = match req.send(body) {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                if (200..300).contains(&status) {
                    return Ok(Some(resp));
                }
                let after = retry_after(resp.headers());
                let text = resp.body_mut().read_to_string().unwrap_or_default();
                let err = ProviderError::Api {
                    status,
                    message: api_error_message(&text),
                };
                if !is_retryable(status) {
                    return Err(err.into());
                }
                (err.to_string(), after)
            }
            Err(e) => (t!("connection error: {e}", e), None),
        };
        let Some(&delay) = retry.delays.get(attempt) else {
            anyhow::bail!("{reason}");
        };
        let wait = after.unwrap_or(delay);
        attempt += 1;
        sink(StreamEvent::Retrying {
            attempt: attempt as u32,
            wait_ms: wait.as_millis() as u64,
            reason,
        });
        if !sleep_cancellable(wait, cancel) {
            return Ok(None);
        }
    }
}

/// The turn returned when the caller cancelled before anything arrived.
pub(crate) fn cancelled_turn(served_by: String) -> Turn {
    Turn {
        message: crate::types::Message {
            role: crate::types::Role::Assistant,
            blocks: Vec::new(),
            provider_raw: None,
        },
        stop: StopReason::Other("cancelled".to_string()),
        served_by,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_have_the_spec_defaults() {
        let list = presets();
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            ["claude", "openai", "ollama", "gemini", "openrouter"]
        );
        let claude = &list[0];
        assert_eq!(claude.kind, ProviderKind::Claude);
        assert_eq!(claude.model, "claude-opus-5-5");
        assert_eq!(claude.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
        assert!(claude.fallbacks);
        let ollama = &list[2];
        assert_eq!(ollama.base_url, "http://localhost:11434/v1");
        assert_eq!(ollama.api_key_env, None);
        assert_eq!(
            list[3].base_url,
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
        assert_eq!(list[3].api_key_env.as_deref(), Some("GEMINI_API_KEY"));
        assert_eq!(list[4].base_url, "https://openrouter.ai/api/v1");
        assert_eq!(list[4].api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
    }

    #[test]
    fn overrides_change_presets_and_ignore_other_sections() {
        let toml = r#"
            [agent]
            provider = "ollama"

            [providers.ollama]
            model = "qwen3"

            [providers.claude]
            fallbacks = false
            base_url = "http://127.0.0.1:9999"

            [providers.lmstudio]
            kind = "openai"
            base_url = "http://localhost:1234/v1"
            model = "local-model"
            api_key_env = ""
        "#;
        let list = configured(toml).unwrap();
        let by = |n: &str| list.iter().find(|c| c.name == n).unwrap().clone();
        assert_eq!(by("ollama").model, "qwen3");
        assert_eq!(by("ollama").base_url, "http://localhost:11434/v1");
        assert!(!by("claude").fallbacks);
        assert_eq!(by("claude").base_url, "http://127.0.0.1:9999");
        let lm = by("lmstudio");
        assert_eq!(lm.kind, ProviderKind::OpenAi);
        assert_eq!(lm.api_key_env, None);
    }

    #[test]
    fn override_for_unknown_name_needs_full_definition() {
        let err = configured("[providers.mine]\nmodel = \"x\"\n").unwrap_err();
        assert!(err.to_string().contains("'mine' is not a preset"), "{err}");
    }

    #[test]
    fn unknown_override_key_is_an_error() {
        assert!(configured("[providers.claude]\nmodle = \"x\"\n").is_err());
    }

    #[test]
    fn missing_key_error_names_the_variable() {
        let mut cfg = presets().remove(1);
        cfg.api_key_env = Some("ROBOTOU_TEST_NO_SUCH_KEY_VAR".to_string());
        let err = build(&cfg).err().expect("missing key is an error");
        assert_eq!(
            err.to_string(),
            "set ROBOTOU_TEST_NO_SUCH_KEY_VAR (or api_key_file, or api_key_command) to use the openai provider"
        );
    }

    #[test]
    fn keyless_preset_builds_without_environment() {
        let cfg = presets().remove(2);
        let p = build(&cfg).expect("ollama needs no key");
        assert_eq!(p.name(), "ollama");
    }

    #[test]
    fn api_error_message_extraction() {
        assert_eq!(
            api_error_message(r#"{"type":"error","error":{"type":"x","message":"bad model"}}"#),
            "bad model"
        );
        assert_eq!(api_error_message(r#"{"error":{"message":"nope"}}"#), "nope");
        assert_eq!(api_error_message(r#"{"message":"plain"}"#), "plain");
        assert_eq!(api_error_message("gateway timeout"), "gateway timeout");
        assert_eq!(api_error_message("  "), "(empty error body)");
    }

    #[test]
    fn retryable_statuses() {
        for s in [429, 500, 502, 503, 504, 529] {
            assert!(is_retryable(s));
        }
        for s in [400, 401, 403, 404, 413] {
            assert!(!is_retryable(s));
        }
    }
}

#[cfg(test)]
mod key_command_tests {
    use super::*;

    #[test]
    fn api_key_command_is_read_and_checked() {
        let list = configured(
            "[providers.openai]\napi_key_command = [\"pass\", \"show\", \"openai\"]\n\
             [providers.claude]\napi_key_command = []\n",
        )
        .unwrap();
        let get = |name: &str| list.iter().find(|c| c.name == name).unwrap().clone();
        assert_eq!(
            get("openai").api_key_command,
            Some(vec!["pass".into(), "show".into(), "openai".into()])
        );
        assert_eq!(get("claude").api_key_command, None, "empty means none");
        let err = configured("[providers.openai]\napi_key_command = [\"pass\", \" \"]\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("api_key_command must not have empty words"),
            "{err}"
        );
    }

    #[test]
    fn building_a_provider_does_not_run_its_key_command() {
        // A command that would fail: building still works, because the command only runs
        // when a request needs the key.
        let cfg = ProviderConfig {
            api_key_env: Some("ROBOTOU_TEST_NO_SUCH_VARIABLE".into()),
            api_key_command: Some(vec!["robotou-no-such-helper".into()]),
            ..presets().into_iter().find(|c| c.name == "openai").unwrap()
        };
        assert!(build(&cfg).is_ok());
        assert!(!source_available(&cfg));
        let missing = ProviderConfig {
            api_key_file: Some("robotou-no-such-file".into()),
            ..cfg.clone()
        };
        assert!(!source_available(&missing));
        let claude = ProviderConfig {
            api_key_env: Some("ROBOTOU_TEST_NO_SUCH_VARIABLE".into()),
            api_key_command: Some(vec!["robotou-no-such-helper".into()]),
            ..presets().into_iter().find(|c| c.name == "claude").unwrap()
        };
        let p = crate::claude::ClaudeProvider::from_lookup(&claude, |_| None).unwrap();
        assert!(matches!(p.auth, crate::claude::Auth::Command(_)));
        assert!(!p.headers().iter().any(|(k, _)| k == "x-api-key"));

        // Without either, the message names both ways.
        let none = ProviderConfig {
            api_key_command: None,
            ..cfg
        };
        let err = build(&none).err().unwrap().to_string();
        assert_eq!(
            err,
            "set ROBOTOU_TEST_NO_SUCH_VARIABLE (or api_key_file, or api_key_command) to use the openai provider"
        );
    }

    #[test]
    fn a_key_file_comes_before_the_command_and_expands_home() {
        let list = configured(
            "[providers.openai]\napi_key_file = '~/keys/openai'\napi_key_command = ['pass', 'x']\n",
        )
        .unwrap();
        let openai = list.iter().find(|c| c.name == "openai").unwrap();
        let file = openai.api_key_file.clone().unwrap();
        assert!(
            file.ends_with("keys/openai") && !file.starts_with("~"),
            "{file:?}"
        );
        let command = key_command(openai).unwrap();
        assert_eq!(command.source, crate::credential::KeySource::File(file));
        let cleared = configured("[providers.openai]\napi_key_file = ''\n").unwrap();
        assert!(cleared.iter().all(|c| c.api_key_file.is_none()));
    }
}

/// A tiny HTTP server on 127.0.0.1 for provider tests. It answers one canned response per
/// connection, in order, and reports each request (head and body) on a channel.
#[cfg(test)]
pub(crate) mod test_support {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{channel, Receiver};
    use std::thread;

    pub struct Canned {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Canned {
        pub fn json(status: u16, body: &str) -> Self {
            Self {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: body.to_string(),
            }
        }

        pub fn sse(body: String) -> Self {
            Self {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
                body,
            }
        }

        pub fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.into(), value.into()));
            self
        }
    }

    /// A ureq agent that ignores proxy environment variables, so 127.0.0.1 is reached directly.
    pub fn test_agent() -> ureq::Agent {
        ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .proxy(None)
                .http_status_as_error(false)
                .build(),
        )
    }

    /// Starts the server. Returns its base URL and the receiver of request texts.
    pub fn serve(responses: Vec<Canned>) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test port");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = channel();
        thread::spawn(move || {
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let req = read_request(&stream);
                let _ = tx.send(req);
                let mut out = format!("HTTP/1.1 {} Test\r\n", resp.status);
                for (k, v) in &resp.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str(&format!(
                    "content-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp.body.len(),
                    resp.body
                ));
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), rx)
    }

    fn read_request(stream: &TcpStream) -> String {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut head = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap_or(0);
            }
            head.push_str(&line);
        }
        let mut body = vec![0u8; len];
        let _ = reader.read_exact(&mut body);
        format!("{head}\r\n{}", String::from_utf8_lossy(&body))
    }
}
