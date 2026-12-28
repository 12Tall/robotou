//! Plugins in the app (M9-2): found in `<config>/plugins/`, enabled with `plugin enable` (asked
//! twice, with what they ask for), their commands in the palette, on the command line as
//! `<plugin> <command>` and on keys (`plugin.<plugin>.<command>`). A plugin is started on its
//! first command and restarted after it ends, waiting longer each time it keeps ending.
//!
//! What a plugin may ask robotou: `ui/notify` and `ui/show`, and (M9-4, in
//! [`crate::plugin_requests`]) the workspace's files, the editor and its programs, as its
//! permissions allow. A plugin that hears events (`saved`, `changed`, `workspace`) is started on
//! the first of them.
//!
//! The agent's tools from outside (M9-3): those a plugin declares (`[[tools]]`, named
//! `plugin__<plugin>__<tool>`) and those of the MCP servers of config.toml (`[mcp.<name>]`,
//! started with robotou, `mcp__<name>__<tool>`), both called with `tools/call`. The agent asks
//! the user before each of them, as for `run_command`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use robotou_core::command::CommandSpec;
use robotou_core::t;
use robotou_plugin::http::{check_url, shown_url, Key};
use robotou_plugin::{discover, Backoff, Found, Grants, Incoming, Manifest, Plugin, Standing};
use serde_json::{json, Value};

use crate::app::App;

/// How long a plugin asked to stop has before it is ended.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How long `mcp test` waits: a first start may download the server (npx, uvx).
const MCP_TEST_FOR: Duration = Duration::from_secs(60);
/// The most tools `mcp test` names.
const MCP_TEST_NAMES: usize = 5;

/// What robotou asked a plugin, waiting for its answer.
enum Asked {
    Initialize,
    Command(String),
    /// A page of an MCP server's tools, after `pages` others that gave `defs`.
    ToolsList {
        defs: Vec<robotou_agent::ToolDef>,
        pages: usize,
    },
    /// A tool of the agent's chat `chat_id`, its call `call_id`.
    Tool {
        chat_id: u64,
        call_id: String,
    },
}

/// Asked before `initialize` was answered, sent after it.
enum Queued {
    Command(String, Vec<String>),
    /// An event: `event/<name>` with its params.
    Event(String, Value),
    Tool {
        chat_id: u64,
        call_id: String,
        tool: String,
        input: Value,
    },
}

pub(crate) struct Running {
    pub(crate) plugin: Plugin,
    asked: HashMap<u64, Asked>,
    queued: Vec<Queued>,
    ready: bool,
    /// An MCP server (else a plugin).
    mcp: bool,
}

/// The key of a running MCP server; plugins are keyed by their name, which has no `:`.
fn mcp_key(name: &str) -> String {
    format!("mcp:{name}")
}

/// The most pages of tools read from an MCP server, should its list never end.
const MAX_TOOL_PAGES: usize = 50;

/// The most messages of one plugin handled in a tick, so one that never stops talking leaves time
/// for the rest of robotou.
const MESSAGES_PER_TICK: usize = 100;

/// The tools `mcp test` found, or what went wrong.
type McpTools = Result<Vec<String>, String>;

/// The first page of an MCP server's tools.
fn first_tools_page() -> Asked {
    Asked::ToolsList {
        defs: Vec::new(),
        pages: 0,
    }
}

/// The MCP protocol version robotou speaks.
const MCP_VERSION: &str = "2025-06-18";

/// The plugins of this robotou.
#[derive(Default)]
pub struct Plugins {
    /// `<config>/plugins`; `None` until loaded (and in tests that do not use plugins).
    dir: Option<PathBuf>,
    /// `<data>/logs/plugins`.
    logs: PathBuf,
    grants: Option<Grants>,
    found: Vec<Found>,
    /// `[plugins.<name>]` of config.toml, as JSON.
    settings: HashMap<String, Value>,
    pub(crate) running: HashMap<String, Running>,
    backoff: HashMap<String, Backoff>,
    /// Command ids registered for plugins, to take away on reload.
    registered: Vec<String>,
    /// Tool sources set for plugins (`plugin:<name>`), to take away on reload.
    tool_sources: Vec<String>,
    /// The MCP servers of config.toml.
    mcp: Vec<Manifest>,
    /// The keys of those reached over HTTP, by name.
    mcp_keys: HashMap<String, Key>,
    /// Why `[mcp]` of config.toml was not read.
    mcp_problem: Option<String>,
    /// The MCP server `mcp test` is trying, and its tools or what went wrong.
    testing: Option<(String, Receiver<McpTools>)>,
    /// Drive operations handled on the client in all workspaces.
    quark: Vec<QuarkRequest>,
    /// Plugins' requests made with the agent's tools, by their chat id.
    pub(crate) waiting: HashMap<u64, crate::plugin_requests::Waiting>,
    /// The last of those chat ids, from [`crate::plugin_requests::PLUGIN_CHAT`].
    pub(crate) next_chat: u64,
    /// The workspace plugins were last told of (`event/workspace`).
    announced: Option<Value>,
    /// A plugin's `ui/pick` the palette shows.
    pub(crate) picking: Option<Picking>,
}

/// A plugin's `ui/pick`, waiting for the user's choice.
pub(crate) struct Picking {
    key: String,
    id: Option<Value>,
    pub(crate) title: String,
    pub(crate) items: Vec<String>,
}

