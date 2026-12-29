//! The settings form: every documented setting of `config.toml` as a row with its value and a
//! control (toggle, choice, number, text, words), grouped by section, plus the language servers
//! and remote hosts. A change is one edit of the file with `toml_edit`, so comments and the rest
//! of the file stay as they were; the pane checks and saves it.

mod languages;
mod locations;
use locations::Location;
mod navigation;

use anyhow::{bail, Context, Result};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use robotou_core::i18n::{pad, tr};
use robotou_core::suggest::{Action as SuggestAction, SuggestionList};
use robotou_core::t;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value};
use unicode_width::UnicodeWidthStr;

/// One step of a setting's place in the file: a key, or an entry of an array of tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seg {
    Key(String),
    Index(usize),
}

/// A setting's place: `[ui] language` is `[Key(ui), Key(language)]`.
pub type Path = Vec<Seg>;

fn path(keys: &[&str]) -> Path {
    keys.iter().map(|k| Seg::Key(k.to_string())).collect()
}

/// How a setting is edited.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    /// On or off: Space, Enter or a click switches it.
    Toggle,
    /// One of these: ←/→, Enter or a click picks the next.
    Choice(Vec<String>),
    /// A whole number in a range, typed.
    Number(i64, i64),
    /// Text, typed.
    Text,
    /// A list of words (a command and its arguments), typed with spaces between.
    Words,
    /// Hold the profile so a reordered host list cannot redirect approval.
    Usb(Box<toml::Value>),
    /// A list with one complete value per line; spaces inside a value are preserved.
    List,
}

/// A setting row.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub path: Path,
    pub label: String,
    /// What it does (translated when drawn).
    pub help: &'static str,
    pub control: Control,
    /// The value when it is not set, as shown.
    pub default: String,
    /// The value set in the file, as shown; `None` when it is not set.
    pub value: Option<String>,
    /// For a toggle: whether it is on, set or by default.
    pub on: bool,
}

/// What a button row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Button {
    /// Runs a Settings command (`settings.providers`, `settings.config`, …).
    Command(&'static str),
    /// Asks for a new host as `id destination root`.
    AddHost,
    /// Removes remote host `i`.
    RemoveHost(usize),
    /// Asks for a new MCP server as `name command…` or `name address`.
    AddMcp,
    /// Starts this MCP server and asks for its tools.
    TestMcp(String),
    /// Removes this MCP server, on the second ask.
    RemoveMcp(String),
    /// Opens an add-on-owned settings contribution through the registry host.
    AddonSettings { addon: String, view: String },
}

