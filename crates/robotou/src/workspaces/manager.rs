//! One session manager for Alt+O, the Sessions menu and legacy prompt commands.
//! Run mutations through the same commands as the CLI to keep ownership and
//! switch/confirmation rules in one place.
mod view;
use super::{App, Choice, Mode};
use ratatui::crossterm::event::{KeyCode as Key, KeyEvent, KeyEventKind, KeyModifiers};
use robotou_core::{keymap::control, t};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Scope {
    #[default]
    All,
    Running,
    Saved,
    Recent,
}
const SCOPES: [Scope; 4] = [Scope::All, Scope::Running, Scope::Saved, Scope::Recent];

impl Choice {
    fn scope(&self) -> Scope {
        match self {
            Self::Running { .. } | Self::Session { open: true, .. } => Scope::Running,
            Self::Session { .. } => Scope::Saved,
            Self::Recent { .. } => Scope::Recent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    New,
    SaveAs,
    Folder,
    Host,
    Open,
    Rename,
    Delete,
    Forget,
    Close,
    Prune,
    Submit,
    Cancel,
}
use Action::*;

#[derive(Default, Debug)]
pub(crate) struct Field {
    text: String,
    cursor: usize, // byte offset at a character boundary
    select_all: bool,
}
impl From<&str> for Field {
    fn from(s: &str) -> Self {
        Self {
            text: s.to_owned(),
            cursor: s.len(),
            select_all: false,
        }
    }
}
impl Field {
    fn insert(&mut self, text: &str) {
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() || text.chars().any(char::is_control) {
            return;
        }
        if text.len() > 4096 || (!self.select_all && self.text.len() + text.len() > 4096) {
            return;
        }
        if self.select_all {
            *self = Self::default();
        }
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }
    fn edit(&mut self, key: KeyEvent) {
        let before = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let after = self.cursor
            + self.text[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        match key.code {
            _ if control(&key, 'a') => {
                self.select_all = true;
                return;
            }
            _ if control(&key, 'u') => *self = Self::default(),
            Key::Delete | Key::Backspace if self.select_all => *self = Self::default(),
            Key::Left => self.cursor = if self.select_all { 0 } else { before },
            Key::Right => {
                self.cursor = if self.select_all {
                    self.text.len()
                } else {
                    after
                }
            }
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = self.text.len(),
            Key::Backspace => {
                self.text.drain(before..self.cursor);
                self.cursor = before;
            }
            Key::Delete => {
                self.text.drain(self.cursor..after);
            }
            Key::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.insert(&c.to_string())
            }
            _ => return,
        }
        self.select_all = false;
    }
}

#[derive(Debug)]
pub(crate) struct Form {
    action: Action,
    original: String,
    field: Field,
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Search,
    #[default]
    List,
    Name,
    Button(Action),
}
#[derive(Debug, Default)]
pub struct PickerState {
    pub selected: usize,
    pub choices: Vec<Choice>,
    pub(crate) query: Field,
    pub(crate) scope: Scope,
    pub(crate) form: Option<Form>,
    pub(crate) focus: Focus,
    pub(crate) note: Option<String>,
}

impl PickerState {
    pub fn matches(&self) -> Vec<usize> {
        let query = self.query.text.trim().to_lowercase();
        self.choices
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                (self.scope == Scope::All || row.scope() == self.scope)
                    && (query.is_empty() || row.label().to_lowercase().contains(&query))
            })
            .map(|(i, _)| i)
            .collect()
    }
    fn index(&self) -> Option<usize> {
        self.matches().get(self.selected).copied()
    }
    fn row(&self) -> Option<&Choice> {
        self.choices.get(self.index()?)
    }
    fn actions(&self) -> Vec<Action> {
        if self.form.is_some() {
            return vec![Submit, Cancel];
        }
        let mut actions = vec![New, SaveAs, Folder, Host];
        if let Some(row) = self.row() {
            actions.push(Open);
            match row {
                Choice::Session { open, .. } => {
                    actions.push(Rename);
                    if !open {
                        actions.push(Delete);
                    } else if self.index() == Some(0) {
                        // The first row is the active workspace. A held pre-SSH
                        // session has an owner but no independently closable tab.
                        actions.push(Close);
                    }
                }
                Choice::Running { .. } => actions.push(Close),
                Choice::Recent { .. } => actions.push(Forget),
            }
        }
        actions.push(Prune);
        actions
    }
    fn tab(&mut self, back: bool) {
        let mut order = if self.form.is_some() {
            vec![Focus::Name]
        } else {
            vec![Focus::Search, Focus::List]
        };
        order.extend(self.actions().into_iter().map(Focus::Button));
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[(i + if back { order.len() - 1 } else { 1 }) % order.len()];
    }
    pub(crate) fn choose(&mut self, i: usize) {
        if self.form.is_some() {
            return;
        }
        self.focus = Focus::List;
        self.note = None;
        self.selected = i.min(self.matches().len().saturating_sub(1));
    }
    fn filter(&mut self, scope: Scope) {
        self.scope = scope;
        self.choose(0);
    }
    fn begin(&mut self, action: Action, current: &str) {
        let original = match action {
            Rename => match self.row() {
                Some(Choice::Session { name, .. }) => name.clone(),
                Some(Choice::Running { current: true, .. }) => return self.begin(SaveAs, current),
                Some(Choice::Running { .. }) => {
                    self.note = Some(t!("Switch to this session to rename it."));
                    return;
                }
                _ => {
                    self.note = Some(t!("Select a named session to rename."));
                    return;
                }
            },
            SaveAs => current.to_owned(),
            _ => String::new(),
        };
        let field = if action == Rename {
            Field {
                text: original.clone(),
                cursor: original.len(),
                select_all: true,
            }
        } else {
            Field::default()
        };
        self.form = Some(Form {
            action,
            original,
            field,
        });
        self.focus = Focus::Name;
        self.note = None;
    }
    pub(crate) fn insert(&mut self, text: &str) {
        self.note = None;
        if let Some(form) = &mut self.form {
            self.focus = Focus::Name;
            form.field.insert(text);
        } else {
            self.focus = Focus::Search;
            self.query.insert(text);
            self.selected = 0;
        }
    }
    fn back(&mut self) -> bool {
        self.note = None;
        if self.form.take().is_none() {
            if self.query.text.is_empty() && self.focus != Focus::Search {
                return false;
            }
            if !self.query.text.is_empty() {
                self.selected = 0;
            }
            self.query = Field::default();
        }
        self.focus = Focus::List;
        true
    }
    pub(crate) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.form.is_some() {
            return vec![
                ("Ctrl+S", "save"),
                ("Ctrl+U", "clear"),
                ("Tab", "choose"),
                ("Esc", "cancel"),
            ];
        }
        if self.focus == Focus::Search {
            return vec![
                ("↑↓", "choose"),
                ("Enter", "open"),
                ("Ctrl+U", "clear"),
                ("Esc", "Back"),
            ];
        }
        let mut keys = vec![
            ("n", "New session"),
            ("Enter", "open"),
            ("Ctrl+F", "Search"),
        ];
        for action in self.actions() {
            match action {
                Rename => keys.push(("F2", "rename")),
                Delete => keys.push(("Del", "Delete session")),
                Forget => keys.push(("Del", "Remove from recent")),
                Close => keys.push(("Ctrl+W", "Close session")),
                _ => (),
            }
        }
        keys.extend([("F5", "refresh"), ("Esc", "close")]);
        keys
    }
}

