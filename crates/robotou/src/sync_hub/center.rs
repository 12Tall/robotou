//! A desk-level view of timer and explicit hub requests. All jobs remain
//! owned by the scheduler. Painting and pointer hit tests never open storage.
use super::{App, Display, Outcome, Request, MODULES, MODULE_LABELS};
use crate::{
    calendar::{
        self,
        destination::{Access, Overview},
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
    widgets::{Block, Clear, Paragraph, Wrap},
    Frame,
};
use robotou_core::{hitmap::contains, i18n::tr, t};
use unicode_width::UnicodeWidthStr;

#[derive(Debug)]
pub(crate) struct Center {
    index: usize,
    enabled: [bool; 3],
    calendar: Option<(Access, [usize; 4])>,
    stamp: Option<chrono::NaiveDateTime>,
}
fn snapshot() -> Option<(Access, [usize; 4])> {
    use rusqlite::{Connection, OpenFlags};
    let root = calendar::data_root("calendar")?;
    let file = root.join("local.sqlite3");
    if !file.try_exists().ok()? {
        return Some((Access::Setup, [0; 4]));
    }
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(40)).ok()?;
    db.execute_batch("PRAGMA trusted_schema=OFF").ok()?;
    let tx = db.unchecked_transaction().ok()?;
    let overview = Overview::load(&tx, &root).ok()?;
    Some((overview.direction, overview.counts()))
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
        let text = format!(" {key} {} ", tr(action));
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
impl Center {
    pub(crate) fn update(&mut self, view: &Display) {
        let stamp = view.states[1].last.map(|r| r.0);
        if stamp != self.stamp {
            self.calendar = snapshot();
            self.stamp = stamp;
        }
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
            Block::bordered()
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
        frame.render_widget(
            Paragraph::new(tr("Scheduled and manual sync · this session")).style(accent),
            line(1),
        );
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
            let (result, color) = if state.running {
                (t!("Syncing"), Color::Cyan)
            } else if let Some((at, outcome)) = state.last {
                let label = match outcome {
                    Outcome::Planner(report) if report.download_only => t!("Download only"),
                    Outcome::Planner(report) => {
                        format!("{}  {}", tr("Successful cloud writes"), report.writes)
                    }
                    _ => outcome.label(),
                };
                (
                    format!("{}   {label}", at.format("%H:%M:%S")),
                    match outcome {
                        Outcome::Failed => Color::LightRed,
                        Outcome::Synced | Outcome::Planner(_) => Color::LightGreen,
                        _ => Color::Yellow,
                    },
                )
            } else {
                (t!("No sync attempts yet."), Color::Gray)
            };
            let pad = |text: &str, n: usize| {
                format!("{text}{}", " ".repeat(n.saturating_sub(text.width())))
            };
            let mut parts = vec![
                Span::raw(if selected { " › " } else { "   " }),
                Span::raw(pad(title, 18)),
                Span::raw(pad(&schedule, 17)),
            ];
            if rows.width >= 53 {
                parts.push(Span::styled(result, style.fg(color)));
            }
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
            if i == 1 {
                if let Some((access, [pending, unknown, review, synced])) = self.calendar {
                    detail.push(access.label().into());
                    detail.push(format!(
                        "{} {pending}    {} {unknown}    {} {review}    {} {synced}",
                        tr("Pending upload"),
                        tr("Upload unconfirmed"),
                        tr("Review needed"),
                        tr("Outlook ✓")
                    ));
                } else {
                    detail.push(t!("Unavailable or busy"))
                }
            }
            if let Some((at, outcome)) = state.last {
                detail.push(format!(
                    "{}   {}",
                    at.format("%m-%d %H:%M:%S"),
                    outcome.label()
                ));
            }
            if !state.selected {
                detail.push(t!("Press S to select this module for sync."));
            }
            if i != 0 {
                detail.push(t!(
                    "Enter opens the module · Shift+S for permissions and review"
                ));
            } else if !matches!(state.last, Some((_, Outcome::Synced))) {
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
            calendar: snapshot(),
            stamp: self.sync_view.states[1].last.map(|r| r.0),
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
            K::Up | K::BackTab => center.index = (i + 2) % 3,
            K::Down | K::Tab => center.index = (i + 1) % 3,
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
                        c.index = (y - rows.y) as usize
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
