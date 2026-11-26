//! Drawing of the SQL pane: the tree, the console strip, the transaction toolbar, the query
//! editor with its gutter and highlighting, the result strip and grid, the prompt and the log,
//! and the popups.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Clear, Widget};
use robotou_core::tabstrip::{Strip, TabInfo};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::conn::State;
use super::console::Body;
use super::grid::Grid;
use super::highlight::Tok;
use super::tree::{self, Node};
use super::{Focus, Popup, Regions, SqlPane, LOG_LINES};
use crate::db::TxState;
use crate::value::Value;

/// Width of the connections tree when the pane is wide enough.
const TREE_WIDTH: u16 = 30;
/// Header rows of the grid: names and declared types.
const GRID_HEADER: u16 = 2;
/// Columns a tab takes in the editor's gutter for the statement mark and the line number.
const MARK_WIDTH: u16 = 2;
/// Cells of a tab character in the editor.
const TAB_CELLS: usize = 4;

/// Computes the rectangles of every part for `area`.
pub fn layout(p: &SqlPane, area: Rect) -> Regions {
    let tree_w = if area.width >= 60 {
        TREE_WIDTH
    } else {
        (area.width / 3).clamp(1, area.width.max(1))
    };
    let tree = Rect::new(area.x, area.y, tree_w, area.height);
    let right_x = area.x + tree_w + 1;
    let right_w = area.width.saturating_sub(tree_w + 1);
    let console = &p.consoles[p.active];
    let has_toolbar = p
        .conn_index(&console.conn)
        .is_some_and(|ci| p.conns[ci].tx.in_transaction);
    let has_prompt = console.prompt.is_some() || console.note.is_some();
    let log_h = if p.log_open { LOG_LINES as u16 } else { 1 };
    let fixed = u16::from(has_toolbar) + 2 + u16::from(has_prompt) + log_h;
    let body = area.height.saturating_sub(fixed);
    let editor_h = (body * 2 / 5).max(body.min(3));
    let grid_h = body - editor_h;
    let mut y = area.y;
    let mut row = |h: u16| {
        let rect = Rect::new(right_x, y, right_w, h);
        y += h;
        rect
    };
    let toolbar = has_toolbar.then(|| row(1));
    let console_strip = row(1);
    let editor = row(editor_h);
    let result_strip = row(1);
    let grid = row(grid_h);
    let prompt = has_prompt.then(|| row(1));
    let log = row(log_h);
    Regions {
        tree,
        console_strip,
        toolbar,
        editor,
        result_strip,
        grid,
        prompt,
        log,
        commit: (0, 0),
        rollback: (0, 0),
    }
}

/// Draws the pane into `area` and records where things are for the mouse.
pub fn render(p: &mut SqlPane, area: Rect, buf: &mut Buffer, focused: bool) {
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ").set_style(Style::default());
            }
        }
    }
    let mut regions = layout(p, area);
    if let Some(bar) = regions.toolbar {
        let (commit, rollback) = draw_toolbar(p, bar, buf);
        regions.commit = commit;
        regions.rollback = rollback;
    }
    p.regions = regions;
    let r = regions;
    draw_tree(p, r.tree, buf, focused && p.focus == Focus::Tree);
    for y in area.y..area.y + area.height {
        put(
            buf,
            r.tree.x + r.tree.width,
            y,
            area.x + area.width,
            "│",
            dim(),
        );
    }
    draw_console_strip(p, r.console_strip, buf);
    draw_editor(p, r.editor, buf, focused && p.focus == Focus::Editor);
    draw_result_strip(p, r.result_strip, buf);
    draw_grid(p, r.grid, buf, focused && p.focus == Focus::Grid);
    if let Some(row) = r.prompt {
        draw_prompt(p, row, buf);
    }
    draw_log(p, r.log, buf);
    draw_popup(p, area, buf);
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn selected_style() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// Writes `text` at (`x`, `y`), cut at `max_x`. Returns the column after the text.
fn put(buf: &mut Buffer, x: u16, y: u16, max_x: u16, text: &str, style: Style) -> u16 {
    if x >= max_x {
        return x;
    }
    let (next, _) = buf.set_stringn(x, y, text, usize::from(max_x - x), style);
    next
}

