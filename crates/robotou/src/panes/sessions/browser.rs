//! The top of the manager browses live slots. Only Enter or the switch button
//! activates one. Commands for the current workspace must never act on a preview.
use super::*;
use crate::desk::Tab;

#[derive(Default)]
pub(super) struct Browser {
    main_window: bool,
    current: u64,
    tabs: Vec<(u64, String, String)>,
    selected: Option<u64>,
    hits: Vec<(std::ops::Range<u16>, u64)>,
    height: u16,
    restart: Option<(u16, std::ops::Range<u16>)>,
    open_local: Option<(u16, std::ops::Range<u16>)>,
    action: Option<std::ops::Range<u16>>,
    filter: Option<std::ops::Range<u16>>,
    preview: Option<Box<SessionsPane>>,
    scroll: usize,
}

impl SessionsPane {
    pub(crate) fn set_workspaces(&mut self, current: u64, tabs: &[Tab], main_window: bool) {
        let b = &mut self.browser;
        b.main_window = main_window;
        b.current = current;
        b.tabs = tabs
            .iter()
            .map(|t| (t.id, t.title.clone(), t.place.clone()))
            .collect();
        if !b.tabs.iter().any(|t| Some(t.0) == b.selected) {
            b.select(current);
        }
    }

    pub(crate) fn needs_preview(&self) -> bool {
        self.browser.preview.is_none()
    }
    pub(crate) fn preview_id(&self) -> Option<u64> {
        self.browser.selected
    }
    pub(crate) fn show_preview(&mut self, view: SessionsView) {
        let mut preview = SessionsPane::with_clipboard(Clipboard::internal_only());
        preview.view = Arc::new(view);
        self.browser.preview = Some(Box::new(preview));
    }

    pub(super) fn render_browser(&mut self, area: &mut Rect, screen: &mut Buffer) -> bool {
        let marks = (!self.marks.is_empty() && self.preview_id().is_none()).then(|| self.title());
        let b = &mut self.browser;
        b.hits.clear();
        b.action = None;
        b.restart = None;
        b.open_local = None;
        b.filter = None;
        b.height = 0;
        if (b.tabs.is_empty() && self.view.server.is_none() && !b.main_window) || area.width == 0 {
            return false;
        }
        let index = b.index();
        let width = usize::from(area.width);
        let visible = (width / 15).max(1).min(b.tabs.len());
        let start = index
            .saturating_sub(visible / 2)
            .min(b.tabs.len() - visible);
        let accent = Style::default().fg(Color::Cyan);
        if b.main_window && b.selected.is_none() && area.height >= 2 {
            let wide = format!("[l {}]", tr("Open local folder"));
            let label = if cells::width(&wide) <= width {
                wide
            } else {
                format!("[l {}]", tr("Open"))
            };
            let end = cells::width(&label).min(width) as u16;
            screen.set_stringn(area.x, area.y, label, width, accent);
            b.open_local = Some((b.height, 0..end));
            b.height += 1;
        }
        if area.height >= b.height + 4 && !b.tabs.is_empty() {
            let row = b.height;
            let mut x = 0;
            for (i, (id, name, _)) in b.tabs.iter().enumerate().skip(start).take(visible) {
                let text = cells::cut(&format!(" {} {name} ", i + 1), (width / visible).min(32));
                let end = x + cells::width(&text) as u16;
                let style = if i == index {
                    accent
                        .bg(Color::Cyan)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else if *id == b.current {
                    accent
                } else {
                    Style::default().fg(Color::Gray)
                };
                screen.set_string(area.x + x, area.y + row, text, style);
                b.hits.push((x..end, *id));
                x = end;
            }
            b.height += 1;
        }
        if area.height >= b.height + 3 && !b.tabs.is_empty() {
            let action = if b.selected.is_some() {
                format!("[Enter {}]", tr("Switch workspace…"))
            } else if self.view.host_heading.is_some() {
                format!("[h {}]", tr("Add from host"))
            } else {
                format!("[F5 {}]", tr("Refresh"))
            };
            let x = area.width.saturating_sub(cells::width(&action) as u16);
            let y = area.y + b.height;
            let filter = format!("[{}]", tr("Ctrl+F Filter"));
            let room = if b.selected.is_none() && x as usize > cells::width(&filter) + 12 {
                let start = x - 1 - cells::width(&filter) as u16;
                screen.set_string(area.x + start, y, filter, accent);
                b.filter = Some(start..x - 1);
                start
            } else {
                x
            };
            screen.set_string(
                area.x,
                y,
                cells::cut(
                    marks.as_deref().unwrap_or(&b.tabs[index].2),
                    usize::from(room.saturating_sub(1)),
                ),
                Style::default().fg(Color::DarkGray),
            );
            screen.set_stringn(area.x + x, y, action, width, accent);
            b.action = Some(x..area.width);
            b.height += 1;
        }
        if let Some(status) = self
            .view
            .server
            .as_ref()
            .filter(|_| b.selected.is_none() && area.height >= 5)
        {
            let label = format!("[u {}]", tr("Safe restart"));
            let button = if width >= cells::width(&label) + 24 {
                label
            } else {
                "[u]".into()
            };
            let x = area.width.saturating_sub(cells::width(&button) as u16);
            let y = area.y + b.height;
            screen.set_string(
                area.x,
                y,
                cells::cut(status, usize::from(x.saturating_sub(1))),
                Style::default().fg(Color::Gray),
            );
            screen.set_stringn(area.x + x, y, button, width, accent);
            b.restart = Some((b.height, x..area.width));
            b.height += 1;
        }
        area.y += b.height;
        area.height -= b.height;
        if b.selected.is_none() {
            return false;
        }
        if let Some(preview) = &b.preview {
            let lines = preview.tree_lines_with_actions(width, false).0;
            b.scroll = b
                .scroll
                .min(lines.len().saturating_sub(area.height as usize));
            Paragraph::new(lines)
                .scroll((b.scroll as u16, 0))
                .render(*area, screen);
        } else {
            Paragraph::new(t!("Listing host sessions…")).render(*area, screen);
        }
        true
    }

    pub(super) fn browse_key(&mut self, key: &KeyEvent, ctx: &mut Ctx) -> bool {
        let b = &mut self.browser;
        if b.tabs.is_empty() || !key.modifiers.is_empty() {
            return false;
        }
        let index = b.index();
        let n = b.tabs.len();
        let target = match key.code {
            KeyCode::Left => (index + n - 1) % n,
            KeyCode::Right => (index + 1) % n,
            KeyCode::Char(c @ '1'..='9') => c as usize - '1' as usize,
            _ => {
                let Some(id) = b.selected else { return false };
                match key.code {
                    KeyCode::Enter => ctx.run("session.focus", vec![id.to_string()]),
                    KeyCode::F(5) => b.preview = None,
                    KeyCode::Up => b.scroll = b.scroll.saturating_sub(1),
                    KeyCode::Down => b.scroll = b.scroll.saturating_add(1),
                    KeyCode::Esc => return false,
                    _ => {}
                }
                return true;
            }
        };
        if let Some(&(id, _, _)) = b.tabs.get(target) {
            b.select(id);
        }
        true
    }

    pub(super) fn browse_mouse(&mut self, ev: &mut MouseEvent, ctx: &mut Ctx) -> bool {
        let b = &mut self.browser;
        if ev.row >= b.height {
            ev.row -= b.height;
            if b.selected.is_none() {
                return false;
            }
            match ev.kind {
                MouseEventKind::ScrollUp => b.scroll = b.scroll.saturating_sub(3),
                MouseEventKind::ScrollDown => b.scroll = b.scroll.saturating_add(3),
                _ => {}
            }
        } else if ev.kind == MouseEventKind::Down(MouseButton::Left) && !self.filtering {
            if let Some((_, range)) = b.open_local.as_ref().filter(|(row, _)| ev.row == *row) {
                if range.contains(&ev.column) && b.main_window && b.selected.is_none() {
                    ctx.run("workspace.open_local_prompt", vec![]);
                }
            } else if let Some((_, range)) = b.restart.as_ref().filter(|(row, _)| ev.row == *row) {
                if range.contains(&ev.column) && b.selected.is_none() {
                    ctx.run("sessions.server_restart", vec![]);
                }
            } else if ev.row + 1 + u16::from(b.restart.is_some()) == b.height {
                if b.filter.as_ref().is_some_and(|r| r.contains(&ev.column)) {
                    self.filtering = true;
                    self.cursor.selected = 0;
                } else if b.action.as_ref().is_some_and(|r| r.contains(&ev.column)) {
                    if let Some(id) = b.selected {
                        ctx.run("session.focus", vec![id.to_string()])
                    } else if self.view.host_heading.is_some() {
                        ctx.run("sessions.host", vec![])
                    } else {
                        ctx.run("sessions.refresh", vec![])
                    }
                }
            } else if let Some(&(_, id)) =
                b.hits.iter().find(|(range, _)| range.contains(&ev.column))
            {
                b.select(id);
            }
        }
        true
    }
}

impl Browser {
    pub(super) fn main_window(&self) -> bool {
        self.main_window
    }

