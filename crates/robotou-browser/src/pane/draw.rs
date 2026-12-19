//! Drawing of the browser pane: the page tab strip with its `+` button, the address row, the
//! laid-out page (with its selection, find marks, hint labels and the text field being edited),
//! and the status text.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use robotou_core::t;
use robotou_core::tabstrip::{Strip, TabInfo};
use unicode_width::UnicodeWidthChar;

use super::keys::item_position;
use super::mouse::{ADDRESS_TEXT_COLUMN, PLUS_CELLS};
use super::page::{Load, PageTab};
use super::BrowserPane;
use crate::layout::{DocLine, SpanRef};

pub(super) fn render(
    p: &mut BrowserPane,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
    scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let tab = p.active_tab();
    let content_id = tab.content.get();
    let reserved = p
        .scrollbar_layout
        .filter(|(id, width, _)| *id == content_id && *width == area.width)
        .is_some_and(|(_, _, needed)| needed);
    p.page_width = robotou_core::scrollbar::content_area(area, reserved).width;
    p.strip_width = usize::from(area.width.saturating_sub(PLUS_CELLS));
    if p.active_tab().stale {
        let i = p.active;
        p.load_current(i);
    }
    p.ensure_layout();

    let strip = strip(p);
    let strip_area = Rect::new(area.x, area.y, area.width.saturating_sub(PLUS_CELLS), 1);
    if p.strip_shown != Some(p.active) {
        p.strip_offset = strip.reveal(usize::from(strip_area.width), p.strip_offset, p.active);
        p.strip_shown = Some(p.active);
    }
    strip.paint(strip_area, buf, p.strip_offset);
    let plus_x = area.x + area.width.saturating_sub(PLUS_CELLS);
    let end = area.x + area.width;
    write_str(
        buf,
        plus_x,
        area.y,
        end,
        " + ",
        Style::default().add_modifier(Modifier::BOLD),
    );

    if area.height < 2 {
        p.page_height = 0;
        return;
    }
    let address_area = Rect::new(area.x, area.y + 1, area.width, 1);
    draw_address(p, address_area, buf);

    p.page_height = usize::from(area.height - 2);
    let page = Rect::new(area.x, area.y + 2, area.width, area.height - 2);
    let total = p.active_tab().doc.as_ref().map_or(0, |doc| doc.lines.len());
    let position = robotou_core::ScrollPosition::new(total, p.page_height, p.active_tab().scroll);
    let overflow = robotou_core::Scrollbar::new(page, position).is_some();
    let needed = reserved || overflow;
    p.scrollbar_layout = Some((content_id, area.width, needed));
    let content = robotou_core::scrollbar::content_area(page, needed);
    let scroll = p.active_tab().scroll;
    p.set_scroll(scroll);
    let hscroll = p.active_tab().hscroll.min(p.max_hscroll());
    p.active_tab_mut().hscroll = hscroll;
    draw_page(p, content, buf);
    let tab = p.active_tab();
    let total = tab.doc.as_ref().map_or(0, |doc| doc.lines.len());
    if let Some(region) = robotou_core::scrollbar::draw(
        page,
        robotou_core::ScrollPosition::new(total, p.page_height, tab.scroll),
        robotou_core::ScrollbarPart::Browser,
        content_id,
        focused,
        buf,
    ) {
        scrollbars.push(region);
    }
    if p.active_tab().dropdown.is_open() && !content.is_empty() {
        let tab = p.active_tab_mut();
        if let Some((row, col)) = tab
            .selected
            .and_then(|item| item_position(tab.doc.as_ref()?, item))
        {
            let x = content.x
                + col
                    .saturating_sub(tab.hscroll)
                    .min(usize::from(content.width - 1)) as u16;
            let y = content.y
                + row
                    .saturating_sub(tab.scroll)
                    .min(usize::from(content.height - 1)) as u16;
            tab.dropdown.render(
                area,
                Rect::new(x, y, content.right() - x, 1),
                (area.x, area.y),
                buf,
            );
        }
    } else if p.address.is_some() {
        p.address_suggestions
            .render(area, address_area, (area.x, area.y), buf);
    }
}

/// The tab strip of the pane: one tab per page tab, titled with its page title.
pub(super) fn strip(p: &BrowserPane) -> Strip {
    let names: Vec<String> = p.tabs.iter().map(PageTab::title).collect();
    let items: Vec<TabInfo<'_>> = p
        .tabs
        .iter()
        .zip(&names)
        .map(|(tab, name)| TabInfo {
            name: name.clone(),
            path: None,
            read_only: false,
            dirty: tab.is_loading(),
        })
        .collect();
    Strip::build(&items, p.active)
}

