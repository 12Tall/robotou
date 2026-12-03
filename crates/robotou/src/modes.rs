//! The modal input layers on top of normal editing: the shortcut menu, the command line with
//! completion, history and the command drawer (commands by category), and the go-to-file popup.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::cmdline::parse_cmdline;
use robotou_core::command::Resolved;
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{CommandSpec, MenuItem};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread;

use crate::app::App;

/// Which input layer owns the keyboard.
#[derive(Debug, Default)]
pub enum Mode {
    /// Keys go to the keymap and the focused pane.
    #[default]
    Normal,
    /// The which-key menu is open.
    Menu,
    /// The command line is open.
    CmdLine(CmdLineState),
    /// The go-to-file popup is open.
    GotoFile(GotoState),
    /// The remote host picker is open.
    HostPicker(HostPickerState),
    /// The ports popup: the host's listening ports and the forwards.
    Ports(crate::ports::PortsState),
    /// The right-click menu is open.
    Context(crate::context_menu::ContextMenu),
    /// The workspace picker is open.
    Workspaces(crate::workspaces::PickerState),
}

impl Mode {
    /// The name shown at the left of the hint line, so it is always clear what keys do.
    /// `WORK`: keys go to the focused pane (typing edits, the pane's shortcuts apply).
    pub fn label(&self) -> &'static str {
        match self {
            Mode::Normal => "WORK",
            Mode::Menu => "MENU",
            Mode::CmdLine(_) => "COMMAND",
            Mode::GotoFile(_) => "GO TO FILE",
            Mode::HostPicker(_) => "PICK HOST",
            Mode::Ports(_) => "PORTS",
            Mode::Context(_) => "MENU",
            Mode::Workspaces(_) => "WORKSPACES",
        }
    }

    /// The keys of this mode, for the hint line: `(key, what it does)`. `WORK`'s keys depend on
    /// the keymap and the focused pane, so the app adds them; it has none here.
    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        let list = [("↑↓", "choose"), ("type", "filter"), ("Ctrl+U", "clear")];
        let mut keys = match self {
            Mode::Normal => return Vec::new(),
            Mode::Menu => return vec![("letter", "run an entry"), ("Esc", "back to work")],
            Mode::Context(_) => {
                return vec![
                    ("↑↓", "choose"),
                    ("Enter", "run"),
                    ("letter", "run an entry"),
                    ("Esc", "close"),
                ]
            }
            Mode::CmdLine(_) => {
                return vec![
                    ("Enter", "pick, again to run"),
                    ("PgUp/PgDn", "category"),
                    ("↑↓", "choose"),
                    ("Tab", "complete"),
                    ("Esc", "close"),
                ]
            }
            Mode::GotoFile(_) => vec![("Enter", "open")],
            Mode::HostPicker(st) if st.open_workspace => vec![("Enter", "choose its folder")],
            Mode::HostPicker(_) => vec![("Enter", "connect")],
            Mode::Ports(_) => vec![("Enter", "forward / stop"), ("type", "8080:3000")],
            Mode::Workspaces(_) => vec![("Enter", "open"), ("Del", "remove")],
        };
        keys.extend(list);
        keys.push(("Esc", "close"));
        keys
    }
}

/// One host the picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostChoice {
    /// What the picker shows.
    pub label: String,
    /// What is passed to `ssh`.
    pub destination: String,
    /// The profile's id when the host comes from a profile.
    pub profile: Option<String>,
}

/// State of the host picker popup.
#[derive(Debug, Default)]
pub struct HostPickerState {
    /// What has been typed to filter the hosts.
    pub query: String,
    /// Highlighted row among the matches.
    pub selected: usize,
    pub hosts: Vec<HostChoice>,
    /// Whether choosing a host opens it as the workspace (`remote open`) or only connects.
    pub open_workspace: bool,
}

impl HostPickerState {
    pub fn new(hosts: Vec<HostChoice>) -> HostPickerState {
        HostPickerState {
            hosts,
            ..HostPickerState::default()
        }
    }

    /// Indexes into `hosts` whose label contains the query, ignoring case, in order.
    pub fn matches(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        (0..self.hosts.len())
            .filter(|&i| self.hosts[i].label.to_lowercase().contains(&query))
            .collect()
    }

    /// The rows shown: the hosts that match, then what was typed as a destination of its own
    /// (`user@host`), unless a listed host is exactly that.
    pub fn rows(&self) -> Vec<HostChoice> {
        let mut rows: Vec<HostChoice> = self
            .matches()
            .into_iter()
            .map(|i| self.hosts[i].clone())
            .collect();
        let typed = self.query.trim();
        let listed = self
            .hosts
            .iter()
            .any(|h| h.destination == typed || h.profile.as_deref() == Some(typed));
        if !typed.is_empty() && !typed.contains(char::is_whitespace) && !listed {
            rows.push(HostChoice {
                label: format!("⇄ {typed}  ({})", tr("as typed")),
                destination: typed.to_string(),
                profile: None,
            });
        }
        rows
    }
}

