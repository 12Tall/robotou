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
use robotou_core::cells;
use robotou_core::i18n::pad;
use robotou_core::t;
use serde_json::Value;
use std::collections::BTreeSet;
use unicode_width::UnicodeWidthChar;

use super::{AgentPane, CardAction, Hit};
use crate::chat::{CardState, Chat, ViewItem};
use crate::markdown;

/// Preview lines an approval card shows before it says how many more there are.
pub const CARD_LINES: usize = 40;

/// Lines an expanded tool call shows (its arguments, then its result) before it says how many
/// more there are.
pub const DETAIL_LINES: usize = 20;
/// Widest approval card, in cells.
const CARD_WIDTH: usize = 100;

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
pub(super) fn render(
    pane: &mut AgentPane,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
    scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
) {
    if area.is_empty() {
        return;
    }
    let chat = &pane.chats[pane.active];
    let content_id = chat.id
        ^ (chat.view.as_ptr() as usize as u64).rotate_left(17)
        ^ (chat.view.len() as u64).rotate_left(33);
    let reserved = pane
        .scrollbar_layout
        .filter(|(id, width, _)| *id == content_id && *width == area.width)
        .is_some_and(|(_, _, needed)| needed);
    let width = usize::from(area.width.saturating_sub(u16::from(reserved)));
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
    let [full_msg_area, input_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(input_h as u16)]).areas(rest);

    let (lines, buttons) = view_lines(chat, width, pane.frame, &pane.expanded);
    let height = usize::from(full_msg_area.height);
    let needed = reserved
        || robotou_core::Scrollbar::new(
            full_msg_area,
            robotou_core::ScrollPosition::new(lines.len(), height, 0),
        )
        .is_some();
    if pane.scrollbar_layout != Some((content_id, area.width, needed)) {
        pane.scrollbar_layout = Some((content_id, area.width, needed));
    }
    let msg_area = if needed {
        Rect {
            width: full_msg_area.width.saturating_sub(1),
            ..full_msg_area
        }
    } else {
        full_msg_area
    };
    pane.view_height = height.max(1);
    pane.max_scroll = lines.len().saturating_sub(height);
    let chat = &mut pane.chats[pane.active];
    chat.scroll = chat.scroll.min(pane.max_scroll);
    let end = lines.len() - chat.scroll;
    let start = end.saturating_sub(height);
    Paragraph::new(lines[start..end].to_vec()).render(msg_area, buf);
    // Buttons are recorded relative to the pane, as mouse events are.
    let offset_x = msg_area.x - area.x;
    let offset_y = msg_area.y - area.y;
    // The text of the view, for selecting with the mouse and copying.
    pane.shown = super::Shown {
        top: offset_y,
        rows: msg_area.height,
        start,
        text: lines.iter().map(line_text).collect(),
    };
    if let Some((from, to)) = pane.selection.map(|s| s.ordered()) {
        for line in from.0.max(start)..=to.0.min(end.saturating_sub(1)) {
            let y = msg_area.y + (line - start) as u16;
            let x0 = if line == from.0 { from.1 } else { 0 };
            let x1 = if line == to.0 {
                to.1
            } else {
                usize::from(msg_area.width)
            };
            for x in x0..x1.min(usize::from(msg_area.width)) {
                let cell = &mut buf[(msg_area.x + x as u16, y)];
                cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
            }
        }
    }
    pane.hits = buttons
        .into_iter()
        .filter(|(line, _, _, _)| (start..end).contains(line))
        .map(|(line, x0, x1, action)| Hit {
            x0: offset_x + x0 as u16,
            x1: offset_x + x1 as u16,
            row: offset_y + (line - start) as u16,
            action,
        })
        .collect();

    let chat = &pane.chats[pane.active];
    draw_input(chat, &rows, cursor_row, input_h, input_area, buf, focused);
    let first = pane
        .max_scroll
        .saturating_sub(chat.scroll.min(pane.max_scroll));
    if let Some(region) = robotou_core::scrollbar::draw(
        full_msg_area,
        robotou_core::ScrollPosition::new(lines.len(), height, first),
        robotou_core::ScrollbarPart::AgentChat,
        content_id,
        focused,
        buf,
    ) {
        scrollbars.push(region);
    }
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
/// differs, and a red note when the provider cannot be used. In a narrow dock the row is compact:
/// `◆ claude-opus-5-5 · med`.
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
        spans.push(Span::styled(t!("effort {effort}", effort), dim()));
    }
    if let Some(served) = chat.served_by.as_ref().filter(|s| **s != chat.model) {
        spans.push(Span::styled(format!(" · {} ", t!("served by")), dim()));
        spans.push(Span::styled(
            served.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }
    let red = Style::default().fg(Color::Red);
    let note = if let Some(error) = pane.key_errors.get(&chat.provider) {
        Some(format!("  {error}"))
    } else if !pane.providers.iter().any(|p| p.name == chat.provider) {
        Some(t!("  unknown provider"))
    } else {
        None
    };
    if usize::from(area.width) < spans_width(&spans) {
        spans = compact_row(chat);
    }
    if let Some(note) = note {
        spans.push(Span::styled(note, red));
    }
    Paragraph::new(Line::from(spans)).render(area, buf);
}

/// The narrow form of the model row: the model and the effort abbreviated.
fn compact_row(chat: &Chat) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled("◆ ", accent()), Span::raw(chat.model.clone())];
    if let Some(effort) = &chat.effort {
        let short = if effort == "medium" {
            "med"
        } else {
            effort.as_str()
        };
        spans.push(Span::styled(" · ", dim()));
        spans.push(Span::styled(short.to_string(), dim()));
    }
    spans
}

