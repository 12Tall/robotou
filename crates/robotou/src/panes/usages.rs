//! The Usages pane: a list of locations, for find usages and for several definitions. Enter opens
//! the selected location. The app fills it with `PaneEvent::Locations`.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::{Ctx, Handled, Location, Pane, PaneEvent, PaneKind};

use super::list::{render_rows, ListCursor};

/// The locations of the last find, with the text of their lines.
#[derive(Default)]
pub struct UsagesPane {
    heading: String,
    items: Vec<(Location, String)>,
    cursor: ListCursor,
}

impl UsagesPane {
    /// An empty list headed `Usages`.
    pub fn new() -> Self {
        UsagesPane {
            heading: "Usages".into(),
            ..UsagesPane::default()
        }
    }
}

impl Pane for UsagesPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Usages
    }

    fn title(&self) -> String {
        format!("{} ({})", self.heading, self.items.len())
    }

    fn render(&mut self, area: Rect, screen: &mut Buffer, _focused: bool) {
        if self.items.is_empty() {
            Paragraph::new("Nothing here.").render(area, screen);
            return;
        }
        let selected = self.cursor.selected;
        let lines: Vec<Line<'static>> = self
            .items
            .iter()
            .map(|(loc, preview)| {
                Line::from(vec![
                    Span::styled(
                        format!(
                            "{}:{}:{} ",
                            loc.path.display(),
                            loc.range.start.line + 1,
                            loc.range.start.col + 1
                        ),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::raw(preview.trim().to_string()),
                ])
            })
            .collect();
        render_rows(area, screen, lines, selected, &mut self.cursor);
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

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::Locations { title, items } = ev {
            self.heading = title.clone();
            self.items = items.clone();
            self.cursor = ListCursor::default();
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        [("Enter", "open"), ("↑↓", "move")]
            .into_iter()
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }
}
