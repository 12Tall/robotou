//! Split terminal groups retain stable session IDs across tab renames and exits.
//! Rectangles are relative to the body (the sub-tab strip is outside the group).
use super::*;
use ratatui::style::Color;

enum Tree {
    Leaf(u64),
    Branch {
        key: u64,
        right: bool,
        percent: u16,
        children: Box<[Tree; 2]>,
    },
}
#[derive(Default)]
pub(super) struct Groups {
    roots: Vec<Tree>,
    cells: Vec<(u64, Rect)>,
    dividers: Vec<(u64, Rect, Rect, bool)>,
    drag: Option<u64>,
    pressed: Option<u64>,
    background: Vec<(u64, Rect)>,
}

impl Tree {
    fn contains(&self, id: u64) -> bool {
        match self {
            Self::Leaf(n) => *n == id,
            Self::Branch { children, .. } => children.iter().any(|t| t.contains(id)),
        }
    }
    fn split(&mut self, old: u64, new: u64, right: bool) -> bool {
        match self {
            Self::Leaf(id) if *id == old => {
                *self = Self::Branch {
                    key: new,
                    right,
                    percent: 50,
                    children: Box::new([Self::Leaf(old), Self::Leaf(new)]),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Branch { children, .. } => children.iter_mut().any(|t| t.split(old, new, right)),
        }
    }
    fn retain(&mut self, sessions: &[TermSession]) -> bool {
        match self {
            Self::Leaf(id) => sessions.iter().any(|s| s.tab_id == *id),
            Self::Branch { children, .. } => {
                let a = children[0].retain(sessions);
                let b = children[1].retain(sessions);
                if a != b {
                    *self = mem::replace(&mut children[usize::from(b)], Self::Leaf(0));
                }
                a || b
            }
        }
    }
    fn resize(&mut self, id: u64, ratio: u16) -> bool {
        if let Self::Branch {
            key,
            percent,
            children,
            ..
        } = self
        {
            if *key == id {
                *percent = ratio;
                return true;
            }
            return children.iter_mut().any(|t| t.resize(id, ratio));
        }
        false
    }
    fn place(
        &self,
        area: Rect,
        cells: &mut Vec<(u64, Rect)>,
        lines: &mut Vec<(u64, Rect, Rect, bool)>,
    ) -> bool {
        match self {
            Self::Leaf(id) => {
                cells.push((*id, area));
                true
            }
            Self::Branch {
                key,
                right,
                percent,
                children,
            } => {
                let (len, min) = if *right {
                    (area.width, 8)
                } else {
                    (area.height, 2)
                };
                if len < 2 * min + 1 {
                    return false;
                }
                let cut = ((u32::from(len - 1) * u32::from(*percent) / 100) as u16)
                    .clamp(min, len - 1 - min);
                let (mut a, mut b, mut line) = (area, area, area);
                if *right {
                    a.width = cut;
                    line.x = a.right();
                    line.width = 1;
                    b.x = line.right();
                    b.width = area.right() - b.x;
                } else {
                    a.height = cut;
                    line.y = a.bottom();
                    line.height = 1;
                    b.y = line.bottom();
                    b.height = area.bottom() - b.y;
                }
                lines.push((*key, line, area, *right));
                children[0].place(a, cells, lines) && children[1].place(b, cells, lines)
            }
        }
    }
}

impl Groups {
    pub(super) fn layout(
        &mut self,
        (rows, cols): Size,
        active: Option<u64>,
        sessions: &[TermSession],
    ) {
        self.cells.clear();
        self.dividers.clear();
        self.roots
            .retain_mut(|t| t.retain(sessions) && matches!(t, Tree::Branch { .. }));
        self.background.clear();
        let mut hidden_lines = Vec::new();
        for root in &self.roots {
            if !active.is_some_and(|id| root.contains(id)) {
                let before = self.background.len();
                if !root.place(
                    Rect::new(0, 0, cols, rows),
                    &mut self.background,
                    &mut hidden_lines,
                ) {
                    self.background.truncate(before);
                }
                continue;
            }
            if !root.place(
                Rect::new(0, 0, cols, rows),
                &mut self.cells,
                &mut self.dividers,
            ) {
                // Temporarily maximize the active session without losing its group.
                self.cells.clear();
                self.dividers.clear();
            }
        }
        if self.pressed != active || self.dividers.is_empty() {
            self.pressed = None;
        }
        if self.dividers.is_empty() {
            self.drag = None;
        }
    }
    pub(super) fn size(&self, id: u64, default: Size) -> Size {
        self.cells
            .iter()
            .chain(&self.background)
            .find(|(n, _)| *n == id)
            .map_or(default, |(_, r)| (r.height, r.width))
    }
}

impl TerminalPane {
    pub fn active_session_id(&self) -> Option<u64> {
        self.sessions.get(self.active).map(|s| s.tab_id)
    }
    pub fn split_from(&mut self, old: u64, right: bool) {
        let Some(new) = self.active_session_id() else {
            return;
        };
        if old == new
            || !self.sessions.iter().any(|s| s.tab_id == old)
            || self.splits.roots.iter().any(|t| t.contains(new))
        {
            return;
        }
        if !self
            .splits
            .roots
            .iter_mut()
            .any(|t| t.split(old, new, right))
        {
            let mut t = Tree::Leaf(old);
            t.split(old, new, right);
            self.splits.roots.push(t);
        }
    }
    pub(super) fn draw_splits(&mut self, body: Rect, buf: &mut Buffer) -> Rect {
        let mut shown = body;
        for (_, line, _, right) in &self.splits.dividers {
            for y in line.y..line.bottom() {
                for x in line.x..line.right() {
                    buf[(body.x + x, body.y + y)]
                        .set_symbol(if *right { "│" } else { "─" })
                        .set_fg(Color::DarkGray);
                }
            }
        }
        for &(id, mut rect) in &self.splits.cells {
            rect.x += body.x;
            rect.y += body.y;
            if Some(id) == self.active_session_id() {
                shown = rect;
                continue;
            }
            if let Some(s) = self.sessions.iter_mut().find(|s| s.tab_id == id) {
                let graphics = s.graphics_snapshot();
                s.screen_with(|screen| {
                    view::draw_screen(rect, buf, screen, false, None);
                    graphics.draw(rect, screen);
                });
                s.unread = false;
            }
        }
        shown
    }
    pub(super) fn split_mouse(&mut self, mut ev: MouseEvent, double: bool) -> Option<MouseEvent> {
        if self.splits.cells.is_empty() {
            return Some(ev);
        }
        let (x, y) = (ev.column, ev.row.saturating_sub(1));
        let down = ev.kind == MouseEventKind::Down(MouseButton::Left);
        if down {
            self.splits.drag = None;
            self.splits.pressed = None;
        }
        if ev.row > 0 && down {
            self.splits.drag = self
                .splits
                .dividers
                .iter()
                .find(|(_, line, _, _)| line.contains((x, y).into()))
                .map(|d| d.0);
        }
        if let Some(id) = self.splits.drag {
            if matches!(ev.kind, MouseEventKind::Up(_)) {
                self.splits.drag = None;
                return None;
            }
            if let Some((_, _, r, right)) = self.splits.dividers.iter().find(|d| d.0 == id) {
                let (pos, len) = if *right {
                    (x.saturating_sub(r.x), r.width)
                } else {
                    (y.saturating_sub(r.y), r.height)
                };
                let ratio = if double && down {
                    50
                } else if down {
                    return None;
                } else {
                    (u32::from(pos) * 100 / u32::from(len - 1)).clamp(1, 99) as u16
                };
                let _ = self.splits.roots.iter_mut().any(|t| t.resize(id, ratio));
            }
            return None;
        }
        let capture = match ev.kind {
            MouseEventKind::Up(_) => self.splits.pressed.take(),
            MouseEventKind::Drag(_) => self.splits.pressed,
            _ => None,
        };
        if ev.row == 0 && capture.is_none() {
            return Some(ev);
        }
        let &(id, r) = self.splits.cells.iter().find(|(id, r)| {
            if let Some(n) = capture {
                *id == n
            } else if self.selecting {
                Some(*id) == self.active_session_id()
            } else {
                r.contains((x, y).into())
            }
        })?;
        if Some(id) != self.active_session_id() {
            if !matches!(
                ev.kind,
                MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                return None;
            }
            let index = self.sessions.iter().position(|s| s.tab_id == id)?;
            self.activate(index);
            self.size = (r.height, r.width);
        }
        if matches!(ev.kind, MouseEventKind::Down(_)) {
            self.splits.pressed = Some(id);
        }
        ev.column = x.saturating_sub(r.x).min(r.width - 1);
        ev.row = 1 + y.saturating_sub(r.y).min(r.height - 1);
        Some(ev)
    }
}
