//! The right-click menu: the focused pane's entries in a box at the pointer. Shift+F10 opens it
//! from the keyboard. ↑↓ and Enter, an entry's letter, or a click run an entry; Esc, a click
//! elsewhere or any other key close it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::hitmap::contains;
use robotou_core::i18n::tr;
use robotou_core::MenuItem;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::modes::Mode;

/// An open right-click menu, or a menu of the top row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContextMenu {
    pub items: Vec<MenuItem>,
    /// Where it was opened: its top-left corner, unless that would not fit.
    pub at: (u16, u16),
    pub selected: usize,
    /// Which menu of the top row this is (←/→ go to its neighbours); `None` for a pane's menu.
    pub bar: Option<usize>,
    /// Each entry's key (`Alt+1`), shown at the right; empty for none.
    pub keys: Vec<String>,
    /// Entries that do nothing in the focused pane, shown dimmed.
    pub dimmed: Vec<bool>,
    /// A question robotou asks, its answers the entries: without `all actions…`. An answer with no
    /// command only closes it.
    pub question: Option<String>,
}

/// The palette entry every menu ends with.
const ALL_ACTIONS: &str = "all actions…";

impl ContextMenu {
    /// The entries, with the palette last: letter, label and key.
    fn rows(&self) -> Vec<(String, String, String)> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                (
                    item.key.clone(),
                    tr(&item.label).to_string(),
                    self.keys.get(i).cloned().unwrap_or_default(),
                )
            })
            .chain(
                self.question
                    .is_none()
                    .then(|| (String::new(), tr(ALL_ACTIONS).to_string(), String::new())),
            )
            .collect()
    }

    /// The widest key at the right, with the gap before it; 0 without any.
    fn keys_width(&self) -> usize {
        self.keys
            .iter()
            .map(|k| k.width())
            .max()
            .filter(|w| *w > 0)
            .map_or(0, |w| w + 3)
    }

    /// The box on `screen`: at the pointer, moved left or up to fit.
    pub fn area(&self, screen: Rect) -> Rect {
        let rows = self.rows();
        let label = rows
            .iter()
            .map(|(_, label, _)| label.width())
            .max()
            .unwrap_or(0);
        // Each row is " letter  label   key " with letters padded to the widest, inside the
        // border.
        let title = self.question.as_ref().map_or(0, |q| q.width() + 4);
        let width = (self.key_width() + label + self.keys_width() + 6).max(title);
        let width = (width as u16).min(screen.width);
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

    pub(crate) fn count(&self) -> usize {
        self.items.len() + usize::from(self.question.is_none())
    }
}

/// Draws the open menu.
pub fn render(frame: &mut Frame, screen: Rect, menu: &ContextMenu) {
    let area = menu.area(screen);
    let key_width = menu.key_width();
    let inner = area.width.saturating_sub(2) as usize;
    let lines: Vec<Line> = menu
        .rows()
        .into_iter()
        .enumerate()
        .map(|(i, (key, label, chord))| {
            let start = format!(" {key:<key_width$}  {label}");
            let gap = inner.saturating_sub(start.width() + chord.width() + 1);
            let mut style = if menu.dimmed.get(i).copied().unwrap_or(false) {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default()
            };
            if i == menu.selected {
                style = style.add_modifier(Modifier::REVERSED);
            }
            Line::from(vec![
                Span::styled(format!("{start}{}", " ".repeat(gap)), style),
                Span::styled(format!("{chord} "), style.fg(Color::Cyan)),
            ])
        })
        .collect();
    frame.render_widget(Clear, area);
    let mut block = Block::bordered();
    if let Some(index) = menu.bar {
        block = block.title(format!(" {} ", tr(crate::menubar::MENUS[index].0)));
    }
    if let Some(question) = &menu.question {
        block = block.title(format!(" {question} "));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

impl App {
    /// Opens the focused pane's right-click menu with its corner at `at`: its entries, or for a
    /// pane without any its toolbar's actions (those that do not apply now dimmed), then `all
    /// actions…`.
    pub fn open_context_menu(&mut self, at: (u16, u16)) {
        let Some(pane) = self.panes.get(&self.focused_id()) else {
            return;
        };
        let files = pane.kind() == robotou_core::PaneKind::Files;
        let mut items = pane.context_menu();
        if files
            && !items.iter().any(|item| {
                matches!(
                    item.command.0.as_str(),
                    "file.preview_web" | "files.preview_web"
                )
            })
        {
            items.push(MenuItem {
                key: "w".into(),
                label: "Preview in web view".into(),
                command: "files.preview_web".into(),
            });
        }
        let mut dimmed = Vec::new();
        if items.is_empty() {
            for tool in pane.toolbar() {
                let mut command = tool.command.clone();
                for arg in &tool.args {
                    command.push(' ');
                    command.push_str(arg);
                }
                items.push(MenuItem {
                    key: String::new(),
                    label: tool.tip.clone(),
                    command: command.as_str().into(),
                });
                dimmed.push(!tool.enabled);
            }
        }
        self.mode = Mode::Context(ContextMenu {
            items,
            at,
            selected: 0,
            dimmed,
            ..Default::default()
        });
    }

    /// The right-click menu of the focused pane's tab.
    pub(crate) fn open_tab_menu(&mut self, at: (u16, u16)) {
        self.mode = Mode::Context(ContextMenu {
            items: vec![MenuItem {
                key: "c".into(),
                label: "Close pane".into(),
                command: "pane.close".into(),
            }],
            at,
            keys: vec![self.chord_of("pane.close")],
            ..Default::default()
        });
    }

    /// `≡` at the left of the top row (when it is too narrow for the menu words): the File
    /// menu, with ←/→ to the others.
    pub fn open_main_menu(&mut self, _at: (u16, u16)) {
        self.open_menu(0);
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
        if menu.dimmed.get(index).copied().unwrap_or(false) {
            // The top row's editor entries, or a pane's action that does not apply now.
            self.notify(if menu.bar.is_some() {
                tr("not here: focus an editor")
            } else {
                tr("Not available now")
            });
            return;
        }
        match menu.items.get(index) {
            Some(item) if item.command.0.is_empty() => {}
            None if menu.question.is_some() => {}
            Some(item) => {
                // A menu's command may carry its arguments: `palette.open @`.
                let mut words = item.command.0.split_whitespace().map(str::to_string);
                let id = words.next().unwrap_or_default();
                self.run_command(&id, words.collect());
            }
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
            KeyCode::Left | KeyCode::Right if menu.bar.is_some() => {
                let count = crate::menubar::MENUS.len();
                let now = menu.bar.unwrap_or(0);
                let next = if key.code == KeyCode::Left {
                    (now + count - 1) % count
                } else {
                    (now + 1) % count
                };
                self.open_menu(next);
            }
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
            ..Default::default()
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
