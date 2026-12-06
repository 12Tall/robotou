//! What plugins ask of the workspace (M9-4): its files, the editor and its programs, each
//! refused without the permission the plugin was enabled with; and the events plugins hear.
//!
//! The requests are made with the agent's tools, under a chat id of their own (from
//! [`PLUGIN_CHAT`] up), so they work the same in a local and a remote workspace (through the
//! host's server); their answers come back through `answer_agent`, which hands them here.
//! Paths are the workspace's, relative to its root.

use std::path::Path;

use robotou_plugin::Permission;
use serde_json::{json, Value};

use crate::agent_tools::{command_timeout, run_fallback};
use crate::app::App;

/// Chat ids from here up are plugins' requests, not the agent's.
pub(crate) const PLUGIN_CHAT: u64 = 1 << 62;

/// The shape of a request's answer.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Shape {
    /// `{ text }`.
    Text,
    /// `{ entries }`: names, directories ending in `/`.
    Entries,
    /// `{}`.
    Done,
    /// `{ ok, text }`: a program ran (or did not).
    Process,
}

/// A plugin's request being made.
pub(crate) struct Waiting {
    /// The plugin.
    pub(crate) key: String,
    /// Its request id; none for a notification.
    pub(crate) id: Option<Value>,
    pub(crate) shape: Shape,
}

/// Characters that would let a command run more than the one program `run:<program>` allows.
const SHELL_SPECIAL: &[char] = &[
    ';', '&', '|', '`', '$', '<', '>', '(', ')', '\n', '\r', '%', '^',
];

/// Whether `permissions` allow running `command`: `run` allows any; `run:<program>` this program
/// alone (its first word, with or without `.exe`), and nothing else on the line.
pub(crate) fn may_run(permissions: &[Permission], command: &str) -> bool {
    if permissions.contains(&Permission::Run(None)) {
        return true;
    }
    let program = command.split_whitespace().next().unwrap_or("");
    let program = program.strip_suffix(".exe").unwrap_or(program);
    !command.contains(SHELL_SPECIAL)
        && permissions
            .iter()
            .any(|p| matches!(p, Permission::Run(Some(allowed)) if allowed == program))
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {key}"))
}

impl App {
    /// A plugin's request of the workspace. `None` when it is answered later.
    pub(crate) fn plugin_workspace_request(
        &mut self,
        name: &str,
        id: Option<Value>,
        method: &str,
        params: &Value,
    ) -> Option<Result<Value, String>> {
        let permissions = self
            .plugins
            .manifest(name)
            .map(|(m, _)| m.permissions.clone())
            .unwrap_or_default();
        let need = |permission: Permission| -> Result<(), String> {
            if permissions.contains(&permission) {
                Ok(())
            } else {
                Err(format!(
                    "{method} needs the permission {} (plugin.toml)",
                    permission.as_text()
                ))
            }
        };
        let made = (|| -> Result<(&str, Value, Shape), String> {
            Ok(match method {
                "files/read" => {
                    need(Permission::ReadFiles)?;
                    let path = str_param(params, "path")?;
                    ("read_file", json!({"path": path, "raw": true}), Shape::Text)
                }
                "files/list" => {
                    need(Permission::ReadFiles)?;
                    let dir = params.get("dir").and_then(Value::as_str).unwrap_or(".");
                    ("list_dir", json!({"path": dir}), Shape::Entries)
                }
                "files/search" => {
                    need(Permission::ReadFiles)?;
                    let mut input = json!({"pattern": str_param(params, "pattern")?});
                    if let Some(dir) = params.get("dir").and_then(Value::as_str) {
                        input["path"] = json!(dir);
                    }
                    if let Some(max) = params.get("max").and_then(Value::as_u64) {
                        input["max_results"] = json!(max);
                    }
                    ("search_text", input, Shape::Text)
                }
                "files/write" => {
                    need(Permission::WriteFiles)?;
                    let input = json!({
                        "path": str_param(params, "path")?,
                        "content": str_param(params, "text")?,
                    });
                    ("write_file", input, Shape::Done)
                }
                "editor/edit" => {
                    need(Permission::WriteFiles)?;
                    let input = json!({
                        "path": str_param(params, "path")?,
                        "old_text": str_param(params, "old")?,
                        "new_text": str_param(params, "new")?,
                    });
                    ("edit_file", input, Shape::Done)
                }
                "editor/open" => {
                    let mut input = json!({"path": str_param(params, "path")?, "keep_focus": true});
                    if let Some(line) = params.get("line").and_then(Value::as_u64) {
                        input["line"] = json!(line);
                    }
                    ("open_in_editor", input, Shape::Done)
                }
                "process/run" => {
                    let command = str_param(params, "command")?;
                    if !may_run(&permissions, command) {
                        return Err(format!(
                            "process/run of {command:?} needs the permission run, or \
                             run:<program> for a plain command line"
                        ));
                    }
                    let mut input = json!({"command": command});
                    if let Some(secs) = params.get("timeout_secs").and_then(Value::as_u64) {
                        input["timeout_secs"] = json!(secs);
                    }
                    ("run_command", input, Shape::Process)
                }
                other => return Err(format!("unknown method {other}")),
            })
        })();
        let (tool, input, shape) = match made {
            Ok(made) => made,
            Err(e) => return Some(Err(e)),
        };
        self.plugins.next_chat += 1;
        let chat_id = PLUGIN_CHAT + self.plugins.next_chat;
        self.plugins.waiting.insert(
            chat_id,
            Waiting {
                key: name.to_string(),
                id,
                shape,
            },
        );
        let call_id = format!("{name}:{method}");
        if tool == "run_command" {
            // Out of sight, not in the terminal as the agent's commands are.
            if self.remote.workspace.is_some() {
                self.remote_command(chat_id, call_id, &input);
            } else {
                let root = self.files_root();
                let command = input["command"].as_str().unwrap_or("").to_string();
                let timeout = command_timeout(&input);
                self.spawn_job(chat_id, call_id, move || {
                    run_fallback(&root, &command, timeout)
                });
            }
        } else {
            self.run_agent_tool(chat_id, call_id, tool.to_string(), input);
        }
        None
    }

