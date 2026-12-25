//! A read-only inventory for the active SSH connection. Closing the popup drops
//! both the inventory and its reply channel. No local session file is involved.
use crate::{app::App, modes::Mode};
use anyhow::Context;
use ratatui::crossterm::event::{KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers as M};
use robotou_core::t;
use robotou_remote::HostLink;
use robotou_server::proto::{LiveSession, WorkspaceList, CAN_SESSION_WORKSPACES};
use std::sync::{mpsc, Arc, Weak};

#[derive(Debug)]
struct Entry {
    name: String,
    instance: String,
    line: String,
    root: Option<String>,
    clients: u32,
}

fn entries(list: WorkspaceList) -> Vec<Entry> {
    let mut rows = Vec::new();
    let mut append = |workspace: Option<&str>, live: LiveSession| {
        let other = t!("Unassigned");
        let root = workspace.unwrap_or(&other);
        let Some(instance) = live.instance.filter(|s| !s.is_empty()) else {
            return;
        };
        let s = live.session;
        if s.name.is_empty() || s.name.chars().any(char::is_control) {
            return;
        }
        let label = if s.display_name.is_empty() {
            s.name.clone()
        } else {
            format!("{} ({})", s.display_name, s.name)
        };
        let mut line = format!("{label}  ·  {root}  ·  {}  ·  {}", s.command, s.dir);
        line.retain(|c| !c.is_control());
        rows.push(Entry {
            root: workspace.map(str::to_owned),
            clients: s.clients,
            name: s.name,
            instance,
            line,
        });
    };
    for group in list.workspaces {
        for live in group.sessions {
            append(Some(&group.root), live);
        }
    }
    for live in list.unassigned {
        append(None, live);
    }
    rows
}

#[derive(Debug)]
pub(crate) struct Picker {
    link: Weak<HostLink>,
    generation: u64,
    host: String,
    query: String,
    all: Vec<Entry>,
    visible: Vec<usize>,
    pub(crate) selected: usize,
    pending: Option<mpsc::Receiver<Result<Vec<Entry>, String>>>,
    error: Option<String>,
}

impl Picker {
    fn refresh(&mut self, link: Arc<HostLink>) {
        if self.pending.is_some() {
            return;
        }
        self.all.clear();
        self.visible.clear();
        self.selected = 0;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let result = link
                .with(|client| {
                    if !client.can(CAN_SESSION_WORKSPACES) {
                        return Ok(Err(t!("Update the host server to add existing sessions.")));
                    }
                    client.workspaces().map(|list| Ok(entries(list)))
                })
                .unwrap_or_else(|err| Err(err.to_string()));
            let _ = tx.send(result);
        });
    }

    fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(rows)) => self.all = rows,
            Ok(Err(err)) => self.error = Some(err),
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.error = Some(t!("Refresh the host session list and try again."))
            }
        }
        self.pending = None;
        self.filter();
        true
    }

    fn filter(&mut self) {
        let query = self.query.to_lowercase();
        self.visible = self
            .all
            .iter()
            .enumerate()
            .filter(|(_, row)| row.line.to_lowercase().contains(&query))
            .map(|(i, _)| i)
            .collect();
        self.selected = 0;
    }

    pub(crate) fn insert(&mut self, text: &str) {
        self.query.extend(
            text.chars()
                .filter(|c| !c.is_control())
                .take(256usize.saturating_sub(self.query.chars().count())),
        );
        self.filter();
    }

    pub(crate) fn choose(&mut self, index: usize) {
        self.selected = index.min(self.visible.len().saturating_sub(1));
    }

    pub(crate) fn header(&self) -> String {
        format!("{}  /  {}", self.host, self.query)
    }

    pub(crate) fn rows(&self) -> Vec<String> {
        if self.pending.is_some() {
            return vec![t!("Listing host sessions…")];
        }
        if let Some(error) = &self.error {
            return vec![error.clone()];
        }
        if self.all.is_empty() {
            return vec![t!(
                "No live sessions. Start a terminal on the host, then press F5."
            )];
        }
        if self.visible.is_empty() {
            return vec![t!("No matches. Ctrl+U clears the filter.")];
        }
        self.visible
            .iter()
            .map(|&i| self.all[i].line.clone())
            .collect()
    }

    fn current(&self, app: &App) -> Option<Arc<HostLink>> {
        let link = app.remote.workspace.as_ref()?.host_link()?;
        (self.generation == app.workspace_generation && self.link.ptr_eq(&Arc::downgrade(&link)))
            .then_some(link)
    }
}

impl App {
    pub(super) fn add_from_host(&mut self) -> anyhow::Result<()> {
        let ws = self
            .remote
            .workspace
            .as_ref()
            .context(t!("open a remote workspace first: remote open"))?;
        let link = ws
            .host_link()
            .context(t!("no connection to the host's robotou server"))?;
        let mut picker = Picker {
            generation: self.workspace_generation,
            link: Arc::downgrade(&link),
            host: ws.key.clone(),
            query: String::new(),
            all: Vec::new(),
            visible: Vec::new(),
            selected: 0,
            pending: None,
            error: None,
        };
        picker.refresh(link);
        self.mode = Mode::HostSessions(Box::new(picker));
        Ok(())
    }

    pub(crate) fn poll_host_sessions(&mut self) -> bool {
        let Mode::HostSessions(p) = &self.mode else {
            return false;
        };
        if p.current(self).is_none() {
            self.mode = Mode::Normal;
            return true;
        }
        let Mode::HostSessions(p) = &mut self.mode else {
            return false;
        };
        if !p.poll() {
            return false;
        }
        self.overlay_scrollbar_content.changed();
        true
    }