/// `text` cut to `width` cells, with `…` when it does not fit.
pub fn cut(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

fn digits(n: usize) -> u16 {
    n.max(1).to_string().len() as u16
}

fn gutter_width(lines: usize) -> u16 {
    digits(lines) + MARK_WIDTH + 1
}

/// Tabs of the console strip: `connection · console N`.
pub fn console_titles(p: &SqlPane) -> Vec<TabInfo<'static>> {
    p.consoles
        .iter()
        .enumerate()
        .map(|(i, c)| TabInfo {
            name: if c.conn.is_empty() {
                format!("console {}", i + 1)
            } else {
                format!("{} · console {}", c.conn, i + 1)
            },
            path: None,
            read_only: false,
            dirty: c.busy.is_some(),
        })
        .collect()
}

fn draw_console_strip(p: &SqlPane, area: Rect, buf: &mut Buffer) {
    if area.height == 0 {
        return;
    }
    let titles = console_titles(p);
    let strip = Strip::build(&titles, p.active);
    let width = usize::from(area.width);
    let offset = strip.reveal(width, 0, p.active);
    strip.paint(area, buf, offset);
}

fn draw_toolbar(p: &SqlPane, area: Rect, buf: &mut Buffer) -> ((u16, u16), (u16, u16)) {
    let tx: TxState = p
        .conn_index(&p.consoles[p.active].conn)
        .map(|ci| p.conns[ci].tx)
        .unwrap_or_default();
    let max = area.x + area.width;
    let mut x = put(
        buf,
        area.x + 1,
        area.y,
        max,
        "● ",
        Style::default().fg(Color::Yellow),
    );
    x = put(
        buf,
        x,
        area.y,
        max,
        &format!("{} changes · ", tx.rows),
        Style::default().add_modifier(Modifier::BOLD),
    );
    let commit_start = x;
    x = put(
        buf,
        x,
        area.y,
        max,
        " Commit (Ctrl+Alt+Enter) ",
        Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD),
    );
    let commit = (commit_start, x);
    x = put(buf, x + 1, area.y, max, " ", Style::default());
    let rollback_start = x;
    x = put(
        buf,
        x,
        area.y,
        max,
        " Rollback ",
        Style::default()
            .fg(Color::Black)
            .bg(Color::Red)
            .add_modifier(Modifier::BOLD),
    );
    let rollback = (rollback_start, x);
    (commit, rollback)
}

