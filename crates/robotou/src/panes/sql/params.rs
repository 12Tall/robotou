//! The values of a statement's parameters (`?`, `:name`, `@name`, `$name`), asked for when it
//! runs: one field each, filled with what was given for the same name last time. Enter runs the
//! statement with them, Esc leaves it unrun.

use std::collections::HashMap;

use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use robotou_core::i18n::{pad, tr};
use robotou_sql::Param;
use unicode_width::UnicodeWidthStr;

#[test]
fn reverse_tab_reveals_the_last_parameter_and_clicks_use_the_scrolled_order() {
    let names = (0..10).map(|i| format!("p{i}")).collect();
    let mut form = ParamsForm::new("query".into(), None, names, &HashMap::new());
    form.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
    let area = Rect::new(10, 5, 32, 3);
    let mut buf = Buffer::empty(area);
    form.draw(area, &mut buf);
    assert_eq!(buf[(10, 7)].symbol(), "▸");
    assert_eq!(form.field, 9);
    form.click(1);
    form.paste("x");
    assert_eq!(form.values[7], "x");
}

/// What a key in the form asks for.
pub(super) enum Action {
    None,
    Cancel,
    Submit,
    Ignored,
}

#[derive(Debug, Clone)]
pub(super) struct ParamsForm {
    /// The statement waiting for the values.
    pub(super) sql: String,
    /// Where it starts in the draft, to mark an error in it.
    pub(super) from: Option<usize>,
    pub(super) names: Vec<String>,
    pub(super) values: Vec<String>,
    field: usize,
    layout: super::FormLayout,
}

impl ParamsForm {
    /// The form for `names`, each filled with what `last` remembers for it.
    pub(super) fn new(
        sql: String,
        from: Option<usize>,
        names: Vec<String>,
        last: &HashMap<String, String>,
    ) -> Self {
        let values = names
            .iter()
            .map(|n| last.get(n).cloned().unwrap_or_default())
            .collect();
        Self {
            sql,
            from,
            names,
            values,
            field: 0,
            layout: Default::default(),
        }
    }

    /// The values as typed, bound in order.
    pub(super) fn params(&self) -> Vec<Param> {
        self.values.iter().map(|v| Param::parse(v)).collect()
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Action {
        let key = robotou_core::suggest::form_key(key);
        let count = self.names.len().max(1);
        match key.code {
            KeyCode::Esc => return Action::Cancel,
            KeyCode::Enter => return Action::Submit,
            KeyCode::Tab | KeyCode::Down => self.field = (self.field + 1) % count,
            KeyCode::BackTab | KeyCode::Up => self.field = (self.field + count - 1) % count,
            KeyCode::Backspace => {
                if let Some(value) = self.values.get_mut(self.field) {
                    value.pop();
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(value) = self.values.get_mut(self.field) {
                    value.clear();
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(value) = self.values.get_mut(self.field) {
                    value.push(c);
                }
            }
            _ => return Action::Ignored,
        }
        Action::None
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(value) = self.values.get_mut(self.field) {
            value.extend(text.chars().filter(|c| !c.is_control()));
        }
    }

    pub(super) fn click(&mut self, row: u16) {
        if let Some(i) = self.layout.field_at(row).filter(|&i| i < self.names.len()) {
            self.field = i;
        }
    }

    pub(super) fn draw(&mut self, area: Rect, buf: &mut Buffer) {
        let width = self.names.iter().map(|n| n.width()).max().unwrap_or(0);
        let mut lines = vec![
            Line::styled(
                tr("Parameters"),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Line::styled(
                self.sql.lines().next().unwrap_or("").to_string(),
                Style::default().fg(Color::DarkGray),
            ),
            Line::raw(""),
        ];
        self.layout = super::FormLayout::new(lines.len(), self.field, area.height);
        for (i, (name, value)) in self.names.iter().zip(&self.values).enumerate() {
            let focused = i == self.field;
            let mut spans = vec![
                Span::raw(if focused { "▸ " } else { "  " }),
                Span::raw(format!("{}  ", pad(name, width))),
                Span::raw(value.to_string()),
            ];
            if focused {
                spans.push(robotou_core::caret::bar(Style::default()));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            tr("null is NULL, 42 and 1.5 are numbers, 'text' in quotes is always text"),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            tr("Tab/↑↓ field · Enter runs · Esc leaves it unrun"),
            Style::default().fg(Color::DarkGray),
        ));
        Paragraph::new(lines)
            .scroll((self.layout.skip as u16, 0))
            .render(area, buf);
    }
}
