//! Mouse handling. Row 0 is the page tab strip (and the `+` button), row 1 the address bar, and
//! the rest the page. Coordinates arrive relative to the pane's inner area.

use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use robotou_core::tabstrip::Click;
use robotou_core::{Ctx, Handled};

use super::{draw, BrowserPane};
use crate::layout::{Doc, SpanRef};

/// Columns of the `+` button at the right end of the tab strip.
pub(super) const PLUS_CELLS: u16 = 3;

/// Columns of the address row: the back, forward and reload buttons, then the URL.
pub(super) const ADDRESS_TEXT_COLUMN: u16 = 7;

/// Lines scrolled by one wheel notch.
const WHEEL_LINES: isize = 3;

pub(super) fn handle(p: &mut BrowserPane, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
    if p.active_tab().dropdown.is_open() {
        let action = p.active_tab_mut().dropdown.mouse(&ev);
        if matches!(action, robotou_core::suggest::Action::Ignored)
            && matches!(ev.kind, MouseEventKind::Down(_))
        {
            p.active_tab_mut().dropdown.close();
        }
        p.accept_choice(action);
        return Handled::Yes;
    }
    if p.address.is_some() {
        match p.address_suggestions.mouse(&ev) {
            robotou_core::suggest::Action::Accept(candidate) => {
                p.address = Some(super::page::LineEdit::with_text(&candidate.value));
                p.address_suggestions.close();
                return Handled::Yes;
            }
            robotou_core::suggest::Action::Consumed => return Handled::Yes,
            robotou_core::suggest::Action::Ignored => {}
        }
        if matches!(ev.kind, MouseEventKind::Down(_))
            && !(ev.row == 1 && ev.column >= ADDRESS_TEXT_COLUMN)
        {
            p.close_address();
        }
    }
    match ev.row {
        0 => strip_mouse(p, ev),
        1 => address_mouse(p, ev, ctx),
        row => page_mouse(p, ev, usize::from(row) - 2, ctx),
    }
    Handled::Yes
}

fn strip_mouse(p: &mut BrowserPane, ev: MouseEvent) {
    let width = p.strip_width;
    let column = usize::from(ev.column);
    let pressed = ev.kind == MouseEventKind::Down(MouseButton::Left);
    if column >= width {
        if pressed {
            let home = p.home_url();
            p.open_tab(home, false);
        }
        return;
    }
    let strip = draw::strip(p);
    let click = strip.click(width, p.strip_offset, column);
    match (ev.kind, click) {
        (MouseEventKind::ScrollUp, _) => p.step_tab(-1),
        (MouseEventKind::ScrollDown, _) => p.step_tab(1),
        (MouseEventKind::Down(MouseButton::Left), Some(Click::Back)) => {
            p.strip_offset = strip.scroll_offset(p.strip_offset, false);
        }
        (MouseEventKind::Down(MouseButton::Left), Some(Click::Forward)) => {
            p.strip_offset = strip.scroll_offset(p.strip_offset, true);
        }
        (MouseEventKind::Down(MouseButton::Left), Some(Click::Tab(i))) => p.switch_to(i),
        (MouseEventKind::Down(MouseButton::Left), Some(Click::Close(i)))
        | (MouseEventKind::Down(MouseButton::Middle), Some(Click::Tab(i) | Click::Close(i))) => {
            p.close_tab(i);
        }
        _ => {}
    }
}

fn address_mouse(p: &mut BrowserPane, ev: MouseEvent, ctx: &mut Ctx) {
    if ev.kind != MouseEventKind::Down(MouseButton::Left) {
        return;
    }
    match ev.column {
        1 => p.go(-1, ctx),
        3 => p.go(1, ctx),
        5 => p.reload(),
        column if column >= ADDRESS_TEXT_COLUMN => p.focus_address(),
        _ => {}
    }
}

fn page_mouse(p: &mut BrowserPane, ev: MouseEvent, row: usize, ctx: &mut Ctx) {
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
    match ev.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let step = if ev.kind == MouseEventKind::ScrollUp {
                -WHEEL_LINES
            } else {
                WHEEL_LINES
            };
            if shift {
                p.hscroll_by(step / WHEEL_LINES);
            } else {
                p.scroll_by(step);
            }
        }
        MouseEventKind::ScrollLeft => p.hscroll_by(-1),
        MouseEventKind::ScrollRight => p.hscroll_by(1),
        MouseEventKind::Down(MouseButton::Left) => {
            let Some(item) = item_at(p, row, ev.column) else {
                return;
            };
            p.activate(item, ctrl, ctx);
        }
        MouseEventKind::Down(MouseButton::Middle) => {
            let Some(item) = item_at(p, row, ev.column) else {
                return;
            };
            p.activate(item, true, ctx);
        }
        _ => {}
    }
}

/// The tooltip at `(column, row)` of the pane: where the link there goes, and that Ctrl+click
/// opens it in a new page tab; the address row's buttons say what they do.
pub(super) fn tooltip(p: &BrowserPane, column: u16, row: u16) -> Option<Vec<String>> {
    use robotou_core::t;
    match row {
        0 => None,
        1 => match column {
            1 => Some(vec![t!("Back")]),
            3 => Some(vec![t!("Forward")]),
            5 => Some(vec![t!("Reload")]),
            _ => None,
        },
        _ => match item_at(p, usize::from(row) - 2, column)? {
            SpanRef::Link(n) => {
                let doc = p.active_tab().doc.as_ref()?;
                let link = doc.links.iter().find(|l| l.n == n)?;
                Some(vec![
                    link.href.to_string(),
                    t!("Ctrl+click opens it in a new page tab"),
                ])
            }
            _ => None,
        },
    }
}

/// The link or field drawn under the cell `row` (within the page) and `column` (within the pane).
fn item_at(p: &BrowserPane, row: usize, column: u16) -> Option<SpanRef> {
    let tab = p.active_tab();
    let line = tab.scroll + row;
    let col = usize::from(column) + tab.hscroll;
    let doc: &Doc = tab.doc.as_ref()?;
    let hit = |segments: &[(usize, std::ops::Range<usize>)]| {
        segments
            .iter()
            .any(|(l, cols)| *l == line && cols.contains(&col))
    };
    if let Some(link) = doc.links.iter().find(|l| hit(&l.segments)) {
        return Some(SpanRef::Link(link.n));
    }
    doc.fields
        .iter()
        .find(|f| f.n != 0 && hit(&f.segments))
        .map(|f| SpanRef::Field(f.n))
}