    fn index(&self) -> usize {
        self.tabs
            .iter()
            .position(|t| t.0 == self.selected.unwrap_or(self.current))
            .unwrap_or(0)
    }
    fn select(&mut self, id: u64) {
        self.selected = (id != self.current).then_some(id);
        self.preview = None;
        self.scroll = 0;
    }
    pub(super) fn height(&self) -> u16 {
        self.height
    }
    pub(super) fn multiple(&self) -> bool {
        self.tabs.len() > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::Request;

    fn runs(ctx: &mut Ctx) -> Vec<String> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::Run { command, .. } => Some(command.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn preview_suppresses_active_workspace_actions_and_nested_empty_actions() {
        let mut pane = SessionsPane::with_clipboard(Clipboard::internal_only());
        pane.browser.main_window = true;
        pane.browser.current = 1;
        pane.browser.tabs = vec![
            (1, "current".into(), "local".into()),
            (2, "preview".into(), "remote".into()),
        ];
        pane.browser.select(2);
        pane.show_preview(SessionsView {
            local_heading: "Preview sessions".into(),
            jobs: Some(Vec::new()),
            ..SessionsView::default()
        });

        let mut ctx = Ctx::new();
        for code in ['l', 'n', 't', 'h', 'o'] {
            pane.handle_key(
                KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE),
                &mut ctx,
            );
        }
        assert!(runs(&mut ctx).is_empty());
        let hints = pane.hints();
        assert!(!hints
            .iter()
            .any(|(key, _)| matches!(key.as_str(), "l" | "n" | "t" | "h" | "o")));

        let area = Rect::new(0, 0, 48, 12);
        let mut screen = Buffer::empty(area);
        pane.render(area, &mut screen, true, &mut Vec::new());
        let rendered: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| screen[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("Open local folder"), "{rendered}");
        assert!(!rendered.contains("New terminal"), "{rendered}");
        assert!(rendered.contains("Preview sessions"), "{rendered}");
        assert!(rendered.contains("no sessions"), "{rendered}");
        assert!(rendered.contains("no jobs"), "{rendered}");

        let mut click = crate::panes::list::click_at(0);
        click.column = 1;
        pane.handle_mouse(click, &mut ctx);
        assert!(runs(&mut ctx).is_empty());
    }
}