impl Button {
    /// What to type after it, for those that ask.
    fn asks(&self) -> Option<&'static str> {
        match self {
            Button::AddHost => Some("id destination root, then Enter"),
            Button::AddMcp => Some("name, then its command or https:// address, then Enter"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Heading(&'static str),
    Field(Field),
    Button(&'static str, String, Button),
}

/// An edit of `config.toml`.
#[derive(Debug, Clone)]
pub enum Change {
    Set(Path, Value),
    /// Back to the default: the key is removed.
    Remove(Path),
    Usb(Path, Box<toml::Value>, String),
    AddHost {
        id: String,
        destination: String,
        root: String,
    },
    RemoveHost(usize),
    /// What was typed for a new MCP server, in words.
    AddMcp(Vec<String>),
    RemoveMcp(String),
}

impl Change {
    pub fn quark_mount(&self) -> bool {
        matches!(self, Self::Set(at, _) | Self::Remove(at) if *at == path(&["addons","quark","auto_mount"]))
    }

    pub fn usb_mapping(&self) -> bool {
        matches!(self, Self::Set(at, _) | Self::Remove(at) if *at == path(&["advanced","usb_mapping"]))
    }

    pub fn autostart(&self) -> bool {
        matches!(self, Self::Set(at, _) | Self::Remove(at) if *at == path(&["desktop", "autostart"]))
    }

    pub fn calendar_display(&self) -> bool {
        matches!(self, Self::Set(at, _) | Self::Remove(at) if ["world_clocks","weather_city","calendar_plain_double_click"].iter().any(|key|*at==path(&["desktop",key])))
    }

    pub fn launcher_order(&self) -> bool {
        matches!(self, Self::Set(at, _) | Self::Remove(at) if *at == path(&["ui","launcher_order"]))
    }
    pub fn sync(&self) -> bool {
        matches!(self, Self::Set(at, _) | Self::Remove(at) if matches!(at.first(),Some(Seg::Key(k)) if k=="sync"))
    }

    /// The MCP server it changes or adds.
    pub fn mcp(&self) -> Option<&str> {
        match self {
            Change::Set(at, _) | Change::Remove(at) => match &at[..] {
                [Seg::Key(mcp), Seg::Key(name), ..] if mcp == "mcp" => Some(name),
                _ => None,
            },
            Change::AddMcp(words) => words.first().map(String::as_str),
            _ => None,
        }
    }

    pub fn addon(&self) -> Option<&str> {
        match self {
            Change::Set(at, _) | Change::Remove(at) => match &at[..] {
                [Seg::Key(addons), Seg::Key(id), Seg::Key(enabled)]
                    if addons == "addons" && enabled == "enabled" =>
                {
                    Some(id)
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn addon_enabled(&self) -> Option<bool> {
        let addon = self.addon()?;
        match self {
            Change::Set(_, value) => value.as_bool(),
            Change::Remove(_) => Some(crate::addons::default_enabled(addon)),
            _ => None,
        }
    }
}

/// What a key or a click in the form asks the pane to do.
// One is made per key press; boxing the change would only make it harder to use.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Outcome {
    None,
    /// Save this change; the text names the setting for the message.
    Change(Change, String),
    /// Run a command.
    Run(&'static str, Vec<String>),
    /// The key was not the form's.
    Ignored,
}

/// Text being typed into a row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Input {
    pub text: Vec<char>,
    pub cursor: usize,
}

impl Input {
    fn new(text: &str) -> Self {
        let text: Vec<char> = text.chars().collect();
        let cursor = text.len();
        Input { text, cursor }
    }
    fn string(&self) -> String {
        self.text.iter().collect()
    }
    pub fn insert(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control()) {
            self.text.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    fn insert_lines(&mut self, s: &str) {
        for c in s.chars().filter(|c| *c == '\n' || !c.is_control()) {
            self.text.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    fn replace(&mut self, range: std::ops::Range<usize>, text: &str) {
        let count = text.chars().count();
        self.text.splice(range.clone(), text.chars());
        self.cursor = range.start + count;
    }
}

pub struct Form {
    pub rows: Vec<Row>,
    /// The selected row (never a heading).
    pub selected: usize,
    /// The text being typed into the selected row.
    pub editing: Option<Input>,
    /// The selected button was asked once to remove something; the next time it does.
    armed: bool,
    /// The first row shown.
    scroll: usize,
    /// Where each row was drawn, for clicks: (y, row).
    targets: Vec<(u16, usize)>,
    navigation: navigation::Navigation,
    languages: languages::Languages,
    /// The x where values start, for clicks on them.
    value_x: u16,
    /// Why the file could not be read as settings, shown instead of the rows' values.
    pub problem: Option<String>,
    suggestions: SuggestionList,
    host_values: fn() -> Vec<String>,
    usb_values: fn(&str) -> Vec<robotou_core::suggest::Candidate>,
}

const LABEL_WIDTH: usize = 24;
const VALUE_WIDTH: usize = 30;

#[cfg(windows)]
fn executable_extensions() -> Vec<String> {
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| extension.to_ascii_lowercase())
        .collect()
}

#[cfg(not(windows))]
fn executable_extensions() -> Vec<String> {
    Vec::new()
}

fn executable_file(
    path: &std::path::Path,
    _metadata: &std::fs::Metadata,
    extensions: &[String],
) -> bool {
    if !extensions.is_empty() {
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            return false;
        };
        let extension = format!(".{extension}");
        return extensions
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&extension));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        _metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn executables_in_path(
    path: &std::ffi::OsStr,
    extensions: &[String],
) -> Vec<robotou_core::suggest::Candidate> {
    let mut values = Vec::new();
    for folder in std::env::split_paths(path) {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = std::fs::metadata(entry.path()) else {
                continue;
            };
            if !metadata.is_file() || !executable_file(&entry.path(), &metadata, extensions) {
                continue;
            }
            let Some(value) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            values.push(robotou_core::suggest::Candidate {
                label: value.clone(),
                value,
                folder: false,
            });
        }
    }
    values.sort_by(|a, b| a.value.cmp(&b.value));
    values.dedup_by(|a, b| a.value == b.value);
    values
}

fn executables_on_path() -> Vec<robotou_core::suggest::Candidate> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    executables_in_path(&path, &executable_extensions())
}

fn add_host_destination(input: &Input) -> Option<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (at, c) in input.text.iter().copied().chain([' ']).enumerate() {
        if c.is_whitespace() {
            if let Some(from) = start.take() {
                ranges.push(from..at);
            }
        } else if start.is_none() {
            start = Some(at);
        }
    }
    if let Some(range) = ranges.get(1) {
        return (input.cursor >= range.start && input.cursor <= range.end).then(|| range.clone());
    }
    let first = ranges.first()?;
    (input.cursor > first.end
        && input.text[first.end..input.cursor]
            .iter()
            .all(|c| c.is_whitespace()))
    .then_some(input.cursor..input.cursor)
}

impl Form {
    /// The form for a `config.toml` text.
    pub fn new(text: &str) -> Self {
        let mut form = Form {
            rows: Vec::new(),
            selected: 0,
            editing: None,
            armed: false,
            scroll: 0,
            targets: Vec::new(),
            navigation: navigation::Navigation::default(),
            languages: languages::Languages::default(),
            value_x: 0,
            problem: None,
            suggestions: SuggestionList::default(),
            host_values: robotou_remote::hosts::user_ssh_config_hosts,
            usb_values: crate::usb::suggestions,
        };
        form.reload(text);
        form
    }

    /// Rebuilds the rows from the file's text, keeping the selection where it was.
    pub fn reload(&mut self, text: &str) {
        let (table, problem) = match text.parse::<toml::Table>() {
            Ok(table) => (table, None),
            Err(_) => (
                toml::Table::new(),
                Some(
                    tr("config.toml is not valid TOML: edit it as text (c) to see where")
                        .to_string(),
                ),
            ),
        };
        self.problem = problem;
        self.rows = rows(&table, text);
        self.collect_languages();
        self.navigation = navigation::Navigation::default();
        self.editing = None;
        self.suggestions.close();
        self.armed = false;
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        if !self.selectable(self.selected) {
            self.step(1);
        }
    }

    /// Reloads values changed elsewhere while retaining an in-progress field draft.
    pub fn reload_preserving_edit(&mut self, text: &str) {
        if self.searching() {
            self.reload_search(text);
            return;
        }
        let editing = self.editing.take();
        let selected = self
            .selected_field()
            .map(|field| (field.path.clone(), field.control.clone()));
        self.reload(text);
        if let (Some(editing), Some((path, control))) = (editing, selected) {
            if let Some(index) = self
                .rows
                .iter()
                .position(|row| matches!(row, Row::Field(field) if field.path == path && (!matches!(control, Control::Usb(_)) || control == field.control)))
            {
                self.selected = index;
                self.editing = Some(editing);
            }
        }
    }

    fn selectable(&self, i: usize) -> bool {
        matches!(self.rows.get(i), Some(Row::Field(_) | Row::Button(..)))
    }

    fn leave_to(&mut self, target: usize) -> Outcome {
        if target == self.selected {
            return Outcome::None;
        }
        let outcome = if self.editing.is_some() {
            self.commit()
        } else {
            Outcome::None
        };
        // A failed validation keeps the draft and therefore also keeps its field selected.
        if self.editing.is_some() {
            return outcome;
        }
        self.selected = target;
        self.suggestions.close();
        outcome
    }

    /// Moves the selection by `by` selectable rows, stopping at the ends.
    fn step(&mut self, by: isize) -> Outcome {
        let mut at = self.selected;
        let mut left = by.unsigned_abs();
        while left > 0 {
            let next = if by > 0 {
                (at + 1..self.rows.len()).find(|&i| self.selectable(i))
            } else {
                (0..at).rev().find(|&i| self.selectable(i))
            };
            match next {
                Some(i) => at = i,
                None => break,
            }
            left -= 1;
        }
        if !self.selectable(at) {
            at = (0..self.rows.len())
                .find(|&i| self.selectable(i))
                .unwrap_or(0);
        }
        self.leave_to(at)
    }

    /// Selects the setting at `section.key` (or the first row of `[section]`).
    pub fn select(&mut self, name: &str) -> bool {
        self.select_with_outcome(name).is_some()
    }

    /// Selects a setting and returns the commit made while leaving the current field.
    /// Validation failure retains that field and its draft.
    pub fn select_with_outcome(&mut self, name: &str) -> Option<Outcome> {
        let expanded = self.searching() || name.starts_with("lsp.");
        if expanded {
            self.show_languages(true);
        }
        let found = self.rows.iter().position(|row| match row {
            Row::Field(field) if !field.path.is_empty() => {
                let keys: Vec<&str> = field
                    .path
                    .iter()
                    .filter_map(|s| match s {
                        Seg::Key(k) => Some(k.as_str()),
                        Seg::Index(_) => None,
                    })
                    .collect();
                keys.join(".") == name
                    || keys.first() == Some(&name)
                    || (name == "remote.hosts" && keys.starts_with(&["remote", "hosts"]))
            }
            Row::Button(_, _, Button::AddHost) => name == "remote.hosts",
            _ => false,
        });
        let outcome = found.map(|row| self.leave_to(row));
        if expanded && (found.is_some() || !self.searching()) {
            self.finish_search();
        }
        outcome
    }

    pub fn scroll_position(&self, shown: usize) -> robotou_core::ScrollPosition {
        robotou_core::ScrollPosition::new(self.rows.len(), shown, self.scroll)
    }

    /// Fit the selection after either a scrollbar request or a layout change.
    fn first_for_selection(&self, first: usize, shown: usize) -> usize {
        let first = first.min(self.selected);
        // The scrollbar counts logical rows. Reserve one screen line for the
        // selection, then fit whole preceding rows including list continuations.
        let mut remaining = shown.saturating_sub(1);
        for i in (first..self.selected).rev() {
            let height = match &self.rows[i] {
                Row::Field(field) if field.control == Control::List => field
                    .value
                    .as_deref()
                    .unwrap_or(&field.default)
                    .split('\n')
                    .take(remaining + 1)
                    .count(),
                _ => 1,
            };
            if height > remaining {
                return i + 1;
            }
            remaining -= height;
        }
        first
    }

    pub fn set_first_row(&mut self, first: usize, shown: usize) -> Outcome {
        let position = self.scroll_position(shown);
        let first = first.min(position.last());
        // A multiline row can put the rendered top past the scrollbar's last
        // logical position. Repeating that position must not leave a draft.
        if first == position.first {
            return Outcome::None;
        }
        self.scroll = first;
        if self.first_for_selection(self.scroll, shown) != self.scroll {
            let end = self.scroll.saturating_add(shown.max(1));
            let target = (self.scroll..end.min(self.rows.len()))
                .find(|&i| self.selectable(i))
                .or_else(|| (0..self.rows.len()).rev().find(|&i| self.selectable(i)))
                .unwrap_or(0);
            return self.leave_to(target);
        }
        Outcome::None
    }

    pub fn sync_selected(&self) -> bool {
        self.selected_field()
            .is_some_and(|f| matches!(f.path.first(),Some(Seg::Key(k)) if k=="sync"))
    }

    pub fn selected_field(&self) -> Option<&Field> {
        match self.rows.get(self.selected) {
            Some(Row::Field(field)) => Some(field),
            _ => None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        let list = self
            .selected_field()
            .is_some_and(|field| field.control == Control::List);
        if let Some(input) = &mut self.editing {
            if list {
                input.insert_lines(text);
            } else {
                input.insert(text);
            }
            if self.selected_offers_suggestions() {
                self.refresh_suggestions(false);
            }
        }
    }

    pub(super) fn focus_hints(&self) -> Option<Vec<(String, String)>> {
        use crate::hintbar::{choice_hints, completion_hints, pairs};
        if self.searching() || self.choosing() {
            return Some(choice_hints());
        }
        if self.suggestions.is_open() {
            return Some(completion_hints());
        }
        self.editing.as_ref()?;
        let mut hints = pairs(&[("Ctrl+S", "validate/save")]);
        if self.selected_offers_suggestions() {
            hints.push(("Ctrl+Space".into(), "suggestions".into()));
        }
        if self.selected_field().is_some() {
            hints.push(("Tab".into(), "next field".into()));
        }
        Some(hints)
    }

    pub(super) fn choosing(&self) -> bool {
        self.editing.is_none() && self.selected_is_choice() && self.suggestions.is_open()
    }

    fn open_choice(&mut self) -> Outcome {
        if let Some(Field {
            control: Control::Choice(options),
            value,
            default,
            ..
        }) = self.selected_field().cloned()
        {
            let at = options
                .iter()
                .position(|v| v == value.as_ref().unwrap_or(&default))
                .unwrap_or(0);
            self.suggestions.choices(
                options
                    .into_iter()
                    .map(|value| robotou_core::suggest::Candidate {
                        label: value.clone(),
                        value,
                        folder: false,
                    }),
                at,
            );
        }
        Outcome::None
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> Outcome {
        let key = &robotou_core::suggest::form_key(*key);
        if self.searching() {
            return self.search_key(key);
        }
        if self.choosing() {
            return match self.suggestions.choice_key(key) {
                SuggestAction::Accept(candidate) => self.accept_suggestion(candidate),
                _ => Outcome::None,
            };
        }
        if self.editing.is_none()
            && self.selected_is_choice()
            && (key.code == KeyCode::Char(' ')
                || (key.code == KeyCode::Enter && key.modifiers.is_empty()))
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL)
        {
            return self.open_choice();
        }
        let offers = self.selected_offers_suggestions();
        if offers && key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            if self.location().is_some() {
                if self.editing.is_none() {
                    self.activate(1);
                } else {
                    self.suggest_location(true);
                }
                return Outcome::None;
            }
            if self
                .selected_field()
                .is_some_and(|f| matches!(f.control, Control::Usb(_)))
            {
                if self.editing.is_none() {
                    self.activate(1);
                }
                let typed = self.editing.as_ref().map(Input::string).unwrap_or_default();
                let usb_values = self.usb_values;
                self.suggestions
                    .request_values("", move || usb_values(&typed));
            } else {
                self.refresh_suggestions(false);
            }
            return Outcome::None;
        }
        if offers {
            match self.suggestions.key(key) {
                SuggestAction::Accept(candidate) => return self.accept_suggestion(candidate),
                SuggestAction::Consumed => return Outcome::None,
                SuggestAction::Ignored => {}
            }
        }
        let list_control = self
            .selected_field()
            .is_some_and(|field| field.control == Control::List);
        // Field navigation leaves an edit through the same validation as a click.
        // Command buttons (e.g. Add host) still require explicit submission.
        if self.editing.is_some()
            && self.selected_field().is_some()
            && matches!(
                key.code,
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down
            )
        {
            let by = if matches!(key.code, KeyCode::BackTab | KeyCode::Up) {
                -1
            } else {
                1
            };
            return self.step(by);
        }
        if let Some(input) = &mut self.editing {
            let mut edited = false;
            let old_cursor = input.cursor;
            match key.code {
                KeyCode::Esc => {
                    self.editing = None;
                    self.suggestions.close();
                }
                KeyCode::Enter
                    if list_control && !key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    input.insert_lines("\n");
                    edited = true;
                }
                KeyCode::Enter => return self.commit(),
                KeyCode::Backspace if input.cursor > 0 => {
                    input.cursor -= 1;
                    input.text.remove(input.cursor);
                    edited = true;
                }
                KeyCode::Delete if input.cursor < input.text.len() => {
                    input.text.remove(input.cursor);
                    edited = true;
                }
                KeyCode::Left => input.cursor = input.cursor.saturating_sub(1),
                KeyCode::Right => input.cursor = (input.cursor + 1).min(input.text.len()),
                KeyCode::Home => input.cursor = 0,
                KeyCode::End => input.cursor = input.text.len(),
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.insert(&c.to_string());
                    edited = true;
                }
                _ => return Outcome::Ignored,
            }
            if offers
                && (edited
                    || self
                        .editing
                        .as_ref()
                        .is_some_and(|i| i.cursor != old_cursor))
            {
                self.refresh_suggestions(false);
            }
            return Outcome::None;
        }
        if !matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
            self.armed = false;
        }
        match key.code {
            _ if robotou_core::keymap::control(key, 'f') => {
                self.start_search();
                Outcome::None
            }
            KeyCode::Char('[') => self.section_step(false),
            KeyCode::Char(']') => self.section_step(true),
            KeyCode::Up | KeyCode::BackTab => self.step(-1),
            KeyCode::Down | KeyCode::Tab => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Home => {
                let target = (0..self.rows.len())
                    .find(|&i| self.selectable(i))
                    .unwrap_or(0);
                self.leave_to(target)
            }
            KeyCode::End => self.step(isize::MAX),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(1),
            KeyCode::Right => self.cycle(1),
            KeyCode::Left => self.cycle(-1),
            KeyCode::Delete | KeyCode::Backspace => self.reset(),
            _ => Outcome::Ignored,
        }
    }

    fn accept_suggestion(&mut self, candidate: robotou_core::suggest::Candidate) -> Outcome {
        if matches!(
            self.rows.get(self.selected),
            Some(Row::Button(_, _, Button::AddHost))
        ) {
            if let Some(input) = &mut self.editing {
                if let Some(range) = add_host_destination(input) {
                    input.replace(range, &candidate.value);
                }
            }
            self.suggestions.close();
            return Outcome::None;
        }
        if let Some(field) = self.selected_field().cloned() {
            if matches!(field.control, Control::Choice(_)) && self.editing.is_none() {
                return self.choose_value(field, candidate.value);
            }
        }
        if let (Some(kind), Some(input)) = (self.location(), self.editing.as_mut()) {
            input.replace(kind.range(input), &candidate.value);
            self.suggestions.close();
            return Outcome::None;
        }
        self.editing = Some(Input::new(&candidate.value));
        if candidate.folder {
            self.refresh_suggestions(true);
        }
        Outcome::None
    }

    fn selected_is_choice(&self) -> bool {
        matches!(
            self.selected_field().map(|field| &field.control),
            Some(Control::Choice(_))
        )
    }

    fn selected_takes_path(&self) -> bool {
        matches!(
            self.selected_field().map(|field| field.path.as_slice()),
            Some([.., Seg::Key(key)]) if key == "api_key_file"
        )
    }

    fn location(&self) -> Option<Location> {
        Location::field(&self.selected_field()?.path)
    }
    fn suggest_location(&mut self, explicit: bool) {
        if let (Some(kind), Some(input)) = (self.location(), &self.editing) {
            let typed: String = input.text[kind.range(input)].iter().collect();
            self.suggestions
                .ranked_values(&typed, kind.candidates(input, explicit), false);
        }
    }

    fn selected_offers_suggestions(&self) -> bool {
        if matches!(
            self.rows.get(self.selected),
            Some(Row::Button(_, _, Button::AddHost))
        ) {
            return self.editing.is_some();
        }
        let Some(field) = self.selected_field() else {
            return false;
        };
        self.selected_takes_path()
            || self.location().is_some()
            || matches!(
                field.control,
                Control::Choice(_) | Control::Number(..) | Control::Words | Control::Usb(_)
            )
            || matches!(field.path.as_slice(), [.., Seg::Key(key)] if key == "api_key_env" || key == "destination")
    }

    fn refresh_suggestions(&mut self, after_folder: bool) {
        if self.location().is_some() {
            self.suggest_location(false);
            return;
        }
        if self.selected_takes_path() {
            self.refresh_path(after_folder);
            return;
        }
        let typed = self.editing.as_ref().map(Input::string).unwrap_or_default();
        if matches!(
            self.rows.get(self.selected),
            Some(Row::Button(_, _, Button::AddHost))
        ) {
            let Some((range, input)) = self
                .editing
                .as_ref()
                .and_then(|input| add_host_destination(input).map(|range| (range, input)))
            else {
                self.suggestions.close();
                return;
            };
            let current: String = input.text[range].iter().collect();
            let host_values = self.host_values;
            self.suggestions.request_values(&current, move || {
                host_values()
                    .into_iter()
                    .map(|value| robotou_core::suggest::Candidate {
                        label: value.clone(),
                        value,
                        folder: false,
                    })
                    .collect()
            });
            return;
        }
        let Some(field) = self.selected_field().cloned() else {
            return;
        };
        let values: Vec<String> = match field.control {
            Control::Choice(options) => options,
            // Only enumerate hardware on explicit Ctrl+Space.
            Control::Usb(_) => {
                self.suggestions.close();
                return;
            }
            Control::Words if !typed.contains(char::is_whitespace) => {
                let current = typed.clone();
                self.suggestions
                    .request_values(&current, executables_on_path);
                return;
            }
            Control::Words => {
                self.suggestions.close();
                return;
            }
            Control::Number(min, max) => {
                let mut values = vec![min.to_string(), max.to_string()];
                values.extend(field.value);
                values.extend(
                    (max - min <= 100)
                        .then(|| (min..=max).map(|n| n.to_string()))
                        .into_iter()
                        .flatten(),
                );
                values
            }
            _ if matches!(field.path.as_slice(), [.., Seg::Key(key)] if key == "api_key_env") => {
                std::env::vars().map(|(name, _)| name).collect()
            }
            _ if matches!(field.path.as_slice(), [.., Seg::Key(key)] if key == "destination") => {
                let configured: Vec<String> = self
                    .rows
                    .iter()
                    .filter_map(|row| match row {
                        Row::Field(other)
                            if matches!(other.path.as_slice(), [.., Seg::Key(key)] if key == "destination") => other.value.clone(),
                        _ => None,
                    })
                    .collect();
                let current = typed.clone();
                let host_values = self.host_values;
                self.suggestions.request_values(&current, move || {
                    configured
                        .into_iter()
                        .chain(host_values())
                        .map(|value| robotou_core::suggest::Candidate {
                            label: value.clone(),
                            value,
                            folder: false,
                        })
                        .collect()
                });
                return;
            }
            _ => Vec::new(),
        };
        self.suggestions.values(
            &typed,
            values
                .into_iter()
                .map(|value| robotou_core::suggest::Candidate {
                    label: value.clone(),
                    value,
                    folder: false,
                }),
        );
    }

    fn refresh_path(&mut self, after_folder: bool) {
        let Some(input) = &self.editing else {
            return;
        };
        let text = input.string();
        let cwd = std::env::current_dir().unwrap_or_default();
        if after_folder {
            self.suggestions.path_after_folder(&text, &cwd, false);
        } else {
            self.suggestions.path(&text, &cwd, false);
        }
    }

    pub fn poll(&mut self) -> bool {
        let text = self.editing.as_ref().map(Input::string).unwrap_or_default();
        self.suggestions.poll(&text)
    }

    /// Enter, Space or a click on the selected row.
    fn activate(&mut self, by: isize) -> Outcome {
        match self.rows.get(self.selected).cloned() {
            Some(Row::Field(field)) => match &field.control {
                Control::Toggle => Outcome::Change(
                    Change::Set(field.path.clone(), Value::from(!field.on)),
                    field.label.clone(),
                ),
                Control::Choice(_) => self.cycle(by),
                Control::Number(..)
                | Control::Text
                | Control::Words
                | Control::List
                | Control::Usb(_) => {
                    let now = field.value.clone().unwrap_or_default();
                    self.editing = Some(Input::new(&now));
                    self.suggest_location(true);
                    Outcome::None
                }
            },
            Some(Row::Button(_, _, Button::Command(id))) => Outcome::Run(id, Vec::new()),
            Some(Row::Button(_, _, Button::TestMcp(name))) => {
                Outcome::Run("plugins.test_mcp", vec![name])
            }
            Some(Row::Button(_, _, Button::AddonSettings { addon, view })) => {
                Outcome::Run("addon.settings", vec![addon, view])
            }
            Some(Row::Button(_, _, Button::RemoveMcp(name))) => {
                if !std::mem::replace(&mut self.armed, true) {
                    return Outcome::None;
                }
                Outcome::Change(Change::RemoveMcp(name.clone()), name)
            }
            Some(Row::Button(_, _, Button::AddHost | Button::AddMcp)) => {
                self.editing = Some(Input::default());
                Outcome::None
            }
            Some(Row::Button(_, label, Button::RemoveHost(i))) => {
                Outcome::Change(Change::RemoveHost(i), label)
            }
            _ => Outcome::None,
        }
    }

    /// ←/→ on a choice: the previous or next value.
    fn cycle(&mut self, by: isize) -> Outcome {
        let Some(field) = self.selected_field() else {
            return Outcome::Ignored;
        };
        let Control::Choice(options) = &field.control else {
            return Outcome::Ignored;
        };
        if options.is_empty() {
            return Outcome::None;
        }
        let now = field.value.as_deref().unwrap_or(&field.default);
        let at = options.iter().position(|o| o == now).unwrap_or(0) as isize;
        let len = options.len() as isize;
        let next = &options[(at + by).rem_euclid(len) as usize];
        self.choose_value(field.clone(), next.clone())
    }

    /// Delete on a setting: back to its default.
    fn reset(&mut self) -> Outcome {
        match self.selected_field() {
            Some(field) if field.path.is_empty() => {
                self.choose_value(field.clone(), field.default.clone())
            }
            Some(field) if field.value.is_some() => {
                let change = match &field.control {
                    Control::Usb(host) => {
                        Change::Usb(field.path.clone(), host.clone(), String::new())
                    }
                    _ => Change::Remove(field.path.clone()),
                };
                Outcome::Change(change, field.label.clone())
            }
            _ => Outcome::None,
        }
    }

    pub fn commit_pending(&mut self) -> Outcome {
        self.commit()
    }

    /// Enter after typing: the typed value, checked against the row's control.
    fn commit(&mut self) -> Outcome {
        self.suggestions.close();
        let Some(input) = self.editing.take() else {
            return Outcome::None;
        };
        let typed = input.string();
        if let Some(Row::Button(_, _, Button::AddHost)) = self.rows.get(self.selected) {
            let typed = typed.trim();
            let words: Vec<&str> = typed.split_whitespace().collect();
            let [id, destination, root] = words[..] else {
                self.editing = Some(input);
                return Outcome::Change(
                    Change::AddHost {
                        id: String::new(),
                        destination: String::new(),
                        root: String::new(),
                    },
                    String::new(),
                );
            };
            return Outcome::Change(
                Change::AddHost {
                    id: id.into(),
                    destination: destination.into(),
                    root: root.into(),
                },
                id.into(),
            );
        }
        if let Some(Row::Button(_, _, Button::AddMcp)) = self.rows.get(self.selected) {
            let words: Vec<String> = typed.split_whitespace().map(str::to_string).collect();
            let name = words.first().cloned().unwrap_or_default();
            // Kept for another try; once it is saved, the form is made again without it.
            self.editing = Some(input);
            return Outcome::Change(Change::AddMcp(words), name);
        }
        let Some(field) = self.selected_field().cloned() else {
            return Outcome::None;
        };
        if let Control::Usb(host) = field.control {
            if typed == field.value.as_deref().unwrap_or_default() {
                return Outcome::None;
            }
            if usb_ids(&typed).is_err() {
                self.editing = Some(input);
            }
            return Outcome::Change(Change::Usb(field.path, host, typed), field.label);
        }
        if field.control == Control::List {
            let strings = typed
                .split('\n')
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>();
            let change = if strings.is_empty() {
                Change::Remove(field.path)
            } else {
                Change::Set(
                    field.path,
                    Value::Array(strings.iter().cloned().map(Value::from).collect()),
                )
            };
            if strings.is_empty() || robotou_term::history::validate_patterns(&strings).is_ok() {
                return Outcome::Change(change, field.label);
            }
            self.editing = Some(input);
            return Outcome::Change(change, field.label);
        }
        let typed = typed.trim();
        if typed.is_empty() {
            return Outcome::Change(Change::Remove(field.path), field.label);
        }
        if calendar_setting(&field.path, typed).is_err() {
            self.editing = Some(input);
            return Outcome::Change(Change::Set(field.path, Value::from(typed)), field.label);
        }
        if field.path == path(&["ui", "launcher_order"])
            && crate::persist::parse_launcher_order(typed).is_err()
        {
            self.editing = Some(input);
            return Outcome::Change(Change::Set(field.path, Value::from(typed)), field.label);
        }
        let value = match field.control {
            Control::Number(..) => match typed.parse::<i64>() {
                Ok(n) => Value::from(n),
                Err(_) => {
                    // Kept for another try; the pane says why.
                    self.editing = Some(input);
                    return Outcome::Change(
                        Change::Set(field.path, Value::from(typed)),
                        field.label,
                    );
                }
            },
            Control::Words => {
                Value::Array(typed.split_whitespace().map(Value::from).collect::<Array>())
            }
            Control::List => unreachable!("list handled without trimming"),
            _ => Value::from(typed),
        };
        Outcome::Change(Change::Set(field.path, value), field.label)
    }

    pub fn handle_mouse(&mut self, ev: &MouseEvent) -> Outcome {
        if self.searching() {
            if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
                self.finish_search();
            }
            return Outcome::None;
        }
        if self.selected_offers_suggestions() {
            match self.suggestions.mouse(ev) {
                SuggestAction::Accept(candidate) => return self.accept_suggestion(candidate),
                SuggestAction::Consumed => return Outcome::None,
                SuggestAction::Ignored
                    if self.choosing() && matches!(ev.kind, MouseEventKind::Down(_)) =>
                {
                    self.suggestions.close();
                    return Outcome::None;
                }
                SuggestAction::Ignored => {}
            }
        }
        match ev.kind {
            MouseEventKind::ScrollDown => self.step(3),
            MouseEventKind::ScrollUp => self.step(-3),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(outcome) = self.sidebar_click(ev) {
                    return outcome;
                }
                let Some(&(_, row)) = self.targets.iter().find(|(y, _)| *y == ev.row) else {
                    return Outcome::None;
                };
                let again = row == self.selected;
                if !again {
                    self.armed = false;
                    let outcome = self.leave_to(row);
                    if !matches!(outcome, Outcome::None) || self.selected != row {
                        return outcome;
                    }
                }
                self.selected = row;
                // A click on the value (or a second click on the row) works it, as Enter does.
                let on_value = ev.column >= self.value_x;
                let quick = matches!(
                    self.rows.get(row),
                    Some(Row::Field(Field {
                        control: Control::Toggle | Control::Choice(_),
                        ..
                    }))
                );
                if (on_value && quick || again) && self.editing.is_none() {
                    if self.selected_is_choice() {
                        return self.open_choice();
                    }
                    return self.activate(1);
                }
                Outcome::None
            }
            _ => Outcome::None,
        }
    }

