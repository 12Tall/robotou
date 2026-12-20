//! An input owner and parked workspaces. A parked App retains its lock, channels, panes and
//! unsaved edits; no document or terminal input crosses a slot boundary.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use robotou_core::{t, MenuItem};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, BoxArea, Launcher};
use crate::context_menu::ContextMenu;
use crate::modes::Mode;
use crate::persist::Reopen;
use crate::workspaces::{self, Switch};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tab {
    pub id: u64,
    pub name: String,
    pub label: String,
    pub place: String,
    jobs: Vec<String>,
    alerts: Vec<String>,
}

#[derive(Default)]
pub(crate) struct State {
    pub id: u64,
    pub parked: bool,
    #[cfg(any(target_os = "linux", windows))]
    pub display: crate::resident::Attachment,
    #[cfg(any(target_os = "linux", windows))]
    pub drafts: Option<crate::drafts::Recovery>,
    // Two named sessions can refer to the same cache journal. Only one may own
    // its unsent copies at a time, including while parked or during a reconnect.
    cache_owners: Arc<Mutex<HashMap<PathBuf, Weak<()>>>>,
    pub cache: Option<Arc<()>>,
    pub tabs: Vec<Tab>,
    hits: Vec<(Rect, u64)>,
    pub request: Option<u64>,
    pub clipboard: Option<crate::file_actions::FileClipboard>,
    after: Option<&'static str>,
    #[cfg(target_os = "linux")]
    live: crate::live::Owner,
}

impl State {
    pub fn claim_cache(&self, path: &Path) -> Result<Arc<()>, String> {
        let mut owners = self.cache_owners.lock().unwrap_or_else(|e| e.into_inner());
        owners.retain(|_, owner| owner.strong_count() != 0);
        if let Some(owner) = owners.get(path).and_then(Weak::upgrade) {
            if !self
                .cache
                .as_ref()
                .is_some_and(|mine| Arc::ptr_eq(mine, &owner))
            {
                return Err(t!("that workspace is open"));
            }
            return Ok(owner);
        }
        let owner = Arc::new(());
        owners.insert(path.to_owned(), Arc::downgrade(&owner));
        Ok(owner)
    }

    pub fn attached(&self) -> bool {
        self.id != 0
    }

    fn attach(&mut self) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if !self.attached() {
            self.id = NEXT.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn focus_named(&mut self, name: &str) -> bool {
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.name.eq_ignore_ascii_case(name))
        else {
            return false;
        };
        self.request = Some(tab.id);
        true
    }

    pub fn cycle(&mut self, forward: bool) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == self.id) else {
            return;
        };
        let len = self.tabs.len();
        self.request = Some(
            self.tabs[if forward {
                (index + 1) % len
            } else {
                (index + len - 1) % len
            }]
            .id,
        );
    }

    pub fn has_bar(&self, screen: Rect) -> bool {
        self.tabs.len() > 1 && screen.height >= 8 && screen.width >= 16
    }

    pub fn render(&mut self, frame: &mut Frame) {
        self.hits.clear();
        let area = frame.area();
        if !self.has_bar(area) {
            return;
        }
        let width = area.width.saturating_sub(4);
        let visible = (width as usize / 12).max(1).min(self.tabs.len());
        let active = self.tabs.iter().position(|t| t.id == self.id).unwrap_or(0);
        let start = active
            .saturating_sub(visible / 2)
            .min(self.tabs.len() - visible);
        let cell = width / visible as u16;
        for (i, tab) in self.tabs.iter().skip(start).take(visible).enumerate() {
            let rect = Rect::new(area.x + i as u16 * cell, area.y + 1, cell, 1);
            let style = if tab.id == self.id {
                Style::default()
                    .bg(Color::Cyan)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else if !tab.alerts.is_empty() {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Gray)
            };
            let mut text = format!(" {} ", tab.label);
            if text.width() > cell as usize {
                text = format!(" {}", tab.label);
            }
            frame.render_widget(Paragraph::new(text).style(style), rect);
            self.hits.push((rect, tab.id));
        }
        let plus = Rect::new(area.right() - 4, area.y + 1, 4, 1);
        frame.render_widget(Paragraph::new(" + "), plus);
        self.hits.push((plus, 0));
    }
}

impl App {
    fn tab_summary(&self) -> Tab {
        let place = self.workspace_place();
        let name = self.session_name.clone();
        let short = if workspaces::is_folder_session(&name) {
            crate::workspace_title(&place)
        } else {
            name.clone()
        };
        let state = if self.remote.opening_outstanding() {
            "◌"
        } else if self.remote.workspace.is_some() {
            "⇄"
        } else if self.session_reopen.is_some() {
            "!"
        } else {
            "⌂"
        };
        let jobs: Vec<_> = self.job_views().into_iter().map(|job| job.title).collect();
        let alerts: Vec<_> = self
            .notices
            .active
            .iter()
            .filter(|n| n.important)
            .map(|n| n.text.clone())
            .collect();
        let mut label = format!("{state} {short}");
        if !self.unsaved_files().is_empty() {
            label.push('*');
        }
        if !jobs.is_empty() {
            label.push_str(&format!(" ⟳{}", jobs.len()));
        }
        if !alerts.is_empty() {
            label.push_str(&format!(" !{}", alerts.len()));
        }
        Tab {
            id: self.desk.id,
            name,
            label,
            place: place.label(),
            jobs,
            alerts,
        }
    }

