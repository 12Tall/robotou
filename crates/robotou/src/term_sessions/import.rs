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
}

fn entries(list: WorkspaceList) -> Vec<Entry> {
    let mut rows = Vec::new();
    let mut append = |root: &str, live: LiveSession| {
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
            name: s.name,
            instance,
            line,
        });
    };
    for group in list.workspaces {
        for live in group.sessions {
            append(&group.root, live);
        }
    }
    let other = t!("Unassigned");
    for live in list.unassigned {
        append(&other, live);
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
                    self.sync_terminal_size();
                    let result = self
                        .terminal_pane_mut()
                        .ok_or_else(|| t!("Terminal unavailable"))
                        .and_then(|pane| pane.resume_host_session(&row.name, &row.instance));
                    match result {
                        Ok(()) => self.focus_terminal_panel(),
                        Err(err) => self.notify(err),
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
