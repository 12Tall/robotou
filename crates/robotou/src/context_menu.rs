//! The right-click menu: the focused pane's entries in a box at the pointer. Shift+F10 opens it
//! from the keyboard. ↑↓ and Enter, an entry's letter, or a click run an entry; Esc, a click
//! elsewhere or any other key close it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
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
    /// Both pages belong to the same selection, including frozen command arguments.
    pub alternate: Vec<MenuItem>,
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

/// The global palette belongs to the menu bar, not to object-specific context menus.
const ALL_ACTIONS: &str = "all actions…";
const MORE: &str = "context.more";
const BACK: &str = "context.back";

impl ContextMenu {
    pub(crate) fn showing_more(&self) -> bool {
        !self.alternate.is_empty()
            && self
                .items
                .last()
                .is_some_and(|i| i.command.as_str() == BACK)
    }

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
                self.bar
                    .is_some()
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

    fn shown(&self, screen: Rect) -> usize {
        usize::from(self.area(screen).height.saturating_sub(2))
    }

    /// First entry visible in the box, keeping the keyboard selection on screen.
    fn first(&self, screen: Rect) -> usize {
        let shown = self.shown(screen);
        self.selected
            .saturating_add(1)
            .saturating_sub(shown)
            .min(self.count().saturating_sub(shown))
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
        contains(inner, column, row)
            .then(|| self.first(screen) + usize::from(row - inner.y))
            .filter(|index| *index < self.count())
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
        self.items.len() + usize::from(self.bar.is_some())
    }

    fn selectable(&self, index: usize) -> bool {
        self.bar.is_none()
            || self
                .items
                .get(index)
                .is_none_or(|item| !item.command.as_str().is_empty())
    }

    fn move_selection(&mut self, forward: bool) {
        let count = self.count();
        for _ in 0..count {
            self.selected = if forward {
                (self.selected + 1) % count
            } else {
                (self.selected + count - 1) % count
            };
            if self.selectable(self.selected) {
                break;
            }
        }
    }

    fn scroll_selection(&mut self, forward: bool) {
        let next = if forward {
            (self.selected + 1..self.count()).find(|index| self.selectable(*index))
        } else {
            (0..self.selected)
                .rev()
                .find(|index| self.selectable(*index))
        };
        if let Some(next) = next {
            self.selected = next;
        }
    }
}

