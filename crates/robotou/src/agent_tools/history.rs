//! Local user-initiated undo/redo. Never call a provider or turn a missing file into a new one.
use super::{diff, str_arg, App, PaneKind, Path, Value};
use robotou_core::{pane::AgentFileChange, t};
use robotou_editor::buffer::{read_text, OpenError};

const LIMIT: u64 = 1024 * 1024;

fn conflict() -> String {
    t!("File or editor changed · skipped")
}

impl App {
    fn clean_agent_text(&self, file: &Path) -> Result<String, String> {
        let text = read_text(file, LIMIT).map_err(|err| match err {
            OpenError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => t!("New file · kept"),
            OpenError::TooLarge => t!("Over 1 MiB · kept"),
            _ => conflict(),
        })?;
        let mut editors = self
            .panes
            .values()
            .filter(|p| p.kind() == PaneKind::Editor)
            .filter_map(|pane| pane.open_file_text(file));
        if editors.next().is_some_and(|open| open != text) {
            return Err(t!("Unsaved edits · kept"));
        }
        // Avoid a partial update across independent editor buffers.
        if editors.next().is_some() {
            return Err(t!("Multiple editors · kept"));
        }
        Ok(text)
    }

    pub(super) fn capture_agent_change(
        &self,
        root: &Path,
        name: &str,
        input: &Value,
    ) -> Option<AgentFileChange> {
        if self.remote.workspace.is_some() {
            return None;
        }
        let path = str_arg(input, "path").ok()?;
        let file = self.resolve_tool_path(root, path, true).ok()?;
        let versions = self.clean_agent_text(&file).and_then(|before| {
            let large = || t!("Over 1 MiB · kept");
            let after = if name == "write_file" {
                let text = str_arg(input, "content")?;
                if text.len() > LIMIT as usize {
                    return Err(large());
                }
                text.into()
            } else {
                let old = str_arg(input, "old_text")?;
                let new = str_arg(input, "new_text")?;
                if before.len().saturating_sub(old.len()) + new.len() > LIMIT as usize {
                    return Err(large());
                }
                before.replacen(old, new, 1).into()
            };
            Ok((before.into(), after))
        });
        if matches!(&versions, Ok((a,b)) if a == b) {
            return None;
        }
        Some(AgentFileChange {
            file,
            path: path.to_owned(),
            workspace_generation: self.workspace_generation,
            versions,
            undone: false,
        })
    }

    fn restore_agent_file(&mut self, change: &AgentFileChange) -> Result<(), String> {
        let (expected, replacement) = change.replacement().ok_or_else(conflict)?;
        if self.remote.workspace.is_some()
            || change.workspace_generation != self.workspace_generation
            || self
                .resolve_tool_path(&self.files_root(), &change.path, true)
                .as_ref()
                != Ok(&change.file)
            || std::fs::canonicalize(&change.file).ok().as_ref() != Some(&change.file)
            || self.clean_agent_text(&change.file).as_deref() != Ok(expected)
        {
            return Err(conflict());
        }
        self.write_through_editor(
            &change.file,
            replacement,
            &diff::changed_lines(expected, replacement),
        )
    }

    pub(crate) fn restore_agent_files(&mut self, chat_id: u64) {
        let Some(agent) = self.panes.get_mut(&self.docks.agent) else {
            return;
        };
        let changes = agent.take_agent_restore(chat_id);
        let mut changed = false;
        for change in changes {
            let result = self.restore_agent_file(&change);
            changed |= result.is_ok();
            if let Some(agent) = self.panes.get_mut(&self.docks.agent) {
                agent.agent_restore_result(chat_id, &change.file, result);
            }
        }
        if changed && self.ws.active_tab().docks.git {
            let _ = self.run_git_command("git.refresh", Vec::new());
        }
    }
}
