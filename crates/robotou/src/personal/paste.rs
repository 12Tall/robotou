//! Review pasted items without changing the active draft or writing to storage.
use super::{link, Board, Draft, Field, Form, Handled, KeyCode, Mode, Planner};
use crate::todo::Tasks;
use anyhow::{ensure, Context, Result};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::i18n::{tr, trf};
use rusqlite::Connection;

pub(super) struct Preview {
    destination: Option<crate::calendar::destination::Destination>,
    previous: Box<Mode>,
    rows: Vec<String>,
    tasks: bool,
    scroll: u16,
    max_scroll: u16,
    page: u16,
}

fn event_line(start: &str, line: &str) -> String {
    // Let the event parser reject bad clock values. Treating 25:00 as
    // part of a title would silently schedule that event at the default hour.
    let time = line
        .split(|c: char| c.is_whitespace() || c == '|')
        .next()
        .unwrap_or_default();
    if time
        .split_once(':')
        .is_some_and(|(hour, _)| !hour.is_empty() && hour.bytes().all(|b| b.is_ascii_digit()))
    {
        let mut fields = start.split_whitespace();
        let date = fields.next().unwrap_or_default();
        let zone = fields.nth(1).map_or(String::new(), |z| format!(" {z}"));
        let rest = line[time.len()..].trim_start();
        let title = rest.strip_prefix('|').unwrap_or(rest).trim_start();
        return format!("{date} {time}{zone} | {title}");
    }
    if line.contains('|') {
        line.to_owned()
    } else {
        format!("{start} | {line}")
    }
}

fn prepare<B: Board>(draft: &Draft, text: &str) -> Result<Vec<String>> {
    let fields = draft.form.fields::<B>();
    let template = format!("{}{}", draft.left, draft.right);
    let mut date = "";
    for (i, value) in template.split('|').map(str::trim).enumerate() {
        if matches!(fields.get(i), Some(Field::Due | Field::Start)) {
            date = value;
        } else {
            ensure!(
                value.is_empty(),
                "{}",
                tr("Paste the list into a blank new form")
            );
        }
    }
    let mut rows = Vec::new();
    let mut bytes = 0;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let row = if fields.first() == Some(&Field::Start) {
            event_line(date, line)
        } else if line.contains('|') || date.is_empty() {
            line.to_owned()
        } else {
            format!("{line} | {date}")
        };
        bytes += row.len();
        ensure!(
            rows.len() < 100 && bytes <= 48 * 1024,
            "{}",
            tr("Paste up to 100 items and 48 KiB at a time")
        );
        let valid = if row.len() > 2048 {
            Err(anyhow::anyhow!(tr("Use one short line")))
        } else if matches!(draft.form, Form::LinkedTask(None)) {
            Tasks::validate_new(&row)
        } else {
            B::validate_new(&row)
        };
        valid.map_err(|err| {
            anyhow::anyhow!(trf(
                "Line {line} — {error}",
                &[
                    ("line", &(index + 1).to_string()),
                    ("error", &err.to_string())
                ]
            ))
        })?;
        rows.push(row);
    }
    ensure!(!rows.is_empty(), "{}", tr("Nothing here."));
    Ok(rows)
}

fn insert_all<B: Board>(
    board: &B,
    db: &Connection,
    rows: &[String],
    destination: Option<crate::calendar::destination::Destination>,
) -> Result<i64> {
    let tx = db.unchecked_transaction()?;
    for row in rows {
        board.save(&tx, None, row)?;
        if let Some(choice) = destination {
            choice.apply(&tx, tx.last_insert_rowid())?;
        }
    }
    let last = tx.last_insert_rowid();
    tx.commit()?;
    Ok(last)
}

impl<B: Board> Planner<B> {
    fn dismiss_preview(&mut self) {
        if let Mode::Paste(preview) = &mut self.mode {
            self.mode = std::mem::replace(&mut *preview.previous, Mode::Browse);
            self.message.clear();
            self.hits.clear();
        }
    }

