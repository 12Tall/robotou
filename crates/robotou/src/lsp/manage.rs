//! The package picker keeps a snapshot so drawing and scrolling never touch disk or SSH.
use crate::{app::App, confirm::Then, modes::Mode, ui};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use robotou_core::{t, Confirm};
use robotou_lsp::{install, CatalogState, LspManager};

#[derive(Debug)]
struct Row {
    language: String,
    state: CatalogState,
    removing: bool,
    text: String,
    search: String,
    supported: bool,
}

#[derive(Debug)]
pub(crate) struct Manager {
    target: (u64, (u64, bool)),
    host: String,
    rows: Vec<Row>,
    pub selected: usize,
    query: String,
    filtering: bool,
    checking: bool,
}

#[derive(Debug)]
pub(crate) struct Change {
    manager: Box<Manager>,
    language: String,
    remove: bool,
    reviewed: CatalogState,
}

impl Manager {
    fn valid(&self, app: &App) -> bool {
        app.lsp_target_ready()
            && self.target == (app.workspace_generation, app.lsp.install_target())
    }

    fn refresh(&mut self, lsp: &LspManager) {
        self.checking = lsp.checking_packages();
        self.rows = lsp
            .packages()
            .into_iter()
            .map(|(language, command, state)| {
                let removing = lsp.package_removing(&language);
                let status = if !lsp.enabled(&language) {
                    t!("disabled")
                } else if removing {
                    t!("removing")
                } else {
                    match state {
                        CatalogState::BuiltIn => t!("built in"),
                        CatalogState::LocalBuffer => t!("local · current file only"),
                        CatalogState::Found => "PATH".to_string(),
                        CatalogState::Missing => t!("missing"),
                        CatalogState::Installed => t!("installed"),
                        CatalogState::Installing => t!("installing"),
                        CatalogState::Unchecked => t!("not checked on host"),
                        CatalogState::Running => t!("running"),
                    }
                };
                let running = if lsp.package_running(&language) {
                    format!(" · {}", t!("running"))
                } else {
                    String::new()
                };
                let plan = lsp.package_plan(&language);
                let supported = plan.is_ok();
                let package = match plan {
                    Ok(spec) => format!("{}  {}", spec.version, spec.server),
                    Err(_)
                        if matches!(state, CatalogState::BuiltIn | CatalogState::LocalBuffer) =>
                    {
                        command.join(" ")
                    }
                    Err(reason) => {
                        format!("{}  {}", command.first().map_or("", String::as_str), reason)
                    }
                };
                let text = format!("{language:<11} {status}{running}  {package}");
                Row {
                    search: format!("{language} {package}").to_lowercase(),
                    supported,
                    language,
                    text,
                    state,
                    removing,
                }
            })
            .collect();
        self.choose(self.selected);
    }

    fn matches(&self) -> impl Iterator<Item = &Row> {
        let needle = self.query.to_lowercase();
        self.rows.iter().filter(move |row| {
            needle
                .split_whitespace()
                .all(|word| row.search.contains(word))
        })
    }

    pub fn header(&self) -> String {
        if self.filtering || !self.query.is_empty() {
            format!("{} · {}  {}", self.host, t!("filter"), self.query)
        } else if self.checking {
            format!("{} · {}", self.host, t!("Checking language servers…"))
        } else {
            format!(
                "{} · {}",
                self.host,
                t!("Pinned version · shared across projects")
            )
        }
    }

    pub fn rows(&self) -> Vec<String> {
        let rows: Vec<_> = self.matches().map(|row| row.text.clone()).collect();
        if rows.is_empty() {
            vec![t!("No matches · Esc to clear")]
        } else {
            rows
        }
    }

    pub fn choose(&mut self, index: usize) {
        self.selected = index.min(self.matches().count().saturating_sub(1));
    }

    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.filtering {
            return vec![("Enter", "choose"), ("Esc", "clear")];
        }
        let mut keys = Vec::new();
        if let Some(row) = self.matches().nth(self.selected) {
            if matches!(row.state, CatalogState::BuiltIn | CatalogState::LocalBuffer) {
                keys.push(("Enter", "Help"));
            } else if !row.removing
                && !self.checking
                && (row.supported || row.state == CatalogState::Installing)
            {
                keys.push(match row.state {
                    CatalogState::Installing => ("x", "Cancel installation"),
                    CatalogState::Installed => ("Delete", "Uninstall"),
                    _ => ("Enter", "Install or update"),
                });
            }
        }
        keys.extend([
            ("F5", "refresh"),
            ("Ctrl+F", "filter"),
            ("↑↓", "choose"),
            ("Esc", "close"),
        ]);
        keys
    }

    pub fn insert(&mut self, text: &str) {
        if self.filtering {
            self.query.extend(
                text.chars()
                    .filter(|c| !c.is_control())
                    .take(80usize.saturating_sub(self.query.chars().count())),
            );
            self.selected = 0;
        }
    }

    fn request(self: Box<Self>, app: &mut App, remove: bool) {
        let Some(row) = self.matches().nth(self.selected) else {
            app.mode = Mode::Lsp(self);
            return;
        };
        let language = row.language.clone();
        if matches!(row.state, CatalogState::BuiltIn | CatalogState::LocalBuffer) && !remove {
            app.notify(if !app.lsp.enabled(&language) {
                t!("JX is disabled in [lsp.jx].")
            } else if row.state == CatalogState::LocalBuffer {
                t!("JX completion is local. Update Robotou on the SSH host for cross-module support.")
            } else {
                t!("JX is built in. Open a .jx file and type JSON. to see suggestions.")
            });
            app.mode = Mode::Lsp(self);
            return;
        }
        let reviewed = row.state.clone();
        let result = app.lsp.package_plan(&language);
        let reason = if self.checking {
            Some(t!("Checking language servers…"))
        } else if row.removing || app.lsp.package_installing(&language) {
            Some(t!("Package operation in progress"))
        } else if remove && row.state != CatalogState::Installed {
            Some(t!("Only a verified robotou installation can be removed"))
        } else if !remove && row.state == CatalogState::Installed {
            Some(t!("Pinned version already installed"))
        } else {
            result.as_ref().err().cloned()
        };
        if let Some(reason) = reason {
            app.notify(reason);
            app.mode = Mode::Lsp(self);
            return;
        }
        let spec = result.expect("checked package plan");
        let action = if remove {
            t!("Uninstall")
        } else {
            t!("Install or update")
        };
        let confirm = Confirm {
            title: format!("{} · {} {}", action, spec.server, spec.version),
            message: t!("All projects on {host} share this package. Programs on PATH take priority and stay unchanged.",host=self.host),
            items: install::shared_languages(&spec).into_iter().map(String::from).collect(),
            yes: action, command:"lsp.manage".into(), args:vec![],
        };
        app.ask_then(
            confirm,
            Then::LspPackage(Change {
                reviewed,
                manager: self,
                language,
                remove,
            }),
        );
    }
}

