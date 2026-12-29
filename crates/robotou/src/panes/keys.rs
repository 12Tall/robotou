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
    #[cfg(feature = "desktop")]
    if robotou_core::graphics::cell_size().is_some() {
        lines.push(tr("Workspace background").to_string());
        for (key, label) in [
            ("u", "Choose a background image"),
            ("n", "Add image URL"),
            ("Enter / Ctrl+S", "Add"),
            ("Esc", "Back"),
        ] {
            lines.push(format!("  {key:<20} {}", tr(label)));
        }
        lines.push(tr("Media playback").to_string());
        for (key, label) in [
            ("file stream", "Open media stream…"),
            ("Space", "Play or pause"),
            ("← →", "Seek five seconds"),
            ("↑ ↓", "Volume"),
            ("M", "Mute"),
        ] {
            lines.push(format!("  {key:<20} {}", tr(label)));
        }
    }
    for (heading, group) in [
        (
            tr("Agent draft"),
            &[
                ("Ctrl+Space · / ↵", tr("Agent actions…")),
                ("@ ↵", tr("Add context…")),
                ("/permissions ↵", tr("Tool permissions…")),
                ("F6 / Shift+F6", tr("Page draft references")),
                ("s / e", tr("Saved copy or editor snapshot")),
                ("a", tr("Add diff or selection to Agent draft")),
            ][..],
        ),
        (
            tr("Command review"),
            &[
                ("Enter", tr("Choose local folder")),
                ("Enter", tr("Retry review")),
                ("d", tr("Command details")),
                ("Enter", tr("Run once")),
                ("Esc", tr("Reject")),
                ("r", tr("Reason")),
                ("agent log", tr("Action history")),
                ("Ctrl+C", tr("Agent: copy selection or last reply")),
                ("agent copy chat", tr("Copy chat")),
                ("agent model", tr("Switch model…")),
                ("agent chats", tr("All chats…")),
                ("agent workspace", tr("Choose workspace session…")),
            ][..],
        ),
        (
            tr("File review"),
            &[
                ("agent history", tr("Local file changes")),
                ("↑↓", tr("choose")),
                ("d", tr("Full diff")),
                ("Space", tr("Toggle file")),
                ("Ctrl+Z", tr("Undo selection")),
                ("Enter", tr("Review choices")),
                ("Ctrl+S", tr("Confirm decisions")),
                ("Esc", tr("Back")),
            ][..],
        ),
        (
            tr("File picker"),
            &[
                ("↑↓", tr("choose")),
                ("Tab", tr("fill in")),
                ("Alt+↑", tr("Parent folder")),
                ("Ctrl+Enter", tr("Select folder")),
                ("Ins / Ctrl+Space", tr("Mark file")),
                ("Shift+↑↓", tr("Mark range")),
                ("Ctrl+Click", tr("Mark file")),
                ("Shift+Click", tr("Mark range")),
                ("F6", tr("Review selection")),
                ("F6 → a", tr("Add to Agent draft")),
                ("Delete", tr("Remove from selection")),
                ("Ctrl+Z", tr("Undo removal")),
                ("Enter", tr("Open selected")),
                ("Esc", tr("Clear marks")),
                ("Enter", tr("run")),
                ("Esc", tr("close")),
            ][..],
        ),
        (
            tr("Jupyter notebooks"),
            &[
                ("↑↓", tr("Select cell")),
                ("Enter", tr("Edit cell")),
                ("Esc", tr("Finish cell")),
                ("r", tr("Run cell")),
                ("Shift+Enter", tr("Run cell and advance")),
                ("a", tr("Run all cells")),
                ("l", tr("Choose notebook kernel")),
                ("x", tr("Stop and reset kernel")),
                ("n", tr("Insert code cell")),
                ("m", tr("Insert Markdown cell")),
                ("Delete", tr("Delete cell")),
                ("c", tr("Clear cell output")),
                ("s", tr("Notebook JSON")),
            ][..],
        ),
        (
            tr("Sync center"),
            &[
                ("Enter", tr("open")),
                ("F5", tr("Sync this module")),
                ("s", tr("settings")),
                ("h", tr("Sync history")),
            ][..],
        ),
        (
            tr("Address book"),
            &[
                ("n", tr("New contact")),
                ("F2", tr("Edit")),
                ("F3", tr("Add field")),
                ("F4", tr("Add relationship")),
                ("Ctrl+Delete", tr("Remove pair")),
                ("Ctrl+Space", tr("Suggestions")),
                ("Ctrl+S", tr("Save")),
            ][..],
        ),
        (
            tr("Memos"),
            &[
                ("n", tr("New memo")),
                ("Enter / F2", tr("Edit memo")),
                ("F3", tr("Folder and tags")),
                ("F4", tr("Folders and tags")),
                ("Space", tr("Toggle memo preview")),
                ("PgUp / PgDn", tr("Scroll preview")),
                ("a", tr("Add memo ID to Agent draft")),
                ("Ctrl+F", tr("Find")),
                ("Ctrl+M", tr("Markdown source")),
                ("Ctrl+S", tr("Save")),
                ("Delete", tr("Delete")),
            ][..],
        ),
        (
            tr("Mail · Calendar · Todo · Memos"),
            &[
                ("Enter", tr("This action only")),
                ("Esc", tr("Reject")),
                ("r", tr("Reason")),
            ][..],
        ),
        (
            tr("File tabs…"),
            &[
                ("Right-click", tr("Close files from the clicked tab")),
                ("Shift+F10 → t", tr("Close files from the active tab")),
            ][..],
        ),
        (
            tr("Session manager"),
            &[
                ("← →", tr("Filter sessions")),
                ("Ctrl+F", tr("Search")),
                ("n / Ctrl+N", tr("New session")),
                ("Ctrl+S", tr("Save session as…")),
                ("Enter", tr("Open session")),
                ("F2", tr("Rename session")),
                ("Delete", tr("Delete session")),
                ("Delete", tr("Remove from recent")),
                ("Ctrl+W", tr("Close session")),
                ("Ctrl+O", tr("Open folder…")),
                ("Ctrl+H", tr("Connect to host…")),
                ("Ctrl+P", tr("Prune missing workspaces")),
                ("F5", tr("refresh")),
            ][..],
        ),
        #[cfg(target_os = "linux")]
        (
            tr("Connection center"),
            &[
                ("Enter", tr("Open session")),
                ("A", tr("Advanced network settings")),
                ("R", tr("Reconnect SSH…")),
                ("F5", tr("refresh")),
            ][..],
        ),
        #[cfg(target_os = "linux")]
        (
            tr("Advanced network settings"),
            &[
                ("E", tr("Workspace route")),
                ("G", tr("Global route")),
                ("Space / Enter", tr("Toggle interface")),
                ("Ctrl+S", tr("Apply to new SSH connections")),
                ("Esc", tr("cancel")),
            ][..],
        ),
        (
            tr("Session manager"),
            &[
                ("l", tr("Open local folder")),
                ("n", tr("New terminal")),
                ("t", tr("Telnet / Serial")),
                ("h", tr("Add from host")),
                ("o", tr("other workspaces' jobs")),
                ("sessions new-host", tr("New session on host…")),
                ("u", tr("Safe restart")),
                ("F5", tr("refresh")),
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
            tr("Shared terminal name"),
            &[
                ("F2", tr("Rename shared terminal…")),
                ("Ctrl+U", tr("Clear name")),
                ("Ctrl+S / Enter", tr("Save")),
                ("Esc", tr("Cancel")),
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
                ("F6", tr("next region")),
                ("Ctrl+J", tr("Focus Mail Agent")),
                ("Ctrl+G", tr("Toggle Mail Agent")),
                ("Shift+F10", tr("Message actions")),
                ("→", tr("More actions")),
                ("← / Esc", tr("Back to menu")),
                ("Space / Ctrl+click", tr("Select / deselect message")),
                ("Shift+↑/↓ / Shift+click", tr("Extend selection")),
                ("Delete ×2", tr("Delete again to confirm, Esc to cancel")),
            ][..],
        ),
        (
            tr("Calendar"),
            &[
                ("1–4", tr("Calendar")),
                ("← / →", tr("Previous / Next")),
                ("F5", tr("sync")),
            ][..],
        ),
        (
            tr("Quark Drive"),
            &[
                ("u", tr("Upload from this machine")),
                ("d", tr("Download to this machine")),
                ("Ctrl+F", tr("filter")),
                ("F8", tr("Workspace mount")),
                ("F7", tr("New folder…")),
                ("F2", tr("Rename")),
                ("Ctrl+X", tr("Cut for move")),
                ("Ctrl+V", tr("Move here")),
                (tr("Shift+F10 / Right-click"), tr("Folder actions")),
                ("Ctrl+S", tr("Copy selection or save edits")),
                ("F6", tr("Mount or unmount")),
            ][..],
        ),
        (
            tr("Quark recovery"),
            &[
                ("Delete", tr("Move to Robotou-Recovery")),
                ("Ctrl+R", tr("Quark recovery")),
                (
                    "Space / Ctrl+click",
                    tr("Mark up to 8 backups across pages"),
                ),
                ("Ctrl+A", tr("select page")),
                ("PgUp/PgDn", tr("change page")),
                ("Enter", tr("preview restore")),
                ("Esc", tr("stop after current")),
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
