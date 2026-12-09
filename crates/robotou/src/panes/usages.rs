//! The Usages pane: a list of locations, for find usages and for several definitions. Enter opens
//! the selected location. The app fills it with `PaneEvent::Locations`.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{Ctx, Handled, Location, Pane, PaneEvent, PaneKind};

use super::list::{
    enter, menu_item, render_rows, row_tip, rows_from, set_first, ListCursor, ListMouse, OPEN,
};

/// The locations of the last find, with the text of their lines.
#[derive(Default)]
pub struct UsagesPane {
    root: Option<std::path::PathBuf>,
    heading: String,
    items: Vec<(Location, String)>,
    cursor: ListCursor,
    content: robotou_core::scrollbar::ScrollContent,
}

impl UsagesPane {
    /// An empty list headed `Usages`.
    pub fn new() -> Self {
        UsagesPane {
            heading: t!("Usages"),
            ..UsagesPane::default()
        }
    }

    /// An empty list that shows paths relative to the `root` in `state`.
    pub fn from_state(state: &serde_json::Value) -> Self {
        UsagesPane {
            root: super::list::root_from_state(state),
            ..UsagesPane::new()
        }
    }
}

impl UsagesPane {
    /// One row per place: where, then the line there.
    fn lines(&self) -> Vec<Line<'static>> {
        self.items
            .iter()
            .map(|(loc, preview)| {
                Line::from(vec![
                    Span::styled(
                        format!(
                            "{}:{}:{} ",
                            super::list::display_path(&loc.path, self.root.as_deref()),
                            loc.range.start.line + 1,
                            loc.range.start.col + 1
                        ),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::raw(preview.trim().to_string()),
                ])
            })
            .collect()
    }
}

impl Pane for UsagesPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Usages
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "root": self.root.as_ref().map(|r| r.to_string_lossy().into_owned()) })
    }

    fn title(&self) -> String {
        format!("{} ({})", self.heading, self.items.len())
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Usages {
            return;
        }
        let rows = rows_from(0, self.items.len());
        set_first(&mut self.cursor, first, &rows);
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        if self.items.is_empty() {
            Paragraph::new(tr("Nothing here.")).render(area, screen);
            return;
        }
        let selected = self.cursor.selected;
        let lines = self.lines();
        let position =
            robotou_core::ScrollPosition::new(lines.len(), area.height as usize, self.cursor.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        render_rows(content, screen, lines, selected, &mut self.cursor);
        if let Some(region) = robotou_core::scrollbar::draw(
            area,
            robotou_core::ScrollPosition::new(
                self.items.len(),
                area.height as usize,
                self.cursor.top,
            ),
            robotou_core::ScrollbarPart::Usages,
            self.content.get(),
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        vec![menu_item("o", "open", OPEN)]
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        if id == OPEN {
            self.handle_key(enter(), ctx);
            return true;
        }
        false
    }

    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        row_tip(&self.lines(), &self.cursor, row)
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.cursor.handle_key(&key, self.items.len()) {
            return Handled::Yes;
        }
        if key.code == KeyCode::Enter {
            if let Some((loc, _)) = self.items.get(self.cursor.selected) {
                ctx.run(
                    "lsp.jump",
                    vec![
                        loc.path.to_string_lossy().into_owned(),
                        loc.range.start.line.to_string(),
                        loc.range.start.col.to_string(),
                    ],
                );
            }
            return Handled::Yes;
        }
        Handled::No
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let rows = rows_from(0, self.items.len());
        match self.cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::Locations { title, items } = ev {
            self.heading = title.clone();
            self.items = items.clone();
            self.cursor = ListCursor::default();
            self.content.changed();
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        [("Enter", "open"), ("↑↓", "move")]
            .into_iter()
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panes::list::{click_at, mouse_at};
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};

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
    fn click_selects_double_click_jumps_and_the_wheel_moves() {
        let mut pane = UsagesPane::new();
        let at = |line| Location {
            path: "/p/a.rs".into(),
            range: robotou_core::LspRange {
                start: robotou_core::LspPos { line, col: 0 },
                end: robotou_core::LspPos { line, col: 1 },
            },
        };
        let items = (0..5).map(|l| (at(l), String::new())).collect();
        pane.handle_event(
            &PaneEvent::Locations {
                title: "refs".into(),
                items,
            },
            &mut Ctx::new(),
        );
        let mut ctx = Ctx::new();
        assert_eq!(pane.handle_mouse(click_at(1), &mut ctx), Handled::Yes);
        assert_eq!(pane.cursor.selected, 1);
        assert!(runs(&mut ctx).is_empty(), "one click only selects");
        ctx.set_double_click(true);
        pane.handle_mouse(click_at(3), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "lsp.jump".into(),
                vec!["/p/a.rs".into(), "3".into(), "0".into()]
            )]
        );
        ctx.set_double_click(false);
        pane.handle_mouse(mouse_at(MouseEventKind::ScrollDown, 0), &mut ctx);
        assert_eq!(pane.cursor.selected, 4);
        assert_eq!(
            pane.handle_mouse(click_at(9), &mut ctx),
            Handled::No,
            "below the list"
        );
    }

    #[test]
    fn a_right_press_selects_the_menu_opens_it_and_a_cut_row_shows_whole() {
        let mut pane = UsagesPane::new();
        let at = |line| Location {
            path: "/p/a.rs".into(),
            range: robotou_core::LspRange {
                start: robotou_core::LspPos { line, col: 0 },
                end: robotou_core::LspPos { line, col: 1 },
            },
        };
        let long = format!("let x = {};", "y".repeat(60));
        let items = vec![(at(0), "short".to_string()), (at(1), long.clone())];
        pane.handle_event(
            &PaneEvent::Locations {
                title: "refs".into(),
                items,
            },
            &mut Ctx::new(),
        );
        let area = Rect::new(0, 0, 30, 5);
        pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        assert!(pane.tooltip(2, 0).is_none(), "a row that fits has none");
        let tip = pane.tooltip(2, 1).unwrap();
        let place = crate::panes::list::display_path(std::path::Path::new("/p/a.rs"), None);
        assert_eq!(tip.concat(), format!("{place}:2:1 {long}"));
        assert!(pane.tooltip(2, 2).is_none(), "below the list");

        let mut ctx = Ctx::new();
        let right = mouse_at(MouseEventKind::Down(MouseButton::Right), 1);
        assert_eq!(pane.handle_mouse(right, &mut ctx), Handled::Yes);
        assert_eq!(pane.cursor.selected, 1);
        assert_eq!(pane.context_menu()[0].command, OPEN.into());
        assert!(pane.run_command(OPEN, &[], &mut ctx));
        assert_eq!(
            runs(&mut ctx),
            [(
                "lsp.jump".into(),
                vec!["/p/a.rs".into(), "1".into(), "0".into()]
            )]
        );
    }
}