/// State of the go-to-file popup: the project files listed when it opened, and the filter.
#[derive(Debug, Default)]
pub struct GotoState {
    /// What has been typed to filter the files.
    pub query: String,
    /// Highlighted row among the matches.
    pub selected: usize,
    /// Project files, relative to the files root.
    pub files: Vec<PathBuf>,
    /// The listing still on its way from a worker thread. Dropped with the popup, so a closed
    /// popup's listing never reaches a later one.
    pending: Option<Receiver<Vec<PathBuf>>>,
}

impl GotoState {
    /// A popup whose files are listed by `list` on a worker thread; they appear after
    /// [`GotoState::poll`]. Typing works while they load.
    pub fn loading(list: impl FnOnce() -> Vec<PathBuf> + Send + 'static) -> Self {
        let (tx, rx) = channel();
        thread::spawn(move || {
            // The popup may be gone by now; then nobody wants the listing.
            let _ = tx.send(list());
        });
        GotoState {
            pending: Some(rx),
            ..GotoState::default()
        }
    }

    /// True while the file listing has not arrived.
    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Takes the listing if it has arrived. Returns true when the popup changed.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(files) => {
                self.files = files;
                self.selected = 0;
                self.pending = None;
                true
            }
            Err(TryRecvError::Empty) => false,
            // The worker died without an answer: show what there is rather than "loading".
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                true
            }
        }
    }

    /// Indexes into `files` that match the query, best match first.
    pub fn matches(&self) -> Vec<usize> {
        goto_matches(&self.files, &self.query)
    }
}

