//! Display names belong to live terminals. Keep the server connection and original
//! name pinned while editing. A write is never replayed after a disconnect.
use super::{App, SessionPlace, SessionRow, SessionsView};
use crate::{confirm, modes::Mode, panes::sessions::SessionsPane};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::{Color, Style},
    widgets::{Clear, Paragraph, Wrap},
    Frame,
};
use robotou_core::{cells, clipboard::Clipboard, i18n::tr, keymap::control, t};
use robotou_server::{
    proto::{valid_session_label, CAN_SESSION_LABELS},
    ChannelEvent, Client,
};
use std::{
    any::Any,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};

// Each subscription costs a server channel. The regular three-second listing
// still covers additional terminals and servers without label notifications.
const WATCH_LIMIT: usize = 16;

#[derive(Default)]
pub(super) struct Watches {
    local: Option<Watch>,
    host: Option<Watch>,
}

struct Watch {
    client: Client,
    names: Vec<String>,
    changed: Receiver<()>,
    _keep_alive: mpsc::Sender<()>,
}

impl Watches {
    pub(super) fn local_client(&self) -> Option<Client> {
        self.local.as_ref().map(|w| w.client.clone())
    }

    pub(super) fn changed(&self) -> bool {
        [&self.local, &self.host]
            .into_iter()
            .flatten()
            .any(|w| w.changed.try_recv().is_ok())
    }

    pub(super) fn update(
        &mut self,
        view: &SessionsView,
        local: Option<Client>,
        host: Option<Client>,
    ) {
        for (place, client, watch) in [
            (SessionPlace::Local, local, &mut self.local),
            (SessionPlace::Host, host, &mut self.host),
        ] {
            let Some(client) = client.filter(|c| c.can(CAN_SESSION_LABELS)) else {
                *watch = None;
                continue;
            };
            let rows = view
                .rows
                .iter()
                .filter(|r| r.place == place)
                .take(WATCH_LIMIT);
            let names: Vec<_> = rows.clone().map(|r| r.session.name.clone()).collect();
            if names.is_empty() {
                *watch = None;
                continue;
            }
            if watch.as_ref().is_some_and(|w| {
                w.client.connection_id() == client.connection_id() && w.names == names
            }) {
                continue;
            }
            let labels = rows.map(|r| r.session.display_name.clone()).collect();
            *watch = Some(Watch::start(client, names, labels));
        }
    }

    fn client(&self, place: SessionPlace) -> Option<&Client> {
        match place {
            SessionPlace::Local => &self.local,
            SessionPlace::Host => &self.host,
        }
        .as_ref()
        .map(|w| &w.client)
    }
}

