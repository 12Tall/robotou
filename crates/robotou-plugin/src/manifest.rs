//! `plugin.toml`: what a plugin is, how it is started, what it asks for and the commands it adds.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// A permission a plugin asks for. Each gates requests robotou answers for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    /// Read the workspace's files through robotou.
    ReadFiles,
    /// Change files and the editor's text.
    WriteFiles,
    /// Access to the signed-in drive is separate from workspace grants.
    QuarkRead,
    QuarkWrite,
    /// Run programs in the workspace through robotou: any (`None`) or this one.
    Run(Option<String>),
    /// Nothing robotou checks: a statement, shown when it is enabled.
    Network,
}

impl Permission {
    pub fn parse(text: &str) -> Result<Permission> {
        Ok(match text {
            "read-files" => Permission::ReadFiles,
            "write-files" => Permission::WriteFiles,
            "quark-read" => Permission::QuarkRead,
            "quark-write" => Permission::QuarkWrite,
            "run" => Permission::Run(None),
            "network" => Permission::Network,
            other => match other.strip_prefix("run:") {
                Some(program) if !program.is_empty() => Permission::Run(Some(program.into())),
                _ => bail!(
                    "unknown permission {other:?} (read-files, write-files, quark-read, quark-write, run, run:<program>, network)"
                ),
            },
        })
    }

    /// As written in `plugin.toml`.
    pub fn as_text(&self) -> String {
        match self {
            Permission::ReadFiles => "read-files".into(),
            Permission::WriteFiles => "write-files".into(),
            Permission::QuarkRead => "quark-read".into(),
            Permission::QuarkWrite => "quark-write".into(),
            Permission::Run(None) => "run".into(),
            Permission::Run(Some(program)) => format!("run:{program}"),
            Permission::Network => "network".into(),
        }
    }
}

/// A command a plugin adds: `plugin.<plugin>.<id>`, typed as `<plugin> <id>`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandDecl {
    pub id: String,
    pub title: String,
    /// The arguments it takes, as shown while typing it (`<path>`, `[name]`).
    #[serde(default)]
    pub args: Option<String>,
}

/// A tool a plugin gives the agent: `plugin__<plugin>__<name>`, called with `tools/call`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDecl {
    pub name: String,
    pub description: String,
    /// The JSON Schema of its input (an object); none takes no input.
    #[serde(default)]
    pub input_schema: Option<toml::Table>,
}

impl ToolDecl {
    /// [`ToolDecl::input_schema`] as JSON.
    pub fn schema_json(&self) -> serde_json::Value {
        self.input_schema
            .as_ref()
            .and_then(|t| serde_json::to_value(t).ok())
            .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    command: Vec<String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    commands: Vec<CommandDecl>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    tools: Vec<ToolDecl>,
}

/// The events a plugin can hear.
pub const EVENTS: [&str; 3] = ["saved", "changed", "workspace"];

/// A plugin's `plugin.toml`, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// The program and its arguments, run in the plugin's folder.
    pub command: Vec<String>,
    /// Sorted, without repeats.
    pub permissions: Vec<Permission>,
    pub commands: Vec<CommandDecl>,
    /// The events it hears (of [`EVENTS`]); it is started for them.
    pub events: Vec<String>,
    /// The tools it gives the agent.
    pub tools: Vec<ToolDecl>,
    /// Added to its environment (an MCP server's `env`; none for a plugin).
    pub env: std::collections::BTreeMap<String, String>,
    /// The address of an MCP server reached over HTTP, which has no `command`.
    pub url: Option<String>,
}

/// A plugin name or a command id: lowercase letters, digits and `-`, starting with a letter.
fn valid_word(word: &str) -> bool {
    word.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && word
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Manifest> {
        let raw: Raw = toml::from_str(text).context("plugin.toml")?;
        if !valid_word(&raw.name) {
            bail!(
                "name {:?}: lowercase letters, digits and -, starting with a letter",
                raw.name
            );
        }
        if raw.command.first().is_none_or(|p| p.trim().is_empty()) {
            bail!("command: the program to run, e.g. [\"python3\", \"main.py\"]");
        }
        let mut permissions = raw
            .permissions
            .iter()
            .map(|p| Permission::parse(p))
            .collect::<Result<Vec<_>>>()?;
        permissions.sort();
        permissions.dedup();
        for (i, command) in raw.commands.iter().enumerate() {
            if !valid_word(&command.id) {
                bail!(
                    "command {:?}: lowercase letters, digits and -, starting with a letter",
                    command.id
                );
            }
            if raw.commands[..i].iter().any(|c| c.id == command.id) {
                bail!("command {:?} is declared twice", command.id);
            }
        }
        for (i, tool) in raw.tools.iter().enumerate() {
            let valid = !tool.name.is_empty()
                && tool
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !valid {
                bail!("tool {:?}: letters, digits, _ and -", tool.name);
            }
            if raw.tools[..i].iter().any(|t| t.name == tool.name) {
                bail!("tool {:?} is declared twice", tool.name);
            }
        }
        if let Some(event) = raw.events.iter().find(|e| !EVENTS.contains(&e.as_str())) {
            bail!("unknown event {event:?} ({})", EVENTS.join(", "));
        }
        Ok(Manifest {
            name: raw.name,
            version: raw.version,
            description: raw.description,
            command: raw.command,
            permissions,
            commands: raw.commands,
            events: raw.events,
            tools: raw.tools,
            env: Default::default(),
            url: None,
        })
    }

    /// The id of its command `id`.
    pub fn command_id(&self, id: &str) -> String {
        format!("plugin.{}.{id}", self.name)
    }
}