    pub(crate) fn running_menu(&mut self, activity: bool) {
        let mut items = Vec::new();
        for tab in &self.desk.tabs {
            let mut row = |label: String, action: &str| {
                items.push(MenuItem {
                    key: String::new(),
                    label,
                    command: format!("session.focus {} {action}", tab.id).as_str().into(),
                })
            };
            if activity {
                for job in &tab.jobs {
                    row(format!("{} · {job}", tab.name), "jobs");
                }
                for notice in &tab.alerts {
                    row(format!("{} · {notice}", tab.name), "messages");
                }
            } else {
                row(format!("{} · {}", tab.label, tab.place), "open");
            }
        }
        if activity && items.is_empty() {
            self.open_jobs();
            return;
        }
        if !activity {
            items.push(MenuItem {
                key: "+".into(),
                label: "New session".into(),
                command: "session.new_prompt".into(),
            });
        }
        self.mode = Mode::Context(ContextMenu {
            items,
            at: (1, 2),
            question: Some(if activity {
                t!("Workspace activity")
            } else {
                t!("Running sessions")
            }),
            ..Default::default()
        });
    }

    pub(crate) fn request_slot(&mut self, id: u64, action: Option<&str>) {
        if self.desk.tabs.iter().any(|tab| tab.id == id) {
            self.desk.request = Some(id);
            self.desk.after = match action {
                Some("jobs") => Some("jobs.list"),
                Some("messages") => Some("messages.show"),
                _ => None,
            };
        }
    }

    pub(crate) fn desk_mouse(&mut self, ev: MouseEvent) -> bool {
        if !matches!(self.mode, Mode::Normal) || self.modal.is_some() {
            return false;
        }
        let Some(&(_, id)) = self
            .desk
            .hits
            .iter()
            .find(|(area, _)| robotou_core::hitmap::contains(*area, ev.column, ev.row))
        else {
            return false;
        };
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) if id == 0 => self.open_workspace_picker(),
            MouseEventKind::Down(MouseButton::Left) => self.request_slot(id, None),
            MouseEventKind::Down(MouseButton::Right) => self.running_menu(false),
            MouseEventKind::ScrollUp => self.desk.cycle(false),
            MouseEventKind::ScrollDown => self.desk.cycle(true),
            _ => {}
        }
        true
    }

    pub(crate) fn tick_slot(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        let changed = {
            let mut live = std::mem::take(&mut self.desk.live);
            let changed = live.tick(self);
            self.desk.live = live;
            changed
        };
        #[cfg(not(target_os = "linux"))]
        let changed = false;
        #[cfg(any(target_os = "linux", windows))]
        let changed = changed | self.poll_drafts();
        self.tick() | changed
    }
}

#[derive(Default)]
pub(crate) struct Desk {
    #[cfg(any(target_os = "linux", windows))]
    pub instance: Option<crate::instance::Instance>,
    parked: Vec<App>,
    pub(crate) sync: Option<crate::sync_hub::Hub>,
    next_tick: Option<Instant>,
}

impl Desk {
    pub(crate) fn start_sync(&mut self) {
        self.sync = Some(crate::sync_hub::Hub::new());
    }