impl Plugins {
    pub(crate) fn palette_values(&self, id: &str) -> Vec<String> {
        match id {
            "plugins.enable" => self
                .found
                .iter()
                .filter_map(|found| found.manifest.as_ref().ok())
                .filter(|manifest| self.standing(manifest) != Standing::Enabled)
                .map(|manifest| manifest.name.clone())
                .collect(),
            "plugins.disable" => self
                .found
                .iter()
                .filter_map(|found| found.manifest.as_ref().ok())
                .filter(|manifest| self.standing(manifest) == Standing::Enabled)
                .map(|manifest| manifest.name.clone())
                .collect(),
            "plugins.reload" => self
                .found
                .iter()
                .filter_map(|found| found.manifest.as_ref().ok())
                .map(|manifest| manifest.name.clone())
                .collect(),
            "plugins.test_mcp" => self
                .mcp
                .iter()
                .map(|manifest| manifest.name.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The plugins under `config` (its `plugins` folder), with grants and logs under `data`.
    pub fn at(config: &Path, data: &Path, config_text: &str) -> Plugins {
        let mut plugins = Plugins {
            dir: Some(config.join("plugins")),
            logs: data.join("logs").join("plugins"),
            grants: Some(Grants::load(&data.join("plugins.json"))),
            ..Plugins::default()
        };
        plugins.settings = settings_from_toml(config_text);
        match mcp_from_toml(config_text) {
            Ok((mcp, keys)) => {
                plugins.mcp = mcp;
                plugins.mcp_keys = keys;
            }
            Err(why) => plugins.mcp_problem = Some(why),
        }
        plugins.rescan();
        plugins
    }

    fn rescan(&mut self) {
        self.found = self.dir.as_deref().map(discover).unwrap_or_default();
    }

    pub(crate) fn manifest(&self, name: &str) -> Option<(&Manifest, &Path)> {
        self.found.iter().find_map(|f| match &f.manifest {
            Ok(m) if m.name == name => Some((m, f.dir.as_path())),
            _ => None,
        })
    }

    fn standing(&self, manifest: &Manifest) -> Standing {
        self.grants
            .as_ref()
            .map_or(Standing::Disabled, |g| g.standing(manifest))
    }

    /// The manifests of the plugins that may run.
    fn enabled(&self) -> Vec<Manifest> {
        self.found
            .iter()
            .filter_map(|f| f.manifest.as_ref().ok())
            .filter(|m| self.standing(m) == Standing::Enabled)
            .cloned()
            .collect()
    }

    /// The log of the plugin or MCP server running as `key`.
    fn log_path(&self, key: &str) -> PathBuf {
        let file = match key.strip_prefix("mcp:") {
            Some(name) => format!("mcp-{name}"),
            None => key.to_string(),
        };
        self.logs.join(format!("{file}.log"))
    }

    /// Stops what runs as `key`. Returns the agent's tool calls it had not answered.
    fn stop(&mut self, key: &str) -> Vec<(u64, String)> {
        let Some(running) = self.running.remove(key) else {
            return Vec::new();
        };
        let open = open_tool_calls(&running);
        running.plugin.stop(STOP_GRACE);
        open
    }

    /// Stops every plugin and MCP server (robotou is quitting).
    pub fn stop_all(&mut self) {
        self.quark.clear();
        let keys: Vec<String> = self.running.keys().cloned().collect();
        for key in keys {
            self.stop(&key);
        }
    }
}

/// The agent's tool calls a plugin has not answered, asked or still queued.
fn open_tool_calls(running: &Running) -> Vec<(u64, String)> {
    let asked = running.asked.values().filter_map(|a| match a {
        Asked::Tool { chat_id, call_id } => Some((*chat_id, call_id.clone())),
        _ => None,
    });
    let queued = running.queued.iter().filter_map(|q| match q {
        Queued::Tool {
            chat_id, call_id, ..
        } => Some((*chat_id, call_id.clone())),
        Queued::Command(..) | Queued::Event(..) => None,
    });
    asked.chain(queued).collect()
}

/// The key of the MCP server `name` reached over HTTP, as a provider's: `api_key_env`, else
/// `api_key_file`, else `api_key_command`. Read when a request needs it, not here.
fn mcp_server_key(name: &str, entry: &toml::Table) -> Result<Option<Key>, String> {
    use robotou_agent::credential::{expand_home, KeyCommand, KeySource};
    let text = |key: &str| match entry.get(key) {
        None => Ok(None),
        Some(value) => match value.as_str().map(str::trim) {
            Some(text) if !text.is_empty() => Ok(Some(text.to_string())),
            _ => Err(format!("[mcp.{name}] {key} must be a text")),
        },
    };
    let variable = text("api_key_env")?;
    let source = match (text("api_key_file")?, entry.get("api_key_command")) {
        (Some(file), _) => Some(KeySource::File(expand_home(&file))),
        (None, Some(command)) => {
            let words: Option<Vec<String>> = command.as_array().and_then(|words| {
                let word = |w: &toml::Value| w.as_str().map(str::to_string);
                words.iter().map(word).collect()
            });
            match words {
                Some(words) if words.first().is_some_and(|w| !w.is_empty()) => {
                    Some(KeySource::Command(words))
                }
                _ => return Err(format!("[mcp.{name}] api_key_command must be words")),
            }
        }
        (None, None) => None,
    };
    if variable.is_none() && source.is_none() {
        return Ok(None);
    }
    let file_or_command = source.map(|source| KeyCommand {
        provider: format!("mcp.{name}"),
        source,
    });
    Ok(Some(std::sync::Arc::new(move |refresh| {
        let set = variable.as_deref().and_then(|v| std::env::var(v).ok());
        if let Some(key) = set.filter(|key| !key.is_empty()) {
            return Ok(key);
        }
        match &file_or_command {
            Some(source) => source
                .key(refresh)
                .map(|key| key.expose().to_string())
                .map_err(|e| format!("{e:#}")),
            None => Err(format!("set {}", variable.as_deref().unwrap_or(""))),
        }
    })))
}

/// The MCP servers of config.toml that are on; the keys are given by the server's name.
fn mcp_from_toml(text: &str) -> Result<(Vec<Manifest>, HashMap<String, Key>), String> {
    let Ok(table) = text.parse::<toml::Table>() else {
        return Ok(Default::default());
    };
    let Some(mcp) = table.get("mcp") else {
        return Ok(Default::default());
    };
    let mut keys = HashMap::new();
    let mcp = mcp
        .as_table()
        .ok_or("[mcp] must hold [mcp.<name>] tables")?;
    let mut servers = Vec::new();
    for (name, entry) in mcp {
        if entry.get("enabled").and_then(toml::Value::as_bool) == Some(false) {
            continue;
        }
        let (manifest, key) = mcp_entry(name, entry)?;
        keys.extend(key.map(|key| (name.clone(), key)));
        servers.push(manifest);
    }
    Ok((servers, keys))
}

/// The MCP server `name` of a config.toml's `text`, on or off.
pub(crate) fn mcp_server(text: &str, name: &str) -> Result<(Manifest, Option<Key>), String> {
    let table = text
        .parse::<toml::Table>()
        .map_err(|_| t!("config.toml is not valid TOML"))?;
    let entry = table
        .get("mcp")
        .and_then(|mcp| mcp.get(name))
        .ok_or_else(|| t!("no MCP server named {name} in config.toml", name))?;
    mcp_entry(name, entry)
}

/// `[mcp.<name>]`: with `command = [...]` and optional `env` (a table of strings), or with `url`
/// and optionally a key.
fn mcp_entry(name: &str, entry: &toml::Value) -> Result<(Manifest, Option<Key>), String> {
    let entry = entry
        .as_table()
        .ok_or_else(|| format!("[mcp.{name}] must be a table"))?;
    let url = match entry.get("url") {
        None => None,
        Some(_) if entry.contains_key("command") => {
            return Err(format!("[mcp.{name}] has both command and url: keep one"))
        }
        Some(url) => Some(
            url.as_str()
                .ok_or_else(|| format!("[mcp.{name}] url must be a text"))?
                .trim()
                .to_string(),
        ),
    };
    let command = match &url {
        // A manifest has a command; this one's is taken away again below.
        Some(url) => toml::Value::Array(vec![url.clone().into()]),
        None => entry
            .get("command")
            .cloned()
            .unwrap_or(toml::Value::Array(Vec::new())),
    };
    let mut manifest = Manifest::parse(&format!(
        "name = {}\ncommand = {command}\n",
        toml::Value::String(name.to_string()),
    ))
    .map_err(|e| format!("[mcp.{name}]: {e:#}"))?;
    let mut key = None;
    if let Some(url) = url {
        key = mcp_server_key(name, entry)?;
        check_url(&url, key.is_some()).map_err(|e| format!("[mcp.{name}] {e}"))?;
        manifest.command.clear();
        manifest.url = Some(url);
    }
    if let Some(env) = entry.get("env") {
        let env = env
            .as_table()
            .ok_or_else(|| format!("[mcp.{name}] env must be a table"))?;
        for (key, value) in env {
            let value = value
                .as_str()
                .ok_or_else(|| format!("[mcp.{name}] env.{key} must be a string"))?;
            manifest.env.insert(key.clone(), value.to_string());
        }
    }
    Ok((manifest, key))
}

/// What robotou says to an MCP server in `initialize`.
fn mcp_hello() -> Value {
    json!({
        "protocolVersion": MCP_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "robotou", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// robotou's answer to an MCP server's request.
fn mcp_answer(method: &str) -> Result<Value, String> {
    match method {
        "ping" => Ok(json!({})),
        other => Err(format!("robotou does not offer {other}")),
    }
}

/// Adds the tools of a `tools/list` page of `server` to `defs`. Returns the next page's cursor.
fn read_tools_page(
    server: &str,
    page: &Value,
    defs: &mut Vec<robotou_agent::ToolDef>,
) -> Option<String> {
    let tools = page.get("tools").and_then(Value::as_array);
    defs.extend(tools.into_iter().flatten().filter_map(|tool| {
        robotou_agent::tools::extra_def(
            "mcp",
            server,
            tool.get("name")?.as_str()?,
            tool.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            tool.get("inputSchema").cloned().unwrap_or(Value::Null),
        )
    }));
    page.get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Asks an MCP server `method` and waits for the answer until `until`.
fn ask_mcp(
    plugin: &mut Plugin,
    method: &str,
    params: Value,
    until: Instant,
) -> Result<Value, String> {
    let asked = plugin.call(method, params).map_err(|e| format!("{e:#}"))?;
    while Instant::now() < until {
        match plugin.poll() {
            Some(Incoming::Response { id, result }) if id == asked => return result,
            Some(Incoming::Request {
                id: Some(id),
                method,
                ..
            }) => {
                let _ = plugin.respond(id, mcp_answer(&method));
            }
            Some(Incoming::Exited { code }) => {
                let code = code.map_or_else(|| "-".to_string(), |c| c.to_string());
                return Err(t!("it ended (exit code {code})", code));
            }
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    Err(t!("no answer to {method}", method))
}

/// Says hello to an MCP server just started and lists its tools, by the names it gives them.
fn try_mcp(plugin: &mut Plugin, name: &str, until: Instant) -> McpTools {
    ask_mcp(plugin, "initialize", mcp_hello(), until)?;
    plugin
        .notify("notifications/initialized", json!({}))
        .map_err(|e| format!("{e:#}"))?;
    let mut defs = Vec::new();
    let mut params = json!({});
    for _ in 0..MAX_TOOL_PAGES {
        let page = ask_mcp(plugin, "tools/list", params, until)?;
        match read_tools_page(name, &page, &mut defs) {
            Some(cursor) => params = json!({"cursor": cursor}),
            None => break,
        }
    }
    let prefix = format!("mcp__{name}__");
    Ok(defs
        .iter()
        .map(|d| d.name.strip_prefix(&prefix).unwrap_or(&d.name).to_string())
        .collect())
}

/// The text of a `tools/call` result (`{content: [{type: "text", text}], isError}`), and
/// whether it worked.
fn tool_result_text(result: &Value) -> (bool, String) {
    let ok = !result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parts: Vec<String> = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| match item.get("type").and_then(Value::as_str) {
            Some("text") => item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            Some(other) => format!("[{other} content not shown]"),
            None => item.to_string(),
        })
        .collect();
    let text = if parts.is_empty() {
        match result.get("structuredContent") {
            Some(structured) => structured.to_string(),
            None => "(no content)".to_string(),
        }
    } else {
        parts.join("\n")
    };
    (ok, text)
}

/// What a plugin asks for, as shown to the user: `run:<program>` with what it does not hold back.
fn permissions_text(permissions: &[robotou_plugin::Permission]) -> String {
    permissions
        .iter()
        .map(|p| match p {
            robotou_plugin::Permission::Run(Some(program)) => t!(
                "{permission} ({program} may start other programs)",
                permission = p.as_text(),
                program
            ),
            _ => p.as_text(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `[plugins.<name>]` tables of config.toml, as JSON.
fn settings_from_toml(text: &str) -> HashMap<String, Value> {
    let Ok(table) = text.parse::<toml::Table>() else {
        return HashMap::new();
    };
    let Some(toml::Value::Table(plugins)) = table.get("plugins") else {
        return HashMap::new();
    };
    plugins
        .iter()
        .filter_map(|(name, value)| Some((name.clone(), serde_json::to_value(value).ok()?)))
        .collect()
}

struct QuarkRequest {
    key: String,
    id: Value,
    pending: robotou_core::quark_files::Pending,
}

impl App {
    /// Finds the plugins and adds the commands of the enabled ones (at start).
    pub(crate) fn load_plugins(&mut self, plugins: Plugins) {
        self.plugins = plugins;
        self.register_plugin_commands();
        if let Some(why) = self.plugins.mcp_problem.take() {
            self.notify(t!("MCP servers not started: {why}", why));
        }
        // The user's MCP servers start with robotou: the agent needs their tools listed.
        for manifest in self.plugins.mcp.clone() {
            if let Err(err) = self.start_process(&manifest, true) {
                self.notify(t!(
                    "MCP server {name} did not start: {err}",
                    name = manifest.name,
                    err = format!("{err:#}")
                ));
            }
        }
    }

    /// What runs as `key` is gone: its requests still being made, and its open `ui/pick`, are
    /// answered to no one (a program started again would get answers it never asked for).
    fn forget_requests(&mut self, key: &str) {
        self.plugins.quark.retain(|job| job.key != key);
        self.plugins.waiting.retain(|_, w| w.key != key);
        if self.plugins.picking.as_ref().is_some_and(|p| p.key == key) {
            self.plugins.picking = None;
            if matches!(self.mode, crate::modes::Mode::Palette(_)) {
                self.mode = crate::modes::Mode::Normal;
            }
        }
    }

    /// Stops what runs as `key` and answers the agent's calls it held.
    fn stop_plugin(&mut self, key: &str) {
        self.forget_requests(key);
        for (chat_id, call_id) in self.plugins.stop(key) {
            self.answer_agent(
                chat_id,
                call_id,
                false,
                format!("{key} was stopped before it answered"),
            );
        }
    }

    /// The registry holds the commands of the enabled plugins, and no others.
    fn register_plugin_commands(&mut self) {
        for id in std::mem::take(&mut self.plugins.registered) {
            self.registry.remove(&id);
        }
        for manifest in self.plugins.enabled() {
            for command in &manifest.commands {
                let id = manifest.command_id(&command.id);
                let mut spec =
                    CommandSpec::new(&id, &format!("{}: {}", manifest.name, command.title));
                let slash = format!("{} {}", manifest.name, command.id);
                // A plugin named like robotou's own commands does not take their names.
                if self.registry.find_slash(&slash).is_none() {
                    spec = spec.slash(&slash);
                }
                if let Some(args) = &command.args {
                    spec = spec.args(args);
                }
                self.registry.register(spec);
                self.plugins.registered.push(id);
            }
        }
        // The agent's tools of the enabled plugins.
        for source in std::mem::take(&mut self.plugins.tool_sources) {
            robotou_agent::tools::set_extra(&source, Vec::new());
        }
        for manifest in self.plugins.enabled() {
            let defs: Vec<_> = manifest
                .tools
                .iter()
                .filter_map(|tool| {
                    robotou_agent::tools::extra_def(
                        "plugin",
                        &manifest.name,
                        &tool.name,
                        &tool.description,
                        tool.schema_json(),
                    )
                })
                .collect();
            if !defs.is_empty() {
                let source = format!("plugin:{}", manifest.name);
                robotou_agent::tools::set_extra(&source, defs);
                self.plugins.tool_sources.push(source);
            }
        }
    }

    /// `plugin.<plugin>.<command>` and `plugins.*`.
    pub(crate) fn run_plugin_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        match id {
            "plugins.builtin" => {
                self.mode = crate::modes::Mode::Context(crate::context_menu::ContextMenu {
                    at: (2, 2),
                    question: Some(t!("Built-in plugins")),
                    items: Self::builtin_plugin_items(),
                    ..Default::default()
                });
                Ok(())
            }
            "plugins.list" => {
                self.plugins.rescan();
                let text = self.plugins_list_text();
                self.show_in_editor(
                    "editor.open_scratch",
                    vec![t!("plugins"), "md".into(), text],
                );
                Ok(())
            }
            "plugins.enable" => {
                let mut args = args.to_vec();
                let confirmed = robotou_core::take_confirmed(&mut args);
                let name = args.first().context(t!("usage: plugin enable <name>"))?;
                self.enable_plugin(name, confirmed)
            }
            "plugins.disable" => {
                let name = args.first().context(t!("usage: plugin disable <name>"))?;
                let was = self
                    .plugins
                    .grants
                    .as_mut()
                    .context(t!("plugins are not loaded"))?
                    .disable(name)?;
                self.stop_plugin(name);
                self.register_plugin_commands();
                if !was {
                    bail!(t!("plugin {name} is not enabled", name));
                }
                self.notify(t!("plugin {name} disabled", name));
                Ok(())
            }
            "plugins.test_mcp" => {
                let name = args.first().context(t!("usage: mcp test <name>"))?;
                self.test_mcp(name)
            }
            "plugins.picked" => {
                let choice = args.first().context(t!("usage: plugin pick <choice>"))?;
                let picking = self
                    .plugins
                    .picking
                    .take()
                    .context(t!("no plugin is asking"))?;
                let Some(index) = picking.items.iter().position(|i| i == choice) else {
                    let choice = choice.clone();
                    self.plugins.picking = Some(picking);
                    bail!(t!("{choice} is not one of the choices", choice));
                };
                self.answer_pick(picking, json!({"choice": choice, "index": index}));
                Ok(())
            }
            "plugins.reload" => {
                let only = args.first().cloned();
                let names: Vec<String> = match &only {
                    // The plugin of that name, and the MCP server.
                    Some(name) => vec![name.clone(), mcp_key(name)],
                    // Plugins; the MCP servers keep running.
                    None => self
                        .plugins
                        .running
                        .iter()
                        .filter(|(_, r)| !r.mcp)
                        .map(|(k, _)| k.clone())
                        .collect(),
                };
                for name in &names {
                    self.stop_plugin(name);
                }
                match &only {
                    Some(name) => {
                        for key in [name.clone(), mcp_key(name)] {
                            if let Some(b) = self.plugins.backoff.get_mut(&key) {
                                b.reset();
                            }
                        }
                    }
                    None => self
                        .plugins
                        .backoff
                        .retain(|key, _| key.starts_with("mcp:")),
                }
                self.plugins.rescan();
                self.register_plugin_commands();
                self.notify(match only {
                    Some(name) => t!(
                        "plugin {name} reloaded: it starts on its next command",
                        name
                    ),
                    None => t!("plugins reloaded"),
                });
                Ok(())
            }
            _ => {
                let rest = id.strip_prefix("plugin.").unwrap_or(id);
                let (name, command) = rest
                    .split_once('.')
                    .context(t!("unknown command: {id}", id))?;
                self.run_in_plugin(name, command, args)
            }
        }
    }

    /// Enables `name` on the second ask, after saying what it asks for.
    /// Enables a plugin once the user has agreed in the confirm box (`confirmed`).
    fn enable_plugin(&mut self, name: &str, confirmed: bool) -> anyhow::Result<()> {
        self.plugins.rescan();
        let (manifest, _) = match self.plugins.manifest(name) {
            Some((m, dir)) => (m.clone(), dir.to_path_buf()),
            None => {
                let broken = self.plugins.found.iter().find_map(|f| {
                    let folder = f.dir.file_name()?.to_string_lossy().into_owned();
                    (folder == name).then(|| f.manifest.as_ref().err().cloned())?
                });
                match broken {
                    Some(why) => bail!(t!("plugin {name} cannot be used: {why}", name, why)),
                    None => bail!(t!(
                        "no plugin named {name} in {dir}",
                        name,
                        dir = self.plugins_dir_text()
                    )),
                }
            }
        };
        if self.plugins.standing(&manifest) == Standing::Enabled {
            self.notify(t!("plugin {name} is enabled already", name));
            return Ok(());
        }
        if !confirmed {
            let permissions = if manifest.permissions.is_empty() {
                t!("nothing beyond adding commands and showing text")
            } else {
                permissions_text(&manifest.permissions)
            };
            self.ask(robotou_core::Confirm {
                title: t!("Enable plugin {name}?", name),
                message: t!("It runs as you, not sandboxed."),
                items: vec![
                    t!("runs: {program}", program = manifest.command.join(" ")),
                    t!("may ask for: {permissions}", permissions),
                ],
                yes: t!("Enable"),
                command: "plugins.enable".into(),
                args: vec![name.to_string()],
            });
            return Ok(());
        }
        self.plugins
            .grants
            .as_mut()
            .context(t!("plugins are not loaded"))?
            .enable(&manifest)?;
        self.register_plugin_commands();
        self.notify(t!(
            "plugin {name} enabled: {count} command(s)",
            name,
            count = manifest.commands.len()
        ));
        Ok(())
    }

    fn plugins_dir_text(&self) -> String {
        self.plugins
            .dir
            .as_ref()
            .map_or_else(|| "-".into(), |d| d.display().to_string())
    }

    // Bundled add-ons never enter the external-plugin grants or process path.
    // Route changes through the settings form so vault and restart rules still apply.
    fn builtin_plugin_items() -> Vec<robotou_core::MenuItem> {
        crate::addons::descriptors()
            .into_iter()
            .map(|descriptor| {
                let state = if crate::addons::is_enabled(descriptor.id.as_str()) {
                    t!("enabled")
                } else {
                    t!("disabled")
                };
                robotou_core::MenuItem {
                    label: format!("{} · {state}", robotou_core::i18n::tr(descriptor.title)),
                    key: String::new(),
                    command: format!("settings.show addons.{}.enabled", descriptor.id).into(),
                }
            })
            .collect()
    }

    /// The `plugin list` page.
    fn plugins_list_text(&self) -> String {
        let mut text = format!(
            "# {}\n\n## {} · /plugin builtin\n{}\n\n## {}\n{}: `{}`\n\n",
            t!("Plugins"),
            t!("Built-in plugins"),
            Self::builtin_plugin_items()
                .iter()
                .map(|item| format!("- {}", item.label))
                .collect::<Vec<_>>()
                .join("\n"),
            t!("External plugins"),
            t!("Folder"),
            self.plugins_dir_text()
        );
        if self.plugins.found.is_empty() {
            text.push_str(&t!("No external plugins installed."));
            text.push_str("\n\n");
        }
        if !self.plugins.mcp.is_empty() {
            text.push_str(&format!("## {}\n\n", t!("MCP servers (config.toml)")));
            for m in &self.plugins.mcp {
                let state = if self.plugins.running.contains_key(&mcp_key(&m.name)) {
                    t!("running")
                } else {
                    t!("not running")
                };
                let tools = robotou_agent::tools::all()
                    .iter()
                    .filter(|d| d.name.starts_with(&format!("mcp__{}__", m.name)))
                    .count();
                text.push_str(&format!(
                    "- {}: `{}`, {state}, {}; {}: `{}`\n",
                    m.name,
                    match &m.url {
                        Some(url) => shown_url(url).to_string(),
                        None => m.command.join(" "),
                    },
                    t!("{tools} tool(s)", tools),
                    t!("log"),
                    self.plugins.log_path(&mcp_key(&m.name)).display()
                ));
            }
            text.push('\n');
        }
        for found in &self.plugins.found {
            let folder = found.dir.file_name().unwrap_or_default().to_string_lossy();
            match &found.manifest {
                Err(why) => text.push_str(&format!(
                    "## {folder}\n\n{}: {why}\n\n",
                    t!("cannot be used")
                )),
                Ok(m) => {
                    let standing = match self.plugins.standing(m) {
                        Standing::Enabled if self.plugins.running.contains_key(&m.name) => {
                            t!("enabled, running")
                        }
                        Standing::Enabled => t!("enabled"),
                        Standing::Disabled => t!("disabled: plugin enable {name}", name = m.name),
                        Standing::AsksForMore => t!(
                            "asks for other permissions now: plugin enable {name} again",
                            name = m.name
                        ),
                    };
                    text.push_str(&format!(
                        "## {}{}\n\n{}\n\n- {}\n- {}: {}\n- {}: `{}`\n",
                        m.name,
                        m.version
                            .as_deref()
                            .map(|v| format!(" {v}"))
                            .unwrap_or_default(),
                        m.description.as_deref().unwrap_or(""),
                        standing,
                        t!("asks for"),
                        if m.permissions.is_empty() {
                            "-".to_string()
                        } else {
                            permissions_text(&m.permissions)
                        },
                        t!("log"),
                        self.plugins.log_path(&m.name).display()
                    ));
                    for tool in &m.tools {
                        text.push_str(&format!(
                            "- {} `plugin__{}__{}`: {}\n",
                            t!("agent tool"),
                            m.name,
                            tool.name,
                            tool.description
                        ));
                    }
                    for c in &m.commands {
                        text.push_str(&format!(
                            "- `{} {}{}` {}\n",
                            m.name,
                            c.id,
                            c.args
                                .as_deref()
                                .map(|a| format!(" {a}"))
                                .unwrap_or_default(),
                            c.title
                        ));
                    }
                    text.push('\n');
                }
            }
        }
        text
    }

    /// Asks the plugin `name` to run its `command`, starting it first when needed.
    fn run_in_plugin(
        &mut self,
        name: &str,
        command: &str,
        args: Vec<String>,
    ) -> anyhow::Result<()> {
        let manifest = self
            .plugins
            .manifest(name)
            .map(|(m, _)| m.clone())
            .with_context(|| t!("no plugin named {name}", name))?;
        if self.plugins.standing(&manifest) != Standing::Enabled {
            bail!(t!(
                "plugin {name} is not enabled: plugin enable {name}",
                name
            ));
        }
        if !manifest.commands.iter().any(|c| c.id == command) {
            bail!(t!("plugin {name} has no command {command}", name, command));
        }
        self.start_process(&manifest, false)?;
        let running = self.plugins.running.get_mut(name).expect("started");
        if !running.ready {
            running
                .queued
                .push(Queued::Command(command.to_string(), args));
            return Ok(());
        }
        let id = running
            .plugin
            .call("command/run", json!({"id": command, "args": args}))?;
        running
            .asked
            .insert(id, Asked::Command(command.to_string()));
        Ok(())
    }

    /// Starts the plugin (or, with `mcp`, the MCP server) of `manifest` unless it runs, and
    /// sends it `initialize`.
    fn start_process(&mut self, manifest: &Manifest, mcp: bool) -> anyhow::Result<()> {
        let name = manifest.name.clone();
        let key = if mcp { mcp_key(&name) } else { name.clone() };
        if self.plugins.running.contains_key(&key) {
            return Ok(());
        }
        let what = if mcp {
            t!("MCP server {name}", name)
        } else {
            t!("plugin {name}", name)
        };
        let now = Instant::now();
        let backoff = self.plugins.backoff.entry(key.clone()).or_default();
        if backoff.given_up(now) {
            bail!(t!(
                "{what} keeps ending; see its log, then plugin reload {name}",
                what,
                name
            ));
        }
        let wait = backoff.wait(now);
        if !wait.is_zero() {
            bail!(t!(
                "{what} ended a moment ago; it can start again in {seconds} s",
                what,
                seconds = wait.as_secs().max(1)
            ));
        }
        // A plugin runs in its folder; an MCP server in the workspace, as other tools do.
        let dir = if mcp {
            self.files_root()
        } else {
            self.plugins
                .manifest(&name)
                .map(|(_, d)| d.to_path_buf())
                .context(t!("no plugin named {name}", name))?
        };
        let log = self.plugins.log_path(&key);
        let mut plugin = match &manifest.url {
            Some(url) => {
                let server_key = self.plugins.mcp_keys.get(&name).cloned();
                Plugin::connect(&name, url, server_key, &log)?
            }
            None => Plugin::start(manifest, &dir, &log)?,
        };
        let params = if mcp {
            mcp_hello()
        } else {
            let workspace = self.plugin_workspace();
            json!({
                "robotou_version": env!("CARGO_PKG_VERSION"),
                "workspace": workspace,
                "settings": self.plugins.settings.get(&name).cloned().unwrap_or(json!({})),
            })
        };
        let id = plugin.call("initialize", params)?;
        let mut asked = HashMap::new();
        asked.insert(id, Asked::Initialize);
        self.plugins.running.insert(
            key,
            Running {
                plugin,
                asked,
                queued: Vec::new(),
                ready: false,
                mcp,
            },
        );
        Ok(())
    }

    /// The workspace as plugins are told of it: `{ root, remote, windows }`.
    fn plugin_workspace(&self) -> Value {
        match &self.remote.workspace {
            Some(ws) => json!({
                "root": ws.root,
                "remote": ws.destination,
                "windows": ws.windows,
            }),
            None => json!({
                "root": self.files_root().to_string_lossy(),
                "remote": Value::Null,
                "windows": cfg!(windows),
            }),
        }
    }

    /// Tells the enabled plugins that hear `event` of it (`event/<event>`), starting those
    /// that do not run.
    pub(crate) fn plugin_event(&mut self, event: &str, params: Value) {
        if self.plugins.dir.is_none() {
            return;
        }
        let hearing: Vec<Manifest> = self
            .plugins
            .enabled()
            .into_iter()
            .filter(|m| m.events.iter().any(|e| e == event))
            .collect();
        for manifest in hearing {
            // One that keeps ending is not started again for events; its log says why.
            if self.start_process(&manifest, false).is_err() {
                continue;
            }
            let Some(running) = self.plugins.running.get_mut(&manifest.name) else {
                continue;
            };
            let method = format!("event/{event}");
            if running.ready {
                let _ = running.plugin.notify(&method, params.clone());
            } else {
                running.queued.push(Queued::Event(method, params.clone()));
            }
        }
    }

    /// `event/saved { path }`: a file of the workspace was saved in the editor.
    pub(crate) fn plugin_file_saved(&mut self, path: &Path) {
        if let Some(rel) = self.workspace_rel(path) {
            self.plugin_event("saved", json!({"path": rel}));
        }
    }

    /// `event/changed { paths }` or `{ all: true }`: the files' watch saw changes.
    pub(crate) fn plugin_files_changed(&mut self, args: &[String]) {
        if args.iter().any(|a| a == "*") {
            return self.plugin_event("changed", json!({"all": true}));
        }
        let paths: Vec<String> = args
            .iter()
            .filter_map(|a| self.workspace_rel(Path::new(a)))
            .collect();
        if !paths.is_empty() {
            self.plugin_event("changed", json!({"paths": paths}));
        }
    }

    /// `event/workspace { closed }` then `{ opened }` when the workspace is another than the
    /// one plugins were last told of. Called from `tick`.
    fn plugin_workspace_changed(&mut self) {
        let now = self.plugin_workspace();
        match self.plugins.announced.replace(now.clone()) {
            None => {}
            Some(before) if before == now => {}
            Some(before) => {
                self.plugin_event("workspace", json!({"closed": before}));
                self.plugin_event("workspace", json!({"opened": now}));
            }
        }
    }

    /// Runs the agent's tool `name` (`plugin__<plugin>__<tool>` or `mcp__<server>__<tool>`) in
    /// the plugin or server that gives it; the answer goes to the agent when it comes.
    pub(crate) fn run_external_tool(
        &mut self,
        chat_id: u64,
        call_id: String,
        name: &str,
        input: Value,
    ) {
        if let Err(err) = self.start_external_tool(chat_id, call_id.clone(), name, input) {
            self.answer_agent(chat_id, call_id, false, format!("{err:#}"));
        }
    }

    fn start_external_tool(
        &mut self,
        chat_id: u64,
        call_id: String,
        name: &str,
        input: Value,
    ) -> anyhow::Result<()> {
        let (prefix, rest) = name.split_once("__").context("not a tool of a plugin")?;
        let (source, tool) = rest.split_once("__").context("not a tool of a plugin")?;
        let (manifest, mcp) = match prefix {
            "mcp" => (
                self.plugins
                    .mcp
                    .iter()
                    .find(|m| m.name == source)
                    .cloned()
                    .with_context(|| t!("no MCP server named {name}", name = source))?,
                true,
            ),
            _ => {
                let manifest = self
                    .plugins
                    .manifest(source)
                    .map(|(m, _)| m.clone())
                    .with_context(|| t!("no plugin named {name}", name = source))?;
                if self.plugins.standing(&manifest) != Standing::Enabled {
                    bail!(t!(
                        "plugin {name} is not enabled: plugin enable {name}",
                        name = source
                    ));
                }
                (manifest, false)
            }
        };
        self.start_process(&manifest, mcp)?;
        let key = if mcp {
            mcp_key(source)
        } else {
            source.to_string()
        };
        let running = self.plugins.running.get_mut(&key).expect("started");
        if !running.ready {
            running.queued.push(Queued::Tool {
                chat_id,
                call_id,
                tool: tool.to_string(),
                input,
            });
            return Ok(());
        }
        let id = running
            .plugin
            .call("tools/call", json!({"name": tool, "arguments": input}))?;
        running.asked.insert(id, Asked::Tool { chat_id, call_id });
        Ok(())
    }

    /// `mcp test`: starts the server as config.toml on disk has it, apart from one that runs, asks
    /// for its tools and stops it; [`App::poll_mcp_test`] says what came of it.
    fn test_mcp(&mut self, name: &str) -> anyhow::Result<()> {
        if let Some((name, _)) = &self.plugins.testing {
            bail!(t!("MCP server {name} is being tested", name));
        }
        let config = self
            .plugins
            .dir
            .as_deref()
            .and_then(Path::parent)
            .context(t!("plugins are not loaded"))?
            .join("config.toml");
        let text = std::fs::read_to_string(&config)
            .with_context(|| t!("cannot read {path}", path = config.display()))?;
        let (manifest, key) = mcp_server(&text, name).map_err(anyhow::Error::msg)?;
        let dir = self.files_root();
        let log = self.plugins.log_path(&mcp_key(name));
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let started = match &manifest.url {
                Some(url) => Plugin::connect(&manifest.name, url, key, &log),
                None => Plugin::start(&manifest, &dir, &log),
            };
            let result = started
                .map_err(|e| format!("{e:#}"))
                .and_then(|mut plugin| {
                    let until = Instant::now() + MCP_TEST_FOR;
                    let tools = try_mcp(&mut plugin, &manifest.name, until);
                    plugin.stop(STOP_GRACE);
                    tools
                });
            let _ = tx.send(result);
        });
        self.plugins.testing = Some((name.to_string(), rx));
        self.notify(t!("testing MCP server {name}…", name));
        Ok(())
    }

    /// Says what `mcp test` found. True when it did.
    fn poll_mcp_test(&mut self) -> bool {
        let Some((name, rx)) = &self.plugins.testing else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(t!("the test stopped")),
        };
        let name = name.clone();
        self.plugins.testing = None;
        let log = self.plugins.log_path(&mcp_key(&name)).display().to_string();
        self.notify(match result {
            Ok(tools) => {
                let mut names = tools
                    .iter()
                    .take(MCP_TEST_NAMES)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if tools.len() > MCP_TEST_NAMES {
                    names.push_str(", …");
                }
                t!(
                    "MCP server {name} works; tools: {count} ({names})",
                    name,
                    count = tools.len(),
                    names
                )
            }
            Err(err) => t!(
                "MCP server {name} does not work: {err}; its log: {log}",
                name,
                err,
                log
            ),
        });
        true
    }

    /// Handles what the plugins sent. True when something changed.
    pub(crate) fn poll_plugins(&mut self) -> bool {
        if self.plugins.dir.is_some() {
            self.plugin_workspace_changed();
            self.pick_closed();
        }
        let mut changed = self.poll_mcp_test() | self.poll_quark_requests();
        let names: Vec<String> = self.plugins.running.keys().cloned().collect();
        for name in names {
            for _ in 0..MESSAGES_PER_TICK {
                let Some(message) = self
                    .plugins
                    .running
                    .get_mut(&name)
                    .and_then(|r| r.plugin.poll())
                else {
                    break;
                };
                changed = true;
                self.plugin_message(&name, message);
            }
        }
        changed
    }

    fn plugin_message(&mut self, name: &str, message: Incoming) {
        match message {
            Incoming::Exited { code } => {
                self.forget_requests(name);
                let open = self
                    .plugins
                    .running
                    .remove(name)
                    .map(|r| open_tool_calls(&r))
                    .unwrap_or_default();
                for (chat_id, call_id) in open {
                    self.answer_agent(
                        chat_id,
                        call_id,
                        false,
                        format!("{name} ended before it answered"),
                    );
                }
                self.plugins
                    .backoff
                    .entry(name.to_string())
                    .or_default()
                    .ended(Instant::now());
                let code = code.map_or_else(|| "-".to_string(), |c| c.to_string());
                let log = self.plugins.log_path(name).display().to_string();
                self.notify(match name.strip_prefix("mcp:") {
                    Some(server) => t!(
                        "MCP server {name} ended (exit code {code}); its log: {log}",
                        name = server,
                        code,
                        log
                    ),
                    None => t!(
                        "plugin {name} ended (exit code {code}); its log: {log}",
                        name,
                        code,
                        log
                    ),
                });
            }
            Incoming::Response { id, result } => {
                let Some(running) = self.plugins.running.get_mut(name) else {
                    return;
                };
                match running.asked.remove(&id) {
                    Some(Asked::Initialize) => match result {
                        Ok(_) => {
                            running.ready = true;
                            if running.mcp {
                                let _ = running
                                    .plugin
                                    .notify("notifications/initialized", json!({}));
                                if let Ok(id) = running.plugin.call("tools/list", json!({})) {
                                    running.asked.insert(id, first_tools_page());
                                }
                            }
                            let mut failed = Vec::new();
                            for queued in std::mem::take(&mut running.queued) {
                                match queued {
                                    Queued::Command(command, args) => {
                                        if let Ok(id) = running.plugin.call(
                                            "command/run",
                                            json!({"id": command, "args": args}),
                                        ) {
                                            running.asked.insert(id, Asked::Command(command));
                                        }
                                    }
                                    Queued::Event(method, params) => {
                                        let _ = running.plugin.notify(&method, params);
                                    }
                                    Queued::Tool {
                                        chat_id,
                                        call_id,
                                        tool,
                                        input,
                                    } => match running.plugin.call(
                                        "tools/call",
                                        json!({"name": tool, "arguments": input}),
                                    ) {
                                        Ok(id) => {
                                            running
                                                .asked
                                                .insert(id, Asked::Tool { chat_id, call_id });
                                        }
                                        Err(e) => failed.push((chat_id, call_id, format!("{e:#}"))),
                                    },
                                }
                            }
                            for (chat_id, call_id, err) in failed {
                                self.answer_agent(chat_id, call_id, false, err);
                            }
                        }
                        Err(err) => {
                            self.stop_plugin(name);
                            self.notify(t!("{name} did not start: {err}", name, err));
                        }
                    },
                    Some(Asked::ToolsList { mut defs, pages }) => {
                        let server = name.strip_prefix("mcp:").unwrap_or(name);
                        let page = result.unwrap_or(Value::Null);
                        // More to come: the list is set once it is whole.
                        if let Some(cursor) = read_tools_page(server, &page, &mut defs) {
                            let next = json!({"cursor": cursor});
                            if pages + 1 < MAX_TOOL_PAGES {
                                if let Ok(id) = running.plugin.call("tools/list", next) {
                                    let pages = pages + 1;
                                    running.asked.insert(id, Asked::ToolsList { defs, pages });
                                    return;
                                }
                            }
                        }
                        robotou_agent::tools::set_extra(name, defs);
                    }
                    Some(Asked::Tool { chat_id, call_id }) => {
                        let (ok, text) = match result {
                            Ok(result) => tool_result_text(&result),
                            Err(err) => (false, err),
                        };
                        self.answer_agent(chat_id, call_id, ok, text);
                    }
                    Some(Asked::Command(command)) => {
                        if let Err(err) = result {
                            self.notify(t!("{name} {command} failed: {err}", name, command, err));
                        }
                    }
                    None => {}
                }
            }
            Incoming::Request { id, method, .. } if name.starts_with("mcp:") => {
                // An MCP server: its list of tools changed, or it checks robotou is there.
                if method == "notifications/tools/list_changed" {
                    if let Some(running) = self.plugins.running.get_mut(name) {
                        if let Ok(asked) = running.plugin.call("tools/list", json!({})) {
                            running.asked.insert(asked, first_tools_page());
                        }
                    }
                }
                let answer = mcp_answer(&method);
                if let (Some(id), Some(running)) = (id, self.plugins.running.get_mut(name)) {
                    let _ = running.plugin.respond(id, answer);
                }
            }
            Incoming::Request { id, method, params } => {
                // `None`: answered when the request is done.
                let answer = self.plugin_request(name, id.clone(), &method, &params);
                if let (Some(id), Some(answer), Some(running)) =
                    (id, answer, self.plugins.running.get_mut(name))
                {
                    let _ = running.plugin.respond(id, answer);
                }
            }
        }
    }

    fn quark_request(
        &mut self,
        name: &str,
        id: Option<Value>,
        method: &str,
        params: &Value,
    ) -> Option<Result<Value, String>> {
        use robotou_plugin::Permission;
        let required = match method {
            "files/read" | "files/list" => Permission::QuarkRead,
            "files/write" => Permission::QuarkWrite,
            _ => return Some(Err("Unsupported quark:/ operation".into())),
        };
        if !self.plugins.manifest(name).is_some_and(|(m, _)| {
            self.plugins.standing(m) == Standing::Enabled && m.permissions.contains(&required)
        }) {
            return Some(Err(format!(
                "{method} needs the permission {} (plugin.toml)",
                required.as_text()
            )));
        }
        let Some(id) = id.filter(|v| v.is_number() || v.is_string()) else {
            return Some(Err("Quark requests require an id".into()));
        };
        if self.plugins.quark.len() >= 8
            || self
                .plugins
                .quark
                .iter()
                .any(|p| p.key == name && p.id == id)
        {
            return Some(Err("Quark request already pending or queue full".into()));
        }
        let (op, pending) = robotou_core::quark_files::Operation::new(method, params.clone());
        crate::quark::files::submit(op);
        self.plugins.quark.push(QuarkRequest {
            key: name.into(),
            id,
            pending,
        });
        None
    }

    fn poll_quark_requests(&mut self) -> bool {
        if self.plugins.quark.is_empty() {
            return false;
        }
        let enabled = crate::addons::is_enabled("quark");
        let mut changed = false;
        for i in (0..self.plugins.quark.len()).rev() {
            let result = if enabled {
                match self.plugins.quark[i].pending.rx.try_recv() {
                    Ok(result) => result,
                    Err(TryRecvError::Empty) => continue,
                    Err(_) => Err("Quark worker stopped".into()),
                }
            } else {
                Err(t!("Quark Drive is disabled."))
            };
            let job = self.plugins.quark.swap_remove(i);
            if let Some(running) = self.plugins.running.get_mut(&job.key) {
                let _ = running.plugin.respond(job.id.clone(), result);
            }
            changed = true;
        }
        changed
    }

    /// What a plugin asked robotou.
    fn plugin_request(
        &mut self,
        name: &str,
        id: Option<Value>,
        method: &str,
        params: &Value,
    ) -> Option<Result<Value, String>> {
        let field = if matches!(method, "files/list" | "files/search") {
            "dir"
        } else {
            "path"
        };
        if matches!(
            method,
            "files/read"
                | "files/write"
                | "files/list"
                | "files/search"
                | "editor/open"
                | "editor/edit"
        ) && params[field]
            .as_str()
            .is_some_and(|p| p.starts_with("quark:"))
        {
            return self.quark_request(name, id, method, params);
        }
        match method {
            "ui/notify" | "ui/show" => Some(self.plugin_ui_request(name, method, params)),
            "ui/pick" => self.plugin_pick(name, id, params),
            "editor/active" => {
                let allowed = self.plugins.manifest(name).is_some_and(|(m, _)| {
                    m.permissions
                        .contains(&robotou_plugin::Permission::ReadFiles)
                });
                Some(if allowed {
                    Ok(self.plugin_editor_active())
                } else {
                    Err("editor/active needs the permission read-files (plugin.toml)".into())
                })
            }
            _ => self.plugin_workspace_request(name, id, method, params),
        }
    }

    /// `ui/pick { title, items }`: the palette offers the items; the answer is `{ choice,
    /// index }`, or `{ choice: null }` when it is closed without one.
    fn plugin_pick(
        &mut self,
        name: &str,
        id: Option<Value>,
        params: &Value,
    ) -> Option<Result<Value, String>> {
        if self.plugins.picking.is_some() {
            return Some(Err("another ui/pick is open".into()));
        }
        let items: Vec<String> = params
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect();
        if items.is_empty() {
            return Some(Err("ui/pick needs items (strings)".into()));
        }
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Pick one")
            .to_string();
        self.plugins.picking = Some(Picking {
            key: name.to_string(),
            id,
            title,
            items,
        });
        self.open_palette(">plugin pick ");
        None
    }

    fn answer_pick(&mut self, picking: Picking, answer: Value) {
        if let (Some(id), Some(running)) = (picking.id, self.plugins.running.get_mut(&picking.key))
        {
            let _ = running.plugin.respond(id, Ok(answer));
        }
    }

    /// A pick the palette was closed on without a choice: `{ choice: null }`.
    fn pick_closed(&mut self) {
        if self.plugins.picking.is_some() && !matches!(self.mode, crate::modes::Mode::Palette(_)) {
            if let Some(picking) = self.plugins.picking.take() {
                self.answer_pick(picking, json!({"choice": null}));
            }
        }
    }

    /// `ui/notify` and `ui/show`.
    fn plugin_ui_request(
        &mut self,
        name: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, String> {
        match method {
            "ui/notify" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("ui/notify needs text")?;
                self.notify(format!("{name}: {text}"));
                Ok(Value::Null)
            }
            "ui/show" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("ui/show needs text")?;
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_string();
                let markdown = params
                    .get("markdown")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.show_in_editor(
                    "editor.open_scratch",
                    vec![
                        title,
                        if markdown { "md" } else { "" }.into(),
                        text.to_string(),
                    ],
                );
                Ok(Value::Null)
            }
            other => Err(format!("unknown method {other}")),
        }
    }
}

#[cfg(test)]
impl App {
    /// The names of the plugins running.
    pub(crate) fn plugins_running(&self) -> Vec<String> {
        self.plugins.running.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_servers_have_a_command_or_an_address() {
        let read = |text: &str| mcp_from_toml(&format!("[mcp.x]\n{text}\n"));
        let (servers, keys) = read("url = \"https://example.com/mcp\"").unwrap();
        assert_eq!(servers[0].url.as_deref(), Some("https://example.com/mcp"));
        assert!(servers[0].command.is_empty() && keys.is_empty());
        let (_, keys) = read("url = \"https://example.com\"\napi_key_env = \"X\"").unwrap();
        assert!(keys.contains_key("x"));
        let (servers, _) = read("command = [\"x\"]").unwrap();
        assert_eq!((servers[0].command.len(), &servers[0].url), (1, &None));
        for (text, why) in [
            ("", "command"),
            ("command = [\"x\"]\nurl = \"https://example.com\"", "both"),
            ("url = \"example.com\"", "https://"),
            ("url = 3", "must be a text"),
            (
                "url = \"http://example.com\"\napi_key_env = \"X\"",
                "only over https",
            ),
            (
                "url = \"https://example.com\"\napi_key_command = []",
                "words",
            ),
            (
                "url = \"https://example.com\"\napi_key_file = \"\"",
                "must be a text",
            ),
        ] {
            let err = read(text).err().unwrap_or_default();
            assert!(err.contains(why), "{text}: {err}");
        }
    }
}
