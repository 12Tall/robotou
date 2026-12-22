//! Shared presentation for path completions. Draw only the listing snapshot.
use crate::{cells, i18n::tr};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Widget,
};

#[derive(Clone, Copy, Debug)]
pub struct Picker {
    pub remote: bool,
    pub folders_only: bool,
}

fn accent() -> Style {
    Style::default().fg(Color::LightCyan)
}
fn muted() -> Style {
    Style::default().fg(Color::Rgb(143, 166, 190))
}

impl Picker {
    pub fn title(self) -> String {
        let source = if self.remote { "SSH" } else { tr("Local") };
        let kind = if self.folders_only {
            tr("Folder picker")
        } else {
            tr("File picker")
        };
        format!("{kind}  ·  {source}")
    }
}

/// Leave the full candidate untouched for quoting and dispatch. Only its name is
/// shown in the list. The trailing slash and the glyph both identify folders.
pub fn row(
    path: &str,
    folder: bool,
    selected: bool,
    mark: Option<bool>,
    width: usize,
) -> Line<'static> {
    let value = path.trim_end_matches(['/', '\\']);
    let name = value.rsplit(['/', '\\']).next().unwrap_or(value);
    let name = if folder {
        format!("{name}/")
    } else {
        name.to_owned()
    };
    let base = if selected {
        accent().bg(Color::Rgb(34, 67, 83))
    } else {
        Style::default()
    };
    let marker = if selected { "›" } else { " " };
    let icon = match mark {
        Some(true) => "✓",
        Some(false) => "□",
        None if folder => "▸",
        None => "·",
    };
    let prefix = if width < 7 {
        format!("{} ", if mark.is_some() { icon } else { marker })
    } else {
        format!("{marker} {icon} ")
    };
    let shown = abbreviate(&name, width.saturating_sub(cells::width(&prefix)));
    let pad = width.saturating_sub(cells::width(&shown) + cells::width(&prefix));
    Line::from(vec![
        Span::styled(
            prefix,
            if selected {
                base
            } else if mark == Some(true) {
                Style::default().fg(Color::LightGreen)
            } else if folder {
                Style::default().fg(Color::LightYellow)
            } else {
                muted()
            },
        ),
        Span::styled(shown, base),
        Span::styled(" ".repeat(pad), base),
    ])
}

/// Preserve the filename extension and last components on narrow displays.
pub fn abbreviate(text: &str, width: usize) -> String {
    if cells::width(text) <= width || width < 5 {
        return cells::cut(text, width);
    }
    let front = width / 3;
    let tail = width - front - 1;
    let start = cells::char_at(text, front);
    let mut used = 0;
    let mut end = text.len();
    for (i, c) in text.char_indices().rev() {
        used += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used > tail {
            break;
        }
        end = i;
    }
    format!(
        "{}…{}",
        &text[..text
            .char_indices()
            .nth(start)
            .map_or(text.len(), |(i, _)| i)],
        &text[end..]
    )
}

/// Paint the details outside the clickable rows. A compact picker keeps its
/// path in the lower border. The scroll thumb always belongs to the list.
pub fn split(
    buf: &mut Buffer,
    area: Rect,
    wide: bool,
    selection: Option<(&str, bool)>,
    fallback: &str,
    marks: &[String],
) -> Rect {
    if !wide || area.width < 64 || area.height == 0 {
        return area;
    }
    let width = area.width * 9 / 20;
    let start = area.x + width;
    let right = area.width - width - 3;
    for y in area.y..area.bottom() {
        buf[(start, y)].set_symbol("│").set_style(muted());
    }
    let details = if !marks.is_empty() && area.height >= 5 {
        3
    } else {
        area.height
    };
    let (path, label) = match selection {
        Some((value, true)) => (value, tr("Folder")),
        Some((value, false)) => (value, tr("File")),
        None => (fallback, tr("Current path")),
    };
    let line = |y| Rect::new(start + 2, y, right, 1);
    Line::styled(label, accent()).render(line(area.y), buf);
    if details > 1 {
        let shown = abbreviate(path, right as usize * (details as usize - 1));
        let mut rest = shown.as_str();
        for y in area.y + 1..area.y + details {
            let n = cells::char_at(rest, right as usize);
            let boundary = rest.char_indices().nth(n).map_or(rest.len(), |(i, _)| i);
            let (part, next) = rest.split_at(boundary);
            Line::raw(part).render(line(y), buf);
            rest = next;
            if rest.is_empty() {
                break;
            }
        }
    }
    if details < area.height {
        let y = area.y + details;
        let capacity = usize::from(area.bottom() - y - 1);
        let mut count = tr("{n} marked").replace("{n}", &marks.len().to_string());
        if marks.len() > capacity {
            count.push_str(" · ");
            count.push_str(&tr("Showing last {n}").replace("{n}", &capacity.to_string()));
        }
        Line::styled(count, accent()).render(line(y), buf);
        for (i, path) in marks
            .iter()
            .skip(marks.len().saturating_sub(capacity))
            .enumerate()
        {
            let short = abbreviate(path, usize::from(right.saturating_sub(2)));
            Line::from(vec![
                Span::styled("✓ ", Style::default().fg(Color::LightGreen)),
                Span::raw(short),
            ])
            .render(line(y + 1 + i as u16), buf);
        }
    }
    Rect::new(area.x, area.y, width, area.height)
}
