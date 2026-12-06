//! The Sessions tab (`sessions`, ≡ → Terminal sessions): the workspace's terminal sessions kept
//! in tmux, here and on its host, with whether a terminal shows them, how long they have been
//! idle, the program in front and the folder. Enter shows one in the terminal panel; `x` ends one
//! after asking (naming its folder); `r` lists them again. The app keeps the list up to date.

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::i18n::{pad, tr};
use robotou_core::t;
use robotou_core::tmux::{short_duration, SessionPlace, SessionRow, SessionsView};
use robotou_core::{Ctx, Handled, Pane, PaneEvent, PaneKind};

use super::list::{enter, menu_item, render_rows, row_tip, ListCursor, ListMouse, OPEN};

/// The Sessions tab.
#[derive(Default)]
pub struct SessionsPane {
    view: Arc<SessionsView>,
    cursor: ListCursor,
    /// The session `x` asked to end, waiting for `y`.
    confirm: Option<SessionRow>,
}

impl SessionsPane {
    pub fn new() -> Self {
        Self::default()
    }

    /// The sessions in the order drawn: here, then on the host.
    fn sessions(&self) -> Vec<&SessionRow> {
        let here = self
            .view
            .rows
            .iter()
            .filter(|r| r.place == SessionPlace::Local);
        let host = self
            .view
            .rows
            .iter()
            .filter(|r| r.place == SessionPlace::Host);
        here.chain(host).collect()
    }

    /// The lines drawn, and the line of each session (in [`SessionsPane::sessions`] order).
    fn lines(&self) -> (Vec<Line<'static>>, Vec<usize>) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(Color::DarkGray);
        let mut lines = Vec::new();
        let mut at = Vec::new();
        if let Some(row) = &self.confirm {
            // Short lines first: a narrow tab still shows the question and its keys.
            let ask = Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD);
            lines.push(Line::styled(
                tr("End this session? y ends it, other keys keep it"),
                ask,
            ));
            lines.push(Line::styled(format!("  {}", row.session.name), ask));
            let detail = if row.session.dir.is_empty() {
                t!("running {command}", command = row.session.command)
            } else {
                t!(
                    "running {command} in {dir}",
                    command = row.session.command,
                    dir = row.session.dir
                )
            };
            let detail = format!("  {detail}");
            lines.push(Line::styled(detail, Style::default().fg(Color::Yellow)));
            lines.push(Line::raw(""));
        }
        let groups = [
            (
                SessionPlace::Local,
                Some(&self.view.local_heading),
                &self.view.local_note,
            ),
            (
                SessionPlace::Host,
                self.view.host_heading.as_ref(),
                &self.view.host_note,
            ),
        ];
        for (i, (place, heading, note)) in groups.into_iter().enumerate() {
            let Some(heading) = heading else {
                continue;
            };
            if i > 0 {
                lines.push(Line::raw(""));
            }
            lines.push(Line::styled(heading.clone(), bold));
            let rows: Vec<&SessionRow> =
                self.view.rows.iter().filter(|r| r.place == place).collect();
            if let Some(note) = note {
                lines.push(Line::styled(format!("  {note}"), dim));
            } else if rows.is_empty() {
                lines.push(Line::styled(format!("  {}", tr("no sessions")), dim));
            }
            let width = rows
                .iter()
                .map(|r| r.session.name.chars().count())
                .max()
                .unwrap_or(0);
            for row in rows {
                at.push(lines.len());
                lines.push(session_line(row, width));
            }
        }
        (lines, at)
    }
}

