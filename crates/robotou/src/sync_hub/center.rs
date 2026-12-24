//! A desk-level view of timer and explicit hub requests. All jobs remain
//! owned by the scheduler. Painting and pointer hit tests never open storage.
use super::{App, Display, Outcome, Request, MODULES, MODULE_LABELS};
use crate::{
    calendar::{
        self,
        destination::{self, Access},
    },
    modes::Mode,
};
use ratatui::{
    crossterm::event::{
        KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
    Frame,
};
use robotou_core::{hitmap::contains, i18n::tr, t};
use std::sync::{mpsc, Arc, Weak};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy)]
struct Summary {
    access: Access,
    counts: [usize; 4],
    local_events: i64,
}

impl Summary {
    fn lines(self, todo: bool, width: usize) -> Vec<String> {
        let label = if todo {
            tr(match self.access {
                Access::Setup => "Set up Microsoft To Do",
                Access::Manual => "To Do · manual",
                Access::Locked => "To Do · locked",
                Access::Download => "To Do · download only",
                Access::TwoWay => "To Do · two-way",
            })
        } else {
            self.access.label()
        };
        let mut lines = vec![label.to_owned()];
        // A damaged saved grant can also require setup. Keep any existing
        // cloud links and outstanding uploads visible in that case.
        if self.access == Access::Setup
            && (self.counts == [0; 4] || (todo && matches!(self.counts, [0, 0, _, 0])))
        {
            let local = if todo {
                self.counts[2] as i64
            } else {
                self.local_events
            };
            lines.push(format!("{} {local}", tr("Local only")));
            return lines;
        }
        lines.extend(count_lines(self.counts, width, todo));
        if self.local_events > 0 {
            let local = format!("{} {}", tr("Local only"), self.local_events);
            if label.width() + 2 + local.width() <= width {
                lines[0] = format!("{label}  {local}");
            } else {
                lines.push(local);
            }
        }
        if todo && self.counts[3] > 0 {
            lines.push(t!("Linked tasks may have unsynced changes."));
        }
        lines
    }
}

