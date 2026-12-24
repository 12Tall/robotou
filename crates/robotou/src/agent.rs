//! The agent dock in the app: sends with their `@` mentions expanded, and the `agent.*` commands
//! that run on the dock whether or not it has focus.

mod versions;
pub(crate) use versions::DraftBatch;

use anyhow::{bail, Context};
use robotou_core::t;
use robotou_core::{
    AgentDraftReference, Ctx, LspPos, PageSnapshot, PaneEvent, Severity, SqlSnapshot,
};

use crate::app::{App, DockKind, Focus};
use crate::mentions::{self, Sources};

/// The choice belongs to one workspace session. Never derive a local
/// directory from an SSH root or from the editor's copy cache.
#[derive(Default)]
pub(crate) struct CommandTarget {
    pub workspace: bool,
    pub folder: Option<std::path::PathBuf>,
    pub revision: u64,
}

impl App {
    pub(crate) fn shell_uses_workspace(&self, id: u64) -> bool {
        if self.desk.explicit_agent_target() {
            self.agent_pane().is_some_and(|p| p.remote_allowed(id))
        } else {
            self.remote.workspace.is_none() || self.agent_commands.workspace
        }
    }

    pub(crate) fn denied_remote_tool(&mut self, id: u64, call_id: &str, name: &str) -> bool {
        if id >= crate::plugin_requests::PLUGIN_CHAT {
            return false;
        }
        let remote = (self.desk.explicit_agent_target() || self.remote.workspace.is_some())
            && robotou_agent::tools::uses_workspace(name, self.shell_uses_workspace(id));
        match self.shell_pane() {
            Some(pane) => pane.call_revoked(id, call_id) || (remote && !pane.remote_allowed(id)),
            None => remote,
        }
    }
    pub(crate) fn shell_pane(&mut self) -> Option<&mut robotou_agent::AgentPane> {
        let pane = self.panes.get_mut(&self.docks.agent)?;
        (pane.as_mut() as &mut dyn std::any::Any).downcast_mut()
    }
    // The first grant may precede the first command preview. Creating the local
    // handle does not start a server or dispatch a tool.
    pub(crate) fn ensure_agent_command_link(&mut self, chat: u64) {
        if self.local_link.is_none()
            && (self.remote.workspace.is_none() || !self.shell_uses_workspace(chat))
        {
            if let Ok(exe) = std::env::current_exe() {
                self.local_link = Some(std::sync::Arc::new(robotou_remote::HostLink::local(&exe)));
            }
        }
    }

