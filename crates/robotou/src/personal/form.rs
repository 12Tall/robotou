//! The form and fast single-line entry edit one draft, including pasted separators.
use super::{view::Hit, Board, Draft, Field, Mode, Planner};
use anyhow::{ensure, Context, Result};
use chrono::{Datelike, NaiveDate, NaiveTime};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::Line,
};
use robotou_core::i18n::tr;
use robotou_core::suggest::{Action, Candidate};
use unicode_width::UnicodeWidthStr;

// The visual order is independent of the stable pipe-separated event format.
// Rendering, click targets and keyboard traversal all use storage indices.
fn field_order(names: &[Field]) -> Vec<usize> {
    if names.first() == Some(&Field::Start) {
        use Field::*;
        [Title, Start, End, Repeat, Alert, Category]
            .iter()
            .filter_map(|field| names.iter().position(|name| name == field))
            .collect()
    } else {
        (0..names.len()).collect()
    }
}

impl<B: Board> Planner<B> {
    pub(super) fn can_add_another(&self) -> bool {
        self.picker.is_none()
            && !self.suggestions.is_open()
            && matches!(&self.mode, Mode::Edit(None, d) if matches!(d.form, super::Form::Main | super::Form::LinkedTask(None)))
    }

    pub(super) fn save_and_continue(&mut self) -> super::Handled {
        use super::{Form, Handled, KeyCode};
        if !self.can_add_another() {
            return Handled::Yes;
        }
        let Mode::Edit(_, draft) = &self.mode else {
            return Handled::Yes;
        };
        // Only carry the date or start, never a title, reminder or recurrence.
        let line = format!("{}{}", draft.left, draft.right);
        let mut next = if draft.form.fields::<B>().first() == Some(&Field::Start) {
            Draft::new(format!(
                "{} | ",
                line.split('|').next().unwrap_or_default().trim()
            ))
        } else {
            line.split('|')
                .nth(1)
                .and_then(|d| d.trim().parse().ok())
                .map_or_else(|| Draft::new(String::new()), Draft::task)
        };
        if matches!(draft.form, Form::LinkedTask(None)) {
            next.form = Form::LinkedTask(None);
        }
        next.destination = draft.destination.map(|mut choice| {
            choice.focused = false;
            choice
        });
        self.dispatch_action(KeyCode::Enter);
        if matches!(self.mode, Mode::Browse) && self.message.is_empty() {
            self.mode = Mode::Edit(None, next);
            self.typing_value = false;
            self.message = tr("Saved. Add another or press Esc.").into();
        }
        Handled::Yes
    }

    pub(super) fn complete_field(&mut self, explicit: bool) {
        self.suggestions.close();
        let Mode::Edit(_, draft) = &self.mode else {
            return;
        };
        let index = draft.field();
        let Some(&field @ (Field::Tags | Field::List)) = draft.form.fields::<B>().get(index) else {
            return;
        };
        let line = format!("{}{}", draft.left, draft.right);
        let typed = line.split('|').nth(index).unwrap_or_default().trim();
        if explicit || !typed.is_empty() {
            let values = field.known_values(draft, &self.rows);
            self.suggestions.values(
                typed,
                values.into_iter().map(|value| Candidate {
                    label: value.clone(),
                    value,
                    folder: false,
                }),
            );
        }
    }

    pub(super) fn complete_action(&mut self, action: Action) -> bool {
        match action {
            Action::Ignored => false,
            Action::Consumed => true,
            Action::Accept(candidate) => {
                if let Mode::Edit(_, draft) = &mut self.mode {
                    self.message = draft
                        .replace_field(draft.field(), &candidate.value)
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_default();
                    self.typing_value = true;
                }
                true
            }
        }
    }
}

