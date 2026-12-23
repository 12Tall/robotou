//! A card moves to bounded history when closed. Inspecting or dismissing
//! a notification never retries the underlying action.
use std::collections::VecDeque;
use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use robotou_core::hitmap::contains;

use crate::app::{App, STATUS_TTL};
use crate::modes::Mode;
use crate::statusbar::{cut_to, StatusItem, MESSAGES_KEPT};

pub(crate) struct Notice {
    pub id: u64,
    pub text: String,
    pub important: bool,
    /// Human-readable origin captured when the notice was produced.
    pub source: String,
    /// Safe for the desktop shell. Detailed source labels can contain private file names.
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub module: &'static str,
    /// Stable business origin used for deduplication; unlike `source`, this need not be displayed.
    source_key: String,
    pub occurred_at: Instant,
    pub closed_at: Option<Instant>,
    shown_at: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Notices {
    pub active: VecDeque<Notice>,
    closed: VecDeque<Notice>,
    serial: u64,
    #[cfg(feature = "desktop")]
    pub tray_seen_at: Option<Instant>,
    // Hit-test against the last painted frame, not a queue that might have changed.
    targets: Vec<(Rect, u64)>,
}

impl Notices {
    fn push(
        &mut self,
        text: &str,
        important: bool,
        source_key: String,
        source: String,
        module: &'static str,
        now: Instant,
    ) {
        if text.trim().is_empty() {
            return;
        }
        if let Some(previous) = self
            .active
            .iter_mut()
            .find(|n| n.text == text && n.important == important && n.source_key == source_key)
        {
            previous.occurred_at = now;
            previous.shown_at = None;
            return;
        }
        self.serial = self.serial.wrapping_add(1);
        let notice = Notice {
            id: self.serial,
            text: text.into(),
            important,
            source,
            module,
            source_key,
            occurred_at: now,
            closed_at: None,
            shown_at: None,
        };
        if important {
            let first_info = self.active.partition_point(|n| n.important);
            self.active.insert(first_info, notice);
        } else {
            self.active.push_back(notice);
        }
        if self.active.len() > MESSAGES_KEPT {
            // Only transient cards are capacity-limited. A distinct unresolved
            // alert remains pending until explicitly dismissed, even above 50.
            let first_info = self.active.partition_point(|n| n.important);
            self.archive(first_info, now);
        }
    }

    fn archive(&mut self, index: usize, now: Instant) {
        if let Some(mut notice) = self.active.remove(index) {
            notice.closed_at = Some(now);
            self.closed.push_back(notice);
            if self.closed.len() > MESSAGES_KEPT {
                self.closed.pop_front();
            }
        }
    }

    pub fn history(&self) -> impl Iterator<Item = &Notice> {
        self.active.iter().chain(self.closed.iter().rev())
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        let n = self.active.len();
        let first_info = self.active.partition_point(|n| n.important);
        for i in (first_info..n).rev() {
            let notice = &self.active[i];
            if !notice.important
                && notice
                    .shown_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= STATUS_TTL)
            {
                self.archive(i, now);
            }
        }
        self.active.len() != n
    }

    pub(crate) fn visible_area(&self) -> Option<Rect> {
        self.targets
            .iter()
            .map(|(rect, _)| *rect)
            .reduce(Rect::union)
    }

    pub fn badge(&self) -> Option<String> {
        let first = self.active.front()?;
        let symbol = if first.important { "!" } else { "i" };
        Some(format!(" {symbol}{} ", self.active.len()))
    }

    pub fn clear(&mut self) {
        self.active.clear();
        self.closed.clear();
        self.targets.clear();
    }

    pub fn dismiss(&mut self) {
        self.archive(0, Instant::now());
    }
}

pub(crate) fn pane_module(kind: &robotou_core::PaneKind) -> &'static str {
    match kind.context() {
        "mail" | "mailpanel" => "Mail",
        "otp" => "OTP",
        "sql" | "db" => "Database",
        "terminal" => "Terminal",
        "agent" => "Agent",
        "editor" | "replace" | "usages" | "problems" => "Editor",
        "git" | "history" => "Git",
        "files" => "Files",
        "browser" => "Web",
        "preview" => "Preview",
        "debug" => "Debug",
        "settings" => "Settings",
        "sessions" => "Sessions",
        alias => crate::addons::launcher_chrome(alias).map_or("Workspace", |(_, title)| title),
    }
}