    pub(crate) fn enable_auto_approval(&mut self, id: u64, scope: [u8; 32], all_tools: bool) {
        if self.shell_scope(id).ok().map(|s| s.0) != Some(scope)
            || self.shell_pane().map(|p| p.shell_chat()) != Some(id)
        {
            self.alert(t!("Command or workspace changed. Request a fresh review."));
            return;
        }
        let mut ctx = Ctx::new();
        if let Some(p) = self.shell_pane() {
            p.set_auto_approval(Some(scope), all_tools, &mut ctx);
        }
        self.process_pane_requests(self.docks.agent, ctx.take_requests());
    }
    pub(crate) fn check_auto_approval(&mut self, id: u64, call: &str) {
        let mut ctx = Ctx::new();
        let scope = self.shell_scope(id).ok().map(|s| s.0);
        if let Some(p) = self.shell_pane() {
            p.check_auto_approval(id, call, scope, &mut ctx);
        }
        let requests = ctx.take_requests();
        if !requests.is_empty() {
            self.process_pane_requests(self.docks.agent, requests);
        }
    }
    pub(crate) fn agent_local_folder(&self) -> Option<std::path::PathBuf> {
        // Never fall back to a different target when a user-selected folder disappears.
        let path = match &self.agent_commands.folder {
            Some(path) => path.clone(),
            None => std::env::current_dir()
                .ok()
                .filter(|p| p.parent().is_some())
                .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().to_owned()))?
                .canonicalize()
                .ok()?,
        };
        if !path.is_dir()
            || path.canonicalize().ok()? != path
            || path.to_str().is_none()
            || (self.remote.workspace.is_some()
                && path.starts_with(self.files_root().canonicalize().ok()?))
        {
            return None;
        }
        Some(path)
    }
    #[cfg(test)]
    pub(crate) fn agent_needs_local_folder(&self) -> bool {
        self.needs_folder_for(self.agent_pane().map_or(0, |p| p.shell_chat()))
    }
    pub(crate) fn needs_folder_for(&self, id: u64) -> bool {
        !self.shell_uses_workspace(id) && self.agent_local_folder().is_none()
    }
    pub(crate) fn pick_agent_folder(&mut self) {
        let start = self
            .agent_local_folder()
            .map(|p| crate::workspaces::tilde(&p))
            .unwrap_or_else(|| "~".into());
        self.open_palette(&format!(
            ">agent local {}/",
            start.trim_end_matches(['/', '\\'])
        ));
    }

    fn select_agent_target(&mut self, workspace: bool, args: &[String]) -> anyhow::Result<()> {
        if !self.desk.explicit_agent_target() && self.remote.workspace.is_none() {
            self.notify(t!("Commands already run in the local workspace."));
            return Ok(());
        }
        let returning =
            self.agent_commands.workspace && args.is_empty() && self.agent_local_folder().is_some();
        if !workspace && !returning {
            let text = args.join(" ");
            if text.trim().is_empty() {
                self.pick_agent_folder();
                return Ok(());
            }
            let folder = self.local_root().join(crate::workspaces::expand(&text));
            let Some(path) = folder
                .canonicalize()
                .ok()
                .filter(|p| p.is_dir() && p.to_str().is_some())
            else {
                bail!(t!("{path} is not a folder", path = folder.display()));
            };
            if self.remote.workspace.is_some()
                && path.starts_with(self.files_root().canonicalize()?)
            {
                bail!(t!("Choose a local folder outside the SSH cache."));
            }
            self.agent_commands.folder = Some(path);
        }
        self.agent_commands.workspace = workspace;
        self.agent_commands.revision = self.agent_commands.revision.wrapping_add(1);
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&self.docks.agent) {
            pane.run_command(
                "agent.command_mode",
                &[if workspace { "workspace" } else { "local" }.into()],
                &mut ctx,
            );
        }
        self.process_pane_requests(self.docks.agent, ctx.take_requests());
        Ok(())
    }
}

/// The app's data for the mentions.
struct AppSources<'a> {
    app: &'a App,
}

impl Sources for AppSources<'_> {
    fn file(&self, path: &str) -> Result<String, String> {
        mentions::read_limited(&self.app.files_root().join(path), path)
    }

    fn selection(&self) -> Option<String> {
        let id = self.app.last_editor?;
        self.app
            .panes
            .get(&id)?
            .selection_text()
            .filter(|text| !text.is_empty())
    }

    fn problems(&self) -> String {
        let root = self.app.files_root();
        let mut lines = Vec::new();
        for (path, diagnostics) in &self.app.problems {
            let shown = path.strip_prefix(&root).unwrap_or(path).display();
            for d in diagnostics {
                let LspPos { line, col } = d.range.start;
                lines.push(format!(
                    "{shown}:{}:{}: {}: {}",
                    line + 1,
                    col + 1,
                    severity_word(d.severity),
                    d.message
                ));
            }
        }
        lines.join("\n")
    }

    fn terminal(&self) -> Option<String> {
        self.app
            .panes
            .get(&self.app.docks.terminal)?
            .recent_output(mentions::TERMINAL_LINES)
    }

    fn page(&self) -> Option<PageSnapshot> {
        self.app.panes.values().find_map(|pane| pane.page())
    }

    fn sql(&self) -> Option<SqlSnapshot> {
        self.app.panes.values().find_map(|pane| pane.sql_snapshot())
    }
}

fn severity_word(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Information => "info",
        Severity::Hint => "hint",
    }
}

