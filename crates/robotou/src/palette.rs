//! The command palette: one search box for commands, files, recent places and lines, as in
//! JetBrains' Search Everywhere and VS Code's Quick Open. What is typed first says what to look
//! for: nothing for everything, `>` for commands, `:` for a line, `?` for help. Enter runs the
//! highlighted row; a command that needs arguments asks for them in the same box; `>` followed
//! by a whole command line (`>session save work`) runs that line. Esc closes it.

mod review;
pub(crate) mod search;

use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::cmdline::{fragment_words, parse_cmdline, quote_arg, rest_start, words};
use robotou_core::command::Resolved;
use robotou_core::i18n::tr;
use robotou_core::suggest::{Candidate, SuggestionList};
use robotou_core::t;
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::modes::{goto_matches, HostChoice, Mode};
use robotou_core::{LspCall, LspCallKind, LspPos, PaneKind, SymbolC};

/// The most rows of one kind (files, argument values) offered at once.
pub const MAX_ROWS: usize = 50;
/// Commands shown among everything else when nothing says to look for commands only.
const MAX_COMMANDS_AMONG_ALL: usize = 12;
/// Recent rows shown among everything else.
const MAX_RECENT_AMONG_ALL: usize = 8;
/// How many recent items are remembered.
const RECENT_MAX: usize = 50;
/// Rows PgUp and PgDn move by.
const PAGE: usize = 10;

/// State of the open palette.
#[derive(Debug, Clone, Default)]
pub struct PaletteState {
    /// The typed text, prefix included, one entry per character.
    pub text: Vec<char>,
    /// Cursor as a character index into `text`.
    pub cursor: usize,
    /// What the text finds, in display order.
    pub rows: Vec<Row>,
    /// The highlighted row.
    pub selected: usize,
    /// The highlight was moved with the keys or the wheel: Enter takes that row even where it
    /// would otherwise run what is typed.
    pub arrowed: bool,
    /// A folder was just filled: its children are visible but none is highlighted yet.
    pub path_unhighlighted: bool,
    /// Once a command is typed out: its name, arguments and title.
    pub signature: Option<String>,
    /// Whether Enter runs the typed command line rather than the highlighted value (an
    /// argument that can be anything, such as a folder, typed by hand).
    pub typed_wins: bool,
    /// The project's files are still being listed.
    pub loading: bool,
    /// Said instead of rows: why there are none yet (no file open, no language server, …).
    pub notice: Option<String>,
    pub(crate) content: robotou_core::scrollbar::ScrollContent,
    /// Hosts read for `remote open`, kept until this palette closes.
    host_choices: Option<Vec<HostChoice>>,
    /// Local path work for command arguments. The palette keeps its own rows and drawing.
    path_suggestions: SuggestionList,
    pub(crate) picker: Option<robotou_core::suggest::picker::Picker>,
    pub(crate) folder_choice: bool,
    path_context: Option<PathContext>,
    marking: Box<PaletteMarking>,
}

#[derive(Debug, Clone, Default)]
struct PaletteMarking {
    review: Option<review::Review>,
    kind: Option<MarkKind>,
    files: Vec<String>,
    anchor: Option<String>,
}

#[derive(Debug, Clone)]
struct PathContext {
    head: String,
    before: String,
    typed: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkKind {
    PaletteFiles,
    OpenFiles,
    Uploads,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathSource {
    /// Relative to the workspace root; on a host, use its backend.
    Workspace,
    /// Relative to the local project even when connected to a host.
    LocalRoot,
    /// Relative to this process's working directory, always on this machine.
    LocalCwd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PathArgument {
    before: String,
    typed: String,
    folders_only: bool,
    source: PathSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValueArgument {
    before: String,
    typed: String,
}

impl PaletteState {
    pub(crate) fn picker_path(&self) -> String {
        self.path_context
            .as_ref()
            .map(|p| p.typed.clone())
            .unwrap_or_else(|| {
                fragment_words(&self.query())
                    .into_iter()
                    .skip(3)
                    .map(|w| w.value)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
    }

    pub(crate) fn enter_label(&self) -> &'static str {
        if self.marked_len() > 0 && self.opens_files() {
            "Open selected"
        } else if self.marked_len() > 0 {
            "run"
        } else if !self.arrowed && self.typed_wins {
            "Use typed path"
        } else if self
            .rows
            .get(self.selected)
            .is_some_and(|row| row.path_folder)
        {
            "Enter folder"
        } else if self
            .path_context
            .as_ref()
            .is_some_and(|p| p.head.trim() == "open")
        {
            "open"
        } else {
            "run"
        }
    }

    /// Choose a workspace without first having to descend into the selected directory.
    fn folder_command(&self) -> Option<String> {
        if !self.folder_choice || self.loading {
            return None;
        }
        if !self.path_unhighlighted {
            if let Some(Row {
                action: Action::Fill(line),
                path_folder: true,
                ..
            }) = self.rows.get(self.selected)
            {
                return line.strip_prefix('>').map(str::to_owned);
            }
        }
        (!self.picker_path().is_empty()).then(|| self.query())
    }

    /// Navigate lexically. Do not resolve a remote path against the local machine.
    fn parent_line(&self) -> Option<String> {
        let picker = self.picker?;
        let typed = self.picker_path();
        let separator = if !picker.remote && cfg!(windows) && typed.contains('\\') {
            '\\'
        } else {
            '/'
        };
        let dir = typed.rsplit_once(separator).map_or("", |(dir, _)| dir);
        let parent = if dir.is_empty() && typed.starts_with(separator)
            || dir == "~"
            || (dir.len() == 2 && dir.ends_with(':'))
        {
            format!("{dir}{separator}")
        } else if dir.is_empty() || dir == "." || dir.rsplit(separator).next() == Some("..") {
            if picker.remote {
                return None;
            }
            if dir.is_empty() || dir == "." {
                format!("..{separator}")
            } else {
                format!("{dir}{separator}..{separator}")
            }
        } else if let Some((base, _)) = dir.rsplit_once(separator) {
            format!("{base}{separator}")
        } else {
            format!(".{separator}")
        };
        let head = if let Some(context) = &self.path_context {
            format!("{}{}", context.head, context.before)
        } else {
            let query = self.query();
            let words = fragment_words(&query);
            format!("{} ", &query[..words.get(2)?.range.end])
        };
        Some(format!(">{head}{}", quote_arg(&parent)))
    }

    /// A palette holding `text`, with the cursor at its end.
    pub fn with_text(text: &str) -> PaletteState {
        let text: Vec<char> = text.chars().collect();
        PaletteState {
            cursor: text.len(),
            text,
            ..PaletteState::default()
        }
    }

    /// The typed text as a string.
    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    fn set_text(&mut self, text: &str) {
        self.text = text.chars().collect();
        self.cursor = self.text.len();
    }

    /// What the palette looks for, from the text's first character.
    pub fn scope(&self) -> Scope {
        match self.text.first() {
            Some('>') => Scope::Commands,
            Some(':') => Scope::Line,
            Some('@') => Scope::Symbols,
            Some('?') => Scope::Help,
            _ => Scope::Everything,
        }
    }

    /// The text after the prefix.
    pub fn query(&self) -> String {
        let text = self.text();
        match self.scope() {
            Scope::Everything => text,
            _ => text.chars().skip(1).collect(),
        }
    }

    pub(crate) fn markable(&self, index: usize) -> bool {
        self.mark_value(index).is_some()
    }

    pub(crate) fn opens_files(&self) -> bool {
        self.marking.kind == Some(MarkKind::OpenFiles)
    }

    pub(crate) fn marked_paths(&self) -> &[String] {
        &self.marking.files
    }

    pub(crate) fn hidden_marks(&self) -> usize {
        if self.marked_len() == 0 {
            return 0;
        }
        let visible = (0..self.rows.len())
            .filter(|i| self.row_is_marked(*i))
            .count();
        self.marked_len().saturating_sub(visible)
    }

    pub fn marked_len(&self) -> usize {
        self.marking.files.len()
    }

    pub fn row_is_marked(&self, index: usize) -> bool {
        self.mark_value(index)
            .is_some_and(|value| self.marking.files.contains(&value))
    }

    fn mark_value(&self, index: usize) -> Option<String> {
        let row = self.rows.get(index)?;
        match (self.marking.kind, &row.action) {
            (Some(MarkKind::PaletteFiles), Action::File(path)) if !row.path_folder => {
                Some(path.to_string_lossy().into_owned())
            }
            (Some(MarkKind::OpenFiles), Action::Line(_))
                if row.group == Group::Values && !row.path_folder =>
            {
                Some(row.label.clone())
            }
            (Some(MarkKind::Uploads), _) if row.group == Group::Values => Some(row.label.clone()),
            _ => None,
        }
    }

    fn clear_marks(&mut self) {
        self.marking.review = None;
        self.marking.files.clear();
        self.marking.anchor = None;
    }

    fn toggle_selected_mark(&mut self) {
        let Some(value) = self.mark_value(self.selected) else {
            return;
        };
        if let Some(at) = self
            .marking
            .files
            .iter()
            .position(|marked| *marked == value)
        {
            self.marking.files.remove(at);
        } else {
            self.marking.files.push(value.clone());
        }
        self.marking.anchor = Some(value);
    }

    /// With a batch in progress, a click can never submit that batch.
    pub(crate) fn mark_click(&mut self, index: usize, checkbox: bool, mods: KeyModifiers) -> bool {
        if !self.opens_files() && self.marking.kind != Some(MarkKind::Uploads) {
            return false;
        }
        let shift = mods.contains(KeyModifiers::SHIFT);
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let from = if self.path_unhighlighted {
            index
        } else {
            self.selected
        };
        self.selected = index;
        self.path_unhighlighted = false;
        self.arrowed = true;
        if shift {
            self.extend_marks(from);
            return true;
        }
        if ctrl || checkbox || self.marked_len() > 0 {
            self.toggle_selected_mark();
            return true;
        }
        false
    }

    fn extend_marks(&mut self, from: usize) {
        let to = self.selected;
        let from = self
            .marking
            .anchor
            .as_ref()
            .and_then(|anchor| {
                self.rows
                    .iter()
                    .enumerate()
                    .find(|(index, _)| self.mark_value(*index).as_ref() == Some(anchor))
                    .map(|(index, _)| index)
            })
            .unwrap_or(from);
        self.marking.anchor = self.mark_value(from);
        let (start, end) = if from <= to { (from, to) } else { (to, from) };
        for index in start..=end {
            if let Some(value) = self.mark_value(index) {
                if !self.marking.files.contains(&value) {
                    self.marking.files.push(value);
                }
            }
        }
    }

    fn active_mark(&self) -> Option<String> {
        if let Some(at) = self.review_index() {
            return self.marking.files.get(at).cloned();
        }
        self.mark_value(self.selected)
            .filter(|_| !self.path_unhighlighted)
    }

    fn marked_with_active_last(&self) -> Vec<String> {
        let mut marked = self.marking.files.clone();
        if let Some(selected) = self.active_mark() {
            if let Some(at) = marked.iter().position(|value| value == &selected) {
                marked.remove(at);
                marked.push(selected);
            }
        }
        marked
    }

    fn marked_upload_args(&self) -> Option<Vec<String>> {
        (self.marking.kind == Some(MarkKind::Uploads) && !self.marking.files.is_empty()).then(
            || {
                let overwrite = self.path_context.as_ref().is_some_and(|context| {
                    fragment_words(&context.before)
                        .iter()
                        .any(|word| word.value == "--overwrite")
                });
                let mut args =
                    Vec::with_capacity(self.marking.files.len() + usize::from(overwrite));
                if overwrite {
                    args.push("--overwrite".to_string());
                }
                args.extend(self.marked_with_active_last());
                args
            },
        )
    }
}

/// What the palette looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Recent places, files and commands.
    Everything,
    /// Commands (`>`).
    Commands,
    /// A line of the focused file (`:`).
    Line,
    /// A symbol of the file in the editor (`@`).
    Symbols,
    /// The prefixes (`?`).
    Help,
}

impl Scope {
    /// The palette's title for this scope.
    pub fn title(self) -> &'static str {
        match self {
            Scope::Everything => "Search everywhere",
            Scope::Commands => "Actions",
            Scope::Line => "Go to line",
            Scope::Symbols => "Go to symbol",
            Scope::Help => "Help",
        }
    }
}

/// The kind of a row, which groups them under a heading when everything is searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Recent,
    Files,
    Commands,
    /// Settings in `config.toml`.
    Settings,
    /// Values for the argument being typed.
    Values,
    /// The `:` and `?` rows.
    Other,
}

impl Group {
    /// The heading shown above the group.
    pub fn heading(self) -> &'static str {
        match self {
            Group::Recent => "Recent",
            Group::Files => "Files",
            Group::Commands => "Actions",
            Group::Settings => "Settings",
            Group::Values => "Values",
            Group::Other => "",
        }
    }
}

/// What a row does when it is run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Runs a command by its id, or asks for its arguments first when it needs some and has a
    /// name to type (`line`).
    Command {
        id: String,
        line: String,
        needs_args: bool,
    },
    /// Runs a whole command line, such as `session save work`.
    Line(String),
    /// Puts this text in the box (the next step, as a host's folders after the host).
    Fill(String),
    /// Opens a file.
    File(PathBuf),
    /// Goes to `line[:col]` in the focused editor.
    GotoLine(String),
    /// Goes to a place in a file (a symbol).
    Jump(PathBuf, LspPos),
    /// Selects a form row without changing its value.
    Setting(String),
    /// Dispatch through the same path as the active key binding, including its arguments.
    Shortcut(KeyEvent),
}

