//! The debug pane: the session's state, the stack of the paused thread, the variables of the
//! selected frame, the program's output and the breakpoints. The app owns the session and sends
//! a snapshot ([`DebugView`]) whenever it changes; Enter on a row asks the app to act.

use std::path::Path;
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_core::i18n::tr;
use robotou_core::{Ctx, DebugView, Handled, Pane, PaneEvent, PaneKind};

use super::list::{
    display_path, enter, render_tree_rows, row_tip, set_first, ListCursor, ListMouse,
};

/// Output lines shown at the bottom of the pane.
const OUTPUT_SHOWN: usize = 12;

/// What Enter does on a row.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    /// Show this frame's variables and its place.
    Frame(usize),
    /// Expand or collapse a variable (or fetch an expensive scope: row 0 of an empty scope).
    Toggle(usize, usize),
    /// Open a file at a 1-based line.
    Open(std::path::PathBuf, usize),
}

/// The debug pane.
#[derive(Default)]
pub struct DebugPane {
    root: Option<std::path::PathBuf>,
    view: Arc<DebugView>,
    cursor: ListCursor,
    content: robotou_core::scrollbar::ScrollContent,
}

impl DebugPane {
    pub fn from_state(state: &serde_json::Value) -> Self {
        DebugPane {
            root: super::list::root_from_state(state),
            ..Self::default()
        }
    }

    fn place(&self, path: &Path, line: usize) -> String {
        let name = display_path(path, self.root.as_deref());
        format!("{name}:{line}")
    }

    /// Each row carries its Enter action and explicit nesting level.
    fn rows(&self) -> Vec<(Line<'static>, Option<Action>, usize)> {
        let view = &self.view;
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(Color::DarkGray);
        let mut rows = vec![(Line::styled(view.status.clone(), bold), None, 0)];
        if !view.active && view.frames.is_empty() {
            rows.push((
                Line::styled(
                    tr("F9 sets a breakpoint on the cursor line; debug <program> [args] starts."),
                    dim,
                ),
                None,
                0,
            ));
        }
        if view.paused {
            rows.push((Line::styled(tr("Stack"), bold), None, 0));
            for (i, frame) in view.frames.iter().enumerate() {
                let mark = if i == view.selected_frame {
                    "▸ "
                } else {
                    "  "
                };
                let place = frame
                    .place
                    .as_ref()
                    .map(|(p, l)| self.place(p, *l))
                    .unwrap_or_else(|| format!("({})", tr("no source")));
                let line = Line::from(vec![
                    Span::raw(format!("{mark}{} ", frame.name)),
                    Span::styled(place, dim),
                ]);
                rows.push((line, Some(Action::Frame(i)), 1));
            }
            for (s, scope) in view.scopes.iter().enumerate() {
                rows.push((Line::styled(scope.name.clone(), bold), None, 0));
                if scope.rows.is_empty() {
                    let (text, action) = if scope.expensive {
                        (
                            format!("  ({})", tr("Enter to load")),
                            Some(Action::Toggle(s, 0)),
                        )
                    } else {
                        (format!("  ({})", tr("none")), None)
                    };
                    rows.push((Line::styled(text, dim), action, 1));
                }
                for (r, var) in scope.rows.iter().enumerate() {
                    let indent = "  ".repeat(var.depth + 1);
                    let fold = match (var.expandable, var.expanded) {
                        (true, true) => "▾ ",
                        (true, false) => "▸ ",
                        _ => "  ",
                    };
                    let mut spans = vec![Span::raw(format!("{indent}{fold}{}", var.name))];
                    if let Some(t) = &var.type_name {
                        spans.push(Span::styled(format!(": {t}"), dim));
                    }
                    spans.push(Span::raw(format!(" = {}", var.value)));
                    let action = var.expandable.then_some(Action::Toggle(s, r));
                    rows.push((Line::from(spans), action, var.depth + 1));
                }
            }
        }
        if !view.breakpoints.is_empty() {
            rows.push((Line::styled(tr("Breakpoints"), bold), None, 0));
            for (path, line, verified) in &view.breakpoints {
                let glyph = if *verified { "● " } else { "○ " };
                let text = Line::from(vec![
                    Span::styled(format!("  {glyph}"), Style::default().fg(Color::Red)),
                    Span::raw(self.place(path, *line)),
                ]);
                rows.push((text, Some(Action::Open(path.clone(), *line)), 1));
            }
        }
        if !view.output.is_empty() {
            rows.push((Line::styled(tr("Output"), bold), None, 0));
            let skip = view.output.len().saturating_sub(OUTPUT_SHOWN);
            for line in &view.output[skip..] {
                rows.push((Line::raw(format!("  {line}")), None, 1));
            }
        }
        rows
    }

    /// Indexes (into [`DebugPane::rows`]) of the rows Enter does something on.
    fn actionable(rows: &[(Line<'static>, Option<Action>, usize)]) -> Vec<usize> {
        rows.iter()
            .enumerate()
            .filter(|(_, (_, a, _))| a.is_some())
            .map(|(i, _)| i)
            .collect()
    }
}

impl Pane for DebugPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        let (active, paused) = (self.view.active, self.view.paused && !self.view.waiting);
        vec![
            Tool::new("▶", "debug.continue", "Continue").enabled(paused),
            Tool::new("↷", "debug.step_over", "Step over").enabled(paused),
            Tool::new("↓", "debug.step_in", "Step into").enabled(paused),
            Tool::new("↑", "debug.step_out", "Step out").enabled(paused),
            Tool::new("■", "debug.stop", "Stop debugging").enabled(active),
        ]
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Debug
    }

