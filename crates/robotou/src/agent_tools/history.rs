//! User-initiated undo/redo. Never call a provider or turn a missing file into a new one.
use super::{diff, str_arg, App, PaneKind, Path, Value};
use crate::remote_file_ops::{AgentSave, AgentWait, FetchPurpose, FetchResult};
use robotou_core::{pane::AgentFileChange, t};
use robotou_editor::buffer::{read_text, OpenError};
use robotou_remote::Version;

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

    fn history_link(&self) -> Option<(u64, u64)> {
        self.remote.workspace.as_ref().map(|ws| {
            ws.host_link().map_or((0, ws.generation), |link| {
                (link.instance_id(), link.generation())
            })
        })
    }

    pub(crate) fn capture_agent_change(
        &self,
        root: &Path,
        name: &str,
        input: &Value,
    ) -> Option<AgentFileChange> {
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
            remote_link: self.history_link(),
            versions,
            undone: false,
        })
    }

    fn restore_agent_file(&mut self, change: &AgentFileChange) -> Result<(), String> {
        let (expected, replacement) = change.replacement().ok_or_else(conflict)?;
        if self.history_link() != change.remote_link
            || change.workspace_generation != self.workspace_generation
            || self
                .resolve_tool_path(&self.files_root(), &change.path, true)
                .as_ref()
                != Ok(&change.file)
            // The remote journal uses the configured cache root, even if its
            // canonical spelling differs. A different relative path still fails.
            || std::fs::canonicalize(&change.file)
                .ok()
                .map(|path| self.remote_copy_path(&path).unwrap_or(path))
                .as_ref()
                != Some(&change.file)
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

    // Lock this path with the same gate as preview reads. Validate again when
    // the fetch completes, before changing either the editor or the cache.
    fn restore_target(
        &self,
        change: &AgentFileChange,
    ) -> Option<(robotou_core::workspace_fs::RelPath, Version)> {
        let ws = self.remote.workspace.as_ref()?;
        let (rel, path) = self.remote_target(&change.path, true).ok()?;
        let entry = ws.copies.entries.get(rel.as_str())?;
        (change.workspace_generation == self.workspace_generation
            && change.remote_link == self.history_link()
            && path == change.file
            && entry.is_the_hosts()
            && ws.file_ops.pending_generation(&path).is_none())
        .then_some((rel, entry.base))
    }

    fn restore_result(&mut self, chat_id: u64, path: &Path, result: Result<(), String>) {
        if let Some(agent) = self.panes.get_mut(&self.docks.agent) {
            agent.agent_restore_result(chat_id, path, result);
        }
    }

    pub(crate) fn finish_remote_restore(
        &mut self,
        chat_id: u64,
        change: Box<AgentFileChange>,
        path: &Path,
        fetched: FetchResult,
        saved_after_start: bool,
    ) {
        let checked = (|| {
            let (_, base) = self.restore_target(&change).ok_or_else(conflict)?;
            let (expected, _) = change.replacement().ok_or_else(conflict)?;
            let data = fetched.map_err(|e| e.message)?;
            if saved_after_start
                || path != change.file
                || base != data.version
                || data.data != expected.as_bytes()
            {
                return Err(conflict());
            }
            self.restore_agent_file(&change)
        })();
        if let Err(reason) = checked {
            self.restore_result(chat_id, &change.file, Err(reason));
            return;
        }
        self.show_in_editor(
            "editor.open_remote_copy",
            vec![path.to_string_lossy().into_owned()],
        );
        self.remote_agent_file_saved(path, AgentWait::Restore { chat_id, change });
    }

    // Only a matching host acknowledgement can publish history or flip undo
    // to redo. The journal may still retain a later local save for this path.
    fn acknowledged(&self, change: &AgentFileChange, restore: bool) -> bool {
        let Some((_, version)) = self.restore_target(change) else {
            return false;
        };
        let Some((after, replacement)) = change.replacement() else {
            return !restore;
        };
        let text = if restore { replacement } else { after };
        version == Version::of(text.as_bytes(), version.mtime)
    }

    pub(crate) fn finish_agent_save(&mut self, wait: AgentWait, saved: AgentSave) {
        match wait {
            AgentWait::Tool {
                chat_id,
                call_id,
                done,
                change,
            } => {
                let (ok, answer) = match saved {
                    AgentSave::Uploaded => {
                        if let Some(change) = change.filter(|c| self.acknowledged(c, false)) {
                            if let Some(agent) = self.panes.get_mut(&self.docks.agent) {
                                agent.agent_file_changed(chat_id, *change);
                            }
                        }
                        (true, format!("{done} ({})", t!("saved on the host")))
                    }
                    AgentSave::Queued => (true, done),
                    AgentSave::Failed(message) => (false, message),
                };
                self.answer_agent(chat_id, call_id, ok, answer);
            }
            AgentWait::Restore { chat_id, change } => {
                let result =
                    if matches!(saved, AgentSave::Uploaded) && self.acknowledged(&change, true) {
                        Ok(())
                    } else {
                        Err(t!("SSH upload not confirmed · check sync status"))
                    };
                self.restore_result(chat_id, &change.file, result);
            }
        }
    }

    pub(crate) fn restore_agent_files(&mut self, chat_id: u64) {
        let Some(agent) = self.panes.get_mut(&self.docks.agent) else {
            return;
        };
        let changes = agent.take_agent_restore(chat_id);
        let mut changed = false;
        for change in changes {
            if change.remote_link.is_some() {
                let path = change.file.clone();
                let result = self.restore_target(&change).and_then(|(rel, _)| {
                    self.remote
                        .workspace
                        .as_mut()?
                        .file_ops
                        .start_fetch(rel, FetchPurpose::Restore(chat_id, Box::new(change)))
                        .ok()
                });
                if result.is_none() {
                    self.restore_result(
                        chat_id,
                        &path,
                        Err(t!("SSH file or connection changed · skipped")),
                    );
                }
                continue;
            }
            let result = self.restore_agent_file(&change);
            changed |= result.is_ok();
            self.restore_result(chat_id, &change.file, result);
        }
        if changed && self.ws.active_tab().docks.git {
            let _ = self.run_git_command("git.refresh", Vec::new());
        }
    }
}