fn draw_address(p: &BrowserPane, area: Rect, buf: &mut Buffer) {
    let bar = Style::default().fg(Color::White).bg(Color::DarkGray);
    let end = area.x + area.width;
    for x in area.x..end {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_symbol(" ").set_style(bar);
        }
    }
    let button = bar.add_modifier(Modifier::BOLD);
    write_str(buf, area.x + 1, area.y, end, "◀", button);
    write_str(buf, area.x + 3, area.y, end, "▶", button);
    write_str(buf, area.x + 5, area.y, end, "⟳", button);

    let start = area.x + ADDRESS_TEXT_COLUMN;
    let room = usize::from(end.saturating_sub(start));
    match &p.address {
        Some(edit) => {
            let chars: Vec<char> = edit.text.chars().collect();
            let first = edit.cursor.saturating_sub(room.saturating_sub(1));
            for k in 0..room {
                let idx = first + k;
                let c = chars.get(idx).copied().unwrap_or(' ');
                let style = if idx == edit.cursor {
                    robotou_core::caret::on(bar)
                } else {
                    bar
                };
                write_str(buf, start + k as u16, area.y, end, &c.to_string(), style);
            }
        }
        None => {
            let url = p.current_url();
            write_str(buf, start, area.y, end, &url, bar);
        }
    }
}

fn draw_page(p: &BrowserPane, area: Rect, buf: &mut Buffer) {
    let tab = p.active_tab();
    let Some(doc) = tab.doc.as_ref() else {
        draw_message(tab, area, buf);
        return;
    };
    let find = tab.find.as_ref();
    for row in 0..area.height {
        let line_no = tab.scroll + usize::from(row);
        let Some(line) = doc.lines.get(line_no) else {
            break;
        };
        let line_style = match find {
            Some(f) if f.matches.get(f.current) == Some(&line_no) => {
                Style::default().fg(Color::Black).bg(Color::Yellow)
            }
            Some(f) if f.matches.contains(&line_no) => Style::default().bg(Color::DarkGray),
            _ => Style::default(),
        };
        paint_line(buf, area, row, line, tab.hscroll, tab.selected, line_style);
    }
    if let Some(hints) = p.hints.as_ref() {
        for (code, item) in &hints.codes {
            let Some((line, col)) = item_position(doc, *item) else {
                continue;
            };
            if line < tab.scroll || line >= tab.scroll + usize::from(area.height) {
                continue;
            }
            let row = (line - tab.scroll) as u16;
            let Some(x) = screen_column(area, col, tab.hscroll) else {
                continue;
            };
            let typed = code.starts_with(&hints.typed);
            let style = Style::default()
                .fg(Color::Black)
                .bg(if typed { Color::Green } else { Color::Yellow })
                .add_modifier(Modifier::BOLD);
            write_str(buf, x, area.y + row, area.x + area.width, code, style);
        }
    }
    if let Some((n, edit)) = tab.field_edit.as_ref() {
        draw_field_edit(doc, *n, edit, tab, area, buf);
    }
}

/// The text field being edited, drawn over its place in the page: `[text____]`, the cursor
/// reversed.
fn draw_field_edit(
    doc: &crate::layout::Doc,
    n: usize,
    edit: &super::page::LineEdit,
    tab: &PageTab,
    area: Rect,
    buf: &mut Buffer,
) {
    let Some(field) = doc.field(n) else {
        return;
    };
    let Some((line, cols)) = field.segments.first().map(|(l, c)| (*l, c.clone())) else {
        return;
    };
    if line < tab.scroll || line >= tab.scroll + usize::from(area.height) {
        return;
    }
    let row = (line - tab.scroll) as u16;
    let width = cols.len();
    if width < 3 {
        return;
    }
    let Some(x0) = screen_column(area, cols.start, tab.hscroll) else {
        return;
    };
    let end = area.x + area.width;
    let inner = width - 2;
    let chars: Vec<char> = edit.text.chars().collect();
    let first = if edit.cursor >= inner {
        edit.cursor + 1 - inner
    } else {
        0
    };
    let base = Style::default().fg(Color::Yellow);
    write_str(buf, x0, area.y + row, end, "[", base);
    for k in 0..inner {
        let idx = first + k;
        let c = chars.get(idx).copied().unwrap_or('_');
        let style = if idx == edit.cursor {
            robotou_core::caret::on(base)
        } else {
            base
        };
        write_str(
            buf,
            x0 + 1 + k as u16,
            area.y + row,
            end,
            &c.to_string(),
            style,
        );
    }
    write_str(buf, x0 + width as u16 - 1, area.y + row, end, "]", base);
}

