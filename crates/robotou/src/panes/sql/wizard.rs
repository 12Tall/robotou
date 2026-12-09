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
}

/// What a key in the form asks for.
pub(super) enum Action {
    None,
    Cancel,
    Submit,
    Ignored,
}

impl Wizard {
    pub(super) fn new() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            create: false,
            read_only: false,
            color: 0,
            field: Field::Name,
            editing: None,
            error: None,
        }
    }

    /// The form for an existing entry (or an open database without one).
    pub(super) fn edit(name: &str, path: &Path, read_only: bool, color: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            path: path.display().to_string(),
            read_only,
            color: COLORS.iter().position(|c| Some(*c) == color).unwrap_or(0),
            editing: Some(path.to_path_buf()),
            ..Self::new()
        }
    }

    pub(super) fn color_name(&self) -> Option<String> {
        Some(COLORS[self.color].to_string()).filter(|c| !c.is_empty())
    }

    fn step(&mut self, by: isize) {
        let at = FIELDS.iter().position(|f| *f == self.field).unwrap_or(0) as isize;
        let next = (at + by).rem_euclid(FIELDS.len() as isize) as usize;
        self.field = FIELDS[next];
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Action {
        let text = match self.field {
            Field::Name => Some(&mut self.name),
            Field::Path => Some(&mut self.path),
            _ => None,
        };
        match key.code {
            KeyCode::Esc => return Action::Cancel,
            KeyCode::Enter => return Action::Submit,
            KeyCode::Tab | KeyCode::Down => self.step(1),
            KeyCode::BackTab | KeyCode::Up => self.step(-1),
            KeyCode::Backspace => {
                if let Some(text) = text {
                    text.pop();
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(text) = text {
                    text.clear();
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => match text {
                Some(text) => text.push(c),
                None if c == ' ' => match self.field {
                    Field::Create => self.create = !self.create,
                    Field::ReadOnly => self.read_only = !self.read_only,
                    Field::Color => self.color = (self.color + 1) % COLORS.len(),
                    _ => {}
                },
                None => {}
            },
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
        self.error = None;
        Action::None
    }

    pub(super) fn draw(&self, area: Rect, buf: &mut Buffer) {
        let check = |on: bool| if on { "[x]" } else { "[ ]" };
        let color = COLORS[self.color];
        let rows = [
            (Field::Name, tr("Name"), self.name.clone()),
            (Field::Path, tr("File"), self.path.clone()),
            (
                Field::Create,
                tr("Create"),
                format!("{} {}", check(self.create), tr("make a new, empty file")),
            ),
            (
                Field::ReadOnly,
                tr("Read only"),
                format!(
                    "{} {}",
                    check(self.read_only),
                    tr("never offer writable mode")
                ),
            ),
            (
                Field::Color,
                tr("Colour"),
                if color.is_empty() {
                    tr("none").into()
                } else {
                    color.into()
                },
            ),
        ];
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
            Line::raw(""),
        ];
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
            tr("Tab/↑↓ field · Space toggles · Enter saves and opens · Esc cancels"),
            Style::default().fg(Color::DarkGray),
        ));
        if let Some(error) = &self.error {
            lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
        }
        Paragraph::new(lines).render(area, buf);
    }
}