/// Cells the spans take on screen.
fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Clickable card buttons: (line, first column, last column, action).
type Buttons = Vec<(usize, usize, usize, CardAction)>;

/// Every line of the message view for `width` cells, and the buttons of the approval cards as
/// `(line, x0, x1, action)`. `frame` drives the spinner.
fn view_lines(
    chat: &Chat,
    width: usize,
    frame: usize,
    expanded: &BTreeSet<String>,
) -> (Vec<Line<'static>>, Buttons) {
    let mut buttons = Vec::new();
    if chat.view.is_empty() {
        let lines = vec![
            Line::from(Span::styled(
                t!("Ask about this project. Enter sends, Shift+Enter adds a line."),
                dim(),
            )),
            Line::from(Span::styled(
                t!("Mentions: @file <path>, @selection, @problems, @terminal."),
                dim(),
            )),
        ];
        return (lines, buttons);
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    for (i, item) in chat.view.iter().enumerate() {
        match item {
            ViewItem::User { text, chips } => {
                if i > 0 {
                    out.push(Line::default());
                }
                let prefix = Span::styled(
                    format!("{} › ", t!("you")),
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
                        Span::styled(t!("(empty reply)"), dim()),
                    ]));
                }
            }
            ViewItem::Tool {
                call_id,
                label,
                done: None,
            } => {
                buttons.push((out.len(), 0, width, CardAction::Expand(call_id.clone())));
                out.push(Line::from(Span::styled(
                    format!("  ⚙ {label} …"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::DIM),
                )));
                if expanded.contains(call_id) {
                    out.extend(call_details(chat, call_id, width));
                }
            }
            ViewItem::Tool {
                call_id,
                label,
                done: Some((ok, summary)),
            } => {
                buttons.push((out.len(), 0, width, CardAction::Expand(call_id.clone())));
                let (mark, style) = if *ok {
                    (
                        "✓",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::DIM),
                    )
                } else {
                    ("✗", Style::default().fg(Color::Red))
                };
                out.push(Line::from(Span::styled(
                    format!("  {mark} {label} · {summary}"),
                    style,
                )));
                if expanded.contains(call_id) {
                    out.extend(call_details(chat, call_id, width));
                }
            }
            ViewItem::Approval {
                call_id,
                label,
                lines,
                state,
            } => match state {
                CardState::Pending => {
                    let at = out.len();
                    let card = approval_card(label, lines, width, call_id);
                    for (row, x0, x1, action) in card.buttons {
                        buttons.push((at + row, x0, x1, action));
                    }
                    out.extend(card.lines);
                }
                CardState::Approved | CardState::ApprovedAll | CardState::Rejected => {
                    let (mark, word, style) = match state {
                        CardState::Rejected => {
                            ("✗", t!("rejected"), Style::default().fg(Color::Red))
                        }
                        CardState::ApprovedAll => (
                            "✓",
                            t!("approved all"),
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::DIM),
                        ),
                        _ => ("✓", t!("approved"), Style::default().fg(Color::Green)),
                    };
                    buttons.push((out.len(), 0, width, CardAction::Expand(call_id.clone())));
                    out.push(Line::from(Span::styled(
                        format!("  {mark} {label} ({word})"),
                        style,
                    )));
                    if expanded.contains(call_id) {
                        out.extend(call_details(chat, call_id, width));
                    }
                }
            },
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
    (out, buttons)
}

