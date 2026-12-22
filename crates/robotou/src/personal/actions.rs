//! Toolbar and overflow menu share the same commands. A menu selection only
//! supplies a key: all writes still go through the usual confirmation and checks.
use super::{view::Hit, Board, KeyCode, Planner, Schedule};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::Widget,
};
use robotou_core::{
    i18n::tr,
    list::{render_rows, ListCursor},
};
use unicode_width::UnicodeWidthStr;

type Command = (KeyCode, &'static str);
const MORE: Command = (KeyCode::Char('o'), "o More");

pub(super) struct Menu {
    commands: Vec<Command>,
    cursor: ListCursor,
}

impl<B: Board> Planner<B> {
    pub(super) fn toggle_command(&self) -> Command {
        (
            KeyCode::Char('D'),
            if self.board.completed_view() {
                "D Reopen"
            } else {
                "D Done"
            },
        )
    }

    fn commands(&self) -> Vec<Command> {
        let row = self.active_index().and_then(|i| self.rows.get(i));
        let own = row.is_some_and(|r| r.key.is_some());
        let linked = self.board.task_anchor().is_some() && crate::addons::is_enabled("todo");
        let due = linked && matches!(row.and_then(|r| r.schedule), Some(Schedule::Due(Some(_))));
        let mut commands = vec![(KeyCode::Char('n'), "n New"), (KeyCode::F(5), "F5 Sync")];
        if B::BATCH && own {
            commands.push(self.toggle_command());
        }
        for &(key, label) in B::CONTROLS {
            // Todo row actions need a task. Filtering, sorting and grouping
            // remain accessible even when a filter returns no matches.
            if B::BATCH && !own && !matches!(key, KeyCode::Char('f' | 's' | 'g')) {
                continue;
            }
            if self.board.completed_view() && matches!(key, KeyCode::Char('t' | 'z')) {
                continue;
            }
            commands.push((key, label));
        }
        if linked {
            commands.push((KeyCode::Char('+'), "+ Task"));
        }
        if due {
            commands.push((KeyCode::Char('D'), "D Done"));
        }
        if own || due {
            commands.push((KeyCode::Enter, "Enter Edit"));
        }
        if own {
            commands.push((KeyCode::Delete, "Del Delete"));
        }
        commands.push((KeyCode::Char('S'), "Shift+S Sync options"));
        commands
    }

    pub(super) fn menu(&self) -> Menu {
        let mut commands = self.commands();
        commands.extend(
            B::TABS
                .iter()
                .enumerate()
                .map(|(i, &label)| (KeyCode::Char((b'1' + i as u8) as char), label)),
        );
        Menu {
            commands,
            cursor: ListCursor::default(),
        }
    }

    pub(super) fn toolbar(&self, width: u16) -> Vec<Command> {
        let mut commands = self.commands();
        if width < 40 && B::ID == "calendar" {
            for (key, label) in &mut commands {
                if *key == KeyCode::Char('g') {
                    *label = "g Date";
                }
            }
        }
        let width = usize::from(width);
        let size = |label: &str| tr(label).width() + 2;
        if commands.iter().map(|(_, s)| size(s)).sum::<usize>() > width
            || B::TABS.iter().map(|s| size(s)).sum::<usize>() > width
        {
            let mut remaining = width.saturating_sub(size(MORE.1));
            commands.retain(|(_, s)| {
                let w = size(s);
                if w > remaining {
                    return false;
                }
                remaining -= w;
                true
            });
            commands.push(MORE);
        }
        commands
    }
}

impl Menu {
    pub(super) fn choose(&mut self, key: KeyCode) -> Option<KeyCode> {
        if self.cursor.handle_key(&key.into(), self.commands.len()) {
            None
        } else if key == KeyCode::Enter {
            Some(self.commands[self.cursor.selected].0)
        } else {
            self.commands.iter().find(|(k, _)| *k == key).map(|c| c.0)
        }
    }

    pub(super) fn draw(&mut self, area: Rect, buf: &mut Buffer, hits: &mut Vec<(Rect, Hit)>) {
        let close = tr("Esc Close");
        let x = area.width.saturating_sub(close.width() as u16);
        let accent = Style::default().fg(Color::Cyan);
        let title = format!(
            "{}  {}/{}",
            tr("Actions"),
            self.cursor.selected + 1,
            self.commands.len()
        );
        Line::styled(title, accent).render(Rect::new(area.x, area.y, x, 1), buf);
        Line::styled(close, accent).render(Rect::new(area.x + x, area.y, area.width - x, 1), buf);
        hits.push((
            Rect::new(x, 0, area.width - x, 1),
            Hit::Dialog(KeyCode::Esc),
        ));
        if area.height < 2 {
            return;
        }
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        let lines = self
            .commands
            .iter()
            .map(|&(key, label)| {
                Line::from(tr(match key {
                    KeyCode::Left => "← Previous",
                    KeyCode::Right => "→ Next",
                    _ => label,
                }))
            })
            .collect();
        render_rows(body, buf, lines, self.cursor.selected, &mut self.cursor);
        for (y, &(key, _)) in self
            .commands
            .iter()
            .skip(self.cursor.top)
            .take(self.cursor.page)
            .enumerate()
        {
            hits.push((Rect::new(0, 1 + y as u16, area.width, 1), Hit::Dialog(key)));
        }
    }
}
