//! The form and fast single-line entry edit one draft, including pasted separators.
use super::{view::Hit, Draft, Field};
use anyhow::{ensure, Result};
use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::Line,
};
use robotou_core::i18n::tr;
use unicode_width::UnicodeWidthStr;

impl Draft {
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
        draft.goto_field(index)?;
        draft.form = std::mem::replace(&mut self.form, super::Form::Main);
        *self = draft;
        Ok(())
    }

    pub(super) fn field(&self) -> usize {
        self.left.matches('|').count()
    }

    pub(super) fn move_field(&mut self, by: isize, count: usize) -> Result<()> {
        let index = (self.field() as isize + by).rem_euclid(count as isize);
        self.goto_field(index as usize)
    }

    pub(super) fn goto_field(&mut self, index: usize) -> Result<()> {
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
        if area.width as usize <= width + 8
            || lines.len() + names.len() + 1 > area.height as usize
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
        let mut fields = line.split('|');
        for (index, name) in names.iter().enumerate() {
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
            let value = fields.next().unwrap_or_default().trim();
            let field = if index == self.field() {
                let active = Draft {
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
        // Reserve the final line for the dialog actions, even after an error.
        if lines.len() + 1 < area.height as usize {
            lines.push(Line::from(tr("Space/F2 choose · Ctrl+S save · Esc cancel")));
        }
    }
}