    /// Draws the form in `area`; `origin` is the pane's top-left, as clicks are given relative
    /// to it.
    pub fn render(&mut self, area: Rect, origin: (u16, u16), buf: &mut Buffer, focused: bool) {
        self.targets.clear();
        let area = self.render_sidebar(area, origin, buf);
        if area.height == 0 || area.width == 0 {
            return;
        }
        let dim = Style::default().fg(Color::DarkGray);
        let mut lines: Vec<Line> = Vec::new();
        let mut top = 0;
        if let Some(problem) = &self.problem {
            lines.push(Line::styled(
                format!(" {problem}"),
                Style::default().fg(Color::Yellow),
            ));
            top = 1;
        }
        let visible = (area.height as usize).saturating_sub(top);
        // A section jump or taller viewport can put the top beyond the bar's last page.
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(visible));
        if self.selected < self.scroll {
            self.scroll = self.selected;
            // Its heading too.
            if self.scroll > 0 && matches!(self.rows[self.scroll - 1], Row::Heading(_)) {
                self.scroll -= 1;
            }
        }
        self.scroll = self.first_for_selection(self.scroll, visible);
        self.value_x = (area.x + LABEL_WIDTH as u16).saturating_sub(origin.0);
        let mut suggestion_field = None;
        for i in self.scroll..self.rows.len() {
            let rendered = lines.len();
            if rendered >= visible {
                break;
            }
            let y = area.y + (top + rendered) as u16;
            let selected = i == self.selected;
            let mut continuation = Vec::new();
            let line = match &self.rows[i] {
                Row::Heading(text) => Line::styled(
                    format!(" {}", tr(text)),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Row::Field(field) => {
                    self.targets.push((y.saturating_sub(origin.1), i));
                    if selected && self.suggestions.is_open() {
                        suggestion_field = Some(Rect::new(
                            area.x + LABEL_WIDTH as u16,
                            y,
                            area.width.saturating_sub(LABEL_WIDTH as u16),
                            1,
                        ));
                    }
                    if field.control == Control::List {
                        let text = if selected {
                            self.editing
                                .as_ref()
                                .map(Input::string)
                                .or_else(|| field.value.clone())
                                .unwrap_or_default()
                        } else {
                            field.value.clone().unwrap_or_else(|| field.default.clone())
                        };
                        let mut values = text.split('\n');
                        let first = values.next().unwrap_or_default();
                        let mut first_field = field.clone();
                        first_field.value = (!first.is_empty()).then(|| first.to_string());
                        let first_input =
                            (selected && self.editing.is_some()).then(|| Input::new(first));
                        let line = field_line(
                            &first_field,
                            selected,
                            focused,
                            first_input.as_ref(),
                            area.width,
                        );
                        for value in values.take(visible.saturating_sub(lines.len() + 1)) {
                            continuation.push(Line::from(format!(
                                "{}{}",
                                " ".repeat(LABEL_WIDTH),
                                value
                            )));
                        }
                        line
                    } else {
                        field_line(field, selected, focused, self.editing.as_ref(), area.width)
                    }
                }
                Row::Button(text, _, button) => {
                    self.targets.push((y.saturating_sub(origin.1), i));
                    let mut spans = vec![Span::styled(
                        format!("   {}", tr(text)),
                        if selected {
                            Style::default().fg(Color::Black).bg(Color::Cyan)
                        } else {
                            Style::default().fg(Color::Cyan)
                        },
                    )];
                    if let (true, Some(asks), Some(input)) =
                        (selected, button.asks(), &self.editing)
                    {
                        spans.push(Span::raw("  "));
                        spans.extend(input_spans(input));
                        spans.push(Span::styled(format!("  {}", tr(asks)), dim));
                    }
                    if selected && self.suggestions.is_open() {
                        suggestion_field = Some(Rect::new(
                            area.x + LABEL_WIDTH as u16,
                            y,
                            area.width.saturating_sub(LABEL_WIDTH as u16),
                            1,
                        ));
                    }
                    if selected && self.armed {
                        spans.push(Span::styled(
                            format!("  {}", tr("Enter again removes it from config.toml")),
                            Style::default().fg(Color::Yellow),
                        ));
                    }
                    Line::from(spans)
                }
            };
            lines.push(line);
            lines.extend(continuation);
        }
        Paragraph::new(lines).render(area, buf);
        if let Some(field) = suggestion_field {
            let screen = Rect::new(
                origin.0,
                origin.1,
                area.right().saturating_sub(origin.0),
                area.bottom().saturating_sub(origin.1),
            );
            self.suggestions.render(screen, field, origin, buf);
        }
    }