    pub(super) fn try_preview(&mut self, text: &str) -> bool {
        if self.db.is_none() || !self.marked.is_empty() || text.trim().is_empty() {
            return matches!(self.mode, Mode::Paste(_));
        }
        // Re-pasting replaces the preview. If the replacement is invalid,
        // there must not be an older batch left for Ctrl+S to submit.
        let replacing = matches!(self.mode, Mode::Paste(_));
        if replacing {
            self.dismiss_preview();
        }
        let initial;
        let draft = match &self.mode {
            Mode::Browse => {
                let date = self
                    .active_index()
                    .and_then(|i| self.rows.get(i))
                    .and_then(|r| r.date);
                initial = self.board.initial(date, self.slot.map(|s| s.hour));
                &initial
            }
            Mode::Edit(None, draft)
                if matches!(draft.form, Form::Main | Form::LinkedTask(None))
                    && (replacing || text.trim_end_matches(['\r', '\n']).contains('\n')) =>
            {
                draft
            }
            _ => return false,
        };
        let tasks = draft.form.fields::<B>().contains(&Field::Due);
        match prepare::<B>(draft, text) {
            Ok(rows) => {
                let destination = if tasks {
                    None
                } else {
                    draft
                        .destination
                        .or_else(|| self.calendar.as_ref().map(|c| c.choice(None)))
                };
                let previous = Box::new(std::mem::replace(&mut self.mode, Mode::Browse));
                self.mode = Mode::Paste(Preview {
                    destination,
                    previous,
                    rows,
                    tasks,
                    scroll: 0,
                    max_scroll: 0,
                    page: 1,
                });
                self.message.clear();
            }
            Err(err) => self.message = err.to_string(),
        }
        self.hits.clear();
        true
    }

    pub(super) fn preview_key(&mut self, code: KeyCode) -> Result<Handled> {
        let Mode::Paste(preview) = &mut self.mode else {
            unreachable!()
        };
        match code {
            KeyCode::Esc => self.dismiss_preview(),
            KeyCode::Enter => {
                let linked = matches!(&*preview.previous, Mode::Edit(_, d) if matches!(d.form, Form::LinkedTask(None)));
                let count = preview.rows.len();
                let follow = if linked {
                    let db = link::store(self.root.as_deref(), false)?;
                    insert_all(&Tasks::default(), &db, &preview.rows, None)?;
                    None
                } else {
                    let db = self.db.as_ref().context("No local profile")?;
                    let last = insert_all(&self.board, db, &preview.rows, preview.destination)?;
                    B::BATCH.then_some(last)
                };
                self.mode = Mode::Browse;
                self.refresh_following(follow);
                if self.message.is_empty() {
                    self.message = trf("Saved {count} items", &[("count", &count.to_string())]);
                }
            }
            KeyCode::Home => preview.scroll = 0,
            KeyCode::End => preview.scroll = preview.max_scroll,
            KeyCode::Up => preview.scroll = preview.scroll.saturating_sub(1),
            KeyCode::Down => {
                preview.scroll = preview.scroll.saturating_add(1).min(preview.max_scroll)
            }
            KeyCode::PageUp => preview.scroll = preview.scroll.saturating_sub(preview.page),
            KeyCode::PageDown => {
                preview.scroll = preview
                    .scroll
                    .saturating_add(preview.page)
                    .min(preview.max_scroll)
            }
            _ => {}
        }
        Ok(Handled::Yes)
    }
}

impl Preview {
    pub(super) fn draw(&mut self, area: Rect, buf: &mut Buffer, buttons: Line<'_>, error: &str) {
        let title = if self.tasks {
            tr("New tasks")
        } else {
            tr("New events")
        };
        let target = self
            .destination
            .map(|d| format!("{} · ", d.label()))
            .unwrap_or_default();
        let header = format!(
            "{target}{title} ({}) · {}  ↑↓  Esc",
            self.rows.len(),
            tr("Preview")
        );
        Line::styled(header, Style::default().fg(Color::Cyan))
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        if area.height < 3 {
            return;
        }
        buttons.render(Rect::new(area.x, area.bottom() - 1, area.width, 1), buf);
        let mut body = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
        if !error.is_empty() {
            Line::styled(error, Style::default().fg(Color::Yellow))
                .render(Rect::new(body.x, body.y, body.width, 1), buf);
            body.y += 1;
            body.height -= 1;
        }
        let lines: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| Line::from(format!("{}. {row}", i + 1)))
            .collect();
        let content = Paragraph::new(lines).wrap(Wrap { trim: false });
        self.page = body.height.max(1);
        self.max_scroll = (content.line_count(body.width).min(u16::MAX as usize) as u16)
            .saturating_sub(self.page);
        self.scroll = self.scroll.min(self.max_scroll);
        content.scroll((self.scroll, 0)).render(body, buf);
    }
}