/// One row of the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub group: Group,
    /// What the row is called.
    pub label: String,
    /// Shown dimmed after the label: a command's name and arguments, a file's folder.
    pub detail: String,
    /// A command's key, at the right.
    pub key: String,
    /// This value is a folder, independently of how accepting the row is represented.
    pub path_folder: bool,
    pub action: Action,
}

/// One remembered item: a command or command line run from the palette, or a file opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Recent {
    /// A command by its id, with the line it was run as (empty for one without a name).
    Command { id: String, line: String },
    /// A file, by its full path.
    File(PathBuf),
}

impl App {
    /// Opens the palette with `text` in it (`>` for commands, empty for everything).
    pub fn open_palette(&mut self, text: &str) {
        let mut state = PaletteState::with_text(text);
        self.refresh_palette(&mut state);
        self.mode = Mode::Palette(state);
    }

    /// The recent items, newest first, read from the data folder the first time.
    fn recent(&mut self) -> &[Recent] {
        if self.palette_recent.is_none() {
            self.palette_recent = Some(read_recent());
        }
        self.palette_recent.as_deref().unwrap_or_default()
    }

    /// Puts `item` first in the recent list and saves it.
    pub(crate) fn remember_recent(&mut self, item: Recent) {
        self.recent();
        let list = self.palette_recent.get_or_insert_with(Vec::new);
        list.retain(|r| *r != item);
        list.insert(0, item);
        list.truncate(RECENT_MAX);
        write_recent(list);
    }

    /// Works out the rows for what is typed.
    pub(crate) fn refresh_palette(&mut self, st: &mut PaletteState) {
        st.content.changed();
        st.rows.clear();
        st.selected = 0;
        st.arrowed = false;
        st.path_unhighlighted = false;
        st.signature = None;
        st.typed_wins = false;
        st.loading = false;
        st.notice = None;
        st.path_context = None;
        st.picker = None;
        st.folder_choice = false;
        let previous_kind = st.marking.kind.take();
        let query = st.query();
        match st.scope() {
            Scope::Help => st.rows = help_rows(),
            Scope::Line => {
                let place = query.trim();
                if !place.is_empty() {
                    st.rows.push(Row {
                        group: Group::Other,
                        label: t!("Go to line {place}", place),
                        detail: String::new(),
                        key: String::new(),
                        path_folder: false,
                        action: Action::GotoLine(place.to_string()),
                    });
                }
            }
            Scope::Commands => self.command_rows(st, &query),
            Scope::Symbols => self.symbol_rows(st, &query),
            Scope::Everything => self.everything_rows(st, &query),
        }
        if matches!(st.scope(), Scope::Everything | Scope::Commands) && st.signature.is_none() {
            self.prefer_shortcut(&mut st.rows, query.trim());
        }
        if st.scope() == Scope::Everything {
            st.marking.kind = Some(MarkKind::PaletteFiles);
        }
        if st.marking.kind != previous_kind {
            st.clear_marks();
        }
    }

    /// A command's row.
    fn command_row(&self, spec: &robotou_core::CommandSpec, group: Group) -> Row {
        let line = spec.slash.clone().unwrap_or_default();
        let needs_args = spec.args.as_deref().is_some_and(|a| a.starts_with('<'));
        let detail = match (&spec.slash, &spec.args) {
            (Some(name), Some(args)) => format!("{name} {args}"),
            (Some(name), None) => name.clone(),
            (None, _) => String::new(),
        };
        Row {
            group,
            label: tr(&spec.title).to_string(),
            detail,
            key: self.chord_of(&spec.id.0),
            path_folder: false,
            action: Action::Command {
                id: spec.id.0.clone(),
                line,
                needs_args,
            },
        }
    }

    /// The row of a recent item, if it still names something.
    fn recent_row(&self, item: &Recent) -> Option<Row> {
        match item {
            Recent::Command { id, line } => {
                if id == "ssh.route" || !self.command_visible(id) {
                    return None;
                }
                let spec = self.registry.get(id)?;
                let mut row = self.command_row(spec, Group::Recent);
                if !line.is_empty() {
                    row.detail = line.clone();
                    row.action = Action::Line(line.clone());
                }
                Some(row)
            }
            Recent::File(path) => Some(self.file_row(path, Group::Recent)),
        }
    }