impl Draft {
    // Keep the calendar selector out of the pipe-separated event format.
    pub(super) fn destination_key(
        &mut self,
        key: super::KeyCode,
        fields: &[Field],
    ) -> Result<bool> {
        use super::KeyCode::*;
        let field = self.field();
        let Some(choice) = self.destination.as_mut().filter(|d| d.selectable) else {
            return Ok(false);
        };
        let forward = matches!(key, Tab | Down);
        let back = matches!(key, BackTab | Up);
        if !choice.focused {
            choice.focused = (forward && fields.get(field) == Some(&Field::Category))
                || (back && fields.get(field) == Some(&Field::Title));
            return Ok(choice.focused);
        }
        if forward || back {
            let order = field_order(fields);
            self.goto_field(if forward {
                order[0]
            } else {
                order[order.len() - 1]
            })?;
        } else if matches!(key, Left | Right) {
            choice.outlook = key == Left;
        } else if matches!(key, Char(' ') | F(2)) {
            choice.outlook = !choice.outlook;
        }
        Ok(true)
    }

    // Keep the cursor on the offending field so it remains visible after scrolling.
    pub(super) fn check_fields(&mut self, fields: &[Field]) -> Result<()> {
        let line = format!("{}{}", self.left, self.right);
        let mut values = line.split('|').map(str::trim);
        for (index, field) in fields.iter().enumerate() {
            let value = values.next().unwrap_or_default();
            let message = match field {
                Field::Title if value.is_empty() => tr("Enter a title"),
                Field::Due if !value.is_empty() && value.parse::<NaiveDate>().is_err() => {
                    tr("Due date: use YYYY-MM-DD")
                }
                Field::Priority
                    if !value.is_empty() && !matches!(value.parse::<i64>(), Ok(1..=3)) =>
                {
                    tr("Priority: use 1, 2 or 3")
                }
                _ => continue,
            };
            self.goto_field(index)?;
            anyhow::bail!("{message}");
        }
        Ok(())
    }
    pub(super) fn editing(line: String, fields: &[Field]) -> Result<Self> {
        let mut draft = Self::new(line);
        draft.goto_field(field_order(fields)[0])?;
        Ok(draft)
    }

    // Only replace dates. Keep the exact title, cursor position, times and zone.
    pub(super) fn set_date(&mut self, names: &[Field], date: NaiveDate) -> Result<()> {
        let line = format!("{}{}", self.left, self.right);
        let mut parts: Vec<_> = line.split('|').map(str::to_owned).collect();
        let current = self.field();
        let original = line.split('|').nth(current).unwrap_or_default();
        if let Some(due) = names.iter().position(|name| *name == Field::Due) {
            if due == parts.len() {
                parts.push(format!(" {date}"));
            } else {
                parts[due] = format!(" {date} ");
            }
        } else {
            let error = tr("Check the start and end dates");
            ensure!(names.first() == Some(&Field::Start), "{error}");
            let first = parts[0].split_whitespace().next().context(error)?;
            let old = first.parse::<NaiveDate>().context(error)?;
            parts[0] = parts[0].replacen(first, &date.to_string(), 1);
            // HH:MM is relative to the start day. Explicit end dates and
            // inclusive all-day ranges move by the same number of civil days.
            if let Some(end) = names
                .iter()
                .position(|name| *name == Field::End)
                .and_then(|index| parts.get_mut(index))
                .filter(|end| {
                    !end.trim().is_empty()
                        && NaiveTime::parse_from_str(end.trim(), "%H:%M").is_err()
                })
            {
                let last = end.split_whitespace().next().context(error)?;
                let shifted = last
                    .parse::<NaiveDate>()
                    .context(error)?
                    .checked_add_signed(date - old)
                    .filter(|d| (1..=9999).contains(&d.year()))
                    .context(error)?;
                *end = end.replacen(last, &shifted.to_string(), 1);
            }
        }
        let offset = if parts[current] == original {
            self.left.rsplit('|').next().unwrap_or_default().len()
        } else {
            parts[current].trim_end().len()
        };
        let cursor = parts[..current].iter().map(|s| s.len() + 1).sum::<usize>() + offset;
        let mut updated = parts.join("|");
        ensure!(updated.len() <= 2048, "{}", tr("Use one short line"));
        self.right = updated.split_off(cursor);
        self.left = updated;
        self.suggested_due = None;
        Ok(())
    }

