//! An input owner and parked workspaces. A parked App retains its lock, channels, panes and
//! unsaved edits; no document or terminal input crosses a slot boundary.
mod agent;
mod lifecycle;
mod notifications;
pub(crate) use lifecycle::ExitPlan;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use robotou_core::{cells::cut, i18n::tr, t, MenuItem};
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
    pub(crate) title: String,
    pub(crate) dirty: bool,
    pub(crate) root: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    pub(crate) network: Option<crate::connections::Summary>,
    location: Location,
    jobs: Vec<String>,
    alerts: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Location {
    Local,
    Remote,
    Connecting,
    Disconnected,
    Window,
}

impl Tab {
    fn status(&self) -> (&'static str, &'static str, Color) {
        if !self.alerts.is_empty() {
            return ("!", tr("Alerts"), Color::LightRed);
        }
        if self.location == Location::Disconnected {
            return ("×", tr("Disconnected"), Color::LightRed);
        }
        if self.location == Location::Connecting {
            return ("◌", tr("Connecting"), Color::Yellow);
        }
        if !self.jobs.is_empty() {
            return ("▶", tr("Running"), Color::Green);
        }
        match self.location {
            Location::Window => ("↗", tr("Separate window"), Color::Magenta),
            Location::Remote => ("⇄", tr("Remote"), Color::LightBlue),
            _ => ("●", tr("Local"), Color::Cyan),
        }
    }

    fn line(&self, width: usize, active: bool) -> Line<'static> {
        self.cell(width, active, true)
    }

    /// The cells that show the whole title and counts, without the status word.
    fn natural(&self) -> usize {
        4 + usize::from(self.dirty) + self.title.width().max(4) + self.counts().width()
    }

    fn counts(&self) -> String {
        let mut detail = String::new();
        if !self.jobs.is_empty() {
            let symbol = if self.status().0 == "▶" { "" } else { "▶" };
            detail.push_str(&format!(" {symbol}{}", self.jobs.len()));
        }
        if !self.alerts.is_empty() {
            detail.insert_str(0, &format!(" {}", self.alerts.len()));
        }
        detail
    }

    fn cell(&self, width: usize, active: bool, words: bool) -> Line<'static> {
        let (icon, status, color) = self.status();
        let base = if active {
            Style::default()
                .bg(Color::Rgb(40, 73, 95))
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Gray)
                .bg(Color::Rgb(32, 43, 58))
                .add_modifier(Modifier::BOLD)
        };
        let accent = base.fg(color);
        let mut detail = self.counts();
        let dirty = if self.dirty { "*" } else { "" };
        let room = width.saturating_sub(4 + dirty.len());
        if detail.width() + 4 > room {
            detail.clear();
        }
        let mut name_room = room.saturating_sub(detail.width());
        if words && name_room >= status.width() + 9 {
            name_room -= status.width() + 1;
            detail.insert_str(0, &format!(" {status}"));
        }
        let name = cut(&self.title, name_room);
        let pad = name_room.saturating_sub(name.width());
        Line::from(vec![
            Span::styled(
                if active { "▌" } else { "▏" },
                base.fg(if active { Color::Cyan } else { Color::DarkGray }),
            ),
            Span::styled(format!("{icon} "), accent),
            Span::styled(name, base),
            Span::styled(dirty, base.fg(Color::Yellow)),
            Span::styled(" ".repeat(pad), base),
            Span::styled(detail, accent),
            Span::styled(
                "▕",
                base.fg(if active { Color::Cyan } else { Color::DarkGray }),
            ),
        ])
    }
}

/// The widest a session grows in the launcher row's strip.
const CELL: usize = 28;
/// The strip's `+N`, which lists the running sessions.
const MORE: u64 = u64::MAX;

