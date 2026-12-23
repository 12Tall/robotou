//! Drawing of the git panel: the sub-tab strip, the log with its graph, the changes list and
//! one-line messages. Pure drawing from the state the pane passes in.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::changes::{Row, RowKind};
use crate::graph::{branch_color, GraphRow};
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

/// Keep branch identity visible when the terminal leaves only a slim Git column.
/// The detailed history and hover information retain the unabridged values.
fn desktop_log_text(
    buf: &mut Buffer,
    area: Rect,
    commit: &Commit,
    base: Style,
    lane: Option<Color>,
) {
    let end = area.right();
    let mut x = area.x;
    let wide = area.width >= 36;
    if wide {
        let short: String = commit.hash.chars().take(7).collect();
        x = put(
            buf,
            x,
            area.y,
            end,
            &format!("{short}  "),
            base.fg(Color::Rgb(148, 181, 218)),
        );
    }
    let head = commit.refs.iter().any(|r| r == "HEAD");
    let branch = commit
        .refs
        .iter()
        .find(|r| *r != "HEAD" && !r.starts_with("tag: "));
    let mut labels = Vec::new();
    if head {
        let name = branch.map_or_else(|| "HEAD".to_owned(), |b| format!("HEAD · {b}"));
        labels.push((name, lane.unwrap_or(Color::Cyan)));
    }
    for name in &commit.refs {
        if name == "HEAD" || (head && branch == Some(name)) {
            continue;
        }
        labels.push(match name.strip_prefix("tag: ") {
            Some(tag) => (format!("◆ {tag}"), Color::Yellow),
            None if Some(name) == branch => {
                (name.clone(), lane.unwrap_or_else(|| branch_color(name)))
            }
            None => (name.clone(), branch_color(name)),
        });
    }
    let reserve = if wide { 14 } else { 0 };
    for (label, color) in labels {
        let space = end.saturating_sub(x).saturating_sub(reserve);
        if space < 5 {
            break;
        }
        let label = cells::cut(&label, usize::from(space - 2));
        let style = base.fg(color).bg(Color::Rgb(24, 36, 52));
        x = put(buf, x, area.y, end, &format!(" {label} "), style);
        x = x.saturating_add(1).min(end);
    }
    if x < end {
        let title = cells::cut(&commit.subject, usize::from(end - x));
        put(buf, x, area.y, end, &title, base);
    }
}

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
    let desktop = robotou_core::graphics::cell_size().is_some();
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
        let base = if desktop && on {
            Style::default().bg(Color::Rgb(33, 58, 82))
        } else {
            selected(Style::default(), on)
        };
        buf.set_style(
            Rect {
                x: area.x,
                y,
                width: area.width,
                height: 1,
            },
            base,
        );
        let row = graph.get(index);
        let mut lane = None;
        let mut x = area.x;
        if let Some(row) = row {
            for (cell, glyph) in row.cells.chars().enumerate() {
                if x >= text_end {
                    break;
                }
                let color = row.colors.get(cell).copied().unwrap_or(Color::Gray);
                if glyph == '*' {
                    lane = Some(color);
                }
                let mut encoded = [0; 4];
                x = put(
                    buf,
                    x,
                    y,
                    text_end,
                    glyph.encode_utf8(&mut encoded),
                    base.fg(color),
                );
                if glyph != ' ' {
                    robotou_core::graphics::graph(
                        x.saturating_sub(1),
                        y,
                        glyph,
                        color,
                        (glyph == '*').then_some(row.node),
                    );
                }
            }
        }
        let padding = graph_width.saturating_sub(row.map_or(0, |row| row.cells.chars().count()));
        x = put(buf, x, y, text_end, &" ".repeat(padding + 1), base);
        if desktop {
            desktop_log_text(
                buf,
                Rect::new(x, y, text_end.saturating_sub(x), 1),
                commit,
                base,
                lane,
            );
            if !narrow {
                put(
                    buf,
                    date_x,
                    y,
                    area.right(),
                    &relative_time(commit.time, now),
                    base.fg(Color::DarkGray),
                );
            }
            continue;
        }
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
                branch_color(name)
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
    sticky: robotou_core::StickyRows,
) {
    for offset in 0..usize::from(area.height).min(rows.len().saturating_sub(top)) {
        let index = sticky.source(top, offset);
        let row = &rows[index];
        let y = area.y + offset as u16;
        let on = index == sel;
        let base = sticky.style(offset, selected(Style::default(), on));
        buf.set_style(Rect::new(area.x, y, area.width, 1), base);
        let indent = if sticky.pinned(offset) {
            offset.min(row.depth)
        } else {
            row.depth
        };
        let indent = "  ".repeat(indent.min(usize::from(area.width.saturating_sub(7)) / 2));
        let limit = area.right();
        match row.kind {
            RowKind::Header => {
                let text = format!("{} ({})", robotou_core::i18n::tr(&row.label), row.count);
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