    pub(super) fn replace_field(&mut self, index: usize, value: &str) -> Result<()> {
        let line = format!("{}{}", self.left, self.right);
        let mut fields: Vec<_> = line.split('|').map(str::trim).collect();
        if fields.len() <= index {
            fields.resize(index + 1, "");
        }
        fields[index] = value;
        let updated = fields.join(" | ");
        ensure!(updated.len() <= 2048, "{}", tr("Use one short line"));
        let mut draft = Draft::new(updated);
        draft.destination = self.destination;
        draft.goto_field(index)?;
        draft.form = std::mem::replace(&mut self.form, super::Form::Main);
        *self = draft;
        Ok(())
    }

    pub(super) fn field(&self) -> usize {
        self.left.matches('|').count()
    }

    pub(super) fn move_field(&mut self, by: isize, fields: &[Field]) -> Result<()> {
        let order = field_order(fields);
        let current = self.field();
        let at = order.iter().position(|i| *i == current).unwrap_or(0);
        let next = (at as isize + by).rem_euclid(order.len() as isize);
        self.goto_field(order[next as usize])
    }

    pub(super) fn goto_field(&mut self, index: usize) -> Result<()> {
        if let Some(choice) = &mut self.destination {
            choice.focused = false;
        }
        let mut line = format!("{}{}", self.left, self.right);
        let missing = index.saturating_sub(line.matches('|').count());
        if missing > 0 {
            ensure!(
                line.len() + missing * 3 <= 2048,
                "{}",
                tr("Use one short line")
            );
            line.push_str(&" | ".repeat(missing));
        }
        let end = line
            .match_indices('|')
            .nth(index)
            .map_or(line.len(), |(i, _)| i);
        // Skip the space before a separator, but not whitespace in an empty field.
        let prefix = &line[..end];
        let part = prefix.rsplit('|').next().unwrap_or_default();
        let cursor = if part.trim().is_empty() {
            end
        } else {
            prefix.trim_end().len()
        };
        self.right = line.split_off(cursor);
        self.left = line;
        Ok(())
    }

    pub(super) fn draw_fields(
        &self,
        names: &[Field],
        area: Rect,
        lines: &mut Vec<Line<'static>>,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let line = format!("{}{}", self.left, self.right);
        let width = names
            .iter()
            .map(|name| name.name().width())
            .max()
            .unwrap_or(0);
        let visible = (area.height as usize).saturating_sub(lines.len() + 1);
        if area.width as usize <= width + 8
            || visible == 0
            || line.matches('|').count() >= names.len()
        {
            lines.push(Line::from(self.prompt(area.width)));
            return;
        }
        let all_day = names.first() == Some(&Field::Start)
            && line
                .split('|')
                .next()
                .is_some_and(|s| s.trim().parse::<chrono::NaiveDate>().is_ok());
        let fields: Vec<_> = line.split('|').collect();
        let order = field_order(names);
        let focus = self.field();
        let row = order.iter().position(|i| *i == focus).unwrap_or(0);
        let skip = (row + 1).saturating_sub(visible);
        for index in order.into_iter().skip(skip).take(visible) {
            let name = names[index];
            let label = match (all_day, name) {
                (true, Field::Start) => tr("All day"),
                (true, Field::End) => tr("Through"),
                _ => name.name(),
            };
            let padding = format!(
                "{}{}",
                " ".repeat(width.saturating_sub(label.width())),
                if name.selectable() { '▾' } else { ' ' }
            );
            let value = fields.get(index).copied().unwrap_or_default().trim();
            let field = if index == focus && !self.destination.is_some_and(|d| d.focused) {
                let active = Draft {
                    memo_source: None,
                    destination: None,
                    suggested_due: None,
                    form: super::Form::Main,
                    left: self
                        .left
                        .rsplit('|')
                        .next()
                        .unwrap_or_default()
                        .trim_start()
                        .to_owned(),
                    right: self.right.split('|').next().unwrap_or_default().to_owned(),
                };
                let prompt = active.prompt(area.width - width as u16 - 2);
                Line::styled(
                    format!("{label}{padding} {prompt}"),
                    Style::default().fg(Color::Cyan),
                )
            } else {
                Line::from(format!("{label}{padding}   {value}"))
            };
            hits.push((
                Rect::new(0, lines.len() as u16, area.width, 1),
                Hit::Field(index),
            ));
            lines.push(field);
        }
    }
}