    /// A file's row: its name, then its folder (relative to the project when inside it).
    fn file_row(&self, path: &Path, group: Group) -> Row {
        let root = self.files_root();
        let shown = path.strip_prefix(&root).unwrap_or(path);
        let name = shown
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| shown.to_string_lossy().into_owned());
        let folder = shown
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        Row {
            group,
            label: name,
            detail: folder,
            key: String::new(),
            path_folder: false,
            action: Action::File(path.to_path_buf()),
        }
    }

    /// The project files, listing them on a worker the first time (rows come when they arrive).
    fn palette_file_list(&mut self) -> Option<&[PathBuf]> {
        if self.palette_files.is_none() {
            self.palette_files = Some(self.project_listing());
        }
        let files = self.palette_files.as_ref()?;
        (!files.is_loading()).then_some(files.files.as_slice())
    }

    /// Everything: recent items, files and commands that match.
    fn everything_rows(&mut self, st: &mut PaletteState, query: &str) {
        let q = query.trim().to_lowercase();
        let recent: Vec<Recent> = self.recent().to_vec();
        let mut recent_files = Vec::new();
        let mut recent_commands = Vec::new();
        for item in &recent {
            let Some(row) = self.recent_row(item) else {
                continue;
            };
            let hay = format!("{} {}", row.label, row.detail).to_lowercase();
            if q.is_empty() || fuzzy_contains(&hay, &q) {
                if let Recent::File(path) = item {
                    recent_files.push(path.clone());
                } else if let Action::Command { id, .. } = &row.action {
                    recent_commands.push(id.clone());
                }
                st.rows.push(row);
            }
            if st.rows.len() >= MAX_RECENT_AMONG_ALL {
                break;
            }
        }
        let root = self.files_root();
        let files: Vec<PathBuf> = match self.palette_file_list() {
            Some(list) => goto_matches(list, query)
                .into_iter()
                .map(|i| root.join(&list[i]))
                .filter(|path| !recent_files.contains(path))
                .take(MAX_ROWS)
                .collect(),
            None => {
                st.loading = true;
                Vec::new()
            }
        };
        for path in files {
            st.rows.push(self.file_row(&path, Group::Files));
        }
        if !q.is_empty() {
            let specs = self.palette_items(query);
            for spec in specs
                .iter()
                .filter(|spec| !recent_commands.contains(&spec.id.0))
                .take(MAX_COMMANDS_AMONG_ALL)
            {
                st.rows.push(self.command_row(spec, Group::Commands));
            }
            search::append_settings(&mut st.rows, &q);
            search::prefer_exact(&mut st.rows, &q);
        }
    }

    /// The editor file `@` lists the symbols of: the focused editor's, else the last one's.
    fn symbol_file(&self) -> Option<PathBuf> {
        let id = match self.panes.get(&self.focused_id()) {
            Some(pane) if pane.kind() == PaneKind::Editor => Some(self.focused_id()),
            _ => self.last_editor,
        }?;
        self.panes.get(&id)?.location().map(|(path, _)| path)
    }

    /// Symbols (`@`): those of the file in the editor, from its language server, asked for the
    /// first time they are needed.
    fn symbol_rows(&mut self, st: &mut PaletteState, query: &str) {
        let Some(path) = self.symbol_file() else {
            st.notice = Some(tr("No file is open").to_string());
            return;
        };
        let asked = self
            .palette_symbols
            .as_ref()
            .is_some_and(|(asked, _)| *asked == path);
        if !asked {
            if let Some(why) = self.lsp_unavailable(&path) {
                st.notice = Some(why);
                return;
            }
            self.palette_symbols = Some((path.clone(), None));
            self.lsp.call(LspCall {
                path: path.clone(),
                version: 0,
                kind: LspCallKind::Symbols,
            });
        }
        let Some((_, Some(symbols))) = &self.palette_symbols else {
            st.notice = Some(tr("Asking the language server…").to_string());
            return;
        };
        let names: Vec<String> = symbols.iter().map(|s| s.name.clone()).collect();
        let order = fuzzy_order(&names, query.trim());
        st.rows = order
            .into_iter()
            .map(|i| {
                let symbol = &symbols[i];
                let detail = if symbol.container.is_empty() {
                    symbol.kind.clone()
                } else {
                    format!("{} · {}", symbol.kind, symbol.container)
                };
                Row {
                    group: Group::Other,
                    label: symbol.name.clone(),
                    detail,
                    key: format!(":{}", symbol.pos.line + 1),
                    path_folder: false,
                    action: Action::Jump(path.clone(), symbol.pos),
                }
            })
            .collect();
        if st.rows.is_empty() && query.trim().is_empty() {
            st.notice = Some(tr("The language server lists no symbols here").to_string());
        }
    }

    /// The symbols of a file arrived from its language server.
    pub(crate) fn palette_symbols_arrived(&mut self, path: PathBuf, items: Vec<SymbolC>) {
        let wanted = self
            .palette_symbols
            .as_ref()
            .is_some_and(|(asked, _)| *asked == path);
        if !wanted {
            return;
        }
        self.palette_symbols = Some((path, Some(items)));
        if let Mode::Palette(mut st) = std::mem::take(&mut self.mode) {
            if st.scope() == Scope::Symbols {
                self.refresh_palette(&mut st);
            }
            self.mode = Mode::Palette(st);
        }
    }

    /// Commands (`>`): the matches of what is typed, or once a command is typed out, values
    /// for its argument.
    fn command_rows(&mut self, st: &mut PaletteState, query: &str) {
        let focused_kind = self.focused_kind();
        let scope = focused_kind.scope();
        let words: Vec<String> = words(query).into_iter().map(|word| word.value).collect();
        // A name that a longer one starts with (`git` of `git commit`) is still a search.
        let typed = query.trim();
        let longer = self
            .registry
            .list()
            .iter()
            .filter_map(|spec| spec.slash.as_deref())
            .any(|name| name.len() > typed.len() && name.starts_with(typed));
        if let Resolved::Found { spec, words: used } = self.registry.resolve(&words, scope) {
            let past_name = words.len() > used || query.ends_with(char::is_whitespace);
            // Past the name of a command that takes arguments: values for them. Words after
            // one that takes none are still a search (`split right`).
            if past_name
                && !longer
                && (spec.args.is_some() || spec.raw)
                && self.command_visible(spec.id.as_str())
            {
                let name = words[..used].join(" ");
                st.signature = Some(match (spec.id.as_str(), &spec.args) {
                    ("project.find", _) => t!("Type the text to find and press Enter."),
                    ("project.replace", _) => {
                        t!("Type old --with new, then press Enter to preview.")
                    }
                    (_, Some(args)) => format!("{name} {args}  {}", tr(&spec.title)),
                    (_, None) => format!("{name}  {}", tr(&spec.title)),
                });
                let id = spec.id.0.clone();
                self.value_rows(st, &id, query, used);
                return;
            }
        }
        let q = query.trim();
        // A command with words after it (`find two`), to run as a line: first when nothing
        // else matches, else last (`split right` is Split right, not `split` with `right`).
        let as_line = match self.registry.resolve(&words, scope) {
            Resolved::Found { spec, words: used }
                if words.len() > used && !longer && self.command_visible(spec.id.as_str()) =>
            {
                let mut row = self.command_row(spec, Group::Commands);
                row.detail = q.to_string();
                row.action = Action::Line(q.to_string());
                Some(row)
            }
            _ => None,
        };
        let mut specs = self.palette_items(q);
        if q.is_empty() {
            // What was run lately first, and not again below.
            let recent: Vec<Recent> = self.recent().to_vec();
            for item in &recent {
                if let Recent::Command { id, line } = item {
                    if let Some(row) = self.recent_row(item) {
                        st.rows.push(row);
                    }
                    if line.is_empty() {
                        specs.retain(|spec| spec.id.0 != *id);
                    }
                }
            }
        }
        // A name typed out in full (`split`, or the focused pane's `save`) comes first.
        if let Resolved::Found { spec, words: used } = self.registry.resolve(&words, scope) {
            if used == words.len() && !words.is_empty() && self.command_visible(spec.id.as_str()) {
                let spec = spec.clone();
                specs.retain(|s| s.id != spec.id);
                specs.insert(0, spec);
            }
        }
        if specs.is_empty() {
            st.rows.extend(as_line);
            return;
        }
        for spec in &specs {
            st.rows.push(self.command_row(spec, Group::Commands));
        }
        st.rows.extend(as_line);
    }

    /// Values for the argument being typed after command `id`, which took `used` words.
    fn value_rows(&mut self, st: &mut PaletteState, id: &str, query: &str, used: usize) {
        st.marking.kind = match id {
            "editor.open" => Some(MarkKind::OpenFiles),
            "files.upload" => Some(MarkKind::Uploads),
            _ => None,
        };
        let rest_at = rest_start(query, used);
        let head = query[..rest_at].to_string();
        let rest = &query[rest_at..];
        if matches!(id, "agent.permissions" | "agent.actions" | "agent.context") {
            let choices = match id {
                "agent.permissions" => vec![
                    (t!("Review tools manually"), "agent.manual"),
                    (t!("Auto-run shell commands…"), "agent.auto"),
                    (t!("Allow all tools…"), "agent.full"),
                ],
                "agent.context" => vec![
                    (t!("Attach current file"), "agent.add_editor"),
                    (
                        t!("Add editor selection to Agent draft"),
                        "agent.add_selection",
                    ),
                    (t!("Add selected files to Agent draft"), "agent.add_files"),
                    (t!("Add diff or selection to Agent draft"), "agent.add_diff"),
                    (
                        t!("Agent: run commands in the workspace"),
                        "agent.workspace",
                    ),
                ],
                _ => vec![
                    (t!("Add context…"), "agent.context"),
                    (t!("Tool permissions…"), "agent.permissions"),
                    (t!("Switch model…"), "agent.choose_model"),
                    (t!("Reasoning effort…"), "agent.choose_effort"),
                    (
                        t!("Agent: run commands in the workspace"),
                        "agent.workspace",
                    ),
                    (t!("Commands on this machine…"), "agent.local"),
                    (t!("Agent: review workspace file changes"), "agent.history"),
                    (t!("New agent chat"), "agent.new_chat"),
                    (t!("All chats…"), "agent.chats"),
                ],
            };
            let needle = rest.trim().to_lowercase();
            st.rows = choices
                .into_iter()
                .filter(|(label, command)| {
                    label.to_lowercase().contains(&needle) || command.contains(&needle)
                })
                .map(|(label, command)| Row {
                    group: Group::Values,
                    label,
                    detail: String::new(),
                    key: self.chord_of(command),
                    path_folder: false,
                    action: Action::Command {
                        id: command.into(),
                        line: String::new(),
                        needs_args: false,
                    },
                })
                .collect();
            return;
        }
        if matches!(id, "agent.workspace" | "agent.chats") {
            let needle = rest.trim().to_lowercase();
            let mut choices = Vec::new();
            if id == "agent.workspace" {
                // Free text must match a session exactly. Only a click or arrows select a suggestion.
                st.typed_wins = !needle.is_empty();
                choices.push((
                    t!("Local"),
                    self.agent_local_folder()
                        .map(|p| crate::workspaces::tilde(&p))
                        .unwrap_or_default(),
                    "agent remote-off".to_string(),
                ));
                choices.push((
                    t!("Commands on this machine…"),
                    t!("Choose local folder"),
                    "agent local".to_string(),
                ));
                for tab in &self.desk.tabs {
                    if self.desk.chats.is_none() && tab.id != self.desk.id {
                        continue;
                    }
                    choices.push((
                        tab.name.clone(),
                        tab.place.clone(),
                        format!("agent workspace {}", quote_arg(&tab.name)),
                    ));
                }
            } else {
                if let Some(pane) = self.agent_pane() {
                    for chat in pane.chats() {
                        let label = if pane.remote_allowed(chat.id) {
                            self.session_name.clone()
                        } else {
                            t!("Local")
                        };
                        choices.push((
                            chat.title.clone(),
                            label,
                            format!("agent chats {} {}", self.desk.id, chat.id),
                        ));
                    }
                }
                for (slot, chat, title) in &self.desk.other_chats {
                    choices.push((
                        title.clone(),
                        String::new(),
                        format!("agent chats {slot} {chat}"),
                    ));
                }
            }
            st.rows = choices
                .into_iter()
                .filter(|(title, detail, _)| {
                    title.to_lowercase().contains(&needle)
                        || detail.to_lowercase().contains(&needle)
                })
                .map(|(label, detail, line)| Row {
                    group: Group::Values,
                    label,
                    detail,
                    key: String::new(),
                    path_folder: false,
                    action: Action::Line(line),
                })
                .collect();
            return;
        }
        if let Some(path) = path_argument(id, rest) {
            st.typed_wins = true;
            st.path_context = Some(PathContext {
                head,
                before: path.before,
                typed: path.typed.clone(),
            });
            let on_host = self.remote.workspace.is_some() && path.source == PathSource::Workspace;
            st.picker = Some(robotou_core::suggest::picker::Picker {
                remote: on_host,
                folders_only: path.folders_only,
            });
            st.folder_choice = matches!(id, "workspace.open" | "agent.local");
            st.loading = true;
            if on_host {
                st.path_suggestions.workspace_path(
                    &path.typed,
                    self.listed_files(),
                    path.folders_only,
                    false,
                );
            } else {
                let cwd = match path.source {
                    PathSource::Workspace => self.files_root(),
                    PathSource::LocalRoot => self.local_root(),
                    PathSource::LocalCwd => std::env::current_dir().unwrap_or_default(),
                };
                st.path_suggestions
                    .path(&path.typed, &cwd, path.folders_only);
            }
            return;
        }
        if id == "remote.open" {
            let spaced = query.ends_with(char::is_whitespace);
            let host_typed = rest.contains(char::is_whitespace) || spaced && !rest.is_empty();
            let choices = st.host_choices.get_or_insert_with(|| self.remote.choices());
            let known = choices
                .iter()
                .any(|h| h.destination == rest.trim() || h.profile.as_deref() == Some(rest.trim()));
            st.typed_wins = host_typed || known;
            if host_typed {
                st.folder_choice = true;
                st.picker = Some(robotou_core::suggest::picker::Picker {
                    remote: true,
                    folders_only: true,
                });
            }
            let (values, whole_folder) = self.remote_open_completions(choices, &head, rest, spaced);
            st.path_unhighlighted |= whole_folder;
            st.rows = values
                .into_iter()
                .map(|(line, label, folder)| Row {
                    group: Group::Values,
                    label,
                    detail: String::new(),
                    key: String::new(),
                    path_folder: folder,
                    action: if line.ends_with(' ') || folder {
                        Action::Fill(format!(">{line}"))
                    } else {
                        Action::Line(line)
                    },
                })
                .collect();
            return;
        }
        let Some(argument) = value_argument(id, rest) else {
            return;
        };
        if id == "agent.model" {
            let needle = argument.typed.to_lowercase();
            st.typed_wins = !needle.is_empty();
            if let Some(pane) = self.shell_pane() {
                let chat = &pane.chats()[pane.active_index()];
                for (provider, model) in pane.model_choices() {
                    let label = format!("{model} · {provider}");
                    if label.to_lowercase().contains(&needle) {
                        let current = provider == chat.provider && model == chat.model;
                        st.rows.push(Row {
                            group: Group::Values,
                            label,
                            detail: String::new(),
                            key: if current { "✓".into() } else { String::new() },
                            path_folder: false,
                            action: Action::Line(format!(
                                "agent provider {}",
                                quote_arg(&provider)
                            )),
                        });
                    }
                }
            }
            return;
        }
        let slow = self
            .panes
            .values()
            .find_map(|pane| pane.palette_value_work(id))
            .or_else(|| self.palette_argument_work(id))
            .or_else(|| {
                matches!(
                    id,
                    "session.save" | "session.load" | "session.rename" | "session.delete"
                )
                .then(|| {
                    Box::new(crate::workspaces::named_session_names)
                        as Box<dyn FnOnce() -> Vec<String> + Send>
                })
            });
        if let Some(work) = slow {
            let typed = argument.typed.clone();
            st.path_context = Some(PathContext {
                head,
                before: argument.before,
                typed: typed.clone(),
                // Known values (sessions, hosts, ...) are never files to mark.
            });
            let host_user = (id == "ssh.connect")
                .then(|| typed.rsplit_once('@').map(|(user, _)| format!("{user}@")))
                .flatten();
            st.path_suggestions.request_values(&typed, move || {
                work()
                    .into_iter()
                    .filter_map(|value| {
                        let value = host_user.as_deref().map_or_else(
                            || Some(value.clone()),
                            |user| robotou_core::ssh_hosts::format_host_destination(&value, user),
                        )?;
                        Some(Candidate {
                            label: value.clone(),
                            value,
                            folder: false,
                        })
                    })
                    .collect()
            });
            return;
        }
        let typed = argument.typed.as_str();
        let values: Vec<String> = match id {
            "editor.open" => match self.palette_file_list() {
                Some(files) => goto_matches(files, typed)
                    .into_iter()
                    .take(MAX_ROWS)
                    .map(|i| files[i].to_string_lossy().replace('\\', "/"))
                    .collect(),
                None => Vec::new(),
            },
            "workspace.open" => unreachable!("paths handled above"),
            "plugins.picked" => match &self.plugins.picking {
                Some(picking) => {
                    st.signature = Some(picking.title.clone());
                    picking.items.clone()
                }
                None => Vec::new(),
            },
            _ => self.palette_argument_values(id, &argument.before),
        };
        let candidates: Vec<Candidate> = if matches!(id, "editor.open" | "plugins.picked") {
            let needle = typed.to_lowercase();
            values
                .into_iter()
                .filter(|value| value.to_lowercase().contains(&needle))
                .map(|value| Candidate {
                    label: value.clone(),
                    value,
                    folder: false,
                })
                .collect()
        } else if id == "tab.goto" {
            values
                .into_iter()
                .filter(|value| value.starts_with(typed))
                .map(|value| Candidate {
                    label: value.clone(),
                    value,
                    folder: false,
                })
                .collect()
        } else {
            let mut suggestions = SuggestionList::default();
            suggestions.values(
                typed,
                values.into_iter().map(|value| Candidate {
                    label: value.clone(),
                    value,
                    folder: false,
                }),
            );
            suggestions.candidates().to_vec()
        };
        let values: Vec<(String, String)> = candidates
            .iter()
            .filter(|candidate| candidate.value != typed)
            .take(MAX_ROWS)
            .map(|candidate| {
                (
                    format!("{head}{}{}", argument.before, quote_arg(&candidate.value)),
                    candidate.label.clone(),
                )
            })
            .collect();
        st.rows = values
            .into_iter()
            .map(|(line, label)| Row {
                group: Group::Values,
                label,
                detail: String::new(),
                key: String::new(),
                path_folder: false,
                // A line that ends in a space has another argument to come.
                action: if line.ends_with(' ') {
                    Action::Fill(format!(">{line}"))
                } else {
                    Action::Line(line)
                },
            })
            .collect();
    }

    fn palette_argument_values(&self, id: &str, before: &str) -> Vec<String> {
        let mut values: Vec<String> = self
            .panes
            .values()
            .flat_map(|pane| pane.palette_values(id))
            .collect();
        if id == "sql.sort" && !before.is_empty() || id == "sql.copy" && before.is_empty() {
            values.clear();
        }
        match id {
            "tab.goto" => values.extend(self.ws.tabs.iter().map(|tab| tab.name.clone())),
            "agent.effort" => {
                values.extend(["low", "medium", "high", "xhigh", "max"].map(str::to_string))
            }
            "editor.find" => values.extend(self.palette_recent.iter().flatten().filter_map(
                |recent| match recent {
                    Recent::Command { id, line } if id == "editor.find" => {
                        parse_cmdline(line).and_then(|(_, args)| args.first().cloned())
                    }
                    _ => None,
                },
            )),
            "remote.unforward" => values.extend(
                self.remote
                    .forwards
                    .iter()
                    .map(|forward| forward.rule.local.to_string()),
            ),
            "plugins.enable" | "plugins.disable" | "plugins.reload" | "plugins.test_mcp" => {
                values.extend(self.plugins.palette_values(id))
            }
            "sessions.job_rename" => values.extend(
                self.sessions
                    .jobs
                    .iter()
                    .flat_map(|job| [job.id.clone(), job.name.clone()]),
            ),
            "menu.bar" => {
                values.extend((0..crate::menubar::MENUS.len()).map(|number| number.to_string()))
            }
            "sql.sort" if !before.is_empty() => values.extend(["asc", "desc"].map(str::to_string)),
            "sql.copy" | "sql.export" if before.is_empty() => {
                values.extend(["csv", "json", "md", "sql"].map(str::to_string))
            }
            _ => {}
        }
        values.sort();
        values.dedup();
        values
    }

    fn palette_argument_work(&self, id: &str) -> Option<Box<dyn FnOnce() -> Vec<String> + Send>> {
        match id {
            "remote.forward" => {
                let mut values: Vec<String> = self
                    .remote
                    .forwards
                    .iter()
                    .map(|forward| forward.rule.label())
                    .collect();
                let ports = self.remote.known_ports.clone();
                Some(Box::new(move || {
                    for listening in ports {
                        values.push(listening.port.to_string());
                        values.extend(crate::ports::free_here(listening.port).into_iter().map(
                            |local| {
                                if local == listening.port {
                                    listening.port.to_string()
                                } else {
                                    format!("{local}:{}", listening.port)
                                }
                            },
                        ));
                    }
                    values.sort();
                    values.dedup();
                    values
                }))
            }
            "ssh.connect" => {
                let hosts = self.remote.hosts.clone();
                let aliases = self.remote.ssh_aliases;
                Some(Box::new(move || {
                    let mut values: Vec<String> = hosts
                        .iter()
                        .flat_map(|host| [host.id.clone(), host.destination.clone()])
                        .collect();
                    values.extend(
                        aliases()
                            .into_iter()
                            .filter(|alias| !hosts.iter().any(|host| host.destination == *alias)),
                    );
                    values.sort();
                    values.dedup();
                    values
                }))
            }
            _ => None,
        }
    }

    fn set_palette_path_rows(
        &self,
        st: &mut PaletteState,
        head: &str,
        before: &str,
        typed: &str,
        candidates: Vec<Candidate>,
        whole: bool,
    ) {
        st.loading = false;
        st.path_unhighlighted |= whole;
        // An exact file is still a checkbox target, even when no completion is needed.
        let show_exact_file = st.opens_files();
        st.rows = candidates
            .into_iter()
            .filter(|candidate| candidate.value != typed || (show_exact_file && !candidate.folder))
            .take(MAX_ROWS)
            .map(|candidate| {
                let quoted = quote_arg(&candidate.value);
                let line = format!("{head}{before}{quoted}");
                Row {
                    group: Group::Values,
                    label: candidate.value.clone(),
                    detail: String::new(),
                    key: String::new(),
                    path_folder: candidate.folder,
                    action: if candidate.folder {
                        Action::Fill(format!(">{line}"))
                    } else {
                        Action::Line(line)
                    },
                }
            })
            .collect();
    }

    fn marked_file_path(remote: bool, st: &PaletteState, name: &str, root: &Path) -> PathBuf {
        if !st.opens_files() {
            return PathBuf::from(name);
        }
        if remote {
            root.join(name)
        } else {
            root.join(robotou_core::cmdline::expand_home(name))
        }
    }

    /// Runs row `index`, or with no rows, what is typed.
    pub(crate) fn run_palette_row(&mut self, mut st: PaletteState, index: usize) {
        if !st.marking.files.is_empty() {
            let marked = st.marked_with_active_last();
            match st.marking.kind {
                Some(MarkKind::PaletteFiles | MarkKind::OpenFiles) => {
                    self.mode = Mode::Normal;
                    let root = self.files_root();
                    let remote = self.remote.workspace.is_some();
                    let resolve = |name: &String| Self::marked_file_path(remote, &st, name, &root);
                    let paths: Vec<PathBuf> = marked.iter().map(resolve).collect();
                    for path in &paths {
                        self.remember_recent(Recent::File(path.clone()));
                    }
                    // On a host the tabs keep the order of marking and the selected file is
                    // activated after all have arrived; here it is simply opened last.
                    let in_mark_order: Vec<PathBuf> =
                        st.marking.files.iter().map(resolve).collect();
                    let active = st
                        .active_mark()
                        .as_ref()
                        .map(resolve)
                        .filter(|selected| in_mark_order.contains(selected));
                    if !self.open_remote_file_batch(&in_mark_order, active.as_deref()) {
                        for path in paths {
                            self.open_file(path);
                        }
                    }
                    return;
                }
                Some(MarkKind::Uploads) => {
                    let args = st
                        .marked_upload_args()
                        .expect("upload marks were checked above");
                    self.mode = Mode::Normal;
                    self.run_command("files.upload_many", args);
                    return;
                }
                None => {}
            }
        }
        let row = st.rows.get(index).cloned();
        let typed_line = (st.scope() == Scope::Commands)
            .then(|| st.query())
            .filter(|q| !q.trim().is_empty());
        // A value typed by hand (a folder) runs as typed unless a row was chosen.
        if st.typed_wins && !st.arrowed {
            if let Some(line) = typed_line {
                self.mode = Mode::Normal;
                self.run_cmdline(&line);
                return;
            }
        }
        let Some(row) = row else {
            self.mode = Mode::Normal;
            if let Some(line) = typed_line {
                self.run_cmdline(&line);
            }
            return;
        };
        match row.action {
            Action::Command {
                id,
                line,
                needs_args,
            } => {
                if needs_args && !line.is_empty() {
                    st.set_text(&format!(">{line} "));
                    self.refresh_palette(&mut st);
                    self.mode = Mode::Palette(st);
                    return;
                }
                self.mode = Mode::Normal;
                self.remember_recent(Recent::Command {
                    id: id.clone(),
                    line: String::new(),
                });
                self.run_command(&id, Vec::new());
            }
            Action::Line(line) => {
                self.mode = Mode::Normal;
                self.run_cmdline(&line);
            }
            Action::Fill(text) => {
                let folder = row.path_folder;
                st.set_text(&text);
                self.refresh_palette(&mut st);
                st.path_unhighlighted = folder;
                self.mode = Mode::Palette(st);
            }
            Action::File(path) => {
                self.mode = Mode::Normal;
                self.remember_recent(Recent::File(path.clone()));
                self.open_file(path);
            }
            Action::GotoLine(place) => {
                self.mode = Mode::Normal;
                self.run_command("editor.goto_line", vec![place]);
            }
            Action::Jump(path, pos) => {
                self.mode = Mode::Normal;
                let args = vec![
                    path.to_string_lossy().into_owned(),
                    pos.line.to_string(),
                    pos.col.to_string(),
                ];
                self.run_command("lsp.jump", args);
            }
            Action::Setting(name) => {
                self.mode = Mode::Normal;
                self.run_command("settings.show", vec![name]);
            }
            Action::Shortcut(key) => {
                self.mode = Mode::Normal;
                self.handle_normal_key(key);
            }
        }
    }

    /// Mouse navigation follows the same fill path as Tab, even with hidden marks.
    pub(crate) fn click_palette_row(
        &mut self,
        mut st: PaletteState,
        index: usize,
        checkbox: bool,
        mods: KeyModifiers,
    ) {
        let Some(row) = st.rows.get(index) else {
            self.mode = Mode::Palette(st);
            return;
        };
        if row.path_folder
            && st.picker.is_some()
            && !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        {
            st.selected = index;
            st.path_unhighlighted = false;
            self.fill_palette_row(&mut st);
            self.mode = Mode::Palette(st);
        } else if st.mark_click(index, checkbox, mods) {
            self.mode = Mode::Palette(st);
        } else {
            st.selected = index;
            st.path_unhighlighted = false;
            st.arrowed = true;
            self.run_palette_row(st, index);
        }
    }

    /// Tab: puts the highlighted row in the box, to add arguments to it.
    fn fill_palette_row(&mut self, st: &mut PaletteState) {
        if st.path_unhighlighted {
            return;
        }
        let Some(row) = st.rows.get(st.selected) else {
            return;
        };
        let text = match &row.action {
            Action::Command {
                line, needs_args, ..
            } if !line.is_empty() => {
                let spec_args = self
                    .registry
                    .find_slash(line)
                    .is_some_and(|spec| spec.args.is_some());
                if *needs_args || spec_args {
                    format!(">{line} ")
                } else {
                    format!(">{line}")
                }
            }
            Action::Line(line) => format!(">{line}"),
            Action::Fill(text) => text.clone(),
            _ => return,
        };
        let folder = row.path_folder;
        st.set_text(&text);
        self.refresh_palette(st);
        st.path_unhighlighted = folder;
    }

    /// Keys of the open palette.
    pub fn handle_palette_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::Palette(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        if st.review_index().is_some()
            || (st.can_review() && key.code == KeyCode::F(6) && key.modifiers.is_empty())
        {
            if key.code == KeyCode::Char('a')
                && key.modifiers.is_empty()
                && st.can_review()
                && key.kind == ratatui::crossterm::event::KeyEventKind::Press
            {
                let root = self.files_root();
                let remote = self.remote.workspace.is_some();
                let paths: Vec<_> = st
                    .marked_paths()
                    .iter()
                    .map(|name| Self::marked_file_path(remote, &st, name, &root))
                    .collect();
                if let Err((index, error)) = self.add_paths_to_agent_draft(&paths) {
                    st.review_error(index, error.to_string());
                    self.mode = Mode::Palette(st);
                } else if let Mode::Confirm(state) = &mut self.mode {
                    if let crate::confirm::Then::AgentFiles(batch) = &mut state.then {
                        batch.review = Some(st);
                    }
                }
            } else if st.review_key(key) {
                let selected = st.selected;
                self.run_palette_row(st, selected);
            } else {
                self.mode = Mode::Palette(st);
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let len = st.text.len();
        let count = st.rows.len();
        let mut edited = false;
        match key.code {
            KeyCode::Enter if ctrl && st.folder_choice => {
                if key.kind == ratatui::crossterm::event::KeyEventKind::Press {
                    if let Some(line) = st.folder_command() {
                        self.run_cmdline(&line);
                        return;
                    }
                }
            }
            KeyCode::Up if alt && st.picker.is_some() => {
                if let Some(line) = st.parent_line() {
                    st.set_text(&line);
                    self.refresh_palette(&mut st);
                }
            }
            KeyCode::Esc if !st.marking.files.is_empty() => st.clear_marks(),
            KeyCode::Esc => return,
            KeyCode::Insert | KeyCode::Char(' ')
                if st.marking.kind.is_some()
                    && (key.code == KeyCode::Insert || ctrl)
                    && count > 0 =>
            {
                if key.kind != ratatui::crossterm::event::KeyEventKind::Press {
                    self.mode = Mode::Palette(st);
                    return;
                }
                st.toggle_selected_mark();
                st.selected = (st.selected + 1) % count;
                st.path_unhighlighted = false;
                st.arrowed = true;
            }
            KeyCode::Char(' ') if ctrl => {
                self.palette_files = None;
                self.palette_remote_dirs = None;
                self.refresh_palette(&mut st);
            }
            KeyCode::Enter => {
                let selected = st.selected;
                self.run_palette_row(st, selected);
                return;
            }
            KeyCode::Tab => self.fill_palette_row(&mut st),
            KeyCode::Right if st.rows.get(st.selected).is_some_and(|row| row.path_folder) => {
                self.fill_palette_row(&mut st);
            }
            KeyCode::Up | KeyCode::BackTab if count > 0 => {
                let from = if st.path_unhighlighted && shift {
                    count - 1
                } else {
                    st.selected
                };
                st.selected = if st.path_unhighlighted {
                    count - 1
                } else {
                    (st.selected + count - 1) % count
                };
                st.path_unhighlighted = false;
                st.arrowed = true;
                if shift && key.code == KeyCode::Up && st.marking.kind.is_some() {
                    st.extend_marks(from);
                }
            }
            KeyCode::Down if count > 0 => {
                let from = if st.path_unhighlighted && shift {
                    0
                } else {
                    st.selected
                };
                st.selected = if st.path_unhighlighted {
                    0
                } else {
                    (st.selected + 1) % count
                };
                st.path_unhighlighted = false;
                st.arrowed = true;
                if shift && st.marking.kind.is_some() {
                    st.extend_marks(from);
                }
            }
            KeyCode::PageUp if count > 0 => {
                st.selected = st.selected.saturating_sub(PAGE);
                st.path_unhighlighted = false;
                st.arrowed = true;
            }
            KeyCode::PageDown if count > 0 => {
                st.selected = (st.selected + PAGE).min(count - 1);
                st.path_unhighlighted = false;
                st.arrowed = true;
            }
            KeyCode::Left => st.cursor = st.cursor.saturating_sub(1),
            KeyCode::Right => st.cursor = (st.cursor + 1).min(len),
            KeyCode::Home => st.cursor = 0,
            KeyCode::End => st.cursor = len,
            KeyCode::Backspace if st.cursor > 0 => {
                st.cursor -= 1;
                st.text.remove(st.cursor);
                edited = true;
            }
            KeyCode::Delete if st.cursor < len => {
                st.text.remove(st.cursor);
                edited = true;
            }
            KeyCode::Char('u') if ctrl => {
                st.text.clear();
                st.cursor = 0;
                edited = true;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                st.text.insert(st.cursor, c);
                st.cursor += 1;
                edited = true;
            }
            _ => {}
        }
        if edited {
            self.refresh_palette(&mut st);
        }
        self.mode = Mode::Palette(st);
    }

    /// Pasted text goes into the box at the cursor, on one line.
    pub(crate) fn paste_in_palette(&mut self, text: &str) {
        let Mode::Palette(mut st) = std::mem::take(&mut self.mode) else {
            return;
        };
        if st.review_index().is_some() {
            self.mode = Mode::Palette(st);
            return;
        }
        for c in text
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        {
            st.text.insert(st.cursor, c);
            st.cursor += 1;
        }
        self.refresh_palette(&mut st);
        self.mode = Mode::Palette(st);
    }

    /// Moves the palette's highlight by `delta` rows (the wheel).
    pub(crate) fn scroll_palette(&mut self, delta: isize) {
        if let Mode::Palette(st) = &mut self.mode {
            if let Some(at) = st.review_index() {
                st.select_review(at.saturating_add_signed(delta));
                return;
            }
            let count = st.rows.len();
            if count > 0 {
                st.selected = st.selected.saturating_add_signed(delta).min(count - 1);
                st.path_unhighlighted = false;
                st.arrowed = true;
            }
        }
    }

    /// The listing of files for the palette arrived, or a host's folders: show them.
    pub(crate) fn poll_palette(&mut self) -> bool {
        if !matches!(self.mode, Mode::Palette(_)) {
            self.palette_files = None;
            self.palette_remote_dirs = None;
            self.palette_symbols = None;
            return false;
        }
        // Defer worker results until the original picker is visible again.
        if matches!(&self.mode,Mode::Palette(st) if st.review_index().is_some()) {
            return false;
        }
        let path_answer = match &mut self.mode {
            Mode::Palette(st) => st.path_context.clone().and_then(|context| {
                st.path_suggestions.poll(&context.typed).then(|| {
                    (
                        context,
                        st.path_suggestions.candidates().to_vec(),
                        st.path_suggestions.is_whole_value(),
                    )
                })
            }),
            _ => None,
        };
        if let Some((context, candidates, whole)) = path_answer {
            if let Mode::Palette(mut st) = std::mem::take(&mut self.mode) {
                self.set_palette_path_rows(
                    &mut st,
                    &context.head,
                    &context.before,
                    &context.typed,
                    candidates,
                    whole,
                );
                self.mode = Mode::Palette(st);
            }
            return true;
        }
        // `|`, not `||`: both are polled.
        let arrived = self
            .palette_files
            .as_mut()
            .is_some_and(crate::modes::FileListing::poll)
            | self
                .palette_remote_dirs
                .as_mut()
                .is_some_and(crate::remote_dirs::RemoteDirs::poll);
        if arrived {
            if let Mode::Palette(mut st) = std::mem::take(&mut self.mode) {
                let (selected, arrowed, path_unhighlighted) =
                    (st.selected, st.arrowed, st.path_unhighlighted);
                let choice = st
                    .rows
                    .get(selected)
                    .filter(|_| arrowed)
                    .map(|row| row.action.clone());
                self.refresh_palette(&mut st);
                if let Some(action) = choice {
                    // A file listing can arrive after the user chose a command or a setting.
                    st.selected = st
                        .rows
                        .iter()
                        .position(|row| row.action == action)
                        .unwrap_or_else(|| selected.min(st.rows.len().saturating_sub(1)));
                    st.arrowed = true;
                }
                st.path_unhighlighted |= path_unhighlighted;
                self.mode = Mode::Palette(st);
            }
        }
        arrived
    }
}

/// Indexes of `names` matching `query` fuzzily, best first; all of them in order for none.
fn fuzzy_order(names: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..names.len()).collect();
    }
    let paths: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
    goto_matches(&paths, query)
}