/// Fuzzy-matches `query` against the file paths. An empty query keeps every file in order.
pub fn goto_matches(files: &[PathBuf], query: &str) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return (0..files.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(i, file)| {
            let text = file.to_string_lossy();
            let hay = Utf32Str::new(&text, &mut buf);
            pattern.score(hay, &mut matcher).map(|s| (s, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
}

/// Text and cursor of the command line, plus completion and history browsing state.
#[derive(Debug, Clone, Default)]
pub struct CmdLineState {
    /// The typed text, one entry per character. It may hold newlines.
    pub text: Vec<char>,
    /// Cursor as a character index into `text`.
    pub cursor: usize,
    /// What the typed text can become, shown above the line as it is typed: command names
    /// with their arguments and titles, or values for the argument being typed.
    pub suggestions: Vec<Suggestion>,
    /// The highlighted suggestion: Tab takes it, and its rest shows dimmed after the cursor.
    pub selected: usize,
    /// The last key was Tab or Shift+Tab: the next one moves to another suggestion.
    pub cycling: bool,
    /// The highlight was moved with Up/Down: Enter takes it rather than running the line.
    pub arrowed: bool,
    /// Once the command is known: its name, arguments and title, shown above the line.
    pub signature: Option<String>,
    /// Position in the history while browsing with Up/Down.
    pub history_pos: Option<usize>,
    /// Text typed before browsing the history, restored on Down past the newest entry.
    pub draft: Vec<char>,
    /// Plain text for the focused pane instead of a command: its prompt and the command that
    /// gets the text ([`robotou_core::Pane::bar_input`]). Tab on an empty line switches.
    pub plain: Option<(&'static str, &'static str)>,
    /// The drawer's category: an index into [`crate::drawer::names`], 0 for all.
    pub category: usize,
    /// A picked command waiting for the second Enter, which runs it. Any edit drops it.
    pub armed: Option<Suggestion>,
}

impl CmdLineState {
    /// The current line as a string.
    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    fn set_text(&mut self, text: &str) {
        self.text = text.chars().collect();
        self.cursor = self.text.len();
    }

    /// A history entry: plain text carries [`PLAIN`] before it.
    fn entry(&self) -> String {
        match self.plain {
            Some(_) => format!("{PLAIN}{}", self.text()),
            None => self.text(),
        }
    }
}

/// The most argument values (files, folders) offered at once.
pub const MAX_SUGGESTIONS: usize = 50;

/// One suggestion of the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// The whole line once the suggestion is taken.
    pub line: String,
    /// The name or value shown.
    pub label: String,
    /// Shown dimmed after the label: a command's arguments and title.
    pub detail: String,
    /// The command's id; empty for an argument value. A command without a name to type has an
    /// empty `line` and runs by its id.
    pub id: String,
}

impl CmdLineState {
    /// The rest of the highlighted suggestion after what is typed, shown dimmed after the
    /// cursor and taken by Right or End.
    pub fn ghost(&self) -> Option<String> {
        // On an empty line the drawer shows the choice; a ghost would read as typed text.
        if self.cursor != self.text.len() || self.text.is_empty() {
            return None;
        }
        let line = &self.suggestions.get(self.selected)?.line;
        let typed = self.text();
        line.strip_prefix(&typed)
            .filter(|rest| !rest.is_empty())
            .map(str::to_string)
    }
}

/// Marks a history entry that was plain text for a pane, not a command.
const PLAIN: char = '\u{1f}';

impl CmdLineState {
    /// Puts history entry `entry` in the line, in plain mode (for `input`) when it was plain.
    fn recall(&mut self, entry: &str, input: Option<(&'static str, &'static str)>) {
        match entry.strip_prefix(PLAIN) {
            Some(text) if input.is_some() => {
                self.plain = input;
                self.set_text(text);
            }
            Some(text) => {
                self.plain = None;
                self.set_text(text);
            }
            None => {
                self.plain = None;
                self.set_text(entry);
            }
        }
    }
}

/// The global entries of the shortcut menu as `(keys, label)`. The keys are handled in
/// [`App::menu_action`].
pub const MENU_GLOBAL: &[(&str, &str)] = &[
    ("/", "command line"),
    ("f g t a", "panels: files git term agent"),
    ("1-9", "focus pane"),
    ("h j k l", "focus by direction"),
    ("s v", "split down, right"),
    ("e", "send Esc to pane"),
    ("z", "zoom"),
    ("w", "close pane"),
    ("[ ]", "previous, next tab"),
    ("?", "all keys"),
    ("q", "quit"),
];

const HISTORY_MAX: usize = 100;

fn has_ctrl_or_alt(key: &KeyEvent) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

impl App {
    /// Entries of the focused pane's context group in the shortcut menu.
    pub fn menu_context(&self) -> Vec<MenuItem> {
        self.panes
            .get(&self.focused_id())
            .map(|p| p.menu())
            .unwrap_or_default()
    }

    /// The command a menu key runs, with its arguments. Context entries come first.
    fn menu_action(&self, key: &KeyEvent) -> Option<(String, Vec<String>)> {
        let KeyCode::Char(c) = key.code else {
            return None;
        };
        if has_ctrl_or_alt(key) {
            return None;
        }
        if let Some(item) = self
            .menu_context()
            .into_iter()
            .find(|item| item.key == c.to_string())
        {
            return Some((item.command.0, Vec::new()));
        }
        let (id, args) = match c {
            '/' => ("cmdline.open", Vec::new()),
            'f' => ("panel.toggle_files", Vec::new()),
            'g' => ("panel.toggle_git", Vec::new()),
            't' => ("panel.toggle_terminal", Vec::new()),
            'a' => ("panel.toggle_agent", Vec::new()),
            '1'..='9' => ("pane.focus", vec![c.to_string()]),
            'h' => ("focus.left", Vec::new()),
            'j' => ("focus.down", Vec::new()),
            'k' => ("focus.up", Vec::new()),
            'l' => ("focus.right", Vec::new()),
            's' => ("pane.split_down", Vec::new()),
            'v' => ("pane.split_right", Vec::new()),
            'e' => ("pane.send_esc", Vec::new()),
            'z' => ("pane.zoom", Vec::new()),
            'w' => ("pane.close", Vec::new()),
            '[' => ("tab.prev", Vec::new()),
            ']' => ("tab.next", Vec::new()),
            '?' => ("keys.show", Vec::new()),
            'q' => ("app.quit", Vec::new()),
            _ => return None,
        };
        Some((id.to_string(), args))
    }

    /// A key in the menu runs its entry and closes the menu. Esc closes it. Any other key
    /// closes the menu and is handled normally.
    pub fn handle_menu_key(&mut self, key: KeyEvent) {
        self.mode = Mode::Normal;
        if key.code == KeyCode::Esc {
            return;
        }
        match self.menu_action(&key) {
            Some((id, args)) => self.run_command(&id, args),
            None => self.handle_normal_key(key),
        }
    }

    /// Completes a command name from the registered slash names.
    /// What the focused pane does with plain text typed in the command bar.
    fn bar_input(&self) -> Option<(&'static str, &'static str)> {
        self.panes
            .get(&self.focused_id())
            .and_then(|p| p.bar_input())
    }

    /// Enter on plain text: kept in the tab's history, then given to the pane's command.
    fn run_plain(&mut self, entry: &str, command: &str, text: String) {
        self.mode = Mode::Normal;
        if text.trim().is_empty() {
            return;
        }
        self.remember(entry);
        self.run_command(command, vec![text]);
    }

    /// Adds a line to the active tab's history, unless it repeats the last one.
    fn remember(&mut self, line: &str) {
        let tab = self.ws.active_tab().name.clone();
        let history = self.histories.entry(tab).or_default();
        if history.last().map(String::as_str) != Some(line) {
            history.push(line.to_string());
            if history.len() > HISTORY_MAX {
                history.remove(0);
            }
        }
    }

    /// The lines typed in the command line of the active tab, oldest first.
    pub fn history(&self) -> Vec<String> {
        self.histories
            .get(&self.ws.active_tab().name)
            .cloned()
            .unwrap_or_default()
    }

    /// The ids of the commands of the panes in the active tab, which completion and the
    /// palette offer before the others.
    fn tab_commands(&self) -> std::collections::HashSet<String> {
        self.ws
            .active_tab()
            .layout
            .pane_ids()
            .into_iter()
            .filter_map(|id| self.panes.get(&id))
            .flat_map(|pane| pane.commands())
            .map(|spec| spec.id.0)
            .collect()
    }

    /// Names that complete what is typed, in groups, each sorted: the focused pane's actions
    /// (without its name), the one-word commands, then every other full name. After a pane's
    /// name and a space, that pane's actions.
    pub(crate) fn completion_candidates(&self, text: &str) -> Vec<String> {
        let typed = text.trim_start();
        let words: Vec<&str> = typed.split_whitespace().collect();
        let complete_second = words.len() == 1 && typed.ends_with(char::is_whitespace)
            || words.len() == 2 && !typed.ends_with(char::is_whitespace);
        if words.len() > 2 || (!words.is_empty() && !complete_second && words.len() != 1) {
            return Vec::new();
        }
        let names: Vec<&str> = self
            .registry
            .list()
            .iter()
            .filter_map(|spec| spec.slash.as_deref())
            .collect();
        if complete_second {
            let prefix = format!("{} {}", words[0], words.get(1).copied().unwrap_or(""));
            let mut out: Vec<String> = names
                .iter()
                .filter(|name| name.starts_with(&prefix))
                .map(|name| name.to_string())
                .collect();
            out.sort();
            out.dedup();
            return out;
        }
        let prefix = words.first().copied().unwrap_or("");
        let scope = self.focused_kind().scope();
        let mut groups: [Vec<String>; 3] = Default::default();
        for name in names {
            match name.split_once(' ') {
                Some((owner, action)) if Some(owner) == scope => {
                    if action.starts_with(prefix) {
                        groups[0].push(action.to_string());
                    }
                }
                Some(_) => {
                    if name.starts_with(prefix) {
                        groups[2].push(name.to_string());
                    }
                }
                None => {
                    if name.starts_with(prefix) {
                        groups[1].push(name.to_string());
                    }
                }
            }
        }
        let mut out = Vec::new();
        for mut group in groups {
            group.sort();
            group.dedup();
            for name in group {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Whether Enter picks the highlighted suggestion rather than running the line: it was
    /// chosen with the arrows, nothing is typed, or what is typed is no command yet.
    fn picks(&self, st: &CmdLineState) -> bool {
        if st.suggestions.get(st.selected).is_none() {
            return false;
        }
        let text = st.text();
        if st.arrowed || text.trim().is_empty() {
            return true;
        }
        let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        let scope = self.focused_kind().scope();
        !matches!(self.registry.resolve(&words, scope), Resolved::Found { .. })
    }

    /// Picks suggestion `index`: fills it in and arms it, so the next Enter runs it. A command
    /// that wants arguments is filled in and waits for them instead.
    pub(crate) fn pick(&mut self, st: &mut CmdLineState, index: usize) {
        let Some(chosen) = st.suggestions.get(index).cloned() else {
            return;
        };
        if chosen.line.is_empty() {
            // No name to type: it runs by its id.
            st.armed = Some(chosen);
            return;
        }
        self.take_suggestion(st, index);
        if !st.text().ends_with(' ') {
            st.armed = Some(Suggestion {
                line: st.text(),
                ..chosen
            });
        }
    }

    /// The drawer's list for an empty line: the commands of `category`, with their names and
    /// what they do. For all of them, the focused pane's category comes first, then the others
    /// in the drawer's order; the tab's own commands lead within each.
    pub(crate) fn browse(&self, category: usize) -> Vec<Suggestion> {
        let scope = self.focused_kind().scope();
        let mut items: Vec<Suggestion> = self
            .palette_items("")
            .into_iter()
            .filter(|spec| crate::drawer::shows(category, &spec.id.0))
            .map(|spec| match &spec.slash {
                Some(name) => Suggestion {
                    line: name.clone(),
                    label: name.clone(),
                    detail: match &spec.args {
                        Some(args) => format!("{args}  {}", tr(&spec.title)),
                        None => tr(&spec.title).to_string(),
                    },
                    id: spec.id.0.clone(),
                },
                None => Suggestion {
                    line: String::new(),
                    label: tr(&spec.title).to_string(),
                    detail: self.keymap.chord_for(&spec.id.0).unwrap_or_default(),
                    id: spec.id.0.clone(),
                },
            })
            .collect();
        if category == 0 {
            let first = crate::drawer::of_scope(scope);
            items.sort_by_key(|s| {
                let c = crate::drawer::of(&s.id);
                (c != first, c)
            });
        }
        items
    }

    /// Puts suggestion `index` in the line, with a space after a command that takes
    /// arguments, and suggests again from there.
    fn take_suggestion(&mut self, st: &mut CmdLineState, index: usize) {
        let Some(line) = st.suggestions.get(index).map(|s| s.line.clone()) else {
            return;
        };
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        let scope = self.focused_kind().scope();
        let takes_args = matches!(
            self.registry.resolve(&words, scope),
            Resolved::Found { spec, words: used } if used == words.len() && spec.args.is_some()
        );
        st.set_text(&if takes_args { format!("{line} ") } else { line });
        self.suggest(st);
    }

    /// Works out the suggestions for what is typed: command names while the name is being
    /// typed, then the command's arguments and title, and values for the arguments of `open`
    /// (project files) and `tab` (tab names). Nothing for plain text, several lines, or with
    /// the cursor before the end.
    pub(crate) fn suggest(&mut self, st: &mut CmdLineState) {
        st.suggestions.clear();
        st.selected = 0;
        st.arrowed = false;
        st.cycling = false;
        st.signature = None;
        st.armed = None;
        let text = st.text();
        if st.plain.is_some() || text.contains('\n') || st.cursor != st.text.len() {
            return;
        }
        // Nothing typed: the drawer lists the category's commands.
        if text.trim().is_empty() {
            st.suggestions = self.browse(st.category);
            return;
        }
        let scope = self.focused_kind().scope();
        let detail = |spec: &CommandSpec| match &spec.args {
            Some(args) => format!("{args}  {}", tr(&spec.title)),
            None => tr(&spec.title).to_string(),
        };
        let names = self.completion_candidates(&text);
        // Only what is typed, exactly: past the name, on to its arguments.
        let done = names.len() == 1 && names[0] == text.trim();
        if !names.is_empty() && !done {
            let all: Vec<Suggestion> = names
                .into_iter()
                .map(|name| {
                    let words: Vec<String> = name.split_whitespace().map(str::to_string).collect();
                    let (detail, id) = match self.registry.resolve(&words, scope) {
                        Resolved::Found { spec, .. } => (detail(spec), spec.id.0.clone()),
                        Resolved::Unknown(_) => (String::new(), String::new()),
                    };
                    Suggestion {
                        line: name.clone(),
                        label: name,
                        detail,
                        id,
                    }
                })
                .collect();
            // Within the chosen category (the drawer says when none there matches).
            st.suggestions = all
                .into_iter()
                .filter(|s| crate::drawer::shows(st.category, &s.id))
                .collect();
            return;
        }
        let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        let Resolved::Found { spec, words: used } = self.registry.resolve(&words, scope) else {
            return;
        };
        let name = words[..used].join(" ");
        st.signature = Some(match &spec.args {
            Some(args) => format!("{name} {args}  {}", tr(&spec.title)),
            None => format!("{name}  {}", tr(&spec.title)),
        });
        let id = spec.id.0.clone();
        // The argument being typed, and the line before it.
        let rest = robotou_core::cmdline::rest_after(&text, used);
        let past_name = words.len() > used || text.ends_with(char::is_whitespace);
        if !past_name {
            return;
        }
        let head = if rest.is_empty() {
            text.clone()
        } else {
            text.trim_end()[..text.trim_end().len() - rest.len()].to_string()
        };
        if id == "remote.open" {
            let spaced = text.ends_with(char::is_whitespace);
            st.suggestions = self.remote_open_completions(&head, rest, spaced);
            return;
        }
        let query = rest.trim_matches('"');
        let values: Vec<String> = match id.as_str() {
            "editor.open" => {
                if self.cmdline_files.is_none() {
                    self.cmdline_files = Some(self.project_listing());
                }
                let files = self.cmdline_files.as_ref().expect("just set");
                goto_matches(&files.files, query)
                    .into_iter()
                    .take(MAX_SUGGESTIONS)
                    // Forward slashes on every system: they work everywhere and need no
                    // escaping on the command line.
                    .map(|i| files.files[i].to_string_lossy().replace('\\', "/"))
                    .collect()
            }
            "workspace.open" => crate::workspaces::folder_completions(query, MAX_SUGGESTIONS),
            "tab.goto" => self
                .ws
                .tabs
                .iter()
                .map(|tab| tab.name.clone())
                .filter(|name| name.starts_with(query) && name != query)
                .collect(),
            _ => Vec::new(),
        };
        st.suggestions = values
            .into_iter()
            .map(|value| {
                let quoted = if value.contains(char::is_whitespace) {
                    format!("\"{value}\"")
                } else {
                    value.clone()
                };
                Suggestion {
                    line: format!("{head}{quoted}"),
                    label: value,
                    detail: String::new(),
                    id: String::new(),
                }
            })
            .collect();
    }

    /// Keys in the command line: editing, Tab completion, history and Enter to run.
    pub fn handle_cmdline_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::CmdLine(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let len = st.text.len();
        let mut keep_suggestions = false;
        match key.code {
            // Esc first drops a picked command, then closes.
            KeyCode::Esc if st.armed.is_some() => {
                st.armed = None;
                keep_suggestions = true;
            }
            KeyCode::Esc => return,
            // Alt+Enter (and Shift+Enter, where the terminal tells it apart) starts a new line.
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                st.text.insert(st.cursor, '\n');
                st.cursor += 1;
            }
            // The second Enter runs what the first picked.
            KeyCode::Enter if st.armed.is_some() => {
                let armed = st.armed.take().expect("checked");
                self.mode = Mode::Normal;
                if armed.line.is_empty() {
                    self.run_command(&armed.id, Vec::new());
                } else {
                    self.run_cmdline(&armed.line);
                }
                return;
            }
            // Enter on a command chosen in the list (or on a name not typed out in full) picks
            // it: fills it in and says what it does; the next Enter runs it. A command typed
            // out in full runs at once.
            KeyCode::Enter if st.plain.is_none() && self.picks(&st) => {
                let selected = st.selected;
                self.pick(&mut st, selected);
                keep_suggestions = true;
            }
            KeyCode::Enter => {
                match st.plain {
                    Some((_, command)) => self.run_plain(&st.entry(), command, st.text()),
                    None => self.run_cmdline(&st.text()),
                }
                return;
            }
            // Another category of the drawer.
            KeyCode::PageUp | KeyCode::PageDown if st.plain.is_none() => {
                st.category = next_category(st.category, key.code == KeyCode::PageDown);
            }
            KeyCode::Left | KeyCode::Right if st.text.is_empty() && st.plain.is_none() => {
                st.category = next_category(st.category, key.code == KeyCode::Right);
            }
            // `/` on an empty command line opens the shortcut menu.
            KeyCode::Char('/') if st.text.is_empty() && st.plain.is_none() => {
                self.mode = Mode::Menu;
                return;
            }
            // Tab on an empty line switches between commands and the pane's plain text (SQL
            // for the SQL pane, a prompt for the agent).
            KeyCode::Tab if st.text.is_empty() => {
                st.plain = match st.plain {
                    Some(_) => None,
                    None => self.bar_input(),
                };
            }
            KeyCode::Tab | KeyCode::BackTab if !st.suggestions.is_empty() => {
                let count = st.suggestions.len();
                if count == 1 {
                    self.take_suggestion(&mut st, 0);
                } else {
                    let back = key.code == KeyCode::BackTab;
                    st.selected = match (st.cycling, back) {
                        (false, false) => st.selected,
                        (false, true) => count - 1,
                        (true, false) => (st.selected + 1) % count,
                        (true, true) => (st.selected + count - 1) % count,
                    };
                    let line = st.suggestions[st.selected].line.clone();
                    st.set_text(&line);
                    st.cycling = true;
                    keep_suggestions = true;
                }
            }
            // Right or End at the end of the line takes the dimmed rest of the suggestion.
            KeyCode::Right | KeyCode::End if st.ghost().is_some() => {
                let selected = st.selected;
                self.take_suggestion(&mut st, selected);
            }
            // Within several lines, Up and Down move between them; from the first or last
            // line they browse the history.
            // With suggestions shown (and not browsing the history), the arrows choose one.
            // On an empty line the first Up still recalls the history; Down goes into the list.
            KeyCode::Up | KeyCode::Down
                if !st.suggestions.is_empty()
                    && st.history_pos.is_none()
                    && !(key.code == KeyCode::Up && st.text.is_empty() && !st.arrowed) =>
            {
                let count = st.suggestions.len();
                st.selected = if key.code == KeyCode::Down {
                    (st.selected + 1) % count
                } else {
                    (st.selected + count - 1) % count
                };
                st.arrowed = true;
                st.cycling = false;
                keep_suggestions = true;
            }
            KeyCode::Up if crate::cmdbar::vertical(&st.text, st.cursor, true).is_some() => {
                st.cursor = crate::cmdbar::vertical(&st.text, st.cursor, true).expect("checked");
            }
            KeyCode::Down if crate::cmdbar::vertical(&st.text, st.cursor, false).is_some() => {
                st.cursor = crate::cmdbar::vertical(&st.text, st.cursor, false).expect("checked");
            }
            KeyCode::Up => {
                let history = self.history();
                if !history.is_empty() {
                    let pos = match st.history_pos {
                        None => {
                            st.draft = st.text.clone();
                            history.len() - 1
                        }
                        Some(p) => p.saturating_sub(1),
                    };
                    st.history_pos = Some(pos);
                    st.recall(&history[pos], self.bar_input());
                }
            }
            KeyCode::Down => {
                let history = self.history();
                if let Some(p) = st.history_pos {
                    if p + 1 < history.len() {
                        st.history_pos = Some(p + 1);
                        st.recall(&history[p + 1], self.bar_input());
                    } else {
                        st.history_pos = None;
                        st.text = st.draft.clone();
                        st.cursor = st.text.len();
                    }
                }
            }
            KeyCode::Left => st.cursor = st.cursor.saturating_sub(1),
            KeyCode::Right => st.cursor = (st.cursor + 1).min(len),
            KeyCode::Home if ctrl => st.cursor = 0,
            KeyCode::End if ctrl => st.cursor = len,
            KeyCode::Home => st.cursor = crate::cmdbar::line_bounds(&st.text, st.cursor).0,
            KeyCode::End => st.cursor = crate::cmdbar::line_bounds(&st.text, st.cursor).1,
            KeyCode::Backspace => {
                if st.cursor > 0 {
                    st.cursor -= 1;
                    st.text.remove(st.cursor);
                }
            }
            KeyCode::Delete => {
                if st.cursor < len {
                    st.text.remove(st.cursor);
                }
            }
            KeyCode::Char('u') if ctrl => {
                st.text.clear();
                st.cursor = 0;
            }
            KeyCode::Char(c) if !ctrl && !has_ctrl_or_alt(&key) => {
                st.text.insert(st.cursor, c);
                st.cursor += 1;
            }
            _ => {}
        }
        if !keep_suggestions {
            self.suggest(&mut st);
        }
        self.mode = Mode::CmdLine(st);
    }

    /// Runs a command-line entry: records it in the history, then runs the slash command.
    pub(crate) fn run_cmdline(&mut self, line: &str) {
        self.mode = Mode::Normal;
        if line.trim().is_empty() {
            return;
        }
        self.remember(line);
        let Some((name, args)) = parse_cmdline(line) else {
            return;
        };
        let words: Vec<String> = std::iter::once(name.clone()).chain(args).collect();
        let scope = self.focused_kind().scope();
        let found = match self.registry.resolve(&words, scope) {
            Resolved::Found { spec, words: used } => (spec.id.0.clone(), spec.raw, used),
            Resolved::Unknown(names) => {
                self.notify(unknown_command(&name, &names));
                return;
            }
        };
        let (id, raw, used) = found;
        let args = if raw {
            let rest = robotou_core::cmdline::rest_after(line, used);
            if rest.is_empty() {
                Vec::new()
            } else {
                vec![rest.to_string()]
            }
        } else {
            words[used..].to_vec()
        };
        self.run_command(&id, args)
    }

    /// The palette list for a query: fuzzy matches, best first.
    /// Commands matching `query`, best first; the active tab's before the others, each group
    /// in match order.
    pub fn palette_items(&self, query: &str) -> Vec<CommandSpec> {
        let tab = self.tab_commands();
        let (mut ours, others): (Vec<CommandSpec>, Vec<CommandSpec>) = self
            .registry
            .fuzzy(query)
            .into_iter()
            .cloned()
            .partition(|spec| tab.contains(&spec.id.0));
        ours.extend(others);
        ours
    }

    /// Keys in the go-to-file popup: type to filter, Up/Down to select, Enter to open the
    /// file, Esc to close.
    pub fn handle_goto_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::GotoFile(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let count = st.matches().len();
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let chosen = st.matches().get(st.selected).map(|&i| st.files[i].clone());
                if let Some(rel) = chosen {
                    let path = self.files_root().join(rel);
                    self.open_file(path);
                }
                return;
            }
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Backspace => {
                st.query.pop();
                st.selected = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                st.query.clear();
                st.selected = 0;
            }
            KeyCode::Char(c) if !has_ctrl_or_alt(&key) => {
                st.query.push(c);
                st.selected = 0;
            }
            _ => {}
        }
        self.mode = Mode::GotoFile(st);
    }

    /// Keys of the host picker: type to filter, arrows to move, Enter connects, Esc closes.
    pub fn handle_host_picker_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::HostPicker(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let count = st.rows().len();
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                if let Some(host) = st.rows().get(st.selected).cloned() {
                    self.pick_host(&host, st.open_workspace);
                }
                return;
            }
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Backspace => {
                st.query.pop();
                st.selected = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                st.query.clear();
                st.selected = 0;
            }
            KeyCode::Char(c) if !has_ctrl_or_alt(&key) => {
                st.query.push(c);
                st.selected = 0;
            }
            _ => {}
        }
        self.mode = Mode::HostPicker(st);
    }
}