impl Watch {
    fn start(client: Client, names: Vec<String>, labels: Vec<String>) -> Self {
        let (keep, stop) = mpsc::channel();
        let (notify, changed) = mpsc::sync_channel(1);
        let source = client.clone();
        let targets = names.clone();
        std::thread::spawn(move || {
            let mut streams = Vec::new();
            for (name, label) in targets.iter().zip(labels) {
                if stop.try_recv() == Err(TryRecvError::Disconnected) {
                    break;
                }
                if let Ok(channel) = source.watch_session_label(name) {
                    streams.push((channel, label));
                }
            }
            // The initial snapshot closes the gap between list and subscribe.
            // Coalesce changes into a refresh, never overwrite a newer list with an old frame.
            while !streams.is_empty()
                && stop.recv_timeout(Duration::from_millis(80))
                    == Err(mpsc::RecvTimeoutError::Timeout)
            {
                streams.retain_mut(|(channel, last)| {
                    match channel.recv_timeout(Duration::ZERO) {
                        Ok(Some(ChannelEvent::Data(data))) => {
                            if let Ok(label) = serde_json::from_slice::<String>(&data) {
                                if *last != label {
                                    *last = label;
                                    let _ = notify.try_send(());
                                }
                                return true;
                            }
                            let _ = channel.close();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return true,
                        _ => {}
                    }
                    let _ = notify.try_send(());
                    false
                });
            }
            for (stream, _) in streams {
                let _ = stream.close();
            }
        });
        Self {
            client,
            names,
            changed,
            _keep_alive: keep,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Focus {
    #[default]
    Name,
    Cancel,
    Clear,
    Save,
}

pub(crate) struct Editor {
    place: SessionPlace,
    name: String,
    original: String,
    text: String,
    cursor: usize,
    focus: Focus,
    error: Option<&'static str>,
    pending: Option<Receiver<Result<(), &'static str>>>,
    generation: u64,
    client: Client,
}

impl std::fmt::Debug for Editor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionLabel")
            .field("place", &self.place)
            .finish_non_exhaustive()
    }
}

const CHANGED: &str = "Terminal or name changed. Reopen the editor.";
const FAILED: &str = "Could not confirm the change. Refresh to check.";

impl App {
    pub(super) fn edit_session_label(&mut self) -> anyhow::Result<()> {
        let row = self
            .panes
            .get(&self.focused_id())
            .and_then(|p| (p.as_ref() as &dyn Any).downcast_ref::<SessionsPane>())
            .and_then(SessionsPane::selected_terminal)
            .ok_or_else(|| anyhow::anyhow!(t!("Select a running terminal first.")))?;
        let client = self.sessions.labels.client(row.place).ok_or_else(|| {
            anyhow::anyhow!(t!("Update the terminal server to edit shared names."))
        })?;
        self.mode = Mode::SessionLabel(Box::new(Editor::new(
            row,
            client.clone(),
            self.workspace_generation,
        )));
        Ok(())
    }

    pub(crate) fn session_label_key(&mut self, key: KeyEvent) {
        let Mode::SessionLabel(editor) = &mut self.mode else {
            return;
        };
        if editor.pending.is_some() || key.kind == KeyEventKind::Release {
            return;
        }
        let once = key.kind == KeyEventKind::Press;
        let action = match key.code {
            KeyCode::Esc if once => Focus::Cancel,
            _ if control(&key, 's') && once => Focus::Save,
            _ if control(&key, 'u') => Focus::Clear,
            KeyCode::Enter if once => editor.focus,
            _ => return editor.edit(key),
        };
        match action {
            Focus::Cancel => self.mode = Mode::Normal,
            Focus::Clear => {
                editor.text.clear();
                editor.cursor = 0;
                editor.error = None;
                editor.focus = Focus::Name;
            }
            Focus::Name | Focus::Save => {
                if editor.error.is_some() {
                    editor.focus = Focus::Name;
                    return;
                }
                if editor.generation != self.workspace_generation
                    || editor.client.is_closed()
                    || !self
                        .sessions
                        .labels
                        .client(editor.place)
                        .is_some_and(|c| c.connection_id() == editor.client.connection_id())
                {
                    editor.error = Some(CHANGED);
                } else if editor.text.trim() == editor.original {
                    self.mode = Mode::Normal;
                } else {
                    editor.save();
                }
            }
        }
    }

    pub(super) fn poll_session_label(&mut self) -> bool {
        let Mode::SessionLabel(editor) = &mut self.mode else {
            return false;
        };
        let Some(rx) = &editor.pending else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(FAILED),
        };
        editor.pending = None;
        match result {
            Ok(()) => {
                self.mode = Mode::Normal;
                self.notify(tr("Shared terminal name saved."));
            }
            Err(error) => {
                editor.focus = Focus::Name;
                editor.error = Some(error);
            }
        }
        self.refresh_sessions();
        true
    }
}

impl Editor {
    fn new(row: SessionRow, client: Client, generation: u64) -> Self {
        let text = row.session.display_name;
        Self {
            place: row.place,
            name: row.session.name,
            original: text.clone(),
            cursor: text.len(),
            text,
            focus: Focus::Name,
            error: None,
            pending: None,
            generation,
            client,
        }
    }

    fn save(&mut self) {
        let (tx, rx) = mpsc::channel();
        let client = self.client.clone();
        let name = self.name.clone();
        let original = self.original.clone();
        let next = self.text.trim().to_owned();
        self.pending = Some(rx);
        self.error = None;
        std::thread::spawn(move || {
            let change = || {
                let rows = client.list().map_err(|_| FAILED)?;
                let row = rows.iter().find(|s| s.name == name).ok_or(CHANGED)?;
                if row.display_name != original {
                    return Err(CHANGED);
                }
                client.set_session_label(&name, &next).map_err(|_| FAILED)
            };
            let _ = tx.send(change());
        });
    }

    pub(crate) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.pending.is_some() {
            return vec![("…", "Saving…")];
        }
        vec![("Ctrl+S", "save"), ("Ctrl+U", "clear"), ("Esc", "cancel")]
    }

    pub(crate) fn insert(&mut self, value: &str) {
        if self.pending.is_some() || value.is_empty() {
            return;
        }
        self.focus = Focus::Name;
        const INVALID: &str = "Use one line, up to 64 UTF-16 units.";
        if !valid_session_label(value) {
            self.error = Some(INVALID);
            return;
        }
        let mut edited = self.text.clone();
        edited.insert_str(self.cursor, value);
        if !valid_session_label(&edited) {
            self.error = Some(INVALID);
            return;
        }
        self.text = edited;
        self.cursor += value.len();
        self.error = None;
    }

