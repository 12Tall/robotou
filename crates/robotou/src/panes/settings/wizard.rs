//! The provider wizard (`settings providers`, or `p` on the Settings overview): pick a provider,
//! its model and where its key comes from, try it with one short request, and save it to
//! config.toml (and, for a pasted key, a key file only you can read).
//!
//! config.toml never holds a key: it names an environment variable, a key file or a command.
//! A pasted key goes to `<config dir>/keys/<provider>.key` (0600, folder 0700). The file is
//! edited with `toml_edit`, so comments and the rest of it stay as they were, and saved through
//! the Settings pane's checked save. Like every setting, it applies after a restart.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use anyhow::{bail, Context, Result};
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_agent::credential::{self, Secret};
use robotou_agent::{ProviderConfig, ProviderKind};
use robotou_core::suggest::{Action as SuggestAction, Candidate, SuggestionList};
use robotou_core::t;
use toml_edit::{value, Array, DocumentMut, Item, Table};

/// A line of typed text; `secret` ones are drawn as dots.
#[derive(Default, Clone)]
struct Input {
    text: String,
    secret: bool,
}

impl Input {
    fn with(text: &str) -> Self {
        Self {
            text: text.into(),
            secret: false,
        }
    }

    fn key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.text.clear()
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.push(c)
            }
            KeyCode::Backspace => {
                self.text.pop();
            }
            _ => return false,
        }
        true
    }

    fn shown(&self) -> String {
        if self.secret {
            "•".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.secret {
            // Best effort: the pasted key does not linger in freed memory.
            drop(Secret::from(std::mem::take(&mut self.text)));
        }
    }
}

/// Where the key comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Pasted here, saved to a key file.
    Paste,
    Env,
    Command,
    /// A local server that wants none.
    NoKey,
}

use robotou_core::i18n::{pad, tr, trf};

