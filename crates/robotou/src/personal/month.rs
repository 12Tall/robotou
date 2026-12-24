//! A date owns the whole cell except for the checkbox of a named task preview.
use super::{
    almanac,
    china_schedule::DayKind,
    view::{Day, Hit},
    Row,
};
use chrono::{Datelike, Local, NaiveDate};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use robotou_core::i18n::tr;
use unicode_width::UnicodeWidthStr;

fn fit(text: &str, width: usize) -> String {
    let mut out = robotou_core::cells::cut(text, width);
    out.push_str(&" ".repeat(width.saturating_sub(out.width())));
    out
}

pub(super) fn draw(
    area: Rect,
    side_agenda: bool,
    days: &[Day],
    rows: &[Row],
    selected: Option<NaiveDate>,
    lines: &mut Vec<Line<'static>>,
    hits: &mut Vec<(Rect, Hit)>,
) {
    let offset = days[0].date.weekday().num_days_from_monday() as usize;
    let weeks = (offset + days.len()).div_ceil(7);
    let width = (area.width as usize / 7).min(18);
    // Reserve a day heading and at least one agenda row. Compact panes retain
    // the same date selection even when there is no room for a month grid.
    let available = (area.height as usize).saturating_sub(lines.len() + 3);
    if width < 4 || available < weeks {
        // A single week still leaves room for details on short screens.
        if let Some(date) = selected.filter(|_| width >= 3 && available >= 1) {
            let monday = date - chrono::Days::new(date.weekday().num_days_from_monday().into());
            let mut week = Line::default();
            for day in days
                .iter()
                .filter(|d| d.date >= monday && (d.date - monday).num_days() < 7)
            {
                let x = day.date.weekday().num_days_from_monday() as usize * width;
                week.push_span(" ".repeat(x.saturating_sub(week.width())));
                let active = day.date == date;
                let style = if active {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD)
                } else if day.date == Local::now().date_naive() {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::UNDERLINED)
                } else {
                    Style::default()
                };
                let marker = if day.due {
                    '□'
                } else if day.hours != 0 {
                    '•'
                } else {
                    ' '
                };
                week.push_span(Span::styled(
                    fit(&format!("{:2}{marker}", day.date.day()), width),
                    style,
                ));
                hits.push((
                    Rect::new(x as u16, lines.len() as u16, width as u16, 1),
                    Hit::Day(day.index),
                ));
            }
            lines.push(week);
        }
        return;
    }
    let desktop = robotou_core::graphics::cell_size().is_some() && width >= 7;
    // Keep row positions stable as the selection moves. On short desktop
    // windows, budget for the busiest day instead of showing one agenda row.
    let available = if desktop && !side_agenda {
        let extra = days.iter().map(|d| d.count).max().unwrap_or(0).clamp(1, 5) - 1;
        available.saturating_sub(extra).max(weeks)
    } else {
        available
    };
    let height = (available / weeks).min(if desktop {
        6
    } else if width >= 10 && area.height >= 27 {
        3
    } else if width >= 7 {
        2
    } else {
        1
    });
    let mut weekdays = Line::default();
    for (col, name) in tr("Mo  Tu  We  Th  Fr  Sa  Su")
        .split_whitespace()
        .enumerate()
    {
        let color = if col >= 5 {
            Color::LightMagenta
        } else {
            Color::Gray
        };
        weekdays.push_span(Span::styled(
            fit(&format!(" {name}"), width),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    lines.push(weekdays.style(Style::default().fg(Color::DarkGray)));
    let today = Local::now().date_naive();
    let start = lines.len();
    lines.resize(start + weeks * height, Line::default());
    for line in &mut lines[start..start + height] {
        line.push_span(" ".repeat(offset * width));
    }
    for (i, day) in days.iter().enumerate() {
        let col = (offset + i) % 7;
        let top = start + (offset + i) / 7 * height;
        let labels = almanac::labels(day.date);
        let active = selected == Some(day.date);
        let mut style = Style::default();
        if day.date == today && !desktop {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        if labels.kind == Some(DayKind::Work) {
            style = style.fg(Color::Blue).add_modifier(Modifier::BOLD);
        } else if labels.festival || labels.kind == Some(DayKind::Off) {
            style = style.fg(Color::Yellow);
        } else if labels.term {
            style = style.fg(Color::Green);
        } else if col >= 5 {
            style = style.fg(Color::Magenta);
        }
        if desktop {
            style = style.add_modifier(Modifier::BOLD);
            if active {
                style = style.fg(Color::LightCyan);
            }
        } else if active {
            style = style
                .fg(Color::Cyan)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
        let marker = if day.due {
            '□'
        } else if day.hours != 0 {
            '•'
        } else {
            ' '
        };
        let number = if active && !desktop {
            format!("[{:2}]", day.date.day())
        } else {
            format!(" {:2} ", day.date.day())
        };
        let status = if day.date == today {
            '●'
        } else if labels.festival {
            '★'
        } else {
            ' '
        };
        let badge = if marker == ' ' { status } else { marker };
        // In compact cells the heading also carries the selected day's badge.
        let mut first = match (width, labels.kind) {
            (4..=6, _) if active => number,
            (4..=6, Some(k)) => format!("{:2}{}", day.date.day(), k.badge()),
            (7, Some(k)) => format!("{number}{}", k.badge()),
            (_, Some(k)) => format!("{number}{}{marker}", k.badge()),
            (4 | 5, None) => format!(" {:2}{badge}", day.date.day()),
            (6, None) => format!("{number}{badge}"),
            _ => format!("{number}{status}{marker}"),
        };
        if day.count > 1 && first.width() + 2 < width {
            if desktop && first.width() + 3 < width {
                first.push(' ');
            }
            first.push_str(&day.count.to_string());
        }
        let lunar = if (labels.festival || labels.term) && labels.cell.width() >= width {
            "★"
        } else {
            &labels.cell
        };
        let preview = rows
            .get(day.index)
            .filter(|row| row.schedule.is_some())
            .and_then(|row| row.label.split_once("  "))
            .map_or("", |(_, title)| title);
        for (n, text) in [first.as_str(), lunar, preview]
            .into_iter()
            .chain(std::iter::repeat(""))
            .take(height)
            .enumerate()
        {
            let gap = usize::from(width > 4);
            let ink = match n {
                1 if !active && !labels.festival && !labels.term => {
                    Style::default().fg(Color::DarkGray)
                }
                2 if !active => Style::default().fg(Color::Cyan),
                _ => style,
            };
            let ink = if desktop && n < height.saturating_sub(1).max(3) {
                let shade = match (active, col >= 5) {
                    (true, _) => Color::Rgb(34, 74, 91),
                    (false, true) => Color::Rgb(36, 35, 54),
                    _ => Color::Rgb(26, 37, 51),
                };
                ink.bg(shade)
            } else {
                ink
            };
            let content = if n == 0 || width <= 6 {
                text.into()
            } else {
                format!(" {text}")
            };
            // The heading marker summarizes the day. Only a named preview
            // identifies one task and may be completed from the grid.
            if n == 2 && !text.is_empty() {
                let bounds = Rect::new(
                    (col * width) as u16,
                    (top + n) as u16,
                    (width - gap) as u16,
                    1,
                );
                hits.extend(super::view::due_check(
                    &rows[day.index],
                    day.index,
                    &content,
                    bounds,
                ));
            }
            lines[top + n].push_span(Span::styled(fit(&content, width - gap), ink));
            if gap != 0 {
                lines[top + n].push_span(" ");
            }
        }
        hits.push((
            Rect::new(
                (col * width) as u16,
                top as u16,
                width as u16,
                height as u16,
            ),
            Hit::Day(day.index),
        ));
    }
}

impl<B: super::Board> super::Planner<B> {
    pub(super) fn draw_month(
        &mut self,
        area: Rect,
        buf: &mut ratatui::buffer::Buffer,
        mut lines: Vec<Line<'static>>,
    ) {
        use super::Schedule;
        use ratatui::widgets::{Paragraph, Widget};
        let top = lines.len();
        let selected = self.rows.get(self.selected).and_then(|r| r.date);
        let wide = area.width >= 112 && area.height >= 14;
        let grid_width = if wide {
            (area.width - 40).min(126) / 7 * 7
        } else {
            area.width
        };
        let grid = Rect {
            width: grid_width,
            ..area
        };
        draw(
            grid,
            wide,
            &self.grid,
            &self.rows,
            selected,
            &mut lines,
            &mut self.hits,
        );
        let desktop = robotou_core::graphics::cell_size().is_some();
        let (x, mut y) = if wide {
            (grid_width + 2, top)
        } else {
            (0, lines.len())
        };
        Paragraph::new(lines).render(area, buf);
        let width = area.width - x;
        let end = area.height as usize;
        if y >= end {
            return;
        }
        let mut details = vec![];
        if let Some(date) = selected {
            let summary = almanac::labels(date).summary(width.saturating_sub(12));
            details.push(Line::styled(
                format!("{date}  {summary}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let first = self.rows.partition_point(|r| r.date < selected);
        let count = self.rows[first..]
            .iter()
            .take_while(|r| r.date == selected)
            .count();
        if desktop && !details.is_empty() {
            let title = details[0].to_string();
            details[0] = Line::styled(
                fit(&title, width.into()),
                Style::default()
                    .bg(Color::Rgb(29, 45, 63))
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        }
        let room = (end - y).saturating_sub(details.len());
        let expanded = desktop && wide && room >= count * 2 && count > 0;
        let stride = if expanded { 2 } else { 1 };
        let available = room / stride;
        let offset = (self.selected - first)
            .saturating_sub(available / 2)
            .min(count.saturating_sub(available));
        let origin = y;
        y += details.len();
        for i in (first + offset..first + count).take(available) {
            let row = &self.rows[i];
            let active = i == self.selected;
            let style = match row.schedule {
                Some(Schedule::Event { color, .. }) => {
                    Style::default().fg(color.unwrap_or(Color::Cyan))
                }
                Some(Schedule::Due(_)) => Style::default().fg(Color::Yellow),
                None => Style::default().fg(Color::Gray),
            };
            let mut hit = Hit::Row(i);
            let mut text = if row.schedule.is_none() && row.date.is_some() {
                hit = Hit::Key(ratatui::crossterm::event::KeyCode::Char('n'));
                format!("＋ {}", tr("n New"))
            } else {
                let label = row
                    .label
                    .strip_prefix(
                        &row.date
                            .map(|d| d.format("%m-%d ").to_string())
                            .unwrap_or_default(),
                    )
                    .unwrap_or(&row.label);
                format!("{} {label}", if active { "›" } else { " " })
            };
            if !self.day_popup {
                self.hits.extend(super::view::due_check(
                    row,
                    i,
                    &text,
                    Rect::new(x, y as u16 + u16::from(expanded), width, 1),
                ));
            }
            if desktop && row.schedule.is_some() {
                let bg = if active {
                    Color::Rgb(34, 74, 91)
                } else if (i - first).is_multiple_of(2) {
                    Color::Rgb(21, 31, 43)
                } else {
                    Color::Rgb(16, 24, 34)
                };
                let base = Style::default().bg(bg);
                let status = self
                    .calendar
                    .as_ref()
                    .zip(row.key)
                    .map(|(info, key)| info.status(key));
                let badge = status.map_or("", |s| s.label());
                let fg = match status {
                    Some(crate::calendar::destination::Status::Synced) => Color::Green,
                    Some(crate::calendar::destination::Status::Local) | None => Color::Gray,
                    _ => Color::Yellow,
                };
                let prefix = if active { "› " } else { "  " };
                let label = text.strip_prefix(prefix).unwrap_or(&text);
                let (when, name) = if matches!(row.schedule, Some(Schedule::Due(_))) {
                    (tr("Todo"), label)
                } else {
                    label.split_once("  ").unwrap_or(("", label))
                };
                let size = width as usize;
                let badge_width = if badge.is_empty() || badge.width() + 15 > size {
                    0
                } else {
                    badge.width() + 1
                };
                let left = size - badge_width;
                let main = if expanded {
                    format!("{prefix}{when}")
                } else {
                    text.clone()
                };
                let mut line = Line::from(vec![
                    Span::styled(fit(&main, left), style.bg(bg)),
                    Span::styled(fit(badge, badge_width), base.fg(fg)),
                ]);
                if active {
                    line = line.style(base.add_modifier(Modifier::BOLD));
                }
                details.push(line);
                if expanded {
                    details.push(Line::styled(
                        fit(&format!("  {name}"), size),
                        base.fg(Color::White),
                    ));
                }
                self.hits
                    .push((Rect::new(x, y as u16, width, stride as u16), hit));
                y += stride;
                continue;
            }
            let mut line = Line::default();
            if let (Some(info), Some(key)) = (&self.calendar, row.key) {
                let status = info.status(key);
                let label = status.label();
                if width as usize >= label.width() + 16 {
                    let size = width as usize - label.width() - 1;
                    text = fit(&text, size);
                    line.push_span(Span::styled(text, style));
                    line.push_span(Span::styled(
                        format!(" {label}"),
                        Style::default().fg(match status {
                            crate::calendar::destination::Status::Local => Color::Gray,
                            crate::calendar::destination::Status::Synced => Color::Green,
                            _ => Color::Yellow,
                        }),
                    ));
                } else {
                    line.push_span(Span::styled(text, style));
                }
            } else {
                line.push_span(Span::styled(text, style));
            }
            if active {
                line =
                    line.style(Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED));
            }
            details.push(line);
            self.hits.push((Rect::new(x, y as u16, width, 1), hit));
            y += 1;
        }
        if wide {
            let divider = Style::default().fg(Color::DarkGray);
            for row in top as u16..area.height {
                buf.set_string(area.x + x - 2, area.y + row, "│", divider);
            }
        }
        Paragraph::new(details).render(
            Rect::new(
                area.x + x,
                area.y + origin as u16,
                width,
                area.height - origin as u16,
            ),
            buf,
        );
    }
}