fn more_label(hidden: usize) -> Option<String> {
    (hidden > 0).then(|| format!(" +{hidden} "))
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) confirmed_exit: Option<ExitPlan>,
    pub id: u64,
    pub parked: bool,
    pub secondary: bool,
    pub otp_elsewhere: bool,
    #[cfg(any(target_os = "linux", windows))]
    pub request_otp: bool,
    #[cfg(any(target_os = "linux", windows))]
    pub window: Option<crate::resident::popout::Window>,
    #[cfg(any(target_os = "linux", windows))]
    pub recall: bool,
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
    pub(crate) notification: Option<crate::notices::Action>,
    pub(crate) attachment: Option<crate::term_sessions::import::Attach>,
    pub(crate) chats: Option<Arc<agent::ChatStore>>,
    private_chats: bool,
    pub(crate) other_chats: Vec<(u64, u64, String)>,
    agent_request: Option<(u64, u64, Option<String>)>,
    pub clipboard: Option<crate::file_actions::FileClipboard>,
    after: Option<(u64, &'static str)>,
    #[cfg(target_os = "linux")]
    live: crate::live::Owner,
}

/// These actions change the desk, even if the first step only opens a prompt.
pub(crate) fn main_window_only(command: &str) -> bool {
    command.starts_with("workspace.")
        || matches!(command, "remote.open" | "remote.close")
        || (command.starts_with("session.")
            && !matches!(
                command,
                "session.popout" | "session.recover" | "session.discard_drafts"
            ))
}

impl State {
    pub(crate) fn explicit_agent_target(&self) -> bool {
        self.chats.is_some() || self.private_chats
    }
    pub fn away(&self) -> bool {
        #[cfg(any(target_os = "linux", windows))]
        return self.secondary && self.window.is_some();
        #[cfg(not(any(target_os = "linux", windows)))]
        false
    }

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

    /// The extra session row of short screens. From 12 rows (`ui::regions` splits the top bar)
    /// the sessions share the launcher row instead.
    pub fn has_bar(&self, screen: Rect) -> bool {
        !self.secondary
            && self.tabs.len() > 1
            && (8..12).contains(&screen.height)
            && screen.width >= 16
    }

    fn strip_widths(&self) -> (Vec<usize>, usize) {
        let widths = self.tabs.iter().map(|t| t.natural().min(CELL)).collect();
        let active = self.tabs.iter().position(|t| t.id == self.id).unwrap_or(0);
        (widths, active)
    }

    /// Cells the launcher row's strip needs: the active session whole, with `+N` beside it when
    /// there are others. Zero when nothing is shown.
    pub(crate) fn strip_need(&self) -> u16 {
        if self.secondary || self.tabs.is_empty() {
            return 0;
        }
        let (widths, active) = self.strip_widths();
        let more = more_label(widths.len() - 1).map_or(0, |m| m.width() + 1);
        (widths[active] + more) as u16
    }

    /// Draws the open sessions in `area` of the launcher row: the active one always, as many
    /// around it as fit, and `+N` for the rest. Each hit is exactly the cells drawn.
    pub(crate) fn render_strip(&mut self, frame: &mut Frame, area: Rect) {
        if self.secondary || self.tabs.is_empty() || area.width == 0 {
            return;
        }
        let room = usize::from(area.width);
        let (widths, active) = self.strip_widths();
        let len = widths.len();
        let span = |r: &std::ops::Range<usize>| {
            widths[r.clone()].iter().sum::<usize>() + r.len() - 1
                + more_label(len - r.len()).map_or(0, |m| m.width() + 1)
        };
        let mut range = active..active + 1;
        loop {
            let after = (range.end < len).then(|| range.start..range.end + 1);
            let before = (range.start > 0).then(|| range.start - 1..range.end);
            match [after, before]
                .into_iter()
                .flatten()
                .find(|r| span(r) <= room)
            {
                Some(wider) => range = wider,
                None => break,
            }
        }
        // The active session wins over `+N` when both do not fit.
        let mut more = more_label(len - range.len());
        let mut more_width = more.as_ref().map_or(0, |m| m.width() + 1);
        if room < more_width + 6 {
            (more, more_width) = (None, 0);
        }
        let mut x = area.x;
        for i in range {
            let width = if i == active {
                widths[i].min(room - more_width)
            } else {
                widths[i]
            };
            let rect = Rect::new(x, area.y, width as u16, 1);
            let tab = &self.tabs[i];
            frame.render_widget(Paragraph::new(tab.cell(width, i == active, false)), rect);
            self.hits.push((rect, tab.id));
            x += width as u16 + 1;
        }
        if let Some(label) = more {
            let rect = Rect::new(x, area.y, label.width() as u16, 1);
            let style = Style::default()
                .fg(Color::Gray)
                .bg(Color::Rgb(32, 43, 58))
                .add_modifier(Modifier::BOLD);
            frame.render_widget(Paragraph::new(label).style(style), rect);
            self.hits.push((rect, MORE));
        }
    }

