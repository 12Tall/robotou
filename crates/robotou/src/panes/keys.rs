//! Searchable shortcut reference. Keep the saved line format of older workspaces.
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::{i18n::tr, keymap::control, Ctx, Handled, Pane, PaneKind, ScrollbarRegion};
use serde_json::{json, Value};

pub(crate) fn context_lines(app: &crate::app::App) -> Vec<String> {
    let hints = crate::hintbar::pane_hints(app);
    if hints.is_empty() {
        return Vec::new();
    }
    let mut rows = vec![tr("Shortcuts for this pane").to_string()];
    for hint in hints {
        let key = if crate::hintbar::is_key_word(&hint.key) {
            tr(&hint.key)
        } else {
            &hint.key
        };
        rows.push(format!("{key:<16} {}", tr(&hint.label)));
    }
    rows.push(String::new());
    rows
}

pub(crate) fn common_lines() -> Vec<String> {
    let mut lines = Vec::new();
    for (heading, group) in [
        (
            tr("File tabs…"),
            &[
                ("Right-click", tr("Close files from the clicked tab")),
                ("Shift+F10 → t", tr("Close files from the active tab")),
            ][..],
        ),
        (
            tr("Telnet / Serial"),
            &[
                ("n", tr("Open connections from Sessions")),
                ("Ctrl+S", tr("Save")),
                ("Ctrl+Space", tr("Select serial port")),
                ("F2", tr("Edit profile")),
                ("Delete", tr("Delete profile")),
                ("x", tr("Close terminal")),
            ][..],
        ),
        (
            tr("Common list shortcuts where available"),
            &[
                ("n", tr("new")),
                ("Enter", tr("open")),
                ("Esc", tr("cancel")),
                ("Ctrl+F", tr("Find")),
                ("F3 / Shift+F3", tr("Next / previous match")),
                ("Space", tr("mark")),
                ("Ctrl+A", tr("select all")),
                ("Ctrl+C", tr("Copy")),
                ("F2", tr("Rename")),
                ("Delete", tr("Delete")),
                ("F5", tr("Refresh or sync")),
            ][..],
        ),
        (
            tr("Manage language servers"),
            &[
                ("Ctrl+F", tr("filter")),
                ("F5", tr("refresh")),
                ("Enter", tr("Install or update")),
                ("x", tr("Cancel installation")),
                ("Delete", tr("Uninstall")),
            ][..],
        ),
        (
            tr("Forms and suggestions"),
            &[
                ("Tab / ↓", tr("next field")),
                ("Shift+Tab / ↑", tr("previous field")),
                ("Ctrl+Space", tr("Show suggestions")),
                ("↑↓", tr("choose")),
                ("Tab", tr("Complete")),
                ("Esc", tr("Close suggestions first")),
                ("Ctrl+S", tr("Save")),
                ("Shift+Enter", tr("Add another task or event")),
            ][..],
        ),
        (
            tr("OTP"),
            &[
                ("Space / Ctrl+click", tr("toggle selection")),
                ("Shift+↑/↓ / Shift+click", tr("Extend selection")),
                ("Ctrl+A", tr("select all")),
                ("Shift+F10", tr("Export selected codes")),
                ("L", tr("Lock OTP only")),
            ][..],
        ),
        (
            tr("Mail"),
            &[
                ("Shift+F10", tr("Export selected messages")),
                ("Space / Ctrl+click", tr("Select / deselect message")),
                ("Shift+↑/↓ / Shift+click", tr("Extend selection")),
                ("C", tr("Bayesian categories")),
                ("Delete ×2", tr("Delete again to confirm, Esc to cancel")),
            ][..],
        ),
        (
            tr("Calendar"),
            &[("Shift+S → A", tr("Set up Outlook Calendar sync"))][..],
        ),
        (
            tr("Quark Drive"),
            &[
                ("Ctrl+L", tr("Sign in to Quark Drive")),
                ("Ctrl+C", tr("Copy the current Quark link")),
                ("Ctrl+S", tr("Save and sign in")),
            ][..],
        ),
        (
            tr("Quark recovery"),
            &[
                (tr("Delete / Right-click"), tr("Move to Robotou-Recovery")),
                ("Ctrl+R", tr("Quark recovery")),
            ][..],
        ),
    ] {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(heading.to_owned());
        lines.extend(
            group
                .iter()
                .map(|(key, label)| format!("{key:<16} {label}")),
        );
    }
    lines
}

pub(super) struct Shortcuts {
    // Only the reference survives session restore. Focus and filter are temporary.
    current: Vec<String>,
    lines: Vec<String>,
    query: Option<String>,
    offset: u16,
    page: u16,
    end: u16,
}

impl Shortcuts {
    pub(super) fn new(lines: Vec<String>, current: Vec<String>) -> Self {
        Self {
            current,
            lines,
            query: None,
            offset: 0,
            page: 1,
            end: 0,
        }
    }

    fn navigate(&mut self, code: KeyCode) -> Handled {
        self.offset = match code {
            KeyCode::Up => self.offset.saturating_sub(1),
            KeyCode::Down => self.offset.saturating_add(1),
            KeyCode::PageUp => self.offset.saturating_sub(self.page),
            KeyCode::PageDown => self.offset.saturating_add(self.page),
            KeyCode::Home => 0,
            KeyCode::End => self.end,
            _ => return Handled::No,
        }
        .min(self.end);
        Handled::Yes
    }
}

