//! The shell knows only the count and safe module name. Build the actual
//! inbox on the UI thread, from the live sessions, when explicitly requested.
use super::{App, Desk, Launcher, Mode};
use crate::information::Info;
use crate::notices::{Action, Target};
use robotou_core::t;
use std::time::Instant;

impl App {
    fn notification_view(&mut self) -> Option<&mut Info> {
        if self.modal != Some(Launcher::Messages) {
            return None;
        }
        let pane = self.modal_pane()?;
        (self.panes.get_mut(&pane)?.as_mut() as &mut dyn std::any::Any).downcast_mut()
    }

    fn notice_feedback(&mut self, message: String) {
        if let Some(view) = self.notification_view() {
            view.notice_feedback(message);
        } else {
            self.status = Some((message, Instant::now()));
        }
    }

    fn can_show_notifications(&self) -> bool {
        matches!(self.mode, Mode::Normal)
            && matches!(self.modal, None | Some(Launcher::Messages))
            && self.inline_image.is_none()
            && self.switch_to.is_none()
            && self.desk.request.is_none()
            && self.desk.attachment.is_none()
            && self.desk.confirmed_exit.is_none()
            && !self.desk.away()
            && !self.quit
    }

    pub(crate) fn act_on_notification(&mut self, dismiss: bool) {
        let Some(row) = self
            .notification_view()
            .and_then(|view| view.selected_notice())
        else {
            return;
        };
        let target = row.target;
        if dismiss && !row.pending {
            self.notice_feedback(t!("Already dismissed"));
            return;
        }
        if target.session != self.desk.id {
            self.desk.notification = Some(if dismiss {
                Action::Dismiss(target)
            } else {
                Action::Open(target)
            });
        } else if dismiss {
            let removed = self.notices.dismiss_target(target);
            self.finish_dismiss(target, removed);
        } else if self.notices.contains(target) {
            self.open_notice_source(target.id);
        } else {
            self.notice_feedback(t!("Notification changed. Refresh the list."));
        }
    }

    fn finish_dismiss(&mut self, target: Target, removed: bool) {
        if !removed {
            self.notice_feedback(t!("Notification changed. Refresh the list."));
        } else if let Some(view) = self.notification_view() {
            view.remove_notice(target);
        }
    }
}

impl Desk {
    #[cfg(feature = "desktop")]
    pub(crate) fn open_tray_notifications(&mut self, app: &mut App) {
        if self.exit_action.is_some() {
            return;
        }
        if !app.can_show_notifications() {
            app.notice_feedback(t!("Finish the open dialog before viewing notifications."));
            return;
        }
        if app.allow_leave_focused() && app.can_show_notifications() {
            self.show_pending(app);
        }
    }

    fn show_pending(&mut self, app: &mut App) {
        let now = Instant::now();
        let mut items = Vec::new();
        for slot in self.parked.iter_mut().chain(std::iter::once(&mut *app)) {
            for notice in &slot.notices.active {
                items.push((
                    (!notice.important, std::cmp::Reverse(notice.occurred_at)),
                    slot.notification_row(notice, now, true),
                ));
            }
            #[cfg(feature = "desktop")]
            {
                slot.notices.tray_seen_at = Some(now);
            }
        }
        items.sort_by_key(|(order, _)| *order);
        app.display_notifications(items.into_iter().map(|(_, row)| row).collect(), None, true);
    }

    /// Return a destination only for an explicit source jump. Dismissing a
    /// parked notification does not change focus, reconnect or run a command.
    pub(super) fn handle_notification(&mut self, app: &mut App, action: Action) -> Option<Target> {
        if !app.can_show_notifications() {
            app.notice_feedback(t!("Finish the open dialog before viewing notifications."));
            return None;
        }
        if matches!(action, Action::Pending) {
            self.show_pending(app);
            return None;
        }
        let selected = app.notification_view()?.selected_notice()?.target;
        match action {
            Action::Dismiss(target) if selected == target => {
                let removed = self
                    .parked
                    .iter_mut()
                    .find(|s| s.desk.id == target.session)
                    .is_some_and(|s| s.notices.dismiss_target(target));
                app.finish_dismiss(target, removed);
            }
            Action::Open(target) if selected == target => {
                let Some(other) = self
                    .parked
                    .iter_mut()
                    .find(|s| s.desk.id == target.session && s.notices.contains(target))
                else {
                    app.notice_feedback(t!("Notification changed. Refresh the list."));
                    return None;
                };
                if other.can_show_notifications()
                    && other.allow_leave_focused()
                    && other.can_show_notifications()
                {
                    return Some(target);
                }
                app.notice_feedback(t!("Finish the dialog in the source session first."));
            }
            _ => {}
        }
        None
    }
}

