//! Read-only file previews made by converters installed beside the file.

mod hosts;
pub(crate) mod inline;
mod kinds;
pub(crate) mod linked;
mod markdown;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub(crate) mod media;
mod outside;
mod pane;
mod rich;
#[cfg(feature = "desktop")]
pub(crate) use rich::is_markdown;
#[cfg(feature = "mail")]
pub(crate) use rich::mail_body;
pub(crate) use rich::RichPane;
mod tools;
mod window;
#[cfg(windows)]
pub(crate) use window::run_windows;
pub(crate) use window::Window;

use std::collections::HashMap;
use std::path::Path;

use robotou_core::t;

pub use kinds::previews_on_open;
pub use outside::OutsideJob;

/// The standalone screenshot tool uses its own isolated interpreter.
#[cfg(feature = "desktop")]
pub(crate) fn python_process(variable: &str) -> std::process::Command {
    use std::{path::PathBuf, process::Command};
    #[cfg(target_os = "linux")]
    let command = "/usr/bin/python3";
    #[cfg(windows)]
    let command = "python.exe";
    #[cfg(not(any(target_os = "linux", windows)))]
    let command = "python3";
    let command = std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| command.into());
    let mut child = Command::new(command);
    child.arg("-I");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        child.creation_flags(0x08000000);
    }
    child
}

pub const TEXT_LIMIT: usize = 8 * 1024 * 1024;
pub const FILE_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub command: Vec<String>,
    pub html: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    rules: HashMap<String, Rule>,
}

impl Settings {
    /// Reads extension tables such as `[preview.pdf] command = ["tool", "{file}"]`.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let Some(value) = table.get("preview") else {
            return Ok(Self::default());
        };
        let preview = value
            .as_table()
            .ok_or_else(|| t!("[preview] must be a table"))?;
        let mut rules = HashMap::new();
        for (extension, value) in preview {
            let extension = extension.trim_start_matches('.').to_ascii_lowercase();
            if extension.is_empty() {
                return Err(t!("[preview] has an empty extension"));
            }
            let (command, html) = match value {
                toml::Value::Array(words) => (words, false),
                toml::Value::Table(rule) => {
                    for key in rule.keys() {
                        if !matches!(key.as_str(), "command" | "html") {
                            return Err(t!(
                                "[preview.{extension}] has no setting {key} (command, html)",
                                extension,
                                key
                            ));
                        }
                    }
                    let command = rule
                        .get("command")
                        .and_then(toml::Value::as_array)
                        .ok_or_else(|| {
                            t!("[preview.{extension}] command must be a list", extension)
                        })?;
                    let html = rule
                        .get("html")
                        .map(|v| {
                            v.as_bool().ok_or_else(|| {
                                t!(
                                    "[preview.{extension}] html must be true or false",
                                    extension
                                )
                            })
                        })
                        .transpose()?
                        .unwrap_or(false);
                    (command, html)
                }
                _ => {
                    return Err(t!(
                        "[preview.{extension}] must be a command list or table",
                        extension
                    ))
                }
            };
            let command: Vec<String> = command
                .iter()
                .map(|word| {
                    word.as_str().map(str::to_string).ok_or_else(|| {
                        t!("[preview.{extension}] command must hold strings", extension)
                    })
                })
                .collect::<Result<_, _>>()?;
            if command.is_empty() || command.iter().any(String::is_empty) {
                return Err(t!(
                    "[preview.{extension}] command must not have empty words",
                    extension
                ));
            }
            if !command.iter().any(|word| word.contains("{file}")) {
                return Err(t!(
                    "[preview.{extension}] command must contain {file}",
                    extension,
                    file = "{file}"
                ));
            }
            rules.insert(extension, Rule { command, html });
        }
        Ok(Settings { rules })
    }

    fn rule(&self, path: &Path) -> Option<&Rule> {
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .and_then(|e| self.rules.get(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::PaneKind;

    #[test]
    fn preview_settings_are_checked() {
        assert!(Settings::from_toml("[preview.pdf]\ncommand=['x','{file}']\nhtml=true").is_ok());
        assert!(Settings::from_toml("[preview.pdf]\ncommand=['x']").is_err());
        assert!(Settings::from_toml("[preview.pdf]\ncommand='x'").is_err());
    }

    #[test]
    fn valid_unicode_opening_stays_in_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unicode.txt");
        std::fs::write(&path, "界".repeat(3000)).unwrap();
        let mut app = crate::app::App::new_with_root(dir.path());
        app.open_file(path);
        assert_eq!(app.focused_kind(), PaneKind::Editor);
    }

    #[test]
    fn preview_panes_are_left_out_of_saved_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.pdf");
        std::fs::write(&path, b"%PDF-1.4\n").unwrap();
        let mut app = crate::app::App::new_with_root(dir.path());
        app.open_file(path);
        assert_eq!(app.focused_kind(), PaneKind::Editor);
        assert!(app.panes[&app.focused_id()].preview_selection().is_some());
        let saved = app.capture();
        assert!(saved
            .panes
            .iter()
            .all(|pane| pane.kind != PaneKind::Preview));
        assert!(saved
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.pane_ids())
            .all(|id| saved.panes.iter().any(|pane| pane.id == id)));
    }
}
