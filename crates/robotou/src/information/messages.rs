//! Snapshot the IDs and full text together. A late arrival or an expired card
//! must never redirect a click or copy a different notification.
use super::*;
use robotou_core::clipboard::{copied_note, Clipboard};
use robotou_core::i18n::tr;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Messages {
    items: Vec<Row>,
    selected: usize,
    offset: usize,
    starts: Vec<usize>,
    width: u16,
    height: usize,
    reveal: bool,
    hits: Vec<(Rect, usize, Rect, Rect)>,
    refresh: Rect,
    pub(super) feedback: Option<String>,
    pub(super) all_sessions: bool,
}

impl Messages {
    pub(super) fn new(items: Vec<Row>, selected: Option<u64>, all_sessions: bool) -> Self {
        let index = items
            .iter()
            .position(|r| Some(r.target.id) == selected)
            .unwrap_or(0);
        Self {
            items,
            all_sessions,
            selected: index,
            reveal: true,
            feedback: selected.map(|_| t!("Source unavailable. Copy the details here.")),
            ..Default::default()
        }
    }

    pub(super) fn selected_row(&self) -> Option<&Row> {
        self.items.get(self.selected)
    }
    pub(super) fn remove(&mut self, target: Target) {
        if self.selected_row().is_some_and(|r| r.target == target) {
            self.items.remove(self.selected);
            self.selected = self.selected.min(self.items.len().saturating_sub(1));
            self.starts.clear();
            self.hits.clear();
            self.reveal = true;
            self.feedback = Some(t!("Dismissed"));
        }
    }

    fn copy(&mut self, clipboard: &mut Clipboard) {
        if let Some(row) = self.selected_row() {
            let result = clipboard.set(&row.text);
            self.feedback = Some(t!("Notification copied") + &copied_note(result));
        }
    }

    fn scroll(&mut self, by: isize) {
        let max = self
            .starts
            .last()
            .copied()
            .unwrap_or(0)
            .saturating_sub(self.height);
        self.offset = self.offset.saturating_add_signed(by).min(max);
        self.selected = self
            .starts
            .partition_point(|&y| y <= self.offset)
            .saturating_sub(1);
        self.reveal = false;
        self.feedback = None;
    }

    fn refresh(&self, ctx: &mut Ctx) {
        ctx.run(
            if self.all_sessions {
                "messages.pending"
            } else {
                "messages.show"
            },
            vec![],
        );
    }

