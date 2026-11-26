//! Mouse handling. Coordinates arrive relative to the pane's inner area; the regions of the last
//! render are in screen cells, so the origin is added first.

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use robotou_core::tabstrip::Click;
use robotou_core::{Ctx, Handled};

use super::draw;
use super::{Focus, SqlPane};

/// Rows scrolled by one wheel notch.
const WHEEL: isize = 3;

fn inside(rect: ratatui::layout::Rect, x: u16, y: u16) -> bool {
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
                if let Some(grid) = p.consoles[p.active].active_grid_mut() {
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
    if inside(r.tree, x, y) {
        let index = p.tree_top + usize::from(y - r.tree.y);
        if index < p.tree_nodes().len() {
            p.tree_cursor = index;
            p.tree_activate(index, ctx);
        }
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
    if inside(r.grid, x, y) {
        p.focus = Focus::Grid;
        draw::place_grid_cursor(p, x, y);
        return;
    }
    if inside(r.log, x, y) {
        p.log_open = !p.log_open;
    }
}