/// One session, the short facts first so a narrow tab still shows them: a dot (green: shown
/// here; yellow: only in another terminal; grey: in none), who shows it, how long it has been
/// idle, the program in front, then its name and folder.
fn session_line(row: &SessionRow, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let (dot, color) = match (&row.shown_here, row.elsewhere()) {
        (Some(_), _) => ("●", Color::Green),
        (None, n) if n > 0 => ("●", Color::Yellow),
        _ => ("○", Color::DarkGray),
    };
    let shown = match (&row.shown_here, row.elsewhere()) {
        (Some(_), 0) => t!("here"),
        (Some(_), n) => t!("here + {n} more", n),
        (None, 0) => t!("detached"),
        (None, _) => t!("elsewhere"),
    };
    let mut spans = vec![
        Span::styled(format!("  {dot} "), Style::default().fg(color)),
        Span::raw(format!("{} ", pad(&shown, 13))),
        Span::styled(format!("{:>4}  ", short_duration(row.idle)), dim),
        Span::styled(
            format!("{:<8} ", row.session.command),
            Style::default().fg(Color::Cyan),
        ),
        Span::raw(format!("{:<width$}  ", row.session.name)),
        Span::styled(row.session.dir.clone(), dim),
    ];
    if row.old {
        spans.push(Span::styled(
            format!("  {}", tr("old name: nothing reattaches it")),
            Style::default().fg(Color::Yellow),
        ));
    }
    Line::from(spans)
}