impl App {
    pub(crate) fn agent_file_candidates(&mut self, selected: Option<&str>) {
        if (self.desk.explicit_agent_target() || self.remote.workspace.is_some())
            && !self.agent_pane().is_some_and(|p| p.remote_access())
        {
            return;
        }
        if let Some(path) = selected {
            if let Err((_, error)) = self.add_paths_to_agent_draft(&[self.files_root().join(path)])
            {
                self.notify(error.to_string());
            }
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(p) = self.shell_pane() {
            p.suggest_files(rx);
        }
        if let Some(ws) = &self.remote.workspace {
            let mut names = ws
                .copies
                .entries
                .keys()
                .take(5000)
                .cloned()
                .collect::<Vec<_>>();
            names.sort();
            let _ = tx.send(names);
        } else {
            let files = self.listed_files();
            std::thread::spawn(move || {
                if let Ok(paths) = files.list_files(5000) {
                    let _ = tx.send(paths.into_iter().map(|p| p.as_str().to_owned()).collect());
                }
            });
        }
    }

    pub(crate) fn process_agent_queue(&mut self, id: u64, enqueue: bool) {
        if self.agent_pane().map(|p| p.shell_chat()) != Some(id) {
            return;
        }
        self.ensure_agent_command_link(id);
        let scope = if self.desk.parked {
            None
        } else {
            self.shell_scope(id).ok().map(|s| s.0)
        };
        let Some(pane) = self.shell_pane() else {
            return;
        };
        if enqueue {
            if let Err(error) = pane.enqueue(scope) {
                self.notify(error);
            }
        } else if let Some((text, refs)) = pane.next_queued(scope) {
            self.send_to_agent(text, refs);
            if let Some(pane) = self.shell_pane() {
                pane.finish_queued();
            }
        }
    }

    /// Sends a message of the agent. Its mentions are expanded first; a mention that cannot be
    /// read is reported and nothing is sent. Otherwise the agent pane gets the expanded message.
    pub(crate) fn send_to_agent(&mut self, text: String, references: Vec<AgentDraftReference>) {
        if (self.desk.explicit_agent_target() || self.remote.workspace.is_some())
            && (!references.is_empty()
                || text.split_whitespace().any(|word| {
                    matches!(
                        word,
                        "@file" | "@selection" | "@problems" | "@terminal" | "@sql" | "@page"
                    )
                }))
            && !self.shell_pane().is_some_and(|p| p.remote_access())
        {
            self.notify(if self.desk.explicit_agent_target() {
                t!("Choose a workspace session before attaching workspace content.")
            } else {
                t!("Remote access is off. Enable it for this chat in Agent.")
            });
            return;
        }
        let mut attachments = match mentions::expand(&text, &AppSources { app: &*self }) {
            Ok(attachments) => attachments,
            Err(message) => {
                self.notify(message);
                return;
            }
        };
        for reference in &references {
            match self.agent_reference_attachment(reference) {
                Ok(attachment) => attachments.push(attachment),
                Err(message) => {
                    self.notify(message);
                    return;
                }
            }
        }
        let event = PaneEvent::AgentSendExpanded {
            display: text,
            attachments,
        };
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&self.docks.agent) {
            pane.handle_event(&event, &mut ctx);
        }
        self.process_pane_requests(self.docks.agent, ctx.take_requests());
    }

    fn checked_agent_file(&self, path: &std::path::Path) -> Result<std::path::PathBuf, String> {
        let resolve =
            |p: &std::path::Path| p.canonicalize().map_err(|_| t!("select a workspace file"));
        let root = resolve(&self.files_root())?;
        let file = resolve(path)?;
        if !file.starts_with(&root) {
            return Err(t!("select a workspace file"));
        }
        if let Some(ws) = &self.remote.workspace {
            let Some((_, relative)) = ws.copies.target(&file) else {
                return Err(t!("select a workspace file"));
            };
            if !ws.copies.entries.contains_key(relative.as_str())
                || self.remote_replace_issue(&file, false).is_some()
            {
                return Err(t!("Open and sync this SSH file before adding it."));
            }
        }
        Ok(file)
    }

