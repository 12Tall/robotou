//! The terminal pane. Each sub-tab is a shell running in its own PTY (see [`session`]). The pane
//! turns key presses into bytes ([`keys`]) and draws the vt100 screens ([`view`]).
//!
//! A real pane ([`TerminalPane::new`]) starts its first shell on the first render, so it costs
//! nothing until it is shown. A detached pane ([`TerminalPane::new_detached`]) never starts a
//! shell; it is what the tests use.

mod keys;
mod mouse;
mod relaunch;
mod selection;
mod session;
mod view;

#[cfg(test)]
mod tests;

use std::mem;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use robotou_core::clipboard::{copied_note, Clipboard};
use robotou_core::{find_url_at, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vt100::MouseProtocolMode;

use selection::Selection;
use session::{clamp_size, Size, TermSession};

pub use session::{default_shell, shell_name};

/// Saved form of the sessions: names, directories and the active index.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedState {
    /// Files root when the pane was saved; used for sessions without a directory.
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    sessions: Vec<SavedSession>,
    #[serde(default)]
    active: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedSession {
    name: String,
    cwd: String,
}

/// A session to start on the first render.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionSpec {
    name: String,
    cwd: PathBuf,
}

/// The terminal pane: a list of shell sessions shown as sub-tabs, one of them active.
pub struct TerminalPane {
    /// Directory for new sessions when there is no active session to copy from.
    root: PathBuf,
    sessions: Vec<TermSession>,
    active: usize,
    /// Never starts shells; see [`TerminalPane::new_detached`].
    detached: bool,
    /// Sessions restored from a saved state, started on the first render.
    pending: Vec<SessionSpec>,
    pending_active: usize,
    /// True once the first start has been attempted, so closing every session does not start
    /// a shell by itself.
    started: bool,
    /// Rows and columns of the screen area (below the strip) at the last render.
    size: Size,
    /// Why the first shell could not start, shown instead of the screen.
    start_error: Option<String>,
    /// Text selected with the mouse on the active session's screen.
    selection: Option<Selection>,
    /// A left button press started `selection` and has not been released yet.
    selecting: bool,
    clipboard: Clipboard,
}

impl TerminalPane {
    /// A pane with no sessions yet. The first shell starts on the first render, in `root`.
    pub fn new(root: PathBuf) -> Self {
        TerminalPane {
            root,
            sessions: Vec::new(),
            active: 0,
            detached: false,
            pending: Vec::new(),
            pending_active: 0,
            started: false,
            size: (24, 80),
            start_error: None,
            selection: None,
            selecting: false,
            clipboard: Clipboard::new(),
        }
    }