    #[cfg(any(target_os = "linux", windows))]
    pub fn disconnect_display(&mut self, app: &mut App) {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.desk.display = crate::resident::Attachment::Detached;
        if let Some(instance) = &mut self.instance {
            instance.cancel_pending();
        }
        // Cancel pending confirmations and partially typed SSH logins on display loss.
        // Lock before the next client can request a frame, even if a vault job is pending.
        robotou_vault::Keyring::shared().hold();
        for slot in self.parked.iter_mut().chain(std::iter::once(app)) {
            slot.set_application_focused(false);
            slot.preview_window = None;
            if matches!(slot.mode, Mode::Password(_) | Mode::Confirm(_)) {
                slot.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
            slot.quit_armed = false;
            slot.workspace_switch_armed = false;
            if let Err(error) = slot.save_now() {
                slot.alert(t!("save failed: {err}", err = error));
            }
        }
    }

    pub fn sync(&self, app: &mut App) -> bool {
        app.desk.attach();
        let mut tabs: Vec<_> = self
            .parked
            .iter()
            .chain(std::iter::once(&*app))
            .map(App::tab_summary)
            .collect();
        tabs.sort_by_key(|tab| tab.id);
        if app.desk.tabs == tabs {
            return false;
        }
        app.desk.tabs = tabs;
        true
    }

    fn activate(&mut self, app: &mut App, mut next: App, close: bool) {
        app.preview_window = None;
        next.desk.parked = false;
        app.desk.parked = true;
        if let Some(hub) = &self.sync {
            hub.manage_mail(app, false);
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            next.desk.display = app.desk.display;
        }
        let focused = app.application_focused();
        app.set_application_focused(false);
        app.close_modal();
        // The OTP box is process-wide, ephemeral and always a single leaf. Transfer the live
        // pane (including its idle timer), never serialize or clone the unlocked contents.
        if let Some(area) = app.boxes.remove(&Launcher::Otp) {
            if let Some(pane) = app.panes.remove(&area.focus) {
                let id = next.ws.alloc_pane_id();
                next.panes.insert(id, pane);
                next.boxes.insert(Launcher::Otp, BoxArea::leaf(id));
            }
        }
        next.desk.clipboard = app.desk.clipboard.take();
        app.desk.tabs.clear();
        app.desk.hits.clear();
        next.set_application_focused(focused);
        if let Err(error) = workspaces::set_last_session(&next.session_name) {
            next.alert(error.to_string());
        }
        std::mem::swap(app, &mut next);
        if !close {
            self.parked.push(next);
        }
        self.sync(app);
    }

    pub fn open(&mut self, app: &mut App, mut to: Switch) {
        let request = match to.recent_remote.take() {
            Some((target, root)) => Reopen::Recent { target, root },
            None => to.folder.map_or(Reopen::Saved, Reopen::Folder),
        };
        let mut next = crate::persist::start_with_setup(
            &to.session,
            to.fresh,
            app.local_link.clone(),
            to.lock.take(),
            request,
            false,
            |next| next.desk.cache_owners = app.desk.cache_owners.clone(),
        );
        if let Some(path) = to.select {
            next.broadcast(&robotou_core::PaneEvent::FilesChanged(Some(path)));
        }
        if next.session_reopen.is_none() {
            workspaces::remember(workspaces::Place::Local(next.files_root()));
        }
        if to.follow_named {
            next.desk.id = app.desk.id;
            next.workspace_generation = app.workspace_generation;
        }
        self.activate(app, next, to.follow_named);
    }

    /// Closing a workspace runs its ordinary confirmation/shutdown path. The last one exits.
    pub fn resume(&mut self, app: &mut App) -> bool {
        let Some(next) = self.parked.pop() else {
            return false;
        };
        self.activate(app, next, true);
        true
    }

    pub fn poll(&mut self, app: &mut App) -> bool {
        // Do not route a request to a former name between a rename and the next tick.
        let renamed = !app
            .desk
            .tabs
            .iter()
            .any(|tab| tab.id == app.desk.id && tab.name == app.session_name);
        if renamed {
            self.sync(app);
        }
        #[cfg(any(target_os = "linux", windows))]
        let routed = self
            .instance
            .as_mut()
            .is_some_and(|instance| instance.poll(app));
        #[cfg(not(any(target_os = "linux", windows)))]
        let routed = false;
        if let Some(to) = app.switch_to.take() {
            self.open(app, to);
            return true;
        }
        if let Some(id) = app.desk.request.take() {
            let after = app.desk.after.take();
            if id != app.desk.id {
                let Some(index) = self.parked.iter().position(|other| other.desk.id == id) else {
                    return false;
                };
                if !app.allow_leave_focused() {
                    return true;
                }
                if let Err(error) = app.save_now() {
                    app.alert(error.to_string());
                    return true;
                }
                let next = self.parked.remove(index);
                self.activate(app, next, false);
            }
            if let Some(command) =
                after.filter(|_| matches!(app.mode, Mode::Normal) && app.modal.is_none())
            {
                app.run_command(command, vec![]);
            }
            return true;
        }
        let now = Instant::now();
        if self.next_tick.is_some_and(|next| next > now) {
            return routed || renamed;
        }
        self.next_tick = Some(now + Duration::from_millis(200));
        for other in &mut self.parked {
            if let Some(hub) = &self.sync {
                hub.manage_mail(other, false);
            }
            other.tick_slot();
        }
        self.sync(app) || routed || renamed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_cache_has_one_writer_even_when_parked() {
        let mut first = State::default();
        let mut second = State {
            cache_owners: first.cache_owners.clone(),
            ..State::default()
        };
        let root = Path::new("host-one/project");
        first.cache = Some(first.claim_cache(root).unwrap());
        first.parked = true;
        assert!(first.claim_cache(root).is_ok());
        assert!(second.claim_cache(root).is_err());
        second.cache = Some(second.claim_cache(Path::new("host-two/project")).unwrap());
        drop(first);
        assert!(second.claim_cache(root).is_ok());
    }
}