impl App {
    #[track_caller]
    pub fn notify(&mut self, message: impl Into<String>) {
        self.record_notice(message.into(), false);
    }

    /// A background suggestion belongs in the notification queue, not in the
    /// synchronous result slot of a foreground command finishing on this tick.
    #[track_caller]
    pub(crate) fn suggest_in_background(&mut self, message: String) {
        let foreground = self.status.take();
        self.notify(message);
        self.status = foreground;
    }

    /// Use at the error source rather than guessing severity from translated text.
    #[track_caller]
    pub(crate) fn alert(&mut self, message: impl Into<String>) {
        self.record_notice(message.into(), true);
    }

    #[track_caller]
    fn record_notice(&mut self, message: String, important: bool) {
        let caller = std::panic::Location::caller();
        let file = caller.file().rsplit(['/', '\\']).next().unwrap_or_default();
        let source = format!("{file}:{}", caller.line());
        let module = match file {
            "remote.rs" | "remote_files.rs" => "Remote",
            "desk.rs" | "workspaces.rs" | "persist.rs" => "Sessions",
            "calendar.rs" => "Calendar",
            "sync_hub.rs" => "Sync center",
            "agent_tools.rs" => "Agent",
            "term_sessions.rs" => "Terminal",
            _ => "Workspace",
        };
        self.record_notice_from(message, important, source.clone(), source, module);
    }

    pub(crate) fn record_notice_from(
        &mut self,
        message: String,
        important: bool,
        source_key: String,
        source: String,
        module: &'static str,
    ) {
        let now = Instant::now();
        self.notices
            .push(&message, important, source_key, source, module, now);
        self.status = Some((message, now));
    }

    pub(crate) fn click_notice(&mut self, x: u16, y: u16) -> bool {
        let Some(&(area, id)) = self
            .notices
            .targets
            .iter()
            .find(|(rect, _)| contains(*rect, x, y))
        else {
            return false;
        };
        if y == area.y && x >= area.right().saturating_sub(3) {
            if let Some(index) = self.notices.active.iter().position(|n| n.id == id) {
                self.notices.archive(index, Instant::now());
            }
        } else {
            self.run_status_item(StatusItem::Message, (x, y));
        }
        true
    }
}

