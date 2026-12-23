//! The connection form: a database's name, file, whether to create it, read-only and colour,
//! filled in field by field instead of writing `connections.toml` (or a connection string) by
//! hand. Enter saves the entry and opens the database.

use std::path::{Path, PathBuf};

use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use robotou_core::i18n::{pad, tr};
use robotou_core::suggest::{Action as SuggestAction, SuggestionList};
use unicode_width::UnicodeWidthStr;

/// The colours an entry can have in the tree, in the order Space cycles them.
pub(super) const COLORS: [&str; 7] = ["", "red", "green", "yellow", "blue", "magenta", "cyan"];

/// The colour of a saved entry: a name of [`COLORS`] or `#rrggbb`.
pub(super) fn color(name: Option<&str>) -> Option<Color> {
    let name = name?.trim().to_ascii_lowercase();
    if let Some(hex) = name.strip_prefix('#') {
        let value = u32::from_str_radix(hex, 16)
            .ok()
            .filter(|_| hex.len() == 6)?;
        return Some(Color::Rgb(
            (value >> 16) as u8,
            (value >> 8) as u8,
            value as u8,
        ));
    }
    Some(match name.as_str() {
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Name,
    Path,
    Create,
    ReadOnly,
    Color,
}

const FIELDS: [Field; 5] = [
    Field::Name,
    Field::Path,
    Field::Create,
    Field::ReadOnly,
    Field::Color,
];

#[derive(Debug, Clone)]
pub(super) struct Wizard {
    pub(super) name: String,
    pub(super) path: String,
    pub(super) create: bool,
    pub(super) read_only: bool,
    pub(super) color: usize,
    pub(super) field: Field,
    /// The path of the entry being edited, which the saved entry replaces.
    pub(super) editing: Option<PathBuf>,
    /// Why the last Enter was refused.
    pub(super) error: Option<String>,
    /// Local database paths. A remote form deliberately never lists this machine's files.
    local_paths: bool,
    root: PathBuf,
    known_names: Vec<String>,
    suggestions: SuggestionList,
    layout: super::FormLayout,
}

/// What a key in the form asks for.
pub(super) enum Action {
    None,
    Cancel,
    Submit,
    Ignored,
}

impl Wizard {
    pub(super) fn hints(&self) -> Vec<(String, String)> {
        use crate::hintbar::{choice_hints, completion_hints, pairs};
        if self.suggestions.is_open() {
            return if self.field == Field::Color {
                choice_hints()
            } else {
                completion_hints()
            };
        }
        let mut hints = pairs(&[("Ctrl+S", "save and open"), ("Tab", "next field")]);
        match self.field {
            Field::Name | Field::Path if self.field == Field::Name || self.local_paths => {
                hints.push(("Ctrl+Space".into(), "suggestions".into()))
            }
            Field::Color => hints.push(("Space".into(), "choose".into())),
            Field::ReadOnly | Field::Create => hints.push(("Space".into(), "toggle".into())),
            _ => {}
        }
        hints
    }

    pub(super) fn new(local_paths: bool) -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            create: false,
            read_only: false,
            color: 0,
            field: Field::Name,
            editing: None,
            error: None,
            local_paths,
            root: PathBuf::from("."),
            known_names: Vec::new(),
            suggestions: SuggestionList::default(),
            layout: Default::default(),
        }
    }

    /// The form for an existing entry (or an open database without one).
    pub(super) fn edit(
        name: &str,
        path: &Path,
        read_only: bool,
        color: Option<&str>,
        local_paths: bool,
    ) -> Self {
        Self {
            name: name.to_string(),
            path: path.display().to_string(),
            read_only,
            color: COLORS.iter().position(|c| Some(*c) == color).unwrap_or(0),
            editing: Some(path.to_path_buf()),
            ..Self::new(local_paths)
        }
    }

    pub(super) fn set_workspace(&mut self, root: &Path, local: bool) {
        if self.root != root || self.local_paths != local {
            self.suggestions.close();
            self.local_paths = local;
            self.root = root.to_owned();
        }
    }

    pub(super) fn with_names(mut self, names: Vec<String>) -> Self {
        self.known_names = names;
        self
    }

    pub(super) fn color_name(&self) -> Option<String> {
        Some(COLORS[self.color].to_string()).filter(|c| !c.is_empty())
    }

    fn step(&mut self, by: isize) {
        let at = FIELDS.iter().position(|f| *f == self.field).unwrap_or(0) as isize;
        let next = (at + by).rem_euclid(FIELDS.len() as isize) as usize;
        self.field = FIELDS[next];
    }

    fn accept_completion(&mut self, candidate: robotou_core::suggest::Candidate) {
        match self.field {
            Field::Name => self.name = candidate.value,
            Field::Path => self.path = candidate.value,
            _ => {}
        }
        if candidate.folder {
            self.refresh_path(true);
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Action {
        let key = robotou_core::suggest::form_key(key);
        let save = robotou_core::suggest::save_key(&key);
        if self.field == Field::Color && self.suggestions.is_open() {
            if let SuggestAction::Accept(c) = self.suggestions.choice_key(&key) {
                self.color = COLORS
                    .iter()
                    .position(|s| *s == c.value)
                    .unwrap_or(self.color);
            }
            return if save { Action::Submit } else { Action::None };
        }
        if save {
            return Action::Submit;
        }
        if self.field == Field::Color
            && key.code == KeyCode::Char(' ')
            && key.modifiers == KeyModifiers::CONTROL
        {
            return self.key(KeyCode::Char(' ').into());
        }
        let offers = self.field == Field::Name || self.field == Field::Path && self.local_paths;
        if offers {
            if key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL) {
                self.refresh_suggestions(false);
                return Action::None;
            }
            match self.suggestions.key(&key) {
                SuggestAction::Accept(candidate) => {
                    self.accept_completion(candidate);
                    return Action::None;
                }
                SuggestAction::Consumed => return Action::None,
                SuggestAction::Ignored => {}
            }
        }
        let text = match self.field {
            Field::Name => Some(&mut self.name),
            Field::Path => Some(&mut self.path),
            _ => None,
        };
        let mut suggestions_changed = false;
        match key.code {
            KeyCode::Esc => return Action::Cancel,
            KeyCode::Enter => return Action::Submit,
            KeyCode::Tab | KeyCode::Down => {
                self.suggestions.close();
                self.step(1);
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.suggestions.close();
                self.step(-1);
            }
            KeyCode::Backspace => {
                if let Some(text) = text {
                    text.pop();
                    suggestions_changed = matches!(self.field, Field::Name | Field::Path);
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(text) = text {
                    text.clear();
                    suggestions_changed = matches!(self.field, Field::Name | Field::Path);
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                match text {
                    Some(text) => {
                        text.push(c);
                        suggestions_changed = matches!(self.field, Field::Name | Field::Path);
                    }
                    None if c == ' ' => match self.field {
                        Field::Create => self.create = !self.create,
                        Field::ReadOnly => self.read_only = !self.read_only,
                        Field::Color => self.suggestions.choices(
                            COLORS.iter().map(|&name| robotou_core::suggest::Candidate {
                                label: if name.is_empty() {
                                    tr("none").into()
                                } else {
                                    name.into()
                                },
                                value: name.into(),
                                folder: false,
                            }),
                            self.color,
                        ),
                        _ => {}
                    },
                    None => {}
                }
            }
            KeyCode::Left | KeyCode::Right if self.field == Field::Color => {
                let by = if key.code == KeyCode::Left {
                    COLORS.len() - 1
                } else {
                    1
                };
                self.color = (self.color + by) % COLORS.len();
            }
            _ => return Action::Ignored,
        }
        if suggestions_changed {
            self.refresh_suggestions(false);
        }
        self.error = None;
        Action::None
    }

    pub(super) fn paste(&mut self, pasted: &str) {
        let text = match self.field {
            Field::Name => Some(&mut self.name),
            Field::Path => Some(&mut self.path),
            _ => None,
        };
        if let Some(text) = text {
            text.extend(pasted.chars().filter(|c| !c.is_control()));
            if matches!(self.field, Field::Name | Field::Path) {
                self.refresh_suggestions(false);
            }
            self.error = None;
        }
    }

    fn refresh_suggestions(&mut self, after_folder: bool) {
        if self.field == Field::Name {
            self.suggestions.values(
                &self.name,
                self.known_names
                    .iter()
                    .cloned()
                    .map(|value| robotou_core::suggest::Candidate {
                        label: value.clone(),
                        value,
                        folder: false,
                    }),
            );
            return;
        }
        self.refresh_path(after_folder);
    }

    fn refresh_path(&mut self, after_folder: bool) {
        if !self.local_paths {
            self.suggestions.close();
            return;
        }
        if after_folder {
            self.suggestions
                .path_after_folder(&self.path, &self.root, false);
        } else {
            self.suggestions.path(&self.path, &self.root, false);
        }
    }

    pub(super) fn poll(&mut self) -> bool {
        let typed = if self.field == Field::Name {
            &self.name
        } else {
            &self.path
        };
        self.suggestions.poll(typed)
    }

    pub(super) fn mouse(&mut self, ev: &ratatui::crossterm::event::MouseEvent) -> bool {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let choosing = self.field == Field::Color && self.suggestions.is_open();
        match self.suggestions.mouse(ev) {
            SuggestAction::Accept(c) if choosing => {
                self.color = COLORS
                    .iter()
                    .position(|s| *s == c.value)
                    .unwrap_or(self.color);
                true
            }
            SuggestAction::Accept(candidate) => {
                self.accept_completion(candidate);
                true
            }
            SuggestAction::Consumed => true,
            SuggestAction::Ignored if ev.kind == MouseEventKind::Down(MouseButton::Left) => {
                self.suggestions.close();
                if !choosing {
                    if let Some(&field) = self.layout.field_at(ev.row).and_then(|i| FIELDS.get(i)) {
                        self.field = field;
                        if !matches!(field, Field::Name | Field::Path) {
                            self.key(KeyCode::Char(' ').into());
                        }
                    }
                }
                true
            }
            SuggestAction::Ignored => false,
        }
    }

    pub(super) fn draw(&mut self, area: Rect, buf: &mut Buffer) {
        let check = |on: bool| if on { "[x]" } else { "[ ]" };
        let color = COLORS[self.color];
        let rows = FIELDS.map(|field| match field {
            Field::Name => (field, tr("Name"), self.name.clone()),
            Field::Path => (field, tr("File"), self.path.clone()),
            Field::Create => (
                field,
                tr("Create"),
                format!("{} {}", check(self.create), tr("make a new, empty file")),
            ),
            Field::ReadOnly => (
                field,
                tr("Read only"),
                format!(
                    "{} {}",
                    check(self.read_only),
                    tr("never offer writable mode")
                ),
            ),
            Field::Color => (
                field,
                tr("Colour"),
                if color.is_empty() {
                    tr("none").into()
                } else {
                    color.into()
                },
            ),
        });
        // Labels line up however wide their translation is.
        let width = rows
            .iter()
            .map(|(_, label, _)| label.width())
            .max()
            .unwrap_or(0);
        let mut lines = vec![
            Line::styled(
                if self.editing.is_some() {
                    tr("Edit connection")
                } else {
                    tr("New connection")
                },
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Line::styled(
                tr("SQLite file or connection string · sqlite://data.db"),
                Style::default().fg(Color::DarkGray),
            ),
        ];
        let focus = FIELDS.iter().position(|f| *f == self.field).unwrap_or(0);
        self.layout = super::FormLayout::new(lines.len(), focus, area.height);
        let y = area
            .y
            .saturating_add((lines.len() + focus - self.layout.skip) as u16);
        for (field, label, value) in rows {
            let focused = field == self.field;
            let mut value_style = Style::default();
            if field == Field::Color {
                if let Some(c) = super::wizard::color(Some(color)) {
                    value_style = value_style.fg(c);
                }
            }
            let typed = focused && matches!(field, Field::Name | Field::Path);
            if focused && !typed {
                value_style = value_style.add_modifier(Modifier::REVERSED);
            }
            let mut spans = vec![
                Span::raw(if focused { "▸ " } else { "  " }),
                Span::raw(format!("{}  ", pad(label, width))),
                Span::styled(value.to_string(), value_style),
            ];
            if typed {
                spans.push(robotou_core::caret::bar(Style::default()));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            self.suggestions.hints().unwrap_or_else(|| {
                tr("Space choose/toggle · Ctrl+S/Enter save and open · Esc cancel").to_string()
            }),
            Style::default().fg(Color::DarkGray),
        ));
        if let Some(error) = &self.error {
            lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
        }
        Paragraph::new(lines)
            .scroll((self.layout.skip as u16, 0))
            .render(area, buf);
        if self.field == Field::Color && self.suggestions.is_open() {
            let field = Rect::new(area.x, y, area.width, 1);
            self.suggestions
                .render(area, field, (area.x, area.y.saturating_sub(1)), buf);
        } else if self.field == Field::Name || self.field == Field::Path && self.local_paths {
            let value_x = area.x + (4 + width as u16).min(area.width);
            let field = Rect::new(value_x, y, area.width.saturating_sub(value_x - area.x), 1);
            self.suggestions
                .render(area, field, (area.x, area.y.saturating_sub(1)), buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn key(form: &mut Wizard, code: KeyCode) {
        form.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn wait(form: &mut Wizard) {
        let start = Instant::now();
        while !form.poll() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn uniform_color_selection_and_save() {
        let mut form = Wizard::new(true);
        form.field = Field::Color;
        key(&mut form, KeyCode::Char(' '));
        key(&mut form, KeyCode::Down);
        assert_eq!(form.color, 0);
        key(&mut form, KeyCode::Esc);
        assert_eq!(form.color, 0);
        key(&mut form, KeyCode::Char(' '));
        key(&mut form, KeyCode::Down);
        key(&mut form, KeyCode::Enter);
        assert_eq!(form.color, 1);
        assert!(matches!(
            form.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            Action::Submit
        ));
    }

    #[test]
    fn database_suggestions_follow_the_workspace_instead_of_the_process() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("only-here.sqlite"), "").unwrap();
        let mut form = Wizard::new(true);
        form.set_workspace(dir.path(), true);
        key(&mut form, KeyCode::Tab);
        form.paste("only-h");
        wait(&mut form);
        key(&mut form, KeyCode::Tab);
        assert_eq!(
            dir.path().join(&form.path),
            dir.path().join("only-here.sqlite")
        );
    }

    #[test]
    fn the_database_file_field_uses_local_path_suggestions_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("sample.sqlite");
        std::fs::write(&database, "").unwrap();
        let mut form = Wizard::new(true);
        key(&mut form, KeyCode::Tab);
        for c in dir.path().join("sam").display().to_string().chars() {
            key(&mut form, KeyCode::Char(c));
        }
        wait(&mut form);
        assert!(form.suggestions.is_open());
        assert_eq!(form.hints(), crate::hintbar::completion_hints());
        key(&mut form, KeyCode::Tab);
        assert_eq!(PathBuf::from(&form.path), database);
        assert!(!form.suggestions.is_open());
        assert_eq!(form.hints()[0].0, "Ctrl+S");
        key(&mut form, KeyCode::Tab);
        assert_eq!(form.field, Field::Create);
    }

    #[test]
    fn name_completion_closes_and_shift_tab_follows_visible_rows() {
        let mut form = Wizard::new(true).with_names(vec!["sample".into()]);
        form.paste("sa");
        form.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert_eq!(form.field, Field::Color);
        assert_eq!(form.name, "sa");
        key(&mut form, KeyCode::Down);
        form.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        key(&mut form, KeyCode::Tab);
        assert_eq!(form.name, "sample");
        assert!(!form.suggestions.is_open());
        key(&mut form, KeyCode::Down);
        assert_eq!(form.field, Field::Path);
    }

    #[test]
    fn scrolled_connection_fields_and_clicks_agree() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut form = Wizard::new(true);
        key(&mut form, KeyCode::BackTab);
        let area = Rect::new(8, 7, 52, 3);
        let mut buf = Buffer::empty(area);
        form.draw(area, &mut buf);
        assert_eq!(buf[(8, 9)].symbol(), "▸");
        form.mouse(&MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(form.field, Field::ReadOnly);
        assert!(form.read_only);
    }

    #[test]
    fn a_remote_database_field_never_lists_local_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("local.sqlite"), "").unwrap();
        let mut form = Wizard::new(false);
        key(&mut form, KeyCode::Tab);
        for c in dir.path().display().to_string().chars() {
            key(&mut form, KeyCode::Char(c));
        }
        key(&mut form, KeyCode::Char(' '));
        key(&mut form, KeyCode::Backspace);
        assert!(!form.poll());
        assert!(!form.suggestions.is_open());
    }
}