const SOURCES: [(Source, &str); 4] = [
    (
        Source::Paste,
        "Paste the key: saved to a key file only you can read",
    ),
    (Source::Env, "An environment variable holds it"),
    (
        Source::Command,
        "A command prints it (pass, op, secret-tool, …)",
    ),
    (Source::NoKey, "No key (a local server such as Ollama)"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Provider,
    Name,
    Url,
    Model,
    Source,
    Key,
    Env,
    Command,
    Review,
}

/// What the wizard asks the Settings pane to do after a key.
pub enum Outcome {
    Stay,
    Cancel,
    Save(Plan),
    Ignored,
}

/// What to save.
pub struct Plan {
    pub name: String,
    /// `kind` and `base_url` for a provider that is not a preset.
    pub custom_url: Option<String>,
    pub model: String,
    pub key: KeyPlan,
    pub make_default: bool,
}

pub enum KeyPlan {
    File(Secret),
    Env(String),
    Command(Vec<String>),
    NoKey,
}

type Tested = Result<(String, String), String>;

pub struct Wizard {
    step: Step,
    /// The presets with config.toml applied, then "custom".
    providers: Vec<ProviderConfig>,
    cursor: usize,
    custom: bool,
    name: Input,
    url: Input,
    model: Input,
    source: usize,
    key: Input,
    env: Input,
    command: Input,
    make_default: bool,
    testing: Option<Receiver<Tested>>,
    tested: Option<Tested>,
    problem: Option<String>,
    suggestions: SuggestionList,
}

/// Provider names that are presets and so cannot be a custom provider's name.
fn is_preset(name: &str) -> bool {
    robotou_agent::presets().iter().any(|p| p.name == name)
}

impl Wizard {
    /// A wizard showing the providers as `config_text` sets them.
    pub fn new(config_text: &str) -> Self {
        let providers = robotou_agent::provider::configured(config_text)
            .unwrap_or_else(|_| robotou_agent::presets());
        Self {
            step: Step::Provider,
            providers,
            cursor: 0,
            custom: false,
            name: Input::default(),
            url: Input::with("http://localhost:8080/v1"),
            model: Input::default(),
            source: 0,
            key: Input {
                text: String::new(),
                secret: true,
            },
            env: Input::default(),
            command: Input::default(),
            make_default: false,
            testing: None,
            tested: None,
            problem: None,
            suggestions: SuggestionList::default(),
        }
    }

    fn chosen(&self) -> Option<&ProviderConfig> {
        (!self.custom).then(|| &self.providers[self.cursor])
    }

    fn name(&self) -> String {
        match self.chosen() {
            Some(p) => p.name.clone(),
            None => self.name.text.trim().to_string(),
        }
    }

    fn sources(&self) -> Vec<(Source, &'static str)> {
        SOURCES.to_vec()
    }

    fn source(&self) -> Source {
        self.sources()[self.source].0
    }

    /// The provider as it would be configured, without its key.
    fn config(&self) -> ProviderConfig {
        let mut cfg = match self.chosen() {
            Some(p) => p.clone(),
            None => ProviderConfig {
                name: self.name(),
                kind: ProviderKind::OpenAi,
                base_url: self.url.text.trim().to_string(),
                model: String::new(),
                api_key_env: None,
                api_key_file: None,
                api_key_command: None,
                fallbacks: false,
            },
        };
        cfg.model = self.model.text.trim().to_string();
        cfg.api_key_file = None;
        cfg.api_key_command = None;
        match self.source() {
            Source::Env => cfg.api_key_env = Some(self.env.text.trim().to_string()),
            Source::Command => cfg.api_key_command = Some(self.command_words()),
            Source::Paste | Source::NoKey => cfg.api_key_env = None,
        }
        cfg
    }

    fn command_words(&self) -> Vec<String> {
        self.command
            .text
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    /// Moves on from the current step, or says what is wrong.
    fn next(&mut self) -> Result<()> {
        self.problem = None;
        self.step = match self.step {
            Step::Provider => {
                self.custom = self.cursor == self.providers.len();
                if self.custom {
                    Step::Name
                } else {
                    let p = &self.providers[self.cursor];
                    self.model = Input::with(&p.model);
                    self.env = Input::with(p.api_key_env.as_deref().unwrap_or_default());
                    self.source = if p.api_key_env.is_none() && p.api_key_file.is_none() {
                        3
                    } else {
                        0
                    };
                    Step::Model
                }
            }
            Step::Name => {
                let name = self.name.text.trim();
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    bail!(t!("use letters, digits, - and _ only"));
                }
                if is_preset(name) {
                    bail!(t!("{name} is a preset: pick it from the list", name));
                }
                Step::Url
            }
            Step::Url => {
                let url = url::Url::parse(self.url.text.trim())
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some());
                if url.is_none() {
                    bail!(t!(
                        "give an http:// or https:// URL, such as http://localhost:8080/v1"
                    ));
                }
                Step::Model
            }
            Step::Model => {
                if self.model.text.trim().is_empty() {
                    bail!(t!("the model must not be empty"));
                }
                Step::Source
            }
            Step::Source => match self.source() {
                Source::Paste => Step::Key,
                Source::Env => Step::Env,
                Source::Command => Step::Command,
                Source::NoKey => Step::Review,
            },
            Step::Key => {
                if self.key.text.trim().is_empty() {
                    bail!(t!("paste the key (Ctrl+Shift+V or your terminal's paste)"));
                }
                Step::Review
            }
            Step::Env => {
                let var = self.env.text.trim();
                if var.is_empty() || var.contains(['=', ' ']) {
                    bail!(t!(
                        "give the variable's name, such as OPENAI_API_KEY (not the key)"
                    ));
                }
                Step::Review
            }
            Step::Command => {
                if self.command_words().is_empty() {
                    bail!(t!("give the command, such as: pass show robotou/openai"));
                }
                Step::Review
            }
            Step::Review => Step::Review,
        };
        self.suggestions.close();
        if self.step == Step::Review {
            self.tested = None;
        }
        Ok(())
    }

    fn back(&mut self) -> bool {
        self.problem = None;
        self.step = match self.step {
            Step::Provider => return false,
            Step::Name => Step::Provider,
            Step::Url => Step::Name,
            Step::Model if self.custom => Step::Url,
            Step::Model => Step::Provider,
            Step::Source => Step::Model,
            Step::Key | Step::Env | Step::Command => Step::Source,
            Step::Review => match self.source() {
                Source::Paste => Step::Key,
                Source::Env => Step::Env,
                Source::Command => Step::Command,
                Source::NoKey => Step::Source,
            },
        };
        self.suggestions.close();
        true
    }

    /// Sends one short request on a thread, with the key as it will be found after saving.
    fn test(&mut self) {
        let cfg = self.config();
        let source = self.source();
        let pasted = Secret::from(self.key.text.trim());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let provider = match source {
                Source::Paste => Ok(robotou_agent::build_with_key(&cfg, &pasted)),
                Source::Env => {
                    let var = cfg.api_key_env.clone().unwrap_or_default();
                    match std::env::var(&var).ok().filter(|v| !v.trim().is_empty()) {
                        Some(key) => Ok(robotou_agent::build_with_key(&cfg, &Secret::from(key))),
                        None => Err(t!("{var} is not set where robotou runs", var)),
                    }
                }
                Source::Command => credential::run(
                    cfg.api_key_command.as_deref().unwrap_or_default(),
                    credential::COMMAND_TIMEOUT,
                )
                .map(|key| robotou_agent::build_with_key(&cfg, &key)),
                Source::NoKey => robotou_agent::build(&cfg).map_err(|e| format!("{e:#}")),
            };
            let result = provider.and_then(|p| {
                robotou_agent::check(p.as_ref(), &cfg.model).map_err(|e| format!("{e:#}"))
            });
            let _ = tx.send(result);
        });
        self.testing = Some(rx);
        self.tested = None;
    }

    /// Picks up the test's answer. True when something changed.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.testing else {
            return false;
        };
        match rx.try_recv() {
            Ok(result) => self.tested = Some(result),
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => self.tested = Some(Err(t!("the test stopped"))),
        }
        self.testing = None;
        true
    }

    /// Pasted text goes into the field being typed (one line).
    pub fn paste(&mut self, text: &str) {
        let text = text.trim_end_matches(['\r', '\n']);
        if let Some(input) = self.input() {
            input.text.push_str(text);
            self.refresh_suggestions();
        }
    }

    pub(super) fn hints(&self) -> Vec<(String, String)> {
        use crate::hintbar::{choice_hints, completion_hints, pairs};
        if self.suggestions.is_open() {
            return completion_hints();
        }
        match self.step {
            Step::Provider | Step::Source => choice_hints(),
            Step::Review => pairs(&[("Ctrl+S", "save")]),
            Step::Name | Step::Url | Step::Model | Step::Env => {
                pairs(&[("Enter", "next step"), ("Ctrl+Space", "suggestions")])
            }
            _ => pairs(&[("Enter", "next step")]),
        }
    }

    fn suggestion_values(&self) -> Vec<String> {
        match self.step {
            Step::Name => robotou_agent::presets()
                .into_iter()
                .map(|provider| provider.name)
                .collect(),
            Step::Url => self
                .providers
                .iter()
                .map(|provider| provider.base_url.clone())
                .collect(),
            Step::Model => self
                .chosen()
                .into_iter()
                .map(|provider| provider.model.clone())
                .collect(),
            Step::Env => std::env::vars().map(|(name, _)| name).collect(),
            _ => Vec::new(),
        }
    }

    fn refresh_suggestions(&mut self) {
        let values = self.suggestion_values();
        let typed = match self.step {
            Step::Name => self.name.text.clone(),
            Step::Url => self.url.text.clone(),
            Step::Model => self.model.text.clone(),
            Step::Env => self.env.text.clone(),
            _ => {
                self.suggestions.close();
                return;
            }
        };
        self.suggestions.values(
            &typed,
            values
                .into_iter()
                .filter(|value| !value.is_empty())
                .map(|value| Candidate {
                    label: value.clone(),
                    value,
                    folder: false,
                }),
        );
    }

    fn input(&mut self) -> Option<&mut Input> {
        Some(match self.step {
            Step::Name => &mut self.name,
            Step::Url => &mut self.url,
            Step::Model => &mut self.model,
            Step::Key => &mut self.key,
            Step::Env => &mut self.env,
            Step::Command => &mut self.command,
            _ => return None,
        })
    }

    fn plan(&self) -> Plan {
        Plan {
            name: self.name(),
            custom_url: self.custom.then(|| self.url.text.trim().to_string()),
            model: self.model.text.trim().to_string(),
            key: match self.source() {
                Source::Paste => KeyPlan::File(Secret::from(self.key.text.trim())),
                Source::Env => KeyPlan::Env(self.env.text.trim().to_string()),
                Source::Command => KeyPlan::Command(self.command_words()),
                Source::NoKey => KeyPlan::NoKey,
            },
            make_default: self.make_default,
        }
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> Outcome {
        if matches!(self.step, Step::Name | Step::Url | Step::Model | Step::Env) {
            if key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL) {
                self.refresh_suggestions();
                return Outcome::Stay;
            }
            match self.suggestions.key(key) {
                SuggestAction::Accept(candidate) => {
                    if let Some(input) = self.input() {
                        input.text = candidate.value;
                    }
                    self.suggestions.close();
                    return Outcome::Stay;
                }
                SuggestAction::Consumed => return Outcome::Stay,
                SuggestAction::Ignored => {}
            }
        }
        if robotou_core::suggest::save_key(key) {
            return if self.step == Step::Review {
                Outcome::Save(self.plan())
            } else {
                Outcome::Stay
            };
        }
        if key.code == KeyCode::Esc {
            return if self.back() {
                Outcome::Stay
            } else {
                Outcome::Cancel
            };
        }
        let list_len = match self.step {
            Step::Provider => Some(self.providers.len() + 1),
            Step::Source => Some(self.sources().len()),
            _ => None,
        };
        if let Some(len) = list_len {
            let at = if self.step == Step::Provider {
                &mut self.cursor
            } else {
                &mut self.source
            };
            match key.code {
                KeyCode::Up | KeyCode::Left => *at = at.saturating_sub(1),
                KeyCode::Down | KeyCode::Right => *at = (*at + 1).min(len - 1),
                KeyCode::Enter | KeyCode::Char(' ') => {
                    if let Err(e) = self.next() {
                        self.problem = Some(e.to_string());
                    }
                }
                _ => return Outcome::Ignored,
            }
            return Outcome::Stay;
        }
        if self.step == Step::Review {
            match key.code {
                KeyCode::Char('t') if self.testing.is_none() => self.test(),
                KeyCode::Char('d' | ' ') => self.make_default = !self.make_default,
                KeyCode::Enter => return Outcome::Save(self.plan()),
                _ => return Outcome::Ignored,
            }
            return Outcome::Stay;
        }
        if key.code == KeyCode::Enter {
            if let Err(e) = self.next() {
                self.problem = Some(e.to_string());
            }
        } else if let Some(input) = self.input() {
            if !input.key(key) {
                return Outcome::Ignored;
            }
            self.refresh_suggestions();
        } else {
            return Outcome::Ignored;
        }
        Outcome::Stay
    }

    /// Where the agent finds a provider's key now, for the list.
    fn key_summary(p: &ProviderConfig) -> String {
        let set = |var: &str| std::env::var(var).is_ok_and(|v| !v.trim().is_empty());
        if let Some(var) = p.api_key_env.as_deref().filter(|v| set(v)) {
            return t!("key in ${var}", var);
        }
        if p.kind == ProviderKind::Claude && set("ANTHROPIC_API_KEY") {
            return t!("key in ${var}", var = "ANTHROPIC_API_KEY");
        }
        if let Some(file) = &p.api_key_file {
            return t!("key file {file}", file = file.display());
        }
        if let Some(cmd) = &p.api_key_command {
            return t!("key from `{command}`", command = cmd.join(" "));
        }
        match &p.api_key_env {
            Some(var) => t!("no key yet (${var} not set)", var),
            None => t!("no key needed"),
        }
    }

    /// Variables that would be used before the key chosen here, set in this environment.
    fn shadowing(&self) -> Option<String> {
        if !matches!(self.source(), Source::Paste | Source::Command) {
            return None;
        }
        let set = |var: &str| std::env::var(var).is_ok_and(|v| !v.trim().is_empty());
        let mut vars: Vec<String> = Vec::new();
        if let Some(p) = self.chosen() {
            if p.kind == ProviderKind::Claude {
                vars.extend(["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()]);
            }
            vars.extend(p.api_key_env.clone());
        }
        vars.into_iter().find(|v| set(v))
    }

    pub fn render_suggestions(&mut self, area: Rect, buf: &mut Buffer) {
        if matches!(self.step, Step::Name | Step::Url | Step::Model | Step::Env) {
            let field = Rect::new(area.x, area.y.saturating_add(2), area.width, 1);
            self.suggestions.render(area, field, (area.x, area.y), buf);
        }
    }

    pub fn lines(&self, keys_dir: &Path) -> Vec<Line<'static>> {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(Color::DarkGray);
        let heading = |t: &str| {
            Line::styled(
                tr(t).to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        };
        let mut lines = vec![heading("Set up an agent provider"), Line::raw("")];
        let ask = |lines: &mut Vec<Line<'static>>, q: &str, input: &Input, note: &str| {
            lines.push(Line::from(vec![
                Span::styled(format!("{} ", tr(q)), bold),
                Span::raw(input.shown()),
                robotou_core::caret::bar(dim),
            ]));
            if !note.is_empty() {
                lines.push(Line::styled(tr(note).to_string(), dim));
            }
        };
        let choice = |lines: &mut Vec<Line<'static>>, on: bool, text: String| {
            let style = if on {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            } else {
                Style::default()
            };
            lines.push(Line::styled(
                format!("{} {text}", if on { "›" } else { " " }),
                style,
            ));
        };
        match self.step {
            Step::Provider => {
                lines.push(Line::styled(tr("Which provider?"), bold));
                for (i, p) in self.providers.iter().enumerate() {
                    choice(
                        &mut lines,
                        i == self.cursor,
                        format!("{:<11} {:<24} {}", p.name, p.model, Self::key_summary(p)),
                    );
                }
                choice(
                    &mut lines,
                    self.cursor == self.providers.len(),
                    format!(
                        "custom      {}",
                        tr("another OpenAI-compatible server (LM Studio, vLLM, …)")
                    ),
                );
            }
            Step::Name => ask(
                &mut lines,
                "Name for it:",
                &self.name,
                "used in `agent new <name>`",
            ),
            Step::Url => ask(
                &mut lines,
                "Its base URL:",
                &self.url,
                "the part before /chat/completions",
            ),
            Step::Model => ask(&mut lines, "Model:", &self.model, "Enter keeps the default"),
            Step::Source => {
                lines.push(Line::styled(
                    trf(
                        "Where does {name}'s key come from?",
                        &[("name", &self.name())],
                    ),
                    bold,
                ));
                for (i, (_, text)) in self.sources().iter().enumerate() {
                    choice(&mut lines, i == self.source, tr(text).to_string());
                }
            }
            Step::Key => ask(
                &mut lines,
                "Paste the key:",
                &self.key,
                &trf(
                    "saved to {path} (readable by you only); config.toml names the file",
                    &[(
                        "path",
                        &keys_dir
                            .join(format!("{}.key", self.name()))
                            .display()
                            .to_string(),
                    )],
                ),
            ),
            Step::Env => ask(
                &mut lines,
                "Variable name:",
                &self.env,
                "its name, not the key; set it where you start robotou",
            ),
            Step::Command => ask(
                &mut lines,
                "Command:",
                &self.command,
                "words separated by spaces (no quoting); it prints the key on its first line",
            ),
            Step::Review => {
                let name = self.name();
                let key = match self.source() {
                    Source::Paste => trf(
                        "key file {path}",
                        &[(
                            "path",
                            &keys_dir.join(format!("{name}.key")).display().to_string(),
                        )],
                    ),
                    Source::Env => format!("${}", self.env.text.trim()),
                    Source::Command => format!("`{}`", self.command.text.trim()),
                    Source::NoKey => tr("none").into(),
                };
                let row = |k: &str, v: String| {
                    Line::from(vec![
                        Span::styled(format!("  {}", pad(tr(k), 10)), dim),
                        Span::raw(v),
                    ])
                };
                lines.push(row("provider", name.clone()));
                if self.custom {
                    lines.push(row("url", self.url.text.trim().to_string()));
                }
                lines.push(row("model", self.model.text.trim().to_string()));
                lines.push(row("key", key));
                lines.push(row(
                    "default",
                    if self.make_default {
                        trf("yes: new chats use {name}", &[("name", &name)])
                    } else {
                        tr("no").into()
                    },
                ));
                if let Some(var) = self.shadowing() {
                    lines.push(Line::styled(
                        format!(
                            "  {}",
                            trf(
                                "note: ${var} is set here and is used before this key",
                                &[("var", &var)]
                            )
                        ),
                        Style::default().fg(Color::Yellow),
                    ));
                }
                lines.push(Line::raw(""));
                match (&self.testing, &self.tested) {
                    (Some(_), _) => lines.push(Line::styled(tr("testing…"), dim)),
                    (None, Some(Ok((reply, model)))) => lines.push(Line::styled(
                        format!(
                            "✓ {}",
                            trf(
                                "{model} answered: {reply}",
                                &[("model", model), ("reply", &short(reply))]
                            )
                        ),
                        Style::default().fg(Color::Green),
                    )),
                    (None, Some(Err(e))) => lines.push(Line::styled(
                        format!("✗ {}", short(e)),
                        Style::default().fg(Color::Red),
                    )),
                    (None, None) => {}
                }
                lines.push(Line::styled(
                    tr("t test · Space default yes/no · Ctrl+S save · Esc back"),
                    bold,
                ));
            }
        }
        if let Some(problem) = &self.problem {
            lines.push(Line::styled(
                problem.clone(),
                Style::default().fg(Color::Red),
            ));
        }
        if self.step != Step::Review {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                tr("Enter next · Esc back (on the first step: leave)"),
                dim,
            ));
        }
        lines
    }
}