    /// The keys, for the pane's hint line.
    pub fn keys(&self) -> String {
        if self.searching() {
            return t!("↑↓ Matches · Enter select · Esc cancel");
        }
        if let Some(hints) = self.suggestions.hints() {
            return hints;
        }
        if self.editing.is_some() {
            return if self
                .selected_field()
                .is_some_and(|field| field.control == Control::List)
            {
                t!("Enter inserts a line · Ctrl+Enter finishes · Esc cancels")
            } else {
                t!("Ctrl+S/Enter save · Esc cancel")
            };
        }
        t!("Space choose/toggle · Ctrl+S save · Esc back · Del default · c config · k keys · p provider")
    }
}

fn input_spans(input: &Input) -> Vec<Span<'static>> {
    let before: String = input.text[..input.cursor].iter().collect();
    let at: String = input
        .text
        .get(input.cursor)
        .map_or(" ".to_string(), |c| c.to_string());
    let after: String = input
        .text
        .get(input.cursor + 1..)
        .unwrap_or_default()
        .iter()
        .collect();
    let field = Style::default().bg(Color::DarkGray).fg(Color::White);
    vec![
        Span::styled(before, field),
        Span::styled(at, robotou_core::caret::on(field)),
        Span::styled(after, field),
    ]
}

fn field_line(
    field: &Field,
    selected: bool,
    focused: bool,
    editing: Option<&Input>,
    width: u16,
) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let label_style = if selected && focused {
        Style::default().fg(Color::Black).bg(Color::Cyan)
    } else if selected {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    };
    let mut spans = vec![Span::styled(
        format!(
            " {}",
            pad(&fit(tr(&field.label), LABEL_WIDTH - 2), LABEL_WIDTH - 1)
        ),
        label_style,
    )];
    if let (true, Some(input)) = (selected, editing) {
        spans.extend(input_spans(input));
        let hint = if field.control == Control::List {
            tr("Enter inserts a line · Ctrl+Enter finishes · Esc cancels")
        } else {
            tr("Enter saves · Esc cancels")
        };
        spans.push(Span::styled(format!("  {hint}"), dim));
        return Line::from(spans);
    }
    let set = field.value.is_some();
    let shown = field.value.clone().unwrap_or_else(|| field.default.clone());
    let value = match &field.control {
        Control::Toggle => {
            if field.on {
                format!("[x] {}", tr("on"))
            } else {
                format!("[ ] {}", tr("off"))
            }
        }
        Control::Choice(_) => format!("▾ {shown}"),
        _ if shown.is_empty() => "—".to_string(),
        _ => shown,
    };
    let value_style = if set {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let note = if set {
        String::new()
    } else {
        format!(" ({})", tr("default"))
    };
    let value_text = fit(&format!("{value}{note}"), VALUE_WIDTH - 1);
    let value_width = value_text.width();
    let (value_part, note_part) = if note.is_empty() || !value_text.ends_with(&note) {
        (value_text, String::new())
    } else {
        let cut = value_text.len() - note.len();
        (value_text[..cut].to_string(), note)
    };
    spans.push(Span::styled(value_part, value_style));
    spans.push(Span::styled(note_part, dim));
    spans.push(Span::raw(
        " ".repeat(VALUE_WIDTH.saturating_sub(value_width)),
    ));
    let room = (width as usize).saturating_sub(LABEL_WIDTH + VALUE_WIDTH);
    spans.push(Span::styled(fit(tr(field.help), room), dim));
    Line::from(spans)
}

/// `text` cut to `width` cells, with `…` when cut.
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// The value at `path` in a parsed file.
fn lookup<'a>(table: &'a toml::Table, path: &[Seg]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    let Seg::Key(key) = first else { return None };
    let mut value = table.get(key)?;
    for seg in rest {
        value = match seg {
            Seg::Key(k) => value.get(k)?,
            Seg::Index(i) => value.as_array()?.get(*i)?,
        };
    }
    Some(value)
}

fn shown(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => s.clone(),
        toml::Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    }
}

/// A fixed setting: `(section, key, control, default)`.
type Fixed = (&'static str, &'static str, Control, &'static str);

fn fixed() -> Vec<(&'static str, Vec<Fixed>)> {
    let choice =
        |options: &[&str]| Control::Choice(options.iter().map(|s| s.to_string()).collect());
    vec![
        (
            "Appearance and language",
            vec![
                ("ui", "language", choice(&["auto", "en", "zh-CN"]), "auto"),
                ("ui", "hints", choice(&["smart", "always", "off"]), "smart"),
                ("ui", "scrollbars", choice(&["auto", "off"]), "auto"),
                ("ui", "tooltips", Control::Toggle, "true"),
                ("desktop", "autostart", Control::Toggle, "false"),
                ("desktop", "calendar_wallpaper", Control::Toggle, "true"),
                (
                    "desktop",
                    "calendar_plain_double_click",
                    Control::Toggle,
                    "false",
                ),
                ("desktop", "world_clocks", Control::Text, ""),
                ("desktop", "weather_city", Control::Text, ""),
                ("desktop", "integrated_titlebar", Control::Toggle, "true"),
                ("mail", "remote_images", Control::Toggle, "true"),
            ],
        ),
        (
            "Keys",
            vec![(
                "keys",
                "preset",
                choice(&["jetbrains", "vscode", "mac"]),
                "jetbrains",
            )],
        ),
        (
            "Agent",
            vec![
                // The providers are filled in from the file.
                ("agent", "provider", Control::Choice(Vec::new()), "claude"),
                (
                    "agent",
                    "effort",
                    choice(&robotou_agent::config::EFFORTS),
                    "medium",
                ),
                ("agent", "max_tool_rounds", Control::Number(1, 100), ""),
                ("agent", "show_pages", Control::Toggle, "true"),
            ],
        ),
        (
            "Files",
            vec![
                ("files", "icons", Control::Toggle, "true"),
                ("files", "watch", Control::Toggle, "true"),
            ],
        ),
        (
            "Terminal",
            vec![
                ("terminal", "keep_running", Control::Toggle, "true"),
                ("terminal", "suggestions", Control::Toggle, "true"),
                ("terminal", "history_exclude", Control::List, ""),
            ],
        ),
        (
            "Updates",
            vec![
                ("update", "check", Control::Toggle, "true"),
                ("update", "auto", Control::Toggle, "false"),
                (
                    "update",
                    "server",
                    Control::Choice(vec!["ask".into(), "always".into(), "never".into()]),
                    "ask",
                ),
            ],
        ),
        ("Web", vec![("browser", "search_url", Control::Text, "")]),
        ("File previews", vec![]),
        (
            "Vault",
            vec![("vault", "remember", Control::Toggle, "true")],
        ),
        (
            "Automatic sync",
            vec![
                ("sync", "enabled", Control::Toggle, "false"),
                ("sync", "startup", Control::Toggle, "true"),
                ("sync", "retry", Control::Toggle, "true"),
                ("sync", "mail", Control::Toggle, "false"),
                ("sync", "mail_minutes", Control::Number(1, 1440), "1"),
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                ("sync", "mail_desktop", Control::Toggle, "false"),
                ("sync", "calendar", Control::Toggle, "false"),
                ("sync", "calendar_minutes", Control::Number(1, 1440), "5"),
                ("sync", "todo", Control::Toggle, "false"),
                ("sync", "todo_minutes", Control::Number(1, 1440), "5"),
            ],
        ),
        (
            "Status bar",
            vec![
                ("ui", "status_metrics", Control::Toggle, "true"),
                ("ui", "status_metrics_interval", Control::Number(1, 60), "2"),
                ("ui", "status_metrics_cpu", Control::Toggle, "true"),
                ("ui", "status_metrics_temperature", Control::Toggle, "true"),
                ("ui", "status_metrics_mem", Control::Toggle, "true"),
                ("ui", "status_metrics_disk", Control::Toggle, "true"),
                ("ui", "status_metrics_io", Control::Toggle, "true"),
                ("ui", "status_metrics_net", Control::Toggle, "true"),
                ("ui", "status_metrics_battery", Control::Toggle, "true"),
                ("ui", "status_metrics_rtt", Control::Toggle, "true"),
            ],
        ),
    ]
}

/// Names and descriptions for global search. Never read profile values here.
pub(crate) fn fixed_fields() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    fixed().into_iter().flat_map(|(heading, fields)| {
        fields
            .into_iter()
            .map(move |(section, key, _, _)| (heading, section, key))
    })
}

/// What each fixed setting does.
pub fn help_of(section: &str, key: &str) -> &'static str {
    match (section, key) {
        ("desktop","weather_city")=>"Weather city · sent to Open-Meteo · clear to disable",
        ("desktop","world_clocks")=>"World clocks · up to two zones, e.g. Europe/London,Asia/Tokyo",
        ("desktop","autostart")=>"Launch Robotou at login",
        ("desktop","calendar_wallpaper")=>"Show desktop calendar (restart)",
        ("desktop","calendar_plain_double_click")=>"Allow double-click without Ctrl on desktop calendar",
        ("desktop","integrated_titlebar")=>"Integrated Linux title bar (restart)",
        ("mail","remote_images")=>"Load remote HTTPS images in mail (restart)",
        ("ui", "language") => "Language of robotou's text: auto, en, zh-CN",
        ("terminal", "suggestions") => "Shell-confirmed terminal suggestions and command recording",
        ("terminal", "history_exclude") => "Command globs never kept in robotou terminal history",
        ("ui", "hints") => "Key hints row: smart (learns), always or off",
        ("ui", "scrollbars") => "Vertical scrollbars when content does not fit: auto or off",
        ("ui", "tooltips") => "Tooltips when the pointer rests on a button, tab or status item",
        ("ui", "status_metrics") => "Show live host telemetry on the second row of the status bar",
        ("ui", "status_metrics_interval") => "Host telemetry refresh interval in seconds (1 to 60)",
        ("ui", "status_metrics_cpu") => "Show target host CPU usage in the status bar",
        ("ui", "status_metrics_mem") => "Show target host memory usage in the status bar",
        ("ui", "status_metrics_temperature") => "Show CPU temperature when available",
        ("ui", "status_metrics_disk") => "Show usage of the workspace disk",
        ("ui", "status_metrics_io") => "Show target host disk read/write rate in the status bar",
        ("ui", "status_metrics_net") => "Show target host network RX/TX rate in the status bar",
        ("ui", "status_metrics_battery") => "Show battery level when a battery is present",
        ("ui", "status_metrics_rtt") => "Show remote connection latency and quality on remote workspaces",
        ("keys", "preset") => "Key preset: jetbrains (default), vscode or mac",
        ("agent", "provider") => "The agent's provider: claude, ollama, …",
        ("agent", "effort") => "How hard the agent thinks: low to max",
        ("agent", "max_tool_rounds") => "Most tool rounds the agent takes for one reply",
        ("agent", "show_pages") => "Show web pages the agent reads",
        ("browser", "search_url") => "Address the browser searches with",
        ("update", "check") => "Look for a newer build once a day",
        ("update", "auto") => "Install a newer build by itself",
        ("update", "server") => {
            "A host's older robotou server, after connecting: ask to upgrade it, upgrade it when it runs no terminals, or leave it"
        }
        ("files", "icons") => "Icons before names in the files tree",
        ("files", "watch") => "The files tree follows changes on disk and on the host",
        ("terminal", "keep_running") => "Keep shells running after robotou quits",
        ("sync", "enabled") => "Enable automatic sync while robotou runs",
        ("sync", "startup") => "Sync on startup or when enabled",
        ("sync", "retry") => "Retry early after a connection failure",
        ("sync", "mail") => "Refresh unlocked mail folders",
        ("sync", "mail_minutes") => "Mail interval (minutes)",
        ("sync","mail_desktop")=>"Desktop mail notifications",
        ("sync", "calendar") => "Outlook calendar · authorize in Sync options",
        ("sync", "calendar_minutes") => "Calendar interval (minutes)",
        ("sync", "todo") => "Microsoft To Do · authorize in Sync options",
        ("sync", "todo_minutes") => "To Do interval (minutes)",
        ("vault", "remember") => "Remember the 2FA and mail passphrase",
        _ => "",
    }
}

