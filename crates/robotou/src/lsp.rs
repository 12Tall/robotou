//! Language support in the app. The language manager's replies are routed from here: diagnostics
//! go to the Problems store and to every editor, hover to the editor showing the file, and
//! locations to a jump or the Usages list. Also the jump list and `lsp`.

pub(crate) mod manage;
pub(crate) mod recommend;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{
    Ctx, Location, LocationKind, LspCallKind, LspPos, LspReply, MenuItem, PaneEvent, PaneId,
    PaneKind,
};
use robotou_lsp::ServerState;

use crate::app::{App, Focus};
use crate::panes::make_pane;

/// Most entries the jump list keeps in each direction.
const JUMP_LIMIT: usize = 100;

/// A file and a position in it.
pub type Place = (PathBuf, LspPos);

impl App {
    /// Takes every reply the language servers have sent and routes it. Returns true when there
    /// was anything to route, so that the screen gets redrawn.
    pub(crate) fn poll_lsp(&mut self) -> bool {
        let ready = self.lsp_target_ready();
        let replies = self.lsp.poll_with_install_target(ready);
        for job in self.lsp.take_jobs() {
            self.add_job(job);
        }
        let any = self.poll_recommendations() || !replies.is_empty();
        let changed = replies
            .iter()
            .any(|r| matches!(r, LspReply::Status { .. } | LspReply::Error { .. }));
        for reply in replies {
            self.route_lsp(reply);
        }
        self.refresh_lsp_manager(changed) || any
    }

    pub(crate) fn route_lsp(&mut self, reply: LspReply) {
        match reply {
            LspReply::Diagnostics {
                path,
                version,
                items,
            } => {
                if items.is_empty() {
                    self.problems.remove(&path);
                } else {
                    self.problems.insert(path.clone(), items.clone());
                }
                let event = PaneEvent::Lsp(Arc::new(LspReply::Diagnostics {
                    path,
                    version,
                    items,
                }));
                self.broadcast(&event);
            }
            LspReply::Hover { ref path, .. }
            | LspReply::Completion { ref path, .. }
            | LspReply::SignatureHelp { ref path, .. }
            | LspReply::FormatEdits { ref path, .. } => {
                if let Some(id) = self.editor_showing(path) {
                    self.deliver(id, &PaneEvent::Lsp(Arc::new(reply)));
                }
            }
            LspReply::CodeActions { .. } => {
                if let Some(id) = self.origin_editor() {
                    self.deliver(id, &PaneEvent::Lsp(Arc::new(reply)));
                }
            }
            LspReply::Triggers { .. } => self.broadcast(&PaneEvent::Lsp(Arc::new(reply))),
            LspReply::WorkspaceEdit { edits } => self.apply_workspace_edit(edits),
            LspReply::Locations { kind, items, .. } => self.on_locations(kind, items),
            LspReply::Symbols { path, items } => self.palette_symbols_arrived(path, items),
            LspReply::InstallQuestion { language, .. } if self.project_lsp_enabled() => {
                self.missing_project_server(&language);
            }
            LspReply::InstallQuestion { language, server } => {
                self.lsp_install_questions.push_back((language, server));
                self.show_next_lsp_install_question();
            }
            LspReply::Status { message } | LspReply::Error { message } => self.notify(message),
        }
    }

    fn lsp_target_ready(&self) -> bool {
        self.session_reopen.is_none() && !self.remote.opening_outstanding()
    }

    fn require_lsp_target(&self) -> anyhow::Result<()> {
        if !self.lsp_target_ready() {
            bail!(
                "{}",
                t!("Open or close the pending remote workspace before changing language servers.")
            );
        }
        Ok(())
    }

    fn lsp_target(&self) -> String {
        self.remote
            .workspace
            .as_ref()
            .map_or_else(|| t!("this computer"), |ws| ws.destination.clone())
    }