impl App {
    pub(crate) fn manage_lsp(&mut self) -> anyhow::Result<()> {
        self.require_lsp_target()?;
        let mut manager = Box::new(Manager {
            target: (self.workspace_generation, self.lsp.install_target()),
            host: self.lsp_target(),
            rows: Vec::new(),
            selected: 0,
            query: String::new(),
            filtering: false,
            checking: false,
        });
        self.lsp.refresh_packages();
        manager.refresh(&self.lsp);
        if let Some((language, _)) = self.language_and_state() {
            if let Some(index) = manager.rows.iter().position(|row| row.language == language) {
                manager.choose(index);
            }
        }
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::Lsp(manager);
        Ok(())
    }

    pub(crate) fn refresh_lsp_manager(&mut self, changed: bool) -> bool {
        let Mode::Lsp(state) = &self.mode else {
            return false;
        };
        if !state.valid(self) {
            self.mode = Mode::Normal;
            self.notify(t!("Workspace changed. Run lsp manage again."));
            return true;
        }
        if changed {
            if let Mode::Lsp(state) = &mut self.mode {
                state.refresh(&self.lsp);
            }
        }
        changed
    }

    pub(crate) fn decide_lsp_package(&mut self, change: Change, approved: bool) {
        let Change {
            reviewed,
            mut manager,
            language,
            remove,
        } = change;
        if !manager.valid(self) {
            self.notify(t!("Workspace changed. Run lsp manage again."));
            return;
        }
        manager.refresh(&self.lsp);
        if approved {
            let current = manager.rows.iter().find(|r| r.language == language);
            if !current.is_some_and(|r| !r.removing && r.supported && r.state == reviewed) {
                self.notify(t!("Package status changed. Refresh and try again."));
            } else if remove {
                if let Err(error) = self.lsp.remove_package(&language) {
                    self.notify(error.to_string());
                }
            } else {
                self.lsp.install(&language);
            }
            manager.refresh(&self.lsp);
        }
        self.mode = Mode::Lsp(manager);
    }

    pub(crate) fn lsp_manager_key(&mut self, key: KeyEvent) {
        let Mode::Lsp(mut state) = std::mem::take(&mut self.mode) else {
            return;
        };
        if !state.valid(self) {
            self.notify(t!("Workspace changed. Run lsp manage again."));
            return;
        }
        let page = usize::from(ui::popup_area(self.screen).height.saturating_sub(3).max(1));
        let press = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc if state.filtering || !state.query.is_empty() => {
                state.filtering = false;
                state.query.clear();
                state.selected = 0;
            }
            KeyCode::Esc => return,
            KeyCode::Up => state.choose(state.selected.saturating_sub(1)),
            KeyCode::Down => state.choose(state.selected + 1),
            KeyCode::PageUp => state.choose(state.selected.saturating_sub(page)),
            KeyCode::PageDown => state.choose(state.selected + page),
            KeyCode::Home => state.choose(0),
            KeyCode::End => state.choose(usize::MAX),
            KeyCode::F(5) if press => {
                self.lsp.refresh_packages();
                state.refresh(&self.lsp);
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.filtering = true
            }
            KeyCode::Enter if state.filtering => state.filtering = false,
            KeyCode::Backspace if state.filtering => {
                state.query.pop();
                state.selected = 0;
            }
            KeyCode::Char(c)
                if state.filtering
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                state.insert(&c.to_string())
            }
            KeyCode::Enter | KeyCode::Delete if press && !state.filtering => {
                return state.request(self, key.code == KeyCode::Delete)
            }
            KeyCode::Char('x') if press && !state.filtering => {
                if let Some(row) = state.matches().nth(state.selected) {
                    self.lsp.cancel_install(&row.language);
                }
            }
            _ => {}
        }
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::Lsp(state);
    }
}