/// Cards grow down from a fixed corner below the pane header. A modal, input
/// popup or caret in that corner takes precedence; the status badge remains.
pub(crate) fn render(frame: &mut Frame, body: Rect, app: &mut App, caret: Option<(u16, u16)>) {
    app.notices.targets.clear();
    if app.notices.active.is_empty()
        || !matches!(app.mode, Mode::Normal)
        || app.modal.is_some()
        || app
            .hover
            .as_ref()
            .and_then(|h| h.shown.as_ref())
            .is_some_and(|lines| !lines.is_empty())
        || body.width < 18
        || body.height < 4
        || app
            .panes
            .get(&app.focused_id())
            .is_some_and(|p| p.wants_esc())
    {
        return;
    }
    let width = (body.width - body.width / 3).clamp(28, 64).min(body.width);
    let x = body.right() - width;
    let mut y = body.y + 1;
    let bottom = y + (body.height / 3).clamp(1, 6);
    let now = Instant::now();
    for notice in app.notices.active.iter_mut().take(3) {
        if y >= bottom {
            break;
        }
        let cols = usize::from(width - 7);
        let text: Vec<_> = notice.text.chars().take(cols * 2 + 1).collect();
        let rows = crate::cmdbar::rows(&text, cols);
        let height = (rows.len() as u16).min(2).min(bottom - y);
        let area = Rect::new(x, y, width, height);
        if caret.is_some_and(|(cx, cy)| contains(area, cx, cy)) {
            break;
        }
        frame.render_widget(ratatui::widgets::Clear, area);
        // A modal or a queue of important alerts may have kept this card off screen.
        notice.shown_at.get_or_insert(now);
        let (icon, color) = if notice.important {
            ("!", Color::Yellow)
        } else {
            ("i", Color::Cyan)
        };
        let style = Style::default().fg(Color::Black).bg(color);
        for (i, range) in rows.iter().take(height as usize).enumerate() {
            let line: String = text[range.clone()].iter().collect();
            let line = if i + 1 == height as usize && rows.len() > i + 1 {
                format!("{}…", cut_to(&line, cols - 1).trim_end_matches('…'))
            } else {
                line
            };
            let prefix = if i == 0 { icon } else { " " };
            let row = Rect::new(x, y + i as u16, width, 1);
            frame.render_widget(
                Paragraph::new(format!(" {prefix}  {line}")).style(style),
                row,
            );
        }
        frame.render_widget(
            Paragraph::new(" × ").style(style.add_modifier(Modifier::BOLD)),
            Rect::new(area.right() - 3, y, 3, 1),
        );
        app.notices.targets.push((area, notice.id));
        y = area.bottom();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn success_does_not_replace_or_expire_a_failure() {
        let mut app = App::new_default();
        app.notify("saved first");
        let offline = |app: &mut App| app.alert("offline");
        offline(&mut app);
        app.notify("saved again");
        offline(&mut app);
        assert_eq!(app.notices.active.len(), 3);
        assert_eq!(app.notices.active[0].text, "offline");
        assert!(!app.notices.expire(Instant::now() + STATUS_TTL));
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(app.notices.expire(Instant::now() + STATUS_TTL));
        assert_eq!(app.notices.active.len(), 1);
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let rect = app.notices.targets[0].0;
        assert_eq!(rect.right(), 60);
        assert_eq!(
            rect.y,
            crate::ui::workspace_regions(app.screen, &app).body.y + 1
        );
        assert!(app.click_notice(rect.right() - 2, rect.y));
        assert!(app.notices.active.is_empty());
        assert_eq!(app.notices.history().count(), 3);
        app.alert("offline again");
        app.handle_key(KeyEvent::new(
            KeyCode::Char('M'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert!(app.notices.active.is_empty());
        assert_eq!(app.notices.history().count(), 4);
    }

    #[test]
    fn alerts_remain_traceable_when_sources_repeat_and_the_queue_fills() {
        let mut app = App::new_default();
        app.alert("offline");
        app.alert("offline");
        let first = &app.notices.active[0];
        let second = &app.notices.active[1];
        assert_ne!(first.source, second.source);
        assert_ne!(first.id, second.id);
        for i in 0..MESSAGES_KEPT {
            app.alert(format!("failure {i}"));
        }
        for i in 0..MESSAGES_KEPT {
            app.notify(format!("success {i}"));
        }
        assert_eq!(app.notices.active.len(), MESSAGES_KEPT + 2);
        assert_eq!(app.notices.badge().unwrap().trim(), "!52");
        assert!(app.notices.active.iter().all(|n| n.important));
        let id = app.notices.active[0].id;
        app.notices.dismiss();
        assert!(app
            .notices
            .history()
            .any(|n| n.id == id && n.closed_at.is_some()));
        app.run_status_item(StatusItem::Message, (0, 0));
        let Mode::Context(menu) = &app.mode else {
            panic!()
        };
        assert!(menu.items.iter().any(|i| i.label.contains("failure 1")));
        for notice in &app.notices.active {
            assert!(menu
                .items
                .iter()
                .any(|item| item.label.contains(&format!("#{} ", notice.id))
                    && item.label.contains(&notice.text)));
        }
    }

    #[test]
    fn the_second_row_of_an_alert_is_not_a_close_button() {
        let mut app = App::new_default();
        app.alert("失败\n请检查文件");
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let rect = app.notices.targets[0].0;
        assert_eq!(rect.height, 2);
        assert!(app.click_notice(rect.right() - 2, rect.y + 1));
        assert_eq!(app.notices.active.len(), 1);
    }

    #[test]
    fn a_modal_or_input_at_the_anchor_keeps_the_notice_out_of_the_way() {
        let mut app = App::new_default();
        app.alert("长消息".repeat(80));
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        let body = Rect::new(0, 1, 40, 8);
        terminal
            .draw(|f| render(f, body, &mut app, Some((35, 2))))
            .unwrap();
        assert!(app.notices.targets.is_empty());
        app.open_palette(">");
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(app.notices.targets.is_empty());
        assert_eq!(app.notices.badge().unwrap().trim(), "!1");
    }
}
