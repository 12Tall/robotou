//! Plugins in the app (M9-2): found in `<config>/plugins/`, enabled with `plugin enable` (asked
//! twice, with what they ask for), their commands in the palette, on the command line as
//! `<plugin> <command>` and on keys (`plugin.<plugin>.<command>`). A plugin is started on its
//! first command and restarted after it ends, waiting longer each time it keeps ending.
//!
//! What a plugin may ask robotou in this step: `ui/notify` and `ui/show`. Files, the editor,
//! processes and events come with M9-4; they are refused until then.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use robotou_core::command::CommandSpec;
use robotou_core::t;
use robotou_plugin::{discover, Backoff, Found, Grants, Incoming, Manifest, Plugin, Standing};
use serde_json::{json, Value};

use crate::app::App;

/// How long `plugin enable` waits for the second ask.
const CONFIRM_FOR: Duration = Duration::from_secs(60);
/// How long a plugin asked to stop has before it is ended.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What robotou asked a plugin, waiting for its answer.
enum Asked {
    Initialize,
    Command(String),
}

struct Running {
    plugin: Plugin,
    asked: HashMap<u64, Asked>,
    /// Commands asked before `initialize` was answered, sent after it.
    queued: Vec<(String, Vec<String>)>,
    ready: bool,
}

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
    running: HashMap<String, Running>,
    backoff: HashMap<String, Backoff>,
    /// The plugin `plugin enable` was asked for once, and when.
    confirming: Option<(String, Instant)>,
    /// Command ids registered for plugins, to take away on reload.
    registered: Vec<String>,
}

impl Plugins {
    /// The plugins under `config` (its `plugins` folder), with grants and logs under `data`.
    pub fn at(config: &Path, data: &Path, config_text: &str) -> Plugins {
        let mut plugins = Plugins {
            dir: Some(config.join("plugins")),
            logs: data.join("logs").join("plugins"),
            grants: Some(Grants::load(&data.join("plugins.json"))),
            ..Plugins::default()
        };
        plugins.settings = settings_from_toml(config_text);
        plugins.rescan();
        plugins
    }

    fn rescan(&mut self) {
        self.found = self.dir.as_deref().map(discover).unwrap_or_default();
    }