    pub(crate) fn show_next_lsp_install_question(&mut self) -> bool {
        if !matches!(self.mode, crate::modes::Mode::Normal) || !self.lsp_target_ready() {
            return false;
        }
        let Some((language, server)) = self.lsp_install_questions.pop_front() else {
            return false;
        };
        let generation = self.workspace_generation;
        let item = |label: String, answer: &str| MenuItem {
            key: String::new(),
            label,
            command: format!("lsp.install_answer {answer} {language} {generation}").into(),
        };
        let target = self.lsp_target();
        self.notify(t!(
            "{language}: one installation for all your projects on {target}.",
            language,
            target
        ));
        self.mode = crate::modes::Mode::Context(crate::context_menu::ContextMenu {
            at: (2, self.screen.height.saturating_sub(5)),
            items: vec![
                item(t!("Install"), "install"),
                item(t!("Always"), "always"),
                item(t!("Never"), "never"),
            ],
            selected: 0,
            question: Some(t!(
                "{target}: install {server} for all your projects?",
                target,
                server
            )),
            ..Default::default()
        });
        true
    }

    /// The editor that asked the servers last, if it still exists; else the code tab's editor.
    fn origin_editor(&self) -> Option<PaneId> {
        self.lsp_origin
            .filter(|id| {
                self.panes
                    .get(id)
                    .is_some_and(|p| p.kind() == PaneKind::Editor)
            })
            .or_else(|| self.editor_target())
    }

    /// Applies edits to files: a file that is not open is opened in the origin editor first, then
    /// every editor applies the edits to the buffers it holds. Nothing is saved.
    pub(crate) fn apply_workspace_edit(&mut self, edits: robotou_core::FileEdits) {
        let files: Vec<PathBuf> = edits
            .iter()
            .filter(|(_, list)| !list.is_empty())
            .map(|(path, _)| path.clone())
            .collect();
        if files.is_empty() {
            return;
        }
        if files.iter().any(|path| self.replace_writes_path(path)) {
            self.notify(t!("not applied: a file is being replaced"));
            return;
        }
        // The host's servers know copies by their own names: this is from a server here, for the
        // text before the file was opened again from the host.
        if files
            .iter()
            .any(|path| self.remote_copy_path(path).is_some_and(|own| own != *path))
        {
            self.notify(t!(
                "not applied: it was made for files open before the remote workspace"
            ));
            return;
        }
        // Edits to remote files need their copies here; never apply only part of a rename.
        let missing: Vec<String> = files
            .iter()
            .filter(|path| self.remote_copy_ready(path) == Some(false))
            .map(|path| path.display().to_string())
            .collect();
        if !missing.is_empty() {
            self.notify(format!(
                "not applied: it changes files not fetched from the host yet ({}); open them \
                 first and try again",
                missing.join(", ")
            ));
            return;
        }
        let origin = self.origin_editor();
        let count = files.len();
        let renamed = std::mem::take(&mut self.lsp_rename);
        if let Err(message) = self.apply_prepared_workspace_edit(&edits, origin) {
            self.notify(message);
            return;
        }
        if renamed {
            self.notify(t!("renamed in {count} files — Ctrl+S to save each", count));
        } else {
            self.notify(t!("edited {count} files — Ctrl+S to save each", count));
        }
    }

