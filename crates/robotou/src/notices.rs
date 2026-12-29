//! A card moves to bounded history when closed. Inspecting or dismissing
//! a notification never retries the underlying action.
use std::collections::VecDeque;
use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use robotou_core::hitmap::contains;

use crate::app::{App, DockKind, Launcher, STATUS_TTL};
use crate::modes::Mode;
use crate::statusbar::{cut_to, StatusItem, MESSAGES_KEPT};
use robotou_core::{t, PaneId};

/// A repeated notification reuses its local ID but gets a fresh timestamp.
/// A click on an older snapshot must never dismiss the new occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub session: u64,
    pub id: u64,
    pub occurred_at: Instant,
}

pub(crate) enum Action {
    Pending,
    Open(Target),
    Dismiss(Target),
}

pub(crate) struct Row {
    pub target: Target,
    pub pending: bool,
    pub text: String,
}

pub(crate) struct Notice {
    pub id: u64,
    pub text: String,
    pub important: bool,
    /// Human-readable origin captured when the notice was produced.
    pub source: String,
    /// Safe for the desktop shell. Detailed source labels can contain private file names.
    pub module: &'static str,
    /// Stable business origin used for deduplication; unlike `source`, this need not be displayed.
    source_key: String,
    pub pane: Option<PaneId>,
    pub unread: bool,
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
        origin: (&'static str, Option<PaneId>),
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
            previous.unread = true;
            previous.shown_at = None;
            return;
        }
        self.serial = self.serial.wrapping_add(1);
        let notice = Notice {
            id: self.serial,
            text: text.into(),
            important,
            source,
            module: origin.0,
            pane: origin.1,
            unread: true,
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
            notice.unread = false;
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

    pub fn unread_for(&self, module: &str) -> usize {
        self.active
            .iter()
            .filter(|n| n.unread && n.module == module)
            .count()
    }

    pub fn unread_pane(&self, pane: PaneId) -> usize {
        self.active
            .iter()
            .filter(|n| n.unread && n.pane == Some(pane))
            .count()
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

    pub(crate) fn contains(&self, target: Target) -> bool {
        self.history()
            .any(|n| n.id == target.id && n.occurred_at == target.occurred_at)
    }

    pub(crate) fn dismiss_target(&mut self, target: Target) -> bool {
        let Some(index) = self
            .active
            .iter()
            .position(|n| n.id == target.id && n.occurred_at == target.occurred_at)
        else {
            return false;
        };
        self.archive(index, Instant::now());
        true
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
            "remote.rs" | "remote_files.rs" | "remote_server.rs" => "Remote",
            "desk.rs" | "workspaces.rs" | "persist.rs" => "Sessions",
            "calendar.rs" => "Calendar",
            "sync_hub.rs" => "Sync center",
            "agent_tools.rs" | "agent.rs" | "agent_tasks.rs" => "Agent",
            "todo.rs" => "Todo",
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
        self.record_notice_at(message, important, source_key, source, module, None);
    }

    pub(crate) fn record_notice_at(
        &mut self,
        message: String,
        important: bool,
        source_key: String,
        source: String,
        module: &'static str,
        pane: Option<PaneId>,
    ) {
        let now = Instant::now();
        self.notices
            .push(&message, important, source_key, source, (module, pane), now);
        self.status = Some((message, now));
    }

    /// A notification is a reference to a component, never a command to retry.
    pub(crate) fn open_notice_source(&mut self, id: u64) {
        let target = self
            .notices
            .history()
            .find(|n| n.id == id)
            .map(|n| (n.pane, n.module));
        let Some((pane, module)) = target else {
            self.status = Some((t!("Notification no longer available"), Instant::now()));
            return;
        };
        let opened = if let Some(pane) = pane {
            self.reveal_notice_pane(pane, module)
        } else {
            self.reveal_notice_module(module)
        };
        if opened {
            if let Some(notice) = self.notices.active.iter_mut().find(|n| n.id == id) {
                notice.unread = false;
            }
        } else {
            // Unavailable and app-wide notices still offer the full, copyable details.
            self.show_messages_at(Some(id));
        }
    }

    fn reveal_notice_pane(&mut self, id: PaneId, module: &str) -> bool {
        if !self
            .panes
            .get(&id)
            .is_some_and(|p| pane_module(&p.kind()) == module)
        {
            return false;
        }
        if let Some(launcher) = self.box_of(id) {
            if launcher == Launcher::Messages {
                return false;
            }
            if let Launcher::Addon(alias) = launcher {
                if !crate::addons::launcher_for_alias(alias)
                    .is_some_and(|(addon, _)| crate::addons::is_enabled(addon.as_str()))
                {
                    return false;
                }
            }
        } else if let Some(kind) = self.docks.kind_of(id) {
            kind.set_visible(self.ws.active_tab_mut(), true);
            if kind == DockKind::Terminal {
                self.sync_terminal_size();
            }
        } else if let Some(tab) = self
            .ws
            .tabs
            .iter()
            .position(|tab| !tab.hidden && tab.layout.contains(id))
        {
            if tab != self.ws.active {
                self.ws.active = tab;
                self.after_tab_change();
            }
        } else if (id == self.docks.mail && module == "Mail")
            || (id == self.docks.db && module == "Database")
        {
            // Background panels can send a notice before their window is created.
            return self.reveal_notice_module(module);
        } else {
            return false;
        }
        self.focus_pane(id);
        self.focused_id() == id
    }

    fn reveal_notice_module(&mut self, module: &str) -> bool {
        if let Some(kind) = DockKind::ALL
            .into_iter()
            .find(|kind| pane_module(&kind.pane_kind()) == module)
        {
            return self.reveal_notice_pane(self.docks.get(kind), module);
        }
        let command = match module {
            "Sessions" => "session.manage",
            "Sync center" => "sync.center",
            #[cfg(target_os = "linux")]
            "SSH" | "Remote" => "session.connections",
            #[cfg(not(target_os = "linux"))]
            "SSH" | "Remote" => "ssh.status",
            "Database" | "Settings" => {
                self.open_modal(if module == "Database" {
                    Launcher::Db
                } else {
                    Launcher::Settings
                });
                return true;
            }
            _ => {
                let Some(descriptor) = crate::addons::descriptors()
                    .into_iter()
                    .find(|d| d.title == module && crate::addons::is_enabled(d.id.as_str()))
                else {
                    return false;
                };
                let Some(launcher) = descriptor.launchers.first() else {
                    return false;
                };
                return self
                    .activate_addon_launcher(descriptor.id.as_str(), launcher.id.as_str(), false)
                    .is_ok();
            }
        };
        self.close_modal();
        self.run_command(command, Vec::new());
        true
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
    fn notification_bubble_and_enter_reveal_the_original_hidden_dock() {
        let mut app = App::new_default();
        let files = app.docks.files;
        DockKind::Files.set_visible(app.ws.active_tab_mut(), false);
        app.process_pane_requests(
            files,
            vec![robotou_core::Request::Alert("cannot save".into())],
        );
        let mut terminal = Terminal::new(TestBackend::new(180, 32)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let rect = app
            .hitmap
            .entries
            .iter()
            .find(|(_, hit)| matches!(hit, robotou_core::hitmap::Hit::DockToggle("files")))
            .unwrap()
            .0;
        let badge = &terminal.backend().buffer()[(rect.right() - 1, rect.y)];
        assert_eq!(badge.symbol(), "1");
        assert_eq!(badge.bg, crate::ui::NOTICE_BG);
        app.show_messages();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.modal, None);
        assert_eq!(app.focused_id(), files);
        assert!(DockKind::Files.visible(app.ws.active_tab()));
        assert_eq!(app.notices.unread_for("Files"), 0);
        assert_eq!(
            app.notices.active.len(),
            1,
            "opening never dismisses alerts"
        );
        app.process_pane_requests(
            files,
            vec![robotou_core::Request::Alert("cannot save".into())],
        );
        assert_eq!(app.notices.unread_for("Files"), 1);
    }

    #[test]
    fn a_history_click_and_status_entry_follow_ids_even_after_an_arrival() {
        let mut app = App::new_default();
        let source = app.focused_id();
        app.process_pane_requests(
            source,
            vec![robotou_core::Request::Notify("one\ntwo".into())],
        );
        app.notices.dismiss();
        app.focus_pane(app.docks.files);
        app.show_messages();
        let mut terminal = Terminal::new(TestBackend::new(90, 28)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let area = crate::ui::box_panes(&app)[0].2;
        app.process_pane_requests(
            app.docks.agent,
            vec![robotou_core::Request::Alert("agent event".into())],
        );
        let mut event = robotou_core::list::click_at(area.y + 1);
        event.column = area.x + 1;
        app.handle_mouse(event);
        assert_eq!(app.focused_id(), source);
        app.run_status_item(StatusItem::Message, (0, 0));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focused_id(), app.docks.agent);
    }

    #[test]
    fn source_opens_the_existing_plugin_or_falls_back_to_details() {
        let mut app = App::new_default();
        app.open_modal(Launcher::Db);
        let db = app.focused_id();
        app.process_pane_requests(
            db,
            vec![robotou_core::Request::Alert("database busy".into())],
        );
        app.show_messages();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.modal, Some(Launcher::Db));
        assert_eq!(app.focused_id(), db);
        app.record_notice_at(
            "gone".into(),
            true,
            "gone".into(),
            "closed".into(),
            "Editor",
            Some(PaneId(999999)),
        );
        let stale = app.notices.active.back().unwrap().id;
        app.open_notice_source(stale);
        assert_eq!(app.modal, Some(Launcher::Messages));
        assert_eq!(app.notices.history().count(), 2);
    }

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