    fn manifest(&self, name: &str) -> Option<(&Manifest, &Path)> {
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

    fn log_path(&self, name: &str) -> PathBuf {
        self.logs.join(format!("{name}.log"))
    }

    /// Stops the plugin `name` if it runs.
    fn stop(&mut self, name: &str) {
        if let Some(running) = self.running.remove(name) {
            running.plugin.stop(STOP_GRACE);
        }
    }

    /// Stops every plugin (robotou is quitting).
    pub fn stop_all(&mut self) {
        let names: Vec<String> = self.running.keys().cloned().collect();
        for name in names {
            self.stop(&name);
        }
    }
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

impl App {
    /// Finds the plugins and adds the commands of the enabled ones (at start).
    pub(crate) fn load_plugins(&mut self, plugins: Plugins) {
        self.plugins = plugins;
        self.register_plugin_commands();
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
    }

    /// `plugin.<plugin>.<command>` and `plugins.*`.
    pub(crate) fn run_plugin_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        match id {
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
                let name = args.first().context(t!("usage: plugin enable <name>"))?;
                self.enable_plugin(name)
            }
            "plugins.disable" => {
                let name = args.first().context(t!("usage: plugin disable <name>"))?;
                let was = self
                    .plugins
                    .grants
                    .as_mut()
                    .context(t!("plugins are not loaded"))?
                    .disable(name)?;
                self.plugins.stop(name);
                self.register_plugin_commands();
                if !was {
                    bail!(t!("plugin {name} is not enabled", name));
                }
                self.notify(t!("plugin {name} disabled", name));
                Ok(())
            }
            "plugins.reload" => {
                let only = args.first().cloned();
                let names: Vec<String> = match &only {
                    Some(name) => vec![name.clone()],
                    None => self.plugins.running.keys().cloned().collect(),
                };
                for name in &names {
                    self.plugins.stop(name);
                }
                match &only {
                    Some(name) => {
                        if let Some(b) = self.plugins.backoff.get_mut(name) {
                            b.reset();
                        }
                    }
                    None => self.plugins.backoff.clear(),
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
    fn enable_plugin(&mut self, name: &str) -> anyhow::Result<()> {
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
        let asked = self
            .plugins
            .confirming
            .take()
            .is_some_and(|(n, at)| n == name && at.elapsed() < CONFIRM_FOR);
        if !asked {
            let permissions = if manifest.permissions.is_empty() {
                t!("nothing beyond adding commands and showing text")
            } else {
                manifest
                    .permissions
                    .iter()
                    .map(|p| p.as_text())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            self.plugins.confirming = Some((name.to_string(), Instant::now()));
            self.notify(t!(
                "plugin enable {name} runs {program} as you (not sandboxed) and lets it ask for: {permissions}: run it again to confirm",
                name,
                program = manifest.command.join(" "),
                permissions
            ));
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

    /// The `plugin list` page.
    fn plugins_list_text(&self) -> String {
        let mut text = format!(
            "# {}\n\n{}: `{}`\n\n",
            t!("Plugins"),
            t!("Folder"),
            self.plugins_dir_text()
        );
        if self.plugins.found.is_empty() {
            text.push_str(&t!(
                "No plugins. A plugin is a folder there with a plugin.toml."
            ));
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
                            m.permissions
                                .iter()
                                .map(|p| p.as_text())
                                .collect::<Vec<_>>()
                                .join(", ")
                        },
                        t!("log"),
                        self.plugins.log_path(&m.name).display()
                    ));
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
        self.start_plugin(&manifest)?;
        let running = self.plugins.running.get_mut(name).expect("started");
        if !running.ready {
            running.queued.push((command.to_string(), args));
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

    /// Starts the plugin unless it runs, and sends it `initialize`.
    fn start_plugin(&mut self, manifest: &Manifest) -> anyhow::Result<()> {
        let name = manifest.name.clone();
        if self.plugins.running.contains_key(&name) {
            return Ok(());
        }
        let now = Instant::now();
        let backoff = self.plugins.backoff.entry(name.clone()).or_default();
        if backoff.given_up(now) {
            bail!(t!(
                "plugin {name} keeps ending; see its log, then plugin reload {name}",
                name
            ));
        }
        let wait = backoff.wait(now);
        if !wait.is_zero() {
            bail!(t!(
                "plugin {name} ended a moment ago; it can start again in {seconds} s",
                name,
                seconds = wait.as_secs().max(1)
            ));
        }
        let dir = self
            .plugins
            .manifest(&name)
            .map(|(_, d)| d.to_path_buf())
            .context(t!("no plugin named {name}", name))?;
        let mut plugin = Plugin::start(manifest, &dir, &self.plugins.log_path(&name))?;
        let workspace = match &self.remote.workspace {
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
        };
        let id = plugin.call(
            "initialize",
            json!({
                "robotou_version": env!("CARGO_PKG_VERSION"),
                "workspace": workspace,
                "settings": self.plugins.settings.get(&name).cloned().unwrap_or(json!({})),
            }),
        )?;
        let mut asked = HashMap::new();
        asked.insert(id, Asked::Initialize);
        self.plugins.running.insert(
            name,
            Running {
                plugin,
                asked,
                queued: Vec::new(),
                ready: false,
            },
        );
        Ok(())
    }

    /// Handles what the plugins sent. True when something changed.
    pub(crate) fn poll_plugins(&mut self) -> bool {
        let mut changed = false;
        let names: Vec<String> = self.plugins.running.keys().cloned().collect();
        for name in names {
            while let Some(message) = self
                .plugins
                .running
                .get_mut(&name)
                .and_then(|r| r.plugin.poll())
            {
                changed = true;
                self.plugin_message(&name, message);
            }
        }
        changed
    }

    fn plugin_message(&mut self, name: &str, message: Incoming) {
        match message {
            Incoming::Exited { code } => {
                self.plugins.running.remove(name);
                self.plugins
                    .backoff
                    .entry(name.to_string())
                    .or_default()
                    .ended(Instant::now());
                let code = code.map_or_else(|| "-".to_string(), |c| c.to_string());
                self.notify(t!(
                    "plugin {name} ended (exit code {code}); its log: {log}",
                    name,
                    code,
                    log = self.plugins.log_path(name).display()
                ));
            }
            Incoming::Response { id, result } => {
                let Some(running) = self.plugins.running.get_mut(name) else {
                    return;
                };
                match running.asked.remove(&id) {
                    Some(Asked::Initialize) => match result {
                        Ok(_) => {
                            running.ready = true;
                            for (command, args) in std::mem::take(&mut running.queued) {
                                match running
                                    .plugin
                                    .call("command/run", json!({"id": command, "args": args}))
                                {
                                    Ok(id) => {
                                        running.asked.insert(id, Asked::Command(command));
                                    }
                                    Err(e) => {
                                        let e = format!("{e:#}");
                                        self.notify(e);
                                        return;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            self.plugins.stop(name);
                            self.notify(t!("plugin {name} did not start: {err}", name, err));
                        }
                    },
                    Some(Asked::Command(command)) => {
                        if let Err(err) = result {
                            self.notify(t!("{name} {command} failed: {err}", name, command, err));
                        }
                    }
                    None => {}
                }
            }
            Incoming::Request { id, method, params } => {
                let answer = self.plugin_request(name, &method, &params);
                if let (Some(id), Some(running)) = (id, self.plugins.running.get_mut(name)) {
                    let _ = running.plugin.respond(id, answer);
                }
            }
        }
    }

    /// What a plugin asked robotou.
    fn plugin_request(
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
            "ui/pick" | "files/read" | "files/list" | "files/search" | "files/write"
            | "editor/open" | "editor/active" | "editor/edit" | "process/run" => {
                Err(format!("{method} is not available yet in this robotou"))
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
