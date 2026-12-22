//! Each date owns one rectangular hit target, including its lunar label and preview.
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
    let height = (available / weeks).min(if width >= 10 {
        3
    } else if width >= 7 {
        2
    } else {
        1
    });
    let mut weekdays = Line::default();
    for name in tr("Mo  Tu  We  Th  Fr  Sa  Su").split_whitespace() {
        weekdays.push_span(fit(&format!(" {name}"), width));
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
        if day.date == today {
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
        if active {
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
        let number = if active {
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
        let first = match (width, labels.kind) {
            (4..=6, _) if active => number,
            (4..=6, Some(k)) => format!("{:2}{}", day.date.day(), k.badge()),
            (7, Some(k)) => format!("{number}{}", k.badge()),
            (_, Some(k)) => format!("{number}{}{marker}", k.badge()),
            (4 | 5, None) => format!(" {:2}{badge}", day.date.day()),
            (6, None) => format!("{number}{badge}"),
            _ => format!("{number}{status}{marker}"),
        };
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
            .take(height)
            .enumerate()
        {
            let gap = usize::from(width > 4);
            lines[top + n].push_span(Span::styled(fit(text, width - gap), style));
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