    fn agent_reference_attachment(
        &self,
        reference: &AgentDraftReference,
    ) -> Result<(String, String), String> {
        let generation = match reference {
            AgentDraftReference::File {
                workspace_generation,
                ..
            }
            | AgentDraftReference::EditorSnapshot {
                workspace_generation,
                ..
            }
            | AgentDraftReference::Diff {
                workspace_generation,
                ..
            }
            | AgentDraftReference::Selection {
                workspace_generation,
                ..
            } => *workspace_generation,
        };
        if generation != self.workspace_generation {
            return Err(t!(
                "This reference belongs to another workspace. Remove it and add it again."
            ));
        }
        match reference {
            AgentDraftReference::EditorSnapshot { path, text, .. } => {
                self.checked_agent_file(&self.files_root().join(path))?;
                Ok((
                    format!("@editor {path} · {} lines", mentions::count_lines(text)),
                    text.to_string(),
                ))
            }
            AgentDraftReference::Diff { label, text, .. } => Ok((
                format!("@diff {label} · {} lines", mentions::count_lines(text)),
                text.to_string(),
            )),
            AgentDraftReference::Selection { label, text, .. } => Ok((
                format!("@selection {label} · {} lines", mentions::count_lines(text)),
                text.clone(),
            )),
            AgentDraftReference::File {
                path,
                len,
                modified,
                image,
                ..
            } => {
                let full = self.checked_agent_file(&self.files_root().join(path))?;
                let metadata = full
                    .metadata()
                    .map_err(|error| t!("cannot read {path}: {error}", path, error))?;
                let now_modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos());
                if metadata.len() != *len || now_modified != *modified {
                    return Err(t!(
                        "{path} changed since it was added. Remove it and add it again.",
                        path
                    ));
                }
                if *image {
                    let format = full
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("image")
                        .to_ascii_uppercase();
                    let dimensions = image::image_dimensions(&full)
                        .map(|(width, height)| format!("{width}×{height}"))
                        .unwrap_or_else(|_| t!("unknown dimensions"));
                    return Ok((
                        format!("@image {path} · {format} · {dimensions}"),
                        format!(
                            "Image metadata only\nPath: {path}\nFormat: {format}\nDimensions: {dimensions}\nSize: {} bytes",
                            metadata.len()
                        ),
                    ));
                }
                let body = mentions::read_limited(&full, path)?;
                Ok((
                    format!("@file {path} · {} lines", mentions::count_lines(&body)),
                    body,
                ))
            }
        }
    }

    pub(crate) fn preview_agent_reference(&mut self, reference: AgentDraftReference) {
        if let AgentDraftReference::File {
            path,
            image: true,
            len,
            modified,
            workspace_generation,
        } = &reference
        {
            if robotou_core::links::terminal_image(std::path::Path::new(path)) {
                let result = if *workspace_generation != self.workspace_generation {
                    Err(t!(
                        "This reference belongs to another workspace. Remove it and add it again."
                    ))
                } else {
                    self.checked_agent_file(&self.files_root().join(path))
                        .and_then(|file| self.preview_draft_image(file, *len, *modified))
                };
                if let Err(error) = result {
                    self.notify(error);
                }
                return;
            }
        }
        match self.agent_reference_attachment(&reference) {
            Ok((label, text)) => {
                let (title, language) = match reference {
                    AgentDraftReference::Diff { label, .. } => (format!("diff: {label}"), "diff"),
                    _ => (label, ""),
                };
                self.show_in_editor("editor.open_scratch", vec![title, language.into(), text])
            }
            Err(message) => self.notify(message),
        }
    }

    pub(crate) fn add_files_to_agent_draft(&mut self) -> anyhow::Result<()> {
        let paths = self.panes[&self.docks.files].file_selection();
        self.add_paths_to_agent_draft(&paths)
            .map_err(|(_, error)| error)
    }

    /// Validate the entire batch before touching the active chat or moving focus.
    pub(crate) fn add_paths_to_agent_draft(
        &mut self,
        paths: &[std::path::PathBuf],
    ) -> Result<(), (usize, anyhow::Error)> {
        if paths.is_empty() {
            return Err((0, anyhow::anyhow!(t!("select a file"))));
        }
        let root = self.files_root();
        let mut references = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let reference = self
                .agent_draft_file(&root, path)
                .map_err(|error| (index, error))?;
            references.push(reference);
        }
        self.choose_agent_file_versions(references)
    }

    fn agent_draft_file(
        &self,
        root: &std::path::Path,
        full: &std::path::Path,
    ) -> anyhow::Result<AgentDraftReference> {
        if let Some(ws) = &self.remote.workspace {
            if !ws
                .copies
                .rel(full)
                .is_some_and(|rel| ws.copies.entries.contains_key(rel.as_str()))
            {
                bail!(t!("Open and sync this SSH file before adding it."));
            }
        }
        let relative = full
            .strip_prefix(root)
            .map_err(|_| anyhow::anyhow!(t!("select a workspace file")))?;
        let checked = self.checked_agent_file(full).map_err(|reason| {
            if matches!(full.try_exists(), Ok(false)) {
                anyhow::anyhow!(t!(
                    "File missing. Restore it or remove it from the selection."
                ))
            } else {
                anyhow::Error::msg(reason)
            }
        })?;
        let metadata = checked.metadata()?;
        if !metadata.is_file() {
            bail!(t!("Agent references must be files, not folders."));
        }
        let path = relative
            .to_str()
            .ok_or_else(|| anyhow::anyhow!(t!("path is not UTF-8")))?
            .to_owned();
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        let image = matches!(
            full.extension()
                .and_then(|value| value.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff")
        );
        Ok(AgentDraftReference::File {
            path,
            workspace_generation: self.workspace_generation,
            len: metadata.len(),
            modified,
            image,
        })
    }

    pub(crate) fn active_diff_editor(&self) -> Option<&robotou_editor::EditorPane> {
        let id = if self.focused_id() == self.docks.agent {
            self.last_editor?
        } else {
            self.focused_id()
        };
        let pane = self.panes.get(&id)?;
        (pane.as_ref() as &dyn std::any::Any)
            .downcast_ref::<robotou_editor::EditorPane>()
            .filter(|editor| editor.is_diff_tab())
    }

    pub(crate) fn add_diff_to_agent_draft(&mut self) -> anyhow::Result<()> {
        let (label, text) = self
            .active_diff_editor()
            .ok_or_else(|| anyhow::anyhow!(t!("Open a read-only diff first.")))?
            .diff_for_agent(mentions::MAX_FILE_BYTES as usize)
            .map_err(anyhow::Error::msg)?;
        self.add_agent_references(vec![AgentDraftReference::Diff {
            label,
            text: text.into(),
            workspace_generation: self.workspace_generation,
        }])
    }

    pub(crate) fn add_selection_to_agent_draft(&mut self) -> anyhow::Result<()> {
        let id = self
            .last_editor
            .ok_or_else(|| anyhow::anyhow!(t!("select text in an editor first")))?;
        let pane = self
            .panes
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!(t!("select text in an editor first")))?;
        let text = pane
            .selection_text()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!(t!("select text in an editor first")))?;
        let label = pane
            .selection_lines()
            .and_then(|(path, start, end)| {
                path.strip_prefix(self.files_root()).ok().map(|path| {
                    if start == end {
                        format!("{}:{start}", path.display())
                    } else {
                        format!("{}:{start}-{end}", path.display())
                    }
                })
            })
            .unwrap_or_else(|| t!("editor selection"));
        self.add_agent_references(vec![AgentDraftReference::Selection {
            label,
            text,
            workspace_generation: self.workspace_generation,
        }])
    }

    fn add_agent_references(&mut self, references: Vec<AgentDraftReference>) -> anyhow::Result<()> {
        DockKind::Agent.set_visible(self.ws.active_tab_mut(), true);
        self.focus = Focus::Dock(DockKind::Agent);
        let mut ctx = Ctx::new();
        if let Some(agent) = self.panes.get_mut(&self.docks.agent) {
            agent.handle_event(&PaneEvent::AgentDraftAdd(references), &mut ctx);
        }
        self.process_pane_requests(self.docks.agent, ctx.take_requests());
        Ok(())
    }

    /// Runs an `agent.*` command on the agent dock. `ask` also shows and focuses the dock, and so
    /// do `agent new` (the new chat is where you type next) and `agent.prefill` (the browser's
    /// "send page" key).
    pub(crate) fn run_agent_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        match id {
            "agent.chats" => return self.choose_global_chat(&args),
            "agent.choose_effort" => {
                self.open_palette(">agent effort ");
                return Ok(());
            }
            "agent.permissions" | "agent.actions" | "agent.context" => {
                let name = id.trim_start_matches("agent.");
                self.open_palette(&format!(">agent {name} {}", args.join(" ")));
                return Ok(());
            }
            "agent.add_editor" => {
                let (path, _) = self
                    .last_editor
                    .and_then(|id| self.panes.get(&id)?.active_file())
                    .context(t!("select a file"))?;
                return self
                    .add_paths_to_agent_draft(&[path])
                    .map_err(|(_, error)| error);
            }
            "agent.workspace" | "agent.remote_on" if self.desk.explicit_agent_target() => {
                return self.choose_agent_session(&args.join(" "));
            }
            "agent.local" | "agent.remote_off" if self.desk.explicit_agent_target() => {
                let pane = self.shell_pane().context("Agent unavailable")?;
                if pane.remote_access() {
                    pane.bind_session(None).map_err(anyhow::Error::msg)?;
                    if args.is_empty() {
                        return Ok(());
                    }
                }
                if id == "agent.remote_off" {
                    return Ok(());
                }
                return self.select_agent_target(false, &args);
            }
            "agent.choose_model" => {
                let pane = self.shell_pane().context("Agent unavailable")?;
                if pane.chats()[pane.active_index()].is_busy() {
                    bail!(t!(
                        "Finish or stop the current task before switching models."
                    ));
                }
                if pane.model_choices().is_empty() {
                    return self.execute("settings.agent", vec![]);
                }
                self.open_palette(">agent model ");
                return Ok(());
            }
            "agent.remote_on" | "agent.remote_off" if self.remote.workspace.is_none() => {
                bail!(t!("Choose an SSH workspace first"));
            }
            "agent.auto" | "agent.full" => {
                let all = id == "agent.full";
                let chat = self.shell_pane().context("Agent unavailable")?.shell_chat();
                self.ensure_agent_command_link(chat);
                let (scope, host, folder) = self.shell_scope(chat).map_err(anyhow::Error::msg)?;
                let (title, message, yes) = if all {
                    (
                        t!("Allow all tools in this chat?"),
                        t!("Pending and future tools can write or delete files, run commands, use the network and plugins, change personal data and send mail without asking. Only this chat and target, until restart or agent manual."),
                        t!("Allow all tools"),
                    )
                } else {
                    (
                        t!("Auto-run shell commands?"),
                        t!("This chat can run pending and future commands without asking, including writes, deletion and network access. Use agent manual to stop."),
                        t!("Enable auto shell"),
                    )
                };
                self.ask_then(
                    robotou_core::Confirm {
                        title,
                        message,
                        items: vec![host, folder],
                        yes,
                        command: id.into(),
                        args: vec![],
                    },
                    crate::confirm::Then::AgentAuto(chat, scope, all),
                );
                return Ok(());
            }
            "agent.manual" => {
                if let Some(p) = self.shell_pane() {
                    p.set_auto_approval(None, false, &mut Ctx::new());
                }
                return Ok(());
            }
            "agent.local" | "agent.workspace" => {
                return self.select_agent_target(id == "agent.workspace", &args)
            }
            "agent.command_mode" => bail!(t!("unknown command: {id}", id)),
            "agent.remote_mode" => self.agent_commands = Default::default(),
            _ => {}
        }
        if id == "agent.ask" && args.is_empty() {
            bail!(t!("usage: ask <text>"));
        }
        if matches!(
            id,
            "agent.ask" | "agent.prefill" | "agent.memo_draft" | "agent.new_chat" | "agent.history"
        ) {
            DockKind::Agent.set_visible(self.ws.active_tab_mut(), true);
            self.focus = Focus::Dock(DockKind::Agent);
        }
        if id == "agent.configure" {
            let text = args.get(1).map_or("", String::as_str);
            self.show_pages = crate::agent_tools::show_pages_from_config(text);
        }
        let target = self.docks.agent;
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&target)
            .is_some_and(|pane| pane.run_command(id, &args, &mut ctx));
        self.process_pane_requests(target, ctx.take_requests());
        if !handled {
            bail!(t!("unknown command: {id}", id));
        }
        Ok(())
    }
}
