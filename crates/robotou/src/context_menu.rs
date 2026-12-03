//! The right-click menu: the focused pane's entries in a box at the pointer. Shift+F10 opens it
//! from the keyboard. ↑↓ and Enter, an entry's letter, or a click run an entry; Esc, a click
//! elsewhere or any other key close it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::hitmap::contains;
use robotou_core::i18n::tr;
use robotou_core::MenuItem;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::modes::Mode;

/// An open right-click menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenu {
    pub items: Vec<MenuItem>,
    /// Where it was opened: its top-left corner, unless that would not fit.
    pub at: (u16, u16),
    pub selected: usize,
}

/// The palette entry every menu ends with.
const ALL_ACTIONS: &str = "all actions…";

impl ContextMenu {
    /// The entries, with the palette last.
    fn rows(&self) -> Vec<(String, String)> {
        self.items
            .iter()
            .map(|item| (item.key.clone(), tr(&item.label).to_string()))
            .chain([(String::new(), tr(ALL_ACTIONS).to_string())])
            .collect()
    }

    /// The box on `screen`: at the pointer, moved left or up to fit.
    pub fn area(&self, screen: Rect) -> Rect {
        let rows = self.rows();
        let label = rows
            .iter()
            .map(|(_, label)| label.width())
            .max()
            .unwrap_or(0);
        // Each row is " key  label " with keys padded to the widest, inside the border.
        let width = ((self.key_width() + label + 6) as u16).min(screen.width);
        let height = ((rows.len() + 2) as u16).min(screen.height);
        let x = self.at.0.min(screen.right().saturating_sub(width));
        let y = self.at.1.min(screen.bottom().saturating_sub(height));
        Rect::new(x, y, width, height)
    }