    /// The answer to a plugin's request, made with an agent tool.
    pub(crate) fn answer_plugin(&mut self, chat_id: u64, ok: bool, text: String) {
        let Some(waiting) = self.plugins.waiting.remove(&chat_id) else {
            return;
        };
        let answer = match (waiting.shape, ok) {
            (Shape::Process, _) => Ok(json!({"ok": ok, "text": text})),
            (_, false) => Err(text),
            (Shape::Text, true) => Ok(json!({"text": text})),
            (Shape::Done, true) => Ok(json!({})),
            (Shape::Entries, true) => {
                // The listing's notes, as "(empty directory)", are not names.
                let entries: Vec<&str> = text
                    .lines()
                    .filter(|l| !(l.starts_with('(') && l.ends_with(')')))
                    .collect();
                Ok(json!({"entries": entries}))
            }
        };
        if let (Some(id), Some(running)) = (waiting.id, self.plugins.running.get_mut(&waiting.key))
        {
            let _ = running.plugin.respond(id, answer);
        }
    }

    /// `editor/active`: the file of the editor last used, its cursor line and the selection.
    pub(crate) fn plugin_editor_active(&mut self) -> Value {
        let active = self
            .last_editor
            .and_then(|id| self.panes.get(&id))
            .and_then(|pane| Some((pane.active_file()?, pane.selection_text())));
        let Some(((path, line), selection)) = active else {
            return Value::Null;
        };
        match self.workspace_rel(&path) {
            Some(rel) => json!({"path": rel, "line": line, "selection": selection}),
            None => Value::Null,
        }
    }

    /// `path` relative to the workspace's root (`/` between names), if it is in it.
    pub(crate) fn workspace_rel(&mut self, path: &Path) -> Option<String> {
        if self.remote.workspace.is_some() {
            return self.copies()?.rel(path).map(|rel| rel.as_str().to_string());
        }
        let root = self.files_root();
        let rel = match path.strip_prefix(&root) {
            Ok(rel) => rel.to_path_buf(),
            // The same place spelled otherwise (a link, `\\?\` on Windows).
            Err(_) => {
                let path = path.canonicalize().ok()?;
                let root = root.canonicalize().ok()?;
                path.strip_prefix(&root).ok()?.to_path_buf()
            }
        };
        let text = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        (!text.is_empty()).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_program_allows_that_program_alone() {
        let git = [Permission::Run(Some("git".into()))];
        assert!(may_run(&git, "git status --short"));
        assert!(may_run(&git, "git.exe log -1"));
        assert!(!may_run(&git, "gitk"));
        assert!(!may_run(&git, "git status; rm -rf ~"));
        assert!(!may_run(&git, "git log $(whoami)"));
        assert!(!may_run(&git, "git log > out"));
        assert!(!may_run(&[], "git status"));
        assert!(may_run(&[Permission::Run(None)], "make && make test"));
    }
}