impl Pane for SessionsPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Sessions
    }

    fn title(&self) -> String {
        t!("Sessions")
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    fn render(&mut self, area: Rect, screen: &mut Buffer, _focused: bool) {
        let (lines, at) = self.lines();
        if at.is_empty() {
            Paragraph::new(lines).render(area, screen);
            return;
        }
        self.cursor.clamp(at.len());
        render_rows(
            area,
            screen,
            lines,
            at[self.cursor.selected],
            &mut self.cursor,
        );
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if let Some(row) = self.confirm.take() {
            if key.code == KeyCode::Char('y') && key.modifiers == KeyModifiers::NONE {
                ctx.run(
                    "sessions.end",
                    vec![row.place.word().into(), row.session.name.clone()],
                );
            } else {
                ctx.notify(t!("{name} keeps running", name = row.session.name));
            }
            return Handled::Yes;
        }
        let count = self.sessions().len();
        if self.cursor.handle_key(&key, count) {
            return Handled::Yes;
        }
        let selected = self
            .sessions()
            .get(self.cursor.selected)
            .map(|r| (*r).clone());
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        match key.code {
            KeyCode::Enter => {
                if let Some(row) = selected {
                    ctx.run(
                        "sessions.show",
                        vec![row.place.word().into(), row.session.name],
                    );
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => self.confirm = selected,
            KeyCode::Char('r') => ctx.run("sessions.refresh", Vec::new()),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        vec![
            menu_item("o", "show", OPEN),
            menu_item("x", "end…", "list.end"),
            menu_item("r", "refresh", "sessions.refresh"),
        ]
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        if id == OPEN {
            self.handle_key(enter(), ctx);
            return true;
        }
        if id == "list.end" {
            self.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), ctx);
            return true;
        }
        false
    }

    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        row_tip(&self.lines().0, &self.cursor, row)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        // A question being asked takes keys, not clicks.
        if self.confirm.is_some() {
            return Handled::No;
        }
        let rows = self.lines().1;
        match self.cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::Sessions(view) = ev {
            // The highlight stays on the same session when the list changes under it.
            let name = self
                .sessions()
                .get(self.cursor.selected)
                .map(|r| (r.place, r.session.name.clone()));
            self.view = Arc::clone(view);
            if let Some(at) = name.and_then(|(place, name)| {
                self.sessions()
                    .iter()
                    .position(|r| r.place == place && r.session.name == name)
            }) {
                self.cursor.selected = at;
            }
            // A session asked about that is gone is not ended by a late `y`.
            if let Some(row) = &self.confirm {
                let there = self
                    .view
                    .rows
                    .iter()
                    .any(|r| r.place == row.place && r.session.name == row.session.name);
                if !there {
                    self.confirm = None;
                }
            }
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        let keys: &[(&str, &str)] = if self.confirm.is_some() {
            &[("y", "end it"), ("other", "keep")]
        } else {
            &[
                ("Enter", "show"),
                ("x", "end…"),
                ("r", "refresh"),
                ("↑↓", "move"),
            ]
        };
        keys.iter()
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::tmux::TmuxSession;
    use robotou_core::Request;

    fn row(place: SessionPlace, name: &str, here: bool, clients: u32) -> SessionRow {
        SessionRow {
            place,
            session: TmuxSession {
                name: name.into(),
                clients,
                activity: 0,
                command: "bash".into(),
                dir: format!("/p/{name}"),
            },
            shown_here: here.then(|| format!("{name} tab")),
            idle: 90,
            old: false,
        }
    }

    fn pane() -> SessionsPane {
        let mut pane = SessionsPane::new();
        let view = SessionsView {
            local_heading: "This machine".into(),
            host_heading: Some("On the host".into()),
            rows: vec![
                row(SessionPlace::Host, "robotou-dev-p-00aa11bb", true, 1),
                row(SessionPlace::Local, "robotou-12345678-1", false, 0),
            ],
            ..SessionsView::default()
        };
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut Ctx::new());
        pane
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn runs(ctx: &mut Ctx) -> Vec<(String, Vec<String>)> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|r| match r {
                Request::Run { command, args } => Some((command.to_string(), args)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn sessions_here_come_first_then_the_hosts() {
        let pane = pane();
        let (lines, at) = pane.lines();
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(at.len(), 2);
        assert!(text[at[0]].contains("robotou-12345678-1"), "{text:#?}");
        assert!(text[at[0]].contains("○ detached"), "{text:#?}");
        assert!(text[at[1]].contains("● here "), "{text:#?}");
        assert!(text[at[1]].contains("  1m  bash"), "{text:#?}");
        assert!(
            text[at[1]].contains("/p/robotou-dev-p-00aa11bb"),
            "{text:#?}"
        );
    }

    #[test]
    fn enter_shows_and_x_ends_only_after_y() {
        let mut pane = pane();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Down), &mut ctx);
        pane.handle_key(key(KeyCode::Enter), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "sessions.show".to_string(),
                vec!["host".to_string(), "robotou-dev-p-00aa11bb".to_string()]
            )]
        );

        // x asks, naming the folder; anything but y keeps it.
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        let (lines, _) = pane.lines();
        assert!(lines[0].to_string().contains("y ends it"), "{lines:?}");
        assert!(
            lines[1].to_string().contains("robotou-dev-p-00aa11bb")
                && lines[2]
                    .to_string()
                    .contains("in /p/robotou-dev-p-00aa11bb"),
            "{lines:?}"
        );
        pane.handle_key(key(KeyCode::Char('n')), &mut ctx);
        assert!(runs(&mut ctx).is_empty());
        assert!(pane.confirm.is_none());

        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "sessions.end".to_string(),
                vec!["host".to_string(), "robotou-dev-p-00aa11bb".to_string()]
            )]
        );
    }

    #[test]
    fn a_session_gone_before_y_is_not_ended() {
        let mut pane = pane();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        assert!(pane.confirm.is_some());
        let empty = SessionsView {
            local_heading: "This machine".into(),
            ..SessionsView::default()
        };
        pane.handle_event(&PaneEvent::Sessions(Arc::new(empty)), &mut ctx);
        assert!(pane.confirm.is_none());
    }

    #[test]
    fn click_selects_a_session_and_a_double_click_shows_it() {
        let mut pane = pane();
        let (_, at) = pane.lines();
        let mut ctx = Ctx::new();
        assert_eq!(
            pane.handle_mouse(crate::panes::list::click_at(at[1] as u16), &mut ctx),
            Handled::Yes
        );
        assert_eq!(pane.cursor.selected, 1);
        ctx.set_double_click(true);
        pane.handle_mouse(crate::panes::list::click_at(at[0] as u16), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "sessions.show".into(),
                vec!["local".into(), "robotou-12345678-1".into()]
            )]
        );
        // While asking whether to end one, clicks do nothing.
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        assert_eq!(
            pane.handle_mouse(crate::panes::list::click_at(at[1] as u16), &mut ctx),
            Handled::No
        );
        assert_eq!(pane.cursor.selected, 0);
    }
}