    /// The entry at a screen cell: `Some(index)`, the palette being the last index.
    fn row_at(&self, screen: Rect, column: u16, row: u16) -> Option<usize> {
        let area = self.area(screen);
        let inner = Rect::new(
            area.x + 1,
            area.y + 1,
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
        contains(inner, column, row).then(|| usize::from(row - inner.y))
    }

    /// The widest entry letter, which every row is padded to.
    fn key_width(&self) -> usize {
        self.items
            .iter()
            .map(|item| item.key.width())
            .max()
            .unwrap_or(0)
    }

    fn count(&self) -> usize {
        self.items.len() + 1
    }
}

/// Draws the open menu.
pub fn render(frame: &mut Frame, screen: Rect, menu: &ContextMenu) {
    let area = menu.area(screen);
    let key_width = menu.key_width();
    let lines: Vec<Line> = menu
        .rows()
        .into_iter()
        .enumerate()
        .map(|(i, (key, label))| {
            let text = format!(" {key:<key_width$}  {label} ");
            let style = if i == menu.selected {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            Line::styled(text, style)
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(Block::bordered()), area);
}

impl App {
    /// Opens the focused pane's right-click menu with its corner at `at`. Nothing happens for a
    /// pane without entries.
    pub fn open_context_menu(&mut self, at: (u16, u16)) {
        let items = self
            .panes
            .get(&self.focused_id())
            .map(|pane| pane.context_menu())
            .unwrap_or_default();
        if items.is_empty() {
            return;
        }
        self.mode = Mode::Context(ContextMenu {
            items,
            at,
            selected: 0,
        });
    }

    /// The main menu (≡ at the left of the tab bar): workspaces, sessions, the host's ports and
    /// terminal (when connected), settings, detach, quit.
    pub fn open_main_menu(&mut self, at: (u16, u16)) {
        let item = |key: &str, label: &str, command: &str| MenuItem {
            key: key.into(),
            label: label.into(),
            command: command.into(),
        };
        let mut items = vec![
            item("o", "Open folder…", "workspace.open_prompt"),
            item("h", "Connect to host…", "remote.open"),
            item(
                "r",
                "Recent workspaces and sessions…  Alt+O",
                "workspace.pick",
            ),
            item("s", "Save session as…", "session.save_prompt"),
        ];
        // Work on the host, while connected to one.
        if self.remote.connection.is_some() {
            items.push(item(
                "p",
                tr("Ports: forward one here…  Ctrl+Alt+P"),
                "remote.ports",
            ));
        }
        items.push(item("m", "Terminal sessions…", "sessions.open"));
        if self.remote.workspace.is_some() {
            items.push(item("t", tr("Terminal on the host"), "remote.terminal"));
            items.push(item("c", tr("Close remote workspace"), "remote.close"));
        }
        items.push(item(",", "Settings", "app.settings"));
        items.push(item(
            "d",
            "Detach (terminals keep running)  Ctrl+Alt+D",
            "app.detach",
        ));
        items.push(item("q", "Quit", "app.quit"));
        self.mode = Mode::Context(ContextMenu {
            items,
            at,
            selected: 0,
        });
    }

    /// Shift+F10: the menu at the top-left of the focused pane.
    pub fn open_context_menu_by_key(&mut self) {
        let at = self
            .pane_inner(self.focused_id())
            .map(|inner| (inner.x + 1, inner.y + 1))
            .unwrap_or((1, 1));
        self.open_context_menu(at);
    }

    /// Runs entry `index` (the last one is the palette) after closing the menu.
    fn run_context_entry(&mut self, menu: &ContextMenu, index: usize) {
        self.mode = Mode::Normal;
        match menu.items.get(index) {
            Some(item) => self.run_command(&item.command.0.clone(), Vec::new()),
            None => self.run_command("palette.open", Vec::new()),
        }
    }

    pub fn handle_context_key(&mut self, key: KeyEvent) {
        let Mode::Context(menu) = std::mem::take(&mut self.mode) else {
            return;
        };
        let mut menu = menu;
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Up => {
                menu.selected = (menu.selected + menu.count() - 1) % menu.count();
                self.mode = Mode::Context(menu);
            }
            KeyCode::Down | KeyCode::Tab => {
                menu.selected = (menu.selected + 1) % menu.count();
                self.mode = Mode::Context(menu);
            }
            KeyCode::Enter => {
                let index = menu.selected;
                self.run_context_entry(&menu, index);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                match menu.items.iter().position(|item| item.key == c.to_string()) {
                    Some(index) => self.run_context_entry(&menu, index),
                    // Not an entry: the menu closes and the key does what it does in the pane.
                    None => self.handle_normal_key(key),
                }
            }
            _ => self.handle_normal_key(key),
        }
    }

    /// A left click with the menu open runs the entry under it, or closes the menu.
    pub fn click_in_context_menu(&mut self, ev: MouseEvent) {
        let Mode::Context(menu) = std::mem::take(&mut self.mode) else {
            return;
        };
        if let Some(index) = menu.row_at(self.screen, ev.column, ev.row) {
            self.run_context_entry(&menu, index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::CommandId;

    fn menu(at: (u16, u16)) -> ContextMenu {
        ContextMenu {
            items: vec![
                MenuItem {
                    key: "c".into(),
                    label: "copy".into(),
                    command: CommandId::from("editor.copy"),
                },
                MenuItem {
                    key: "p".into(),
                    label: "paste".into(),
                    command: CommandId::from("editor.paste"),
                },
            ],
            at,
            selected: 0,
        }
    }

    #[test]
    fn the_box_opens_at_the_pointer_and_moves_in_to_fit() {
        let screen = Rect::new(0, 0, 80, 24);
        // The widest row, "    all actions… ", is 17 cells, 19 with the border; 3 rows, 5.
        assert_eq!(menu((10, 5)).area(screen), Rect::new(10, 5, 19, 5));
        assert_eq!(menu((75, 22)).area(screen), Rect::new(61, 19, 19, 5));
    }

    #[test]
    fn rows_are_found_inside_the_border_only() {
        let screen = Rect::new(0, 0, 80, 24);
        let m = menu((10, 5));
        assert_eq!(m.row_at(screen, 12, 6), Some(0));
        assert_eq!(m.row_at(screen, 12, 8), Some(2), "the palette entry");
        assert_eq!(m.row_at(screen, 12, 5), None, "the border");
        assert_eq!(m.row_at(screen, 40, 6), None);
    }
}
