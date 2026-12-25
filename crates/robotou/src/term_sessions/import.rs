//! Live inventory and new terminals on the active SSH connection. Closing the popup drops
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
    display_name: String,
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
            display_name: s.display_name,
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
struct NewSession {
    label: String,
    direct: bool,
    error: Option<String>,
    pending: Option<mpsc::Receiver<Result<Created, String>>>,
}

#[derive(Debug)]
struct Created {
    name: String,
    instance: String,
    label_failed: bool,
}

#[derive(Debug)]
pub(crate) struct Picker {
    link: Weak<HostLink>,
    generation: u64,
    host: String,
    root: String,
    shortcut: Option<String>,
    new: Option<NewSession>,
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
        // Keep Enter on the first live result, including after a refresh.
        self.selected = usize::from(self.show_new_row() && !self.visible.is_empty());
    }

    fn show_new_row(&self) -> bool {
        self.pending.is_none() && self.error.is_none() && self.query.is_empty()
    }

    pub(crate) fn creating(&self) -> bool {
        self.new.is_some()
    }

    pub(crate) fn busy(&self) -> bool {
        self.new.as_ref().is_some_and(|f| f.pending.is_some())
    }

    pub(crate) fn title(&self) -> &'static str {
        if self.creating() {
            "New session on host…"
        } else {
            "Add from host"
        }
    }

    pub(crate) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.busy() {
            return vec![("…", "Creating host session…")];
        }
        if self.creating() {
            return vec![
                (
                    "Enter",
                    if self.selected == 1 {
                        "Cancel"
                    } else {
                        "Create"
                    },
                ),
                ("Ctrl+S", "Create"),
                ("Ctrl+U", "clear"),
                ("Esc", "cancel"),
            ];
        }
        let enter = if self.selected == 0 && self.show_new_row() {
            "New session on host…"
        } else {
            "Open"
        };
        vec![("Enter", enter), ("F5", "refresh"), ("Ctrl+U", "clear")]
    }

    fn begin_new(&mut self, direct: bool) {
        self.selected = 0;
        self.new = Some(NewSession {
            direct,
            label: String::new(),
            error: None,
            pending: None,
        });
    }

    pub(crate) fn insert(&mut self, text: &str) {
        if let Some(form) = &mut self.new {
            if form.pending.is_none() {
                form.error = None;
                form.label.extend(
                    text.chars()
                        .filter(|c| !c.is_control())
                        .take(256usize.saturating_sub(form.label.chars().count())),
                );
            }
            return;
        }
        self.query.extend(
            text.chars()
                .filter(|c| !c.is_control())
                .take(256usize.saturating_sub(self.query.chars().count())),
        );
        self.filter();
    }

    pub(crate) fn choose(&mut self, index: usize) {
        if self.creating() {
            return;
        }
        let count = self.visible.len() + usize::from(self.show_new_row());
        self.selected = index.min(count.saturating_sub(1));
    }

    pub(crate) fn header(&self) -> String {
        if let Some(form) = &self.new {
            return t!("Display name (optional) · {name}", name = form.label);
        }
        format!("{}  /  {}", self.host, self.query)
    }

    pub(crate) fn rows(&self) -> Vec<String> {
        if let Some(form) = &self.new {
            if form.pending.is_some() {
                return vec![t!("Creating host session…")];
            }
            let mut rows = vec![t!("Create"), t!("Cancel")];
            if let Some(error) = &form.error {
                rows.push(error.clone());
            }
            rows.push(format!("{} · {}", self.host, self.root));
            return rows;
        }
        if self.pending.is_some() {
            return vec![t!("Listing host sessions…")];
        }
        if let Some(error) = &self.error {
            return vec![error.clone()];
        }
        let mut rows = Vec::new();
        if self.show_new_row() {
            let key = self
                .shortcut
                .as_ref()
                .map(|key| format!("  [{key}]"))
                .unwrap_or_default();
            rows.push(format!("＋ {}{key}", t!("New session on host…")));
        }
        if self.visible.is_empty() && !self.query.is_empty() {
            rows.push(t!("No matches. Ctrl+U clears the filter."));
        }
        rows.extend(self.visible.iter().map(|&i| self.all[i].line.clone()));
        rows
    }

    fn current(&self, app: &App) -> Option<Arc<HostLink>> {
        let ws = app.remote.workspace.as_ref()?;
        let link = ws.host_link()?;
        (self.generation == app.workspace_generation
            && ws.root == self.root
            && ws.key == self.host
            && self.link.ptr_eq(&Arc::downgrade(&link)))
        .then_some(link)
    }
}

