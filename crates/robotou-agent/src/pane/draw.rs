//! Drawing of the agent pane: the chat strip, the model row, the message view and the input box.
//!
//! From the top: the strip (one tab per chat), the model row (`◆ provider · model · effort`), the
//! messages (scrolled to the bottom unless the user scrolled up) and the input box, which grows to
//! [`INPUT_MAX_ROWS`] rows.

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::AgentPane;
use crate::chat::{Chat, ViewItem, TOOLS_DISABLED};
use crate::markdown;

/// Frames of the spinner, advanced once per tick while a reply streams.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Most rows the input box grows to.
pub const INPUT_MAX_ROWS: usize = 5;

fn accent() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// Draws the whole pane into `area` and records the sizes that scrolling needs.
pub(super) fn render(pane: &mut AgentPane, area: Rect, buf: &mut Buffer, focused: bool) {
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width);
    let [strip_area, model_area, rest] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    draw_strip(pane, strip_area, buf);
    draw_model_row(pane, model_area, buf);
    if rest.is_empty() {
        return;
    }
    let chat = &pane.chats[pane.active];
    let rows = input_rows(&chat.input, width.saturating_sub(2).max(1));
    let cursor_row = row_of(&rows, chat.cursor);
    let input_h = rows
        .len()
        .clamp(1, INPUT_MAX_ROWS)
        .min(usize::from(rest.height).saturating_sub(1).max(1));
    let [msg_area, input_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(input_h as u16)]).areas(rest);

    let lines = view_lines(chat, width, pane.frame);
    let height = usize::from(msg_area.height);
    pane.view_height = height.max(1);
    pane.max_scroll = lines.len().saturating_sub(height);
    let chat = &mut pane.chats[pane.active];
    chat.scroll = chat.scroll.min(pane.max_scroll);
    let end = lines.len() - chat.scroll;
    let start = end.saturating_sub(height);
    Paragraph::new(lines[start..end].to_vec()).render(msg_area, buf);

    draw_input(chat, &rows, cursor_row, input_h, input_area, buf, focused);
}

fn draw_strip(pane: &mut AgentPane, area: Rect, buf: &mut Buffer) {
    let width = usize::from(area.width);
    let strip = pane.strip();
    let active = pane.active;
    if pane.strip_shown != Some(active) {
        pane.strip_offset = strip.reveal(width, pane.strip_offset, active);
        pane.strip_shown = Some(active);
    }
    pane.strip_offset = strip.view(width, pane.strip_offset).offset;
    pane.strip_width = width;
    strip.paint(area, buf, pane.strip_offset);
}