/// The plain text of a line, as drawn.
fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// The text of `line` (as drawn) between display columns `from` and `to`; a wide character
/// counts when it starts inside.
pub(super) fn columns(line: &str, from: usize, to: usize) -> String {
    let mut x = 0;
    let mut out = String::new();
    for c in line.chars() {
        if x >= to {
            break;
        }
        if x >= from {
            out.push(c);
        }
        x += c.width().unwrap_or(0);
    }
    out
}

/// A tool call's arguments and result, dim and indented under its line: each argument as
/// `name: value` (text over several lines as is), then the result after `→`. At most
/// [`DETAIL_LINES`] lines, wrapped to `width`.
fn call_details(chat: &Chat, call_id: &str, width: usize) -> Vec<Line<'static>> {
    let (input, result) = chat.call_record(call_id);
    let mut text: Vec<String> = Vec::new();
    match input {
        Some(Value::Object(map)) => {
            for (name, value) in map {
                let value = match value {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                let mut lines = value.lines();
                text.push(format!("{name}: {}", lines.next().unwrap_or_default()));
                text.extend(lines.map(|l| format!("  {l}")));
            }
        }
        Some(Value::Null) | None => text.push(t!("(no arguments)")),
        Some(other) => text.push(other.to_string()),
    }
    match result {
        Some((ok, content)) => {
            let mark = if ok { "→" } else { "→ ✗" };
            let mut lines = content.lines();
            text.push(format!("{mark} {}", lines.next().unwrap_or_default()));
            text.extend(lines.map(|l| format!("  {l}")));
        }
        None => text.push(format!("→ {}", t!("(no result yet)"))),
    }
    // Wrapped to the width, after the indent.
    let room = width.saturating_sub(4).max(1);
    let mut wrapped: Vec<String> = Vec::new();
    for line in text {
        let line: String = line
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut piece = String::new();
        let mut used = 0;
        for c in line.chars() {
            let w = c.width().unwrap_or(0);
            if used + w > room && !piece.is_empty() {
                wrapped.push(std::mem::take(&mut piece));
                used = 0;
            }
            piece.push(c);
            used += w;
        }
        wrapped.push(piece);
    }
    let more = wrapped.len().saturating_sub(DETAIL_LINES);
    let mut out: Vec<Line<'static>> = wrapped
        .into_iter()
        .take(DETAIL_LINES)
        .map(|l| Line::from(Span::styled(format!("    {l}"), dim())))
        .collect();
    if more > 0 {
        out.push(Line::from(Span::styled(
            format!("    {}", t!("… {more} more lines", more)),
            dim(),
        )));
    }
    out
}