impl App {
    pub(super) fn add_from_host(&mut self, create: bool) -> anyhow::Result<()> {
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
            root: ws.root.clone(),
            shortcut: self.keymap.chord_for("term.new"),
            new: None,
            query: String::new(),
            all: Vec::new(),
            visible: Vec::new(),
            selected: 0,
            pending: None,
            error: None,
        };
        if create {
            picker.begin_new(true);
        } else {
            picker.refresh(link);
        }
        self.mode = Mode::HostSessions(Box::new(picker));
        Ok(())
    }

    fn start_host_session(&mut self, picker: &mut Picker, link: &HostLink) {
        let Some(form) = &mut picker.new else { return };
        if form.pending.is_some() {
            return;
        }
        let label = form.label.trim().to_owned();
        if !robotou_server::proto::valid_session_label(&form.label) {
            form.error = Some(t!("Use one line, up to 64 UTF-16 units."));
            return;
        }
        let Some(client) = link.connected() else {
            form.error = Some(t!("no connection to the host's robotou server"));
            return;
        };
        if !client.can(CAN_SESSION_WORKSPACES) {
            form.error = Some(t!("Update the host server to create resumable sessions."));
            return;
        }
        let root = if self.remote.workspace.as_ref().is_some_and(|ws| ws.windows) {
            robotou_remote::windows::native_path(&picker.root)
        } else {
            picker.root.clone()
        };
        self.sync_terminal_size();
        let Some(terminal) = self.terminal_pane_mut() else {
            form.error = Some(t!("Terminal unavailable"));
            return;
        };
        let size = terminal.terminal_size();
        // The display name never doubles as the attach key. Even two simultaneous
        // submissions from different clients get separate shells.
        let mut id = [0; 16];
        if let Err(e) = rand_core::RngCore::try_fill_bytes(&mut rand_core::OsRng, &mut id) {
            form.error = Some(e.to_string());
            return;
        }
        let suffix = format!("host-{:032x}", u128::from_be_bytes(id));
        let name = crate::remote::host_session_name(&picker.host, &picker.root, Some(&suffix));
        let (tx, rx) = mpsc::channel();
        picker.selected = 0;
        form.pending = Some(rx);
        // Never run a second create after a lost response, or switch to a new link.
        std::thread::spawn(move || {
            let result = create(&client, name, &root, size, &label);
            let _ = tx.send(result);
        });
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
        if let Some(form) = &mut p.new {
            let Some(rx) = &form.pending else {
                return false;
            };
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(t!("Check the host session list before trying again."))
                }
            };
            form.pending = None;
            match result {
                Ok(created) => {
                    let target = Attach {
                        source: p.link.clone(),
                        generation: p.generation,
                        host: p.host.clone(),
                        root: Some(p.root.clone()),
                        display_name: form.label.trim().to_owned(),
                        name: created.name,
                        instance: created.instance,
                    };
                    self.mode = Mode::Normal;
                    self.accept_host_attachment(target);
                    if created.label_failed {
                        self.notify(t!("Session created. Use F2 to set the display name."));
                    }
                }
                Err(why) => form.error = Some(why),
            }
            return true;
        }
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
        let press = key.kind == KeyEventKind::Press;
        if p.busy() || key.kind == KeyEventKind::Release {
            self.mode = Mode::HostSessions(p);
            return;
        }
        if let Some(form) = &mut p.new {
            let save = robotou_core::keymap::control(&key, 's');
            match key.code {
                K::Esc | K::Enter if press && (key.code == K::Esc || p.selected == 1) => {
                    if form.direct {
                        return;
                    }
                    p.new = None;
                    p.filter();
                }
                _ if press && (save || key.code == K::Enter) => {
                    self.start_host_session(&mut p, &link)
                }
                K::Tab | K::BackTab | K::Up | K::Down => p.selected = 1 - p.selected,
                K::Backspace => {
                    form.label.pop();
                    form.error = None;
                }
                K::Char('u') if key.modifiers == M::CONTROL => {
                    form.label.clear();
                    form.error = None;
                }
                K::Char(c) if !key.modifiers.intersects(M::CONTROL | M::ALT) => {
                    p.insert(&c.to_string())
                }
                _ => (),
            }
        } else if press
            && self
                .keymap
                .lookup(&key, None)
                .is_some_and(|b| b.command.as_str() == "term.new")
        {
            p.begin_new(false);
        } else {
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
                    let offset = usize::from(p.show_new_row());
                    if p.selected < offset {
                        p.begin_new(false);
                    } else if let Some(&i) = p.visible.get(p.selected - offset) {
                        let row = &p.all[i];
                        let target = Attach {
                            source: Arc::downgrade(&link),
                            generation: p.generation,
                            host: p.host.clone(),
                            root: row.root.clone(),
                            display_name: row.display_name.clone(),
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
        }
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::HostSessions(p);
    }
}