/// `◆ claude · claude-opus-5-5 · effort medium`, then the model that served the last turn when it
/// differs, and a red note when the provider cannot be used.
fn draw_model_row(pane: &AgentPane, area: Rect, buf: &mut Buffer) {
    let chat = &pane.chats[pane.active];
    let mut spans = vec![
        Span::styled("◆ ", accent()),
        Span::styled(
            chat.provider.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", dim()),
        Span::raw(chat.model.clone()),
    ];
    if let Some(effort) = &chat.effort {
        spans.push(Span::styled(" · ", dim()));
        spans.push(Span::styled(format!("effort {effort}"), dim()));
    }
    if let Some(served) = chat.served_by.as_ref().filter(|s| **s != chat.model) {
        spans.push(Span::styled(" · served by ", dim()));
        spans.push(Span::styled(
            served.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }
    let red = Style::default().fg(Color::Red);
    if let Some(error) = pane.key_errors.get(&chat.provider) {
        spans.push(Span::styled(format!("  {error}"), red));
    } else if !pane.providers.iter().any(|p| p.name == chat.provider) {
        spans.push(Span::styled("  unknown provider", red));
    }
    Paragraph::new(Line::from(spans)).render(area, buf);
}

/// Every line of the message view for `width` cells. `frame` drives the spinner.
fn view_lines(chat: &Chat, width: usize, frame: usize) -> Vec<Line<'static>> {
    if chat.view.is_empty() {
        return vec![
            Line::from(Span::styled(
                "Ask about this project. Enter sends, Shift+Enter adds a line.",
                dim(),
            )),
            Line::from(Span::styled(
                "Mentions: @file <path>, @selection, @problems, @terminal.",
                dim(),
            )),
        ];
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    for (i, item) in chat.view.iter().enumerate() {
        match item {
            ViewItem::User { text, chips } => {
                if i > 0 {
                    out.push(Line::default());
                }
                let prefix = Span::styled(
                    "you › ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                );
                out.extend(markdown::plain(text, width, prefix));
                for chip in chips {
                    out.push(Line::from(Span::styled(
                        format!("  [{chip}]"),
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
                    )));
                }
            }
            ViewItem::Assistant { text } => {
                if i > 0 {
                    out.push(Line::default());
                }
                let last = i + 1 == chat.view.len();
                if !text.is_empty() {
                    out.extend(markdown::render(text, width, Span::styled("◆ ", accent())));
                } else if last && chat.is_streaming() {
                    out.push(waiting_line(chat, frame));
                } else {
                    out.push(Line::from(vec![
                        Span::styled("◆ ", accent()),
                        Span::styled("(empty reply)", dim()),
                    ]));
                }
            }
            ViewItem::Tool { name } => out.push(Line::from(Span::styled(
                format!("  ⚙ {name} · {TOOLS_DISABLED}"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::DIM),
            ))),
            ViewItem::Notice { text, error } => {
                let (mark, style) = if *error {
                    ("! ", Style::default().fg(Color::Red))
                } else {
                    ("· ", dim())
                };
                out.push(Line::from(Span::styled(format!("{mark}{text}"), style)));
            }
            ViewItem::Usage { text } => {
                out.push(Line::from(Span::styled(format!("  {text}"), dim())));
            }
        }
    }
    out
}

/// The spinner line shown while a reply has no text yet.
fn waiting_line(chat: &Chat, frame: usize) -> Line<'static> {
    let spinner = SPINNER[frame % SPINNER.len()];
    let label = match &chat.run.retry {
        Some(retry) => retry.clone(),
        None if chat.run.thinking => "thinking…".to_string(),
        None => "waiting for the first token…".to_string(),
    };
    Line::from(vec![
        Span::styled("◆ ", accent()),
        Span::styled(format!("{spinner} {label}"), dim()),
    ])
}

/// Draws the input rows that are visible, with the cursor cell reversed when focused.
fn draw_input(
    chat: &Chat,
    rows: &[(usize, usize)],
    cursor_row: usize,
    height: usize,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
) {
    let first = if cursor_row >= height {
        cursor_row + 1 - height
    } else {
        0
    };
    let prompt = Style::default().fg(Color::Cyan);
    for k in 0..height {
        let index = first + k;
        let Some(&(start, end)) = rows.get(index) else {
            break;
        };
        let row = Rect {
            y: area.y + k as u16,
            height: 1,
            ..area
        };
        let text: String = chat.input.chars().skip(start).take(end - start).collect();
        let mut spans = vec![Span::styled(if index == 0 { "› " } else { "  " }, prompt)];
        if index == 0 && chat.input.is_empty() {
            spans.push(Span::styled("Message the agent…", dim()));
        } else {
            spans.push(Span::raw(text));
        }
        Paragraph::new(Line::from(spans)).render(row, buf);
        if focused && index == cursor_row {
            let x = area.x
                + 2
                + (chat.cursor - start).min(area.width.saturating_sub(3) as usize) as u16;
            if let Some(cell) = buf.cell_mut((x, row.y)) {
                cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
            }
        }
    }
}

/// The visual rows of an input text wrapped to `width` cells, as `(start, end)` char ranges.
/// Lines are separated by `\n`; a long line is cut every `width` chars.
pub fn input_rows(text: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        let len = line.chars().count();
        if len == 0 {
            rows.push((start, start));
        } else {
            let mut at = 0;
            while at < len {
                let end = (at + width).min(len);
                rows.push((start + at, start + end));
                at = end;
            }
        }
        start += len + 1;
    }
    if rows.is_empty() {
        rows.push((0, 0));
    }
    rows
}

/// The row that holds char index `cursor`: the last row whose range contains it.
pub fn row_of(rows: &[(usize, usize)], cursor: usize) -> usize {
    rows.iter()
        .rposition(|&(start, end)| start <= cursor && cursor <= end)
        .unwrap_or(rows.len().saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_rows_wrap_lines_and_keep_newlines() {
        assert_eq!(input_rows("", 4), vec![(0, 0)]);
        assert_eq!(input_rows("abcdef\ngh", 4), vec![(0, 4), (4, 6), (7, 9)]);
        assert_eq!(input_rows("a\n\nb", 4), vec![(0, 1), (2, 2), (3, 4)]);
    }

    #[test]
    fn cursor_row_follows_wrapping() {
        let rows = input_rows("abcdef\ngh", 4);
        assert_eq!(row_of(&rows, 0), 0);
        assert_eq!(row_of(&rows, 4), 1, "the start of a continuation row");
        assert_eq!(row_of(&rows, 6), 1, "the end of the wrapped line");
        assert_eq!(row_of(&rows, 8), 2, "on the second logical line");
    }
}
