//! Drawing the palette: a box near the top of the screen with the typed text, the command's
//! signature once it is typed out, and the rows (under a heading for each kind when everything
//! is searched), each with its detail dimmed and its key at the right.

pub(crate) mod review;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use robotou_core::cells::cut;
use robotou_core::i18n::tr;
use robotou_core::suggest::picker;
use unicode_width::UnicodeWidthStr;

use crate::palette::{Group, PaletteState, Scope};

/// The most list lines (rows and headings) shown.
pub const MAX_LINES: usize = 14;

/// One line of the list: a heading or a row (by index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Heading(Group),
    Row(usize),
}

/// The list's lines: headings between groups when everything is searched.
fn items(state: &PaletteState) -> Vec<Item> {
    let headings = state.scope() == Scope::Everything;
    let mut out = Vec::new();
    let mut last = None;
    for (i, row) in state.rows.iter().enumerate() {
        if headings && last != Some(row.group) && !row.group.heading().is_empty() {
            out.push(Item::Heading(row.group));
        }
        last = Some(row.group);
        out.push(Item::Row(i));
    }
    out
}

/// The palette's box on `screen` for `lines` list lines (and the signature line).
pub fn area(screen: Rect, lines: usize, signature: bool) -> Rect {
    let width = (u32::from(screen.width) * 4 / 5).clamp(40, 100) as u16;
    let width = width.min(screen.width);
    let wanted = 3 + u16::from(signature) + lines.clamp(1, MAX_LINES) as u16;
    // Below the tab bar, and never over the status or optional hint row.
    let body = crate::ui::regions(screen, true).body;
    Rect {
        x: screen.x + (screen.width - width) / 2,
        y: body.y,
        width,
        height: wanted.min(body.height),
    }
}

/// The bottom hints that fit `room` cells, each whole: `priority` lists which to keep first,
/// and they are shown in the order of `hints`.
fn footer(hints: &[(&str, &str)], priority: &[usize], room: usize) -> String {
    let mut kept: Vec<usize> = Vec::new();
    let mut shown = String::new();
    for &i in priority {
        let mut next = kept.clone();
        next.push(i);
        next.sort_unstable();
        let parts: Vec<String> = next
            .iter()
            .map(|&i| format!("{} {}", hints[i].0, hints[i].1))
            .collect();
        let text = format!(" {} ", parts.join(" · "));
        if text.width() <= room {
            (kept, shown) = (next, text);
        }
    }
    shown
}

pub(crate) fn parent_button(area: Rect) -> Rect {
    let width = UnicodeWidthStr::width(tr(" Alt+↑ Parent ")) as u16;
    if area.width < width + 18 || area.height < 4 {
        return Rect::default();
    }
    Rect::new(area.right() - 1 - width, area.y + 2, width, 1)
}

pub(crate) fn action_label(state: &PaletteState) -> Option<&'static str> {
    if state.folder_choice {
        Some(tr(" Ctrl+Enter Select "))
    } else if state.opens_files() && state.marked_len() > 0 {
        Some(tr(" Enter Open selected "))
    } else if state.opens_files() {
        Some(tr(" Ins Mark "))
    } else {
        None
    }
}

pub(crate) fn review_button(area: Rect, state: &PaletteState) -> Rect {
    let button = review::toggle(area);
    let action = action_button(area, action_label(state).unwrap_or_default());
    if !state.can_review() || button.right() > action.x {
        return Rect::default();
    }
    button
}

pub(crate) fn action_button(area: Rect, label: &str) -> Rect {
    let parent = parent_button(area);
    let width = UnicodeWidthStr::width(label) as u16;
    if label.is_empty() || parent.is_empty() || parent.x < area.x + width + 2 {
        return Rect::default();
    }
    Rect::new(parent.x - width - 1, parent.y, width, 1)
}