impl Pane for Shortcuts {
    fn kind(&self) -> PaneKind {
        PaneKind::Placeholder("keys".into())
    }
    fn title(&self) -> String {
        tr("Shortcuts").into()
    }
    fn save_state(&self) -> Value {
        json!({"lines": self.lines})
    }
    fn wants_esc(&self) -> bool {
        self.query.is_some()
    }
    fn hints(&self) -> Vec<(String, String)> {
        vec![
            ("Ctrl+F".into(), "filter".into()),
            ("PgUp/PgDn".into(), "scroll".into()),
        ]
    }
    fn popup_key(&mut self, key: KeyEvent, _: &mut Ctx) -> Handled {
        if key.kind == KeyEventKind::Release {
            return Handled::No;
        }
        if control(&key, 'f') {
            self.query = Some(String::new());
            self.offset = 0;
            return Handled::Yes;
        }
        let Some(query) = &mut self.query else {
            return Handled::No;
        };
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        match key.code {
            KeyCode::Esc => self.query = None,
            KeyCode::Backspace => {
                query.pop();
            }
            KeyCode::Char(c) if !c.is_control() => query.push(c),
            _ => return self.navigate(key.code),
        }
        self.offset = 0;
        Handled::Yes
    }
    fn popup_paste(&mut self, text: &str, _: &mut Ctx) -> Handled {
        let Some(query) = &mut self.query else {
            return Handled::No;
        };
        query.extend(text.chars().filter(|c| !c.is_control()).take(256));
        self.offset = 0;
        Handled::Yes
    }
    fn handle_key(&mut self, key: KeyEvent, _: &mut Ctx) -> Handled {
        self.navigate(key.code)
    }
    fn handle_mouse(&mut self, ev: MouseEvent, _: &mut Ctx) -> Handled {
        match ev.kind {
            MouseEventKind::ScrollUp => self.navigate(KeyCode::Up),
            MouseEventKind::ScrollDown => self.navigate(KeyCode::Down),
            _ => Handled::No,
        }
    }
    fn render(&mut self, area: Rect, buf: &mut Buffer, _: bool, _: &mut Vec<ScrollbarRegion>) {
        if area.is_empty() {
            return;
        }
        let title = match &self.query {
            Some(q) => format!("{}  {q}▏", tr("Find")),
            None => format!("{} · Ctrl+F {}", self.title(), tr("filter")),
        };
        let accent = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        Line::styled(title, accent).render(Rect::new(area.x, area.y, area.width, 1), buf);
        let query = self.query.as_deref().unwrap_or_default().to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let mut lines: Vec<_> = self
            .current
            .iter()
            .chain(&self.lines)
            .filter(|line| {
                if terms.is_empty() {
                    return true;
                }
                let lower = line.to_lowercase();
                terms.iter().all(|term| lower.contains(term))
            })
            .map(|line| {
                if !line.contains("  ") && terms.is_empty() {
                    Line::styled(line.as_str(), accent)
                } else {
                    Line::raw(line.as_str())
                }
            })
            .collect();
        if lines.is_empty() {
            lines.push(Line::from(tr("No matches")));
        }
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        let list = Paragraph::new(lines).wrap(Wrap { trim: true });
        self.page = body.height.max(1);
        self.end =
            (list.line_count(body.width).min(u16::MAX as usize) as u16).saturating_sub(self.page);
        self.offset = self.offset.min(self.end);
        list.scroll((self.offset, 0)).render(body, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::i18n::{with_lang, Lang};

    #[test]
    fn opening_again_reuses_the_pane_and_searches_the_active_binding() {
        with_lang(Lang::ZhCn, || {
            let mut app = crate::app::App::new_default();
            app.keymap
                .merge_toml(
                    r#"
                [[bind]]
                key = "alt+s"
                command = ""
                [[bind]]
                key = "alt+9"
                command = "sync.now"
            "#,
                )
                .unwrap();
            let show = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT);
            app.handle_key(show);
            let id = app.focused_id();
            assert_eq!(app.panes[&id].kind(), PaneKind::Placeholder("keys".into()));
            let count = app.panes.len();
            app.handle_key(show);
            assert_eq!((app.focused_id(), app.panes.len()), (id, count));
            app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
            app.handle_paste("同步");
            assert!(app.panes[&id].wants_esc());
            let screen = crate::tests::screen(&mut app);
            assert!(screen.contains("Alt+9"), "{screen}");
            app.handle_key(KeyCode::Esc.into());
            assert!(!app.panes[&id].wants_esc());
            assert_eq!(app.focused_id(), id);
        });
    }

    #[test]
    fn wrapped_rows_scroll_and_filter_without_persisting_the_query() {
        let mut pane = Shortcuts::new(common_lines(), Vec::new());
        let initial = pane.save_state();
        let mut ctx = Ctx::new();
        let area = Rect::new(2, 3, 16, 5);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut vec![]);
        pane.handle_key(KeyCode::PageDown.into(), &mut ctx);
        assert_eq!(pane.offset, 4);
        pane.popup_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        pane.popup_paste("cTrL+s save", &mut ctx);
        pane.render(area, &mut buf, true, &mut vec![]);
        assert_eq!(pane.offset, 0);
        let rows = buf.content[16..]
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(rows.contains("Ctrl+S") && rows.contains("Save"), "{rows}");
        assert_eq!(pane.save_state(), initial);
    }
}