impl App {
    pub(crate) fn open_workspace_picker(&mut self) {
        self.open_session_manager("workspace.pick");
    }
    pub(crate) fn open_session_manager(&mut self, id: &str) {
        let mut st = PickerState {
            choices: self.workspace_choices(),
            ..Default::default()
        };
        match id {
            "session.running" => st.filter(Scope::Running),
            "session.load" | "session.delete" | "session.delete_prompt" => st.filter(Scope::Saved),
            "session.new" | "session.new_prompt" => st.begin(New, &self.session_name),
            "session.save_prompt" => st.begin(SaveAs, &self.session_name),
            "session.rename" | "session.rename_prompt" => st.begin(Rename, &self.session_name),
            _ => (),
        }
        self.show_manager(st);
    }
    fn show_manager(&mut self, st: PickerState) {
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::Workspaces(st);
    }
    pub(crate) fn restore_workspace_picker(&mut self, mut st: PickerState) {
        st.choices = self.workspace_choices();
        st.choose(st.selected);
        self.show_manager(st);
    }
    fn submit_session(&mut self, st: &mut PickerState) {
        let Some(form) = &st.form else {
            return;
        };
        let name = form.field.text.clone();
        let result = match form.action {
            New => self.execute("session.new", vec![name.clone()]),
            SaveAs if name.eq_ignore_ascii_case(&self.session_name) => {
                Err(anyhow::anyhow!(t!("session {name} already exists", name)))
            }
            SaveAs => self.execute("session.save", vec![name.clone()]),
            Rename => self.execute("session.rename", vec![form.original.clone(), name.clone()]),
            _ => return,
        };
        if let Err(error) = result {
            st.note = Some(error.to_string());
            st.focus = Focus::Name;
            return;
        }
        if form.action == New {
            return;
        }
        st.form = None;
        st.focus = Focus::List;
        st.note = None;
        st.choices = self.workspace_choices();
        let target = |st: &PickerState| {
            st.matches()
                .iter()
                .position(|&i| matches!(&st.choices[i],Choice::Session{name:n,..} if n==&name))
        };
        if target(st).is_none() {
            st.scope = Scope::All;
            st.query = Field::default();
        }
        st.selected = target(st).unwrap_or(0);
    }