    /// A pane that never starts a shell. Its sessions have no PTY: input is recorded and echoed
    /// on the screen, so tests can see what was typed.
    pub fn new_detached() -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut pane = TerminalPane::new(root);
        pane.detached = true;
        pane.started = true;
        pane.clipboard = Clipboard::internal_only();
        pane
    }

    /// Rebuilds the sessions from a saved state. Shells start lazily, on the first render, in
    /// the saved directories (falling back to the files root).
    pub fn from_state(state: &Value) -> Self {
        let saved: SavedState = serde_json::from_value(state.clone()).unwrap_or_default();
        let root = saved
            .root
            .filter(|r| !r.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut pane = TerminalPane::new(root.clone());
        pane.pending = saved
            .sessions
            .into_iter()
            .map(|s| {
                let cwd = PathBuf::from(&s.cwd);
                SessionSpec {
                    name: s.name,
                    cwd: if cwd.is_dir() { cwd } else { root.clone() },
                }
            })
            .collect();
        pane.pending_active = saved.active;
        pane
    }

    /// Names of the sessions in sub-tab order.
    pub fn session_names(&self) -> Vec<String> {
        self.sessions.iter().map(|s| s.name.clone()).collect()
    }

    /// Index of the active session.
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// Bytes written to the active session of a detached pane.
    pub fn pending_writes(&self) -> Vec<u8> {
        self.sessions
            .get(self.active)
            .map(|s| s.unsent().to_vec())
            .unwrap_or_default()
    }

    /// Starts the shells that were restored, or the first shell, once.
    fn ensure_started(&mut self) {
        if self.started || self.detached {
            return;
        }
        self.started = true;
        let specs = if self.pending.is_empty() {
            vec![SessionSpec {
                name: shell_name(&default_shell()),
                cwd: self.root.clone(),
            }]
        } else {
            mem::take(&mut self.pending)
        };
        let active = self.pending_active;
        for spec in specs {
            if let Err(message) = self.add_session(spec.name, spec.cwd) {
                self.start_error = Some(message);
            }
        }
        if !self.sessions.is_empty() {
            self.active = active.min(self.sessions.len() - 1);
            self.start_error = None;
        }
    }

    /// Appends a session and makes it the active one.
    fn add_session(&mut self, name: String, cwd: PathBuf) -> Result<(), String> {
        let session = if self.detached {
            TermSession::detached(&name, &cwd, self.size)
        } else {
            TermSession::spawn(&name, &cwd, self.size, &default_shell())
                .map_err(|err| format!("cannot start a shell: {err:#}"))?
        };
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        self.start_error = None;
        Ok(())
    }

    /// A new session in the directory of the active one. `name` defaults to `shell N`.
    fn open_session(&mut self, name: Option<String>) -> Result<(), String> {
        self.ensure_started();
        let cwd = self
            .sessions
            .get(self.active)
            .map(TermSession::current_cwd)
            .unwrap_or_else(|| self.root.clone());
        let name = name.unwrap_or_else(|| self.fresh_name());
        self.add_session(name, cwd)
    }

    /// Opens a session running `program` with `args` instead of a shell, called `name`, or
    /// switches to the session of that name when there is one. With `relaunch`, the command is
    /// started again when its connection is lost (see [`relaunch`]); such sessions are not saved.
    pub fn open_command(
        &mut self,
        name: &str,
        program: &str,
        args: &[String],
        relaunch: bool,
        first_retry: Duration,
    ) -> Result<(), String> {
        self.ensure_started();
        if let Some(index) = self.sessions.iter().position(|s| s.name == name) {
            self.active = index;
            self.sessions[index].unread = false;
            return Ok(());
        }
        let mut session = if self.detached {
            TermSession::detached(name, &self.root, self.size)
        } else {
            TermSession::spawn_argv(name, &self.root, self.size, program, args)
                .map_err(|err| format!("cannot start {program}: {err:#}"))?
        };
        let mut r = relaunch::Relaunch::new(program, args, first_retry);
        r.once = !relaunch;
        session.relaunch = Some(r);
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        Ok(())
    }

    /// Closes the session called `name`, if there is one. Unlike closing the last shell, this
    /// starts no new one.
    pub fn close_named(&mut self, name: &str) {
        if let Some(index) = self.sessions.iter().position(|s| s.name == name) {
            let mut gone = self.sessions.remove(index);
            gone.kill();
            if !self.sessions.is_empty() {
                self.active = self.active.min(self.sessions.len() - 1);
            }
        }
    }

    /// The command line a session runs instead of a shell, for tests and diagnostics.
    pub fn session_command(&self, name: &str) -> Option<(String, Vec<String>)> {
        let session = self.sessions.iter().find(|s| s.name == name)?;
        let r = session.relaunch.as_ref()?;
        Some((r.program.clone(), r.args.clone()))
    }

    /// Starts again the sessions whose connection was lost and whose wait is over, and notes
    /// on their screens what happened. Returns true when something changed.
    fn relaunch_due(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let (root, size) = (self.root.clone(), self.size);
        for session in &mut self.sessions {
            let Some(mut r) = session.relaunch.take() else {
                continue;
            };
            if r.state == relaunch::RelaunchState::Running && session.exited() {
                if let Some(status) = session.exit_status() {
                    session.note(&r.ended(status.exit_code(), status.signal(), now));
                    changed = true;
                }
            }
            if r.due(now) {
                match TermSession::spawn_argv(&session.name, &root, size, &r.program, &r.args) {
                    Ok(mut fresh) => {
                        r.relaunched(now);
                        fresh.unread = session.unread;
                        *session = fresh;
                    }
                    Err(err) => {
                        r.launch_failed(now);
                        session.note(&format!("\r\n[robotou: cannot reconnect: {err:#}]\r\n"));
                    }
                }
                changed = true;
            }
            session.relaunch = Some(r);
        }
        changed
    }

    /// The first `shell N` name that no session uses.
    fn fresh_name(&self) -> String {
        (1..)
            .map(|n| format!("shell {n}"))
            .find(|name| self.sessions.iter().all(|s| &s.name != name))
            .unwrap_or_default()
    }

    /// Moves to the session `delta` places away, wrapping around. Clears its unread mark.
    fn step(&mut self, delta: i32) {
        let count = self.sessions.len() as i64;
        if count == 0 {
            return;
        }
        self.active = (self.active as i64 + i64::from(delta)).rem_euclid(count) as usize;
        self.selection = None;
        self.sessions[self.active].unread = false;
    }

    /// Kills the active session. Closing the last one starts a fresh session.
    fn close_active(&mut self) -> Result<(), String> {
        if self.sessions.is_empty() {
            return Ok(());
        }
        let index = self.active;
        let mut gone = self.sessions.remove(index);
        gone.kill();
        if self.sessions.is_empty() {
            return self.open_session(None);
        }
        self.active = index.saturating_sub(1).min(self.sessions.len() - 1);
        Ok(())
    }

    fn rename_active(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("usage: term rename <name>".into());
        }
        let session = self
            .sessions
            .get_mut(self.active)
            .ok_or("no terminal session to rename")?;
        session.name = name.to_string();
        Ok(())
    }

    /// Types `text` and Enter into the active session, starting one if there is none.
    fn run_text(&mut self, text: &str) -> Result<(), String> {
        self.open_if_empty()?;
        let mut line = text.as_bytes().to_vec();
        line.push(b'\r');
        if let Some(session) = self.sessions.get_mut(self.active) {
            session.set_scrollback(0);
            session.write(&line);
        }
        Ok(())
    }

    /// Types `line` and Enter into the session called `name`, creating it in the files root when
    /// it does not exist, and makes it the active session.
    fn type_into_named(&mut self, name: &str, line: &str) -> Result<(), String> {
        self.ensure_started();
        let index = match self.sessions.iter().position(|s| s.name == name) {
            Some(index) => index,
            None => {
                self.add_session(name.to_string(), self.root.clone())?;
                self.sessions.len() - 1
            }
        };
        self.active = index;
        self.sessions[index].unread = false;
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\r');
        let session = &mut self.sessions[index];
        session.set_scrollback(0);
        session.write(&bytes);
        Ok(())
    }

    fn open_if_empty(&mut self) -> Result<(), String> {
        if self.sessions.is_empty() {
            self.open_session(None)?;
        }
        Ok(())
    }

    /// Copies the selected text to the clipboard and says so.
    fn copy_selection(&mut self, ctx: &mut Ctx) {
        let Some(selection) = self.selection else {
            ctx.notify("nothing selected: drag over text with the mouse (Shift+drag in programs that use the mouse)");
            return;
        };
        let Some(session) = self.sessions.get(self.active) else {
            return;
        };
        let text = session.screen_with(|screen| selection.text(screen));
        if text.is_empty() {
            return;
        }
        let copied = self.clipboard.set(&text);
        let count = text.chars().count();
        let unit = if count == 1 {
            "character"
        } else {
            "characters"
        };
        ctx.notify(format!("copied {count} {unit}{}", copied_note(copied)));
    }

    /// Pastes the clipboard into the active session.
    fn paste_clipboard(&mut self) -> Result<(), String> {
        match self.clipboard.get() {
            Some(text) => self.paste(&text),
            None => Err("the clipboard is empty".into()),
        }
    }

    /// A left press, drag or release in the screen when it selects text rather than going to the
    /// program. A double click selects the word under the pointer; a drag selects from the press
    /// to the pointer; the release copies. A click without a drag clears the selection.
    fn select_mouse(&mut self, ev: &MouseEvent, ctx: &mut Ctx) -> Handled {
        let (rows, cols) = self.size;
        let cell = (
            ev.row.min(rows.saturating_sub(1)),
            ev.column.min(cols.saturating_sub(1)),
        );
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = None;
                self.selecting = false;
                if ctx.double_click() {
                    let word = self.sessions.get(self.active).and_then(|session| {
                        session.screen_with(|screen| selection::word_at(screen, cell.0, cell.1))
                    });
                    if word.is_some() {
                        self.selection = word;
                        self.copy_selection(ctx);
                    }
                } else {
                    self.selection = Some(Selection::at(cell));
                    self.selecting = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(selection) = &mut self.selection {
                    selection.head = cell;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.selecting = false;
                match self.selection {
                    Some(selection) if !selection.is_click() => self.copy_selection(ctx),
                    _ => self.selection = None,
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn paste(&mut self, text: &str) -> Result<(), String> {
        self.open_if_empty()?;
        self.selection = None;
        if let Some(session) = self.sessions.get_mut(self.active) {
            let bytes = keys::paste_bytes(text, session.screen_with(|s| s.bracketed_paste()));
            session.set_scrollback(0);
            session.write(&bytes);
        }
        Ok(())
    }

    /// Labels of the sub-tab strip: text and whether the entry is active.
    fn tab_labels(&self) -> Vec<(String, bool)> {
        self.sessions
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mut text = format!(" {} {}", i + 1, s.name);
                if i != self.active && s.unread {
                    text.push_str(" ●");
                }
                match &s.relaunch {
                    Some(r) => {
                        if let Some(label) = r.label(Instant::now()) {
                            text.push(' ');
                            text.push_str(&label);
                        }
                    }
                    None if s.exited() => text.push_str(" (exited)"),
                    None => {}
                }
                text.push(' ');
                (text, i == self.active)
            })
            .collect()
    }

    /// Scrolls the active view by `delta` rows (positive = further back).
    fn scroll(&mut self, delta: isize) {
        self.selection = None;
        if let Some(session) = self.sessions.get(self.active) {
            let rows = session.scrollback().saturating_add_signed(delta);
            session.set_scrollback(rows);
        }
    }

    /// Mouse on the pane. Row 0 is the sub-tab strip. In the body, the wheel scrolls the
    /// scrollback unless the program asked for mouse reporting, in which case every event the
    /// program wants is sent to it as an SGR sequence.
    fn mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if self.sessions.is_empty() {
            return Handled::No;
        }
        if ev.row == 0 {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                let widths: Vec<usize> = self
                    .tab_labels()
                    .iter()
                    .map(|(text, _)| text.chars().count())
                    .collect();
                if let Some(index) = mouse::strip_index(&widths, ev.column) {
                    self.active = index;
                    self.sessions[index].unread = false;
                }
            }
            return Handled::Yes;
        }
        let Some(session) = self.sessions.get(self.active) else {
            return Handled::No;
        };
        // A right click opens robotou's menu; the program does not get it.
        if ev.kind == MouseEventKind::Down(MouseButton::Right) {
            return Handled::Yes;
        }
        let mode = session.screen_with(|s| s.mouse_protocol_mode());
        let body = MouseEvent {
            row: ev.row - 1,
            ..ev
        };
        // Ctrl+click on a URL on screen opens it in the browser, unless the program asked for the
        // mouse itself.
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && ev.modifiers.contains(KeyModifiers::CONTROL)
            && mode == MouseProtocolMode::None
        {
            let line = session.screen_with(|s| {
                let cols = s.size().1.get();
                s.rows(0, cols).nth(usize::from(body.row))
            });
            if let Some(url) = line.and_then(|text| find_url_at(&text, usize::from(body.column))) {
                ctx.run("browser.new_tab", vec![url]);
                return Handled::Yes;
            }
        }
        // Text is selected with the left button, unless the program asked for the mouse; then
        // Shift selects, as in other terminals.
        let left = matches!(
            ev.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::Drag(MouseButton::Left)
                | MouseEventKind::Up(MouseButton::Left)
        );
        let pressed_here = ev.kind == MouseEventKind::Down(MouseButton::Left);
        if left
            && (self.selecting
                || (pressed_here
                    && (mode == MouseProtocolMode::None
                        || ev.modifiers.contains(KeyModifiers::SHIFT))))
        {
            return self.select_mouse(&body, ctx);
        }
        match (ev.kind, mode) {
            (MouseEventKind::ScrollUp, MouseProtocolMode::None) => self.scroll(3),
            (MouseEventKind::ScrollDown, MouseProtocolMode::None) => self.scroll(-3),
            _ => {
                let Some(bytes) = mouse::report(&body, mode) else {
                    return Handled::No;
                };
                if let Some(session) = self.sessions.get_mut(self.active) {
                    session.set_scrollback(0);
                    session.write(&bytes);
                }
            }
        }
        Handled::Yes
    }

    /// Whether the active program is on the alternate screen (vim, less, htop and so on).
    fn alternate_screen(&self) -> bool {
        self.sessions
            .get(self.active)
            .is_some_and(|s| s.screen_with(|screen| screen.alternate_screen()))
    }
}