    fn edit(&mut self, key: KeyEvent) {
        let before = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let after = self.cursor
            + self.text[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                let back =
                    key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                let order = [Focus::Name, Focus::Cancel, Focus::Clear, Focus::Save];
                let i = order.iter().position(|&f| f == self.focus).unwrap();
                self.focus = order[(i + if back { 3 } else { 1 }) % 4];
                return;
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Left => self.cursor = before,
            KeyCode::Right => self.cursor = after,
            KeyCode::Delete => {
                self.text.drain(self.cursor..after);
                self.error = None;
            }
            KeyCode::Backspace => {
                self.text.drain(before..self.cursor);
                self.cursor = before;
                self.error = None;
            }
            _ if control(&key, 'v') => {
                if let Some(value) = Clipboard::new().get() {
                    self.insert(&value);
                }
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.insert(&ch.to_string())
            }
            _ => return,
        }
        self.focus = Focus::Name;
    }
}

struct Layout {
    area: Rect,
    body: Rect,
    buttons: Vec<(Focus, String, Rect)>,
}

fn layout(screen: Rect) -> Layout {
    let area = confirm::dialog_area(screen);
    let mut body = confirm::dialog_block(String::new(), true).inner(area);
    let (buttons, rows) = confirm::decision_layout(
        body,
        &[
            (Focus::Cancel, tr("Cancel").into()),
            (Focus::Clear, tr("Clear name").into()),
            (Focus::Save, tr("Save").into()),
        ],
    );
    body.height = body.height.saturating_sub(rows);
    Layout {
        area,
        body,
        buttons,
    }
}

impl Editor {
    fn start(&self, width: u16) -> usize {
        self.text
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|&i| i <= self.cursor)
            .find(|&i| cells::width(&self.text[i..self.cursor]) < usize::from(width))
            .unwrap_or(self.cursor)
    }

    pub(crate) fn click(&mut self, screen: Rect, x: u16, y: u16) -> Option<KeyEvent> {
        if self.pending.is_some() {
            return None;
        }
        let Layout {
            area,
            body,
            buttons,
        } = layout(screen);
        if !confirm::readable(body) || body.height < 3 {
            return confirm::point_in(confirm::cancel_row(area), x, y)
                .then(|| KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        if confirm::point_in(body, x, y) && y == body.y + 1 {
            let start = self.start(body.width);
            let tail = &self.text[start..];
            let i = cells::char_at(tail, usize::from(x - body.x));
            self.cursor = start + tail.char_indices().nth(i).map_or(tail.len(), |(i, _)| i);
            self.focus = Focus::Name;
        }
        for (action, _, rect) in buttons {
            if confirm::point_in(rect, x, y) {
                self.focus = action;
                return Some(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
        }
        None
    }

    pub(crate) fn render(&self, frame: &mut Frame, screen: Rect) {
        let Layout {
            area,
            body,
            buttons,
        } = layout(screen);
        frame.render_widget(Clear, area);
        if !confirm::readable(body) || body.height < 3 {
            confirm::render_too_small(frame, area);
            return;
        }
        frame.render_widget(
            confirm::dialog_block(t!("Shared terminal name"), true),
            area,
        );
        let origin = if self.place == SessionPlace::Local {
            tr("Local")
        } else {
            "SSH"
        };
        let row = |dy| Rect::new(body.x, body.y + dy, body.width, 1);
        frame.render_widget(Paragraph::new(format!("{origin} · {}", self.name)), row(0));
        let start = self.start(body.width);
        frame.render_widget(
            Paragraph::new(&self.text[start..]).style(Style::default().fg(Color::Cyan)),
            row(1),
        );
        if self.focus == Focus::Name && self.pending.is_none() {
            let col = cells::width(&self.text[start..self.cursor]) as u16;
            frame.set_cursor_position((body.x + col, body.y + 1));
        }
        let message = if self.pending.is_some() {
            tr("Saving…")
        } else if let Some(error) = self.error {
            tr(error)
        } else {
            tr("Visible to all clients. Save an empty name to reset.")
        };
        let style = if self.error.is_some() {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default()
        };
        frame.render_widget(
            Paragraph::new(message)
                .style(style)
                .wrap(Wrap { trim: true }),
            Rect::new(body.x, body.y + 2, body.width, body.height - 2),
        );
        if self.pending.is_none() {
            for (action, label, rect) in buttons {
                let active =
                    self.focus == action || (self.focus == Focus::Name && action == Focus::Save);
                let style = if active {
                    confirm::selected_style()
                } else {
                    Style::default()
                };
                frame.render_widget(Paragraph::new(label).centered().style(style), rect);
            }
        }
    }
}
