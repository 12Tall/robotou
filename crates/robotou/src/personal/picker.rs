//! A picker owns a proposed value. No draft or database changes until Apply.
use super::{view::Hit, Draft, Row};
use chrono::{Datelike, Local, Months, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike};
use ratatui::{
    crossterm::event::KeyCode,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use robotou_core::i18n::tr;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Field {
    Title,
    Tags,
    List,
    Note,
    Priority,
    Due,
    Clock,
    TaskAlert,
    Snooze,
    Start,
    End,
    Repeat,
    Category,
    Alert,
}

impl Field {
    pub(super) fn name(self) -> &'static str {
        tr(match self {
            Self::Title => "Title",
            Self::Tags => "Tags",
            Self::List => "Task list",
            Self::Note => "Note",
            Self::Priority => "Priority",
            Self::Due => "Due date",
            Self::Clock => "Due time",
            Self::TaskAlert => "Reminder",
            Self::Snooze => "Snooze",
            Self::Start => "Start",
            Self::End => "End",
            Self::Repeat => "Repeat",
            Self::Category => "Category",
            Self::Alert => "Alert (min)",
        })
    }
    pub(super) fn selectable(self) -> bool {
        !matches!(self, Self::Title | Self::Note)
    }
    pub(super) fn known_values(self, draft: &Draft, rows: &[Row]) -> Vec<String> {
        match (self, &draft.form) {
            (Self::List, super::Form::Details(lists)) => lists.clone(),
            (Self::Tags, _) => {
                let mut tags = std::collections::BTreeSet::new();
                for row in rows {
                    if matches!(row.schedule, Some(super::Schedule::Event { .. })) {
                        continue;
                    }
                    if let Some((_, value)) = row.draft.rsplit_once('|') {
                        if !value.trim().is_empty() {
                            tags.insert(value.trim());
                            if tags.len() == 64 {
                                break;
                            }
                        }
                    }
                }
                tags.into_iter().map(str::to_owned).collect()
            }
            _ => Vec::new(),
        }
    }
    fn options(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Repeat => &[
                ("once", "Repeat: once"),
                ("daily", "Repeat: daily"),
                ("weekly", "Repeat: weekly"),
                ("monthly", "Repeat: monthly"),
                ("yearly", "Repeat: yearly"),
            ],
            Self::Snooze => &[
                ("10", "In 10 minutes"),
                ("30", "In 30 minutes"),
                ("60", "In one hour"),
                ("180", "In three hours"),
                ("1440", "In one day"),
                ("0", "Dismiss reminder"),
            ],
            Self::TaskAlert | Self::Alert => &[
                ("", "No reminder"),
                ("0", "At start"),
                ("5", "5 min"),
                ("10", "10 min"),
                ("15", "15 min"),
                ("30", "30 min"),
                ("60", "60 min"),
                ("120", "120 min"),
            ],
            Self::Priority => &[("1", "1 High"), ("2", "2 Normal"), ("3", "3 Low")],
            _ => &[],
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Pick {
    Key(KeyCode),
    Day(NaiveDate),
    Option(usize),
    Step(usize, i32),
}

pub(super) struct Picker {
    pub index: usize,
    field: Field,
    selected: usize,
    when: NaiveDateTime,
    offset: String,
    date_only: bool,
    options: Vec<(String, String)>,
}

impl Picker {
    // A navigation target is a required civil date, like an all-day start.
    pub fn jump(day: NaiveDate) -> Self {
        Self {
            field: Field::Start,
            index: 0,
            selected: 0,
            when: day.and_time(NaiveTime::MIN),
            offset: String::new(),
            date_only: true,
            options: Vec::new(),
        }
    }

    pub fn new(field: Field, index: usize, draft: &Draft, rows: &[Row]) -> Option<Self> {
        if !field.selectable() {
            return None;
        }
        let line = format!("{}{}", draft.left, draft.right);
        let raw = line.split('|').nth(index).unwrap_or_default().trim();
        let mut options: Vec<_> = field
            .options()
            .iter()
            .map(|(value, label)| {
                let label = if field == Field::TaskAlert && *value == "0" {
                    "At deadline"
                } else {
                    *label
                };
                (value.to_string(), tr(label).to_string())
            })
            .collect();
        if field == Field::Category {
            options.push((String::new(), tr("Clear").to_owned()));
            options.extend(
                crate::calendar::CATEGORIES
                    .iter()
                    .map(|(id, label, _)| (id.to_string(), tr(label).to_owned())),
            );
        }
        if matches!(field, Field::List | Field::Tags) {
            let values = field.known_values(draft, rows);
            if values.is_empty() {
                return None;
            }
            options.push((String::new(), tr("Clear").to_owned()));
            options.extend(values.into_iter().map(|value| (value.clone(), value)));
        }
        // Keep non-preset values such as an existing 37-minute reminder.
        if !options.is_empty() && !raw.is_empty() && !options.iter().any(|(value, _)| value == raw)
        {
            options.push((raw.to_string(), raw.to_string()));
        }
        let selected = options
            .iter()
            .position(|(v, _)| v == raw)
            .unwrap_or(usize::from(matches!(field, Field::Priority | Field::Clock)));
        let parse = |s: &str| {
            NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M")
                .ok()
                .filter(|t| (1..=9999).contains(&t.year()))
        };
        let today = Local::now().date_naive().and_hms_opt(9, 0, 0).unwrap();
        let start = line.split('|').next().unwrap_or_default().trim();
        let day = start
            .parse::<NaiveDate>()
            .ok()
            .filter(|d| (1..=9999).contains(&d.year()));
        let date_only =
            field == Field::Due || (matches!(field, Field::Start | Field::End) && day.is_some());
        let datetime = start
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        let offset = start
            .split_whitespace()
            .nth(2)
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        let start = parse(&datetime).unwrap_or(today);
        let when = match field {
            _ if date_only => raw
                .parse::<NaiveDate>()
                .ok()
                .filter(|d| (1..=9999).contains(&d.year()))
                .or(if field == Field::End { day } else { None })
                .unwrap_or(today.date())
                .and_time(today.time()),
            Field::Clock => NaiveTime::parse_from_str(raw, "%H:%M")
                .map(|t| today.date().and_time(t))
                .unwrap_or(today),
            Field::Start => start,
            Field::End => parse(raw)
                .or_else(|| {
                    NaiveTime::parse_from_str(raw, "%H:%M")
                        .ok()
                        .map(|time| start.date().and_time(time))
                })
                .unwrap_or(start + TimeDelta::hours(1)),
            _ => today,
        };
        Some(Self {
            index,
            field,
            selected,
            when,
            offset,
            date_only,
            options,
        })
    }

    fn step(&mut self, part: usize, amount: i32) {
        let next = match part {
            0 => self.when + TimeDelta::days(amount.into()),
            1 => self.when + TimeDelta::hours(amount.into()),
            _ => self.when + TimeDelta::minutes(amount.into()),
        };
        if (1..=9999).contains(&next.year()) {
            self.when = next;
        }
    }

    pub fn change(&mut self, action: Pick) -> Option<String> {
        let options = &self.options;
        match action {
            Pick::Day(day) => self.when = day.and_time(self.when.time()),
            Pick::Option(i) => return Some(options.get(i)?.0.clone()),
            Pick::Step(part, n) => {
                self.selected = part;
                self.step(part, n);
            }
            Pick::Key(key) if !options.is_empty() => match key {
                KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                    self.selected = (self.selected + options.len() - 1) % options.len()
                }
                KeyCode::Down | KeyCode::Right => {
                    self.selected = (self.selected + 1) % options.len()
                }
                KeyCode::Enter | KeyCode::Tab => return Some(options[self.selected].0.clone()),
                _ => {}
            },
            Pick::Key(key) => match key {
                KeyCode::Enter => {
                    return Some(match self.field {
                        _ if self.date_only => self.when.date().to_string(),
                        Field::Clock => self.when.format("%H:%M").to_string(),
                        Field::Start => {
                            format!("{}{}", self.when.format("%Y-%m-%d %H:%M"), self.offset)
                        }
                        _ => self.when.format("%Y-%m-%d %H:%M").to_string(),
                    })
                }
                KeyCode::Delete if self.field != Field::Start => return Some(String::new()),
                KeyCode::Tab | KeyCode::BackTab if self.field == Field::Clock => {
                    self.selected = 3 - self.selected
                }
                KeyCode::Tab | KeyCode::BackTab if !self.date_only => {
                    self.selected = (self.selected + if key == KeyCode::Tab { 1 } else { 2 }) % 3;
                }
                KeyCode::Char('t') => {
                    self.when = Local::now().date_naive().and_time(self.when.time())
                }
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::Char('[' | ']')
                    if self.field != Field::Clock =>
                {
                    let next = match key {
                        KeyCode::PageUp => self.when - Months::new(1),
                        KeyCode::PageDown => self.when + Months::new(1),
                        KeyCode::Char('[') => self.when - Months::new(12),
                        _ => self.when + Months::new(12),
                    };
                    if (1..=9999).contains(&next.year()) {
                        self.when = next;
                    }
                }
                KeyCode::Up if self.selected == 0 => self.step(0, -7),
                KeyCode::Down if self.selected == 0 => self.step(0, 7),
                KeyCode::Up | KeyCode::Right => self.step(self.selected, 1),
                KeyCode::Down | KeyCode::Left => self.step(self.selected, -1),
                _ => {}
            },
        }
        None
    }

    pub fn draw(&self, area: Rect, hits: &mut Vec<(Rect, Hit)>) -> Vec<Line<'static>> {
        let mut lines = vec![];
        let options = &self.options;
        let mut button =
            |line: &mut Line<'static>, y: usize, s: String, action: Pick, active: bool| {
                let x = line.width() as u16;
                let width = s.width() as u16;
                let mut style = Style::default().fg(Color::Cyan);
                if active {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                if x + width <= area.width && y < area.height as usize {
                    hits.push((Rect::new(x, y as u16, width, 1), Hit::Pick(action)));
                }
                line.push_span(Span::styled(s, style));
            };
        if !options.is_empty() {
            lines.push(Line::from(self.field.name()));
            let first =
                (self.selected + 1).saturating_sub(area.height.saturating_sub(2).max(1) as usize);
            for (i, (_, label)) in options
                .iter()
                .enumerate()
                .skip(first)
                .take(area.height.saturating_sub(2).max(1) as usize)
            {
                let mut line = Line::default();
                button(
                    &mut line,
                    lines.len(),
                    format!(
                        "{} {}",
                        if self.selected == i { '›' } else { ' ' },
                        robotou_core::cells::cut(label, area.width.saturating_sub(2) as usize)
                    ),
                    Pick::Option(i),
                    self.selected == i,
                );
                lines.push(line);
            }
        } else {
            if self.field == Field::Clock {
                lines.push(Line::from(self.field.name()));
            } else {
                let mut header = Line::default();
                let today = tr("Today");
                // Date plus four three-column buttons and a padded Today label.
                let roomy = 10 + 4 * 3 + today.width() + 2 <= area.width as usize;
                for (label, key) in [
                    ("«", KeyCode::Char('[')),
                    ("‹", KeyCode::PageUp),
                    ("›", KeyCode::PageDown),
                    ("»", KeyCode::Char(']')),
                ] {
                    if key == KeyCode::PageDown {
                        header.push_span(self.when.format("%Y-%m-%d").to_string());
                    }
                    let title = if roomy {
                        format!(" {label} ")
                    } else {
                        format!("{label} ")
                    };
                    button(&mut header, 0, title, Pick::Key(key), false);
                }
                button(
                    &mut header,
                    0,
                    if roomy {
                        format!(" {today} ")
                    } else {
                        today.to_owned()
                    },
                    Pick::Key(KeyCode::Char('t')),
                    false,
                );
                lines.push(header);
                let first = self.when.date().with_day(1).unwrap();
                let offset = first.weekday().num_days_from_monday() as usize;
                let count = (first + Months::new(1) - first).num_days() as usize;
                let weeks = (offset + count).div_ceil(7);
                if area.width >= 28 && area.height as usize >= weeks + 4 {
                    lines.push(Line::from(tr("Mo  Tu  We  Th  Fr  Sa  Su")));
                    lines.resize(2 + weeks, Line::default());
                    lines[2].push_span("    ".repeat(offset));
                    for i in 0..count {
                        let day = first + TimeDelta::days(i as i64);
                        let y = 2 + (i + offset) / 7;
                        let active = day == self.when.date();
                        button(
                            &mut lines[y],
                            y,
                            format!(
                                "{:2}{}",
                                day.day(),
                                super::china_schedule::kind(day).map_or("  ", |k| k.badge())
                            ),
                            Pick::Day(day),
                            active,
                        );
                    }
                } else if area.height >= if self.date_only { 3 } else { 4 } {
                    // Keep single-day adjustments accessible without a month grid.
                    let mut days = Line::default();
                    for (label, key) in [(" −1 ", KeyCode::Left), (" +1 ", KeyCode::Right)] {
                        button(&mut days, lines.len(), label.into(), Pick::Key(key), false);
                    }
                    lines.push(days);
                }
            }
            if !self.date_only {
                let mut time = Line::default();
                for (part, number) in [(1, self.when.hour()), (2, self.when.minute())] {
                    button(
                        &mut time,
                        lines.len(),
                        " − ".into(),
                        Pick::Step(part, -1),
                        false,
                    );
                    button(
                        &mut time,
                        lines.len(),
                        format!("{number:02}"),
                        Pick::Step(part, 0),
                        self.selected == part,
                    );
                    button(
                        &mut time,
                        lines.len(),
                        " + ".into(),
                        Pick::Step(part, 1),
                        false,
                    );
                    if part == 1 {
                        time.push_span(":");
                    }
                }
                button(
                    &mut time,
                    lines.len(),
                    " +15m ".into(),
                    Pick::Step(2, 15),
                    false,
                );
                lines.push(time);
            }
        }
        let mut footer = Line::default();
        button(
            &mut footer,
            lines.len(),
            format!(" {} ", tr("Apply")),
            Pick::Key(KeyCode::Enter),
            false,
        );
        button(
            &mut footer,
            lines.len(),
            format!(" {} ", tr("Cancel")),
            Pick::Key(KeyCode::Esc),
            false,
        );
        if matches!(self.field, Field::End | Field::Due | Field::Clock) {
            button(
                &mut footer,
                lines.len(),
                format!(" {} ", tr("Clear")),
                Pick::Key(KeyCode::Delete),
                false,
            );
        }
        lines.push(footer);
        if self.field == Field::Clock {
            lines.push(Line::from(tr("Tab: hour / minute")));
        } else if options.is_empty() {
            if lines.len() + 1 < area.height as usize {
                let detail = super::almanac::labels(self.when.date()).summary(area.width);
                if !detail.is_empty() {
                    lines.push(Line::from(detail));
                }
            }
            if !self.date_only {
                lines.push(Line::from(tr("Tab: date / hour / minute")));
            }
            lines.push(Line::from(tr(
                "←→ Day · ↑↓ Week · PgUp/PgDn Month · [ ] Year",
            )));
        }
        lines
    }
}