    pub fn render(&mut self, frame: &mut Frame, row: u16) {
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
        let edge = |i: usize| area.x + (i * width as usize / visible) as u16;
        for (i, tab) in self.tabs.iter().skip(start).take(visible).enumerate() {
            let rect = Rect::new(edge(i), row, edge(i + 1) - edge(i), 1);
            frame.render_widget(
                Paragraph::new(tab.line(rect.width.into(), tab.id == self.id)),
                rect,
            );
            self.hits.push((rect, tab.id));
        }
        let plus = Rect::new(area.right() - 4, row, 4, 1);
        frame.render_widget(Paragraph::new(" + "), plus);
        self.hits.push((plus, 0));
    }
}

impl App {
    fn transfer_otp(&mut self, next: &mut App) {
        // The OTP box is process-wide, ephemeral and always a single leaf. Transfer the live
        // pane (including its idle timer), never serialize or clone the unlocked contents.
        if let Some(area) = self.boxes.remove(&Launcher::Otp) {
            if let Some(pane) = self.panes.remove(&area.focus) {
                let id = next.ws.alloc_pane_id();
                next.panes.insert(id, pane);
                next.boxes.insert(Launcher::Otp, BoxArea::leaf(id));
            }
        }
    }

    fn tab_summary(&self) -> Tab {
        let place = self.workspace_place();
        let name = self.session_name.clone();
        let short = if workspaces::is_folder_session(&name) {
            crate::workspace_title(&place)
        } else {
            name.clone()
        };
        let local_workspace = !self.remote.opening_outstanding()
            && self.remote.workspace.is_none()
            && self.session_reopen.is_none();
        let (location, state) = if self.desk.secondary {
            (Location::Window, "↗")
        } else if self.remote.opening_outstanding() {
            (Location::Connecting, "◌")
        } else if self.remote.workspace.is_some() {
            (Location::Remote, "⇄")
        } else if self.session_reopen.is_some() {
            (Location::Disconnected, "!")
        } else {
            (Location::Local, "⌂")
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
        let dirty = !self.unsaved_files().is_empty();
        if dirty {
            label.push('*');
        }
        if !jobs.is_empty() {
            label.push_str(&format!(" ⟳{}", jobs.len()));
        }
        if !alerts.is_empty() {
            label.push_str(&format!(" !{}", alerts.len()));
        }
        let root =
            (local_workspace && workspaces::is_folder_session(&name)).then(|| self.files_root());
        Tab {
            id: self.desk.id,
            name,
            label,
            title: short,
            location,
            dirty,
            root,
            place: place.label(),
            #[cfg(target_os = "linux")]
            network: crate::connections::Summary::from_app(self),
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

    fn session_menu(&mut self, id: u64, at: (u16, u16)) {
        let Some(tab) = self.desk.tabs.iter().find(|t| t.id == id) else {
            return;
        };
        let items = [
            ("Open session", "open"),
            ("Jobs", "jobs"),
            ("Messages", "messages"),
            #[cfg(target_os = "linux")]
            ("Connection center", "connections"),
            ("Close session", "close"),
        ]
        .into_iter()
        .map(|(label, action)| MenuItem {
            key: String::new(),
            label: label.into(),
            command: format!("session.focus {id} {action}").as_str().into(),
        })
        .collect();
        self.mode = Mode::Context(ContextMenu {
            at,
            items,
            question: Some(format!("{} · {}", tab.name, tab.status().1)),
            ..Default::default()
        });
    }

    pub(crate) fn request_slot(&mut self, id: u64, action: Option<&str>) {
        if self.desk.tabs.iter().any(|tab| tab.id == id) {
            self.desk.request = Some(id);
            self.desk.after = match action {
                #[cfg(target_os = "linux")]
                Some("connections") => Some((id, "session.connections")),
                #[cfg(target_os = "linux")]
                Some("redial") => Some((id, "ssh.redial")),
                Some("jobs") => Some((id, "jobs.list")),
                Some("messages") => Some((id, "messages.show")),
                Some("close") => Some((id, "app.quit")),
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
            MouseEventKind::Down(MouseButton::Left | MouseButton::Right) if id == MORE => {
                self.open_session_manager("session.running")
            }
            MouseEventKind::Down(MouseButton::Left) if id == 0 => self.open_workspace_picker(),
            MouseEventKind::Down(MouseButton::Left) => self.request_slot(id, None),
            MouseEventKind::Down(MouseButton::Right) if id == 0 => {
                self.open_session_manager("session.running")
            }
            MouseEventKind::Down(MouseButton::Right) => self.session_menu(id, (ev.column, ev.row)),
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
        let center_changed = if let Mode::SyncCenter(center) = &mut self.mode {
            center.update(&self.sync_view)
        } else {
            false
        };
        self.tick() | changed | center_changed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitAction {
    Quit,
    Restart,
}

#[derive(Default)]
pub(crate) struct Desk {
    pub(crate) can_restart: bool,
    pub(crate) exit_action: Option<ExitAction>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub instance: Option<crate::instance::Instance>,
    #[cfg(feature = "desktop")]
    pub activate_window: bool,
    parked: Vec<App>,
    pub(crate) sync: Option<crate::sync_hub::Hub>,
    next_tick: Option<Instant>,
}

impl Desk {
    #[cfg(feature = "desktop")]
    pub(crate) fn has_markdown_window(&self, app: &App) -> bool {
        self.parked
            .iter()
            .chain([app])
            .any(|a| !a.markdown_edits.is_empty())
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn tray_notices<'a>(
        &'a self,
        app: &'a App,
    ) -> impl Iterator<Item = &'a crate::notices::Notice> {
        self.parked
            .iter()
            .chain(std::iter::once(app))
            .flat_map(|slot| {
                slot.notices.active.iter().filter(|n| {
                    n.unread
                        && slot
                            .notices
                            .tray_seen_at
                            .is_none_or(|seen| n.occurred_at > seen)
                })
            })
    }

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
        for slot in &mut self.parked {
            if slot.modal == Some(Launcher::Otp) {
                slot.close_modal();
                slot.transfer_otp(app);
            }
        }
        app.desk.otp_elsewhere = false;
        for slot in self.parked.iter_mut().chain(std::iter::once(app)) {
            slot.close_project_window();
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
        if app.desk.explicit_agent_target() {
            app.desk.other_chats.clear();
            for slot in self.parked.iter().filter(|slot| slot.desk.chats.is_some()) {
                if let Some(pane) = slot.agent_pane().filter(|p| p.has_chat_data()) {
                    app.desk.other_chats.extend(pane.chats().iter().map(|c| {
                        (
                            slot.desk.id,
                            c.id,
                            format!("{} · {}", c.title, slot.session_name),
                        )
                    }));
                }
            }
            let name = app.session_name.clone();
            if let Some(pane) = app.shell_pane() {
                pane.rename_session(&name);
            }
        }
        app.desk.otp_elsewhere = self.parked.iter().any(|s| s.modal == Some(Launcher::Otp));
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
        app.sync_session_browser();
        true
    }

    #[cfg(all(test, unix))]
    pub(crate) fn park_for_test(&mut self, mut slot: App) {
        slot.desk.parked = true;
        self.parked.push(slot);
    }

    fn activate(&mut self, app: &mut App, mut next: App, close: bool) {
        app.preview_window = None;
        next.desk.parked = false;
        app.desk.parked = true;
        app.transfer_chats(&mut next, true);
        if let Some(hub) = &self.sync {
            hub.manage_mail(app, false);
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            next.close_project_window();
            if !app.desk.secondary {
                app.close_project_window();
            }
            next.desk.display = app.desk.display;
        }
        let focused = app.application_focused();
        if !app.desk.secondary {
            app.set_application_focused(false);
            app.close_modal();
        }
        if app.modal != Some(Launcher::Otp) {
            app.transfer_otp(&mut next);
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
        let next = crate::persist::start_with_setup(
            &to.session,
            to.fresh,
            app.local_link.clone(),
            to.lock.take(),
            request,
            false,
            |next| next.desk.cache_owners = app.desk.cache_owners.clone(),
        );
        if next.session_reopen.is_none() {
            workspaces::remember(workspaces::Place::Local(next.files_root()));
        }
        self.activate(app, next, false);
    }

    /// Closing a workspace runs its ordinary confirmation/shutdown path. The last one exits.
    pub fn resume(&mut self, app: &mut App) -> bool {
        // Keep independent windows in place as long as a main-window project remains.
        let Some(next) = self
            .parked
            .iter()
            .rposition(|slot| !slot.desk.secondary)
            .map(|i| self.parked.remove(i))
            .or_else(|| self.parked.pop())
        else {
            return false;
        };
        self.activate(app, next, true);
        true
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn poll_windows(&mut self, app: &mut App, changed: bool) -> bool {
        let mut refresh = app.poll_window(changed, true);
        if refresh && app.desk.away() {
            app.desk.request = self
                .parked
                .iter()
                .rev()
                .find(|s| !s.desk.secondary)
                .map(|s| s.desk.id);
        }
        for slot in &mut self.parked {
            if !slot.desk.secondary || app.desk.request == Some(slot.desk.id) {
                continue;
            }
            slot.desk.otp_elsewhere = slot.modal != Some(Launcher::Otp)
                && (app.desk.otp_elsewhere || app.modal == Some(Launcher::Otp));
            // Only one slot handles input at a time. Lend it the desk clipboard,
            // including any cut's original slot and generation, without cloning it.
            slot.desk.clipboard = app.desk.clipboard.take();
            let dirty = slot.sync_view.follow(&mut app.sync_view) | slot.tick_slot();
            let can_return = app.modal.is_none()
                && matches!(app.mode, Mode::Normal)
                && app.desk.request.is_none()
                && app.switch_to.is_none();
            refresh |= slot.poll_window(dirty, can_return);
            app.desk.clipboard = slot.desk.clipboard.take();
            if std::mem::take(&mut slot.desk.request_otp)
                && slot.desk.secondary
                && !slot.desk.otp_elsewhere
                && crate::addons::is_enabled("otp")
            {
                app.transfer_otp(slot);
                slot.ensure_box(Launcher::Otp);
                slot.open_modal(Launcher::Otp);
                app.desk.otp_elsewhere = true;
            }
            if slot.boxes.contains_key(&Launcher::Otp)
                && (slot.modal != Some(Launcher::Otp) || !slot.desk.secondary)
            {
                if slot.modal == Some(Launcher::Otp) {
                    slot.close_modal();
                }
                slot.transfer_otp(app);
                app.desk.otp_elsewhere = false;
            }
            if std::mem::take(&mut slot.desk.recall) {
                app.desk.request = Some(slot.desk.id);
            }
        }
        if refresh {
            self.sync(app);
        }
        refresh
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
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let routed = self
            .instance
            .as_mut()
            .is_some_and(|instance| instance.poll(app));
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        let routed = false;
        #[cfg(feature = "desktop")]
        if routed {
            self.activate_window = true;
        }
        let notification = app.desk.notification.take();
        let attachment = app.desk.attachment.take();
        if let Some(to) = app.switch_to.take() {
            self.open(app, to);
            return true;
        }
        // Only an explicit jump to a source can trigger a session switch.
        // Competing attachment and workspace requests take precedence.
        let mut source = None;
        if let Some(action) =
            notification.filter(|_| attachment.is_none() && app.desk.request.is_none())
        {
            let Some(target) = self.handle_notification(app, action) else {
                return true;
            };
            source = Some(target);
            app.desk.request = Some(target.session);
        }
        let id = if let Some(attach) = &attachment {
            if app.desk.request.is_some() || !matches!(app.mode, Mode::Normal) {
                app.notify(t!("Refresh the host session list and try again."));
                return true;
            }
            let Some(id) = attach.target(app, &self.parked) else {
                app.notify(t!("Refresh the host session list and try again."));
                return true;
            };
            Some(id)
        } else {
            app.desk.request.take()
        };
        if let Some(id) = id {
            let agent_request = app
                .desk
                .agent_request
                .take()
                .filter(|(slot, _, _)| *slot == id);
            let after = app.desk.after.take();
            #[cfg(any(target_os = "linux", windows))]
            if id == app.desk.id {
                app.close_project_window();
            }
            if id != app.desk.id {
                let Some(index) = self.parked.iter().position(|other| other.desk.id == id) else {
                    return false;
                };
                let next = &self.parked[index];
                if attachment.is_some()
                    && (!matches!(next.mode, Mode::Normal)
                        || next.modal.is_some()
                        || next.desk.secondary)
                {
                    app.notify(t!("Open the target workspace and try again."));
                    return true;
                }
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
            if let Some(attach) = attachment {
                app.attach_host_terminal(attach);
            } else if let Some(target) = source {
                if app.desk.id == target.session && app.notices.contains(target) {
                    app.open_notice_source(target.id);
                }
            } else if let Some((_, chat, name)) = agent_request {
                if let Err(error) = app.show_agent_chat(chat, name.as_deref()) {
                    app.alert(error.to_string());
                }
            } else if let Some((_, command)) = after.filter(|(target, _)| *target == app.desk.id) {
                if matches!(app.mode, Mode::Normal) && app.modal.is_none() {
                    // Always show the target's own unsaved changes and terminal choices.
                    app.quit_armed = false;
                    app.run_command(command, vec![]);
                } else if command == "ssh.redial" || command == "session.connections" {
                    app.notify(t!("Finish the open dialog before managing connections."));
                } else if command == "app.quit" {
                    app.notify(t!("Finish the open dialog before closing this session."));
                }
            }
            return true;
        }
        let now = Instant::now();
        if self.next_tick.is_some_and(|next| next > now) {
            return routed || renamed;
        }
        self.next_tick = Some(now + Duration::from_millis(200));
        for other in &mut self.parked {
            if other.desk.secondary {
                continue;
            }
            if let Some(hub) = &self.sync {
                hub.manage_mail(other, false);
            }
            other.tick_slot();
        }
        let preview = app.poll_session_browser(&self.parked);
        self.sync(app) || routed || renamed || preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "desktop")]
    fn tray_tracks_unseen_notices_across_sessions_without_exposing_content() {
        let mut desk = Desk::default();
        let mut app = App::new_default();
        let mut parked = App::new_default();
        parked.record_notice_from(
            "private message".into(),
            true,
            "mail".into(),
            "personal account".into(),
            "Mail",
        );
        desk.parked.push(parked);
        let send = |app: &mut App| {
            app.process_pane_requests(
                app.docks.agent,
                vec![robotou_core::Request::Notify("private reply".into())],
            )
        };
        send(&mut app);
        send(&mut app);
        let modules = |app: &App| {
            desk.tray_notices(app)
                .map(|notice| notice.module)
                .collect::<Vec<_>>()
        };
        assert_eq!(modules(&app), ["Mail", "Agent"]);
        app.show_messages();
        assert_eq!(modules(&app), ["Mail"]);
        assert_eq!(app.notices.active.len(), 1);
        send(&mut app);
        assert_eq!(modules(&app), ["Mail", "Agent"]);
        app.notices.dismiss();
        desk.parked[0].notices.clear();
        assert_eq!(desk.tray_notices(&app).count(), 0);
    }

    #[test]
    fn session_tabs_keep_state_and_dirty_mark_in_narrow_cells() {
        let mut tab = App::new_default().tab_summary();
        tab.title = "项目一个很长的名字".into();
        tab.dirty = true;
        tab.jobs.push("build".into());
        for width in [12, 17, 24, 50] {
            let line = tab.line(width, true);
            assert!(line.width() <= width);
            let text = line.to_string();
            assert!(text.contains('*') && text.contains("▶"), "{text}");
        }
        assert_eq!(tab.status().2, Color::Green);
        tab.alerts.push("check".into());
        assert_eq!(tab.status().2, Color::LightRed);
        assert!(tab.line(42, false).to_string().contains("Alerts 1 ▶1"));
    }

    #[test]
    fn separate_window_tab_keeps_its_local_folder_identity() {
        let root = tempfile::tempdir().unwrap();
        let mut app = App::new_with_root(root.path());
        app.session_name = workspaces::session_for_folder(root.path());
        app.desk.secondary = true;

        let tab = app.tab_summary();
        assert_eq!(tab.location, Location::Window);
        assert_eq!(tab.root.as_deref(), Some(root.path()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn connection_center_selects_by_id_and_esc_never_switches() {
        use ratatui::crossterm::event::KeyCode;
        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let mut desk = Desk::default();
        let mut app = App::new_default();
        app.desk.id = 10;
        app.session_name = "studio".into();
        let mut other = App::new_default();
        other.desk.id = 20;
        other.session_name = "other-session".into();
        other.desk.parked = true;
        desk.parked.push(other);
        desk.sync(&mut app);
        app.run_command("session.connections", vec![]);
        let text = crate::tests::screen(&mut app);
        assert!(text.contains("Connection center") && text.contains("other-session"));
        app.handle_key(KeyCode::Down.into());
        app.handle_key(KeyCode::Esc.into());
        assert!(app.desk.request.is_none());
        app.run_command("session.connections", vec![]);
        app.handle_key(KeyCode::End.into());
        app.handle_key(KeyCode::Enter.into());
        assert!(desk.poll(&mut app));
        assert_eq!(app.desk.id, 20);
        assert_eq!(app.session_name, "other-session");
    }

    #[test]
    fn right_click_close_targets_the_parked_session_and_requires_confirmation() {
        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let mut desk = Desk::default();
        let mut app = App::new_default();
        app.desk.id = 100;
        app.session_name = "first".into();
        let mut other = App::new_default();
        other.desk.id = 200;
        other.session_name = "second".into();
        other.desk.parked = true;
        desk.parked.push(other);
        desk.sync(&mut app);
        crate::tests::screen(&mut app);
        let (area, _) = *app.desk.hits.iter().find(|(_, id)| *id == 200).unwrap();
        assert!(app.desk_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: area.x,
            row: area.y,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE
        }));
        let Mode::Context(menu) = &mut app.mode else {
            panic!("menu missing")
        };
        menu.selected = menu
            .items
            .iter()
            .position(|i| i.command.as_str() == "session.focus 200 close")
            .unwrap();
        app.handle_context_key(ratatui::crossterm::event::KeyCode::Enter.into());
        assert!(desk.poll(&mut app));
        assert_eq!(app.desk.id, 200);
        assert!(!app.quit);
        assert!(crate::tests::screen(&mut app).contains("Close session second?"));
        app.handle_key(ratatui::crossterm::event::KeyCode::Esc.into());
        assert!(!app.quit && app.desk.tabs.len() == 2);
    }

    #[test]
    fn closing_a_project_prefers_another_main_window_project() {
        let mut desk = Desk::default();
        let mut current = App::new_default();
        let mut other = App::new_default();
        let mut separate = App::new_default();
        other.desk.id = 42;
        separate.desk.id = 43;
        separate.desk.secondary = true;
        desk.parked = vec![other, separate];
        assert!(desk.resume(&mut current));
        assert_eq!(current.desk.id, 42);
        assert!(desk.parked[0].desk.secondary);
        assert!(desk.resume(&mut current));
        assert_eq!(current.desk.id, 43);
    }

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
    #[test]
    fn narrow_strip_keeps_active_tab_more_button_and_avoids_launchers() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        use ratatui::Terminal;

        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let mut desk = Desk::default();
        let mut app = App::new_default();
        app.desk.id = 10;
        app.session_name = "active-ws".into();
        for (id, name) in [
            (20, "alpha-ws"),
            (30, "beta-ws"),
            (40, "gamma-ws"),
            (50, "delta-ws"),
        ] {
            let mut other = App::new_default();
            other.desk.id = id;
            other.session_name = name.into();
            other.desk.parked = true;
            desk.parked.push(other);
        }
        desk.sync(&mut app);

        let mut terminal = Terminal::new(TestBackend::new(60, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let buf = terminal.backend().buffer();
        let row = 1u16;
        let row_text: String = (0..60).map(|x| buf[(x, row)].symbol()).collect();
        assert!(row_text.contains("active-ws"), "{row_text}");

        let (active_rect, _) = *app.desk.hits.iter().find(|(_, id)| *id == 10).unwrap();
        let (more_rect, _) = *app.desk.hits.iter().find(|(_, id)| *id == MORE).unwrap();
        assert!(active_rect.width > 0 && more_rect.width > 0);
        assert_eq!(active_rect.y, row);
        assert_eq!(more_rect.y, row);

        let sep_x = (more_rect.right()..60)
            .find(|&x| buf[(x, row)].symbol() == "│")
            .expect("separator before launcher area");
        for (rect, _) in &app.desk.hits {
            assert!(
                rect.right() <= sep_x,
                "overlap with plugins: {rect:?} vs {sep_x}"
            );
        }
        assert!((sep_x + 1..60).any(|x| !buf[(x, row)].symbol().trim().is_empty()));

        assert!(app.desk_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: more_rect.x,
            row: more_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(app.mode, Mode::Context(_)));
        app.handle_key(KeyCode::Esc.into());
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn sessions_modal_browses_cancels_switches_and_restores_focus() {
        use ratatui::crossterm::event::KeyCode;

        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let mut desk = Desk::default();
        let mut app = App::new_default();
        app.desk.id = 10;
        app.session_name = "first".into();
        app.ws.active_tab_mut().docks.terminal = true;
        app.focus_pane(app.docks.terminal);
        let prev_focus = app.focused_id();

        let mut other = App::new_default();
        other.desk.id = 20;
        other.session_name = "second".into();
        other.desk.parked = true;
        desk.parked.push(other);
        desk.sync(&mut app);

        app.execute("sessions.open", vec![]).unwrap();
        assert_eq!(app.modal, Some(Launcher::Sessions));
        app.handle_key(KeyCode::Right.into());
        assert_eq!(app.desk.id, 10);
        assert!(app.desk.request.is_none());

        app.handle_key(KeyCode::Esc.into());
        assert_eq!(app.modal, None);
        desk.poll(&mut app);
        assert_eq!(app.desk.id, 10);
        assert_eq!(app.session_name, "first");
        assert_eq!(app.focused_id(), prev_focus);

        app.execute("sessions.open", vec![]).unwrap();
        assert_eq!(app.modal, Some(Launcher::Sessions));
        app.handle_key(KeyCode::Char('2').into());
        app.handle_key(KeyCode::Enter.into());
        assert!(desk.poll(&mut app));
        assert_eq!(app.desk.id, 20);
        assert_eq!(app.session_name, "second");
        assert_eq!(app.modal, None);

        app.execute("sessions.open", vec![]).unwrap();
        app.handle_key(KeyCode::Left.into());
        app.handle_key(KeyCode::Enter.into());
        assert!(desk.poll(&mut app));
        assert_eq!(app.desk.id, 10);
        assert_eq!(app.focused_id(), prev_focus);
    }

    #[test]
    fn session_manager_local_folder_prompt_cancels_back_to_the_same_session() {
        use ratatui::crossterm::event::KeyCode;

        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let mut desk = Desk::default();
        let mut app = App::new_default();
        app.desk.id = 42;
        app.session_name = "kept".into();
        let mut other = App::new_default();
        other.desk.id = 84;
        other.session_name = "previewed".into();
        other.desk.parked = true;
        desk.parked.push(other);
        desk.sync(&mut app);

        app.execute("sessions.open", vec![]).unwrap();
        app.handle_key(KeyCode::Right.into());
        app.handle_key(KeyCode::Char('l').into());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.modal, Some(Launcher::Sessions));
        assert_eq!(app.desk.id, 42, "preview actions are ignored");

        app.handle_key(KeyCode::Left.into());
        app.handle_key(KeyCode::Char('l').into());
        assert!(matches!(app.mode, Mode::Palette(_)));
        assert_eq!(app.modal, Some(Launcher::Sessions));
        assert_eq!(
            app.desk.id, 42,
            "the action belongs to the active workspace"
        );

        app.handle_key(KeyCode::Esc.into());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.modal, Some(Launcher::Sessions));
        assert_eq!(app.desk.id, 42);
        assert_eq!(app.session_name, "kept");
    }
}