impl App {
    /// Keys in the workspace picker: like the host picker, and Delete removes a row.
    pub fn handle_workspace_picker_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::Workspaces(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let matches = st.matches();
        let count = matches.len();
        if key.code != KeyCode::Delete {
            st.deleting = None;
        }
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                if let Some(choice) = matches.get(st.selected).map(|&i| st.choices[i].clone()) {
                    self.pick_workspace(choice);
                }
                return;
            }
            KeyCode::Delete => {
                if let Some(&index) = matches.get(st.selected) {
                    self.delete_workspace_choice(&mut st, index);
                }
            }
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Backspace => {
                st.query.pop();
                st.selected = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                st.query.clear();
                st.selected = 0;
            }
            KeyCode::Char(c) if !has_ctrl_or_alt(&key) => {
                st.query.push(c);
                st.selected = 0;
            }
            _ => {}
        }
        self.mode = Mode::Workspaces(st);
    }
}

/// The message for a command line that names no command, suggesting `names`, the full names
/// of other panes' commands with that action.
fn unknown_command(name: &str, names: &[String]) -> String {
    match names {
        [] => t!("unknown command: {name}", name),
        [only] => t!("unknown command: {name} — did you mean {only}?", name, only),
        [rest @ .., last] => t!(
            "unknown command: {name} — did you mean {some} or {last}?",
            name,
            some = rest.join(", "),
            last
        ),
    }
}