/// The `?` rows: what each prefix looks for.
fn help_rows() -> Vec<Row> {
    [
        ("", "Files, recent places, actions and settings"),
        (
            ">",
            "Actions: every command, and command lines such as session save work",
        ),
        (
            "@",
            "Symbols of the file in the editor, from its language server",
        ),
        (":", "Go to line, as line or line:column"),
    ]
    .into_iter()
    .map(|(prefix, what)| Row {
        group: Group::Other,
        label: if prefix.is_empty() {
            tr("(nothing)").to_string()
        } else {
            prefix.to_string()
        },
        detail: tr(what).to_string(),
        key: String::new(),
        path_folder: false,
        action: Action::Fill(prefix.to_string()),
    })
    .collect()
}

/// The known-value argument currently being typed.
fn value_argument(id: &str, rest: &str) -> Option<ValueArgument> {
    let parsed = fragment_words(rest);
    let decoded = |text: &str| {
        fragment_words(text)
            .into_iter()
            .map(|word| word.value)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let one = || ValueArgument {
        before: String::new(),
        typed: decoded(rest),
    };
    match id {
        "tab.goto" | "agent.new_chat" | "agent.provider" | "agent.model" | "agent.effort"
        | "browser.open" | "term.rename" | "editor.open" | "editor.find" | "remote.forward"
        | "remote.unforward" | "ssh.connect" | "plugins.enable" | "plugins.disable"
        | "plugins.reload" | "plugins.test_mcp" | "plugins.picked" | "session.save"
        | "session.load" | "session.new" | "session.delete" | "menu.bar" | "sql.forget"
        | "sql.use" | "sql.go" | "sql.data" | "sql.columns" | "sql.structure" | "sql.history" => {
            Some(one())
        }
        "session.rename" => (parsed.len() <= 1 && !rest.ends_with(char::is_whitespace)).then(one),
        "sessions.job_rename" => {
            (parsed.len() <= 1 && !rest.ends_with(char::is_whitespace)).then(one)
        }
        "sql.sort" | "sql.copy" => match parsed.first() {
            Some(first) if rest[first.range.end..].starts_with(char::is_whitespace) => {
                let tail = &rest[first.range.end..];
                let at = tail
                    .find(|c: char| !c.is_whitespace())
                    .map_or(rest.len(), |offset| first.range.end + offset);
                (parsed.len() <= 2).then(|| ValueArgument {
                    before: rest[..at].to_string(),
                    typed: decoded(&rest[at..]),
                })
            }
            _ => Some(one()),
        },
        "sql.export" => (parsed.len() <= 1 && !rest.ends_with(char::is_whitespace)).then(one),
        _ => None,
    }
}

/// The path argument currently being typed and the same resolution policy its command uses.
fn path_argument(id: &str, rest: &str) -> Option<PathArgument> {
    let parsed = fragment_words(rest);
    let decoded = |text: &str| {
        let values: Vec<String> = fragment_words(text)
            .into_iter()
            .map(|word| word.value)
            .collect();
        values.join(" ")
    };
    let make = |before: String, text: &str, folders_only, source| PathArgument {
        before,
        typed: decoded(text),
        folders_only,
        source,
    };
    match id {
        "editor.open"
        | "file.preview"
        | "file.preview_image"
        | "file.preview_rich"
        | "file.preview_window"
        | "file.preview_web"
        | "file.open_outside" => {
            let typed = decoded(rest);
            let path_like = Path::new(&typed).is_absolute()
                || typed.starts_with('~')
                || typed.starts_with("./")
                || typed.starts_with(".\\")
                || typed.contains(['/', '\\']);
            path_like.then(|| make(String::new(), rest, false, PathSource::Workspace))
        }
        "files.new_file" => Some(make(String::new(), rest, false, PathSource::Workspace)),
        "files.new_folder" => Some(make(String::new(), rest, true, PathSource::Workspace)),
        "sql.connect" | "sql.create" => {
            Some(make(String::new(), rest, false, PathSource::Workspace))
        }
        "workspace.open" | "agent.local" => {
            Some(make(String::new(), rest, true, PathSource::LocalRoot))
        }
        "files.download_marked" => Some(make(String::new(), rest, true, PathSource::LocalCwd)),
        "files.upload" | "files.download" => {
            let (before, path) = match parsed.first().filter(|word| word.value == "--overwrite") {
                Some(flag) => {
                    let tail = &rest[flag.range.end..];
                    if !tail.starts_with(char::is_whitespace) {
                        return None;
                    }
                    let at = tail
                        .find(|c: char| !c.is_whitespace())
                        .map_or(rest.len(), |n| flag.range.end + n);
                    (rest[..at].to_string(), &rest[at..])
                }
                None => (String::new(), rest),
            };
            Some(make(before, path, false, PathSource::LocalCwd))
        }
        "files.rename" => (!parsed.iter().any(|word| word.value == "--to"))
            .then(|| make(String::new(), rest, false, PathSource::Workspace)),
        "files.move_marked" => Some(make(String::new(), rest, true, PathSource::Workspace)),
        "files.move" => match parsed.iter().find(|word| word.value == "--into") {
            Some(flag) => {
                let tail = &rest[flag.range.end..];
                if !tail.starts_with(char::is_whitespace) {
                    return None;
                }
                let at = tail
                    .find(|c: char| !c.is_whitespace())
                    .map_or(rest.len(), |n| flag.range.end + n);
                Some(make(
                    rest[..at].to_string(),
                    &rest[at..],
                    true,
                    PathSource::Workspace,
                ))
            }
            None => Some(make(String::new(), rest, false, PathSource::Workspace)),
        },
        "sql.export" => {
            let format = parsed.first()?;
            let tail = &rest[format.range.end..];
            if !tail.starts_with(char::is_whitespace) {
                return None;
            }
            let at = tail
                .find(|c: char| !c.is_whitespace())
                .map_or(rest.len(), |n| format.range.end + n);
            Some(make(
                rest[..at].to_string(),
                &rest[at..],
                false,
                PathSource::LocalCwd,
            ))
        }
        "debug.start" => {
            let has_more = parsed.get(1).is_some()
                || parsed.first().is_some_and(|word| {
                    word.range.end < rest.len()
                        && rest[word.range.end..].chars().any(char::is_whitespace)
                });
            (!has_more).then(|| make(String::new(), rest, false, PathSource::Workspace))
        }
        _ => None,
    }
}

/// Whether the characters of `needle` appear in `hay` in order.
fn fuzzy_contains(hay: &str, needle: &str) -> bool {
    let mut hay = hay.chars();
    needle
        .chars()
        .filter(|c| !c.is_whitespace())
        .all(|c| hay.any(|h| h == c))
}

fn read_recent() -> Vec<Recent> {
    crate::workspaces::data_file("palette.json")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_recent(list: &[Recent]) {
    let Some(path) = crate::workspaces::data_file("palette.json") else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(list) {
        if let Err(err) = std::fs::write(&path, text) {
            tracing::warn!("could not save {}: {err}", path.display());
        }
    }
}

/// The message for a command line that names no command, suggesting `names`, the full names
/// of other panes' commands with that action.
pub fn unknown_command(name: &str, names: &[String]) -> String {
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
    /// Runs a command line (`session save work`), as typed after `>`, and remembers it.
    pub(crate) fn run_cmdline(&mut self, line: &str) {
        self.mode = Mode::Normal;
        if line.trim().is_empty() {
            return;
        }
        let Some((name, args)) = parse_cmdline(line) else {
            return;
        };
        let words: Vec<String> = std::iter::once(name.clone()).chain(args).collect();
        let focused_kind = self.focused_kind();
        let scope = focused_kind.scope();
        let (id, raw, used) = match self.registry.resolve(&words, scope) {
            Resolved::Found { spec, words: used } => (spec.id.0.clone(), spec.raw, used),
            Resolved::Unknown(names) => {
                self.notify(unknown_command(&name, &names));
                return;
            }
        };
        self.remember_recent(Recent::Command {
            id: id.clone(),
            line: line.trim().to_string(),
        });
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
}

#[cfg(test)]
mod path_tests {
    use super::*;

    type AliasGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    static ALIAS_GATE: std::sync::Mutex<Option<AliasGate>> = std::sync::Mutex::new(None);

    fn gated_aliases() -> Vec<String> {
        let (started, release) = ALIAS_GATE.lock().unwrap().take().unwrap();
        started.send(()).unwrap();
        release.recv().unwrap();
        vec!["alpha".into()]
    }

    fn destination_aliases() -> Vec<String> {
        vec!["deb@dev".into()]
    }

    #[test]
    fn palette_host_values_do_not_block_refresh() {
        let mut app = App::new_default();
        app.remote.hosts.clear();
        app.remote.ssh_aliases = gated_aliases;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *ALIAS_GATE.lock().unwrap() = Some((started_tx, release_rx));
        let watchdog = release_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let _ = watchdog.send(());
        });

        let mut state = PaletteState::with_text(">ssh connect a");
        let start = std::time::Instant::now();
        app.refresh_palette(&mut state);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(250),
            "palette refresh waited for SSH config"
        );
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let _ = release_tx.send(());
        app.mode = Mode::Palette(state);
        let start = std::time::Instant::now();
        while !app.poll_palette() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let Mode::Palette(state) = &app.mode else {
            panic!("palette closed");
        };
        assert_eq!(state.rows[0].label, "alpha");
    }

    #[test]
    fn in_app_host_completions_preserve_a_typed_user_without_a_colon() {
        let mut app = App::new_default();
        app.remote.hosts.clear();
        app.remote.ssh_aliases = destination_aliases;

        let mut state = PaletteState::with_text(">ssh connect alice@");
        app.refresh_palette(&mut state);
        app.mode = Mode::Palette(state);
        let start = std::time::Instant::now();
        while !app.poll_palette() {
            assert!(start.elapsed() < std::time::Duration::from_secs(2));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let Mode::Palette(state) = &app.mode else {
            panic!("palette closed");
        };
        assert_eq!(state.rows[0].label, "alice@dev");

        let hosts = app.remote.choices();
        let (rows, _) = app.remote_open_completions(&hosts, "remote open ", "alice@", false);
        assert_eq!(rows[0].1, "alice@dev");
        assert!(!rows[0].1.ends_with(':'));
    }

    #[test]
    fn every_known_value_palette_argument_has_a_value_parser() {
        let single = [
            "tab.goto",
            "agent.new_chat",
            "agent.provider",
            "agent.model",
            "agent.effort",
            "browser.open",
            "term.rename",
            "editor.find",
            "remote.forward",
            "remote.unforward",
            "ssh.connect",
            "plugins.enable",
            "plugins.disable",
            "plugins.reload",
            "plugins.test_mcp",
            "session.save",
            "session.load",
            "sessions.job_rename",
            "menu.bar",
            "sql.forget",
            "sql.use",
            "sql.go",
            "sql.data",
            "sql.columns",
            "sql.structure",
            "sql.history",
        ];
        for id in single {
            assert!(value_argument(id, "a").is_some(), "{id}");
        }
        for (id, rest, before) in [
            ("sql.sort", "column ", "column "),
            ("sql.copy", "csv ", "csv "),
            ("sql.export", "js", ""),
        ] {
            assert_eq!(value_argument(id, rest).unwrap().before, before, "{id}");
        }
    }

    #[test]
    fn choosing_a_folder_and_navigating_up_preserve_scope_and_spaces() {
        let mut state = PaletteState::with_text(">remote open lab \"/my docs/notes/\"");
        state.picker = Some(robotou_core::suggest::picker::Picker {
            remote: true,
            folders_only: true,
        });
        state.folder_choice = true;
        let parent = state.parent_line().unwrap();
        assert_eq!(
            parent,
            format!(">remote open lab {}", quote_arg("/my docs/"))
        );
        assert_eq!(state.folder_command(), Some(state.query()));
        let mut folder = path_row("child dir/", true);
        folder.action = Action::Fill(">remote open lab \"child dir/\"".into());
        state.rows.push(folder);
        assert_eq!(
            state.folder_command().unwrap(),
            "remote open lab \"child dir/\""
        );
        state.path_unhighlighted = true;
        assert_eq!(state.folder_command(), Some(state.query()));
        state.loading = true;
        assert_eq!(state.folder_command(), None);
        state.path_context = Some(PathContext {
            head: "open ".into(),
            before: "".into(),
            typed: "./".into(),
        });
        assert_eq!(state.parent_line(), None);
    }

    #[test]
    fn path_policies_keep_local_and_host_commands_separate() {
        assert_eq!(
            path_argument("workspace.open", "folder").unwrap().source,
            PathSource::LocalRoot
        );
        assert_eq!(
            path_argument("files.new_file", "file").unwrap().source,
            PathSource::Workspace
        );
        assert_eq!(
            path_argument("sql.connect", "database.db").unwrap().source,
            PathSource::Workspace
        );
        let moved = path_argument("files.move_marked", "folder").unwrap();
        assert_eq!(moved.source, PathSource::Workspace);
        assert!(moved.folders_only);
        let downloaded = path_argument("files.download_marked", "folder").unwrap();
        assert_eq!(downloaded.source, PathSource::LocalCwd);
        assert!(downloaded.folders_only);
    }

    #[test]
    fn preview_paths_complete_like_open_paths() {
        let open = path_argument("editor.open", "./docs/report.pdf");
        for id in [
            "file.preview",
            "file.preview_image",
            "file.preview_window",
            "file.preview_web",
            "file.open_outside",
        ] {
            assert_eq!(path_argument(id, "./docs/report.pdf"), open, "{id}");
        }
        assert!(path_argument("file.preview", "report.pdf").is_none());
        assert!(path_argument("file.preview_web", "report.pdf").is_none());
    }

    fn path_row(value: &str, folder: bool) -> Row {
        Row {
            group: Group::Values,
            label: value.to_string(),
            detail: String::new(),
            key: String::new(),
            path_folder: folder,
            action: if folder {
                Action::Fill(format!(">files upload {value}"))
            } else {
                Action::Line(format!("files upload {}", quote_arg(value)))
            },
        }
    }

    #[test]
    fn upload_marks_accept_folder_file_spaced_and_option_like_values_only() {
        let mut app = App::new_default();
        let mut state = PaletteState::with_text(">files upload ");
        state.marking.kind = Some(MarkKind::Uploads);
        state.path_context = Some(PathContext {
            head: "files upload ".into(),
            before: "--overwrite ".into(),
            typed: String::new(),
        });
        state.rows = vec![
            path_row("folder/", true),
            path_row("name with spaces.txt", false),
            path_row("--option-like", false),
            path_row("highlighted-but-unmarked.txt", false),
        ];
        app.mode = Mode::Palette(state);

        app.handle_palette_key(KeyEvent::new(KeyCode::Insert, KeyModifiers::NONE));
        app.handle_palette_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        app.handle_palette_key(KeyEvent::new(KeyCode::Insert, KeyModifiers::NONE));

        let Mode::Palette(state) = &app.mode else {
            panic!("palette closed");
        };
        assert_eq!(state.marked_len(), 3);
        assert_eq!(
            state.marked_upload_args().unwrap(),
            [
                "--overwrite",
                "folder/",
                "name with spaces.txt",
                "--option-like",
            ]
        );
    }

    #[test]
    fn ordinary_file_palette_does_not_mark_folder_rows() {
        let mut state = PaletteState::default();
        state.marking.kind = Some(MarkKind::PaletteFiles);
        state.rows = vec![Row {
            group: Group::Files,
            label: "folder".into(),
            detail: String::new(),
            key: String::new(),
            path_folder: true,
            action: Action::File(PathBuf::from("folder")),
        }];

        state.toggle_selected_mark();

        assert_eq!(state.marked_len(), 0);
        assert!(!state.row_is_marked(0));
    }

    #[test]
    fn tab_and_right_enter_upload_folders_instead_of_marking_them() {
        for key in [KeyCode::Tab, KeyCode::Right] {
            let mut app = App::new_default();
            let mut state = PaletteState::with_text(">files upload ");
            state.rows = vec![path_row("folder/", true)];
            state.marking.kind = Some(MarkKind::Uploads);
            app.mode = Mode::Palette(state);

            app.handle_palette_key(KeyEvent::new(key, KeyModifiers::NONE));

            let Mode::Palette(state) = &app.mode else {
                panic!("palette closed for {key:?}");
            };
            assert_eq!(state.text(), ">files upload folder/", "{key:?}");
            assert_eq!(state.marked_len(), 0, "{key:?}");
            assert!(state.path_unhighlighted, "{key:?}");
        }
    }

    #[test]
    fn overwrite_path_parsing_keeps_quoted_and_option_like_names() {
        let spaced = path_argument("files.upload", "--overwrite \"name with spaces\"").unwrap();
        assert_eq!(spaced.before, "--overwrite ");
        assert_eq!(spaced.typed, "name with spaces");
        assert_eq!(spaced.source, PathSource::LocalCwd);

        let option_like = path_argument("files.upload", "--not-a-flag").unwrap();
        assert_eq!(option_like.before, "");
        assert_eq!(option_like.typed, "--not-a-flag");
    }

    #[test]
    fn compound_path_arguments_include_an_empty_destination() {
        let moved = path_argument("files.move", "data --into ").unwrap();
        assert_eq!(moved.before, "data --into ");
        assert_eq!(moved.typed, "");
        assert!(moved.folders_only);

        let exported = path_argument("sql.export", "csv ").unwrap();
        assert_eq!(exported.before, "csv ");
        assert_eq!(exported.typed, "");
        assert_eq!(exported.source, PathSource::LocalCwd);
    }

    #[test]
    fn a_next_path_argument_needs_its_separator() {
        assert!(path_argument("sql.export", "csv").is_none());
        assert!(path_argument("files.move", "data --into").is_none());
        assert!(path_argument("files.upload", "--overwrite").is_none());

        assert!(path_argument("sql.export", "csv ").is_some());
        assert!(path_argument("files.move", "data --into ").is_some());
        assert!(path_argument("files.upload", "--overwrite ").is_some());
    }
}