/// An approval card: a box with the preview and the buttons. `buttons` holds each button's row
/// inside the card and its cells, with what it does.
struct Card {
    lines: Vec<Line<'static>>,
    buttons: Vec<(usize, usize, usize, CardAction)>,
}

/// `text` as it is to be approved, in rows of `width` cells: nothing is cut off at the side.
/// Characters that take no room or turn the text's direction are shown as `U+FFFD`, since they
/// could make it read as something else.
fn card_rows(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    let shown = text.chars().flat_map(|c| match c {
        '\t' => [Some(' '); 4],
        '\u{200b}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}'
        | '\u{feff}' => [Some('\u{fffd}'), None, None, None],
        c if c.is_control() => [Some('\u{fffd}'), None, None, None],
        c => [Some(c), None, None, None],
    });
    for c in shown.flatten() {
        let w = c.width().unwrap_or(0);
        if used + w > width && !row.is_empty() {
            row.push_str(&" ".repeat(width.saturating_sub(used)));
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        row.push(c);
        used += w;
    }
    row.push_str(&" ".repeat(width.saturating_sub(used)));
    rows.push(row);
    rows
}

/// Draws the approval card of call `call_id`: the diff or command in `preview`, wrapped, and cut to
/// [`CARD_LINES`] rows, then the buttons. Keys work on the same card.
fn approval_card(label: &str, preview: &[String], width: usize, call_id: &str) -> Card {
    let box_w = width.clamp(20, CARD_WIDTH);
    let inner = box_w - 4;
    let border = Style::default().fg(Color::Cyan);
    let title = fit(&format!(" {label} "), box_w.saturating_sub(4));
    let fill = box_w.saturating_sub(cells::width(&title) + 3);
    let mut lines = vec![Line::from(Span::styled(
        format!("╭─{title}{}╮", "─".repeat(fill)),
        border,
    ))];
    let body = |text: &str, style: Style| -> Line<'static> {
        Line::from(vec![
            Span::styled("│ ", border),
            Span::styled(fit(text, inner), style),
            Span::styled(" │", border),
        ])
    };
    if preview.is_empty() {
        lines.push(body("…", dim()));
    }
    let mut left = CARD_LINES;
    let mut more = 0;
    for line in preview {
        let style = match line.chars().next() {
            Some('+') => Style::default().fg(Color::Green),
            Some('-') => Style::default().fg(Color::Red),
            Some('@') => Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
            _ => Style::default(),
        };
        let rows = card_rows(line, inner);
        more += rows.len().saturating_sub(left);
        for row in rows.into_iter().take(left) {
            left -= 1;
            lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled(row, style),
                Span::styled(" │", border),
            ]));
        }
    }
    if more > 0 {
        lines.push(body(&format!("(+{more} more lines)"), dim()));
    }
    let row = lines.len();
    let mut spans = vec![Span::styled("│ ", border)];
    let mut x = 2;
    let mut buttons = Vec::new();
    let options = [
        (
            format!("[{}]", t!("Approve")),
            Color::Green,
            CardAction::Approve(call_id.to_string()),
        ),
        (
            format!("[{}]", t!("Reject")),
            Color::Red,
            CardAction::Reject(call_id.to_string()),
        ),
        (
            format!("[{}]", t!("Approve all")),
            Color::Yellow,
            CardAction::ApproveAll(call_id.to_string()),
        ),
    ];
    for (text, color, action) in options {
        let len = Span::raw(text.as_str()).width();
        buttons.push((row, x, x + len, action));
        spans.push(Span::styled(
            text,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" "));
        x += len + 1;
    }
    let hint = format!("  {}", t!("r: reason"));
    let used = x + Span::raw(hint.as_str()).width();
    spans.push(Span::styled(hint, dim()));
    spans.push(Span::raw(" ".repeat((box_w - 1).saturating_sub(used))));
    spans.push(Span::styled("│", border));
    lines.push(Line::from(spans));
    lines.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(box_w - 2)),
        border,
    )));
    Card { lines, buttons }
}