/// Use the existing host protocol. Keep the initial attachment until we have
/// the live instance for Resume; after this point the host alone owns the PTY.
fn create(
    client: &robotou_server::Client,
    name: String,
    root: &str,
    size: (u16, u16),
    label: &str,
) -> Result<Created, String> {
    let initial = client
        .attach_with_options(
            &name,
            root,
            "",
            size.0,
            size.1,
            robotou_server::AttachOptions {
                workspace_root: Some(root.into()),
                ..Default::default()
            },
        )
        .map_err(|e| {
            t!(
                "Could not confirm creation: {error}. Check the host list.",
                error = e
            )
        })?;
    if !initial.created() {
        initial.detach();
        return Err(t!("Check the host session list before trying again."));
    }
    let label_failed = !label.is_empty() && client.set_session_label(&name, label).is_err();
    let instance = client
        .workspaces()
        .ok()
        .and_then(|list| {
            list.workspaces
                .into_iter()
                .flat_map(|w| w.sessions)
                .find(|row| row.session.name == name)?
                .instance
        })
        .filter(|id| !id.is_empty());
    initial.detach();
    let instance =
        instance.ok_or_else(|| t!("Session created. Refresh the host list to reconnect."))?;
    Ok(Created {
        name,
        instance,
        label_failed,
    })
}

/// Reserved suffix for independently hosted shells. Ordinary workspace tabs retain
/// their original relaunch and ownership rules.
pub(super) fn created_id(name: &str) -> Option<&str> {
    let (_, id) = name.rsplit_once("-host-")?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

pub(super) fn resume(
    pane: &mut robotou_term::TerminalPane,
    name: &str,
    instance: &str,
    display: &str,
) -> Result<(), String> {
    if let Some(id) = created_id(name) {
        let label = if display.is_empty() || !robotou_server::proto::valid_session_label(display) {
            format!("shell-{}", &id[..8])
        } else {
            display.to_owned()
        };
        pane.resume_host_session_as(name, instance, &label)
    } else {
        pane.resume_host_session(name, instance)
    }
}

/// Only a matching live workspace may take over an import. Never interpret
/// an unassigned shell's current directory as a workspace identity.
#[derive(Debug)]
pub(crate) struct Attach {
    display_name: String,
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
            .and_then(|pane| resume(pane, &target.name, &target.instance, &target.display_name));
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
            root: "/work/app".into(),
            shortcut: None,
            new: None,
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
