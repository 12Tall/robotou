//! Paint and hit-test in the same pass. Pane mouse coordinates start at (0, 0).
use super::{Board, Mode, Planner, Row, Schedule};
use chrono::{Datelike, Local, NaiveDate};
use ratatui::{
    buffer::Buffer,
    crossterm::event::KeyCode,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use robotou_core::i18n::tr;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(super) enum Hit {
    Key(KeyCode),
    Dialog(KeyCode),
    Pick(super::picker::Pick),
    Field(usize),
    QuickDate(NaiveDate),
    SaveAnother,
    ClearFilter,
    Day(usize),
    Band(super::week::Band),
    Row(usize),
}

pub(super) struct Day {
    pub date: NaiveDate,
    pub index: usize,
    pub due: bool,
    pub hours: u32,
}

// Month and week have a row for every date, including empty dates. Index
// them once per refresh, not on every frame or for every pointer move.
pub(super) fn days(rows: &[Row]) -> Vec<Day> {
    let mut days: Vec<Day> = vec![];
    for (index, row) in rows.iter().enumerate() {
        let Some(date) = row.date else { continue };
        if days.last().is_none_or(|last| last.date != date) {
            days.push(Day {
                date,
                index,
                due: false,
                hours: 0,
            });
        }
    }
    for row in rows {
        let (Some(date), Some(schedule)) = (row.date, row.schedule) else {
            continue;
        };
        // Month and week rows are consecutive dates; clip long events to this grid.
        let Ok(offset) = days.binary_search_by_key(&date, |d| d.date) else {
            continue;
        };
        match schedule {
            Schedule::Due(_) => days[offset].due = true,
            Schedule::Event { start, last, .. } => {
                for day in days[offset..]
                    .iter_mut()
                    .take_while(|d| d.date <= last.date())
                {
                    day.hours |= super::week::hours(start, last, day.date);
                }
            }
        }
    }
    days
}

fn accent() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

impl<B: Board> Planner<B> {
    fn controls(&mut self, area: Rect, y: u16) -> Line<'static> {
        let mut line = Line::default();
        let browse = matches!(self.mode, Mode::Browse);
        let dialog = [
            match self.mode {
                Mode::Delete(_) => (KeyCode::Char('y'), "y Delete"),
                Mode::Filter(_) => (KeyCode::Enter, "Apply"),
                Mode::Paste(_) => (KeyCode::Enter, "Ctrl+S Save all"),
                Mode::Conflict(_) => (KeyCode::F(4), "F4 Draft copy"),
                _ => (KeyCode::Enter, "Save"),
            },
            (
                KeyCode::Esc,
                if matches!(self.mode, Mode::Conflict(_)) {
                    "Esc Discard"
                } else {
                    "Cancel"
                },
            ),
        ];
        let batch = [
            self.toggle_command(),
            (KeyCode::Char(' '), "Space Mark"),
            (KeyCode::Char('a'), "Ctrl+A All"),
            (KeyCode::Esc, "Cancel"),
        ];
        let toolbar;
        let batch_active = !self.marked.is_empty();
        let controls = if batch_active {
            &batch[..]
        } else if browse {
            toolbar = self.toolbar(area.width);
            &toolbar
        } else {
            &dialog[..]
        };
        let tight = batch_active && area.width < 44;
        let compact = tight
            && controls
                .iter()
                .map(|(_, s)| tr(s).width() + 1)
                .sum::<usize>()
                > area.width as usize;
        for &(key, label) in controls {
            let title = if compact {
                match key {
                    KeyCode::Char('D') if area.width >= 30 => tr(label).to_owned(),
                    KeyCode::Char('a') => "Ctrl+A".to_owned(),
                    KeyCode::Char(' ') => "␣".to_owned(),
                    KeyCode::Char(c) => c.to_string(),
                    _ => "Esc".to_owned(),
                }
            } else {
                tr(label).to_owned()
            };
            let x = line.width() as u16;
            let width = title.width() as u16 + if tight { 1 } else { 2 };
            if x + width > area.width {
                break;
            }
            let hit = if browse {
                Hit::Key(key)
            } else {
                Hit::Dialog(key)
            };
            self.hits.push((Rect::new(x, y, width, 1), hit));
            line.push_span(Span::styled(
                if tight {
                    format!("{title} ")
                } else {
                    format!(" {title} ")
                },
                if x == 0 {
                    accent().add_modifier(Modifier::REVERSED)
                } else if key == KeyCode::Esc {
                    Style::default().fg(Color::Gray)
                } else {
                    Style::default().fg(Color::Cyan)
                },
            ));
        }
        line
    }

    fn tabs(&mut self, width: u16, y: u16) -> Line<'static> {
        let full = B::TABS.iter().map(|s| tr(s).width() + 2).sum::<usize>();
        let width = usize::from(width);
        let active = self.board.view();
        // Preserve the current view's name when there is no room for every title.
        let compact = if width >= 3 * B::TABS.len() {
            3
        } else if width >= 2 * B::TABS.len() {
            2
        } else {
            1
        };
        let spare = width.saturating_sub(compact * B::TABS.len());
        let mut line = Line::default();
        for (i, label) in B::TABS.iter().enumerate() {
            let key = (b'1' + i as u8) as char;
            let text = if full <= width || (i == active && tr(label).width() + 2 <= spare + compact)
            {
                format!(" {} ", tr(label))
            } else {
                match compact {
                    3 => format!(" {key} "),
                    2 => format!("{key} "),
                    _ => key.to_string(),
                }
            };
            let x = line.width() as u16;
            let w = text.width() as u16;
            let style = if active == i {
                accent().add_modifier(Modifier::REVERSED)
            } else {
                Style::default().fg(Color::Gray)
            };
            if usize::from(x + w) <= width {
                self.hits
                    .push((Rect::new(x, y, w, 1), Hit::Key(KeyCode::Char(key))));
            }
            line.push_span(Span::styled(text, style));
        }
        line
    }

    fn draw_grid(&mut self, area: Rect, lines: &mut Vec<Line<'static>>) {
        let Some(first) = self.grid.first() else {
            return;
        };
        if self.grid.len() > 7 {
            let date = self.rows.get(self.selected).and_then(|row| row.date);
            super::month::draw(area, &self.grid, &self.rows, date, lines, &mut self.hits);
            return;
        }
        let offset = first.date.weekday().num_days_from_monday() as usize;
        let weeks = (offset + self.grid.len()).div_ceil(7);
        // Leave room for the selected row and its neighbours on short screens.
        if area.width < 28 || lines.len() + 1 + weeks + 3 > area.height as usize {
            return;
        }
        let timeline =
            self.grid.len() == 7 && area.width >= 32 && lines.len() + 11 <= area.height as usize;
        let gutter = if timeline { 4 } else { 0 };
        let weekdays = tr("Mo  Tu  We  Th  Fr  Sa  Su");
        let mut header = Line::styled(
            format!("{}{weekdays}", " ".repeat(gutter)),
            Style::default().fg(Color::DarkGray),
        );
        let hint = tr("PgUp/PgDn: time slot");
        if timeline && header.width() + 4 + hint.width() <= usize::from(area.width) {
            header.push_span(Span::styled(
                format!("    {hint}"),
                Style::default().fg(Color::Cyan),
            ));
        }
        lines.push(header);
        let today = Local::now().date_naive();
        let selected = self.rows.get(self.selected).and_then(|r| r.date);
        let top = lines.len();
        lines.resize(top + weeks, Line::default());
        lines[top].push_span(" ".repeat(gutter + 4 * offset));
        for (i, day) in self.grid.iter().enumerate() {
            let x = gutter + 4 * ((i + offset) % 7);
            let y = top + (i + offset) / 7;
            let mut style = if day.date == today {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::UNDERLINED)
            } else if day.due || day.hours != 0 {
                accent()
            } else {
                Style::default()
            };
            if Some(day.date) == selected {
                style = style.add_modifier(Modifier::REVERSED);
            }
            let mark = if day.due {
                '□'
            } else if day.hours != 0 {
                '•'
            } else {
                ' '
            };
            let cell = match super::china_schedule::kind(day.date) {
                Some(kind) => format!("{:2}{}", day.date.day(), kind.badge()),
                None => format!("{:2}{mark} ", day.date.day()),
            };
            lines[y].push_span(Span::styled(cell, style));
            self.hits
                .push((Rect::new(x as u16, y as u16, 4, 1), Hit::Day(day.index)));
        }
        if timeline {
            let step = if lines.len() + 15 <= area.height as usize {
                2
            } else {
                4
            };
            for hour in (0..24).step_by(step) {
                let mut line = Line::from(format!("{hour:02}  "));
                for (i, day) in self.grid.iter().enumerate() {
                    let band = super::week::Band {
                        first: day.index,
                        hour,
                        step: step as u32,
                    };
                    let busy = day.hours & band.mask() != 0;
                    let selected_band = Some(day.date) == selected
                        && self.slot.is_some_and(|s| band.mask() & (1 << s.hour) != 0);
                    let (symbol, style) = if selected_band {
                        (
                            if busy { " ■  " } else { " +  " },
                            accent().add_modifier(Modifier::REVERSED),
                        )
                    } else if busy {
                        (" ■  ", accent())
                    } else {
                        (" ·  ", Style::default().fg(Color::DarkGray))
                    };
                    line.push_span(Span::styled(symbol, style));
                    self.hits.push((
                        Rect::new(4 + 4 * i as u16, lines.len() as u16, 4, 1),
                        Hit::Band(band),
                    ));
                }
                lines.push(line);
            }
        }
    }

    pub(super) fn draw(&mut self, area: Rect, buf: &mut Buffer) {
        self.hits.clear();
        if area.is_empty() {
            return;
        }
        if let Some(picker) = &self.picker {
            let lines = picker.draw(area, &mut self.hits);
            Paragraph::new(lines).render(area, buf);
            return;
        }
        if matches!(self.mode, Mode::Paste(_)) {
            let buttons = if area.height >= 3 {
                self.controls(area, area.height - 1)
            } else {
                Line::default()
            };
            if let Mode::Paste(preview) = &mut self.mode {
                preview.draw(area, buf, buttons, &self.message);
            }
            return;
        }
        // Put the scope before the action so a narrow pane cannot hide it.
        let series = matches!(self.mode, Mode::Edit(Some(_), _) | Mode::Delete(_))
            && matches!(
                self.rows.get(self.selected).and_then(|r| r.schedule),
                Some(Schedule::Event {
                    recurring: true,
                    ..
                })
            );
        let header = if series {
            let full = if matches!(self.mode, Mode::Delete(_)) {
                tr("Delete entire series")
            } else {
                tr("Edit entire series")
            };
            if full.width() <= area.width as usize {
                full
            } else {
                tr("All dates")
            }
            .to_owned()
        } else if !self.marked.is_empty() {
            format!(
                "{} {} · Esc · {}",
                tr("Marked:"),
                self.marked.len(),
                self.board.header()
            )
        } else if let Mode::Edit(key, draft) = &self.mode {
            match draft.form {
                super::Form::Main if key.is_none() => tr(B::NEW_TITLE).to_owned(),
                super::Form::Main if B::BATCH => tr("Edit task").to_owned(),
                super::Form::Main => tr("Edit event").to_owned(),
                super::Form::Child => tr("New subtask").to_owned(),
                super::Form::Timing => tr("Task timing").to_owned(),
                super::Form::Snooze => tr("Snooze").to_owned(),
                super::Form::LinkedTask(None) => tr("New task").to_owned(),
                super::Form::LinkedTask(Some(_)) => tr("Edit task").to_owned(),
                _ => tr("Task details").to_owned(),
            }
        } else {
            self.board.header()
        };
        let header_style = if series {
            accent().fg(Color::Yellow)
        } else {
            accent()
        };
        let mut lines = vec![Line::styled(header, header_style)];
        if !self.message.is_empty() && !matches!(self.mode, Mode::Edit(..)) {
            lines.push(Line::styled(
                self.message.clone(),
                Style::default().fg(Color::Yellow),
            ));
        }
        match &mut self.mode {
            Mode::Paste(_) => unreachable!(),
            Mode::Actions(menu) => {
                menu.draw(area, buf, &mut self.hits);
                return;
            }
            Mode::Browse => {
                lines.push(self.tabs(area.width, lines.len() as u16));
                lines.push(self.controls(area, lines.len() as u16));
                self.draw_grid(area, &mut lines);
                if let Some(date) = self.rows.get(self.selected).and_then(|r| r.date) {
                    if lines.len() + 1 < area.height as usize {
                        let detail = if let Some(slot) = self.slot {
                            let hint = if slot.occupied {
                                "Enter: edit"
                            } else {
                                "Enter: new"
                            };
                            format!("{date} {:02}:00  {}", slot.hour, tr(hint))
                        } else {
                            let label =
                                super::almanac::labels(date).summary(area.width.saturating_sub(12));
                            format!("{date}  {label}")
                        };
                        lines.push(Line::styled(detail, accent()));
                    }
                }
            }
            Mode::Filter(text) => {
                lines.push(Line::from(text.prompt(area.width)));
                lines.push(Line::from(tr(
                    "Title, tag, list or note · Enter applies · empty clears · Esc cancels",
                )));
            }
            Mode::Edit(key, text) => {
                let fields = text.form.fields::<B>();
                let mut body = area;
                // A fixed feedback row prevents failed saves from moving the controls.
                if area.height >= 4 {
                    body.height -= 1;
                }
                text.draw_fields(fields, body, &mut lines, &mut self.hits);
                // Keep a row for Save / Cancel and avoid moving an existing event series.
                if lines.len() + 1 < body.height as usize
                    && matches!(self.hits.last(), Some((_, Hit::Field(_))))
                    && (fields.contains(&super::Field::Due)
                        || (key.is_none() && fields.first() == Some(&super::Field::Start)))
                {
                    let today = Local::now().date_naive();
                    let mut row = Line::default();
                    for (days, label) in [(0, "Today"), (1, "Tomorrow"), (7, "In a week")] {
                        let button = format!(" {} ", tr(label));
                        let x = row.width() as u16;
                        let width = button.width() as u16;
                        if x + width > area.width {
                            break;
                        }
                        self.hits.push((
                            Rect::new(x, lines.len() as u16, width, 1),
                            Hit::QuickDate(today + chrono::Days::new(days)),
                        ));
                        row.push_span(Span::styled(button, accent()));
                    }
                    lines.push(row);
                }
                if area.height >= 4 {
                    lines.resize(area.height as usize - 2, Line::default());
                    let hint = if !self.message.is_empty() {
                        Line::styled(self.message.clone(), Style::default().fg(Color::Yellow))
                    } else {
                        let text = match fields.get(text.field()) {
                            Some(super::Field::List | super::Field::Tags) => {
                                tr("Ctrl+Space suggest · Tab complete · Esc close")
                            }
                            Some(field) if field.selectable() => tr("F2 choose · Tab next"),
                            _ => tr("Tab next · Shift+Tab back"),
                        };
                        Line::styled(text, Style::default().fg(Color::DarkGray))
                    };
                    lines.push(hint);
                } else if !self.message.is_empty() && !series {
                    lines[0] =
                        Line::styled(self.message.clone(), Style::default().fg(Color::Yellow));
                }
            }
            Mode::Conflict(draft) => {
                let text = format!("{}{}", draft.left, draft.right);
                let hint = if B::BATCH || matches!(draft.form, super::Form::LinkedTask(_)) {
                    "Only the four task fields copy"
                } else {
                    "Copies the event or entire series"
                };
                let lines = vec![
                    Line::styled(tr("Edited or deleted elsewhere"), accent()),
                    self.controls(area, 1),
                    Line::from(tr(hint)),
                    Line::from(text),
                ];
                Paragraph::new(lines).render(area, buf);
                return;
            }
            Mode::Delete(_) => lines.push(Line::from(tr("Delete selection? y / Esc"))),
        }
        if !matches!(self.mode, Mode::Browse) {
            let y = if matches!(self.mode, Mode::Edit(..)) {
                area.height - 1
            } else {
                lines.len() as u16
            };
            lines.truncate(y as usize);
            let mut controls = self.controls(area, y);
            if self.can_add_another() {
                let label = format!(" {} ", tr("Shift+Enter Save and add"));
                let x = controls.width() as u16;
                let width = label.width() as u16;
                if x + width <= area.width {
                    self.hits
                        .push((Rect::new(x, y, width, 1), Hit::SaveAnother));
                    controls.push_span(Span::styled(label, accent()));
                }
            }
            lines.push(controls);
        }
        if matches!(self.mode, Mode::Browse)
            && self.rows.is_empty()
            && self.message.is_empty()
            && lines.len() < area.height as usize
        {
            let (label, hit) = if self.board.filtered() {
                (tr("Clear filter"), Hit::ClearFilter)
            } else {
                (tr("n New"), Hit::Key(KeyCode::Char('n')))
            };
            let button = format!(" {label} ");
            let width = button.width() as u16;
            if width <= area.width {
                self.hits
                    .push((Rect::new(0, lines.len() as u16, width, 1), hit));
            }
            let mut line = Line::styled(button, accent());
            line.push_span(if self.board.filtered() {
                tr("No matches")
            } else {
                tr("or paste a list")
            });
            lines.push(line);
        }
        let height = (area.height as usize).saturating_sub(lines.len());
        let first = self
            .selected
            .saturating_sub(height / 2)
            .min(self.rows.len().saturating_sub(height));
        for (i, row) in self.rows.iter().enumerate().skip(first).take(height) {
            self.hits
                .push((Rect::new(0, lines.len() as u16, area.width, 1), Hit::Row(i)));
            let marked = row.key.is_some_and(|key| self.marked.contains_key(&key.0));
            let prefix = if marked {
                "☑"
            } else if B::BATCH {
                "□"
            } else {
                " "
            };
            let active = self.active_index() == Some(i);
            let lead = if active { "›" } else { " " };
            let text = format!("{lead}{prefix}{}", row.label);
            let mut style = if marked {
                Style::default().fg(Color::Yellow)
            } else if B::BATCH && row.label.starts_with("✓ ") {
                Style::default().fg(Color::Green)
            } else if B::BATCH && row.label.starts_with("! ") {
                Style::default().fg(Color::LightRed)
            } else if matches!(row.schedule, Some(Schedule::Due(_))) {
                Style::default().fg(Color::Yellow)
            } else if active {
                accent()
            } else {
                Style::default()
            };
            if let Some(Schedule::Event {
                color: Some(color), ..
            }) = row.schedule
            {
                style = style.fg(color);
            }
            if active {
                style = style.add_modifier(Modifier::BOLD | Modifier::REVERSED);
            }
            lines.push(Line::styled(
                robotou_core::cells::cut(&text, area.width.into()),
                style,
            ));
        }
        Paragraph::new(lines).render(area, buf);
        if let Mode::Edit(_, draft) = &self.mode {
            if self.suggestions.is_open() {
                let index = draft.field();
                let y = self
                    .hits
                    .iter()
                    .find_map(|(rect, hit)| {
                        matches!(hit, Hit::Field(i) if *i == index).then_some(rect.y)
                    })
                    .unwrap_or(1);
                let anchor = Rect::new(area.x, area.y + y.min(area.height - 1), area.width, 1);
                self.suggestions.render(area, anchor, (area.x, area.y), buf);
            }
        }
    }
}