/// `text` cut or padded to exactly `width` cells.
fn fit(text: &str, width: usize) -> String {
    pad(&cells::cut(text, width), width)
}

/// The spinner line shown while a reply has no text yet.
fn waiting_line(chat: &Chat, frame: usize) -> Line<'static> {
    let spinner = SPINNER[frame % SPINNER.len()];
    let label = match &chat.run.retry {
        Some(retry) => retry.clone(),
        None if chat.run.thinking => t!("thinking…"),
        None => t!("waiting for the first token…"),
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
            spans.push(Span::styled(t!("Message the agent…"), dim()));
        } else {
            spans.push(Span::raw(text));
        }
        Paragraph::new(Line::from(spans)).render(row, buf);
        if focused && index == cursor_row {
            let before: String = chat
                .input
                .chars()
                .skip(start)
                .take(chat.cursor - start)
                .collect();
            let x =
                area.x + 2 + cells::width(&before).min(area.width.saturating_sub(3).into()) as u16;
            if let Some(cell) = buf.cell_mut((x, row.y)) {
                cell.set_style(robotou_core::caret::on(Style::default()));
            }
        }
    }
}

/// The visual rows of an input text wrapped to `width` cells, as `(start, end)` char ranges.
/// Lines are separated by `\n`; a long line is cut where it does not fit.
pub fn input_rows(text: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        let cut = cells::rows(line, width);
        rows.extend(cut.iter().map(|r| (start + r.start, start + r.end)));
        start += line.chars().count() + 1;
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
        assert_eq!(input_rows("中文字\n你", 4), vec![(0, 2), (2, 3), (4, 5)]);
    }

    #[test]
    fn cursor_row_follows_wrapping() {
        let rows = input_rows("abcdef\ngh", 4);
        assert_eq!(row_of(&rows, 0), 0);
        assert_eq!(row_of(&rows, 4), 1, "the start of a continuation row");
        assert_eq!(row_of(&rows, 6), 1, "the end of the wrapped line");
        assert_eq!(row_of(&rows, 8), 2, "on the second logical line");
    }

    #[test]
    fn a_card_shows_long_lines_whole_and_hidden_characters() {
        let command = format!("echo hi{}; rm -rf x\u{202e}y 日本", " ".repeat(120));
        let card = approval_card("run", std::slice::from_ref(&command), 60, "c1");
        let text: Vec<String> = card
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let all = text.join("\n");
        assert!(all.contains("; rm -rf x\u{fffd}y 日本"), "{all}");
        let width = |line: &Line| line.spans.iter().map(Span::width).sum::<usize>();
        for line in &card.lines {
            assert_eq!(width(line), width(&card.lines[0]), "{all}");
        }
        let long = approval_card("run", &["x".repeat(56 * (CARD_LINES + 3))], 60, "c1");
        let note = &long.lines[CARD_LINES + 1];
        assert!(note.spans[1].content.contains("(+3 more lines)"));
    }

    #[test]
    fn card_buttons_take_clicks_where_their_translated_labels_are_drawn() {
        use robotou_core::i18n::{with_lang, Lang};
        with_lang(Lang::ZhCn, || {
            let card = approval_card("编辑文件", &["x".to_string()], 60, "c1");
            let row = card.buttons[0].0;
            let text: String = card.lines[row]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            for (label, (_, x0, x1, _)) in
                ["[批准]", "[拒绝]", "[全部批准]"].iter().zip(&card.buttons)
            {
                let at = text.find(label).expect(label);
                let start = Span::raw(&text[..at]).width();
                assert_eq!(
                    (*x0, *x1),
                    (start, start + Span::raw(*label).width()),
                    "{label}"
                );
            }
            // The box keeps its width: the right border lines up with the top's.
            let width = |line: &Line| line.spans.iter().map(Span::width).sum::<usize>();
            assert_eq!(width(&card.lines[row]), width(&card.lines[0]));
        });
    }
}