/// Node text as styled segments.
fn node_segments(p: &SqlPane, node: &Node) -> Vec<(String, Style)> {
    let active = p.consoles[p.active].conn.clone();
    match node {
        Node::Conn(ci) => {
            let conn = &p.conns[*ci];
            let arrow = if p.expanded.contains(&conn.entry.name) {
                "▾"
            } else {
                "▸"
            };
            let color = tree::color_of(conn.entry.color.as_deref()).unwrap_or(Color::DarkGray);
            let mut name = Style::default();
            if conn.entry.name == active {
                name = name.add_modifier(Modifier::BOLD);
            }
            let mut out = vec![
                (format!("{arrow} "), Style::default()),
                ("● ".to_string(), Style::default().fg(color)),
                (conn.entry.name.clone(), name),
            ];
            if conn.read_only() {
                out.push((" 🔒".to_string(), dim()));
            }
            out
        }
        Node::Table(ci, ti) => {
            let conn = &p.conns[*ci];
            let Some(table) = conn.schema.as_ref().and_then(|s| s.tables.get(*ti)) else {
                return vec![];
            };
            let open = p
                .open_tables
                .contains(&(conn.entry.name.clone(), table.name.clone()));
            let arrow = if open { "▾" } else { "▸" };
            let mut out = vec![
                (format!("  {arrow} "), Style::default()),
                (
                    table.name.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ];
            if table.kind == crate::schema::TableKind::View {
                out.push((" view".to_string(), dim()));
            } else if let Some(rows) = table.row_count {
                out.push((format!(" {rows}"), dim()));
            }
            out
        }
        Node::Column(ci, ti, k) => vec![(
            format!(
                "      {}",
                tree::column_text(&p.conns[*ci], *ti, *k).unwrap_or_default()
            ),
            Style::default(),
        )],
        Node::Index(ci, ti, k) => vec![(
            format!(
                "      {}",
                tree::index_text(&p.conns[*ci], *ti, *k).unwrap_or_default()
            ),
            Style::default().fg(Color::Yellow),
        )],
        Node::Note(ci, text) => {
            let style = match p.conns[*ci].state {
                State::Failed(_) => Style::default().fg(Color::Red),
                _ => dim(),
            };
            vec![(format!("  {text}"), style)]
        }
        Node::Add => vec![(
            "+ connection".to_string(),
            dim().add_modifier(Modifier::ITALIC),
        )],
    }
}

fn draw_tree(p: &mut SqlPane, area: Rect, buf: &mut Buffer, focused: bool) {
    let nodes = p.tree_nodes();
    let height = usize::from(area.height).max(1);
    let cursor = p.tree_cursor.min(nodes.len().saturating_sub(1));
    p.tree_cursor = cursor;
    if cursor < p.tree_top {
        p.tree_top = cursor;
    }
    if cursor >= p.tree_top + height {
        p.tree_top = cursor + 1 - height;
    }
    let max_x = area.x + area.width;
    for (row, index) in (p.tree_top..nodes.len()).take(height).enumerate() {
        let y = area.y + row as u16;
        let selected = focused && index == cursor;
        let mut x = area.x;
        for (text, style) in node_segments(p, &nodes[index]) {
            let style = if selected {
                style.patch(selected_style())
            } else {
                style
            };
            x = put(buf, x, y, max_x, &text, style);
        }
        if selected {
            for fill in x..max_x {
                if let Some(cell) = buf.cell_mut((fill, y)) {
                    cell.set_style(selected_style());
                }
            }
        }
    }
}

/// Highlight colour of a token kind.
fn token_style(kind: Tok) -> Style {
    match kind {
        Tok::Keyword => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        Tok::Str => Style::default().fg(Color::Green),
        Tok::Number => Style::default().fg(Color::Yellow),
        Tok::Comment => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
        Tok::Quoted => Style::default().fg(Color::LightBlue),
        Tok::Operator => Style::default().fg(Color::LightMagenta),
    }
}

fn draw_editor(p: &mut SqlPane, area: Rect, buf: &mut Buffer, focused: bool) {
    if area.height == 0 {
        return;
    }
    let ai = p.active;
    let console = &mut p.consoles[ai];
    let marked = console.marked_lines();
    let spans = console.analysis().spans.clone();
    let line_count = console.editor.line_count();
    let gutter = gutter_width(line_count);
    let text_w = area.width.saturating_sub(gutter);
    console
        .editor
        .ensure_visible(usize::from(area.height), usize::from(text_w.max(1)));
    let (top, left) = console.editor.scroll;
    let cursor = console.editor.cursor;
    let selection = console.editor.selection();
    let rope_text = console.editor.rope.to_string();
    let line_starts: Vec<usize> = {
        let mut starts = vec![0];
        for (i, c) in rope_text.chars().enumerate() {
            if c == '\n' {
                starts.push(i + 1);
            }
        }
        starts
    };
    let max_x = area.x + area.width;
    for row in 0..usize::from(area.height) {
        let line = top + row;
        if line >= line_count {
            break;
        }
        let y = area.y + row as u16;
        let number = format!(
            "{:>width$}",
            line + 1,
            width = usize::from(gutter - MARK_WIDTH - 1)
        );
        let mark = marked.is_some_and(|(a, b)| (a..=b).contains(&line));
        put(
            buf,
            area.x,
            y,
            max_x,
            if mark { "▌" } else { " " },
            Style::default().fg(Color::Cyan),
        );
        put(buf, area.x + MARK_WIDTH, y, max_x, &number, dim());
        let start = line_starts.get(line).copied().unwrap_or(0);
        let chars: Vec<char> = console.editor.line_text(line).chars().collect();
        let mut kinds: Vec<Option<Tok>> = vec![None; chars.len()];
        for span in &spans {
            for i in span.range.clone() {
                if i >= start && i < start + chars.len() {
                    kinds[i - start] = Some(span.kind);
                }
            }
        }
        let mut x_cells = 0usize;
        for (i, ch) in chars.iter().enumerate() {
            let width = if *ch == '\t' {
                TAB_CELLS
            } else {
                UnicodeWidthChar::width(*ch).unwrap_or(1)
            };
            let cell = x_cells;
            x_cells += width;
            if cell < left {
                continue;
            }
            let screen_x = area.x + gutter + (cell - left) as u16;
            if screen_x >= max_x {
                break;
            }
            let mut style = kinds[i].map_or(Style::default(), token_style);
            if let Some((a, b)) = selection {
                let here = (line, i);
                if here >= a && here < b {
                    style = style.bg(Color::Blue);
                }
            }
            if focused && cursor == (line, i) {
                style = style.add_modifier(Modifier::REVERSED);
            }
            if *ch == '\t' {
                put(buf, screen_x, y, max_x, &" ".repeat(width), style);
            } else {
                put(buf, screen_x, y, max_x, &ch.to_string(), style);
            }
        }
        if focused && cursor == (line, chars.len()) {
            let screen_x = area.x + gutter + (x_cells.saturating_sub(left)) as u16;
            if screen_x < max_x {
                put(
                    buf,
                    screen_x,
                    y,
                    max_x,
                    " ",
                    Style::default().add_modifier(Modifier::REVERSED),
                );
            }
        }
    }
}

/// Moves the editor cursor to the cell under the screen position (`x`, `y`).
pub fn place_cursor(p: &mut SqlPane, x: u16, y: u16) {
    let area = p.regions.editor;
    let gutter = gutter_width(p.consoles[p.active].editor.line_count());
    let console = &mut p.consoles[p.active];
    let line = (console.editor.scroll.0 + usize::from(y.saturating_sub(area.y)))
        .min(console.editor.line_count().saturating_sub(1));
    let cells = usize::from(x.saturating_sub(area.x + gutter)) + console.editor.scroll.1;
    let col = console.editor.col_at_display(line, cells);
    console.editor.move_to((line, col), false);
}

/// Selects the grid cell under the screen position (`x`, `y`).
pub fn place_grid_cursor(p: &mut SqlPane, x: u16, y: u16) {
    let area = p.regions.grid;
    let Some(grid) = p.consoles[p.active].active_grid_mut() else {
        return;
    };
    if y < area.y + GRID_HEADER {
        return;
    }
    let row = grid.top + usize::from(y - area.y - GRID_HEADER);
    let rel = x.saturating_sub(area.x);
    let col = grid
        .col_spans(grid.left, usize::from(area.width))
        .into_iter()
        .find(|s| usize::from(rel) >= s.x && usize::from(rel) < s.x + s.width)
        .map(|s| s.index);
    if row < grid.rows.len() {
        grid.row = row;
    }
    if let Some(col) = col {
        grid.col = col;
    }
}

/// Titles of the result tabs of the active console, as shown in the strip.
pub fn result_titles(p: &SqlPane) -> Vec<String> {
    p.consoles[p.active]
        .results
        .iter()
        .map(|t| format!(" {} ", t.title))
        .collect()
}

/// The result tab under column `x` of the strip, given its chips.
pub fn result_tab_at(titles: &[String], x: u16) -> Option<usize> {
    let mut start = 0usize;
    for (i, title) in titles.iter().enumerate() {
        let end = start + UnicodeWidthStr::width(title.as_str());
        if usize::from(x) >= start && usize::from(x) < end {
            return Some(i);
        }
        start = end + 1;
    }
    None
}

fn draw_result_strip(p: &SqlPane, area: Rect, buf: &mut Buffer) {
    let console = &p.consoles[p.active];
    if console.results.is_empty() {
        put(
            buf,
            area.x,
            area.y,
            area.x + area.width,
            " no results yet · Ctrl+Enter runs the statement at the cursor",
            dim(),
        );
        return;
    }
    let max_x = area.x + area.width;
    let mut x = area.x;
    for (i, tab) in console.results.iter().enumerate() {
        let style = if i == console.active {
            selected_style()
        } else {
            Style::default()
        };
        x = put(buf, x, area.y, max_x, &format!(" {} ", tab.title), style);
        x = put(buf, x, area.y, max_x, " ", Style::default());
    }
}

fn draw_grid(p: &mut SqlPane, area: Rect, buf: &mut Buffer, focused: bool) {
    if area.height == 0 {
        return;
    }
    let ai = p.active;
    let console = &mut p.consoles[ai];
    let Some(tab) = console.active_tab_mut() else {
        return;
    };
    let max_x = area.x + area.width;
    match &mut tab.body {
        Body::Lines(lines) => {
            for (i, line) in lines.iter().enumerate().take(usize::from(area.height)) {
                let style = if line.error {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default()
                };
                put(buf, area.x, area.y + i as u16, max_x, &line.text, style);
            }
        }
        Body::Grid(grid) => draw_rows(grid, area, buf, focused, max_x),
    }
}

fn draw_rows(grid: &mut Grid, area: Rect, buf: &mut Buffer, focused: bool, max_x: u16) {
    let footer_y = area.y + area.height - 1;
    grid.view_rows = usize::from(area.height.saturating_sub(GRID_HEADER + 1)).max(1);
    grid.follow(usize::from(area.width));
    let spans = grid.col_spans(grid.left, usize::from(area.width));
    let header = Style::default().add_modifier(Modifier::BOLD);
    for span in &spans {
        let column = &grid.columns[span.index];
        let x = area.x + span.x as u16;
        put(
            buf,
            x,
            area.y,
            max_x,
            &cut(&column.name, span.width),
            header,
        );
        put(
            buf,
            x,
            area.y + 1,
            max_x,
            &cut(column.decl_type.as_deref().unwrap_or(""), span.width),
            dim(),
        );
        let sep_x = x + span.width as u16 + 1;
        if sep_x < max_x && span.index + 1 < grid.columns.len() {
            for y in area.y..footer_y {
                put(buf, sep_x, y, max_x, "│", dim());
            }
        }
    }
    let end = (grid.top + grid.view_rows).min(grid.rows.len());
    for row in grid.top..end {
        let y = area.y + GRID_HEADER + (row - grid.top) as u16;
        for span in &spans {
            let value = grid.cell(row, span.index);
            let text = match value {
                Some(Value::Null) => "NULL".to_string(),
                Some(v) => v.display(),
                None => String::new(),
            };
            let text = cut(&text, span.width);
            let right = matches!(value, Some(Value::Integer(_) | Value::Real(_)));
            let shown = if right {
                let pad = span
                    .width
                    .saturating_sub(UnicodeWidthStr::width(text.as_str()));
                format!("{}{text}", " ".repeat(pad))
            } else {
                text
            };
            let mut style = match value {
                Some(Value::Null) => dim().add_modifier(Modifier::ITALIC),
                _ => Style::default(),
            };
            if focused && row == grid.row && span.index == grid.col {
                style = style.add_modifier(Modifier::REVERSED);
            }
            put(buf, area.x + span.x as u16, y, max_x, &shown, style);
        }
    }
    let total = grid.rows.len();
    let mut footer = if total == 0 {
        "no rows".to_string()
    } else {
        format!("{total} rows · row {}", grid.row + 1)
    };
    if grid.truncated {
        footer.push_str(&format!(" · showing first {total} rows (more not fetched)"));
    } else if !grid.done {
        footer.push_str(" · more rows load when you scroll down");
    }
    put(
        buf,
        area.x,
        footer_y,
        max_x,
        &cut(&footer, usize::from(area.width)),
        dim(),
    );
}

fn draw_prompt(p: &SqlPane, area: Rect, buf: &mut Buffer) {
    let console = &p.consoles[p.active];
    let max_x = area.x + area.width;
    if let Some(prompt) = &console.prompt {
        let text = format!("{} — type yes: {}", prompt.message, prompt.typed);
        put(
            buf,
            area.x,
            area.y,
            max_x,
            &text,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
    } else if let Some(note) = &console.note {
        let style = if note.error {
            Style::default().fg(Color::Red)
        } else {
            dim()
        };
        put(buf, area.x, area.y, max_x, &note.text, style);
    }
}

fn log_line(entry: &super::LogEntry) -> String {
    format!(
        "{}  {:>5} ms  {:<14} {}",
        entry.time, entry.ms, entry.detail, entry.sql
    )
}

fn draw_log(p: &SqlPane, area: Rect, buf: &mut Buffer) {
    let max_x = area.x + area.width;
    let width = usize::from(area.width);
    if p.log_open {
        let take = usize::from(area.height);
        let start = p.log.len().saturating_sub(take);
        for (i, entry) in p.log[start..].iter().enumerate() {
            let style = if entry.error {
                Style::default().fg(Color::Red)
            } else {
                dim()
            };
            put(
                buf,
                area.x,
                area.y + i as u16,
                max_x,
                &cut(&log_line(entry), width),
                style,
            );
        }
        return;
    }
    let text = match p.log.last() {
        Some(entry) => format!("log ▸ {}", log_line(entry)),
        None => "log ▸ nothing run yet".to_string(),
    };
    let style = match p.log.last() {
        Some(entry) if entry.error => Style::default().fg(Color::Red),
        _ => dim(),
    };
    put(buf, area.x, area.y, max_x, &cut(&text, width), style);
}

/// Centred box for a popup.
fn popup_rect(area: Rect, wanted_h: u16) -> Rect {
    let width = area.width.saturating_sub(6).clamp(20, 90).min(area.width);
    let height = wanted_h.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn draw_popup(p: &SqlPane, area: Rect, buf: &mut Buffer) {
    let Some(popup) = &p.popup else {
        return;
    };
    match popup {
        Popup::History { query, selected } => {
            let matches = p.history_matches(query);
            let rect = popup_rect(area, area.height.saturating_sub(4).max(6));
            Clear.render(rect, buf);
            let block = Block::bordered().title(format!(
                " history · filter: {query}_ · Enter inserts · Esc closes "
            ));
            let inner = block.inner(rect);
            block.render(rect, buf);
            let shown = matches.len().min(usize::from(inner.height));
            let index = (*selected).min(matches.len().saturating_sub(1));
            let first = index.saturating_sub(shown.saturating_sub(1));
            for (row, sql) in matches.iter().skip(first).take(shown).enumerate() {
                let style = if first + row == index {
                    selected_style()
                } else {
                    Style::default()
                };
                let one_line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                put(
                    buf,
                    inner.x,
                    inner.y + row as u16,
                    inner.x + inner.width,
                    &cut(&one_line, usize::from(inner.width)),
                    style,
                );
            }
            if matches.is_empty() {
                put(
                    buf,
                    inner.x,
                    inner.y,
                    inner.x + inner.width,
                    "no statements match",
                    dim(),
                );
            }
        }
        Popup::Cell { title, text } => {
            let lines = text.lines().count().max(1) as u16 + 2;
            let rect = popup_rect(area, lines + 1);
            Clear.render(rect, buf);
            let block = Block::bordered().title(format!(" {title} · Esc closes "));
            let inner = block.inner(rect);
            block.render(rect, buf);
            for (row, line) in text.lines().enumerate().take(usize::from(inner.height)) {
                put(
                    buf,
                    inner.x,
                    inner.y + row as u16,
                    inner.x + inner.width,
                    &cut(line, usize::from(inner.width)),
                    Style::default(),
                );
            }
        }
    }
}