    pub(super) fn key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.code == K::F(5) {
            self.refresh(ctx);
            return Handled::Yes;
        }
        if self.items.is_empty() {
            return Handled::No;
        }
        let last = self.items.len() - 1;
        match key.code {
            _ if robotou_core::keymap::control(&key, 'c') => self.copy(&mut Clipboard::new()),
            K::Enter | K::Delete if key.kind != ratatui::crossterm::event::KeyEventKind::Press => {}
            K::Enter => ctx.run("messages.open", vec![]),
            K::Delete => ctx.run("messages.dismiss", vec![]),
            K::PageDown => self.scroll(self.height.max(1) as isize),
            K::PageUp => self.scroll(-(self.height.max(1) as isize)),
            code => {
                self.selected = match code {
                    K::Home => 0,
                    K::End => last,
                    K::Up | K::BackTab => self.selected.saturating_sub(1),
                    K::Down | K::Tab => (self.selected + 1).min(last),
                    _ => return Handled::No,
                };
                self.reveal = true;
                self.feedback = None;
            }
        }
        Handled::Yes
    }

    pub(super) fn mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        match ev.kind {
            Mouse::ScrollUp => self.scroll(-2),
            Mouse::ScrollDown => self.scroll(2),
            Mouse::Down(MouseButton::Left) => {
                let at = (ev.column, ev.row).into();
                if self.refresh.contains(at) {
                    self.refresh(ctx);
                    return Handled::Yes;
                }
                let Some(&(_, index, button, dismiss)) =
                    self.hits.iter().find(|(rect, ..)| rect.contains(at))
                else {
                    return Handled::No;
                };
                self.selected = index;
                if button.contains(at) {
                    self.copy(&mut Clipboard::new())
                } else if dismiss.contains(at) {
                    ctx.run("messages.dismiss", vec![])
                } else {
                    ctx.run("messages.open", vec![])
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        self.hits.clear();
        self.refresh = Rect::default();
        if area.height > 1 {
            let refresh = format!(" {} ", tr("Refresh"));
            let width = (refresh.width() as u16).min(area.width);
            self.refresh = Rect::new(area.width - width, area.height - 1, width, 1);
            let count = format!(
                "{} / {}",
                if self.items.is_empty() {
                    0
                } else {
                    self.selected + 1
                },
                self.items.len()
            );
            buf.set_stringn(
                area.x,
                area.bottom() - 1,
                self.feedback.as_deref().unwrap_or(&count),
                (area.width - width).into(),
                Style::default().fg(Color::Cyan),
            );
            buf.set_stringn(
                area.x + self.refresh.x,
                area.bottom() - 1,
                refresh,
                width.into(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        }
        if self.items.is_empty() {
            buf.set_stringn(
                area.x,
                area.y,
                if self.all_sessions {
                    tr("No pending notifications. Esc to return.")
                } else {
                    tr("No messages yet.")
                },
                area.width.into(),
                Style::default(),
            );
            return;
        }
        let copy = format!(" {} ", tr("Copy"));
        let button = (copy.width() as u16).min(area.width.saturating_sub(4));
        let dismiss = if area.width >= 32 {
            format!(" {} ", tr("Dismiss"))
        } else {
            " × ".into()
        };
        let action_width = if self.items.iter().any(|r| r.pending) {
            (dismiss.width() as u16).min(area.width.saturating_sub(button + 4))
        } else {
            0
        };
        let width = area.width - button - action_width;
        let height = usize::from(area.height.saturating_sub(1).max(1));
        fn card(text: &str) -> Paragraph<'_> {
            Paragraph::new(text).wrap(Wrap { trim: false })
        }
        if self.width != width || self.starts.is_empty() {
            self.width = width;
            self.reveal = true;
            self.starts.clear();
            self.starts.push(0);
            for row in &self.items {
                let next = self.starts.last().copied().unwrap_or(0)
                    + card(&row.text).line_count(width).max(1);
                self.starts.push(next);
            }
        }
        if std::mem::take(&mut self.reveal) || height != self.height {
            self.offset = self
                .offset
                .max(self.starts[self.selected + 1].saturating_sub(height))
                .min(self.starts[self.selected]);
        }
        self.height = height;
        self.offset = self
            .offset
            .min(self.starts[self.items.len()].saturating_sub(height));
        for (index, row) in self.items.iter().enumerate() {
            let start = self.starts[index];
            let end = self.starts[index + 1];
            if end <= self.offset {
                continue;
            }
            if start >= self.offset + height {
                break;
            }
            let y = start.saturating_sub(self.offset) as u16;
            let rows = (end.min(self.offset + height) - start.max(self.offset)) as u16;
            let rect = Rect::new(0, y, area.width, rows);
            let action = Rect::new(width, y, button, 1);
            let close = Rect::new(
                width + button,
                y,
                if row.pending { action_width } else { 0 },
                1,
            );
            self.hits.push((rect, index, action, close));
            if close.width > 0 {
                buf.set_stringn(
                    area.x + close.x,
                    area.y + y,
                    &dismiss,
                    close.width.into(),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                );
            }
            let style = if self.selected == index {
                Style::default().bg(Color::Rgb(36, 64, 89)).fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };
            let body = Rect::new(area.x, area.y + y, width, rows);
            buf.set_style(body, style);
            card(&row.text)
                .scroll((
                    self.offset.saturating_sub(start).min(u16::MAX as usize) as u16,
                    0,
                ))
                .style(style)
                .render(body, buf);
            if button > 0 {
                buf.set_stringn(
                    area.x + width,
                    area.y + y,
                    &copy,
                    button.into(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_preserves_the_selected_full_notice_after_wrapping_and_scrolling() {
        let detail = format!("Files · Alert · pane 7\n{}\nlast line", "路径".repeat(110));
        let row = |id, text| Row {
            target: Target {
                session: 1,
                id,
                occurred_at: std::time::Instant::now(),
            },
            text,
            pending: true,
        };
        let mut list = Messages::new(
            vec![row(7, "first".into()), row(9, detail.clone())],
            None,
            false,
        );
        let mut ctx = Ctx::new();
        let area = Rect::new(3, 1, 27, 7);
        let mut buf = Buffer::empty(area);
        list.render(area, &mut buf);
        list.key(K::Down.into(), &mut ctx);
        list.render(area, &mut buf);
        list.key(K::PageDown.into(), &mut ctx);
        list.render(area, &mut buf);
        assert_eq!(list.hits[0].1, 1);
        let mut clipboard = Clipboard::internal_only();
        list.copy(&mut clipboard);
        assert_eq!(clipboard.get(), Some(detail));
        assert!(ctx.take_requests().is_empty());
    }
}