/// The form's rows for a parsed file (`text` is the same file, for the providers it names).
fn rows(table: &toml::Table, text: &str) -> Vec<Row> {
    let mut out = Vec::new();
    for (heading, fields) in fixed() {
        out.push(Row::Heading(heading));
        for (section, key, mut control, default) in fields {
            let at = path(&[section, key]);
            let set = lookup(table, &at);
            let mut default = default.to_string();
            if (section, key) == ("agent", "provider") {
                let names: Vec<String> = robotou_agent::config::AgentSettings::from_toml(text)
                    .map(|(_, list)| {
                        list.into_iter()
                            .filter(robotou_agent::provider::source_available)
                            .map(|cfg| cfg.name)
                            .collect()
                    })
                    .unwrap_or_default();
                if !names.contains(&default) {
                    default = names.first().cloned().unwrap_or_default();
                }
                control = Control::Choice(names);
            }
            if (section, key) == ("agent", "max_tool_rounds") {
                default = robotou_agent::config::AgentSettings::default()
                    .max_tool_rounds
                    .to_string();
            }
            if (section, key) == ("browser", "search_url") {
                default = robotou_browser::pane::Settings::default().search_url;
            }
            let on = match set {
                Some(toml::Value::Boolean(on)) => *on,
                _ => default == "true",
            };
            let list_control = matches!(control, Control::List);
            out.push(Row::Field(Field {
                path: at,
                label: key.to_string(),
                help: help_of(section, key),
                control,
                default,
                value: set.map(|value| {
                    if (section, key) == ("ui", "language") {
                        if let Some(code) = value.as_str() {
                            return robotou_core::i18n::normalize_setting(code).to_string();
                        }
                    }
                    if list_control {
                        value
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .map(|item| {
                                        item.as_str()
                                            .map_or_else(|| item.to_string(), str::to_string)
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_else(|| shown(value))
                    } else {
                        shown(value)
                    }
                }),
                on,
            }));
        }
        if heading == "Automatic sync" {
            for (label, command) in [
                ("Sync selected modules now", "sync.now"),
                ("Retry failed sync modules", "sync.retry"),
                ("Sync history", "sync.history"),
            ] {
                out.push(Row::Button(label, String::new(), Button::Command(command)));
            }
        } else if heading == "Agent" {
            out.push(Row::Button(
                "Set up an agent provider…",
                String::new(),
                Button::Command("settings.providers"),
            ));
        } else if heading == "File previews" {
            out.push(Row::Button(
                "Edit extension commands in config.toml…",
                String::new(),
                Button::Command("settings.config"),
            ));
        }
    }

    out.push(Row::Heading("Language servers"));
    let install_path = path(&["lsp", "install"]);
    out.push(Row::Field(Field {
        value: lookup(table, &install_path).map(shown),
        path: install_path,
        label: tr("Install missing servers").to_string(),
        help: "Ask once per project, always install on file open, or never install",
        control: Control::Choice(vec!["ask".into(), "always".into(), "never".into()]),
        default: "ask".into(),
        on: false,
    }));
    let root = path(&["lsp", "install_root"]);
    out.push(Row::Field(Field {
        value: lookup(table, &root).map(shown),
        path: root,
        label: tr("LSP installation root").to_string(),
        help: "Absolute folder on this host; restart to apply. Empty uses the default",
        control: Control::Text,
        default: String::new(),
        on: false,
    }));
    let defaults = robotou_lsp::LspConfig::defaults();
    let mut languages: Vec<String> = defaults.languages().map(|(l, _)| l.to_string()).collect();
    if let Some(toml::Value::Table(lsp)) = table.get("lsp") {
        for name in lsp
            .keys()
            .filter(|name| !matches!(name.as_str(), "install" | "install_root"))
        {
            if !languages.contains(name) {
                languages.push(name.clone());
            }
        }
    }
    languages.sort();
    let collapsed = tr("Auto-detect").to_owned();
    out.push(Row::Field(Field {
        path: Vec::new(),
        label: tr("Language overrides").to_string(),
        help: "Choose a language to edit its server. Detection stays automatic.",
        control: Control::Choice(
            std::iter::once(collapsed.clone())
                .chain(languages.iter().cloned())
                .collect(),
        ),
        default: collapsed,
        value: None,
        on: false,
    }));
    for language in languages {
        let base = defaults
            .languages()
            .find(|(l, _)| *l == language)
            .map(|(_, command)| command.join(" "));
        let enabled_path = path(&["lsp", &language, "enabled"]);
        let enabled = lookup(table, &enabled_path);
        out.push(Row::Field(Field {
            path: enabled_path,
            label: language.clone(),
            help: "Language server on",
            control: Control::Toggle,
            default: "true".into(),
            value: enabled.map(shown),
            on: enabled.and_then(toml::Value::as_bool).unwrap_or(true),
        }));
        let managed = robotou_lsp::install::spec(&language).is_some_and(|spec| {
            !matches!(spec.method, robotou_lsp::install::InstallMethod::Manual(_))
        });
        if managed {
            let install_path = path(&["lsp", &language, "install"]);
            let install = lookup(table, &install_path);
            out.push(Row::Field(Field {
                path: install_path,
                label: format!("  {}", tr("Install automatically")),
                help: "Allow robotou to offer or install this default server",
                control: Control::Toggle,
                default: "true".into(),
                value: install.map(shown),
                on: install.and_then(toml::Value::as_bool).unwrap_or(true),
            }));
        }
        let command_path = path(&["lsp", &language, "command"]);
        out.push(Row::Field(Field {
            value: lookup(table, &command_path).map(shown),
            path: command_path,
            label: format!("  {}", tr("command")),
            help: if managed {
                "Its command and arguments"
            } else {
                "Uses a language server from PATH on the project host"
            },
            control: Control::Words,
            default: base.unwrap_or_default(),
            on: false,
        }));
    }

    out.push(Row::Heading("Add-ons"));
    let order = path(&["ui", "launcher_order"]);
    out.push(Row::Field(Field {
        value: lookup(table, &order).map(shown),
        path: order,
        label: tr("Launcher order").to_string(),
        help: "Space-separated IDs, e.g. db mail otp calendar todo. Settings stays last.",
        control: Control::Text,
        default: "db mail otp".into(),
        on: false,
    }));
    for descriptor in crate::addons::descriptors() {
        let enabled_path = path(&["addons", descriptor.id.as_str(), "enabled"]);
        let enabled = lookup(table, &enabled_path);
        let default = crate::addons::default_enabled(descriptor.id.as_str());
        out.push(Row::Field(Field {
            path: enabled_path,
            label: tr(descriptor.title).to_string(),
            help: if descriptor.id.as_str() == "quark" {
                "Open Quark Drive in File and scan with the Quark app. Unmount before disabling."
            } else {
                "Bundled add-on enabled for this profile"
            },
            control: Control::Toggle,
            default: default.to_string(),
            value: enabled.map(shown),
            on: enabled.and_then(toml::Value::as_bool).unwrap_or(default),
        }));
        if descriptor.id.as_str() == "quark" {
            let mount = path(&["addons", "quark", "auto_mount"]);
            let value = lookup(table, &mount);
            out.push(Row::Field(Field {
                path: mount,
                label: tr("Mount Quark Drive at .drive").to_owned(),
                help: "After sign-in, mount Robotou/<workspace name> read-write. Same-name workspaces share files, including over SSH.",
                control: Control::Toggle,
                default: "false".into(),
                value: value.map(shown),
                on: value.and_then(toml::Value::as_bool).unwrap_or(false),
            }));
        }
        for contribution in descriptor.settings {
            out.push(Row::Button(
                contribution.title,
                String::new(),
                Button::AddonSettings {
                    addon: descriptor.id.to_string(),
                    view: contribution.id.to_string(),
                },
            ));
        }
    }

    out.push(Row::Heading("Advanced features"));
    let usb_enabled = crate::addons::usb_configured(table);
    let at = path(&["advanced", "usb_mapping"]);
    let value = lookup(table, &at);
    out.push(Row::Field(Field {
        path: at,
        label: tr("USB mapping").to_string(),
        help: "Show USB devices in File and remote host settings. Turning off stops sharing.",
        control: Control::Toggle,
        default: "false".into(),
        value: value.map(shown),
        on: value.and_then(toml::Value::as_bool).unwrap_or(false),
    }));

    out.push(Row::Heading("Plugins"));
    out.push(Row::Button(
        "Built-in plugins",
        String::new(),
        Button::Command("plugins.builtin"),
    ));
    out.push(Row::Button(
        "Plugins: list, enable, disable…",
        String::new(),
        Button::Command("plugins.list"),
    ));
    if let Some(toml::Value::Table(mcp)) = table.get("mcp") {
        for name in mcp.keys() {
            let enabled_path = path(&["mcp", name, "enabled"]);
            let enabled = lookup(table, &enabled_path);
            out.push(Row::Field(Field {
                path: enabled_path,
                label: format!("MCP {name}"),
                help: "MCP server on: started with robotou, its tools offered to the agent",
                control: Control::Toggle,
                default: "true".into(),
                value: enabled.map(shown),
                on: enabled.and_then(toml::Value::as_bool).unwrap_or(true),
            }));
            // Reached over HTTP, or run here.
            let url_path = path(&["mcp", name, "url"]);
            let over_http = lookup(table, &url_path).is_some();
            let (at, label, help, control) = if over_http {
                (url_path, tr("address"), "Its address", Control::Text)
            } else {
                (
                    path(&["mcp", name, "command"]),
                    tr("command"),
                    "Its command and arguments",
                    Control::Words,
                )
            };
            out.push(Row::Field(Field {
                value: lookup(table, &at).map(shown),
                path: at,
                label: format!("  {label}"),
                help,
                control,
                default: String::new(),
                on: false,
            }));
            let keys = [
                (
                    "api_key_env",
                    "The variable that holds its key, if it wants one (not the key)",
                ),
                (
                    "api_key_file",
                    "The file that holds its key, if it wants one (not the key)",
                ),
            ];
            for (key, help) in keys.into_iter().filter(|_| over_http) {
                let at = path(&["mcp", name, key]);
                out.push(Row::Field(Field {
                    value: lookup(table, &at).map(shown),
                    path: at,
                    label: format!("  {key}"),
                    help,
                    control: Control::Text,
                    default: String::new(),
                    on: false,
                }));
            }
            out.push(Row::Button(
                "Test this server",
                name.clone(),
                Button::TestMcp(name.clone()),
            ));
            out.push(Row::Button(
                "Remove this server",
                name.clone(),
                Button::RemoveMcp(name.clone()),
            ));
        }
    }
    out.push(Row::Button(
        "Add an MCP server…",
        String::new(),
        Button::AddMcp,
    ));

    out.push(Row::Heading("Remote hosts"));
    let hosts = lookup(table, &path(&["remote", "hosts"]))
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (i, host) in hosts.iter().enumerate() {
        let id = host
            .get("id")
            .and_then(toml::Value::as_str)
            .unwrap_or("?")
            .to_string();
        for (key, help) in [
            (
                "destination",
                "What ssh connects to: user@host or a Host of ~/.ssh/config",
            ),
            ("root", "The project folder on the host"),
            ("usb", "Ctrl+Space selects USB models. Saving allows future mapping attempts for each VID:PID. Forwarding is inactive."),
        ] {
            if key == "usb" && !usb_enabled {
                continue;
            }
            let at = vec![
                Seg::Key("remote".into()),
                Seg::Key("hosts".into()),
                Seg::Index(i),
                Seg::Key(key.into()),
            ];
            out.push(Row::Field(Field {
                value: lookup(table, &at).map(shown),
                path: at,
                label: format!("{id} · {key}"),
                help,
                control: if key == "usb" { Control::Usb(Box::new(host.clone())) } else { Control::Text },
                default: String::new(),
                on: false,
            }));
        }
        out.push(Row::Button("Remove this host", id, Button::RemoveHost(i)));
    }
    out.push(Row::Button("Add a host…", String::new(), Button::AddHost));

    out.push(Row::Heading("As text"));
    out.push(Row::Button(
        "Edit config.toml as text",
        String::new(),
        Button::Command("settings.config"),
    ));
    out.push(Row::Button(
        "Edit keymap.toml (key bindings)",
        String::new(),
        Button::Command("settings.keymap"),
    ));
    out
}

/// The table at `segs` under `root`, made (as a header that only shows with keys in it) when it
/// is missing.
fn table_at<'a>(root: &'a mut Table, segs: &[Seg]) -> Result<&'a mut Table> {
    let mut table = root;
    let mut i = 0;
    while i < segs.len() {
        let Seg::Key(key) = &segs[i] else {
            bail!(t!(
                "this setting cannot be changed here: edit config.toml as text"
            ));
        };
        if let Some(Seg::Index(n)) = segs.get(i + 1) {
            table = table
                .get_mut(key)
                .and_then(Item::as_array_of_tables_mut)
                .and_then(|list| list.get_mut(*n))
                .context(t!("that entry is no longer in config.toml"))?;
            i += 2;
        } else {
            if !table.contains_key(key) {
                let mut new = Table::new();
                // Only the innermost table gets a header: `[lsp.rust]`, not `[lsp]` too.
                new.set_implicit(true);
                table.insert(key, Item::Table(new));
            }
            table = table.get_mut(key).and_then(Item::as_table_mut).context(t!(
                "this setting cannot be changed here: edit config.toml as text"
            ))?;
            i += 1;
        }
    }
    Ok(table)
}