    fn title(&self) -> String {
        "Debug".into()
    }

    fn status(&self) -> Option<String> {
        Some(self.view.status.clone())
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "root": self.root.as_ref().map(|r| r.to_string_lossy().into_owned()) })
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Debug {
            return;
        }
        let rows = Self::actionable(&self.rows());
        set_first(&mut self.cursor, first, &rows);
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let rows = self.rows();
        let actionable = Self::actionable(&rows);
        let total = rows.len();
        let (lines, depths): (Vec<_>, Vec<_>) = rows.into_iter().map(|(l, _, d)| (l, d)).unzip();
        let position =
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        render_tree_rows(content, screen, lines, &actionable, &mut self.cursor, |i| {
            depths[i]
        });
        if let Some(region) = robotou_core::scrollbar::draw(
            area,
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top),
            robotou_core::ScrollbarPart::Debug,
            self.content.get(),
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
    }

    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        let lines: Vec<Line> = self.rows().into_iter().map(|(l, _, _)| l).collect();
        row_tip(&lines, &self.cursor, row)
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        let rows = self.rows();
        let actionable = Self::actionable(&rows);
        if self.cursor.handle_key(&key, actionable.len()) {
            return Handled::Yes;
        }
        if key.code != KeyCode::Enter {
            return Handled::No;
        }
        let Some(action) = actionable
            .get(self.cursor.selected)
            .and_then(|&i| rows[i].1.clone())
        else {
            return Handled::Yes;
        };
        match action {
            Action::Frame(i) => ctx.run("debug.frame", vec![i.to_string()]),
            Action::Toggle(s, r) => ctx.run("debug.toggle_var", vec![s.to_string(), r.to_string()]),
            Action::Open(path, line) => ctx.run(
                "lsp.jump",
                vec![
                    path.to_string_lossy().into_owned(),
                    line.saturating_sub(1).to_string(),
                    "0".into(),
                ],
            ),
        }
        Handled::Yes
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let rows = Self::actionable(&self.rows());
        if matches!(
            ev.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            let delta = if ev.kind == MouseEventKind::ScrollUp {
                -3
            } else {
                3
            };
            let top = self.cursor.top.saturating_add_signed(delta);
            set_first(&mut self.cursor, top, &rows);
            return Handled::Yes;
        }
        match self.cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::Debug(view) = ev {
            self.view = Arc::clone(view);
            self.content.changed();
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("Enter", "open"),
            ("F5", "continue"),
            ("F10", "over"),
            ("F11", "into"),
            ("⇧F5", "stop"),
        ]
        .into_iter()
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panes::list::click_at;

    fn runs(ctx: &mut Ctx) -> Vec<(String, Vec<String>)> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|r| match r {
                robotou_core::Request::Run { command, args } => Some((command.to_string(), args)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn clicks_pick_the_rows_enter_acts_on() {
        let mut pane = DebugPane::from_state(&serde_json::Value::Null);
        let view = DebugView {
            status: "paused".into(),
            breakpoints: vec![("/p/a.rs".into(), 3, true), ("/p/b.rs".into(), 9, false)],
            ..DebugView::default()
        };
        pane.handle_event(&PaneEvent::Debug(Arc::new(view)), &mut Ctx::new());
        let rows = pane.rows();
        let actionable = DebugPane::actionable(&rows);
        assert_eq!(actionable.len(), 2);
        let mut ctx = Ctx::new();
        let header = (0..actionable[0]).last().unwrap() as u16;
        assert_eq!(pane.handle_mouse(click_at(header), &mut ctx), Handled::No);
        ctx.set_double_click(true);
        pane.handle_mouse(click_at(actionable[1] as u16), &mut ctx);
        assert_eq!(pane.cursor.selected, 1);
        assert_eq!(
            runs(&mut ctx),
            [(
                "lsp.jump".into(),
                vec!["/p/b.rs".into(), "8".into(), "0".into()]
            )]
        );
    }
}

#[cfg(test)]
#[test]
fn sticky_variables_scroll_through_non_actionable_values() {
    use robotou_core::{DebugScope, DebugVar};
    let mut p = DebugPane::default();
    let scope = DebugScope {
        name: "locals".into(),
        expensive: false,
        rows: (0..21)
            .map(|i| DebugVar {
                name: format!("value{i}"),
                value: "1".into(),
                depth: usize::from(i > 0),
                expandable: i == 0,
                expanded: i == 0,
                type_name: None,
            })
            .collect(),
    };
    p.view = Arc::new(DebugView {
        paused: true,
        scopes: vec![scope],
        ..Default::default()
    });
    let area = Rect::new(2, 4, 30, 5);
    let draw = |pane: &mut DebugPane| {
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut vec![]);
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    draw(&mut p);
    p.set_scrollbar(robotou_core::ScrollbarPart::Debug, usize::MAX);
    let rows = draw(&mut p);
    assert!(
        rows[0].contains("locals") && rows[1].contains("value0") && rows[4].contains("value20"),
        "{rows:?}"
    );
    let mut ctx = Ctx::new();
    ctx.set_double_click(true);
    p.handle_mouse(robotou_core::list::click_at(1), &mut ctx);
    assert!(ctx.take_requests().is_empty());
    draw(&mut p);
    assert!(p.cursor.top <= 3);
}
