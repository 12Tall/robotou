//! Mouse handling. Coordinates arrive relative to the pane's inner area; the regions of the last
//! render are in screen cells, so the origin is added first.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use robotou_core::tabstrip::Click;
use robotou_core::{Ctx, Handled};

use super::draw;
use super::tree::Node;
use super::{Action, Focus, SqlPane};

/// Rows scrolled by one wheel notch.
const WHEEL: isize = 3;
/// Two clicks on the same tree row this close together open the table's data view.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

fn inside(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

/// Handles one mouse event.
pub fn handle(p: &mut SqlPane, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
    let x = ev.column + p.origin.0;
    let y = ev.row + p.origin.1;
    let r = p.regions;
    let pressed = ev.kind == MouseEventKind::Down(MouseButton::Left);
    if p.popup.is_some() {
        if pressed {
            p.popup = None;
        }
        return Handled::Yes;
    }
    match ev.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let step = if ev.kind == MouseEventKind::ScrollUp {
                -WHEEL
            } else {
                WHEEL
            };
            if inside(r.grid, x, y) {
                let console = &mut p.consoles[p.active];
                if let Some(doc) = console.active_doc_mut() {
                    let last = doc.lines.len().saturating_sub(1) as isize;
                    doc.top = (doc.top as isize + step).clamp(0, last) as usize;
                } else if let Some(grid) = console.active_grid_mut() {
                    grid.step(step, 0);
                }
                p.maybe_fetch();
            } else if inside(r.tree, x, y) {
                let max = p.tree_nodes().len().saturating_sub(1) as isize;
                p.tree_cursor = (p.tree_cursor as isize + step / WHEEL).clamp(0, max) as usize;
            }
            Handled::Yes
        }
        MouseEventKind::Down(MouseButton::Left) => {
            click(p, x, y, ctx);
            Handled::Yes
        }
        _ => Handled::No,
    }
}

fn click(p: &mut SqlPane, x: u16, y: u16, ctx: &mut Ctx) {
    let r = p.regions;
    if let Some(action) = p
        .buttons
        .iter()
        .find(|b| inside(b.rect, x, y))
        .map(|b| b.action)
    {
        button(p, action, ctx);
        return;
    }
    if inside(r.tree, x, y) {
        tree_click(p, x, y, ctx);
        return;
    }
    if inside(r.console_strip, x, y) {
        let titles = draw::console_titles(p);
        let strip = robotou_core::tabstrip::Strip::build(&titles, p.active);
        let column = usize::from(x - r.console_strip.x);
        match strip.click(usize::from(r.console_strip.width), 0, column) {
            Some(Click::Tab(index)) => p.select_console(index),
            Some(Click::Close(index)) => {
                p.select_console(index);
                p.command("sql.close_console", &[], ctx);
            }
            _ => {}
        }
        return;
    }
    if let Some(toolbar) = r.toolbar {
        if y == toolbar.y {
            if x >= r.commit.0 && x < r.commit.1 {
                p.command("sql.commit", &[], ctx);
            } else if x >= r.rollback.0 && x < r.rollback.1 {
                p.command("sql.rollback", &[], ctx);
            }
            return;
        }
    }
    if inside(r.editor, x, y) {
        p.focus = Focus::Editor;
        p.consoles[p.active].complete = None;
        draw::place_cursor(p, x, y);
        return;
    }
    if inside(r.result_strip, x, y) {
        let titles = draw::result_titles(p);
        if let Some(index) = draw::result_tab_at(&titles, x - r.result_strip.x) {
            p.consoles[p.active].show(index);
        }
        return;
    }
    if r.filter.is_some_and(|bar| inside(bar, x, y)) {
        if p.consoles[p.active].data.is_some() && !p.data_is_custom(p.active) {
            p.focus = Focus::Filter;
        }
        return;
    }
    if inside(r.grid, x, y) {
        // A cell being typed in is applied first; if that fails, the click does nothing.
        if p.editing() {
            let ai = p.active;
            let applied = p.consoles[ai]
                .active_grid_mut()
                .is_some_and(|g| g.commit_edit().is_ok());
            if !applied {
                return;
            }
        }
        p.focus = Focus::Grid;
        draw::place_grid_cursor(p, x, y);
        if let Some(grid) = p.consoles[p.active].active_grid_mut() {
            grid.on_header = false;
        }
        return;
    }
    if inside(r.log, x, y) {
        p.log_open = !p.log_open;
    }
}

/// A click in the tree: the structure button of a table opens its structure, a double click
/// opens its data view, a single click acts as the Enter key does for that row.
fn tree_click(p: &mut SqlPane, x: u16, y: u16, ctx: &mut Ctx) {
    let r = p.regions;
    let index = p.tree_top + usize::from(y - r.tree.y);
    let nodes = p.tree_nodes();
    let Some(node) = nodes.get(index).cloned() else {
        return;
    };
    p.tree_cursor = index;
    let rel = x - r.tree.x;
    let is_table = matches!(node, Node::Table(..));
    if is_table && (rel == draw::GEAR_COLUMN || rel == draw::GEAR_COLUMN + 1) {
        p.tree_open_table(index, true, ctx);
        return;
    }
    let double = p
        .last_click
        .is_some_and(|(row, at)| row == index && at.elapsed() < DOUBLE_CLICK);
    p.last_click = Some((index, Instant::now()));
    if is_table && double {
        p.last_click = None;
        p.tree_open_table(index, false, ctx);
        return;
    }
    p.tree_activate(index, ctx);
}

/// A clickable button of a data view or a header cell.
fn button(p: &mut SqlPane, action: Action, ctx: &mut Ctx) {
    let ai = p.active;
    match action {
        Action::Prev => p.data_page(ai, false, ctx),
        Action::Next => p.data_page(ai, true, ctx),
        Action::Size => p.data_cycle_size(ai, ctx),
        Action::Restore => {
            if let Some(view) = p.consoles[ai].data.as_mut() {
                view.refresh();
            }
            p.data_run(ai, ctx);
        }
        Action::Filter => p.focus = Focus::Filter,
        Action::Sort(col) => p.data_sort(ai, col, ctx),
    }
}
