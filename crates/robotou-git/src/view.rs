//! Drawing of the git panel: the sub-tab strip, the log with its graph, the changes list and
//! one-line messages. Pure drawing from the state the pane passes in.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::changes::{Row, RowKind};
use crate::graph::GraphRow;
use crate::repo::Commit;
use crate::ChangeKey;
use robotou_core::cells;
use robotou_core::marking::Marking;
use robotou_core::t;

/// `3h ago`, `2d ago` and so on, for a commit time `time` seen at `now` (seconds since the
/// epoch). Times in the future read as `just now`.
pub fn relative_time(time: i64, now: i64) -> String {
    let secs = (now - time).max(0);
    match secs {
        0..=59 => t!("just now"),
        60..=3_599 => t!("{n}m ago", n = secs / 60),
        3_600..=86_399 => t!("{n}h ago", n = secs / 3_600),
        86_400..=2_591_999 => t!("{n}d ago", n = secs / 86_400),
        2_592_000..=31_535_999 => t!("{n}mo ago", n = secs / 2_592_000),
        _ => t!("{n}y ago", n = secs / 31_536_000),
    }
}

/// The labels of the sub-tab strip, ` Log ` and ` Changes ` in the chosen language; each is
/// followed by a space on the strip.
pub fn strip_labels() -> [String; 2] {
    [format!(" {} ", t!("Log")), format!(" {} ", t!("Changes"))]
}

/// Writes `text` at `(x, y)` without going past `limit`. Returns the column after it.
pub(crate) fn put(buf: &mut Buffer, x: u16, y: u16, limit: u16, text: &str, style: Style) -> u16 {
    if x >= limit {
        return x;
    }
    let (end, _) = buf.set_stringn(x, y, text, (limit - x) as usize, style);
    end
}

pub(crate) fn selected(style: Style, on: bool) -> Style {
    if on {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    }
}

/// Colour of a status letter.
pub fn letter_style(letter: char) -> Style {
    let colour = match letter {
        'M' => Color::Blue,
        'A' => Color::Green,
        'D' | '?' | 'U' => Color::Red,
        'R' | 'C' => Color::Cyan,
        '!' => Color::DarkGray,
        _ => return Style::default(),
    };
    Style::default().fg(colour)
}

/// One line of text in the whole area, for states without content.
pub fn message(area: Rect, buf: &mut Buffer, text: &str) {
    put(buf, area.x, area.y, area.right(), text, Style::default());
}

/// The sub-tab strip: Log and Changes, the active one highlighted, and the last error.
pub fn strip(area: Rect, buf: &mut Buffer, changes_active: bool, error: Option<&str>) {
    let right = area.right();
    let mut x = area.x;
    let [log, changes] = strip_labels();
    for (label, active) in [
        (log.as_str(), !changes_active),
        (changes.as_str(), changes_active),
    ] {
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        x = put(buf, x, area.y, right, label, style);
        x = put(buf, x, area.y, right, " ", Style::default());
    }
    if let Some(error) = error {
        let line = error.lines().next().unwrap_or(error);
        put(
            buf,
            x + 1,
            area.y,
            right,
            line,
            Style::default().fg(Color::Red),
        );
    }
}

/// Below this width the log leaves out the date and puts the subject before the ref labels, so
/// the subject stays readable in a narrow panel.
pub const NARROW_LOG: u16 = 50;