/// The message shown instead of a page: loading progress, or an error with the retry hint.
fn draw_message(tab: &PageTab, area: Rect, buf: &mut Buffer) {
    let end = area.x + area.width;
    let dim = Style::default().fg(Color::Gray);
    let lines: Vec<(String, Style)> = match &tab.load {
        Load::Loading { host, started, .. } => vec![(
            t!(
                "loading {host}… {seconds} s",
                host,
                seconds = format!("{:.1}", started.elapsed().as_secs_f32())
            ),
            dim,
        )],
        Load::Error(message) => vec![
            (
                t!("Could not load {url}", url = tab.current().url),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            (message.clone(), Style::default()),
            (String::new(), Style::default()),
            (t!("press F5 to retry"), dim),
        ],
        Load::Idle => Vec::new(),
    };
    for (row, (text, style)) in lines.iter().enumerate() {
        if row >= usize::from(area.height) {
            break;
        }
        write_str(buf, area.x, area.y + row as u16, end, text, *style);
    }
}

/// Column on screen of logical column `col` of a line scrolled by `hscroll`, when it is shown.
fn screen_column(area: Rect, col: usize, hscroll: usize) -> Option<u16> {
    let shown = col.checked_sub(hscroll)?;
    let x = usize::from(area.x) + shown;
    (x < usize::from(area.x + area.width)).then_some(x as u16)
}

/// Draws one laid-out line, skipping `hscroll` columns, marking the selected item.
fn paint_line(
    buf: &mut Buffer,
    area: Rect,
    row: u16,
    line: &DocLine,
    hscroll: usize,
    selected: Option<SpanRef>,
    line_style: Style,
) {
    let end = area.x + area.width;
    let y = area.y + row;
    let mut col = 0usize;
    for (text, style, span) in &line.spans {
        let mut style = style.patch(line_style);
        if span.is_some() && *span == selected {
            style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
        for c in text.chars() {
            let width = UnicodeWidthChar::width(c).unwrap_or(0);
            if width == 0 {
                continue;
            }
            if col >= hscroll {
                let Some(x) = screen_column(area, col, hscroll) else {
                    return;
                };
                if x + width as u16 > end {
                    return;
                }
                write_str(buf, x, y, end, &c.to_string(), style);
            }
            col += width;
        }
    }
}

/// Writes `text` at column `x` of row `y`, never past column `end` (exclusive). Returns the
/// column after the text.
fn write_str(buf: &mut Buffer, x: u16, y: u16, end: u16, text: &str, style: Style) -> u16 {
    let mut col = x;
    for c in text.chars() {
        let width = UnicodeWidthChar::width(c).unwrap_or(0) as u16;
        if width == 0 {
            continue;
        }
        if col + width > end {
            break;
        }
        if let Some(cell) = buf.cell_mut((col, y)) {
            cell.set_symbol(&c.to_string()).set_style(style);
        }
        if width == 2 {
            if let Some(cell) = buf.cell_mut((col + 1, y)) {
                cell.set_symbol("").set_style(style);
            }
        }
        col += width;
    }
    col
}

/// The status line text while the pane has focus.
pub(super) fn status(p: &BrowserPane) -> Option<String> {
    if p.address.is_some() {
        return Some(t!("address: Enter opens, Esc cancels"));
    }
    if let Some(hints) = p.hints.as_ref() {
        return Some(t!(
            "hint: {typed}  (letters pick a link, Esc cancels)",
            typed = hints.typed
        ));
    }
    if !p.pending.is_empty() {
        return Some(t!("go to [{n}]", n = p.pending));
    }
    let tab = p.active_tab();
    if let Some(find) = tab.find.as_ref() {
        let shown = if find.matches.is_empty() {
            0
        } else {
            find.current + 1
        };
        return Some(t!(
            "find: {query}  {shown}/{total}",
            query = find.query.text,
            shown,
            total = find.matches.len()
        ));
    }
    match &tab.load {
        Load::Loading { host, started, .. } => {
            return Some(t!(
                "loading {host}… {seconds} s",
                host,
                seconds = format!("{:.1}", started.elapsed().as_secs_f32())
            ))
        }
        Load::Error(message) => return Some(t!("error: {message}", message)),
        Load::Idle => {}
    }
    let mut parts = Vec::new();
    if let (Some(doc), Some(item)) = (tab.doc.as_ref(), tab.selected) {
        parts.push(match item {
            SpanRef::Link(n) => doc
                .link(n)
                .map_or_else(String::new, |link| link.href.to_string()),
            SpanRef::Field(n) => doc.field(n).map_or_else(String::new, |field| {
                let name = field.name.clone().unwrap_or_else(|| "unnamed".into());
                format!("{:?} field {name}", field.kind).to_lowercase()
            }),
        });
    }
    if let Some(raw) = tab.raw.as_ref() {
        if raw.status >= 400 {
            let reason = status_reason(raw.status);
            parts.push(format!("{} {reason}", raw.status));
        }
        if raw.truncated {
            parts.push(t!("truncated at 10 MB"));
        }
    }
    if let Some(doc) = tab.doc.as_ref() {
        parts.push(t!(
            "line {line}/{total}",
            line = tab.scroll + 1,
            total = doc.lines.len().max(1)
        ));
    }
    parts.retain(|part| !part.is_empty());
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// The reason phrase of an HTTP status, or `HTTP <code>` when it has none.
fn status_reason(status: u16) -> String {
    ureq::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|code| code.canonical_reason().map(str::to_string))
        .unwrap_or_else(|| format!("HTTP {status}"))
}