fn short(text: &str) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 160 {
        one.chars().take(159).collect::<String>() + "…"
    } else {
        one
    }
}

/// Where pasted keys are kept.
pub fn keys_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("keys")
}

/// config.toml's text with the plan applied: `[providers.<name>]` gets the model and where the
/// key comes from (other ways of getting a key there are removed), `[agent] provider` when it
/// becomes the default. Everything else, comments included, stays as it was.
pub fn apply(text: &str, plan: &Plan, key_file: Option<&Path>) -> Result<String> {
    let mut doc: DocumentMut = text.parse().context(t!("config.toml is not valid TOML"))?;
    let providers = doc
        .entry("providers")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .context(t!("providers in config.toml is not a table"))?;
    let entry = providers
        .entry(&plan.name)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .with_context(|| {
            t!(
                "providers.{name} in config.toml is not a table",
                name = plan.name
            )
        })?;
    if let Some(url) = &plan.custom_url {
        entry["kind"] = value("openai");
        entry["base_url"] = value(url.as_str());
    }
    entry["model"] = value(plan.model.as_str());
    match &plan.key {
        KeyPlan::File(_) => {
            let file = key_file.context(t!("no key file"))?;
            entry["api_key_file"] = value(file.display().to_string());
            entry.remove("api_key_command");
        }
        KeyPlan::Env(var) => {
            entry["api_key_env"] = value(var.as_str());
            entry.remove("api_key_file");
            entry.remove("api_key_command");
        }
        KeyPlan::Command(words) => {
            entry["api_key_command"] = value(words.iter().collect::<Array>());
            entry.remove("api_key_file");
        }
        KeyPlan::NoKey => {
            entry["api_key_env"] = value("");
            entry.remove("api_key_file");
            entry.remove("api_key_command");
        }
    }
    if plan.make_default {
        let agent = doc
            .entry("agent")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .context(t!("agent in config.toml is not a table"))?;
        agent["provider"] = value(plan.name.as_str());
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(w: &mut Wizard, code: KeyCode) -> Outcome {
        w.handle_key(&KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(w: &mut Wizard, text: &str) {
        for c in text.chars() {
            press(w, KeyCode::Char(c));
        }
    }

    fn shown(w: &Wizard) -> String {
        w.lines(Path::new("/cfg/keys"))
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            // Windows joins paths with \; compare them with /.
            .replace('\\', "/")
    }

    #[test]
    fn paste_a_key_for_a_preset_and_make_it_the_default() {
        let mut w = Wizard::new("");
        assert!(shown(&w).contains("openrouter"));
        press(&mut w, KeyCode::Down); // openai
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("Model: gpt-4.1"));
        press(&mut w, KeyCode::Enter); // keep the model
        press(&mut w, KeyCode::Enter); // paste
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("paste the key"));
        w.paste("sk-secret-123\n");
        assert!(!shown(&w).contains("sk-secret"), "the key is drawn as dots");
        press(&mut w, KeyCode::Enter);
        let review = shown(&w);
        assert!(review.contains("key file /cfg/keys/openai.key"), "{review}");
        press(&mut w, KeyCode::Char('d'));
        let Outcome::Save(plan) = press(&mut w, KeyCode::Enter) else {
            panic!("Enter saves on the review");
        };
        assert!(matches!(&plan.key, KeyPlan::File(k) if k.expose() == "sk-secret-123"));
        let text = apply(
            "# mine\n[agent]\neffort = 'high'\n[providers.openai]\napi_key_command = ['pass']\n",
            &plan,
            Some(Path::new("/cfg/keys/openai.key")),
        )
        .unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        assert!(text.contains("effort = 'high'") && text.contains("provider = \"openai\""));
        assert!(
            text.contains("api_key_file = \"/cfg/keys/openai.key\""),
            "{text}"
        );
        assert!(!text.contains("api_key_command") && !text.contains("sk-secret"));
        let providers = robotou_agent::provider::configured(&text).unwrap();
        let openai = providers.iter().find(|p| p.name == "openai").unwrap();
        assert_eq!(
            openai.api_key_file.as_deref(),
            Some(Path::new("/cfg/keys/openai.key"))
        );
    }

    #[test]
    fn a_custom_server_with_a_command_and_back_steps() {
        let mut w = Wizard::new("");
        for _ in 0..10 {
            press(&mut w, KeyCode::Down);
        }
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "openai");
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("openai is a preset"));
        press(&mut w, KeyCode::Char('u'));
        for _ in 0..7 {
            press(&mut w, KeyCode::Backspace);
        }
        typed(&mut w, "lm");
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Enter); // default URL
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("model must not be empty"));
        typed(&mut w, "qwen");
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Down);
        press(&mut w, KeyCode::Down); // command
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "pass show lm");
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("`pass show lm`"));
        // Esc goes back a step at a time, and leaves from the first.
        press(&mut w, KeyCode::Esc);
        assert!(shown(&w).contains("Command: pass show lm"));
        press(&mut w, KeyCode::Enter);
        let Outcome::Save(plan) = press(&mut w, KeyCode::Enter) else {
            panic!();
        };
        let text = apply("", &plan, None).unwrap();
        let providers = robotou_agent::provider::configured(&text).unwrap();
        let lm = providers.iter().find(|p| p.name == "lm").unwrap();
        assert_eq!(lm.base_url, "http://localhost:8080/v1");
        assert_eq!(lm.model, "qwen");
        assert_eq!(
            lm.api_key_command.as_deref(),
            Some(&["pass".to_string(), "show".into(), "lm".into()][..])
        );
        assert!(!text.contains("[agent]"));
        for _ in 0..6 {
            press(&mut w, KeyCode::Esc);
        }
        assert!(matches!(press(&mut w, KeyCode::Esc), Outcome::Cancel));
    }

    #[test]
    fn moving_to_the_next_provider_field_closes_old_suggestions() {
        let mut w = Wizard::new("");
        w.cursor = w.providers.len();
        press(&mut w, KeyCode::Enter);
        typed(&mut w, "open");
        assert!(w.suggestions.is_open());
        press(&mut w, KeyCode::Enter);
        assert_eq!(w.step, Step::Url);
        assert!(!w.suggestions.is_open());
        press(&mut w, KeyCode::Tab);
        assert_eq!(w.url.text, "http://localhost:8080/v1");
    }

    #[test]
    fn ollama_needs_no_key_and_the_test_reports_a_failure() {
        let mut w = Wizard::new("[providers.ollama]\nbase_url = 'http://127.0.0.1:9/v1'\n");
        press(&mut w, KeyCode::Down);
        press(&mut w, KeyCode::Down); // ollama
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Enter);
        // Ollama has no key variable, so "no key" is chosen already.
        assert!(shown(&w).contains("› No key"));
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Char('t'));
        // Retries with backoff, and Windows takes seconds to refuse a connection.
        for _ in 0..3000 {
            if w.poll() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(shown(&w).contains("✗ "), "{}", shown(&w));
        let Outcome::Save(plan) = press(&mut w, KeyCode::Enter) else {
            panic!();
        };
        let text = apply("", &plan, None).unwrap();
        assert!(text.contains("api_key_env = \"\""));
    }

    #[test]
    fn env_variable_names_not_keys() {
        let mut w = Wizard::new("");
        press(&mut w, KeyCode::Enter); // claude
        press(&mut w, KeyCode::Enter);
        press(&mut w, KeyCode::Down); // env
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("Variable name: ANTHROPIC_API_KEY"));
        press(&mut w, KeyCode::Char('u'));
        for _ in 0..40 {
            press(&mut w, KeyCode::Backspace);
        }
        typed(&mut w, "K=v");
        press(&mut w, KeyCode::Enter);
        assert!(shown(&w).contains("not the key"));
    }
}