    /// Admits every participating editor before any pane changes, then commits the prepared edit.
    pub(crate) fn apply_prepared_workspace_edit(
        &mut self,
        edits: &robotou_core::FileEdits,
        open_missing_in: Option<PaneId>,
    ) -> Result<bool, String> {
        let missing: Vec<PathBuf> = edits
            .iter()
            .filter(|(path, list)| {
                !list.is_empty()
                    && !self
                        .panes
                        .values()
                        .any(|pane| pane.open_file_text(path).is_some())
            })
            .map(|(path, _)| path.clone())
            .collect();
        let mut prepared = Vec::new();
        for (id, pane) in &mut self.panes {
            let open_missing = if Some(*id) == open_missing_in {
                missing.as_slice()
            } else {
                &[]
            };
            if let Some(result) = pane.prepare_workspace_edit(edits, open_missing) {
                match result {
                    Ok(admission) => prepared.push((*id, admission)),
                    Err(message) => {
                        drop(prepared);
                        let dirty = self.unsaved_paths();
                        self.local_publication_gate
                            .synchronize_dirty(dirty.iter().map(PathBuf::as_path));
                        return Err(message);
                    }
                }
            }
        }
        let mut changed = false;
        let mut requests = Vec::new();
        for (id, admission) in prepared {
            let mut ctx = Ctx::new();
            if let Some(result) = self
                .panes
                .get_mut(&id)
                .and_then(|pane| pane.apply_prepared_workspace_edit(edits, admission, &mut ctx))
            {
                changed |= result?;
            }
            requests.push((id, ctx.take_requests()));
        }
        for (id, batch) in requests {
            self.process_pane_requests(id, batch);
        }
        Ok(changed)
    }

    /// Definitions: one jumps, several are listed. Usages are always listed.
    fn on_locations(&mut self, kind: LocationKind, items: Vec<Location>) {
        match kind {
            LocationKind::Definition => match items.len() {
                0 => self.notify(t!("no definition found")),
                1 => {
                    let start = items[0].range.start;
                    self.jump_to(items[0].path.clone(), start);
                }
                _ => self.show_locations(tr("Definitions"), items),
            },
            LocationKind::References => {
                if items.is_empty() {
                    self.notify(t!("no usages found"));
                } else {
                    self.show_locations(tr("Usages"), items);
                }
            }
        }
    }

    /// Sends a request to the server of its file, or says why it cannot be answered.
    pub(crate) fn request_lsp(&mut self, call: robotou_core::LspCall) {
        self.lsp_origin = self.location_pane();
        self.lsp_rename = matches!(call.kind, LspCallKind::Rename { .. });
        let auto = matches!(
            call.kind,
            LspCallKind::Completion { .. } | LspCallKind::SignatureHelp { .. }
        );
        match self.lsp_unavailable(&call.path) {
            None => self.lsp.call(call),
            // Completion and signature help are asked for while typing: no server, no message.
            Some(_) if auto => {}
            Some(why) => self.notify(why),
        }
    }

    /// Why no language server can answer about `path` now, or `None` when one can.
    pub(crate) fn lsp_unavailable(&self, path: &Path) -> Option<String> {
        let Some((language, root)) = self.lsp.key_for_path(path) else {
            return Some(t!("no language server for this file"));
        };
        if language == "jx" && !self.lsp.enabled(&language) {
            return Some(t!("JX is disabled in [lsp.jx]."));
        }
        let live = self.lsp.status().iter().any(|server| {
            server.language == language
                && server.root == root
                && matches!(server.state, ServerState::Running | ServerState::Starting)
        });
        (!live).then(|| t!("no {language} language server running", language))
    }

    /// Gives an editor that has just shown a file the diagnostics the servers last published.
    pub(crate) fn replay_diagnostics(&mut self, id: PaneId, path: &Path) {
        let Some(items) = self.problems.get(path).cloned() else {
            return;
        };
        let event = PaneEvent::Lsp(Arc::new(LspReply::Diagnostics {
            path: path.to_path_buf(),
            version: None,
            items,
        }));
        self.deliver(id, &event);
    }