/// Draws the palette. Returns its box and where each row was drawn, by row index.
pub fn render(
    frame: &mut Frame,
    screen: Rect,
    state: &PaletteState,
) -> (Rect, Vec<(Rect, usize)>, Option<robotou_core::Scrollbar>) {
    if let Some(index) = state.review_index() {
        return review::render(frame, screen, state, index);
    }
    let items = items(state);
    let extra = state.signature.is_some() || state.loading;
    let mut area = area(screen, items.len(), extra);
    if state.picker.is_some() {
        let width = ((u32::from(screen.width) * 9 / 10).clamp(72, 120) as u16).min(screen.width);
        // Keep a few short selections fully visible even in a sparse directory.
        let needed = if width >= 72 {
            8 + state.marked_len().min(MAX_LINES - 4) as u16
        } else {
            0
        };
        area = Rect::new(
            screen.x + (screen.width - width) / 2,
            area.y,
            width,
            area.height
                .max(needed)
                .max(10)
                .min(crate::ui::regions(screen, true).body.height),
        );
    }
    frame.render_widget(Clear, area);
    // Between the corners.
    let edge = usize::from(area.width.saturating_sub(2));
    let current = state
        .rows
        .get(state.selected)
        .filter(|_| !state.path_unhighlighted);
    let typed_path = state
        .picker
        .map(|_| state.picker_path())
        .unwrap_or_default();
    let keys = if state.picker.is_some() {
        if area.width < 72 {
            picker::abbreviate(current.map_or(&typed_path, |r| &r.label), edge)
        } else {
            let enter = state.enter_label();
            let esc = if state.marked_len() > 0 {
                "Clear marks"
            } else {
                "close"
            };
            footer(
                &[
                    ("↑↓", tr("choose")),
                    ("Tab", tr("fill in")),
                    ("Enter", tr(enter)),
                    ("Esc", tr(esc)),
                ],
                &[3, 2, 1, 0],
                edge,
            )
        }
    } else {
        footer(
            &[
                ("Enter", tr("run")),
                ("Tab", tr("fill in")),
                ("?", tr("help")),
                ("Esc", tr("close")),
            ],
            &[3, 0, 1, 2],
            edge,
        )
    };
    let mut title = if state.marked_len() == 0 {
        tr(state.scope().title()).to_string()
    } else {
        format!(
            "{} · {}",
            tr(state.scope().title()),
            tr("{n} marked").replace("{n}", &state.marked_len().to_string())
        )
    };
    if let Some(kind) = state.picker {
        let count = if state.marked_len() > 0 {
            tr("{n} marked").replace("{n}", &state.marked_len().to_string())
        } else {
            state.rows.len().to_string()
        };
        let hidden = state.hidden_marks();
        title = format!("{}  ·  {count}", kind.title());
        if hidden > 0 {
            let note = format!(
                "  ·  {}",
                tr("{n} hidden").replace("{n}", &hidden.to_string())
            );
            // Shown whole or not at all.
            if title.width() + note.width() + 2 <= edge {
                title.push_str(&note);
            }
        }
    }
    let title = cut(&title, edge.saturating_sub(2));
    let block = robotou_core::theme::window_block()
        .title(format!(" {title} "))
        .title_bottom(Line::styled(keys, Style::default().fg(Color::DarkGray)))
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return (area, Vec::new(), None);
    }
    let width = inner.width as usize;
    let dim = Style::default().fg(Color::DarkGray);

    // The typed text, scrolled so the cursor shows.
    let prompt = if state.picker.is_some() { " " } else { "› " };
    let typed = state.text();
    let before: String = state.text[..state.cursor].iter().collect();
    let room = width.saturating_sub(prompt.width() + 1).max(1);
    let skip = before.width().saturating_sub(room);
    // Slice only the portion left of the caret: scrolling past half a wide
    // character hides the entire character, not just the requested columns.
    let visible_before = skip_width(&before, skip);
    let shown = &typed[before.len() - visible_before.len()..];
    let mut lines = vec![Line::from(vec![
        Span::styled(prompt, Style::default().fg(Color::Cyan)),
        Span::raw(shown),
    ])];
    let cursor_x = inner
        .x
        .saturating_add((prompt.width() + visible_before.width()) as u16);
    frame.set_cursor_position((cursor_x.min(inner.right().saturating_sub(1)), inner.y));
    if state.picker.is_some() {
        let parent = parent_button(area);
        let label = action_label(state).unwrap_or_default();
        let select = action_button(area, label);
        let button_width =
            usize::from(parent.width + select.width) + usize::from(!select.is_empty());
        let space = width.saturating_sub(button_width);
        let mut line = if !review_button(area, state).is_empty() {
            Line::styled(
                tr(" F6 Review "),
                Style::default()
                    .fg(Color::LightCyan)
                    .bg(Color::Rgb(33, 50, 69)),
            )
        } else {
            Line::styled(
                cut(
                    &format!(" {}", state.signature.as_deref().unwrap_or_default()),
                    space,
                ),
                dim,
            )
        };
        line.push_span(" ".repeat(space.saturating_sub(line.width())));
        let style = Style::default()
            .fg(Color::LightCyan)
            .bg(Color::Rgb(33, 50, 69));
        if !select.is_empty() {
            line.push_span(Span::styled(label, style));
            line.push_span(" ");
        }
        if !parent.is_empty() {
            line.push_span(Span::styled(tr(" Alt+↑ Parent "), style));
        }
        lines.push(line);
    } else if let Some(signature) = &state.signature {
        lines.push(Line::styled(cut(&format!(" {signature}"), width), dim));
    }
    if state.loading {
        lines.push(Line::styled(format!(" {}", tr("loading files…")), dim));
    }
    let top = inner.y + lines.len() as u16;
    let visible = inner.bottom().saturating_sub(top) as usize;
    if visible == 0 {
        frame.render_widget(Paragraph::new(lines), inner);
        return (area, Vec::new(), None);
    }

    let at = items
        .iter()
        .position(|item| *item == Item::Row(state.selected))
        .unwrap_or(0);
    // A heading right above the first row shown comes with it.
    let mut first = (at + 1).saturating_sub(visible);
    if first > 0 && matches!(items[first - 1], Item::Heading(_)) && at < first + visible - 1 {
        first -= 1;
    }
    let list_area = Rect::new(inner.x, top, inner.width, visible as u16);
    let list_area = if state.picker.is_some() {
        picker::split(
            frame.buffer_mut(),
            list_area,
            area.width >= 72,
            current.map(|r| (r.label.as_str(), r.path_folder)),
            &typed_path,
            state.marked_paths(),
        )
    } else {
        list_area
    };
    let bar = robotou_core::Scrollbar::new(
        list_area,
        robotou_core::ScrollPosition::new(items.len(), visible, first),
    );
    let content = robotou_core::scrollbar::content_area(list_area, items.len() > visible);
    let list_width = usize::from(content.width);

    let mut targets = Vec::new();
    if items.is_empty() && !state.loading {
        let empty = match state.scope() {
            _ if state.picker.is_some() => tr("No matches · edit the path or go up").into(),
            _ if state.notice.is_some() => state.notice.clone().unwrap_or_default(),
            Scope::Commands if !state.query().trim().is_empty() => {
                tr("Enter runs what is typed").to_string()
            }
            Scope::Line => tr("Type a line, or line:column").to_string(),
            _ => tr("Nothing found").to_string(),
        };
        lines.push(Line::styled(cut(&format!(" {empty}"), list_width), dim));
    } else {
        for (n, item) in items.iter().skip(first).take(visible).enumerate() {
            let y = top + n as u16;
            match *item {
                Item::Heading(group) => {
                    lines.push(Line::styled(
                        format!(" {}", tr(group.heading())),
                        dim.add_modifier(Modifier::BOLD),
                    ));
                }
                Item::Row(i) => {
                    lines.push(row_line(state, i, list_width));
                    targets.push((
                        Rect {
                            x: inner.x,
                            y,
                            width: content.width,
                            height: 1,
                        },
                        i,
                    ));
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
    if let Some(scrollbar) = bar {
        let (track, thumb) = robotou_core::theme::scrollbar_styles(true);
        scrollbar.draw(frame.buffer_mut(), track, thumb);
    }
    (area, targets, bar)
}

/// Makes `first` the first list line by selecting the last row of that page.
pub fn set_first_row(state: &mut PaletteState, first: usize, shown: usize) {
    if state.review_index().is_some() {
        state.select_review(first.saturating_add(shown.saturating_sub(1)));
        return;
    }
    let items = items(state);
    if items.is_empty() || shown == 0 {
        return;
    }
    let line = first
        .saturating_add(shown.saturating_sub(1))
        .min(items.len().saturating_sub(1));
    let selected = items[..=line]
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Row(i) => Some(*i),
            Item::Heading(_) => None,
        })
        .or_else(|| {
            items.iter().find_map(|item| match item {
                Item::Row(i) => Some(*i),
                Item::Heading(_) => None,
            })
        });
    if let Some(selected) = selected {
        state.selected = selected;
        state.path_unhighlighted = false;
        state.arrowed = true;
    }
}

/// Row `i` as a line `width` cells wide: label, detail dimmed, key at the right.
fn row_line(state: &PaletteState, i: usize, width: usize) -> Line<'static> {
    let row = &state.rows[i];
    let selected = i == state.selected && !state.path_unhighlighted;
    if state.picker.is_some() {
        return picker::row(
            &row.label,
            row.path_folder,
            selected,
            state.markable(i).then(|| state.row_is_marked(i)),
            width,
        );
    }
    let base = if selected {
        Style::default().fg(Color::Black).bg(Color::Cyan)
    } else {
        Style::default()
    };
    let detail_style = if selected {
        base
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let key_style = if selected {
        base
    } else {
        Style::default().fg(Color::Cyan)
    };
    let key = if row.key.is_empty() {
        String::new()
    } else {
        format!(" {} ", row.key)
    };
    let room = width.saturating_sub(key.width());
    let mark = if state.row_is_marked(i) { "✓ " } else { " " };
    let label = cut(&format!("{mark}{}", row.label), room);
    let mut used = label.width();
    let mut spans = vec![Span::styled(label, base.add_modifier(Modifier::BOLD))];
    if !row.detail.is_empty() && used + 3 < room {
        let detail = cut(&format!("  {}", row.detail), room - used);
        used += detail.width();
        spans.push(Span::styled(detail, detail_style));
    }
    spans.push(Span::styled(" ".repeat(room.saturating_sub(used)), base));
    spans.push(Span::styled(key, key_style));
    Line::from(spans)
}

/// `text` without its first `cells` cells.
fn skip_width(mut text: &str, mut cells: usize) -> &str {
    while cells > 0 {
        let Some(c) = text.chars().next() else { break };
        cells = cells.saturating_sub(unicode_width::UnicodeWidthChar::width(c).unwrap_or(0));
        text = &text[c.len_utf8()..];
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_palette_survives_shrinking_to_just_the_input_and_growing_back() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = crate::app::App::new_default();
        for query in [":", ">does-not-exist-xyz987"] {
            app.open_palette(query);
            let crate::modes::Mode::Palette(state) = &mut app.mode else {
                panic!()
            };
            assert!(state.rows.is_empty());
            for height in [16, 7, 5, 16] {
                let mut term = Terminal::new(TestBackend::new(40, height)).unwrap();
                term.draw(|f| {
                    let (_, targets, bar) = render(f, f.area(), state);
                    assert!(targets.is_empty() && bar.is_none());
                })
                .unwrap();
                set_first_row(state, 1, 0);
                assert_eq!(state.text(), query);
            }
        }
    }

    #[test]
    fn palette_cursor_follows_the_visible_cjk_prefix() {
        use ratatui::{backend::TestBackend, Terminal};
        for width in [39, 40, 41, 53] {
            let mut term = Terminal::new(TestBackend::new(width, 12)).unwrap();
            let mut state = PaletteState::with_text(&"中文Aあ".repeat(9));
            for cursor in 0..=state.text.len() {
                state.cursor = cursor;
                state.text.insert(cursor, 'Z');
                term.draw(|f| {
                    render(f, f.area(), &state);
                })
                .unwrap();
                let pos = term.get_cursor_position().unwrap();
                assert_eq!(
                    term.backend().buffer()[pos].symbol(),
                    "Z",
                    "width={width}, cursor={cursor}"
                );
                state.text.remove(cursor);
            }
        }
    }

    #[test]
    fn palette_stays_above_status_and_optional_hint() {
        let screen = Rect::new(0, 0, 80, 24);
        let box_area = area(screen, MAX_LINES, true);
        assert_eq!(box_area.y, crate::ui::regions(screen, true).tabs.bottom());
        assert!(box_area.bottom() <= screen.bottom() - 3);
    }

    #[test]
    fn palette_degrades_without_leaving_the_screen() {
        let screen = Rect::new(4, 7, 20, 3);
        let box_area = area(screen, MAX_LINES, true);
        assert!(box_area.right() <= screen.right());
        assert!(box_area.bottom() <= screen.bottom());
    }
}