    pub(crate) fn host_session_key(&mut self, key: KeyEvent) {
        let Mode::HostSessions(mut p) = std::mem::take(&mut self.mode) else {
            unreachable!()
        };
        let Some(link) = p.current(self) else { return };
        match key.code {
            K::Esc => return,
            K::F(5) if key.kind == KeyEventKind::Press => p.refresh(link),
            K::Up => p.choose(p.selected.saturating_sub(1)),
            K::Down => p.choose(p.selected + 1),
            K::Home => p.choose(0),
            K::End => p.choose(usize::MAX),
            K::Backspace => {
                p.query.pop();
                p.filter();
            }
            K::Char('u') if key.modifiers == M::CONTROL => {
                p.query.clear();
                p.filter();
            }
            K::Char(c) if !key.modifiers.intersects(M::CONTROL | M::ALT) => {
                p.insert(&c.to_string())
            }
            K::Enter if key.kind == KeyEventKind::Press => {
                if let Some(&i) = p.visible.get(p.selected) {
                    let row = &p.all[i];
                    let target = Attach {
                        source: Arc::downgrade(&link),
                        generation: p.generation,
                        host: p.host.clone(),
                        root: row.root.clone(),
                        name: row.name.clone(),
                        instance: row.instance.clone(),
                    };
                    if row.clients > 0 && !self.host_sessions_shown().contains_key(&row.name) {
                        self.ask_then(
                            share_question(&row.line),
                            crate::confirm::Then::AttachHost(Box::new(target)),
                        );
                    } else {
                        self.accept_host_attachment(target);
                    }
                    return;
                }
            }
            _ => {}
        }
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::HostSessions(p);
    }
}

/// Only a matching live workspace may take over an import. Never interpret
/// an unassigned shell's current directory as a workspace identity.
#[derive(Debug)]
pub(crate) struct Attach {
    source: Weak<HostLink>,
    generation: u64,
    host: String,
    root: Option<String>,
    name: String,
    instance: String,
}

impl Attach {
    fn current(&self, app: &App) -> bool {
        self.generation == app.workspace_generation
            && app
                .remote
                .workspace
                .as_ref()
                .and_then(|w| w.host_link())
                .is_some_and(|link| self.source.ptr_eq(&Arc::downgrade(&link)))
    }

    fn belongs_to(&self, app: &App) -> bool {
        app.remote
            .workspace
            .as_ref()
            .is_some_and(|w| w.key == self.host && Some(&w.root) == self.root.as_ref())
    }

    pub(crate) fn target(&self, app: &App, parked: &[App]) -> Option<u64> {
        if !self.current(app) {
            return None;
        }
        if !self.belongs_to(app) {
            if let Some(other) = parked.iter().rev().find(|other| self.belongs_to(other)) {
                return Some(other.desk.id);
            }
        }
        Some(app.desk.id)
    }
}

pub(super) fn share_question(label: &str) -> robotou_core::Confirm {
    robotou_core::Confirm {
        title: t!("Share terminal input?"),
        message: t!(
            "Another client is connected. Both clients will be able to type into this terminal."
        ),
        items: vec![label.to_owned()],
        yes: t!("Share input"),
        command: "sessions.host".into(),
        args: Vec::new(),
    }
}

impl App {
    pub(crate) fn accept_host_attachment(&mut self, target: Attach) {
        if !target.current(self) {
            self.notify(t!("Refresh the host session list and try again."));
        } else if self.desk.attached()
            && !self.desk.secondary
            && target.root.is_some()
            && !target.belongs_to(self)
        {
            self.desk.attachment = Some(target);
        } else {
            self.attach_host_terminal(target);
        }
    }

    pub(crate) fn attach_host_terminal(&mut self, target: Attach) {
        self.sync_terminal_size();
        let result = self
            .terminal_pane_mut()
            .ok_or_else(|| t!("Terminal unavailable"))
            .and_then(|pane| pane.resume_host_session(&target.name, &target.instance));
        match result {
            Ok(()) => self.focus_terminal_panel(),
            Err(err) => self.notify(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_server::proto::{LiveWorkspace, SessionInfo};

    #[test]
    fn live_inventory_filters_by_root_label_and_command_and_replaces_old_results() {
        let live = |name: &str, id: Option<&str>| LiveSession {
            instance: id.map(String::from),
            session: SessionInfo {
                name: name.into(),
                display_name: "构建\nNode".into(),
                clients: 1,
                activity: 0,
                command: "cargo".into(),
                dir: "/tmp".into(),
            },
        };
        let list = WorkspaceList {
            workspaces: vec![LiveWorkspace {
                id: "ws".into(),
                root: "/work/app".into(),
                sessions: vec![live("dev", Some("abc"))],
            }],
            unassigned: vec![
                live("other", Some("xyz")),
                live("legacy", None),
                live("old", Some("")),
            ],
        };
        let (tx, rx) = mpsc::channel();
        let mut p = Picker {
            link: Weak::new(),
            generation: 0,
            host: "host".into(),
            query: String::new(),
            all: vec![],
            visible: vec![],
            selected: 0,
            pending: Some(rx),
            error: None,
        };
        assert!(!p.poll());
        p.insert("WO\nRK");
        tx.send(Ok(entries(list))).unwrap();
        assert!(p.poll());
        assert_eq!(p.visible, vec![0]);
        assert!(!p.rows()[0].contains('\n'));
        p.query.clear();
        p.insert("构建node");
        p.choose(99);
        assert_eq!(p.visible.len(), 2);
        assert_eq!(p.selected, 1);
        p.insert("bad");
        assert!(p.visible.is_empty());
        assert_eq!(p.selected, 0);
        let (tx, rx) = mpsc::channel();
        p.pending = Some(rx);
        tx.send(Ok(vec![])).unwrap();
        assert!(p.poll());
        assert!(p.all.is_empty());
    }
}