impl Pane for TerminalPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Terminal
    }

    fn title(&self) -> String {
        "terminal".into()
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, focused: bool) {
        if area.is_empty() {
            return;
        }
        self.size = clamp_size((area.height.saturating_sub(1), area.width));
        self.ensure_started();
        if self.sessions.is_empty() {
            let text = match &self.start_error {
                Some(message) => format!("terminal: {message}"),
                None => "terminal (not started)".to_string(),
            };
            view::draw_message(area, buf, &text);
            return;
        }
        let [strip, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        view::draw_strip(strip, buf, &self.tab_labels());
        if body.is_empty() {
            return;
        }
        let selection = self.selection;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session.unread = false;
            session.resize((body.height, body.width));
            session.screen_with(|screen| {
                view::draw_screen(body, buf, screen, focused, selection.as_ref())
            });
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.kind == KeyEventKind::Release || self.sessions.is_empty() {
            return Handled::No;
        }
        // Ctrl+Shift+C and Ctrl+Shift+V copy and paste, as in other terminals; the program never
        // sees them (it could not tell them from Ctrl+C and Ctrl+V).
        if key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        {
            match key.code {
                KeyCode::Char('c' | 'C') => {
                    self.copy_selection(ctx);
                    return Handled::Yes;
                }
                KeyCode::Char('v' | 'V') => {
                    if let Err(message) = self.paste_clipboard() {
                        ctx.notify(message);
                    }
                    return Handled::Yes;
                }
                _ => {}
            }
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if shift && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            let page = self.size.0.max(1) as isize;
            let delta = if key.code == KeyCode::PageUp {
                page
            } else {
                -page
            };
            self.scroll(delta);
            return Handled::Yes;
        }
        let Some(session) = self.sessions.get_mut(self.active) else {
            return Handled::No;
        };
        let app_cursor = session.screen_with(|s| s.application_cursor());
        let Some(bytes) = keys::encode_key(key, app_cursor) else {
            return Handled::No;
        };
        session.set_scrollback(0);
        session.write(&bytes);
        self.selection = None;
        Handled::Yes
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        self.mouse(ev, ctx)
    }

    fn recent_output(&self, lines: usize) -> Option<String> {
        let session = self.sessions.get(self.active)?;
        Some(session.recent_lines(lines).join("\n"))
    }

    fn run_in_named_session(&mut self, name: &str, line: &str) -> Option<Result<(), String>> {
        if self.detached {
            return None;
        }
        Some(self.type_into_named(name, line))
    }

    fn recent_output_in(&self, name: &str, lines: usize) -> Option<String> {
        let session = self.sessions.iter().find(|s| s.name == name)?;
        Some(session.recent_lines(lines).join("\n"))
    }

    fn interrupt_session(&mut self, name: &str) {
        if let Some(session) = self.sessions.iter_mut().find(|s| s.name == name) {
            session.write(&[0x03]);
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, ctx: &mut Ctx) {
        let result = match ev {
            PaneEvent::SubTab(step) => {
                self.step(*step);
                Ok(())
            }
            PaneEvent::NewSubTab => self.open_session(None),
            PaneEvent::CloseSubTab => self.close_active(),
            PaneEvent::GitStatus(_)
            | PaneEvent::Lsp(_)
            | PaneEvent::Locations { .. }
            | PaneEvent::AgentSendExpanded { .. }
            | PaneEvent::AgentToolResult { .. }
            | PaneEvent::AgentPreview { .. }
            | PaneEvent::DebugMarks(_)
            | PaneEvent::Debug(_) => Ok(()),
        };
        if let Err(message) = result {
            ctx.notify(message);
        }
    }

    fn menu(&self) -> Vec<MenuItem> {
        [
            ("c", "new session", "term.new"),
            ("x", "close session", "term.close"),
            ("r", "rename session", "term.rename_prompt"),
            ("u", "scroll to bottom", "term.scroll_bottom"),
            ("y", "copy selection", "term.copy"),
            ("p", "paste", "term.paste_clipboard"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.to_string(),
            label: label.to_string(),
            command: command.into(),
        })
        .collect()
    }

    fn context_menu(&self) -> Vec<MenuItem> {
        // Copy and paste first; then the shortcut menu's entries.
        let mut items = self.menu();
        items.sort_by_key(|item| !matches!(item.key.as_str(), "y" | "p"));
        items
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("drag", "select and copy"),
            ("Ctrl+Shift+V", "paste"),
            ("Alt+T", "new"),
            ("Alt+W", "close"),
            ("Alt+←/→", "switch"),
            ("Shift+PgUp", "scroll"),
            ("Esc e", "send Esc"),
        ]
        .into_iter()
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .collect()
    }

    fn save_state(&self) -> Value {
        let (sessions, active) = if self.sessions.is_empty() {
            let saved = self
                .pending
                .iter()
                .map(|spec| SavedSession {
                    name: spec.name.clone(),
                    cwd: spec.cwd.to_string_lossy().into_owned(),
                })
                .collect();
            (saved, self.pending_active)
        } else {
            // Commands run instead of a shell (remote terminals) mean nothing without their
            // connection, so they are not restored.
            let saved = self
                .sessions
                .iter()
                .filter(|s| s.relaunch.is_none())
                .map(|s| SavedSession {
                    name: s.name.clone(),
                    cwd: s.current_cwd().to_string_lossy().into_owned(),
                })
                .collect();
            let before = self.sessions[..self.active.min(self.sessions.len())]
                .iter()
                .filter(|s| s.relaunch.is_none())
                .count();
            (saved, before)
        };
        let saved = SavedState {
            root: Some(self.root.to_string_lossy().into_owned()),
            sessions,
            active,
        };
        serde_json::to_value(saved).unwrap_or(Value::Null)
    }

    fn tick(&mut self) -> bool {
        let mut changed = self.relaunch_due(Instant::now());
        for (index, session) in self.sessions.iter_mut().enumerate() {
            if session.take_dirty() {
                changed = true;
                if index != self.active {
                    session.unread = true;
                }
            }
        }
        changed
    }

    fn esc_hint(&self) -> String {
        "goes to the program".into()
    }

    fn wants_esc(&self) -> bool {
        self.alternate_screen()
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        let result = match id {
            "term.new" => {
                let name = args.join(" ");
                let name = name.trim();
                self.open_session((!name.is_empty()).then(|| name.to_string()))
            }
            "term.rename" => self.rename_active(&args.join(" ")),
            "term.run" => {
                if args.is_empty() {
                    Err("usage: term run <command>".into())
                } else {
                    self.run_text(&args.join(" "))
                }
            }
            "term.next" => {
                self.step(1);
                Ok(())
            }
            "term.prev" => {
                self.step(-1);
                Ok(())
            }
            "term.close" => self.close_active(),
            // `[name, program, args…]`: a session running a command, started again after a
            // lost connection (`term.open_relaunch`) or not (`term.open_command`).
            "term.open_relaunch" | "term.open_command" => match args {
                [name, program, rest @ ..] => self.open_command(
                    name,
                    program,
                    rest,
                    id == "term.open_relaunch",
                    Duration::from_secs(1),
                ),
                _ => Err(format!("usage: {id} <name> <program> [args…]")),
            },
            "term.close_named" => {
                self.close_named(&args.join(" "));
                Ok(())
            }
            "term.scroll_bottom" => {
                if let Some(session) = self.sessions.get(self.active) {
                    session.set_scrollback(0);
                }
                Ok(())
            }
            "term.copy" => {
                self.copy_selection(ctx);
                Ok(())
            }
            "term.paste_clipboard" => self.paste_clipboard(),
            "term.paste" => match args.first() {
                Some(text) => self.paste(text),
                None => Ok(()),
            },
            "term.rename_prompt" => {
                ctx.run("cmdline.prefill", vec!["term rename ".into()]);
                Ok(())
            }
            _ => return false,
        };
        if let Err(message) = result {
            ctx.notify(message);
        }
        true
    }
}
