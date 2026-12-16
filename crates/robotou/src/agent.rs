//! The agent dock in the app: sends with their `@` mentions expanded, and the `agent.*` commands
//! that run on the dock whether or not it has focus.

use anyhow::bail;
use robotou_core::t;
use robotou_core::{Ctx, LspPos, PageSnapshot, PaneEvent, Severity, SqlSnapshot};

use crate::app::{App, DockKind, Focus};
use crate::mentions::{self, Sources};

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
    /// Sends a message of the agent. Its mentions are expanded first; a mention that cannot be
    /// read is reported and nothing is sent. Otherwise the agent pane gets the expanded message.
    pub(crate) fn send_to_agent(&mut self, text: String) {
        let attachments = match mentions::expand(&text, &AppSources { app: &*self }) {
            Ok(attachments) => attachments,
            Err(message) => {
                self.notify(message);
                return;
            }
        };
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

    /// Runs an `agent.*` command on the agent dock. `ask` also shows and focuses the dock, and so
    /// do `agent new` (the new chat is where you type next) and `agent.prefill` (the browser's
    /// "send page" key).
    pub(crate) fn run_agent_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        if id == "agent.ask" && args.is_empty() {
            bail!(t!("usage: ask <text>"));
        }
        if matches!(id, "agent.ask" | "agent.prefill" | "agent.new_chat") {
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