    /// Delivers one event to one pane and runs what it asks for.
    pub(crate) fn deliver(&mut self, id: PaneId, event: &PaneEvent) {
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&id) {
            pane.handle_event(event, &mut ctx);
        }
        self.process_pane_requests(id, ctx.take_requests());
    }

    /// The pane that should show a hover for `path`: the editor with that file's cursor, first
    /// the focused one, then the others.
    fn editor_showing(&self, path: &Path) -> Option<PaneId> {
        let mut candidates: Vec<PaneId> = self.location_pane().into_iter().collect();
        let mut editors: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.kind() == PaneKind::Editor)
            .map(|(id, _)| *id)
            .collect();
        editors.sort();
        candidates.extend(editors);
        candidates.into_iter().find(|id| {
            self.panes
                .get(id)
                .and_then(|pane| pane.location())
                .is_some_and(|(p, _)| p == path)
        })
    }

    /// The editor a jump starts from: the focused editor, else the code tab's editor.
    pub(crate) fn location_pane(&self) -> Option<PaneId> {
        let focused = self.focused_id();
        if self
            .panes
            .get(&focused)
            .is_some_and(|pane| pane.kind() == PaneKind::Editor)
        {
            return Some(focused);
        }
        self.editor_target()
    }

    /// The file and cursor the jump list records for the current editor.
    fn current_place(&self) -> Option<Place> {
        let id = self.location_pane()?;
        self.panes.get(&id)?.location()
    }

    /// Opens `path` at `pos`, remembering where the jump started.
    pub(crate) fn jump_to(&mut self, path: PathBuf, pos: LspPos) {
        if let Some(here) = self.current_place() {
            self.jumps_back.push(here);
            if self.jumps_back.len() > JUMP_LIMIT {
                self.jumps_back.remove(0);
            }
            self.jumps_forward.clear();
        }
        self.open_place(&path, pos);
    }

    pub(crate) fn open_place(&mut self, path: &Path, pos: LspPos) {
        // A file of a remote workspace may have to be fetched first.
        if self.open_remote_at(path, pos.line, pos.col) {
            return;
        }
        let args = vec![
            path.to_string_lossy().into_owned(),
            pos.line.to_string(),
            pos.col.to_string(),
        ];
        self.show_in_editor("editor.open_at", args);
    }

    /// Ctrl+Alt+Left: back to the place before the last jump.
    pub(crate) fn nav_back(&mut self) {
        let Some(target) = self.jumps_back.pop() else {
            self.notify(t!("no earlier position"));
            return;
        };
        if let Some(here) = self.current_place() {
            self.jumps_forward.push(here);
        }
        self.open_place(&target.0, target.1);
    }

    /// Ctrl+Alt+Right: forward again after going back.
    pub(crate) fn nav_forward(&mut self) {
        let Some(target) = self.jumps_forward.pop() else {
            self.notify(t!("no later position"));
            return;
        };
        if let Some(here) = self.current_place() {
            self.jumps_back.push(here);
        }
        self.open_place(&target.0, target.1);
    }

    /// The pane of `kind` in the active tab's centre, if there is one.
    pub(crate) fn find_center_pane(&self, kind: &PaneKind) -> Option<PaneId> {
        self.ws
            .active_tab()
            .layout
            .pane_ids()
            .into_iter()
            .find(|id| self.panes.get(id).is_some_and(|pane| pane.kind() == *kind))
    }

    /// Splits the focused centre pane to the right and puts a new pane of `kind` in it.
    pub(crate) fn open_center_pane(&mut self, kind: PaneKind) -> PaneId {
        let id = self.ws.alloc_pane_id();
        let state = serde_json::json!({ "root": self.local_root().to_string_lossy() });
        self.panes.insert(id, make_pane(&kind, &state));
        let tab = self.ws.active_tab_mut();
        let target = tab.focus;
        if tab.layout.split(target, robotou_core::SplitDir::Right, id) {
            tab.focus = id;
        } else {
            self.panes.remove(&id);
            return target;
        }
        self.focus = Focus::Center;
        id
    }

    /// `problems`: shows the Problems pane, opening it when it is not there.
    pub(crate) fn open_problems(&mut self, toggle: bool) {
        let id = match self.find_center_pane(&PaneKind::Problems) {
            Some(id)
                if toggle && self.focus == Focus::Center && self.ws.active_tab().focus == id =>
            {
                self.run_command("pane.close", Vec::new());
                return;
            }
            Some(id) => id,
            None => {
                let id = self.open_center_pane(PaneKind::Problems);
                let stored: Vec<(PathBuf, Vec<robotou_core::Diagnostic>)> = self
                    .problems
                    .iter()
                    .map(|(path, items)| (path.clone(), items.clone()))
                    .collect();
                for (path, items) in stored {
                    let event = PaneEvent::Lsp(Arc::new(LspReply::Diagnostics {
                        path,
                        version: None,
                        items,
                    }));
                    self.deliver(id, &event);
                }
                id
            }
        };
        self.focus_pane(id);
    }

    /// Shows a list of locations in the Usages pane, replacing what it held.
    fn show_locations(&mut self, title: &str, items: Vec<Location>) {
        let mut disk: HashMap<PathBuf, Option<String>> = HashMap::new();
        // Without an answer from the server the other files are not asked for, each with a wait.
        let mut no_server = false;
        let mut read = |path: &Path| {
            if no_server {
                return None;
            }
            let text =
                robotou_editor::buffer::read_text(path, robotou_editor::buffer::MAX_FILE_BYTES);
            no_server = text.as_ref().is_err_and(|e| e.no_server());
            text.ok()
        };
        let with_text: Vec<(Location, String)> = items
            .into_iter()
            .map(|loc| {
                let line = loc.range.start.line;
                let text = self
                    .open_line_text(&loc.path, line)
                    .or_else(|| {
                        disk.entry(loc.path.clone())
                            .or_insert_with(|| read(&loc.path))
                            .as_deref()
                            .and_then(|text| text.lines().nth(line as usize))
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                (loc, text)
            })
            .collect();
        self.show_places(title, with_text);
    }

    /// The same for places whose lines are known.
    pub(crate) fn show_places(&mut self, title: &str, items: Vec<(Location, String)>) {
        let id = match self.find_center_pane(&PaneKind::Usages) {
            Some(id) => id,
            None => self.open_center_pane(PaneKind::Usages),
        };
        self.focus_pane(id);
        self.deliver(
            id,
            &PaneEvent::Locations {
                title: title.to_string(),
                items,
            },
        );
    }

    /// The text of a line of a file that is open in an editor.
    fn open_line_text(&self, path: &Path, line: u32) -> Option<String> {
        self.panes
            .values()
            .find_map(|pane| pane.open_text_line(path, line))
    }

    pub(crate) fn answer_lsp_install(&mut self, args: &[String]) -> anyhow::Result<()> {
        self.require_lsp_target()?;
        let answer = args.first().context(t!("missing install answer"))?;
        let language = args.get(1).context(t!("missing language"))?;
        if args.get(2).and_then(|value| value.parse().ok()) != Some(self.workspace_generation) {
            bail!("{}", t!("Workspace changed. Run lsp install again."));
        }
        let answer = match answer.as_str() {
            "install" => robotou_lsp::InstallAnswer::Install,
            "always" => {
                self.keep_lsp_install_choice(None, toml_edit::Value::from("always"))?;
                robotou_lsp::InstallAnswer::Always
            }
            "never" => {
                self.keep_lsp_install_choice(Some(language), toml_edit::Value::from(false))?;
                robotou_lsp::InstallAnswer::Never
            }
            _ => bail!("{}", t!("unknown install answer")),
        };
        self.mode = crate::modes::Mode::Normal;
        self.lsp.answer_install(language, answer);
        self.show_next_lsp_install_question();
        Ok(())
    }

    fn keep_lsp_install_choice(
        &self,
        language: Option<&str>,
        value: toml_edit::Value,
    ) -> anyhow::Result<()> {
        use crate::panes::settings::form::{Change, Seg};
        let path = match language {
            Some(language) => vec![
                Seg::Key("lsp".into()),
                Seg::Key(language.into()),
                Seg::Key("install".into()),
            ],
            None => vec![Seg::Key("lsp".into()), Seg::Key("install".into())],
        };
        let text = crate::persist::user_config_text();
        let text = crate::panes::settings::form::apply(&text, &Change::Set(path, value))?;
        let path = robotou_core::config::config_path().context(t!("no configuration folder"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        Ok(())
    }

    /// `lsp`: a read-only list, `lsp restart`, or install/uninstall for one language.
    pub(crate) fn lsp_command(&mut self, args: &[String]) -> anyhow::Result<()> {
        if args.first().is_some_and(|s| s == "manage") {
            return self.manage_lsp();
        }
        if let Some("recommend" | "scan") = args.first().map(String::as_str) {
            return self.review_recommendations(args[0] == "scan");
        }
        if args.first().map(String::as_str) == Some("install") {
            let language = args.get(1).context(t!("usage: lsp install <language>"))?;
            self.require_lsp_target()?;
            self.lsp.install(language);
            return Ok(());
        }
        if args.first().map(String::as_str) == Some("uninstall") {
            let language = args.get(1).context(t!("usage: lsp uninstall <language>"))?;
            self.require_lsp_target()?;
            self.lsp.uninstall(language)?;
            self.notify(t!("uninstalled the {language} server", language));
            return Ok(());
        }
        if args.first().map(String::as_str) == Some("cancel") {
            let language = args.get(1).context(t!("usage: lsp cancel <language>"))?;
            self.lsp.cancel_install(language);
            return Ok(());
        }
        if args.first().map(String::as_str) == Some("restart") {
            let (path, _) = self
                .current_place()
                .context(t!("no file in an editor to restart its server for"))?;
            let Some((language, root)) = self.lsp.key_for_path(&path) else {
                bail!(t!("no language server for {path}", path = path.display()));
            };
            self.lsp.restart(&language, &root);
            self.notify(t!("restarting the {language} server", language));
            return Ok(());
        }
        let text = self.lsp_status_text();
        self.show_in_editor(
            "editor.open_scratch",
            vec!["lsp".into(), String::new(), text],
        );
        Ok(())
    }

    pub(crate) fn lsp_status_text(&self) -> String {
        let mut out = format!(
            "{}\n",
            t!(
                "{target} · installations shared across your projects",
                target = self.lsp_target()
            )
        );
        if self.project_lsp_enabled() {
            out.push_str(&self.project_lsp_status());
            out.push_str("  (lsp project)\n");
        }
        out.push_str(&t!("language  command  state"));
        out.push('\n');
        for (language, command, state) in self.lsp.catalog() {
            let state = match state {
                robotou_lsp::CatalogState::Running => t!("running"),
                robotou_lsp::CatalogState::BuiltIn => t!("built in"),
                robotou_lsp::CatalogState::LocalBuffer => t!("local · current file only"),
                robotou_lsp::CatalogState::Found => t!("found on PATH"),
                robotou_lsp::CatalogState::Unchecked => t!("not checked on host"),
                robotou_lsp::CatalogState::Missing => t!("missing"),
                robotou_lsp::CatalogState::Installing => t!("installing"),
                robotou_lsp::CatalogState::Installed => t!("installed by robotou"),
            };
            let state = if self.lsp.enabled(&language) {
                state
            } else {
                t!("disabled")
            };
            out.push_str(&format!("{language}  {}  {state}\n", command.join(" ")));
        }
        for server in self.lsp.status() {
            if let ServerState::Failed(reason) = &server.state {
                out.push_str(&format!(
                    "  {} · {}: {}\n",
                    server.language,
                    server.root.display(),
                    t!("failed: {reason}", reason)
                ));
            }
            if let Some(error) = &server.last_error {
                out.push_str(&format!("  {}\n", t!("last error: {error}", error)));
            }
        }
        out
    }
}
