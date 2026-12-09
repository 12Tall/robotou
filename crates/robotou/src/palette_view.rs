//! Drawing the palette: a box near the top of the screen with the typed text, the command's
//! signature once it is typed out, and the rows (under a heading for each kind when everything
//! is searched), each with its detail dimmed and its key at the right.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::cells::cut;
use robotou_core::i18n::tr;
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
    // Below the tab bar, and never past the hint row.
    let top = screen.y + 1.min(screen.height);
    let height = wanted
        .min(screen.height.saturating_sub(2))
        .max(3.min(screen.height));
    Rect {
        x: screen.x + (screen.width - width) / 2,
        y: top,
        width,
        height,
    }
}

/// Draws the palette. Returns its box and where each row was drawn, by row index.
pub fn render(
    frame: &mut Frame,
    screen: Rect,
    state: &PaletteState,
) -> (Rect, Vec<(Rect, usize)>, Option<robotou_core::Scrollbar>) {
    let items = items(state);
    let extra = state.signature.is_some() || state.loading;
    let area = area(screen, items.len(), extra);
    frame.render_widget(Clear, area);
    let keys = format!(
        " Enter {} · Tab {} · ? {} · Esc {} ",
        tr("run"),
        tr("fill in"),
        tr("help"),
        tr("close")
    );
    let title = if state.marked_len() == 0 {
        tr(state.scope().title()).to_string()
    } else {
        format!(
            "{} · {}",
            tr(state.scope().title()),
            tr("{n} marked").replace("{n}", &state.marked_len().to_string())
        )
    };
    let block = Block::bordered()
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
    let prompt = "› ";
    let typed = state.text();
    let before: String = state.text[..state.cursor].iter().collect();
    let room = width.saturating_sub(prompt.width() + 1).max(1);
    let skip = before.width().saturating_sub(room);
    let shown = skip_width(&typed, skip);
    let mut lines = vec![Line::from(vec![
        Span::styled(prompt, Style::default().fg(Color::Cyan)),
        Span::raw(shown),
    ])];
    let cursor_x = inner.x + (prompt.width() + before.width() - skip) as u16;
    frame.set_cursor_position((cursor_x.min(inner.right().saturating_sub(1)), inner.y));
    if let Some(signature) = &state.signature {
        lines.push(Line::styled(cut(&format!(" {signature}"), width), dim));
    }
    if state.loading {
        lines.push(Line::styled(format!(" {}", tr("loading files…")), dim));
    }
    let top = inner.y + lines.len() as u16;
    let visible = inner.bottom().saturating_sub(top) as usize;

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
    let bar = robotou_core::Scrollbar::new(
        list_area,
        robotou_core::ScrollPosition::new(items.len(), visible, first),
    );
    let content = robotou_core::scrollbar::content_area(list_area, items.len() > visible);
    let list_width = usize::from(content.width);

    let mut targets = Vec::new();
    if items.is_empty() && !state.loading {
        let empty = match state.scope() {
            _ if state.notice.is_some() => state.notice.clone().unwrap_or_default(),
            Scope::Commands if !state.query().trim().is_empty() => {
                tr("Enter runs what is typed").to_string()
            }
            Scope::Line => tr("Type a line, or line:column").to_string(),
            _ => tr("Nothing found").to_string(),
        };
        lines.push(Line::styled(format!(" {empty}"), dim));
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
    let items = items(state);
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
fn skip_width(text: &str, cells: usize) -> String {
    let mut skipped = 0;
    text.chars()
        .skip_while(|c| {
            if skipped >= cells {
                return false;
            }
            skipped += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
            true
        })
        .collect()
}
