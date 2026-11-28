//! Drawing of the SQL pane: the tree, the console strip, the transaction toolbar, the query
//! editor with its gutter and highlighting, the result strip and grid, the prompt and the log,
//! and the popups.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Clear, Widget};
use robotou_core::tabstrip::{Strip, TabInfo};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::cells::CellState;
use super::complete::is_word;
use super::conn::State;
use super::console::Body;
use super::grid::Grid;
use super::highlight::{self, Tok};
use super::structure::DocKind;
use super::tree::{self, Node};
use super::{Action, Button, Focus, Popup, Regions, SqlPane, LOG_LINES};
use crate::db::TxState;
use crate::value::Value;

/// Width of the connections tree when the pane is wide enough.
const TREE_WIDTH: u16 = 30;
/// Header rows of the grid: names and declared types.
const GRID_HEADER: u16 = 2;
/// The structure button drawn before a table name in the tree; its column is
/// [`GEAR_COLUMN`] from the tree's left edge.
pub const GEAR: &str = "⚙";
/// Column of [`GEAR`] in the tree.
pub const GEAR_COLUMN: u16 = 4;
/// Columns a tab takes in the editor's gutter for the statement mark and the line number.
const MARK_WIDTH: u16 = 2;
/// Cells of a tab character in the editor.
const TAB_CELLS: usize = 4;
/// Candidates the completion popup shows at most.
const COMPLETE_ROWS: usize = 8;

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
    let has_filter = console.data.is_some();
    let log_h = if p.log_open { LOG_LINES as u16 } else { 1 };
    let fixed = u16::from(has_toolbar) + 2 + u16::from(has_filter) + u16::from(has_prompt) + log_h;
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
    let filter = has_filter.then(|| row(1));
    let grid = row(grid_h);
    let prompt = has_prompt.then(|| row(1));
    let log = row(log_h);
    Regions {
        tree,
        console_strip,
        toolbar,
        editor,
        result_strip,
        filter,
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
    p.buttons.clear();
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
    if let Some(bar) = r.filter {
        draw_filter_bar(p, bar, buf);
    }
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
            name: match &c.title {
                Some(title) => title.clone(),
                None if c.conn.is_empty() => format!("console {}", i + 1),
                None => format!("{} · console {}", c.conn, i + 1),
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
                (format!("{GEAR} "), dim()),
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
    // The name an error pointed at is underlined until the text changes.
    let underline = console
        .error_mark
        .as_ref()
        .filter(|(_, version)| *version == console.editor.version())
        .and_then(|(token, _)| word_range(&rope_text, token));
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
            if underline.as_ref().is_some_and(|r| r.contains(&(start + i))) {
                style = style.fg(Color::Red).add_modifier(Modifier::UNDERLINED);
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
    if focused {
        if let Some(c) = console.complete.as_ref() {
            let cursor_y = area.y + (cursor.0.saturating_sub(top)) as u16;
            let display = console.editor.display_col(cursor.0, cursor.1);
            let cursor_x = area.x + gutter + (display.saturating_sub(left)) as u16;
            draw_completion(c, area, cursor_x, cursor_y, buf);
        }
    }
}

/// Character range of the first whole-word occurrence of `token` in `text`.
fn word_range(text: &str, token: &str) -> Option<std::ops::Range<usize>> {
    let chars: Vec<char> = text.chars().collect();
    let needle: Vec<char> = token.chars().collect();
    if needle.is_empty() || needle.len() > chars.len() {
        return None;
    }
    (0..=chars.len() - needle.len()).find_map(|at| {
        let whole = chars[at..at + needle.len()] == needle[..]
            && (at == 0 || !is_word(chars[at - 1]))
            && chars.get(at + needle.len()).is_none_or(|c| !is_word(*c));
        whole.then(|| at..at + needle.len())
    })
}

/// The completion popup under the cursor: candidates with their detail, the highlighted one
/// marked. It opens below the cursor line, or above when the editor has no room below.
fn draw_completion(
    c: &super::complete::Completion,
    area: Rect,
    cursor_x: u16,
    cursor_y: u16,
    buf: &mut Buffer,
) {
    let rows = c.shown.len().min(COMPLETE_ROWS);
    if rows == 0 {
        return;
    }
    let texts: Vec<String> = c
        .shown
        .iter()
        .map(|&i| {
            let item = &c.items[i];
            format!("{}  {}", item.label, item.detail)
        })
        .collect();
    let width = texts
        .iter()
        .map(|t| UnicodeWidthStr::width(t.as_str()))
        .max()
        .unwrap_or(10)
        .clamp(12, 48) as u16
        + 2;
    let max_x = area.x + area.width;
    let x = cursor_x.min(max_x.saturating_sub(width));
    let below = cursor_y + 1;
    let fits_below = below + rows as u16 <= area.y + area.height;
    let y = if fits_below {
        below
    } else {
        cursor_y.saturating_sub(rows as u16)
    };
    let rect = Rect::new(x, y, width.min(area.width), rows as u16);
    Clear.render(rect, buf);
    let first = c.selected.saturating_sub(rows - 1);
    for (row, index) in (first..).take(rows).enumerate() {
        let Some(text) = texts.get(index) else {
            break;
        };
        let style = if index == c.selected {
            selected_style()
        } else {
            Style::default().bg(Color::Black)
        };
        for fill in rect.x..rect.x + rect.width {
            if let Some(cell) = buf.cell_mut((fill, rect.y + row as u16)) {
                cell.set_style(style);
            }
        }
        put(
            buf,
            rect.x + 1,
            rect.y + row as u16,
            rect.x + rect.width,
            &cut(text, usize::from(rect.width).saturating_sub(2)),
            style,
        );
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
    // The grid header says when its rows can be edited, and from which table.
    if let Some(Body::Grid(grid)) = console.results.get(console.active).map(|t| &t.body) {
        if let Some(target) = &grid.target {
            let label = format!(" ✎ {} ", target.table);
            let width = UnicodeWidthStr::width(label.as_str()) as u16;
            if width < area.width {
                put(
                    buf,
                    max_x - width,
                    area.y,
                    max_x,
                    &label,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
    }
}

/// The filter bar of a data view: the WHERE text being typed, then the paging and size buttons.
/// With a custom query it says so and offers the table view back.
fn draw_filter_bar(p: &mut SqlPane, area: Rect, buf: &mut Buffer) {
    let ai = p.active;
    let focused = p.focus == Focus::Filter;
    let custom = p.data_is_custom(ai);
    let max_x = area.x + area.width;
    let Some(view) = p.consoles[ai].data.as_ref() else {
        return;
    };
    let mut buttons = Vec::new();
    let mut x = area.x;
    if custom {
        x = put(
            buf,
            x,
            area.y,
            max_x,
            " custom query · filter off · ",
            dim(),
        );
        let start = x;
        x = put(buf, x, area.y, max_x, " ↺ table view ", selected_style());
        buttons.push(Button {
            rect: Rect::new(start, area.y, x - start, 1),
            action: Action::Restore,
        });
    } else {
        x = put(
            buf,
            x,
            area.y,
            max_x,
            " WHERE ",
            Style::default().add_modifier(Modifier::BOLD),
        );
        let shown = if view.draft.is_empty() && !focused {
            "(no filter)".to_string()
        } else if focused {
            format!("{}_", view.draft)
        } else {
            view.draft.clone()
        };
        let start = x;
        let field_style = if focused {
            Style::default().fg(Color::Black).bg(Color::Yellow)
        } else {
            Style::default()
        };
        x = put(buf, x, area.y, max_x, &shown, field_style);
        buttons.push(Button {
            rect: Rect::new(start, area.y, (x - start).max(12), 1),
            action: Action::Filter,
        });
        for (label, action) in [
            (" ◀ prev ".to_string(), Action::Prev),
            (" next ▶ ".to_string(), Action::Next),
            (format!(" rows {} ", view.size), Action::Size),
        ] {
            x = put(buf, x + 2, area.y, max_x, &label, dim());
            let width = UnicodeWidthStr::width(label.as_str()) as u16;
            buttons.push(Button {
                rect: Rect::new(x - width, area.y, width, 1),
                action,
            });
        }
    }
    p.buttons.extend(buttons);
}

fn draw_grid(p: &mut SqlPane, area: Rect, buf: &mut Buffer, focused: bool) {
    if area.height == 0 {
        return;
    }
    let ai = p.active;
    let sortable = p.consoles[ai].data.is_some() && !p.data_is_custom(ai);
    let sort = if sortable {
        p.consoles[ai].data.as_ref().and_then(|v| v.sort.clone())
    } else {
        None
    };
    let console = &mut p.consoles[ai];
    let active = console.active;
    let Some(tab) = console.results.get_mut(active) else {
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
        Body::Doc(doc) => {
            let end = (doc.top + usize::from(area.height)).min(doc.lines.len());
            for (row, line) in doc.lines[doc.top..end].iter().enumerate() {
                let y = area.y + row as u16;
                match line.kind {
                    DocKind::Heading => {
                        put(
                            buf,
                            area.x,
                            y,
                            max_x,
                            &line.text,
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        );
                    }
                    DocKind::Text => {
                        put(buf, area.x, y, max_x, &line.text, Style::default());
                    }
                    DocKind::Muted => {
                        put(buf, area.x, y, max_x, &line.text, dim());
                    }
                    DocKind::Sql => {
                        let styles = sql_styles(&line.text);
                        for (i, ch) in line.text.chars().enumerate() {
                            let x = area.x + i as u16;
                            if x >= max_x {
                                break;
                            }
                            let style = styles.get(i).copied().unwrap_or_default();
                            put(buf, x, y, max_x, &ch.to_string(), style);
                        }
                    }
                }
            }
        }
        Body::Grid(grid) => draw_rows(
            grid,
            area,
            buf,
            focused,
            max_x,
            sortable.then_some(sort),
            &mut p.buttons,
        ),
    }
}

/// The style of each character of one line of SQL, from the highlighter.
fn sql_styles(text: &str) -> Vec<Style> {
    let mut styles = vec![Style::default(); text.chars().count()];
    for span in highlight::tokenize(text) {
        for i in span.range.clone() {
            if let Some(style) = styles.get_mut(i) {
                *style = token_style(span.kind);
            }
        }
    }
    styles
}

fn draw_rows(
    grid: &mut Grid,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
    max_x: u16,
    sortable: Option<Option<(String, bool)>>,
    buttons: &mut Vec<Button>,
) {
    let footer_y = area.y + area.height - 1;
    grid.view_rows = usize::from(area.height.saturating_sub(GRID_HEADER + 1)).max(1);
    grid.follow(usize::from(area.width));
    let spans = grid.col_spans(grid.left, usize::from(area.width));
    let header = Style::default().add_modifier(Modifier::BOLD);
    for span in &spans {
        let column = &grid.columns[span.index];
        let x = area.x + span.x as u16;
        let mark = match &sortable {
            Some(Some((name, ascending))) if *name == column.name => {
                if *ascending {
                    " ▲"
                } else {
                    " ▼"
                }
            }
            _ => "",
        };
        let name_style = if grid.on_header && span.index == grid.col {
            header.add_modifier(Modifier::REVERSED)
        } else {
            header
        };
        put(
            buf,
            x,
            area.y,
            max_x,
            &cut(&format!("{}{mark}", column.name), span.width),
            name_style,
        );
        if sortable.is_some() {
            buttons.push(Button {
                rect: Rect::new(x, area.y, span.width as u16, 1),
                action: Action::Sort(span.index),
            });
        }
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
    let editing = grid.cell_edit.clone();
    let end = (grid.top + grid.view_rows).min(grid.row_count());
    for row in grid.top..end {
        let y = area.y + GRID_HEADER + (row - grid.top) as u16;
        for span in &spans {
            let state = grid.cell_state(row, span.index);
            let is_edit = editing
                .as_ref()
                .is_some_and(|e| e.row == row && e.col == span.index);
            let x = area.x + span.x as u16;
            if is_edit {
                let edit = editing.as_ref().expect("checked");
                let text = cut(&edit.text, span.width);
                let style = Style::default().fg(Color::White).bg(Color::Blue);
                put(
                    buf,
                    x,
                    y,
                    max_x,
                    &format!("{text:<width$}", width = span.width),
                    style,
                );
                let before: String = edit.text.chars().take(edit.cursor).collect();
                let cursor_x = x + UnicodeWidthStr::width(before.as_str()) as u16;
                if cursor_x < max_x {
                    if let Some(cell) = buf.cell_mut((cursor_x, y)) {
                        cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                    }
                }
                continue;
            }
            let shown = grid.shown_text(row, span.index);
            let value = grid.cell_value(row, span.index);
            let text = cut(&shown, span.width);
            let right = matches!(value, Some(Value::Integer(_) | Value::Real(_)));
            let text = if right {
                let pad = span
                    .width
                    .saturating_sub(UnicodeWidthStr::width(text.as_str()));
                format!("{}{text}", " ".repeat(pad))
            } else {
                text
            };
            let mut style = match state {
                CellState::Changed => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                CellState::Deleted => dim().add_modifier(Modifier::CROSSED_OUT),
                CellState::Added => Style::default().fg(Color::Green),
                CellState::Plain => Style::default(),
            };
            if matches!(value, Some(Value::Null)) && state == CellState::Plain {
                style = dim().add_modifier(Modifier::ITALIC);
            }
            if row >= grid.rows.len() && grid.cell_value(row, span.index).is_none() {
                style = dim();
            }
            if focused && row == grid.row && span.index == grid.col && !grid.on_header {
                style = style.add_modifier(Modifier::REVERSED);
            }
            put(buf, x, y, max_x, &text, style);
        }
    }
    let total = grid.row_count();
    let mut footer = if total == 0 {
        "no rows".to_string()
    } else {
        format!("{total} rows · row {}", grid.row + 1)
    };
    if grid.has_pending() {
        let changes = grid.edits.change_count() + grid.added.len();
        footer.push_str(&format!(" · {changes} pending · Ctrl+S saves"));
    }
    if grid.truncated {
        footer.push_str(&format!(
            " · showing first {} rows (more not fetched)",
            grid.rows.len()
        ));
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
        Popup::Save {
            statements,
            table,
            scroll,
            ..
        } => {
            let rect = popup_rect(area, area.height.saturating_sub(4).max(6));
            Clear.render(rect, buf);
            let title = format!(
                " save {table} · {} statements · Enter runs in the transaction · Esc cancels ",
                statements.len()
            );
            let block = Block::bordered().title(title);
            let inner = block.inner(rect);
            block.render(rect, buf);
            let first = (*scroll).min(statements.len().saturating_sub(1));
            for (row, sql) in statements
                .iter()
                .skip(first)
                .take(usize::from(inner.height))
                .enumerate()
            {
                let one_line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                put(
                    buf,
                    inner.x,
                    inner.y + row as u16,
                    inner.x + inner.width,
                    &cut(&one_line, usize::from(inner.width)),
                    Style::default().fg(Color::Yellow),
                );
            }
        }
    }
}