/// Draws the open menu.
pub fn render(frame: &mut Frame, screen: Rect, menu: &ContextMenu) {
    let area = menu.area(screen);
    let key_width = menu.key_width();
    let inner = area.width.saturating_sub(2) as usize;
    let first = menu.first(screen);
    let shown = menu.shown(screen);
    let lines: Vec<Line> = menu
        .rows()
        .into_iter()
        .enumerate()
        .skip(first)
        .take(shown)
        .map(|(i, (key, label, chord))| {
            // Keep a shortcut intact only when the command is still identifiable.
            let chord = if inner >= key_width + 8 + chord.width() {
                chord
            } else {
                String::new()
            };
            let indent = " ".repeat(key_width.saturating_sub(key.width()));
            let start = robotou_core::cells::cut(
                &format!(" {key}{indent}  {label}"),
                inner.saturating_sub(chord.width() + 1 + usize::from(!chord.is_empty())),
            );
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
    let mut block = robotou_core::theme::window_block();
    if let Some(index) = menu.bar {
        block = block.title(format!(" {} ", tr(crate::menubar::MENUS[index].0)));
    }
    if let Some(question) = &menu.question {
        let question = robotou_core::cells::cut(question, inner.saturating_sub(2));
        block = block.title(format!(" {question} "));
    }
    if first > 0 {
        block = block.title_top(Line::from(" ↑ ").right_aligned());
    }
    if first + shown < menu.count() {
        block = block.title_bottom(Line::from(" ↓ ").right_aligned());
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

impl App {
    /// Opens the focused pane's right-click menu with its corner at `at`: its entries, or for a
    /// pane without any its toolbar's actions (those that do not apply now dimmed).
    pub fn open_context_menu(&mut self, at: (u16, u16)) {
        let Some(pane) = self.panes.get(&self.focused_id()) else {
            return;
        };
        let (mut items, mut alternate) = pane.context_menu_groups();
        if self.focus == crate::app::Focus::Center
            && pane.kind() == robotou_core::PaneKind::Editor
            && !items.is_empty()
        {
            items.extend(pane.toolbar().into_iter().map(|tool| MenuItem {
                key: String::new(),
                label: tool.tip,
                command: tool.command.as_str().into(),
            }));
        }
        // A desktop file list can be pasted even with no in-app clipboard.
        // Do not query the OS clipboard just to display a menu.
        let mut dimmed = vec![false; items.len()];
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
        if items.is_empty() {
            return;
        }
        // Show the effective binding only once. Keep local mnemonics for
        // commands that have no shortcut in this pane.
        for item in items.iter_mut().chain(&mut alternate) {
            let command = item.command.as_str();
            let tab_action = match command {
                "term.new" | "agent.new_chat" | "browser.new_tab" => Some("subtab.new"),
                "term.close" | "subtab.close" => Some("subtab.close"),
                _ => None,
            };
            let shortcut = self.chord_of(tab_action.unwrap_or(command));
            if !shortcut.is_empty()
                || tab_action.is_some()
                || matches!(command, "project.find" | "project.replace")
            {
                item.key = shortcut;
            } else if item.key.chars().count() > 1 && self.pane_key_overridden(&item.key) {
                item.key.clear();
            }
        }
        if !alternate.is_empty() {
            items.push(MenuItem {
                key: "→".into(),
                label: "More actions".into(),
                command: MORE.into(),
            });
            alternate.push(MenuItem {
                key: "←".into(),
                label: "Back to menu".into(),
                command: BACK.into(),
            });
            dimmed.push(false);
        }
        self.mode = Mode::Context(ContextMenu {
            items,
            alternate,
            at,
            selected: 0,
            dimmed,
            ..Default::default()
        });
    }

    pub(crate) fn addon_menu(&self) -> Option<ContextMenu> {
        if self.modal == Some(crate::app::Launcher::Db) {
            let items = self.panes.get(&self.focused_id())?.context_menu();
            return Some(ContextMenu {
                items,
                question: Some("DB".into()),
                ..Default::default()
            });
        }
        let Some(crate::app::Launcher::Addon(alias)) = self.modal else {
            return None;
        };
        let (owner, launcher) = crate::addons::launcher_for_alias(alias)?;
        let addon = crate::addons::descriptors()
            .into_iter()
            .find(|a| a.id == owner)?;
        let mut items = Vec::new();
        let mut push = |label: &str, command: &str| {
            items.push(MenuItem {
                key: self.chord_of(command),
                label: label.into(),
                command: command.into(),
            })
        };
        if let Some(new) = addon.new_item(launcher.id.as_str()) {
            push(new.title, new.id);
        }
        if matches!(alias, "mail" | "calendar") {
            push("Set up Outlook Calendar sync", "sync.calendar_setup");
        }
        if alias == "mail" {
            push("Agent settings", "settings.agent");
        }
        #[cfg(feature = "desktop")]
        if alias == "otp" {
            push("OTP from clipboard image", "screen.otp_clipboard");
            push("OTP from screenshot file", "screen.otp_file");
            push("Screenshot", "screen.capture");
        }
        for setting in addon.settings.iter().filter(|s| s.launcher == launcher.id) {
            push(
                setting.title,
                &format!("addon.settings {} {}", owner, setting.id),
            );
        }
        for command in &addon.commands {
            if matches!(command.target, robotou_addon_api::CommandTarget::AllViews) {
                push(command.title, command.id);
            }
        }
        if let Some(pane) = self.panes.get(&self.focused_id()) {
            for item in pane.context_menu() {
                if !items.iter().any(|i| i.command == item.command) {
                    items.push(item);
                }
            }
        }
        (!items.is_empty()).then(|| ContextMenu {
            items,
            question: Some(tr(launcher.title).into()),
            ..Default::default()
        })
    }

    pub(crate) fn open_addon_actions(&mut self, at: (u16, u16)) {
        if let Some(mut menu) = self.addon_menu() {
            menu.at = at;
            self.mode = Mode::Context(menu);
        }
    }
    pub(crate) fn invoke_addon_action(&mut self, command: &str) {
        if let Some(menu) = self.addon_menu() {
            if let Some(i) = menu
                .items
                .iter()
                .position(|item| item.command.as_str() == command)
            {
                self.run_context_entry(&menu, i);
            }
        }
    }

    pub(crate) fn terminal_tab_menu(&mut self, at: (u16, u16), col: u16) -> bool {
        let Some((id, active)) = self
            .panes
            .get(&self.focused_id())
            .and_then(|pane| pane.terminal_tab_at(col))
        else {
            return false;
        };
        let mut menu = ContextMenu {
            at,
            items: vec![MenuItem {
                key: "c".into(),
                label: "Close terminal session".into(),
                command: format!("term.close_tab {id}").as_str().into(),
            }],
            ..Default::default()
        };
        if active {
            menu.keys.push(self.chord_of("subtab.close"));
        }
        self.mode = Mode::Context(menu);
        true
    }

    pub(crate) fn file_tab_menu(&mut self, at: (u16, u16), col: Option<u16>) -> bool {
        let Some(pane) = self.panes.get(&self.focused_id()) else {
            return false;
        };
        let Some((index, id)) = pane.file_tab_at(col) else {
            return false;
        };
        let n = pane.sub_tab_count();
        let actions = [
            ("c", "Close file", "one", false),
            ("o", "Close other files", "others", n <= 1),
            ("l", "Close tabs to the left", "left", index == 0),
            ("r", "Close tabs to the right", "right", index + 1 == n),
            ("a", "Close all files", "all", false),
        ];
        let mut menu = ContextMenu {
            at,
            ..Default::default()
        };
        for (key, label, scope, disabled) in actions {
            menu.items.push(MenuItem {
                key: key.into(),
                label: label.into(),
                command: format!("editor.close_files {scope} {id}").as_str().into(),
            });
            menu.dimmed.push(disabled);
        }
        if index == pane.active_sub_tab() {
            menu.keys.push(self.chord_of("editor.close_tab"));
        }
        self.mode = Mode::Context(menu);
        true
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

    fn switch_context_page(&mut self, mut menu: ContextMenu, back: bool) {
        std::mem::swap(&mut menu.items, &mut menu.alternate);
        menu.selected = if back {
            menu.items.len().saturating_sub(1)
        } else {
            0
        };
        menu.dimmed = vec![false; menu.items.len()];
        self.mode = Mode::Context(menu);
    }

    /// Runs entry `index` (the last one is the palette) after closing the menu.
    fn run_context_entry(&mut self, menu: &ContextMenu, index: usize) {
        if menu.bar.is_some()
            && menu
                .items
                .get(index)
                .is_some_and(|item| item.command.as_str().is_empty())
        {
            self.mode = Mode::Context(menu.clone());
            return;
        }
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
            None if menu.bar.is_none() => {}
            Some(item)
                if !menu.alternate.is_empty() && matches!(item.command.as_str(), MORE | BACK) =>
            {
                self.switch_context_page(menu.clone(), item.command.as_str() == BACK)
            }
            Some(item) if item.command.as_str() == "files.path_menu" => self.path_menu(menu.at),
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
        // Terminal function keys normally pass through to the shell. A
        // visible rename action owns F2 while its menu is open.
        if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
            if let Some(index) = menu
                .items
                .iter()
                .position(|item| item.command.as_str() == "term.rename_prompt")
            {
                self.run_context_entry(&menu, index);
                return;
            }
        }
        match key.code {
            KeyCode::Esc | KeyCode::Left if menu.showing_more() => {
                self.switch_context_page(menu, true)
            }
            KeyCode::Right if !menu.alternate.is_empty() && !menu.showing_more() => {
                self.switch_context_page(menu, false)
            }
            KeyCode::Left if menu.question.as_deref() == Some(tr("Copy path")) => {
                self.open_context_menu(menu.at)
            }
            KeyCode::Right
                if menu
                    .items
                    .get(menu.selected)
                    .is_some_and(|item| item.command.as_str() == "files.path_menu") =>
            {
                self.path_menu(menu.at)
            }
            KeyCode::Esc => {}
            KeyCode::Left | KeyCode::Right if menu.bar.is_some() => {
                let order = crate::menubar::ORDER;
                let count = order.len();
                let now = order.iter().position(|&i| Some(i) == menu.bar).unwrap_or(0);
                let next = if key.code == KeyCode::Left {
                    (now + count - 1) % count
                } else {
                    (now + 1) % count
                };
                self.open_menu(order[next]);
            }
            KeyCode::Up => {
                menu.move_selection(false);
                self.mode = Mode::Context(menu);
            }
            KeyCode::Down | KeyCode::Tab => {
                menu.move_selection(true);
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
                    None if menu.bar == Some(6)
                        && matches!(c, 'm' | 'e')
                        && menu
                            .items
                            .iter()
                            .any(|row| row.command.as_str() == "workspace.pick") =>
                    {
                        self.open_session_manager(if c == 'e' {
                            "session.new"
                        } else {
                            "session.manage"
                        });
                    }
                    // Not an entry: the menu closes and the key does what it does in the pane.
                    None => self.handle_normal_key(key),
                }
            }
            _ => self.handle_normal_key(key),
        }
    }

    /// A click runs the visible entry under it; the wheel moves the selection and viewport.
    pub fn click_in_context_menu(&mut self, ev: MouseEvent) {
        let Mode::Context(mut menu) = std::mem::take(&mut self.mode) else {
            return;
        };
        match ev.kind {
            MouseEventKind::ScrollUp => {
                menu.scroll_selection(false);
                self.mode = Mode::Context(menu);
            }
            MouseEventKind::ScrollDown => {
                menu.scroll_selection(true);
                self.mode = Mode::Context(menu);
            }
            MouseEventKind::Down(_) => {
                if let Some(index) = menu.row_at(self.screen, ev.column, ev.row) {
                    self.run_context_entry(&menu, index);
                }
            }
            _ => self.mode = Mode::Context(menu),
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
        assert_eq!(menu((10, 5)).area(screen), Rect::new(10, 5, 12, 4));
        assert_eq!(menu((75, 22)).area(screen), Rect::new(68, 20, 12, 4));
    }

    #[test]
    fn rows_are_found_inside_the_border_only() {
        let screen = Rect::new(0, 0, 80, 24);
        let m = menu((10, 5));
        assert_eq!(m.row_at(screen, 12, 6), Some(0));
        assert_eq!(
            m.row_at(screen, 12, 8),
            None,
            "no global palette in object menus"
        );
        assert_eq!(m.row_at(screen, 12, 5), None, "the border");
        assert_eq!(m.row_at(screen, 40, 6), None);
    }

    #[test]
    fn app_wheel_scrolls_to_a_clickable_last_item_at_all_four_corners() {
        use ratatui::crossterm::event::KeyModifiers;
        let mut app = App::new_default();
        for (w, h) in [(120, 36), (80, 24), (60, 16), (40, 12)] {
            app.screen = Rect::new(0, 0, w, h);
            for at in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
                let mut m = menu(at);
                m.items = m.items.iter().cycle().take(40).cloned().collect();
                let area = m.area(app.screen);
                assert_eq!(area.intersection(app.screen), area);
                app.mode = Mode::Context(m);
                for _ in 0..42 {
                    app.handle_mouse(MouseEvent {
                        kind: MouseEventKind::ScrollDown,
                        column: area.x + 1,
                        row: area.y + 1,
                        modifiers: KeyModifiers::NONE,
                    });
                }
                let Mode::Context(m) = &app.mode else {
                    panic!("menu closed")
                };
                assert_eq!(m.selected, m.count() - 1);
                assert_eq!(
                    m.row_at(app.screen, area.x + 1, area.bottom() - 2),
                    Some(m.selected)
                );
            }
        }
    }

    #[test]
    fn short_menu_scrolls_hit_testing_with_the_selection() {
        let screen = Rect::new(0, 0, 20, 3);
        let mut m = menu((0, 0));
        m.selected = 1;
        assert_eq!(m.first(screen), 1);
        assert_eq!(m.row_at(screen, 1, 1), Some(1));
    }

    #[test]
    fn question_answers_with_empty_commands_remain_selectable_and_clickable() {
        use ratatui::crossterm::event::KeyModifiers;

        let mut app = App::new_default();
        app.screen = Rect::new(0, 0, 80, 24);
        let answer = MenuItem {
            key: String::new(),
            label: "Not now".into(),
            command: CommandId::from(""),
        };
        let mut question = menu((4, 3));
        question.items.push(answer);
        question.selected = 1;
        question.question = Some("Install?".into());
        app.mode = Mode::Context(question);

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Context(menu) if menu.selected == 2));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Context(menu) if menu.selected == 2));

        let Mode::Context(menu) = &app.mode else {
            panic!("question closed")
        };
        let area = menu.area(app.screen);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column: area.x + 1,
            row: area.y + 3,
            modifiers: KeyModifiers::NONE,
        });
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn menu_wheel_never_selects_a_heading_at_either_boundary() {
        let heading = MenuItem {
            key: String::new(),
            label: "Heading".into(),
            command: CommandId::from(""),
        };
        let mut top = menu((0, 0));
        top.items.insert(0, heading.clone());
        top.bar = Some(0);
        top.selected = 1;
        top.scroll_selection(false);
        assert_eq!(top.selected, 1);

        let mut bottom = menu((0, 0));
        bottom.items.push(heading);
        bottom.bar = Some(0);
        bottom.selected = 1;
        bottom.scroll_selection(true);
        assert_eq!(
            bottom.selected, 3,
            "the palette after the heading is selectable"
        );
        bottom.scroll_selection(true);
        assert_eq!(bottom.selected, 3);
    }

    #[test]
    fn app_clicks_the_drawn_menu_row_before_enabled_or_hidden_hints() {
        use crate::hintbar::{self, HintsMode};
        use crate::ui;

        for hints_mode in [HintsMode::Always, HintsMode::Off] {
            let mut app = App::new_default();
            app.screen = Rect::new(0, 0, 40, 12);
            app.hint_learning.mode = hints_mode;
            let mut m = menu((0, 0));
            m.items = (0..20)
                .map(|i| MenuItem {
                    key: String::new(),
                    label: format!("long menu action item number {i} / 选项"),
                    command: CommandId::from(format!("palette.open :{i}").as_str()),
                })
                .collect();
            app.mode = Mode::Context(m.clone());

            let hint_area = ui::regions(app.screen, app.hint_row()).hint;
            let (_, targets) = hintbar::spans(&app, hint_area, 0);
            assert_eq!(targets.is_empty(), hints_mode == HintsMode::Off);
            let row = ui::regions(app.screen, true).hint.y;
            let mut columns = vec![2];
            columns.extend(targets.iter().map(|(rect, _)| rect.x));
            app.hint_targets = targets;
            app.hitmap
                .push(Rect::new(0, row, 40, 1), robotou_core::Hit::Menu(1));
            for at in [(0, 0), (0, 11), (39, 0), (39, 11)] {
                m.at = at;
                for &column in &columns {
                    let clicked = m.row_at(app.screen, column, row).unwrap();
                    assert_ne!(clicked, m.selected);
                    let mut keyboard = m.clone();
                    keyboard.selected = clicked;
                    app.mode = Mode::Context(keyboard);
                    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    let expected = format!(":{clicked}");
                    assert!(matches!(&app.mode, Mode::Palette(p) if p.text() == expected));
                    app.mode = Mode::Context(m.clone());
                    app.handle_mouse(MouseEvent {
                        kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    });
                    assert!(matches!(&app.mode, Mode::Palette(p) if p.text() == expected));
                }
            }
        }
    }
}