/// A plugin folder found: its manifest, or why it cannot be used.
#[derive(Debug)]
pub struct Found {
    pub dir: PathBuf,
    pub manifest: Result<Manifest, String>,
}

/// The plugins in `dir` (`<config>/plugins`), by folder name. A missing folder has none.
pub fn discover(dir: &Path) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|dir| {
            let manifest = std::fs::read_to_string(dir.join("plugin.toml"))
                .map_err(|e| format!("plugin.toml: {e}"))
                .and_then(|text| Manifest::parse(&text).map_err(|e| format!("{e:#}")))
                .and_then(|m| {
                    let folder = dir.file_name().unwrap_or_default().to_string_lossy();
                    if m.name == folder {
                        Ok(m)
                    } else {
                        Err(format!(
                            "its name {:?} is not its folder's {folder:?}",
                            m.name
                        ))
                    }
                });
            Found { dir, manifest }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICKET: &str = r#"
name = "ticket"
version = "0.1.0"
description = "Open the ticket named in the branch"
command = ["python3", "ticket.py"]
permissions = ["run:git", "read-files", "network", "read-files"]
events = ["saved"]

[[commands]]
id = "open"
title = "Open the branch's ticket"

[[commands]]
id = "find"
title = "Find a ticket"
args = "<words>"

[[tools]]
name = "ticket_of_branch"
description = "The ticket the current branch names"
input_schema = { type = "object", properties = { branch = { type = "string" } } }
"#;

    #[test]
    fn a_manifest_is_read_and_checked() {
        let m = Manifest::parse(TICKET).unwrap();
        assert_eq!(m.name, "ticket");
        assert_eq!(
            m.permissions,
            [
                Permission::ReadFiles,
                Permission::Run(Some("git".into())),
                Permission::Network
            ]
        );
        assert_eq!(m.commands[1].args.as_deref(), Some("<words>"));
        assert_eq!(m.command_id("open"), "plugin.ticket.open");
        assert_eq!(
            m.tools[0].schema_json(),
            serde_json::json!({"type": "object", "properties": {"branch": {"type": "string"}}})
        );

        for (bad, why) in [
            (
                TICKET.replace("\"ticket\"\nversion", "\"Ticket\"\nversion"),
                "name",
            ),
            (
                TICKET.replace("[\"python3\", \"ticket.py\"]", "[]"),
                "command",
            ),
            (TICKET.replace("run:git", "root"), "unknown permission"),
            (TICKET.replace("\"saved\"", "\"typed\""), "unknown event"),
            (TICKET.replace("id = \"find\"", "id = \"open\""), "twice"),
            (
                TICKET.replace("ticket_of_branch", "ticket of branch"),
                "tool",
            ),
            (format!("{TICKET}\nextra = 1\n"), "plugin.toml"),
        ] {
            let err = format!("{:#}", Manifest::parse(&bad).unwrap_err());
            assert!(err.contains(why), "{why}: {err}");
        }
    }

    #[test]
    fn plugins_are_found_by_folder() {
        let dir = tempfile::tempdir().unwrap();
        let write = |folder: &str, text: &str| {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
            std::fs::write(dir.path().join(folder).join("plugin.toml"), text).unwrap();
        };
        write("ticket", TICKET);
        write("other", TICKET);
        std::fs::create_dir_all(dir.path().join("empty")).unwrap();
        let found = discover(dir.path());
        let names: Vec<_> = found
            .iter()
            .map(|f| {
                (
                    f.dir.file_name().unwrap().to_string_lossy().into_owned(),
                    f.manifest.as_ref().map(|m| m.name.clone()),
                )
            })
            .collect();
        assert_eq!(names[2], ("ticket".into(), Ok("ticket".into())));
        assert!(names[0].1.as_ref().unwrap_err().contains("plugin.toml"));
        assert!(names[1].1.as_ref().unwrap_err().contains("folder"));
        assert!(discover(&dir.path().join("missing")).is_empty());
    }
}