impl App {
    /// Completions of `remote open <host> <folder>` after `head`: the host, from the profiles
    /// and SSH aliases, then the folder there, listed over SFTP as it is typed. `spaced`: the
    /// line ends in a space, so the host is typed in full.
    fn remote_open_completions(&mut self, head: &str, rest: &str, spaced: bool) -> Vec<Suggestion> {
        let split = match rest.split_once(char::is_whitespace) {
            None if spaced => Some((rest, "")),
            other => other,
        };
        let Some((target, typed)) = split else {
            let mut names: Vec<String> = self
                .remote
                .choices()
                .into_iter()
                .map(|h| h.profile.unwrap_or(h.destination))
                .filter(|name| name.starts_with(rest) && name != rest)
                .collect();
            names.dedup();
            return names
                .into_iter()
                .take(MAX_SUGGESTIONS)
                .map(|name| Suggestion {
                    line: format!("{head}{name} "),
                    label: name,
                    detail: String::new(),
                    id: String::new(),
                })
                .collect();
        };
        let typed = typed.trim_start();
        let destination = self
            .remote
            .hosts
            .iter()
            .find(|h| h.id == target)
            .map_or_else(|| target.to_string(), |h| h.destination.clone());
        if robotou_remote::ssh::check_destination(&destination).is_err() {
            return Vec::new();
        }
        if self
            .cmdline_remote_dirs
            .as_ref()
            .is_none_or(|d| d.destination() != destination)
        {
            let lister = (self.remote.open_dir_lister)(&self.remote.ssh, &destination);
            self.cmdline_remote_dirs =
                Some(crate::remote_dirs::RemoteDirs::start(&destination, lister));
        }
        let dirs = self.cmdline_remote_dirs.as_mut().expect("just set");
        let folders =
            crate::remote_dirs::complete(dirs, typed, MAX_SUGGESTIONS).unwrap_or_default();
        folders
            .into_iter()
            .filter(|f| f != typed.trim_matches('"'))
            .map(|folder| {
                let quoted = if folder.contains(char::is_whitespace) {
                    format!("\"{folder}\"")
                } else {
                    folder.clone()
                };
                Suggestion {
                    line: format!("{head}{target} {quoted}"),
                    label: folder,
                    detail: String::new(),
                    id: String::new(),
                }
            })
            .collect()
    }
}

/// The drawer category after (or before) `current`, wrapping around.
fn next_category(current: usize, forward: bool) -> usize {
    let count = crate::drawer::names().len();
    if forward {
        (current + 1) % count
    } else {
        (current + count - 1) % count
    }
}