/// The log: graph, short hash, ref labels, subject and the relative date at the right edge.
pub fn draw_log(
    area: Rect,
    buf: &mut Buffer,
    commits: &[Commit],
    graph: &[GraphRow],
    sel: usize,
    top: usize,
    now: i64,
) {
    if commits.is_empty() {
        message(area, buf, &t!("no commits yet"));
        return;
    }
    let graph_width = graph
        .iter()
        .map(|r| r.cells.chars().count())
        .max()
        .unwrap_or(0);
    let narrow = area.width < NARROW_LOG;
    let date_width = if narrow {
        0
    } else {
        commits
            .iter()
            .map(|c| cells::width(&relative_time(c.time, now)))
            .max()
            .unwrap_or(0) as u16
            + 1
    };
    let date_x = area.right().saturating_sub(date_width);
    // The text before the date stops a column short of it.
    let text_end = if narrow {
        date_x
    } else {
        date_x.saturating_sub(1)
    };
    for (offset, index) in (top..commits.len()).take(area.height as usize).enumerate() {
        let commit = &commits[index];
        let y = area.y + offset as u16;
        let on = index == sel;
        let base = selected(Style::default(), on);
        buf.set_style(
            Rect {
                x: area.x,
                y,
                width: area.width,
                height: 1,
            },
            base,
        );
        let cells = graph.get(index).map(|r| r.cells.as_str()).unwrap_or("");
        let mut x = put(
            buf,
            area.x,
            y,
            text_end,
            &format!("{cells:<graph_width$} "),
            base,
        );
        let short: String = commit.hash.chars().take(7).collect();
        x = put(
            buf,
            x,
            y,
            text_end,
            &format!("{short} "),
            base.fg(Color::Yellow),
        );
        if narrow {
            x = put(buf, x, y, text_end, &commit.subject, base);
            x = put(buf, x, y, text_end, " ", base);
        }
        for name in &commit.refs {
            let colour = if name.starts_with("tag: ") {
                Color::Yellow
            } else if name == "HEAD" {
                Color::Cyan
            } else {
                Color::Green
            };
            x = put(buf, x, y, text_end, &format!("[{name}]"), base.fg(colour));
            x = put(buf, x, y, text_end, " ", base);
        }
        if narrow {
            continue;
        }
        put(buf, x, y, text_end, &commit.subject, base);
        let date = relative_time(commit.time, now);
        put(
            buf,
            date_x,
            y,
            area.right(),
            &date,
            base.fg(Color::DarkGray),
        );
    }
}

/// The changes list: headings, folders with their fold marker, and files with their status
/// letter.
pub fn draw_changes(
    area: Rect,
    buf: &mut Buffer,
    rows: &[Row],
    marks: &Marking<ChangeKey>,
    sel: usize,
    top: usize,
) {
    for (offset, index) in (top..rows.len()).take(area.height as usize).enumerate() {
        let row = &rows[index];
        let y = area.y + offset as u16;
        let on = index == sel;
        let base = selected(Style::default(), on);
        buf.set_style(
            Rect {
                x: area.x,
                y,
                width: area.width,
                height: 1,
            },
            base,
        );
        let indent = "  ".repeat(row.depth);
        let limit = area.right();
        match row.kind {
            RowKind::Header => {
                let text = format!("{} ({})", row.label, row.count);
                put(
                    buf,
                    area.x,
                    y,
                    limit,
                    &text,
                    base.add_modifier(Modifier::BOLD),
                );
            }
            RowKind::Folder { collapsed } => {
                let marker = if collapsed { "▸ " } else { "▾ " };
                let text = format!("{indent}{marker}{}", row.label);
                put(buf, area.x, y, limit, &text, base);
            }
            RowKind::File => {
                let key = ChangeKey::of(row);
                let checked = if marks.contains(&key) { "✓ " } else { "  " };
                let x = put(buf, area.x, y, limit, checked, base);
                let x = put(buf, x, y, limit, &indent, base);
                let x = put(
                    buf,
                    x,
                    y,
                    limit,
                    &row.letter.to_string(),
                    base.patch(letter_style(row.letter)),
                );
                put(buf, x, y, limit, &format!(" {}", row.label), base);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_dates_read_naturally() {
        let now = 10_000_000;
        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(relative_time(now - 90, now), "1m ago");
        assert_eq!(relative_time(now - 3 * 3600, now), "3h ago");
        assert_eq!(relative_time(now - 2 * 86_400, now), "2d ago");
        assert_eq!(relative_time(now - 70 * 86_400, now), "2mo ago");
        assert_eq!(relative_time(now - 400 * 86_400, now), "1y ago");
        assert_eq!(relative_time(now + 500, now), "just now", "future times");
    }

    #[test]
    fn status_letters_have_their_colours() {
        assert_eq!(letter_style('M').fg, Some(Color::Blue));
        assert_eq!(letter_style('A').fg, Some(Color::Green));
        assert_eq!(letter_style('?').fg, Some(Color::Red));
        assert_eq!(letter_style('D').fg, Some(Color::Red));
        assert_eq!(letter_style('R').fg, Some(Color::Cyan));
        assert_eq!(letter_style('x').fg, None);
    }
}