    fn manager_action(&mut self, mut st: PickerState, action: Action) {
        st.note = None;
        match action {
            New | SaveAs | Rename => st.begin(action, &self.session_name),
            Submit => {
                self.submit_session(&mut st);
                if self.switch_to.is_some() || !matches!(self.mode, Mode::Normal) {
                    return;
                }
            }
            Cancel => {
                st.back();
            }
            Folder => return self.prompt_open_local_folder(),
            Host => return self.open_host_picker(true),
            Open => {
                if let Some(choice) = st.row().cloned() {
                    if let Choice::Session {
                        name, open: false, ..
                    } = &choice
                    {
                        match self.session_load(name) {
                            Err(error) => st.note = Some(error.to_string()),
                            Ok(()) => return,
                        }
                    } else {
                        return self.pick_workspace(choice);
                    }
                }
            }
            Close if st.actions().contains(&Close) => {
                if let Some(Choice::Running {
                    id, current: false, ..
                }) = st.row()
                {
                    self.request_slot(*id, Some("close"));
                } else {
                    self.run_command("app.quit", vec![]);
                }
                return;
            }
            Close => (),
            Delete | Forget => {
                if let Some(i) = st.index() {
                    match &st.choices[i] {
                        Choice::Running { .. } | Choice::Session { open: true, .. } => {
                            st.note = Some(t!("Close the session before deleting it."))
                        }
                        _ => self.delete_workspace_choice(&mut st, i),
                    }
                }
            }
            Prune => {
                self.run_command("workspace.prune", vec![]);
                if let Mode::Confirm(c) = &mut self.mode {
                    c.then = crate::confirm::Then::PickerDelete(Box::new(st));
                    return;
                }
            }
        }
        if matches!(self.mode, Mode::Normal) {
            self.show_manager(st);
        }
    }

    pub(crate) fn handle_workspace_picker_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::Workspaces(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let once = key.kind == KeyEventKind::Press;
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match key.code {
            Key::Esc if once => {
                if !st.back() {
                    return;
                }
            }
            Key::Tab | Key::BackTab if once => {
                st.tab(key.code == Key::BackTab || key.modifiers.contains(KeyModifiers::SHIFT))
            }
            Key::Enter if once => {
                let action = match st.focus {
                    Focus::Button(a) => a,
                    Focus::Name => Submit,
                    _ => Open,
                };
                return self.manager_action(st, action);
            }
            _ if once && control(&key, 'v') => {
                if let Some(text) = robotou_core::clipboard::Clipboard::new().get() {
                    st.insert(&text);
                }
            }
            _ if once && control(&key, 's') => {
                let action = if st.form.is_some() { Submit } else { SaveAs };
                return self.manager_action(st, action);
            }
            _ if st.form.is_some() => {
                if let (Focus::Name, Some(form)) = (st.focus, &mut st.form) {
                    form.field.edit(key);
                    if once {
                        st.note = None;
                    }
                }
            }
            _ if once && control(&key, 'f') => st.focus = Focus::Search,
            _ if once
                && (control(&key, 'n')
                    || (plain && key.code == Key::Char('n') && st.focus != Focus::Search)) =>
            {
                return self.manager_action(st, New)
            }
            _ if once && control(&key, 'o') => return self.manager_action(st, Folder),
            _ if once && control(&key, 'h') => return self.manager_action(st, Host),
            _ if once && control(&key, 'p') => return self.manager_action(st, Prune),
            _ if once && control(&key, 'w') => return self.manager_action(st, Close),
            Key::F(5) if once => return self.restore_workspace_picker(st),
            Key::F(2) if once => return self.manager_action(st, Rename),
            Key::Up => st.choose(st.selected.saturating_sub(1)),
            Key::Down if st.focus == Focus::Search => st.choose(st.selected),
            Key::Down => st.choose(st.selected + 1),
            Key::Left | Key::Right if st.focus != Focus::Search => {
                let i = SCOPES.iter().position(|s| *s == st.scope).unwrap();
                st.filter(SCOPES[(i + if key.code == Key::Left { 3 } else { 1 }) % 4]);
            }
            Key::Delete if st.focus != Focus::Search => {
                if once && plain {
                    return self.manager_action(st, Delete);
                }
            }
            Key::Home if st.focus != Focus::Search => st.choose(0),
            Key::End if st.focus != Focus::Search => st.choose(usize::MAX),
            _ if st.focus == Focus::Search
                || matches!(key.code, Key::Char(_) | Key::Backspace)
                    && (plain || control(&key, 'u')) =>
            {
                st.focus = Focus::Search;
                st.query.edit(key);
                st.selected = 0;
                st.note = None;
            }
            _ => (),
        }
        self.show_manager(st);
    }
}