#[derive(Debug)]
enum SummaryRead {
    Idle,
    Loading {
        reply: mpsc::Receiver<Option<Summary>>,
        // Switching away or closing the center releases the only owner.
        _owner: Arc<()>,
    },
    Ready(Option<Summary>),
}
impl SummaryRead {
    fn start(index: usize) -> Self {
        let owner = Arc::new(());
        let active = Arc::downgrade(&owner);
        let (send, reply) = mpsc::channel();
        match std::thread::Builder::new()
            .name(format!("{}-summary", MODULES[index]))
            .spawn(move || {
                let _ = send.send(snapshot(index, active));
            }) {
            Ok(_) => Self::Loading {
                reply,
                _owner: owner,
            },
            Err(_) => Self::Ready(None),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Center {
    index: usize,
    enabled: [bool; 3],
    summary: SummaryRead,
    stamp: Option<chrono::NaiveDateTime>,
}
fn snapshot(index: usize, active: Weak<()>) -> Option<Summary> {
    use rusqlite::{Connection, OpenFlags};
    let cancelled = || active.strong_count() == 0;
    if cancelled() {
        return None;
    }
    let root = calendar::data_root(MODULES[index])?;
    let file = root.join("local.sqlite3");
    if !file.try_exists().ok()? {
        return Some(Summary {
            access: Access::Setup,
            counts: [0; 4],
            local_events: 0,
        });
    }
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(40)).ok()?;
    db.execute_batch("PRAGMA trusted_schema=OFF").ok()?;
    let tx = db.unchecked_transaction().ok()?;
    let (access, counts) = if index == 2 {
        calendar::todo_summary(&tx, &root, cancelled)
    } else {
        destination::summary(&tx, &root, cancelled)
    }
    .ok()?;
    let local_events = if index == 1 && !cancelled() {
        destination::local_events(&tx).ok()?
    } else {
        0
    };
    Some(Summary {
        access,
        counts,
        local_events,
    })
}

struct Layout {
    area: Rect,
    rows: Rect,
    actions: Vec<(Rect, K, String)>,
}
fn layout(screen: Rect) -> Layout {
    let w = screen.width.saturating_sub(2).min(90);
    let h = screen.height.saturating_sub(2).min(18);
    let area = Rect::new(
        screen.x + (screen.width - w) / 2,
        screen.y + (screen.height - h) / 2,
        w,
        h,
    );
    let rows = Rect::new(area.x + 2, area.y + 3, w.saturating_sub(4), 3);
    let mut actions = Vec::new();
    let mut x = rows.x;
    let mut y = area.bottom().saturating_sub(3);
    for (k, key, action) in [
        (K::Enter, "Enter", "open"),
        (K::F(5), "F5", "sync"),
        (K::Char('s'), "S", "settings"),
        (K::Char('h'), "H", "Sync history"),
        (K::Esc, "Esc", "close"),
    ] {
        let text = if rows.width < 42 {
            format!(" {key} ")
        } else {
            format!(" {key} {} ", tr(action))
        };
        let width = text.width() as u16;
        if x + width > rows.right() {
            x = rows.x;
            y += 1;
        }
        if y + 1 >= area.bottom() {
            break;
        }
        actions.push((Rect::new(x, y, width, 1), k, text));
        x += width + 1;
    }
    Layout {
        area,
        rows,
        actions,
    }
}
fn status(outcome: Outcome) -> (String, Color) {
    match outcome {
        Outcome::Failed => (t!("Sync failed"), Color::LightRed),
        Outcome::Locked => (t!("Locked"), Color::Yellow),
        Outcome::Authorize => (t!("Authorize"), Color::Yellow),
        Outcome::Busy => (t!("Unavailable"), Color::Yellow),
        Outcome::Planner(r) if r.pending || r.skipped => (t!("Needs review"), Color::Yellow),
        Outcome::Planner(r) if r.download_only => (t!("Download only"), Color::Yellow),
        Outcome::Planner(r) if r.local > 0 && r.writes == 0 => (t!("Local only"), Color::Yellow),
        Outcome::Planner(r) => (
            format!("{} {}", tr("Writes"), r.writes),
            if r.writes == 0 {
                Color::Gray
            } else {
                Color::LightGreen
            },
        ),
        Outcome::Synced => (t!("Synced"), Color::LightGreen),
    }
}

fn count_lines(counts: [usize; 4], width: usize, todo: bool) -> Vec<String> {
    let items = |labels: [&str; 4]| {
        labels
            .into_iter()
            .zip(counts)
            .map(|(label, count)| format!("{} {count}", tr(label)))
            .collect::<Vec<_>>()
    };
    let full = items(if todo {
        [
            "Not uploaded",
            "Upload unconfirmed",
            "Local / paused",
            "Linked",
        ]
    } else {
        [
            "Pending upload",
            "Upload unconfirmed",
            "Review needed",
            "Outlook ✓",
        ]
    });
    let line = full.join("    ");
    if line.width() <= width {
        return vec![line];
    }
    let pairs = |items: &[String]| {
        items
            .chunks(2)
            .map(|pair| pair.join("  "))
            .collect::<Vec<_>>()
    };
    let lines = pairs(&full);
    if lines.iter().all(|line| line.width() <= width) {
        return lines;
    }
    pairs(&items(if todo {
        ["Unsent", "Unconfirmed", "Local/paused", "Linked"]
    } else {
        ["Queued", "Unconfirmed", "Review", "Outlook ✓"]
    }))
}

impl Center {
    fn select(&mut self, index: usize) {
        if self.index != index {
            self.index = index;
            self.summary = SummaryRead::Idle;
        }
    }

    pub(crate) fn update(&mut self, view: &Display) -> bool {
        let stamp = view.states[self.index].last.map(|r| r.0);
        if self.index == 0 || !self.enabled[self.index] {
            self.summary = SummaryRead::Idle;
            return false;
        }
        if stamp != self.stamp || matches!(self.summary, SummaryRead::Idle) {
            self.stamp = stamp;
            self.summary = SummaryRead::start(self.index);
            return true;
        }
        if let SummaryRead::Loading { reply, .. } = &self.summary {
            self.summary = match reply.try_recv() {
                Ok(result) => SummaryRead::Ready(result),
                Err(mpsc::TryRecvError::Disconnected) => SummaryRead::Ready(None),
                Err(mpsc::TryRecvError::Empty) => return false,
            };
            return true;
        }
        false
    }
    pub(crate) fn render(&self, frame: &mut Frame, screen: Rect, view: &Display) {
        let Layout {
            area,
            rows,
            actions,
        } = layout(screen);
        let base = Style::default().bg(Color::Rgb(19, 29, 42)).fg(Color::White);
        let accent = base.fg(Color::LightCyan);
        frame.render_widget(Clear, area);
        frame.render_widget(
            robotou_core::theme::window_block()
                .style(base)
                .border_style(accent)
                .title(format!(" {} ", tr("Sync center"))),
            area,
        );
        if area.height < 14 || area.width < 36 {
            if area.height >= 3 && area.width >= 4 {
                frame.render_widget(
                    Paragraph::new(tr("Enlarge the window or press Esc."))
                        .style(accent)
                        .wrap(Wrap { trim: false }),
                    Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2),
                );
            }
            return;
        }
        let line = |y| Rect::new(rows.x, area.y + y, rows.width, 1);
        let wide = rows.width >= 53;
        let pad =
            |text: &str, n: usize| format!("{text}{}", " ".repeat(n.saturating_sub(text.width())));
        let mut header = format!("   {}", pad(tr("Module"), 16));
        if wide {
            header.push_str(&pad(tr("Sync mode"), 17));
        }
        header.push_str(tr("Latest result"));
        frame.render_widget(Paragraph::new(header).style(accent), line(1));
        for (i, state) in view.states.iter().enumerate() {
            let selected = i == self.index;
            let style = if selected {
                base.bg(Color::Rgb(34, 67, 83))
            } else {
                base
            };
            let title = tr(MODULE_LABELS[i]);
            let schedule = if !self.enabled[i] {
                tr("Disabled").to_owned()
            } else if !state.selected {
                t!("Not selected")
            } else if let Some(n) = state.minutes {
                t!("Every {n} min", n)
            } else {
                t!("Manual")
            };
            let (result, color) = if !self.enabled[i] {
                (
                    if wide { String::new() } else { t!("Disabled") },
                    Color::Gray,
                )
            } else if state.running {
                (t!("Syncing"), Color::Cyan)
            } else if let Some((at, outcome)) = state.last {
                let (label, color) = status(outcome);
                if rows.width >= 64 {
                    (format!("{}   {label}", at.format("%H:%M:%S")), color)
                } else {
                    (label, color)
                }
            } else if !state.selected {
                (
                    if wide {
                        String::new()
                    } else {
                        t!("Not selected")
                    },
                    Color::Gray,
                )
            } else {
                (t!("Not run yet"), Color::Gray)
            };
            let mut parts = vec![
                Span::raw(if selected { " › " } else { "   " }),
                Span::raw(pad(title, 16)),
            ];
            if wide {
                parts.push(Span::raw(pad(&schedule, 17)));
            }
            parts.push(Span::styled(result, style.fg(color)));
            frame.render_widget(
                Paragraph::new(Line::from(parts)).style(style),
                line(3 + i as u16),
            );
        }
        let i = self.index;
        let state = view.states[i];
        let mut detail = vec![];
        if !self.enabled[i] {
            detail.push(t!("Enter to enable this add-on."));
        } else {
            if state.running {
                detail.push(t!("Syncing…"));
            } else if let Some((at, outcome)) = state.last {
                let label = if i != 0 && (rows.width < 64 || area.height < 18) {
                    status(outcome).0
                } else {
                    outcome.label()
                };
                detail.push(format!("{}   {label}", at.format("%H:%M:%S")));
            }
            if i != 0 {
                match self.summary {
                    SummaryRead::Ready(Some(summary)) => {
                        let lines = summary.lines(i == 2, rows.width as usize);
                        // The table already gives the latest result. Preserve the counts
                        // when a short window has no room to repeat that result.
                        if lines.len() + detail.len() > usize::from(area.height - 10) {
                            detail.clear();
                        }
                        detail.extend(lines);
                    }
                    SummaryRead::Ready(None) => detail.push(t!("Unavailable or busy")),
                    _ => detail.push(t!("Loading…")),
                }
            }
            if !state.selected {
                detail.push(t!("Press S to select this module for sync."));
            } else if !wide {
                if let Some(n) = state.minutes {
                    detail.push(t!("Every {n} min", n));
                } else {
                    detail.push(t!("Manual"));
                }
            }
            if i != 0 {
                detail.push(t!(
                    "Enter opens the module · More → Sync options for permissions and review"
                ));
            } else if !state.running && matches!(state.last, None | Some((_, Outcome::Locked))) {
                detail.push(t!("Open and unlock Mail first."));
            }
        }
        frame.render_widget(
            Paragraph::new(detail.join("\n"))
                .style(accent)
                .wrap(Wrap { trim: false }),
            Rect::new(rows.x, area.y + 7, rows.width, area.height - 10),
        );
        for (r, k, text) in actions {
            let color = if k != K::F(5) {
                Color::White
            } else if self.enabled[i] && state.selected && !state.running && view.progress.is_none()
            {
                Color::LightCyan
            } else {
                Color::DarkGray
            };
            frame.render_widget(
                Paragraph::new(text).style(base.bg(Color::Rgb(38, 56, 75)).fg(color)),
                r,
            );
        }
    }
}

impl App {
    pub(crate) fn open_sync_center(&mut self) {
        let index = match self.focused_kind().context() {
            "calendar" => 1,
            "todo" => 2,
            "mail" | "mailpanel" => 0,
            _ => self
                .sync_view
                .states
                .iter()
                .position(|s| s.selected)
                .unwrap_or(1),
        };
        self.mode = Mode::SyncCenter(Box::new(Center {
            index,
            enabled: MODULES.map(crate::addons::is_enabled),
            summary: SummaryRead::Idle,
            stamp: None,
        }));
    }
    pub(crate) fn sync_center_key(&mut self, k: KeyEvent) {
        let Mode::SyncCenter(center) = &mut self.mode else {
            return;
        };
        if k.kind != KeyEventKind::Press
            || k.modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
        {
            return;
        }
        let i = center.index;
        let state = self.sync_view.states[i];
        match k.code {
            K::Esc => self.mode = Mode::Normal,
            _ if self.screen.height < 16 || self.screen.width < 38 => (),
            K::Up | K::BackTab => center.select((i + 2) % 3),
            K::Down | K::Tab => center.select((i + 1) % 3),
            K::Enter => {
                self.mode = Mode::Normal;
                self.run_command(&format!("{}.open", MODULES[i]), vec![])
            }
            K::Char('s' | 'S') => {
                self.mode = Mode::Normal;
                self.run_command("settings.show", vec![format!("sync.{}", MODULES[i])])
            }
            K::Char('h' | 'H') => {
                self.mode = Mode::Normal;
                self.run_command("sync.history", vec![])
            }
            K::F(5) if state.selected && center.enabled[i] && !state.running => {
                self.sync_view.request(Request::One(i))
            }
            _ => (),
        }
    }
    pub(crate) fn sync_center_mouse(&mut self, ev: MouseEvent) {
        let Layout {
            area,
            rows,
            actions,
        } = layout(self.screen);
        let x = ev.column;
        let y = ev.row;
        let key = match ev.kind {
            MouseEventKind::ScrollUp => K::Up,
            MouseEventKind::ScrollDown => K::Down,
            MouseEventKind::Down(MouseButton::Left) => {
                if !contains(area, x, y) {
                    K::Esc
                } else if contains(rows, x, y) {
                    if let Mode::SyncCenter(c) = &mut self.mode {
                        c.select((y - rows.y) as usize)
                    }
                    return;
                } else if let Some((_, k, _)) =
                    actions.into_iter().find(|(r, _, _)| contains(*r, x, y))
                {
                    k
                } else {
                    return;
                }
            }
            _ => return,
        };
        self.sync_center_key(key.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_hub::PlannerReport;
    use ratatui::{backend::TestBackend, Terminal};

    fn center() -> Center {
        Center {
            index: 1,
            enabled: [true; 3],
            summary: SummaryRead::Idle,
            stamp: None,
        }
    }

    #[test]
    fn leaving_calendar_releases_the_read_and_ignores_late_results() {
        let mut center = center();
        let mut view = Display::default();
        let owner = Arc::new(());
        let token = Arc::downgrade(&owner);
        let (send, reply) = mpsc::channel();
        center.summary = SummaryRead::Loading {
            reply,
            _owner: owner,
        };
        assert!(!center.update(&view));
        center.index = 0;
        assert!(!center.update(&view));
        assert!(token.upgrade().is_none());
        assert!(send
            .send(Some(Summary {
                access: Access::TwoWay,
                counts: [1; 4],
                local_events: 0
            }))
            .is_err());
        view.states[1].last = Some((chrono::Local::now().naive_local(), Outcome::Failed));
        assert!(!center.update(&view));
        assert!(matches!(center.summary, SummaryRead::Idle));
        center.index = 1;
        center.enabled[1] = false;
        assert!(!center.update(&view));
        assert!(matches!(center.summary, SummaryRead::Idle));
    }

    #[test]
    fn switching_planners_drops_old_results_even_with_identical_timestamps() {
        let mut center = center();
        let view = Display::default();
        let owner = Arc::new(());
        let (send, reply) = mpsc::channel();
        center.summary = SummaryRead::Loading {
            reply,
            _owner: owner,
        };
        center.select(2);
        assert!(send.send(None).is_err());
        center.summary = SummaryRead::Ready(Some(Summary {
            access: Access::TwoWay,
            counts: [10000, 1234, 5678, 9876],
            local_events: 0,
        }));
        for width in [38, 42, 52, 70, 100] {
            let mut term = Terminal::new(TestBackend::new(width, 16)).unwrap();
            term.draw(|frame| center.render(frame, frame.area(), &view))
                .unwrap();
            let screen = term.backend().to_string();
            for label in ["To Do · two-way", "10000", "1234", "5678", "9876", "Esc"] {
                assert!(screen.contains(tr(label)), "{width} {label} {screen}");
            }
            assert!(!screen.contains(tr("Outlook ✓")));
        }
        center.select(1);
        assert!(matches!(center.summary, SummaryRead::Idle));
    }

    #[test]
    fn unbound_planners_show_only_local_counts_and_setup() {
        for todo in [false, true] {
            let summary = Summary {
                access: Access::Setup,
                counts: if todo { [0, 0, 23, 0] } else { [0; 4] },
                local_events: if todo { 0 } else { 23 },
            };
            let lines = summary.lines(todo, 32);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[1], format!("{} 23", tr("Local only")));
        }
    }

    #[test]
    fn narrow_center_shows_partial_results_counts_and_all_actions() {
        let mut center = center();
        center.summary = SummaryRead::Ready(Some(Summary {
            access: Access::Manual,
            counts: [10000, 1234, 5678, 9876],
            local_events: 0,
        }));
        let mut view = Display::default();
        let pending = Outcome::Planner(PlannerReport {
            pending: true,
            writes: 1,
            ..Default::default()
        });
        for (state, result) in
            view.states
                .iter_mut()
                .zip([Outcome::Synced, pending, Outcome::Failed])
        {
            state.selected = true;
            state.last = Some((chrono::Local::now().naive_local(), result));
        }
        assert_eq!(status(pending).1, Color::Yellow);
        assert_eq!(
            status(Outcome::Planner(PlannerReport {
                download_only: true,
                ..Default::default()
            }))
            .1,
            Color::Yellow
        );
        for width in [38, 42, 52, 70, 100] {
            let mut term = Terminal::new(TestBackend::new(width, 16)).unwrap();
            term.draw(|frame| center.render(frame, frame.area(), &view))
                .unwrap();
            let screen = term.backend().to_string();
            for label in [
                "Synced",
                "Needs review",
                "Sync failed",
                "10000",
                "1234",
                "5678",
                "9876",
                "Esc",
            ] {
                assert!(screen.contains(tr(label)), "{width} {label} {screen}");
            }
        }
    }

    #[test]
    fn repeated_keyboard_and_mouse_sync_requests_share_one_target() {
        let mut app = App::new_default();
        app.mode = Mode::SyncCenter(Box::new(center()));
        app.screen = Rect::new(0, 0, 42, 16);
        app.sync_view.states[1].selected = true;
        let button = layout(app.screen).actions[1].0;
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: button.x,
            row: button.y,
            modifiers: KeyModifiers::NONE,
        };
        app.sync_center_mouse(click);
        assert!(app.sync_view.request == Some(Request::One(1)));
        for _ in 0..10 {
            app.sync_center_key(K::F(5).into());
        }
        assert!(app.sync_view.request.take() == Some(Request::One(1)));
        app.sync_view.states[1].running = true;
        app.sync_center_mouse(click);
        app.sync_center_key(K::F(5).into());
        assert!(app.sync_view.request.is_none());
    }
}