/// Every text the form draws through `tr`, for the translation check.
#[cfg(test)]
pub fn chrome() -> Vec<&'static str> {
    let mut out = vec!["default", "command", "address", "on", "off"];
    out.push("Enter again removes it from config.toml");
    let hosts: toml::Table = "[[remote.hosts]]\nid = 'h'\ndestination = 'd'\nroot = '/'\n[mcp.a]\ncommand = ['a']\n[mcp.b]\nurl = 'https://b'\n"
        .parse()
        .unwrap();
    for row in rows(&hosts, "") {
        match row {
            Row::Heading(text) => out.push(text),
            Row::Field(field) => out.push(field.help),
            Row::Button(text, _, button) => {
                out.push(text);
                out.extend(button.asks());
            }
        }
    }
    out.retain(|text| !text.is_empty());
    out.sort_unstable();
    out.dedup();
    out
}

fn usb_ids(typed: &str) -> Result<Array> {
    let mut seen = std::collections::HashSet::new();
    let mut ids = Array::new();
    for word in typed.split_whitespace() {
        let id = robotou_usb::UsbId::parse(word).map_err(|_| {
            anyhow::anyhow!(t!("Enter USB models as VID:PID, for example 0483:374b"))
        })?;
        if !seen.insert(id) {
            bail!(t!("This USB model is already listed"));
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

fn calendar_setting(at: &[Seg], typed: &str) -> Result<()> {
    if at == path(&["desktop", "world_clocks"]) && !typed.trim().is_empty() {
        let mut zones = Vec::new();
        for item in typed.split(',') {
            let zone = item.trim().parse::<chrono_tz::Tz>().ok();
            if zone.is_none() || zones.contains(&zone) || zones.len() >= 2 {
                bail!(t!(
                    "Enter up to two distinct time zones, e.g. Asia/Tokyo,Europe/London"
                ));
            }
            zones.push(zone);
        }
    }
    if at == path(&["desktop", "weather_city"])
        && (typed.chars().count() > 80 || typed.chars().any(char::is_control))
    {
        bail!(t!("Enter a city name of up to 80 characters."));
    }
    Ok(())
}
/// `text` with `change` made, comments and everything else kept.
pub fn apply(text: &str, change: &Change) -> Result<String> {
    if let Change::Set(at, value) = change {
        calendar_setting(at, value.as_str().unwrap_or(""))?;
    }
    let mut doc: DocumentMut = text.parse().map_err(|_| {
        anyhow::anyhow!(t!(
            "config.toml is not valid TOML: edit it as text (c) to see where"
        ))
    })?;
    match change {
        Change::Usb(at, expected, typed) => {
            let parent = &at[..at.len() - 1];
            let parsed: toml::Table = text.parse()?;
            if lookup(&parsed, parent) != Some(expected.as_ref()) {
                bail!(t!(
                    "Host settings changed. Reload before editing USB models."
                ));
            }
            let ids = usb_ids(typed)?;
            let table = table_at(doc.as_table_mut(), parent)?;
            if ids.is_empty() {
                table.remove("usb");
            } else {
                table.insert("usb", Item::Value(Value::Array(ids)));
            }
        }
        Change::Set(at, value) => {
            let (Some(Seg::Key(key)), parent) = (at.last(), &at[..at.len() - 1]) else {
                bail!(t!(
                    "this setting cannot be changed here: edit config.toml as text"
                ));
            };
            let table = table_at(doc.as_table_mut(), parent)?;
            table.set_implicit(false);
            table.insert(key, Item::Value(value.clone()));
        }
        Change::Remove(at) => {
            let (Some(Seg::Key(key)), parent) = (at.last(), &at[..at.len() - 1]) else {
                bail!(t!(
                    "this setting cannot be changed here: edit config.toml as text"
                ));
            };
            let parsed: toml::Table = text.parse().unwrap_or_default();
            if lookup(&parsed, at).is_some() {
                table_at(doc.as_table_mut(), parent)?.remove(key);
            }
        }
        Change::AddHost {
            id,
            destination,
            root,
        } => {
            if id.is_empty() {
                bail!(t!("type the host as: id destination root (for example dev me@server /home/me/project)"));
            }
            let remote = table_at(doc.as_table_mut(), &path(&["remote"]))?;
            if !remote.contains_key("hosts") {
                remote.insert("hosts", Item::ArrayOfTables(ArrayOfTables::new()));
            }
            let hosts = remote
                .get_mut("hosts")
                .and_then(Item::as_array_of_tables_mut)
                .context(t!(
                    "this setting cannot be changed here: edit config.toml as text"
                ))?;
            let mut host = Table::new();
            host.insert("id", toml_edit::value(id.as_str()));
            host.insert("destination", toml_edit::value(destination.as_str()));
            host.insert("root", toml_edit::value(root.as_str()));
            hosts.push(host);
        }
        Change::RemoveHost(i) => {
            let remote = table_at(doc.as_table_mut(), &path(&["remote"]))?;
            let hosts = remote
                .get_mut("hosts")
                .and_then(Item::as_array_of_tables_mut)
                .context(t!("that entry is no longer in config.toml"))?;
            if *i >= hosts.len() {
                bail!(t!("that entry is no longer in config.toml"));
            }
            hosts.remove(*i);
            if hosts.is_empty() {
                remote.remove("hosts");
            }
        }
        Change::AddMcp(words) => {
            let [name, rest @ ..] = &words[..] else {
                bail!(t!(
                    "type the server as: name command arguments, or name https://address"
                ));
            };
            let is_url = |w: &String| w.starts_with("https://") || w.starts_with("http://");
            if rest.is_empty() || (is_url(&rest[0]) && rest.len() > 1) {
                bail!(t!(
                    "type the server as: name command arguments, or name https://address"
                ));
            }
            if doc.get("mcp").and_then(|mcp| mcp.get(name)).is_some() {
                bail!(t!("there is an MCP server named {name} already", name));
            }
            let server = table_at(doc.as_table_mut(), &path(&["mcp", name]))?;
            server.set_implicit(false);
            if is_url(&rest[0]) {
                server.insert("url", toml_edit::value(rest[0].as_str()));
            } else {
                let command: Array = rest.iter().map(String::as_str).collect();
                server.insert("command", toml_edit::value(command));
            }
        }
        Change::RemoveMcp(name) => {
            doc.get_mut("mcp")
                .and_then(Item::as_table_like_mut)
                .and_then(|mcp| mcp.remove(name))
                .context(t!("that entry is no longer in config.toml"))?;
        }
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str =
        "[advanced]\nusb_mapping=true\n[[remote.hosts]]\nid='dev'\ndestination='lab'\nroot='/work' # keep\nusb=['1234:abcd']\n";

    #[test]
    fn advanced_switches_preserve_host_models_and_hide_the_field_on_reset() {
        let old = HOST.split_once("[[remote.hosts]]").unwrap().1;
        let old = format!("[[remote.hosts]]{old}");
        let mut form = Form::new(&old);
        assert!(!form.select("remote.hosts.usb"));
        for path in ["addons.quark.enabled", "advanced.usb_mapping"] {
            assert!(form.select(path));
            assert!(!form.selected_field().unwrap().on);
        }
        let Outcome::Change(set, _) = form.activate(1) else {
            panic!()
        };
        let edited = apply(&old, &set).unwrap();
        form.reload(&edited);
        assert!(form.select("remote.hosts.usb"));
        assert!(form.select("advanced.usb_mapping"));
        let Outcome::Change(reset, _) = form.reset() else {
            panic!()
        };
        let reset = apply(&edited, &reset).unwrap();
        assert!(reset.contains("usb=['1234:abcd']"));
        form.reload(&reset);
        assert!(!form.select("remote.hosts.usb"));
    }

    #[test]
    fn usb_model_completion_preserves_existing_entries_and_rechecks_host_before_save() {
        let mut form = Form::new(HOST);
        assert!(form.select("remote.hosts.usb"));
        form.usb_values = |typed| {
            vec![robotou_core::suggest::Candidate {
                value: format!("{typed} 0483:374B"),
                label: "Probe".into(),
                folder: false,
            }]
        };
        form.handle_key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !form.poll() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert!(matches!(form.handle_key(&tab), Outcome::None));
        let Outcome::Change(change, _) = form.handle_key(&enter) else {
            panic!()
        };
        assert!(apply(&HOST.replace("lab", "other"), &change).is_err());
        let updated = apply(HOST, &change).unwrap();
        assert!(updated.contains("# keep"));
        let profiles = robotou_remote::hosts::profiles_from_toml(&updated).unwrap();
        assert_eq!(profiles[0].usb, ["1234:abcd", "0483:374b"]);
        form.reload(&updated);
        let Outcome::Change(remove, _) = form.reset() else {
            panic!()
        };
        assert!(apply(&updated.replace("dev", "other"), &remove).is_err());
        assert!(!apply(&updated, &remove).unwrap().contains("usb="));
    }

    #[test]
    fn usb_invalid_or_duplicate_model_keeps_draft_only_on_original_host() {
        for word in [" bad", " 1234:ABCD"] {
            let mut form = Form::new(HOST);
            assert!(form.select("remote.hosts.usb"));
            form.activate(1);
            form.paste(word);
            let Outcome::Change(change, _) = form.commit_pending() else {
                panic!()
            };
            assert!(apply(HOST, &change).is_err());
            assert!(form.editing.is_some());
            form.reload_preserving_edit(&HOST.replace("dev", "other"));
            assert!(form.editing.is_none());
        }
    }

    fn field<'a>(form: &'a Form, name: &str) -> &'a Field {
        form.rows
            .iter()
            .find_map(|row| match row {
                Row::Field(f) if f.label == name => Some(f),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no field {name}"))
    }

    #[test]
    fn values_come_from_the_file_and_defaults_fill_the_rest() {
        let form = Form::new("[ui]\nlanguage = \"ja\"\n[files]\nicons = false\n");
        let language = field(&form, "language");
        assert_eq!(language.value.as_deref(), Some("en"));
        let Control::Choice(options) = &language.control else {
            panic!()
        };
        assert_eq!(options, &["auto", "en", "zh-CN"]);
        assert!(!field(&form, "icons").on);
        let keep = field(&form, "keep_running");
        assert!(keep.value.is_none() && keep.on);
        assert_eq!(field(&form, "max_tool_rounds").default, "25");
        // The built-in local endpoint needs an explicit opt-in.
        let Control::Choice(names) = &field(&form, "provider").control else {
            panic!()
        };
        assert!(!names.iter().any(|n| n == "ollama"));
        let form = Form::new("[providers.ollama]\nmodel='local-model'\n[providers.missing]\nkind='openai'\nbase_url='https://example.org'\nmodel='test'\napi_key_env='ROBOTOU_TEST_NO_SUCH_VARIABLE'");
        let Control::Choice(names) = &field(&form, "provider").control else {
            panic!()
        };
        assert!(names.iter().any(|n| n == "ollama"));
        assert!(!names.iter().any(|n| n == "missing"));
    }

    #[cfg(feature = "mail")]
    #[test]
    fn registered_addons_are_explicit_toggles_and_keep_unrelated_text() {
        let form = Form::new("# mine\n[agent]\neffort = 'high'\n");
        let mail = field(&form, "Mail");
        assert!(!mail.on && mail.value.is_none());
        let out = apply(
            "# mine\n[agent]\neffort = 'high'\n",
            &Change::Set(mail.path.clone(), Value::from(true)),
        )
        .unwrap();
        assert!(out.starts_with("# mine\n"), "{out}");
        assert!(out.contains("[addons.mail]\nenabled = true"), "{out}");
        assert!(field(&Form::new(&out), "Mail").on);
    }

    #[cfg(feature = "mail")]
    #[test]
    fn addon_descriptor_field_label_is_translated_when_rendered() {
        let form = Form::new("[addons.mail]\nenabled = true\n");
        let mail = field(&form, "Mail");
        robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
            let line = field_line(mail, false, false, None, 80);
            let rendered: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert!(rendered.contains("邮件"), "{rendered}");
            assert!(!rendered.contains(" Mail "), "{rendered}");
        });
    }

    #[test]
    fn mcp_servers_are_switched_on_and_off_and_plugins_listed() {
        let text = "[mcp.github]\ncommand = [\"github-mcp\", \"stdio\"]\n";
        let form = Form::new(text);
        let server = field(&form, "MCP github");
        assert!(
            server.on && server.value.is_none(),
            "on unless switched off"
        );
        let out = apply(text, &Change::Set(server.path.clone(), Value::from(false))).unwrap();
        assert!(out.contains("enabled = false"), "{out}");
        assert!(!field(&Form::new(&out), "MCP github").on);
        assert!(form
            .rows
            .iter()
            .any(|row| matches!(row, Row::Button(_, _, Button::Command("plugins.list")))));
        assert!(form
            .rows
            .iter()
            .any(|row| matches!(row, Row::Button(_, _, Button::Command("plugins.builtin")))));
    }

    #[test]
    fn an_mcp_server_over_http_shows_its_address() {
        let form = Form::new("[mcp.web]\nurl = \"https://example.com/mcp\"\n");
        let address = field(&form, "  address");
        assert_eq!(address.value.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(address.control, Control::Text);
    }

    #[test]
    fn mcp_servers_are_added_and_removed() {
        let add = |text: &str, typed: &str| {
            let words = typed.split_whitespace().map(str::to_string).collect();
            apply(text, &Change::AddMcp(words)).map_err(|e| e.to_string())
        };
        let text = "# mine\n[ui]\nlanguage = \"en\"\n";
        let one = add(text, "files npx -y server /srv").unwrap();
        assert!(one.starts_with(text), "{one}");
        assert!(
            one.contains("[mcp.files]\ncommand = [\"npx\", \"-y\", \"server\", \"/srv\"]\n"),
            "{one}"
        );
        let two = add(&one, "web https://example.com/mcp").unwrap();
        assert!(
            two.contains("[mcp.web]\nurl = \"https://example.com/mcp\"\n"),
            "{two}"
        );
        for typed in ["", "web", "web https://example.com key"] {
            assert!(add("", typed).unwrap_err().contains("type the server as"));
        }
        assert!(add(&one, "files other").unwrap_err().contains("already"));

        let left = apply(&two, &Change::RemoveMcp("files".into())).unwrap();
        assert!(
            !left.contains("files") && left.contains("[mcp.web]"),
            "{left}"
        );
        let left = apply(&left, &Change::RemoveMcp("web".into())).unwrap();
        assert_eq!(left.trim_end(), text.trim_end());
        assert!(apply(&left, &Change::RemoveMcp("web".into())).is_err());
    }

    #[test]
    fn changes_keep_comments_and_other_text() {
        let text = "# mine\n[agent]\neffort = \"high\" # why\n";
        let set = Change::Set(path(&["ui", "language"]), Value::from("en"));
        let out = apply(text, &set).unwrap();
        assert!(
            out.starts_with("# mine\n[agent]\neffort = \"high\" # why\n"),
            "{out}"
        );
        assert!(out.contains("[ui]\nlanguage = \"en\""), "{out}");
        let out = apply(&out, &Change::Remove(path(&["agent", "effort"]))).unwrap();
        assert!(!out.contains("effort") && out.contains("# mine"), "{out}");
        // A nested table gets one header.
        let words = Value::Array(["pylsp"].into_iter().map(Value::from).collect());
        let out = apply("", &Change::Set(path(&["lsp", "python", "command"]), words)).unwrap();
        assert_eq!(out, "[lsp.python]\ncommand = [\"pylsp\"]\n");
        // Removing what is not set changes nothing.
        assert_eq!(
            apply("", &Change::Remove(path(&["ui", "language"]))).unwrap(),
            ""
        );
    }

    #[test]
    fn hosts_are_added_edited_and_removed() {
        let add = Change::AddHost {
            id: "dev".into(),
            destination: "me@box".into(),
            root: "/srv/p".into(),
        };
        let out = apply("", &add).unwrap();
        assert!(out.contains("[[remote.hosts]]\nid = \"dev\""), "{out}");
        let form = Form::new(&out);
        assert_eq!(field(&form, "dev · root").value.as_deref(), Some("/srv/p"));
        let root = field(&form, "dev · root").path.clone();
        let out = apply(&out, &Change::Set(root, Value::from("/srv/q"))).unwrap();
        assert!(out.contains("root = \"/srv/q\""), "{out}");
        assert!(
            !out.contains("usb"),
            "an absent usb key must remain absent: {out}"
        );

        let with_usb =
            "[[remote.hosts]]\nid='dev'\ndestination='me@box'\nroot='/srv/p'\nusb=['0483:374b']\n";
        let form = Form::new(with_usb);
        let root = field(&form, "dev · root").path.clone();
        let edited = apply(with_usb, &Change::Set(root, Value::from("/srv/q"))).unwrap();
        assert!(edited.contains("usb=['0483:374b']"), "{edited}");
        assert_eq!(
            robotou_remote::hosts::profiles_from_toml(&edited).unwrap()[0].usb,
            ["0483:374b"]
        );

        let out = apply(&out, &Change::RemoveHost(0)).unwrap();
        assert!(!out.contains("hosts"), "{out}");
    }

    #[test]
    fn the_key_file_setting_uses_path_suggestions_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("provider.key");
        std::fs::write(&key_file, "secret").unwrap();
        let mut form = Form::new("[mcp.web]\nurl = 'https://example.test'\n");
        assert!(form.select("mcp.web.api_key_file"));
        form.handle_key(&KeyEvent::from(KeyCode::Enter));
        for c in dir.path().join("prov").display().to_string().chars() {
            form.handle_key(&KeyEvent::from(KeyCode::Char(c)));
        }
        let start = std::time::Instant::now();
        while !form.poll() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(form.suggestions.is_open());
        assert_eq!(form.focus_hints(), Some(crate::hintbar::completion_hints()));
        form.handle_key(&KeyEvent::from(KeyCode::Tab));
        let expected = key_file.display().to_string();
        assert!(!form.suggestions.is_open());
        assert_eq!(form.focus_hints().unwrap()[0].0, "Ctrl+S");
        assert_eq!(
            form.editing.as_ref().map(Input::string).as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn clicking_another_setting_invalidates_pending_path_suggestions() {
        let mut form = Form::new("[mcp.web]\nurl = 'https://example.test'\n");
        assert!(form.select("mcp.web.api_key_file"));
        form.handle_key(&KeyEvent::from(KeyCode::Enter));

        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let worker = gate.clone();
        form.suggestions.request(true, move || {
            worker.wait();
            vec![robotou_core::suggest::Candidate {
                value: "late".into(),
                label: "late".into(),
                folder: false,
            }]
        });
        let other = form
            .rows
            .iter()
            .position(|row| matches!(row, Row::Field(field) if field.label == "language"))
            .unwrap();
        form.targets = vec![(3, other)];
        form.handle_mouse(&MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 3,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(form.selected, other);
        assert!(form.editing.is_none());

        gate.wait();
        for _ in 0..20 {
            assert!(!form.poll());
            assert!(!form.suggestions.is_open());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn review_alias() -> Vec<String> {
        vec!["reviewalias".into()]
    }

    #[test]
    fn add_host_suggests_only_and_replaces_the_destination_argument() {
        let mut form = Form::new("");
        form.host_values = review_alias;
        form.selected = form
            .rows
            .iter()
            .position(|row| matches!(row, Row::Button(_, _, Button::AddHost)))
            .unwrap();
        form.handle_key(&KeyEvent::from(KeyCode::Enter));
        for c in "new reviewalias /srv".chars() {
            form.handle_key(&KeyEvent::from(KeyCode::Char(c)));
        }
        for _ in 0..20 {
            form.poll();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        form.handle_key(&KeyEvent::from(KeyCode::Down));
        form.handle_key(&KeyEvent::from(KeyCode::Tab));
        assert_eq!(
            form.editing.as_ref().map(Input::string).as_deref(),
            Some("new reviewalias /srv")
        );

        let mut input = Input::new("new rev /srv");
        input.cursor = "new rev".chars().count();
        form.editing = Some(input);
        form.refresh_suggestions(false);
        let start = std::time::Instant::now();
        while !form.poll() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        form.handle_key(&KeyEvent::from(KeyCode::Tab));
        assert_eq!(
            form.editing.as_ref().map(Input::string).as_deref(),
            Some("new reviewalias /srv")
        );
    }

    #[test]
    fn executable_values_follow_symlinks_and_exclude_non_executables() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("tool");
        let text = dir.path().join("notes");
        std::fs::write(&executable, "").unwrap();
        std::fs::write(&text, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt as _};
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&text, std::fs::Permissions::from_mode(0o644)).unwrap();
            symlink(&executable, dir.path().join("tool-link")).unwrap();
        }
        let path = std::env::join_paths([dir.path()]).unwrap();
        let values: Vec<String> = executables_in_path(&path, &executable_extensions())
            .into_iter()
            .map(|candidate| candidate.value)
            .collect();
        #[cfg(unix)]
        assert_eq!(values, ["tool", "tool-link"]);
        #[cfg(windows)]
        assert!(values.is_empty());

        std::fs::write(dir.path().join("run.EXE"), "").unwrap();
        let windows: Vec<String> = executables_in_path(&path, &[".exe".into()])
            .into_iter()
            .map(|candidate| candidate.value)
            .collect();
        assert_eq!(windows, ["run.EXE"]);
    }

    #[test]
    fn pathext_matching_does_not_depend_on_file_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("run.EXE");
        std::fs::write(&executable, "").unwrap();
        let metadata = std::fs::metadata(&executable).unwrap();

        assert!(executable_file(&executable, &metadata, &[".exe".into()]));
    }

    #[test]
    fn launcher_order_round_trips_and_invalid_input_stays_editable() {
        let text = "# keep\n[ui]\nhints = 'smart'\n".to_owned();
        let mut form = Form::new(&text);
        assert!(form.select("ui.launcher_order"));
        form.handle_key(&KeyCode::Enter.into());
        form.paste("otp calendar db");
        let Outcome::Change(set, _) = form.handle_key(&KeyCode::Enter.into()) else {
            panic!()
        };
        assert!(set.launcher_order());
        let edited = apply(&text, &set).unwrap();
        assert!(edited.contains("# keep"));
        assert_eq!(
            crate::persist::ui_launcher_order(&edited).unwrap(),
            ["otp", "calendar", "db"]
        );
        form.reload(&edited);
        assert!(form.select("ui.launcher_order"));
        form.handle_key(&KeyCode::Enter.into());
        form.paste(" otp");
        let Outcome::Change(bad, _) = form.handle_key(&KeyCode::Enter.into()) else {
            panic!()
        };
        assert!(crate::persist::ui_launcher_order(&apply(&edited, &bad).unwrap()).is_err());
        assert!(form.editing.is_some());
    }

    #[test]
    fn lsp_install_root_round_trips_in_user_settings() {
        use crate::panes::settings::storage::FileKind;
        let text = "# keep\n[lsp]\ninstall = 'ask'\n[lsp.rust]\nenabled = false\n";
        let mut form = Form::new(text);
        let path = if cfg!(windows) {
            r"D:\开发 Tools\LSP"
        } else {
            "/opt/开发 Tools/LSP"
        };
        assert!(form.select("lsp.install_root"));
        form.handle_key(&KeyCode::Enter.into());
        form.paste(path);
        let Outcome::Change(set, _) = form.handle_key(&KeyCode::Enter.into()) else {
            panic!("expected root edit")
        };
        let edited = apply(text, &set).unwrap();
        FileKind::Config.validate(&edited).unwrap();
        assert!(edited.contains("# keep") && edited.contains("enabled = false"));
        let mut form = Form::new(&edited);
        assert!(form.select("lsp.install_root"));
        assert_eq!(form.selected_field().unwrap().value.as_deref(), Some(path));
        let Outcome::Change(reset, _) = form.handle_key(&KeyCode::Delete.into()) else {
            panic!("expected reset")
        };
        let cleared = apply(&edited, &reset).unwrap();
        FileKind::Config.validate(&cleared).unwrap();
        assert!(!cleared.contains("install_root"));
        assert!(FileKind::Config
            .validate("[lsp]\ninstall_root = '../workspace'")
            .is_err());
    }

    #[test]
    fn tab_and_arrows_follow_fields_instead_of_skipping_a_section() {
        let mut form = Form::new("");
        assert!(form.select("ui.language"));
        let start = form.selected;
        form.handle_key(&KeyCode::Down.into());
        let next = form.selected;
        assert_ne!(start, next);
        for reverse in [
            KeyEvent::from(KeyCode::BackTab),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
        ] {
            form.handle_key(&reverse);
            assert_eq!(form.selected, start);
            form.handle_key(&KeyCode::Tab.into());
            assert_eq!(form.selected, next);
        }
    }

    #[test]
    fn uniform_tab_never_saves_a_different_choice_and_outside_click_closes() {
        let mut form = Form::new("[ui]\nlanguage = \"en\"\n");
        assert!(form.select("ui.language"));
        assert!(matches!(
            form.handle_key(&KeyCode::Tab.into()),
            Outcome::None
        ));
        assert!(form.select("ui.language"));
        form.handle_key(&KeyCode::Char(' ').into());
        assert!(form.choosing());
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: 0,
            column: 0,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(form.handle_mouse(&ev), Outcome::None));
        assert!(!form.choosing());
    }

    #[test]
    fn keys_toggle_cycle_type_and_reset() {
        let mut form = Form::new("[ui]\nlanguage = \"en\"\n");
        let press = |form: &mut Form, code| form.handle_key(&KeyEvent::from(code));
        assert!(form.select("ui.language"));
        let Outcome::Change(Change::Set(_, v), _) = press(&mut form, KeyCode::Right) else {
            panic!()
        };
        assert_eq!(v.as_str(), Some("zh-CN"));
        assert!(matches!(
            press(&mut form, KeyCode::Delete),
            Outcome::Change(Change::Remove(_), _)
        ));
        assert!(form.select("files.icons"));
        let Outcome::Change(Change::Set(_, v), _) = press(&mut form, KeyCode::Char(' ')) else {
            panic!()
        };
        assert_eq!(v.as_bool(), Some(false));
        assert!(form.select("agent.max_tool_rounds"));
        assert!(matches!(press(&mut form, KeyCode::Enter), Outcome::None));
        for c in "40".chars() {
            press(&mut form, KeyCode::Char(c));
        }
        let Outcome::Change(Change::Set(_, v), _) = press(&mut form, KeyCode::Enter) else {
            panic!()
        };
        assert_eq!(v.as_integer(), Some(40));
        // Esc while typing only stops typing.
        press(&mut form, KeyCode::Enter);
        assert!(form.editing.is_some());
        press(&mut form, KeyCode::Esc);
        assert!(form.editing.is_none());
    }

    #[test]
    fn last_section_stays_visible_when_a_multiline_list_moves_onto_the_page() {
        let mut form = Form::new("[terminal]\nhistory_exclude = ['one', 'two', 'three']\n");
        let list = form
            .rows
            .iter()
            .position(|row| matches!(row, Row::Field(field) if field.control == Control::List))
            .unwrap();
        form.handle_key(&KeyEvent::from(KeyCode::Char('[')));
        assert!(matches!(
            form.rows[form.selected],
            Row::Button(_, _, Button::Command("settings.config"))
        ));
        let tall = (form.rows.len() - list) as u16;
        for height in [8, tall, tall + 2, tall] {
            let area = Rect::new(0, 0, 110, height);
            let mut buf = Buffer::empty(area);
            form.render(area, (0, 0), &mut buf, true);
            assert!(
                form.targets.iter().any(|&(_, i)| i == form.selected),
                "selected row {} off screen at height {height}",
                form.selected
            );
        }
    }

    // The last logical page starts at history_exclude, but its continuation
    // lines force the rendered page to start further down.
    fn last_page_with_list(form: &Form) -> Rect {
        let list = form
            .rows
            .iter()
            .position(|row| matches!(row, Row::Field(field) if field.control == Control::List))
            .unwrap();
        Rect::new(0, 0, 110, (form.rows.len() - list) as u16)
    }

    #[test]
    fn bottom_scroll_request_preserves_selected_row() {
        let mut form = Form::new("[terminal]\nhistory_exclude = ['one', 'two', 'three']\n");
        let area = last_page_with_list(&form);
        let mut buf = Buffer::empty(area);
        form.handle_key(&KeyEvent::from(KeyCode::Char('[')));
        form.render(area, (0, 0), &mut buf, true);
        let pos = form.scroll_position(area.height as usize);
        assert_eq!(pos.first, pos.last());
        let before = (form.selected, form.scroll);
        form.set_first_row(pos.first, pos.shown);
        form.render(area, (0, 0), &mut buf, true);
        assert_eq!((form.selected, form.scroll), before);
    }

    #[test]
    fn bottom_scroll_request_preserves_host_draft() {
        let mut form = Form::new(
            "[terminal]\nhistory_exclude = ['a','b','c','d','e','f','g','h','i','j']\n\
             [[remote.hosts]]\nid = 'demo'\ndestination = 'fixture'\nroot = '/tmp'\n",
        );
        let area = last_page_with_list(&form);
        assert!(form.select("remote.hosts.root"));
        form.handle_key(&KeyEvent::from(KeyCode::Enter));
        form.paste("draft");
        let draft = form.editing.as_ref().unwrap().string();
        form.render(area, (0, 0), &mut Buffer::empty(area), true);
        let pos = form.scroll_position(area.height as usize);
        assert_eq!(pos.first, pos.last());
        for requested in [pos.first + 3, pos.first] {
            assert!(matches!(
                form.set_first_row(requested, pos.shown),
                Outcome::None
            ));
            assert_eq!(form.editing.as_ref().unwrap().string(), draft);
        }
    }

    #[test]
    fn scrollbar_step_above_a_multiline_list_survives_redraw() {
        let mut form = Form::new("[terminal]\nhistory_exclude = ['one', 'two', 'three']\n");
        let area = last_page_with_list(&form);
        let shown = area.height as usize;
        let mut buf = Buffer::empty(area);
        form.handle_key(&KeyEvent::from(KeyCode::Char('[')));
        form.render(area, (0, 0), &mut buf, true);
        let requested = form.scroll_position(shown).first.checked_sub(1).unwrap();
        form.set_first_row(requested, shown);
        form.render(area, (0, 0), &mut buf, true);
        assert_eq!(form.scroll_position(shown).first, requested);
        assert!(form.targets.iter().any(|&(_, i)| i == form.selected));
    }

    #[test]
    fn clock_completion_changes_only_the_current_slot() {
        let mut form = Form::new("[desktop]\nworld_clocks='Asia/Tokyo, 北'\n");
        assert!(form.select("desktop.world_clocks"));
        form.handle_key(&KeyCode::Enter.into());
        form.handle_key(&KeyCode::Char('京').into());
        assert_eq!(form.suggestions.candidates()[0].value, "Asia/Shanghai");
        form.handle_key(&KeyCode::Tab.into());
        assert_eq!(
            form.editing.as_ref().unwrap().string(),
            "Asia/Tokyo, Asia/Shanghai"
        );
        form.handle_key(&KeyCode::Home.into());
        form.handle_key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert!(!form
            .suggestions
            .candidates()
            .iter()
            .any(|c| c.value == "Asia/Shanghai"));
        form.handle_key(&KeyCode::Down.into());
        form.handle_key(&KeyCode::Tab.into());
        assert!(form
            .editing
            .as_ref()
            .unwrap()
            .string()
            .ends_with(", Asia/Shanghai"));
    }

    #[test]
    fn weather_completion_is_optional_and_escape_preserves_input() {
        let mut form = Form::new("");
        assert!(form.select("desktop.weather_city"));
        form.handle_key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert!(form.suggestions.is_open());
        for ch in "东京".chars() {
            form.handle_key(&KeyCode::Char(ch).into());
        }
        assert_eq!(form.suggestions.candidates()[0].value, "Tokyo");
        form.handle_key(&KeyCode::Esc.into());
        assert!(!form.suggestions.is_open());
        assert_eq!(form.editing.as_ref().unwrap().string(), "东京");
    }

    #[test]
    fn calendar_settings_validate_before_writing() {
        let clocks = path(&["desktop", "world_clocks"]);
        for invalid in [
            "Bad/City",
            "Asia/Tokyo,Asia/Tokyo",
            "UTC,Asia/Tokyo,Europe/London",
        ] {
            assert!(calendar_setting(&clocks, invalid).is_err());
        }
        assert!(calendar_setting(&clocks, "Asia/Tokyo, Europe/London").is_ok());
        assert!(calendar_setting(&clocks, "").is_ok());
        let city = path(&["desktop", "weather_city"]);
        assert!(calendar_setting(&city, "东京").is_ok());
        assert!(calendar_setting(&city, "x\ny").is_err());
    }

    #[test]
    fn history_exclusions_round_trip_each_pattern_with_spaces() {
        let mut form =
            Form::new("[terminal]\nhistory_exclude = ['deploy production-*', 'literal\\*']\n");
        assert!(form.select("terminal.history_exclude"));
        let history = field(&form, "history_exclude");
        assert_eq!(history.control, Control::List);
        assert_eq!(
            history.value.as_deref(),
            Some("deploy production-*\nliteral\\*")
        );
        assert!(matches!(form.activate(1), Outcome::None));
        let Outcome::Change(Change::Set(_, value), _) = form.commit() else {
            panic!()
        };
        let values: Vec<_> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(values, ["deploy production-*", "literal\\*"]);

        let mut form = Form::new("");
        assert!(form.select("terminal.history_exclude"));
        assert!(matches!(form.activate(1), Outcome::None));
        form.paste(" first pattern  \n   \nsecond-pattern");
        let enter = KeyEvent::from(KeyCode::Enter);
        assert!(matches!(form.handle_key(&enter), Outcome::None));
        form.paste("third ");
        let save = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        let Outcome::Change(Change::Set(_, value), _) = form.handle_key(&save) else {
            panic!()
        };
        let values: Vec<_> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(
            values,
            [" first pattern  ", "   ", "second-pattern", "third "]
        );

        let mut form = Form::new("");
        assert!(form.select("terminal.history_exclude"));
        assert!(matches!(form.activate(1), Outcome::None));
        form.paste("click-away ");
        let Outcome::Change(Change::Set(_, value), _) =
            form.handle_key(&KeyEvent::from(KeyCode::Tab))
        else {
            panic!()
        };
        assert_eq!(
            value
                .as_array()
                .unwrap()
                .iter()
                .next()
                .and_then(Value::as_str),
            Some("click-away ")
        );

        let mut form = Form::new("");
        assert!(form.select("terminal.history_exclude"));
        assert!(matches!(form.activate(1), Outcome::None));
        form.paste("wheel-away ");
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let Outcome::Change(Change::Set(_, value), _) = form.handle_mouse(&wheel) else {
            panic!()
        };
        assert_eq!(
            value
                .as_array()
                .unwrap()
                .iter()
                .next()
                .and_then(Value::as_str),
            Some("wheel-away ")
        );

        let mut form = Form::new("");
        assert!(form.select("terminal.history_exclude"));
        assert!(matches!(form.activate(1), Outcome::None));
        form.paste("scrollbar-away ");
        let target = (form.selected + 1..form.rows.len())
            .find(|&row| form.selectable(row))
            .unwrap();
        let Outcome::Change(Change::Set(_, value), _) = form.set_first_row(target, 1) else {
            panic!()
        };
        assert_eq!(
            value
                .as_array()
                .unwrap()
                .iter()
                .next()
                .and_then(Value::as_str),
            Some("scrollbar-away ")
        );

        let mut form = Form::new("");
        assert!(form.select("terminal.history_exclude"));
        assert!(matches!(form.activate(1), Outcome::None));
        form.paste("rendered-click-away ");
        let area = Rect::new(0, 0, 100, 30);
        let mut buffer = Buffer::empty(area);
        form.render(area, (0, 0), &mut buffer, true);
        let (row, target) = form
            .targets
            .iter()
            .find_map(|(row, target)| (*target != form.selected).then_some((*row, *target)))
            .unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: form.value_x.saturating_sub(1),
            row,
            modifiers: KeyModifiers::NONE,
        };
        let Outcome::Change(Change::Set(_, value), _) = form.handle_mouse(&click) else {
            panic!()
        };
        assert_eq!(form.selected, target);
        assert_eq!(
            value
                .as_array()
                .unwrap()
                .iter()
                .next()
                .and_then(Value::as_str),
            Some("rendered-click-away ")
        );

        let mut form = Form::new("[terminal]\nsuggestions = true\n");
        assert!(form.select("terminal.history_exclude"));
        assert!(matches!(form.activate(1), Outcome::None));
        form.paste("draft value ");
        form.reload_preserving_edit("[terminal]\nsuggestions = false\n");
        assert_eq!(
            form.editing.as_ref().map(Input::string).as_deref(),
            Some("draft value ")
        );
    }
}