#[cfg(all(test, feature = "desktop"))]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use robotou_core::Request;

    fn pair() -> (Desk, App) {
        let mut app = App::new_default();
        app.session_name = "current".into();
        let mut desk = Desk::default();
        let mut other = App::new_default();
        other.session_name = "second".into();
        other.desk.attach();
        other.desk.parked = true;
        other.process_pane_requests(
            other.docks.files,
            vec![Request::Alert("check remote".into())],
        );
        desk.parked.push(other);
        desk.sync(&mut app);
        app.notify("current info");
        (desk, app)
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn tray_inbox_dismisses_only_the_selected_occurrence_without_switching() {
        let (mut desk, mut app) = pair();
        assert_eq!(desk.tray_notices(&app).count(), 2);
        let session = app.desk.id;
        let original = app.focused_id();
        assert_eq!(
            app.notices.active[0].id,
            desk.parked[0].notices.active[0].id
        );
        desk.open_tray_notifications(&mut app);
        let row = app.notification_view().unwrap().selected_notice().unwrap();
        assert!(row.text.starts_with("second"));
        assert!(row.text.contains("check remote"));
        assert_eq!(desk.tray_notices(&app).count(), 0);
        assert_eq!(desk.parked[0].notices.active.len(), 1);
        key(&mut app, KeyCode::Delete);
        desk.poll(&mut app);
        assert_eq!(app.desk.id, session);
        assert!(desk.parked[0].notices.active.is_empty());
        assert!(desk.parked[0]
            .notices
            .history()
            .next()
            .unwrap()
            .closed_at
            .is_some());
        assert_eq!(app.notices.active[0].text, "current info");
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.focused_id(), original);
    }

    #[test]
    fn tray_inbox_enter_follows_the_source_in_the_right_session() {
        let (mut desk, mut app) = pair();
        let other = desk.parked[0].desk.id;
        desk.open_tray_notifications(&mut app);
        key(&mut app, KeyCode::Enter);
        desk.poll(&mut app);
        assert_eq!(app.desk.id, other);
        assert_eq!(app.focused_id(), app.docks.files);
        assert_eq!(app.modal, None);
        assert!(!app.notices.active[0].unread);
        assert!(desk.parked[0].notices.active[0].unread);
    }

    #[test]
    fn a_repeat_is_new_even_with_the_same_session_and_notice_id() {
        let (mut desk, mut app) = pair();
        desk.open_tray_notifications(&mut app);
        let other = &mut desk.parked[0];
        other.process_pane_requests(
            other.docks.files,
            vec![Request::Alert("check remote".into())],
        );
        assert_eq!(other.notices.active.len(), 1);
        key(&mut app, KeyCode::Delete);
        desk.poll(&mut app);
        assert_eq!(desk.tray_notices(&app).count(), 1);
        key(&mut app, KeyCode::F(5));
        desk.poll(&mut app);
        assert_eq!(desk.tray_notices(&app).count(), 0);
        key(&mut app, KeyCode::Delete);
        desk.poll(&mut app);
        assert!(desk.parked[0].notices.active.is_empty());
    }

    #[test]
    fn tray_does_not_replace_confirmations_or_settings_or_target_another_slot() {
        let (mut desk, mut app) = pair();
        desk.request_exit(&mut app);
        desk.open_tray_notifications(&mut app);
        assert!(matches!(app.mode, Mode::Confirm(_)));
        assert_eq!(desk.tray_notices(&app).count(), 2);
        key(&mut app, KeyCode::Esc);
        app.open_modal(Launcher::Settings);
        desk.open_tray_notifications(&mut app);
        assert_eq!(app.modal, Some(Launcher::Settings));
        assert_eq!(desk.tray_notices(&app).count(), 2);
        app.close_modal();
        desk.open_tray_notifications(&mut app);
        let session = app.desk.id;
        desk.parked[0].open_modal(Launcher::Settings);
        key(&mut app, KeyCode::Enter);
        desk.poll(&mut app);
        assert_eq!(session, app.desk.id);
        assert_eq!(desk.parked[0].modal, Some(Launcher::Settings));
        desk.parked.clear();
        key(&mut app, KeyCode::Delete);
        desk.poll(&mut app);
        assert_eq!(app.notices.active[0].text, "current info");
    }

    #[test]
    fn mouse_dismiss_in_a_narrow_inbox_preserves_new_arrivals_and_history() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut desk, mut app) = pair();
        let session = app.desk.id;
        desk.open_tray_notifications(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(36, 20)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let area = crate::ui::box_panes(&app)[0].2;
        app.alert("new after render");
        let mut event = robotou_core::list::click_at(area.y);
        event.column = area.right() - 2;
        app.handle_mouse(event);
        desk.poll(&mut app);
        assert_eq!(session, app.desk.id);
        assert!(desk.parked[0].notices.active.is_empty());
        assert_eq!(app.notices.active.len(), 2);
        assert_eq!(desk.tray_notices(&app).count(), 1);
        key(&mut app, KeyCode::F(5));
        desk.poll(&mut app);
        let row = app.notification_view().unwrap().selected_notice().unwrap();
        assert!(row.text.contains("new after render"));
        app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Delete,
            KeyModifiers::NONE,
            ratatui::crossterm::event::KeyEventKind::Repeat,
        ));
        assert_eq!(app.notices.active.len(), 2);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Delete);
        assert_eq!(app.notices.active.len(), 1);
        assert_eq!(app.notices.active[0].text, "new after render");
        app.show_messages();
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Delete);
        assert_eq!(app.notices.active.len(), 1);
        assert_eq!(app.notices.history().count(), 2);
    }
}
