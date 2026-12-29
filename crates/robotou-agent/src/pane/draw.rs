//! Drawing of the agent pane: the chat strip, the model row, the message view and the input box.
//!
//! From the top: the strip (one tab per chat), the model row (`◆ provider · model · effort`), the
//! messages (scrolled to the bottom unless the user scrolled up) and the input box, which grows to
//! [`INPUT_MAX_ROWS`] rows.

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Widget};
use robotou_core::cells;
use robotou_core::i18n::pad;
use robotou_core::t;
use serde_json::Value;
use std::collections::BTreeSet;
use unicode_width::UnicodeWidthChar;

use super::{AgentPane, CardAction, Hit};
use crate::chat::{CardState, Chat, ReviewAction, ViewItem};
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
    if robotou_core::graphics::cell_size().is_some() {
        Style::default().fg(Color::Rgb(179, 198, 219))
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

/// The colours of one kind of message bubble. A bubble's background is fixed, so its text takes
/// fixed colours too: it stays readable whatever the terminal's own colours are.
struct Tone {
    /// The bubble's background.
    bg: Color,
    /// The marker, the title and the copy button.
    ink: Color,
    /// The rule between the title and the copy button.
    rule: Color,
    /// The body text where Markdown gives it no colour of its own.
    text: Color,
}

const USER_TONE: Tone = Tone {
    bg: Color::Rgb(22, 53, 50),
    ink: Color::Rgb(134, 239, 172),
    rule: Color::Rgb(43, 100, 93),
    text: Color::Rgb(238, 251, 248),
};

const ASSISTANT_TONE: Tone = Tone {
    bg: Color::Rgb(29, 41, 64),
    ink: Color::Rgb(103, 232, 249),
    rule: Color::Rgb(49, 71, 107),
    text: Color::Rgb(239, 245, 255),
};

/// Attachment chips under a message, on the user bubble.
const CHIP: Color = Color::Rgb(34, 211, 238);

/// The active chat's tab: dark ink on light cyan.
const TAB_BG: Color = Color::Rgb(103, 232, 249);
const TAB_FG: Color = Color::Rgb(8, 16, 24);

/// The spinner of a reply that has no text yet.
const WORKING: Color = Color::Rgb(250, 204, 21);

/// Cells kept clear at the right of a bubble, so neither the text nor the copy button touches
/// its edge. A narrow dock keeps every cell for the text.
fn bubble_margin(width: usize) -> usize {
    usize::from(width >= 12)
}

/// The width the body of a bubble is wrapped to.
fn bubble_inner(width: usize) -> usize {
    width.saturating_sub(bubble_margin(width)).max(1)
}

/// Draws the whole pane into `area` and records the sizes that scrolling needs.
pub(super) fn render(
    pane: &mut AgentPane,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
    scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
) {
    pane.hits.clear();
    pane.shown = super::Shown::default();
    if area.is_empty() {
        return;
    }
    let chat = &pane.chats[pane.active];
    let content_id = chat.id;
    let reserved = pane
        .scrollbar_layout
        .filter(|(id, width, _)| *id == content_id && *width == area.width)
        .is_some_and(|(_, _, needed)| needed);
    let width = usize::from(robotou_core::scrollbar::content_area(area, reserved).width);
    let [strip_area, model_area, rest] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    draw_strip(pane, strip_area, buf);
    let empty_desktop = pane.chats[pane.active].view.is_empty()
        && robotou_core::graphics::cell_size().is_some()
        && rest.height >= 8;
    let note = draw_model_row(pane, model_area, buf, empty_desktop);
    if rest.is_empty() {
        return;
    }
    let chat = &pane.chats[pane.active];
    let framed = pane.global_session.is_some()
        && rest.height >= 8
        && area.width >= 12
        && chat.run.batch.is_none();
    let pad = u16::from(framed && area.width >= 42);
    let spacer_h = usize::from(framed && rest.height >= 14);
    let overhead = if framed { 3 + spacer_h } else { 0 };
    let available = usize::from(rest.height) - overhead;
    let input_width = if framed {
        usize::from(area.width - 4 - 2 * pad)
    } else {
        width.saturating_sub(2).max(1)
    };
    let rows = input_rows(&chat.input, input_width);
    let cursor_row = row_of(&rows, chat.cursor);
    let input_h = if chat.run.batch.is_some() {
        1
    } else {
        rows.len()
            .clamp(1, INPUT_MAX_ROWS)
            .min(available.saturating_sub(2).max(1))
    };
    // Leave room for the conversation even with a large batch attached.
    let reference_h = chat
        .draft_references
        .len()
        .min(6)
        .min(available.saturating_sub(input_h + 2));
    let [full_msg_area, composer_area] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length((reference_h + input_h + overhead) as u16),
    ])
    .areas(rest);
    // Keep instructions and tool output readable even over bright pictures.
    robotou_core::graphics::backdrop(area, Color::Reset, 116);
    let input_bg = Color::Rgb(11, 16, 25);
    robotou_core::graphics::backdrop(composer_area, input_bg, 148);
    let inner = if framed {
        let frame = Block::bordered()
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(input_bg).fg(Color::Rgb(239, 245, 255)))
            .border_style(if focused { accent().fg(CHIP) } else { dim() });
        let inner = frame.inner(composer_area);
        frame.render(composer_area, buf);
        robotou_core::graphics::rounded(composer_area, true);
        inner
    } else {
        if robotou_core::graphics::cell_size().is_some() {
            buf.set_style(composer_area, Style::default().bg(input_bg));
        }
        composer_area
    };
    let [references_area, input_area, _spacer, footer] = Layout::vertical([
        Constraint::Length(reference_h as u16),
        Constraint::Length(input_h as u16),
        Constraint::Length(spacer_h as u16),
        Constraint::Min(0),
    ])
    .areas(inner);
    let pad_h = |r: Rect| Rect {
        x: r.x + pad,
        width: r.width.saturating_sub(2 * pad),
        ..r
    };
    let references_area = pad_h(references_area);
    let input_area = pad_h(input_area);

    let chat = &pane.chats[pane.active];
    let queued = !chat.queue.is_empty() && chat.run.batch.is_none();
    let count = if focused && pane.token().is_some() {
        pane.suggestions.rows.len().min(4)
    } else {
        0
    };
    let model_gap = u16::from(framed && full_msg_area.height >= 12);
    let [_, full_msg_area, queue_area, suggestions] = Layout::vertical([
        Constraint::Length(model_gap),
        Constraint::Min(0),
        Constraint::Length(u16::from(queued)),
        Constraint::Length(count as u16),
    ])
    .areas(full_msg_area);
    // Measure at the last known width. When the scrollbar appears or disappears,
    // wrap again immediately so the copy buttons match the very first frame.
    let height = usize::from(full_msg_area.height);
    let layout = |reserved| {
        let surface = robotou_core::scrollbar::content_area(full_msg_area, reserved);
        let msg = Rect {
            x: surface.x + pad,
            width: surface.width - pad,
            ..surface
        };
        let width = usize::from(msg.width);
        let (lines, buttons) = if empty_desktop {
            (desktop_welcome(width, note.as_deref()), Vec::new())
        } else {
            view_lines(
                chat,
                width,
                pane.frame,
                &pane.expanded,
                pane.host.as_ref().map(|(host, _)| host.as_str()),
            )
        };
        (surface, msg, lines, buttons)
    };
    let (mut surface, mut msg_area, mut lines, mut buttons) = layout(reserved);
    let needed = robotou_core::Scrollbar::new(
        full_msg_area,
        robotou_core::ScrollPosition::new(lines.len(), height, 0),
    )
    .is_some();
    if needed != reserved {
        (surface, msg_area, lines, buttons) = layout(needed);
    }
    pane.scrollbar_layout = Some((content_id, area.width, needed));
    pane.view_height = height.max(1);
    pane.max_scroll = lines.len().saturating_sub(height);
    let chat = &mut pane.chats[pane.active];
    chat.scroll = chat.scroll.min(pane.max_scroll);
    let end = lines.len() - chat.scroll;
    let start = end.saturating_sub(height);
    // Fill only the visible portion. Horizontal padding is never part of copied text.
    let visible = &lines[start..end];
    let mut row = 0;
    for group in visible.chunk_by(|a, b| a.style.bg == b.style.bg) {
        if let Some(bg) = group[0].style.bg {
            let block = Rect::new(
                surface.x,
                surface.y + row,
                surface.width,
                group.len() as u16,
            );
            buf.set_style(block, Style::default().bg(bg));
            if block.height >= 2 && (bg == USER_TONE.bg || bg == ASSISTANT_TONE.bg) {
                robotou_core::graphics::rounded(block, false);
            }
        }
        row += group.len() as u16;
    }
    Paragraph::new(visible.to_vec()).render(msg_area, buf);
    // Buttons are recorded relative to the pane, as mouse events are.
    let offset_x = msg_area.x - area.x;
    let offset_y = msg_area.y - area.y;
    // The text of the view, for selecting with the mouse and copying.
    pane.shown = super::Shown {
        left: offset_x,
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

    if !queue_area.is_empty() {
        let state = if chat.queue_scope.is_some() {
            t!("Message queue")
        } else {
            t!("Paused drafts")
        };
        let hint = format!(
            "↑ {state} {} · {}",
            chat.queue.len(),
            chat.queue
                .front()
                .map(|(text, _)| text.lines().next().unwrap_or(""))
                .unwrap_or("")
        );
        let hint = cells::cut(&hint, usize::from(queue_area.width));
        Paragraph::new(Span::styled(hint, accent())).render(queue_area, buf);
        pane.hits.push(Hit {
            x0: queue_area.x - area.x,
            x1: queue_area.right() - area.x,
            row: queue_area.y - area.y,
            action: CardAction::Recall(chat.id),
        });
    }
    if !suggestions.is_empty() {
        let height = usize::from(suggestions.height);
        let start = pane.suggestions.index / height * height;
        for (index, (value, file)) in pane
            .suggestions
            .rows
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
        {
            let y = suggestions.y + (index - start) as u16;
            let style = if pane.suggestions.index == index {
                accent().add_modifier(Modifier::REVERSED)
            } else {
                accent()
            };
            let marker = if *file { "@ " } else { "  " };
            let text = cells::cut(&format!("{marker}{value}"), usize::from(suggestions.width));
            buf.set_stringn(
                suggestions.x,
                y,
                text,
                usize::from(suggestions.width),
                style,
            );
            pane.hits.push(Hit {
                x0: suggestions.x - area.x,
                x1: suggestions.right() - area.x,
                row: y - area.y,
                action: CardAction::Suggest(chat.id, index),
            });
        }
    }
    draw_references(pane, references_area, area, buf);
    if framed {
        draw_controls(pane, footer, area, buf);
    }
    let chat = &pane.chats[pane.active];
    if let Some(batch) = &chat.run.batch {
        let hint = if batch.confirming {
            t!("Ctrl+S confirm · Esc back")
        } else if !super::batch::selectable(chat, batch) {
            format!("↑↓ {} · Esc {}", t!("choose"), t!("Back"))
        } else {
            t!("↑↓ · Space mark · Enter review")
        };
        Paragraph::new(Span::styled(hint, accent())).render(input_area, buf);
    } else {
        let first = (cursor_row + 1).saturating_sub(usize::from(input_area.height));
        let visible = &rows[first..rows.len().min(first + usize::from(input_area.height))];
        if framed {
            for (row, &(start, end)) in visible.iter().enumerate() {
                let x0 = input_area.x - area.x;
                pane.hits.push(Hit {
                    x0,
                    x1: x0 + input_area.width,
                    row: input_area.y - area.y + row as u16,
                    action: CardAction::InputRow {
                        chat: chat.id,
                        start,
                        end,
                        x: x0 + 2,
                    },
                });
            }
        }
        draw_input(
            chat,
            visible,
            cursor_row - first,
            input_area,
            buf,
            focused,
            framed,
        );
    }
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

fn draw_controls(pane: &mut AgentPane, area: Rect, parent: Rect, buf: &mut Buffer) {
    use super::composer::{controls, Action};
    let chat = &pane.chats[pane.active];
    let permission = match chat.auto_approval {
        Some(g) if g.all_tools => t!("Full access"),
        Some(_) => t!("Auto shell"),
        None => t!("Manual"),
    };
    let target = if chat.remote_access {
        let name = pane.global_session.as_deref().unwrap_or_default();
        if pane.host.is_some() {
            format!("SSH {name}")
        } else {
            name.to_string()
        }
    } else {
        t!("Local")
    };
    let effort = chat.effort.clone().unwrap_or_else(|| t!("Effort"));
    let model = if chat.model.is_empty() {
        t!("Model")
    } else {
        chat.model.clone()
    };
    let controls = controls(
        usize::from(area.width.saturating_sub(2)),
        &model,
        &effort,
        &permission,
        &target,
        chat.is_streaming(),
    );
    for (start, label, action) in controls {
        let style = match action {
            Action::Stop => Style::default()
                .fg(Color::Red)
                .bg(Color::Rgb(47, 20, 27))
                .add_modifier(Modifier::BOLD),
            Action::Submit if chat.input.trim().is_empty() && chat.draft_references.is_empty() => {
                dim()
            }
            Action::Permission if chat.auto_approval.is_some() => Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            Action::Add | Action::Submit => accent().fg(TAB_FG).bg(CHIP),
            Action::Effort => dim(),
            _ => accent(),
        };
        let x = area.x + 1 + start as u16;
        let end = x + cells::width(&label) as u16;
        if end - x >= 3 && matches!(action, Action::Add | Action::Submit | Action::Stop) {
            robotou_core::graphics::rounded(Rect::new(x, area.y, end - x, 1), false);
        }
        buf.set_string(x, area.y, label, style);
        pane.hits.push(Hit {
            row: area.y - parent.y,
            x0: x - parent.x,
            x1: end - parent.x,
            action: CardAction::Composer(chat.id, action),
        });
    }
}

fn draw_references(pane: &mut AgentPane, area: Rect, pane_area: Rect, buf: &mut Buffer) {
    if area.is_empty() {
        return;
    }
    let chat = &mut pane.chats[pane.active];
    let count = chat.draft_references.len();
    let header = u16::from(count > usize::from(area.height) && area.height > 1);
    let size = usize::from(area.height - header);
    chat.reference_rows = size;
    let first = chat.reference_first.min(count.saturating_sub(1)) / size * size;
    chat.reference_first = first;
    if header > 0 {
        let label = format!(
            "‹  {}–{}/{}  ›  F6",
            first + 1,
            (first + size).min(count),
            count
        );
        Paragraph::new(Span::styled(label, accent()))
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        let x = area.x - pane_area.x;
        for (start, end, back) in [(0, 3, true), (3, area.width, false)] {
            pane.hits.push(Hit {
                x0: x + start,
                x1: x + end.min(area.width),
                row: area.y - pane_area.y,
                action: CardAction::PageReferences(back),
            });
        }
    }
    for (offset, reference) in chat
        .draft_references
        .iter()
        .skip(first)
        .take(size)
        .enumerate()
    {
        let index = first + offset;
        let label = match reference {
            robotou_core::AgentDraftReference::File { path, image, .. } => {
                format!("@{} {}", if *image { "image" } else { "file" }, path)
            }
            robotou_core::AgentDraftReference::EditorSnapshot { path, .. } => {
                format!("@editor {path}")
            }
            robotou_core::AgentDraftReference::Diff { label, .. } => format!("@diff {label}"),
            robotou_core::AgentDraftReference::Selection { label, .. } => {
                format!("@selection {label}")
            }
        };
        let y = area.y + header + offset as u16;
        let label = if size == 1 && header == 0 && count > 1 {
            format!("{}/{} F6 {label}", index + 1, count)
        } else {
            label
        };
        let available = usize::from(area.width).saturating_sub(4);
        let shown = robotou_core::suggest::picker::abbreviate(&label, available);
        let shown_w = cells::width(&shown);
        Paragraph::new(Line::from(vec![
            Span::styled("◆ ", accent()),
            Span::styled(shown, Style::default().fg(Color::Cyan)),
            Span::styled(" ×", Style::default().fg(Color::Red)),
        ]))
        .render(Rect::new(area.x, y, area.width, 1), buf);
        let x0 = area.x.saturating_sub(pane_area.x) + 2;
        let remove_x = x0 + shown_w as u16 + 1;
        pane.hits.push(Hit {
            x0,
            x1: remove_x,
            row: y - pane_area.y,
            action: CardAction::PreviewReference(index),
        });
        pane.hits.push(Hit {
            x0: remove_x,
            x1: remove_x.saturating_add(1).min(area.right() - pane_area.x),
            row: y - pane_area.y,
            action: CardAction::RemoveReference(index),
        });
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
    let view = strip.view(width, pane.strip_offset);
    pane.strip_offset = view.offset;
    pane.strip_width = width;
    // The shared strip supplies both the painted spans and the click targets.
    strip.paint(area, buf, pane.strip_offset);
    if area.is_empty() {
        return;
    }
    let active_tab = Style::default()
        .fg(TAB_FG)
        .bg(TAB_BG)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let inactive = Style::default()
        .fg(Color::Rgb(148, 163, 184))
        .bg(Color::Rgb(22, 32, 47));
    for (index, span) in strip.visible_tabs(view) {
        let rect = Rect::new(area.x + span.start as u16, area.y, span.len() as u16, 1);
        buf.set_style(
            rect,
            if index == active {
                active_tab
            } else {
                inactive
            },
        );
        robotou_core::graphics::rounded(rect, false);
    }
}

/// `◆ claude · claude-opus-5-5 · effort medium`, then the model that served the last turn when it
/// differs, and a red note when the provider cannot be used. In a narrow dock the row is compact:
/// `◆ claude-opus-5-5 · med`.
fn draw_model_row(
    pane: &mut AgentPane,
    area: Rect,
    buf: &mut Buffer,
    move_note: bool,
) -> Option<String> {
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
    if pane.global_session.is_none() && pane.host.is_some() {
        let label = if pane.workspace_commands {
            t!("Shell: workspace")
        } else {
            t!("Shell: local")
        };
        spans.insert(0, Span::styled(format!("{label} · "), accent()));
        let label = if chat.remote_access {
            t!("SSH active")
        } else {
            t!("SSH off")
        };
        spans.insert(0, Span::styled(format!("{label} · "), accent()));
    }
    if let Some(grant) = chat.auto_approval {
        spans.insert(
            0,
            Span::styled(
                format!(
                    "{} · ",
                    if grant.all_tools {
                        t!("Full access")
                    } else {
                        t!("Auto shell")
                    }
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        );
    }
    if let Some(note) = note.as_ref().filter(|_| !move_note) {
        spans.push(Span::styled(note.as_str(), red));
    }
    pane.target_width = 0;
    if let Some(session) = &pane.global_session {
        let label = if chat.remote_access {
            if pane.host.is_some() {
                format!("SSH {session}")
            } else {
                session.clone()
            }
        } else {
            t!("Local")
        };
        let limit = usize::from(area.width).saturating_div(2).max(6);
        let label = format!("{} ▾  ", cells::cut(&label, limit.saturating_sub(3)));
        pane.target_width = cells::width(&label) as u16;
        spans.insert(0, Span::styled(label, accent()));
    }
    Paragraph::new(Line::from(spans)).render(area, buf);
    note
}

fn desktop_welcome(width: usize, note: Option<&str>) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut paragraph = |text: &str, style: Style| {
        lines.push(Line::default());
        lines.extend(
            markdown::plain(text, width, Span::raw(""))
                .into_iter()
                .map(|line| line.style(style)),
        );
    };
    paragraph(&t!("Drag files here to add them to your draft."), accent());
    paragraph(
        &t!("Ask about this project. Enter sends, Shift+Enter adds a line."),
        dim(),
    );
    paragraph(
        &format!(
            "{}\n@selection @problems @terminal",
            t!("Mentions: @file <path>")
        ),
        dim(),
    );
    paragraph(&t!("Mail · Calendar · Todo · Memos"), accent());
    paragraph(&t!("Titles and dates are available automatically. Reading a body, saving changes or sending mail asks each time."),dim());
    if let Some(note) = note {
        let note = note
            .trim()
            .replace(" `settings providers`", "\n`settings providers`");
        paragraph(&note, Style::default().fg(Color::Yellow));
    }
    lines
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

/// A message as a block of `width` cells on its own background: the header
/// (`╭ you ──── [Copy]` or `◆ Assistant ──── [Copy]`), then `body`, which the caller wraps to
/// [`bubble_inner`] cells. Text starts at the first column so that the columns the mouse selects
/// are the columns of the text. The renderer fills the background separately.
fn bubble(
    out: &mut Vec<Line<'static>>,
    user: bool,
    width: usize,
    body: Vec<Line<'static>>,
    copy: Option<(&mut Buttons, u64, usize)>,
) {
    let tone = if user { &USER_TONE } else { &ASSISTANT_TONE };
    let ink = Style::default().fg(tone.ink).add_modifier(Modifier::BOLD);
    let title = if user { t!("you") } else { t!("Assistant") };
    let marker = Span::styled(if user { "╭ " } else { "◆ " }, ink);
    let margin = bubble_margin(width);
    let header = format!("{} ", cells::cut(&title, width.saturating_sub(3 + margin)));
    let used = 2 + cells::width(&header);
    let mut rule = width.saturating_sub(used + margin);
    let mut tail = String::new();
    if let Some((buttons, chat_id, index)) = copy {
        let label = format!("[{}]", t!("Copy"));
        let len = cells::width(&label);
        // A gap before the button, and at least two cells of rule to keep it apart from the title.
        if rule >= len + 3 {
            rule -= len + 1;
            let x1 = width - margin;
            buttons.push((
                out.len(),
                x1 - len,
                x1,
                CardAction::CopyMessage(chat_id, index),
            ));
            tail = format!(" {label}");
        }
    }
    out.push(
        Line::from(vec![
            marker,
            Span::styled(header, ink),
            Span::styled("─".repeat(rule), Style::default().fg(tone.rule)),
            Span::styled(tail, ink),
        ])
        .style(Style::default().bg(tone.bg)),
    );
    // Markdown's own colours stay on its spans; plain text takes the bubble's.
    let base = Style::default().fg(tone.text);
    for mut line in body {
        line.style = base.patch(line.style).bg(tone.bg);
        out.push(line);
    }
}

/// The line of a tool call, indented under the messages: its mark and label in `tint`, then
/// `rest` (how it went). Text from the model is shown with hidden characters made visible.
fn tool_line(mark: &str, tint: Color, label: &str, rest: Span<'static>) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled(
            mark.to_string(),
            Style::default().fg(tint).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            safe_chars(label).collect::<String>(),
            Style::default().fg(tint),
        ),
        rest,
    ])
}

/// Every line of the message view for `width` cells, and the buttons of the approval cards as
/// `(line, x0, x1, action)`. `frame` drives the spinner.
fn view_lines(
    chat: &Chat,
    width: usize,
    frame: usize,
    expanded: &BTreeSet<String>,
    host: Option<&str>,
) -> (Vec<Line<'static>>, Buttons) {
    let mut buttons = Vec::new();
    if let Some(batch) = chat
        .run
        .batch
        .as_ref()
        .filter(|b| b.history_preview.is_some())
    {
        let mut out = Vec::new();
        batch_rows(chat, batch, host, width, &mut out, &mut buttons);
        return (out, buttons);
    }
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
    let inner = bubble_inner(width);
    for (i, item) in chat.view.iter().enumerate() {
        // A tool call right after a message stands apart from its bubble.
        let after_message = i
            .checked_sub(1)
            .and_then(|previous| chat.view.get(previous))
            .is_some_and(|previous| {
                matches!(previous, ViewItem::User { .. } | ViewItem::Assistant { .. })
            });
        match item {
            ViewItem::User { text, chips } => {
                if i > 0 {
                    out.push(Line::default());
                }
                let mut body = markdown::plain(text, inner, Span::raw(""));
                // The attachments belong to the message, so they sit on its bubble.
                body.extend(chips.iter().map(|chip| {
                    Line::from(Span::styled(
                        cells::cut(&format!("  [{chip}]"), inner),
                        Style::default().fg(CHIP),
                    ))
                }));
                bubble(
                    &mut out,
                    true,
                    width,
                    body,
                    Some((&mut buttons, chat.id, i)),
                );
            }
            ViewItem::Assistant { text } => {
                if i > 0 {
                    out.push(Line::default());
                }
                let last = i + 1 == chat.view.len();
                if !text.is_empty() {
                    bubble(
                        &mut out,
                        false,
                        width,
                        markdown::render(text, inner, Span::raw("")),
                        Some((&mut buttons, chat.id, i)),
                    );
                } else if last && chat.is_streaming() {
                    bubble(
                        &mut out,
                        false,
                        width,
                        vec![waiting_line(chat, frame)],
                        None,
                    );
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
                done,
            } => {
                if after_message {
                    out.push(Line::default());
                }
                // The whole row shows or hides the arguments and the result.
                buttons.push((out.len(), 0, width, CardAction::Expand(call_id.clone())));
                out.push(match done {
                    None => tool_line(
                        SPINNER[frame % SPINNER.len()],
                        Color::Yellow,
                        label,
                        Span::styled(" …", dim()),
                    ),
                    Some((true, summary)) => tool_line(
                        "✓",
                        Color::Green,
                        label,
                        Span::styled(
                            format!(" · {}", safe_chars(summary).collect::<String>()),
                            dim(),
                        ),
                    ),
                    Some((false, summary)) => tool_line(
                        "✗",
                        Color::Red,
                        label,
                        Span::styled(
                            format!(" · {}", safe_chars(summary).collect::<String>()),
                            Style::default().fg(Color::Red).add_modifier(Modifier::DIM),
                        ),
                    ),
                });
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
                CardState::Pending if chat.run.batch.is_some() => continue,
                CardState::Pending => {
                    let at = out.len();
                    let file = chat
                        .run
                        .calls
                        .iter()
                        .find(|call| call.id == *call_id)
                        .filter(|_| host.is_some() || robotou_core::graphics::cell_size().is_some())
                        .and_then(|call| {
                            let title = match call.name.as_str() {
                                "edit_file" => t!("Review edit"),
                                "write_file" => t!("Review file write"),
                                _ => return None,
                            };
                            let path = call.input.get("path")?.as_str()?;
                            let place = host.map_or_else(|| t!("Local"), str::to_owned);
                            Some((title, format!("{place} · {path}")))
                        });
                    let mode = chat
                        .call_index(call_id)
                        .map(|i| {
                            let call = &chat.run.calls[i];
                            if call.name == "run_command" {
                                ApprovalMode::Command(call.command_action())
                            } else if crate::tools::personal_review(&call.name) {
                                ApprovalMode::Personal
                            } else if let Some(ready) = call.once_ready(host.is_some()) {
                                ApprovalMode::Ssh(ready)
                            } else {
                                ApprovalMode::Regular
                            }
                        })
                        .unwrap_or(ApprovalMode::Regular);
                    let card = approval_card(label, lines, width, call_id, file, mode);
                    for (row, x0, x1, action) in card.buttons {
                        buttons.push((at + row, x0, x1, action));
                    }
                    out.extend(card.lines);
                }
                CardState::Approved
                | CardState::ApprovedAll
                | CardState::Rejected
                | CardState::CommandExit(_)
                | CardState::CommandUnconfirmed
                | CardState::Failed => {
                    let (mark, word, style) = match state {
                        CardState::CommandExit(code) => {
                            let word = t!("Exit code {code}", code);
                            if *code == 0 {
                                ("✓", word, Style::default().fg(Color::Green))
                            } else {
                                ("✗", word, Style::default().fg(Color::Red))
                            }
                        }
                        CardState::CommandUnconfirmed => (
                            "?",
                            t!("Status unknown"),
                            Style::default().fg(Color::Yellow),
                        ),
                        CardState::Approved if label.starts_with("run_command ") => {
                            ("…", t!("Awaiting result"), accent())
                        }
                        CardState::Failed => ("✗", t!("failed"), Style::default().fg(Color::Red)),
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
                    let summary = if let Some(command) = label.strip_prefix("run_command ") {
                        let command = safe_chars(command).collect::<String>();
                        format!("  {mark} {word} · {command}")
                    } else {
                        format!("  {mark} {label} ({word})")
                    };
                    for row in card_rows(&summary, width.max(1)) {
                        buttons.push((out.len(), 0, width, CardAction::Expand(call_id.clone())));
                        out.push(Line::from(Span::styled(row, style)));
                    }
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
                for row in card_rows(&format!("{mark}{text}"), width.max(1)) {
                    out.push(Line::from(Span::styled(row, style)));
                }
            }
            ViewItem::Usage { text } => {
                out.push(Line::from(Span::styled(format!("  {text}"), dim())));
            }
        }
    }
    if let Some(batch) = &chat.run.batch {
        batch_rows(chat, batch, host, width, &mut out, &mut buttons);
    }
    (out, buttons)
}

fn batch_rows(
    chat: &Chat,
    batch: &crate::chat::FileBatch,
    host: Option<&str>,
    width: usize,
    out: &mut Vec<Line<'static>>,
    buttons: &mut Buttons,
) {
    use super::batch::Action;
    let calls = &chat.run.calls;
    let history = batch.history_preview.is_some();
    let width = width.clamp(6, CARD_WIDTH);
    let total = if history {
        chat.changes.len()
    } else {
        calls.len()
    };
    let selected = batch.marked.len();
    let rejected = total - selected;
    let path = |i: usize| {
        if history {
            chat.changes[i].path.as_str()
        } else {
            calls[i].input["path"].as_str().unwrap_or_default()
        }
    };
    let direction = |i: usize| {
        let item = &chat.changes[i];
        if item.versions.is_err() {
            t!("Keep file")
        } else if item.undone {
            t!("Redo")
        } else {
            t!("Undo")
        }
    };
    let summary = if history {
        let redo = batch
            .marked
            .iter()
            .filter(|&&i| chat.changes[i].undone)
            .count();
        let undo = selected - redo;
        t!(
            "Undo {undo} · Redo {redo} · Keep {rejected}",
            undo,
            redo,
            rejected
        )
    } else {
        t!("Apply {selected} · Reject {rejected}", selected, rejected)
    };
    if !batch.confirming {
        let (preview, kind) = if let Some(preview) = &batch.history_preview {
            (preview.as_slice(), direction(batch.cursor))
        } else {
            let current = &calls[batch.cursor];
            let kind = if current.name == "edit_file" {
                t!("Review edit")
            } else {
                t!("Review file write")
            };
            (chat.preview_lines(&current.id).unwrap_or_default(), kind)
        };
        let title = format!("{}  {}/{}", kind, batch.cursor + 1, total);
        let place = host.map_or_else(|| t!("Local"), |host| format!("SSH · {host}"));
        let target = format!("{place} · {}", path(batch.cursor));
        out.extend(preview_rows(
            "",
            preview,
            width,
            Some((title, target)),
            false,
        ));
        out.push(Line::from(Span::styled(
            format!("╰{}╯", "─".repeat(width - 2)),
            accent(),
        )));
    }
    let heading = if batch.confirming {
        t!("Confirm decisions")
    } else if history && host.is_some() {
        t!("SSH file changes")
    } else if history {
        t!("Local file changes")
    } else {
        t!("File review")
    };
    out.push(Line::from(Span::styled(heading, accent())));
    if let Some(host) = host.filter(|_| batch.confirming) {
        for row in card_rows(&format!("SSH · {host}"), width) {
            out.push(Line::from(Span::styled(row, accent())));
        }
    }
    let (start, end) = if batch.confirming {
        (0, total)
    } else {
        let start = batch.cursor.saturating_sub(2).min(total.saturating_sub(5));
        (start, total.min(start + 5))
    };
    for i in start..end {
        let marked = batch.marked.contains(&i);
        let focus = i == batch.cursor && !batch.confirming;
        let style = if focus {
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else if marked {
            Style::default().fg(Color::Green)
        } else if history && (batch.confirming || chat.changes[i].versions.is_err()) {
            dim()
        } else if batch.confirming {
            Style::default().fg(Color::Red)
        } else {
            Style::default()
        };
        let prefix = if history {
            if batch.confirming {
                if marked {
                    direction(i)
                } else {
                    t!("Keep file")
                }
            } else if chat.changes[i].versions.is_err() {
                format!(" −  {}", t!("Keep file"))
            } else {
                format!("{} {}", if marked { "[x]" } else { "[ ]" }, direction(i))
            }
        } else if batch.confirming {
            if marked {
                t!("Apply")
            } else {
                t!("Reject")
            }
        } else if marked {
            "[x]".into()
        } else {
            "[ ]".into()
        };
        let mut rows = card_rows(&format!(" {prefix} {}", path(i)), width);
        if !batch.confirming {
            if rows.len() > 1 {
                rows[0] = format!("{}…", cells::cut(&rows[0], width - 1));
                rows.truncate(1);
            }
            let jump = CardAction::Batch(chat.id, Action::Focus(i));
            let mark = CardAction::Batch(chat.id, Action::Toggle);
            buttons.push((out.len(), 0, 4, if focus { mark } else { jump.clone() }));
            buttons.push((out.len(), 4, width, jump));
        }
        out.extend(
            rows.into_iter()
                .map(|row| Line::from(Span::styled(row, style))),
        );
    }
    out.push(Line::from(Span::styled(summary, accent())));
    let mut button = |label: String, action: Action, color: Color| {
        let text = cells::cut(&format!("[{label}]"), width);
        buttons.push((
            out.len(),
            0,
            cells::width(&text),
            CardAction::Batch(chat.id, action),
        ));
        out.push(Line::from(Span::styled(
            text,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
    };
    if batch.confirming {
        // The confirmation must never replace the review button under the pointer.
        button(t!("Back"), Action::Back, Color::Cyan);
        button(
            t!("Confirm decisions"),
            Action::Confirm,
            if selected == 0 {
                Color::Red
            } else {
                Color::Green
            },
        );
    } else {
        if !history || chat.changes[batch.cursor].versions.is_ok() {
            button(t!("Full diff"), Action::Diff, Color::Cyan);
            button(t!("Toggle file"), Action::Toggle, Color::Green);
        }
        if !history || selected > 0 {
            button(t!("Review choices"), Action::Review, Color::Cyan);
        }
        button(
            if history {
                t!("Back")
            } else {
                t!("Individual cards")
            },
            Action::Back,
            Color::Yellow,
        );
    }
}

/// The plain text of a line, as drawn. A bubble's header ends at its title: the rule and the
/// copy button after it are not text to select.
fn line_text(line: &Line<'_>) -> String {
    let mut spans = line.spans.as_slice();
    if let [marker, _, rule, ..] = spans {
        if matches!(marker.content.as_ref(), "╭ " | "◆ ") && rule.content.chars().all(|c| c == '─')
        {
            spans = &spans[..2];
        }
    }
    spans.iter().map(|s| s.content.as_ref()).collect()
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

pub(super) fn safe_chars(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .flat_map(|c| match c {
            '\t' => [Some(' '); 4],
            '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}' => [Some('\u{fffd}'), None, None, None],
            c if c.is_control() => [Some('\u{fffd}'), None, None, None],
            c => [Some(c), None, None, None],
        })
        .flatten()
}

/// `text` as it is to be approved, in rows of `width` cells: nothing is cut off at the side.
/// Characters that take no room or turn the text's direction are shown as `U+FFFD`, since they
/// could make it read as something else.
fn card_rows(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for c in safe_chars(text) {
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

fn card_body(text: &str, style: Style, inner: usize) -> Line<'static> {
    let border = Style::default().fg(Color::Cyan);
    Line::from(vec![
        Span::styled("│ ", border),
        Span::styled(fit(text, inner), style),
        Span::styled(" │", border),
    ])
}

/// Shared path and wrapped diff for a single approval or a focused batch entry.
fn preview_rows(
    label: &str,
    preview: &[String],
    width: usize,
    file: Option<(String, String)>,
    single: bool,
) -> Vec<Line<'static>> {
    let box_w = width.clamp(6, CARD_WIDTH);
    let label = file.as_ref().map_or(label, |(title, _)| title.as_str());
    let desktop = robotou_core::graphics::cell_size().is_some();
    let inner = box_w - 4;
    let border = Style::default().fg(Color::Cyan);
    let title = if desktop {
        cells::cut(&format!(" {label} "), box_w - 4)
    } else {
        fit(&format!(" {label} "), box_w - 4)
    };
    let fill = box_w.saturating_sub(cells::width(&title) + 3);
    let mut lines = vec![Line::from(Span::styled(
        format!("╭─{title}{}╮", "─".repeat(fill)),
        border,
    ))];
    if let Some((_, target)) = file {
        for line in card_rows(&target, inner) {
            lines.push(card_body(&line, accent(), inner));
        }
        let added = preview.iter().filter(|line| line.starts_with('+')).count();
        let removed = preview.iter().filter(|line| line.starts_with('-')).count();
        if added + removed > 0 {
            let counts = format!("+{added}  −{removed}");
            lines.push(card_body(
                &counts,
                Style::default().add_modifier(Modifier::BOLD),
                inner,
            ));
        }
    }
    if preview.is_empty() {
        lines.push(card_body("…", dim(), inner));
    }
    let mut left = if single { usize::MAX } else { CARD_LINES };
    let mut more = 0;
    for line in preview {
        let style = match line.chars().next() {
            _ if single => Style::default(),
            Some('+') if desktop => Style::default()
                .fg(Color::Rgb(120, 226, 165))
                .bg(Color::Rgb(20, 50, 43)),
            Some('-') if desktop => Style::default()
                .fg(Color::Rgb(255, 147, 143))
                .bg(Color::Rgb(60, 33, 42)),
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
        lines.push(card_body(&t!("(+{more} more lines)", more), dim(), inner));
    }
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalMode {
    Regular,
    Personal,
    Ssh(bool),
    Command(ReviewAction),
}

fn approval_card(
    label: &str,
    preview: &[String],
    width: usize,
    call_id: &str,
    file: Option<(String, String)>,
    mode: ApprovalMode,
) -> Card {
    let box_w = width.clamp(6, CARD_WIDTH);
    let desktop = robotou_core::graphics::cell_size().is_some();
    let inner = box_w - 4;
    let border = Style::default().fg(Color::Cyan);
    let command = matches!(mode, ApprovalMode::Command(_));
    let title = if command {
        t!("Command review")
    } else {
        label.to_owned()
    };
    let mut lines = preview_rows(
        &title,
        preview,
        width,
        file,
        command || mode == ApprovalMode::Personal,
    );
    let finish_row = |mut spans: Vec<Span<'static>>, used: usize| {
        spans.push(Span::raw(" ".repeat((box_w - 1).saturating_sub(used))));
        spans.push(Span::styled("│", border));
        Line::from(spans)
    };
    let mut spans = vec![Span::styled("│ ", border)];
    let mut x = 2;
    let mut buttons = Vec::new();
    let primary = match mode {
        ApprovalMode::Command(action) => {
            let (label, color) = match action {
                ReviewAction::ChooseFolder => (t!("Choose local folder"), Color::Cyan),
                ReviewAction::Retry => (t!("Retry review"), Color::Cyan),
                ReviewAction::Run => (t!("Run once"), Color::Green),
                ReviewAction::Waiting | ReviewAction::Revoked => (String::new(), Color::Cyan),
            };
            (
                format!("[{label}]"),
                color,
                CardAction::ReviewCommand(call_id.to_string(), action),
            )
        }
        _ => (
            format!("[{}]", t!("Approve")),
            Color::Green,
            CardAction::Approve(call_id.to_string()),
        ),
    };
    let options = [
        primary,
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
    for (text, color, action) in options
        .into_iter()
        .take(if mode != ApprovalMode::Regular { 2 } else { 3 })
        .skip(usize::from(matches!(
            mode,
            ApprovalMode::Command(ReviewAction::Waiting | ReviewAction::Revoked)
                | ApprovalMode::Ssh(false)
        )))
    {
        let text = cells::cut(&text, inner);
        let len = cells::width(&text);
        if x > 2
            && (x + len > box_w - 2 || (desktop && matches!(action, CardAction::ApproveAll(_))))
        {
            lines.push(finish_row(spans, x));
            spans = vec![Span::styled("│ ", border)];
            x = 2;
        }
        buttons.push((lines.len(), x, x + len, action));
        spans.push(Span::styled(
            text,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" "));
        x += len + 1;
    }
    let hint = match mode {
        ApprovalMode::Command(ReviewAction::Run) => format!("d · {}", t!("Command details")),
        ApprovalMode::Command(ReviewAction::Waiting) => t!("Preparing review…"),
        ApprovalMode::Command(ReviewAction::Revoked) => {
            t!("Remote access revoked. Request the task again.")
        }
        ApprovalMode::Command(_) | ApprovalMode::Ssh(false) => String::new(),
        ApprovalMode::Regular if desktop => t!("for this tool in this chat"),
        ApprovalMode::Regular => t!("r: reason"),
        _ => t!("This action only"),
    };
    if hint.is_empty() {
        lines.push(finish_row(spans, x));
    } else if x + 2 + cells::width(&hint) < box_w {
        spans.push(Span::styled(format!("  {hint}"), dim()));
        lines.push(finish_row(spans, x + 2 + cells::width(&hint)));
    } else {
        lines.push(finish_row(spans, x));
        for row in markdown::plain(&hint, inner, Span::raw("")) {
            lines.push(card_body(&line_text(&row), dim(), inner));
        }
    }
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

/// The spinner line shown in the assistant's bubble while its reply has no text yet. The
/// bubble's header already carries the diamond.
fn waiting_line(chat: &Chat, frame: usize) -> Line<'static> {
    let spinner = SPINNER[frame % SPINNER.len()];
    let label = match &chat.run.retry {
        Some(retry) => retry.clone(),
        None if chat.run.thinking => t!("thinking…"),
        None => t!("waiting for the first token…"),
    };
    Line::from(vec![
        Span::styled(
            format!("{spinner} "),
            Style::default().fg(WORKING).add_modifier(Modifier::BOLD),
        ),
        Span::styled(label, dim()),
    ])
}

/// Draws the input rows that are visible, with the cursor cell reversed when focused.
fn draw_input(
    chat: &Chat,
    rows: &[(usize, usize)],
    cursor_row: usize,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
    framed: bool,
) {
    let prompt = Style::default().fg(Color::Cyan);
    for (k, &(start, end)) in rows.iter().enumerate() {
        let row = Rect {
            y: area.y + k as u16,
            height: 1,
            ..area
        };
        let text: String = chat.input.chars().skip(start).take(end - start).collect();
        let mut spans = vec![Span::styled(if start == 0 { "› " } else { "  " }, prompt)];
        if start == 0 && chat.input.is_empty() {
            spans.push(Span::styled(
                if framed {
                    t!("Ask anything…  / actions · @ context")
                } else {
                    t!("Message the agent…")
                },
                dim(),
            ));
        } else {
            spans.push(Span::raw(text));
        }
        Paragraph::new(Line::from(spans)).render(row, buf);
        if focused && k == cursor_row {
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
    fn narrow_desktop_wraps_the_setup_instructions() {
        let lines = desktop_welcome(26, Some("Set a key using `settings providers`"));
        assert!(lines.iter().all(|line| line.width() <= 26));
        let words = lines.iter().map(line_text).collect::<Vec<_>>().join(" ");
        assert!(words.contains("@terminal"));
        assert!(lines
            .iter()
            .any(|line| line_text(line).contains("`settings providers`")));
    }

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
    fn narrow_notice_keeps_the_file_name_after_the_conflict_message() {
        let mut chat = Chat::new("test".into(), "local".into(), "test".into(), None);
        chat.view.push(ViewItem::Notice {
            text: "文件或编辑器有变化 · 已跳过 · folder/long-name.txt".into(),
            error: true,
        });
        let (lines, _) = view_lines(&chat, 22, 0, &BTreeSet::new(), None);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width() <= 22));
        let joined = lines.iter().map(line_text).collect::<String>();
        assert!(
            joined.trim_end().ends_with("folder/long-name.txt"),
            "{joined:?}"
        );
    }

    #[test]
    fn a_card_shows_long_lines_whole_and_hidden_characters() {
        let command = format!("echo hi{}; rm -rf x\u{202e}y 日本", " ".repeat(120));
        let card = approval_card(
            "run",
            std::slice::from_ref(&command),
            60,
            "c1",
            None,
            ApprovalMode::Regular,
        );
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
        let long = approval_card(
            "run",
            &["x".repeat(56 * (CARD_LINES + 3))],
            60,
            "c1",
            None,
            ApprovalMode::Regular,
        );
        let note = &long.lines[CARD_LINES + 1];
        assert!(note.spans[1].content.contains("(+3 more lines)"));
    }

    #[test]
    fn narrow_approval_keeps_the_action_hits_on_the_visible_rows() {
        use robotou_core::i18n::{with_lang, Lang};
        for lang in [Lang::En, Lang::ZhCn] {
            with_lang(lang, || {
                for width in [18, 22, 26, 32, 40] {
                    let card = approval_card(
                        "edit_file",
                        &["-x".into(), "+y".into()],
                        width,
                        "call",
                        Some(("Review".into(), "local · long/path/to/文档.txt".into())),
                        ApprovalMode::Regular,
                    );
                    assert!(card.lines.iter().all(|line| line.width() == width));
                    for ((y, x0, x1, _), label) in
                        card.buttons
                            .iter()
                            .zip([t!("Approve"), t!("Reject"), t!("Approve all")])
                    {
                        let text = line_text(&card.lines[*y]);
                        let button = format!("[{label}]");
                        let prefix = text.split_once(&button).unwrap().0;
                        assert_eq!(*x0, cells::width(prefix));
                        assert_eq!(*x1, x0 + cells::width(&button));
                    }
                }
            });
        }
    }

    #[test]
    fn card_buttons_take_clicks_where_their_translated_labels_are_drawn() {
        use robotou_core::i18n::{with_lang, Lang};
        with_lang(Lang::ZhCn, || {
            let card = approval_card(
                "编辑文件",
                &["x".to_string()],
                60,
                "c1",
                None,
                ApprovalMode::Regular,
            );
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
