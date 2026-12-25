//! The terminal pane. Each sub-tab is a shell running in its own PTY (see [`session`]). The pane
//! turns key presses into bytes ([`keys`]) and draws the vt100 screens ([`view`]).
//!
//! A real pane ([`TerminalPane::new`]) starts its first shell on the first render, so it costs
//! nothing until it is shown. A detached pane ([`TerminalPane::new_detached`]) never starts a
//! shell; it is what the tests use.

mod completion;
mod graphics;
pub mod history;
pub mod kept;
mod keys;
mod mouse;
mod output;
mod relaunch;
mod selection;
pub mod session;
mod split;
mod view;

#[cfg(test)]
mod tests;

use std::mem;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use robotou_core::clipboard::{copied_note, Clipboard};
use robotou_core::t;
use robotou_core::{cells, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vt100::MouseProtocolMode;

use completion::{Engine as CompletionEngine, Popup as CompletionPopup};
use selection::Selection;
use session::{clamp_size, DisplayedSuggestion, KeptSpawn, Size, TermSession, UserInputKind};

fn input_kind(key: KeyEvent, application_cursor: bool) -> UserInputKind {
    if key.code == KeyCode::Enter && key.modifiers.is_empty() {
        return UserInputKind::Enter;
    }
    if application_cursor {
        return UserInputKind::Unsafe;
    }
    if matches!(key.code, KeyCode::Char(c) if c.is_ascii() && !c.is_ascii_control())
        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
    {
        return UserInputKind::SafeEdit;
    }
    if key.modifiers.is_empty()
        && matches!(
            key.code,
            KeyCode::Backspace
                | KeyCode::Delete
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
        )
    {
        return UserInputKind::SafeEdit;
    }
    if key.modifiers == KeyModifiers::CONTROL
        && matches!(
            key.code,
            KeyCode::Char('a' | 'A' | 'b' | 'B' | 'e' | 'E' | 'f' | 'F' | 'h' | 'H')
        )
    {
        return UserInputKind::SafeEdit;
    }
    UserInputKind::Unsafe
}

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
    /// The session it is kept in (see [`kept`]), to reattach to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kept: Option<String>,
}

/// A session to start on the first render.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionSpec {
    name: String,
    cwd: PathBuf,
    kept: Option<String>,
}

/// The directory a session's shell is in: asked of its keeper for a kept one (the process
/// robotou started is the attaching client, which stays where it began).
fn session_cwd(session: &TermSession) -> PathBuf {
    session
        .kept
        .as_deref()
        .and_then(kept::current_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|| session.current_cwd())
}

/// Makes the scrollbar's column independent of a wide character immediately to its left.
fn clear_wide_cells_under_scrollbar(area: Rect, buf: &mut Buffer) {
    if area.width == 0 {
        return;
    }
    let right = area.right() - 1;
    for y in area.top()..area.bottom() {
        let continuation = buf
            .cell((right, y))
            .is_some_and(|cell| cell.diff_option == CellDiffOption::Skip);
        let wide_lead = area.width >= 2
            && buf
                .cell((right - 1, y))
                .is_some_and(|cell| robotou_core::cells::width(cell.symbol()) > 1);
        let split_wide = continuation || wide_lead;
        if split_wide && area.width >= 2 {
            if let Some(lead) = buf.cell_mut((right - 1, y)) {
                let style = lead.style();
                lead.reset();
                lead.set_symbol(" ")
                    .set_style(style)
                    .set_diff_option(CellDiffOption::None);
            }
        }
        // The scrollbar renderer sets a symbol and style but deliberately preserves other cell
        // state, so reset its track first to clear continuation/skip flags and modifiers.
        if let Some(tail) = buf.cell_mut((right, y)) {
            tail.reset();
        }
    }
}

fn draw_terminal_scrollbar(
    area: Rect,
    position: robotou_core::ScrollPosition,
    content: u64,
    focused: bool,
    buf: &mut Buffer,
) -> Option<robotou_core::ScrollbarRegion> {
    robotou_core::scrollbar::Scrollbar::new(area, position)?;
    clear_wide_cells_under_scrollbar(area, buf);
    robotou_core::scrollbar::draw(
        area,
        position,
        robotou_core::ScrollbarPart::Terminal,
        content,
        focused,
        buf,
    )
}

/// The terminal pane: a list of shell sessions shown as sub-tabs, one of them active.
pub struct TerminalPane {
    /// Directory for new sessions when there is no active session to copy from.
    root: PathBuf,
    sessions: Vec<TermSession>,
    // Keep hits bound to the visible frame even if another session exits.
    strip: Vec<(u64, usize)>,
    splits: split::Groups,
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
    /// A dialer private to this pane, instead of the process-wide host dialer.
    host_dialer: Option<session::HostDialer>,
    /// A remote workspace is open: new sessions are terminals on its host, which the app opens
    /// (`remote.terminal_new`), and no local shell starts by itself.
    remote: bool,
    /// The workspace is still opening. Only defer the implicit shell on an empty panel.
    opening_host: bool,
    /// The app is to be asked for a terminal on the host at the next tick: set when the pane is
    /// shown with none in a remote workspace, or a new session is wanted there.
    want_remote: Option<String>,
    /// The host was asked for a terminal since the pane last had none, so an empty pane does
    /// not ask again on every frame (when the host is down, say).
    asked_remote: bool,
    /// Every session was closed: the app is to hide the panel at the next tick.
    hide: bool,
    /// New shells are kept (by the server), running on after `detach` (see [`kept`]);
    /// the app turns it on.
    keep: bool,
    suggestions: bool,
    history_exclude: Vec<String>,
    assistance_focused: bool,
    displayed_suggestion: Option<(usize, DisplayedSuggestion)>,
    completion_engine: CompletionEngine,
    completion_popup: Option<CompletionPopup>,
}

impl TerminalPane {
    /// A pane with no sessions yet. The first shell starts on the first render, in `root`.
    pub fn new(root: PathBuf) -> Self {
        let (suggestions, history_exclude, _) = crate::history::policy_values();
        TerminalPane {
            root,
            sessions: Vec::new(),
            strip: Vec::new(),
            splits: split::Groups::default(),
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
            host_dialer: None,
            remote: false,
            opening_host: false,
            want_remote: None,
            asked_remote: false,
            hide: false,
            keep: false,
            suggestions,
            history_exclude,
            assistance_focused: false,
            displayed_suggestion: None,
            completion_engine: CompletionEngine::default(),
            completion_popup: None,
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

    /// Uses `dialer` for this pane's host sessions instead of the process-wide one.
    #[doc(hidden)]
    pub fn set_host_dialer(&mut self, dialer: session::HostDialer) {
        self.host_dialer = Some(dialer);
    }

    /// Bind only this workspace's terminal; never replace another window's dialer.
    pub fn bind_host(&mut self, dialer: Option<session::HostDialer>) {
        // Imported tabs belong to this connection, never to the next workspace.
        for index in (0..self.sessions.len()).rev() {
            if self.sessions[index].imported_instance().is_some() {
                self.close_tab(index);
            }
        }
        self.host_dialer = dialer;
    }

    /// Set before rendering while the app resolves a remote workspace. Saved local
    /// sessions can start immediately; an empty panel must wait for its destination.
    pub fn set_opening_host(&mut self, opening: bool) {
        self.opening_host = opening;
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
                    kept: s.kept,
                }
            })
            .collect();
        pane.pending_active = saved.active;
        pane
    }

    /// Called before the first render. An old session may lack a terminal dock
    /// or still refer to the workspace from before a folder change.
    pub fn restore_workspace_root(&mut self, root: PathBuf) {
        if self.root == root || self.started {
            return;
        }
        if !matches!((self.root.canonicalize(), root.canonicalize()), (Ok(a), Ok(b)) if a == b) {
            for spec in &mut self.pending {
                spec.cwd = root.clone();
                // A kept process still runs in the old workspace.
                spec.kept = None;
            }
        }
        self.root = root;
    }

    /// Names of the sessions in sub-tab order.
    pub fn session_names(&self) -> Vec<String> {
        self.sessions.iter().map(|s| s.name.clone()).collect()
    }

    /// Current PTY geometry for creating a detached shell on the SSH host.
    pub fn terminal_size(&self) -> Size {
        self.size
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

    /// Whether the active shell has reached a live prompt eligible for assistance.
    #[doc(hidden)]
    pub fn assistance_ready(&self) -> bool {
        self.sessions
            .get(self.active)
            .is_some_and(TermSession::assistance_ready)
    }

    /// Whether Ctrl+Space would open completion from the current presented report.
    #[doc(hidden)]
    pub fn assistance_completion_ready(&self) -> bool {
        self.suggestions
            && self.assistance_focused
            && self.selection.is_none()
            && !self.remote
            && self
                .sessions
                .get(self.active)
                .and_then(TermSession::completion_context)
                .is_some()
    }

    /// Whether the active shell's filtered history ring contains `line`.
    #[doc(hidden)]
    pub fn assistance_history_contains(&self, line: &str) -> bool {
        self.sessions
            .get(self.active)
            .is_some_and(|session| session.assistance_history_contains(line))
    }

    /// Whether the active shell has a current accepted assistance report for `line`.
    ///
    /// This is exposed for end-to-end PTY verification; it contains no history candidate text.
    #[doc(hidden)]
    pub fn assistance_report_matches(&self, line: &str) -> bool {
        self.sessions
            .get(self.active)
            .is_some_and(|session| session.assistance_report_matches(line))
    }

    /// Updates the terminal body size and every existing sub-tab.
    fn resize(&mut self, size: Size) {
        let size = clamp_size(size);
        let active = self.active_session_id();
        self.splits.layout(size, active, &self.sessions);
        let full_size = size;
        let size = active.map_or(size, |id| self.splits.size(id, size));
        if self.size != size {
            self.dismiss_completion();
        }
        self.size = size;
        for session in &mut self.sessions {
            session.resize(self.splits.size(session.tab_id, full_size));
        }
    }

    /// Starts the shells that were restored, or the first shell, once.
    fn ensure_started(&mut self) {
        if self.started || self.detached {
            return;
        }
        self.started = true;
        let specs = if self.pending.is_empty() {
            if self.remote {
                return;
            }
            vec![SessionSpec {
                name: shell_name(&default_shell()),
                cwd: self.root.clone(),
                kept: None,
            }]
        } else {
            mem::take(&mut self.pending)
        };
        let active = self.pending_active;
        for spec in specs {
            if let Err(message) = self.add_session(spec.name, spec.cwd, spec.kept) {
                self.start_error = Some(message);
            }
        }
        if !self.sessions.is_empty() {
            self.activate(active.min(self.sessions.len() - 1));
            self.start_error = None;
        }
    }

    /// Appends a session and makes it the active one. With [`TerminalPane::keep`] its shell
    /// is kept: the session `kept` (reattached when it still runs), or a new one.
    fn add_session(
        &mut self,
        name: String,
        cwd: PathBuf,
        kept: Option<String>,
    ) -> Result<(), String> {
        let session = if self.detached {
            TermSession::detached(&name, &cwd, self.size)
        } else if self.keep && kept::available() {
            // A kept shell that another robotou shows now is left to it: this one gets its own.
            let kept_name = kept
                .filter(|name| !kept::attached(name))
                .unwrap_or_else(|| self.fresh_kept_name());
            self.spawn_kept(&name, &cwd, kept_name)?
        } else {
            TermSession::spawn_configured(
                &name,
                &cwd,
                &self.root,
                self.size,
                &default_shell(),
                self.suggestions,
                &self.history_exclude,
            )
            .map_err(|err| t!("cannot start a shell: {err}", err = format!("{err:#}")))?
        };
        self.sessions.push(session);
        self.activate(self.sessions.len() - 1);
        self.start_error = None;
        self.hide = false;
        Ok(())
    }

    /// A sub-tab `name` showing the kept session `kept_name` (made in `cwd` if not there).
    fn spawn_kept(&self, name: &str, cwd: &Path, kept_name: String) -> Result<TermSession, String> {
        let integration_requested = self.suggestions && !cfg!(windows);
        #[cfg(not(windows))]
        let attachment = if integration_requested {
            let mut bytes = [0u8; 8];
            getrandom::getrandom(&mut bytes)
                .ok()
                .map(|()| u64::from_ne_bytes(bytes).max(1))
        } else {
            None
        };
        #[cfg(windows)]
        let attachment = None;
        let (program, mut args) = kept::attach_command_with_probe(
            &kept_name,
            cwd,
            &default_shell(),
            integration_requested,
            attachment,
        )
        .ok_or_else(|| t!("no robotou server here to show it in"))?;
        if let Some(root) = self.root.to_str().filter(|_| self.root.is_absolute()) {
            args.extend(["--workspace".into(), root.into()]);
        }
        let mut session = TermSession::spawn_kept_argv(
            name,
            cwd,
            self.size,
            &program,
            &args,
            KeptSpawn {
                session: kept_name.clone(),
                attachment,
                integration_requested,
            },
        )
        .map_err(|err| t!("cannot start a kept shell: {err}", err = format!("{err:#}")))?;
        session.set_history_identity(crate::history::WorkspaceIdentity::local(&self.root, "bash"));
        session.kept = Some(kept_name);
        Ok(session)
    }

    /// `term.attach_kept <session>` (the Sessions tab): shows a kept shell of this
    /// workspace, switching to its sub-tab when one shows it, else in a new sub-tab, even when
    /// another robotou shows it too (asked for by name).
    fn attach_kept(&mut self, kept_name: &str) -> Result<(), String> {
        self.ensure_started();
        if let Some(index) = self
            .sessions
            .iter()
            .position(|s| s.kept.as_deref() == Some(kept_name))
        {
            self.activate(index);
            self.sessions[index].unread = false;
            return Ok(());
        }
        if self.detached || !kept::available() {
            return Err(t!("no robotou server here to show it in"));
        }
        let name = self.fresh_name();
        let session = self.spawn_kept(&name, &self.root.clone(), kept_name.to_string())?;
        self.sessions.push(session);
        self.activate(self.sessions.len() - 1);
        self.hide = false;
        Ok(())
    }

    fn activate(&mut self, index: usize) {
        if index != self.active {
            self.selection = None;
            self.selecting = false;
        }
        self.displayed_suggestion = None;
        self.dismiss_completion();
        for (at, session) in self.sessions.iter().enumerate() {
            session.set_assistance_focus(self.assistance_focused && at == index && !self.hide);
        }
        self.active = index;
    }

    fn set_pane_focus(&mut self, focused: bool) {
        self.assistance_focused = focused;
        if !focused {
            self.displayed_suggestion = None;
            self.dismiss_completion();
        }
        for (index, session) in self.sessions.iter().enumerate() {
            session.set_assistance_focus(focused && index == self.active && !self.hide);
        }
    }

    fn completion_popup_is_live(&self) -> bool {
        self.completion_popup.as_ref().is_some_and(|popup| {
            self.sessions
                .get(self.active)
                .is_some_and(|session| session.completion_context_matches(&popup.context))
        })
    }

    fn dismiss_completion(&mut self) {
        if let Some(popup) = self.completion_popup.take() {
            self.completion_engine.cancel(popup.generation);
        }
    }

    fn open_completion(&mut self) -> bool {
        if !self.suggestions || !self.assistance_focused || self.selection.is_some() || self.remote
        {
            return false;
        }
        let Some(context) = self
            .sessions
            .get(self.active)
            .and_then(TermSession::completion_context)
        else {
            return false;
        };
        self.displayed_suggestion = None;
        self.dismiss_completion();
        self.completion_popup = Some(CompletionPopup::open(&mut self.completion_engine, context));
        true
    }

    fn accept_completion_item(
        &mut self,
        displayed: completion::DisplayedCompletion,
        ctx: &mut Ctx,
    ) -> bool {
        let Some(popup) = self.completion_popup.as_ref() else {
            return false;
        };
        if popup.context.identity != displayed.identity || !displayed.item.live_under_policy() {
            self.dismiss_completion();
            return false;
        }
        let context = popup.context.clone();
        let result = self
            .sessions
            .get_mut(self.active)
            .map(|session| session.accept_completion(&context, &displayed));
        self.dismiss_completion();
        match result {
            Some(Ok(true)) => true,
            Some(Err(message)) => {
                ctx.notify(message);
                true
            }
            _ => false,
        }
    }

    /// `term.show_named <sub-tab>`: makes that sub-tab the active one.
    fn show_named(&mut self, name: &str) -> Result<(), String> {
        let index = self
            .sessions
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| t!("no terminal called {name}", name))?;
        self.activate(index);
        self.sessions[index].unread = false;
        self.hide = false;
        Ok(())
    }

    /// A new session in the directory of the active one. `name` defaults to `shell N`. In a
    /// remote workspace, a terminal on the host instead: asked of the app at the next tick.
    fn open_session(&mut self, name: Option<String>) -> Result<(), String> {
        if self.remote {
            self.want_remote = Some(name.unwrap_or_default());
            return Ok(());
        }
        self.ensure_started();
        let cwd = self
            .sessions
            .get(self.active)
            .map(session_cwd)
            .filter(|cwd| cwd.is_dir())
            .unwrap_or_else(|| self.root.clone());
        let name = name.unwrap_or_else(|| self.fresh_name());
        self.add_session(name, cwd, None)
    }

    /// A client-side connection never participates in shell persistence or host reattachment.
    pub fn open_device(
        &mut self,
        name: &str,
        endpoint: session::device::Endpoint,
    ) -> Result<(), String> {
        self.dismiss_completion();
        if self.pending.is_empty() {
            self.started = true;
        } else {
            self.ensure_started();
        }
        if let Some(i) = self.sessions.iter().position(|s| s.name == name) {
            let old = &self.sessions[i];
            if old.endpoint().is_none() || (!old.exited() && old.endpoint() != Some(&endpoint)) {
                return Err(t!("This terminal name is in use. Close it first."));
            }
            if !old.exited() {
                self.activate(i);
                self.hide = false;
                return Ok(());
            }
            self.sessions[i] = TermSession::connect_device(name, &self.root, self.size, endpoint)?;
            self.activate(i);
        } else {
            let session = TermSession::connect_device(name, &self.root, self.size, endpoint)?;
            self.sessions.push(session);
            self.activate(self.sessions.len() - 1);
        }
        self.start_error = None;
        self.hide = false;
        Ok(())
    }

    pub fn show_device(&mut self, name: &str, reconnect: bool) -> Result<(), String> {
        let i = self
            .sessions
            .iter()
            .position(|s| s.name == name && s.endpoint().is_some())
            .ok_or_else(|| t!("Device session closed."))?;
        if reconnect && self.sessions[i].exited() {
            return self.open_device(name, self.sessions[i].endpoint().unwrap().clone());
        }
        self.activate(i);
        self.hide = false;
        Ok(())
    }

    pub fn device_sessions(&self) -> Vec<(String, bool)> {
        self.sessions
            .iter()
            .filter(|s| s.endpoint().is_some())
            .map(|s| (s.name.clone(), !s.exited()))
            .collect()
    }

    /// Active imports have no entry in the saved workspace layout.
    pub fn shown_host_imports(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.sessions.iter().filter_map(|s| {
            s.imported_instance()?;
            if !s.host_is_shown() {
                return None;
            }
            Some((s.host_session_name()?.to_owned(), s.name.clone()))
        })
    }

    /// Show a live shell without claiming it as a terminal owned by this workspace.
    pub fn resume_host_session(&mut self, name: &str, instance: &str) -> Result<(), String> {
        self.resume_host_session_as(name, instance, name)
    }

    /// A human-readable tab label is never used as the remote attach key.
    pub fn resume_host_session_as(
        &mut self,
        name: &str,
        instance: &str,
        label: &str,
    ) -> Result<(), String> {
        let dialer = self
            .host_dialer
            .clone()
            .ok_or_else(|| t!("no connection to the host's robotou server"))?;
        if instance.is_empty() || name.is_empty() || !self.remote {
            return Err(t!("Refresh the host session list and try again."));
        }
        self.ensure_started();
        if let Some(index) = self.sessions.iter().position(|s| {
            s.host_session_name() == Some(name)
                && (s.imported_instance() == Some(instance)
                    || (s.imported_instance().is_none() && s.host_is_shown()))
                && !s
                    .relaunch
                    .as_ref()
                    .is_some_and(|r| matches!(r.state, relaunch::RelaunchState::Ended(_)))
        }) {
            self.activate(index);
            self.sessions[index].unread = false;
            self.hide = false;
            return Ok(());
        }
        let base = format!("{label} (host)");
        let mut tab = base.clone();
        let mut suffix = 2;
        while self.sessions.iter().any(|s| s.name == tab) {
            tab = format!("{base} {suffix}");
            suffix += 1;
        }
        let args = [name.to_owned(), ".".into()];
        let mut shell = TermSession::on_host(
            &tab,
            &self.root,
            self.size,
            &args,
            Some(dialer),
            Some(instance.into()),
        )
        .map_err(|e| e.to_string())?;
        shell.relaunch = Some(relaunch::Relaunch::pending(
            session::HOST_PROGRAM,
            &args,
            Duration::from_secs(1),
        ));
        self.sessions.push(shell);
        self.activate(self.sessions.len() - 1);
        self.start_error = None;
        self.hide = false;
        Ok(())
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
            let ended = self.sessions[index]
                .relaunch
                .as_ref()
                .is_some_and(|r| matches!(r.state, relaunch::RelaunchState::Ended(_)));
            if !ended {
                self.activate(index);
                self.sessions[index].unread = false;
                return Ok(());
            }
            // Before the first attachment, the old session owns accepted input. Revive it rather
            // than replacing its queue when the user asks for the same terminal again.
            let reusable = self.sessions[index].is_on_host()
                && !self.sessions[index].host_was_shown()
                && self.sessions[index]
                    .relaunch
                    .as_ref()
                    .is_some_and(|r| r.program == program && r.args.as_slice() == args);
            if reusable {
                let session = &mut self.sessions[index];
                let mut retry = session.relaunch.take().expect("checked above");
                let retrying = retry.retry_now(Instant::now());
                if retrying && session.begin_host_attachment() {
                    retry.connecting();
                }
                session.relaunch = Some(retry);
                if retrying {
                    session.unread = false;
                    self.activate(index);
                    self.start_error = None;
                    self.hide = false;
                    return Ok(());
                }
            }
            // An ended one is otherwise started afresh in its place, which on a host shows the
            // session its server still runs there.
            self.sessions.remove(index);
        }
        let mut session = if self.detached {
            TermSession::detached(name, &self.root, self.size)
        } else {
            TermSession::spawn_argv_with_host(
                name,
                &self.root,
                self.size,
                program,
                args,
                self.host_dialer.as_ref(),
            )
            .map_err(|err| {
                t!(
                    "cannot start {program}: {err}",
                    program,
                    err = format!("{err:#}")
                )
            })?
        };
        let mut r = if session.is_on_host() {
            relaunch::Relaunch::pending(program, args, first_retry)
        } else {
            relaunch::Relaunch::new(program, args, first_retry)
        };
        r.once = !relaunch;
        session.relaunch = Some(r);
        self.sessions.push(session);
        self.activate(self.sessions.len() - 1);
        self.start_error = None;
        self.hide = false;
        Ok(())
    }

    /// Closes the session called `name`, if there is one. Unlike closing the last shell, this
    /// starts no new one.
    pub fn close_named(&mut self, name: &str) {
        if let Some(index) = self.sessions.iter().position(|s| s.name == name) {
            // Close the final host import exactly like its tab button. Otherwise an
            // empty visible panel would ask for an unrelated default host shell.
            if self.sessions[index].imported_instance().is_some() {
                self.close_tab(index);
                return;
            }
            let mut gone = self.sessions.remove(index);
            gone.kill();
            if let Some(name) = &gone.kept {
                kept::end(name);
            }
            if self.sessions.is_empty() {
                self.active = 0;
                self.asked_remote = false;
            } else {
                self.activate(self.active.min(self.sessions.len() - 1));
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
    fn relaunch_due(&mut self, now: Instant, ctx: &mut Ctx) -> bool {
        let mut changed = false;
        let (root, size) = (self.root.clone(), self.size);
        let host_dialer = self.host_dialer.clone();
        let mut index = 0;
        while index < self.sessions.len() {
            let session = &mut self.sessions[index];
            let Some(mut r) = session.relaunch.take() else {
                index += 1;
                continue;
            };
            let mut refused_new = false;
            for event in session.take_host_events() {
                changed = true;
                match event {
                    session::HostEvent::Attached => {
                        session.host_attachment_succeeded();
                        r.relaunched(now);
                    }
                    session::HostEvent::AttachFailed { connection, error } => {
                        let attach_error =
                            format!("{}: {error}", t!("cannot show the terminal on the host"));
                        if connection {
                            let gave_up = r.launch_failed(now);
                            session.note(&format!(
                                "\r\n[robotou: {}]\r\n",
                                t!("cannot reconnect: {err}", err = attach_error)
                            ));
                            if let Some(note) = gave_up {
                                session.note(&note);
                            }
                        } else if !session.host_was_shown() {
                            ctx.notify(attach_error);
                            refused_new = true;
                            break;
                        } else {
                            session.note(&format!("\r\n[robotou: {attach_error}]\r\n"));
                            r.refused(attach_error);
                        }
                    }
                }
            }
            if refused_new {
                let mut gone = self.sessions.remove(index);
                gone.kill();
                self.after_removal(index);
                continue;
            }
            if !session.host_is_closing()
                && r.state == relaunch::RelaunchState::Running
                && session.exited()
                && session.taken_elsewhere()
            {
                session.note(&r.taken());
                changed = true;
            } else if !session.host_is_closing()
                && r.state == relaunch::RelaunchState::Running
                && session.exited()
            {
                if let Some(status) = session.exit_status() {
                    session.note(&r.ended(status.exit_code(), status.signal(), now));
                    changed = true;
                }
            }
            if !session.host_is_closing() && r.due(now) {
                if r.program == session::HOST_PROGRAM {
                    if session.begin_host_attachment() {
                        r.connecting();
                        changed = true;
                    }
                } else {
                    match TermSession::spawn_argv_with_host(
                        &session.name,
                        &root,
                        size,
                        &r.program,
                        &r.args,
                        host_dialer.as_ref(),
                    ) {
                        Ok(mut fresh) => {
                            r.relaunched(now);
                            fresh.unread = session.unread;
                            *session = fresh;
                        }
                        Err(err) => {
                            let gave_up = r.launch_failed(now);
                            session.note(&format!(
                                "\r\n[robotou: {}]\r\n",
                                t!("cannot reconnect: {err}", err = format!("{err:#}"))
                            ));
                            if let Some(note) = gave_up {
                                session.note(&note);
                            }
                        }
                    }
                    changed = true;
                }
            }
            session.relaunch = Some(r);
            index += 1;
        }
        changed
    }

    /// Makes host terminals waiting for the connection retry on the next tick.
    fn connection_ready(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        for session in &mut self.sessions {
            let Some(relaunch) = session.relaunch.as_mut() else {
                continue;
            };
            if relaunch.program != session::HOST_PROGRAM {
                continue;
            }
            let before = relaunch.state.clone();
            relaunch.connection_ready(now);
            changed |= relaunch.state != before;
        }
        changed
    }

    /// The first kept session name of this workspace that no sub-tab uses and no other
    /// robotou shows.
    fn fresh_kept_name(&self) -> String {
        let used: Vec<&str> = self
            .sessions
            .iter()
            .filter_map(|s| s.kept.as_deref())
            .chain(self.pending.iter().filter_map(|s| s.kept.as_deref()))
            .collect();
        (1..)
            .map(|n| kept::session_name(&self.root, n))
            .find(|name| !used.contains(&name.as_str()) && !kept::attached(name))
            .unwrap_or_default()
    }

    fn host_terminal_sessions(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|s| s.imported_instance().is_none())
            .filter_map(TermSession::host_session_name)
            .map(str::to_string)
            .collect()
    }

    /// Ends one host terminal and removes its sub-tab. Its live worker owns the kill; a waiting
    /// terminal returns false so the caller can kill it after the tab can no longer reconnect.
    fn end_host_terminal(&mut self, name: &str) -> Option<(String, bool)> {
        let index = self.sessions.iter().position(|session| {
            session.imported_instance().is_none() && session.host_session_name() == Some(name)
        })?;
        let gone = self.sessions.remove(index);
        let tab = gone.name.clone();
        let worker_owns_kill = gone.end_host_when_stalled();
        self.after_removal(index);
        Some((tab, worker_owns_kill))
    }

    /// Ends every host terminal after work already queued for a live attachment. The returned
    /// names are owned by those workers; other names can be killed separately.
    fn end_host_terminals(&mut self, deadline: Instant) -> Vec<String> {
        self.sessions
            .iter()
            .filter_map(|session| {
                if session.imported_instance().is_some() {
                    session.detach_host_for_exit(deadline);
                    return None;
                }
                let name = session.host_session_name()?;
                session.end_host(deadline).then(|| name.to_string())
            })
            .collect()
    }

    /// Detaches every host terminal while robotou leaves them running.
    fn detach_host_terminals(&self, deadline: Instant) {
        for session in &self.sessions {
            session.detach_host_for_exit(deadline);
        }
    }

    fn wait_host_terminals(&self, deadline: Instant) {
        for session in &self.sessions {
            session.wait_host_closed(deadline);
        }
    }

    /// Ends every kept session of this pane, started or still waiting to be (`quit`).
    pub fn end_kept(&mut self) {
        for name in self
            .sessions
            .iter()
            .filter_map(|s| s.kept.clone())
            .chain(self.pending.iter().filter_map(|s| s.kept.clone()))
        {
            kept::end(&name);
        }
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
        let active = (self.active as i64 + i64::from(delta)).rem_euclid(count) as usize;
        self.activate(active);
        self.selection = None;
        self.sessions[self.active].unread = false;
    }

    /// Kills the active session. Closing the last one hides the panel; showing it again starts
    /// a fresh session.
    fn close_active(&mut self) -> Result<(), String> {
        if self.sessions.is_empty() {
            self.hide = true;
            return Ok(());
        }
        self.close_tab(self.active);
        Ok(())
    }

    fn close_tab(&mut self, index: usize) {
        let mut gone = self.sessions.remove(index);
        if gone.host_is_shown() && gone.imported_instance().is_none() {
            // Unlike workspace detach, an explicit close ends the displayed host shell.
            // Its worker reserves the name before a replacement can attach to it.
            gone.end_host_when_stalled();
        } else {
            // Never kill a disconnected or not-yet-shown host session by name.
            gone.kill();
        }
        // Closed by hand: its kept session goes too.
        if let Some(name) = &gone.kept {
            kept::end(name);
        }
        if index == self.active {
            self.after_removal(index);
        } else if index < self.active {
            self.active -= 1;
        }
    }

    /// After the session at `index` went: the one before it is active, or, with none left, the
    /// panel is hidden.
    fn after_removal(&mut self, index: usize) {
        self.selection = None;
        if self.sessions.is_empty() {
            self.active = 0;
            self.hide = true;
            self.asked_remote = false;
        } else {
            self.activate(index.saturating_sub(1).min(self.sessions.len() - 1));
        }
    }

    /// Removes the sessions whose program ended by itself (`exit` typed, the kept session
    /// closed), as a terminal closes its tab; says so when it ended with an error. A remote
    /// shell that lost its connection for good stays, with its note, until closed.
    fn remove_ended(&mut self, ctx: &mut Ctx) -> bool {
        let mut changed = false;
        let mut index = 0;
        while index < self.sessions.len() {
            let session = &mut self.sessions[index];
            if session.endpoint().is_some() {
                index += 1;
                continue;
            }
            let ended = match &session.relaunch {
                Some(r) => r.ended_by_itself,
                None => session.exited(),
            };
            if !ended {
                index += 1;
                continue;
            }
            let code = session.exit_status().map(|s| s.exit_code()).unwrap_or(0);
            if code != 0 && session.relaunch.is_none() {
                ctx.notify(t!(
                    "{name} exited with code {code}",
                    name = session.name,
                    code
                ));
            }
            self.sessions.remove(index);
            let active = self.active;
            if (index < active || active >= self.sessions.len()) && !self.sessions.is_empty() {
                self.activate(active.saturating_sub(1));
            }
            if self.sessions.is_empty() {
                self.after_removal(0);
            }
            changed = true;
        }
        changed
    }

    /// Switches to or from a remote workspace's terminals: see [`TerminalPane::remote`].
    fn set_remote(&mut self, on: bool) {
        self.remote = on;
        self.want_remote = None;
        self.asked_remote = false;
    }

    fn rename_active(&mut self, name: &str) -> Result<(), String> {
        if self
            .sessions
            .get(self.active)
            .is_some_and(|s| s.endpoint().is_some())
        {
            return Err(t!(
                "Close this terminal before editing or deleting its profile."
            ));
        }
        let name = name.trim();
        if name.is_empty() {
            return Err(t!("usage: term rename <name>"));
        }
        let session = self
            .sessions
            .get_mut(self.active)
            .ok_or_else(|| t!("no terminal session to rename"))?;
        session.name = name.to_string();
        Ok(())
    }

    /// Types `text` and Enter into the active session, starting one if there is none.
    fn run_text(&mut self, text: &str) -> Result<(), String> {
        self.dismiss_completion();
        self.open_if_empty()?;
        let mut line = text.as_bytes().to_vec();
        line.push(b'\r');
        if let Some(session) = self.sessions.get_mut(self.active) {
            session.set_scrollback(0);
            session.write_user(&line, UserInputKind::Programmatic, false)?;
        }
        Ok(())
    }

    /// Types `line` and Enter into the session called `name`, creating it in the files root when
    /// it does not exist, and makes it the active session.
    fn type_into_named(&mut self, name: &str, line: &str) -> Result<(), String> {
        self.dismiss_completion();
        self.ensure_started();
        let index = match self.sessions.iter().position(|s| s.name == name) {
            Some(index) => index,
            None => {
                self.add_session(name.to_string(), self.root.clone(), None)?;
                self.sessions.len() - 1
            }
        };
        self.activate(index);
        self.sessions[index].unread = false;
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\r');
        let session = &mut self.sessions[index];
        session.set_scrollback(0);
        session.write_user(&bytes, UserInputKind::Programmatic, false)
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
            ctx.notify(t!("nothing selected: drag over text with the mouse (Shift+drag in programs that use the mouse)"));
            return;
        };
        let Some(session) = self.sessions.get(self.active) else {
            return;
        };
        let text = session.screen_with(|screen| selection.text(screen));
        self.copy_text(&text, ctx);
    }

    /// Puts `text` on the clipboard and says so.
    fn copy_text(&mut self, text: &str, ctx: &mut Ctx) {
        if text.is_empty() {
            return;
        }
        let copied = self.clipboard.set(text);
        let count = text.chars().count();
        let what = if count == 1 {
            t!("copied 1 character")
        } else {
            t!("copied {count} characters", count)
        };
        ctx.notify(format!("{what}{}", copied_note(copied)));
    }

    /// Pastes the clipboard into the active session.
    fn paste_clipboard(&mut self) -> Result<(), String> {
        match self.clipboard.get() {
            Some(text) => self.paste(&text),
            None => Err(t!("the clipboard is empty")),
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
                if ctx.triple_click() {
                    // The whole row, up to its last character.
                    let line = self.sessions.get(self.active).and_then(|session| {
                        session.screen_with(|screen| selection::line_at(screen, cell.0))
                    });
                    if line.is_some() {
                        self.selection = line;
                        self.copy_selection(ctx);
                    }
                } else if ctx.double_click() {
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
        self.dismiss_completion();
        self.open_if_empty()?;
        self.selection = None;
        if let Some(session) = self.sessions.get_mut(self.active) {
            let bytes = keys::paste_bytes(text, session.screen_with(|s| s.bracketed_paste()));
            session.set_scrollback(0);
            session.write_user(&bytes, UserInputKind::Paste, false)?;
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
                    None if s.exited() => text.push_str(&format!(" {}", t!("(exited)"))),
                    None => {}
                }
                text.push_str(" × ");
                (text, i == self.active)
            })
            .collect()
    }

    fn draw_tabs(&mut self, area: Rect, buf: &mut Buffer) {
        let mut labels = self.tab_labels();
        let width = usize::from(area.width);
        let limit = width.min((width / labels.len()).saturating_sub(1).max(12));
        let mut first = 0;
        let mut used = 0;
        for (i, (text, _)) in labels.iter_mut().enumerate() {
            if cells::width(text) > limit {
                let name = text.trim_end_matches(" × ");
                *text = if limit >= 5 {
                    format!("{} × ", cells::cut(name, limit - 3))
                } else {
                    cells::cut(name, limit)
                };
            }
            let size = cells::width(text);
            while used + size > width && first < i && i <= self.active {
                used -= self.strip[first].1 + 1;
                first += 1;
            }
            if used + size > width {
                break;
            }
            self.strip.push((self.sessions[i].tab_id, size));
            used += size + 1;
        }
        let end = self.strip.len();
        self.strip.drain(..first);
        view::draw_strip(area, buf, &labels[first..end]);
    }

    fn tab_hit(&self, column: u16) -> Option<(usize, bool)> {
        if self.strip.is_empty() {
            // Before the first frame, only allow selection.
            let (index, _) = mouse::strip_hit(
                self.tab_labels().iter().map(|(text, _)| cells::width(text)),
                column,
            )?;
            return Some((index, false));
        }
        let (at, close) = mouse::strip_hit(self.strip.iter().map(|(_, width)| *width), column)?;
        let (id, width) = self.strip[at];
        let index = self.sessions.iter().position(|s| s.tab_id == id)?;
        Some((index, close && width >= 5))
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
        if self.completion_popup.is_some() {
            if self.completion_popup_is_live() && ev.kind == MouseEventKind::Down(MouseButton::Left)
            {
                if let Some(displayed) = self
                    .completion_popup
                    .as_ref()
                    .and_then(|popup| popup.item_at(ev.column, ev.row))
                {
                    if self.accept_completion_item(displayed, ctx) {
                        return Handled::Yes;
                    }
                }
            }
            self.dismiss_completion();
        }
        if ev.row == 0 {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                match self.tab_hit(ev.column) {
                    Some((index, true)) if !ctx.double_click() && !ctx.triple_click() => {
                        self.close_tab(index)
                    }
                    Some((index, false)) => {
                        self.activate(index);
                        self.sessions[index].unread = false;
                    }
                    _ => {}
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
        // Leave applications that requested mouse reporting in control.
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && ev.modifiers.contains(KeyModifiers::CONTROL)
            && mode == MouseProtocolMode::None
        {
            if let Some(link) = self.output_link(body.row, body.column) {
                match link {
                    output::Link::Url(url) => ctx.run("browser.new_tab", vec![url]),
                    output::Link::Image(image) => {
                        let path = self.place_path(&image);
                        ctx.run(
                            if robotou_core::links::terminal_image(&path) {
                                "file.preview_image"
                            } else {
                                "file.preview_window"
                            },
                            vec![path.to_string_lossy().into_owned()],
                        );
                    }
                    output::Link::Source(place) => {
                        let path = self.place_path(&place.path);
                        let at = |n: Option<u32>| n.unwrap_or(1).saturating_sub(1);
                        ctx.open_at(path, at(place.line), at(place.col));
                    }
                }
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
                    if let Err(message) = session.write_user(&bytes, UserInputKind::Unsafe, false) {
                        ctx.notify(message);
                    }
                }
            }
        }
        Handled::Yes
    }

    /// Resolve the visible link once for both hover and activation.
    fn output_link(&self, row: u16, column: u16) -> Option<output::Link> {
        let session = self.sessions.get(self.active)?;
        let link = session.screen_with(|s| output::link_at(s, row, column))?;
        // Device output and independent SSH connections have no workspace file backend.
        if matches!(link, output::Link::Image(_)) && !self.can_preview_image(session) {
            return None;
        }
        Some(link)
    }

    fn can_preview_image(&self, session: &TermSession) -> bool {
        session.endpoint().is_none() && (self.remote || session.relaunch.is_none())
    }

    /// Where a path printed in the active session is: from the shell's directory for a local
    /// shell; as printed for a host's, which the app takes from the workspace root.
    fn place_path(&self, printed: &str) -> PathBuf {
        let path = PathBuf::from(printed);
        match self.sessions.get(self.active) {
            Some(session) if !path.is_absolute() && !self.remote && session.relaunch.is_none() => {
                session.current_cwd().join(path)
            }
            _ => path,
        }
    }

    /// Clears the active session's screen and scrollback.
    fn clear_active(&mut self) -> Result<(), String> {
        if self.alternate_screen() {
            return Err(t!("not while a program uses the whole terminal"));
        }
        self.selection = None;
        match self.sessions.get_mut(self.active) {
            Some(session) => session.clear(),
            None => Err(t!("no terminal session")),
        }
    }

    /// Whether the active program is on the alternate screen (vim, less, htop and so on).
    fn alternate_screen(&self) -> bool {
        self.sessions
            .get(self.active)
            .is_some_and(|s| s.screen_with(|screen| screen.alternate_screen()))
    }
}

impl Pane for TerminalPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        vec![
            Tool::new("+", "term.new", "New terminal"),
            Tool::new("◫", "pane.split_right", "Split right"),
            Tool::new("⬒", "pane.split_down", "Split down"),
            Tool::new("×", "term.close", "Close this terminal"),
        ]
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Terminal
    }

    fn title(&self) -> String {
        "terminal".into()
    }

    fn palette_values(&self, id: &str) -> Vec<String> {
        if id == "term.rename" {
            self.sessions
                .iter()
                .filter(|session| session.kept.is_some())
                .map(|session| session.name.clone())
                .chain(
                    self.pending
                        .iter()
                        .filter(|session| session.kept.is_some())
                        .map(|session| session.name.clone()),
                )
                .collect()
        } else {
            Vec::new()
        }
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Terminal {
            return;
        }
        self.selection = None;
        if let Some(session) = self.sessions.get(self.active) {
            session.set_scrollback(session.scrollback_len().saturating_sub(first));
        }
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.strip.clear();
        self.displayed_suggestion = None;
        self.set_pane_focus(focused && !area.is_empty());
        if area.is_empty() {
            return;
        }
        self.resize((area.height.saturating_sub(1), area.width));
        if !self.opening_host || !self.pending.is_empty() {
            self.ensure_started();
        }
        // Don't replace a just-closed session or race a pending host connection.
        if self.sessions.is_empty()
            && !self.hide
            && !self.opening_host
            && self.start_error.is_none()
        {
            if self.remote {
                // Shown with nothing on the host yet: ask for a terminal there, once.
                if !self.asked_remote {
                    self.asked_remote = true;
                    self.want_remote.get_or_insert_with(String::new);
                }
            } else if !self.detached {
                // Shown again after its last session was closed.
                if let Err(message) = self.open_session(None) {
                    self.start_error = Some(message);
                }
            }
        }
        if self.sessions.is_empty() {
            let text = match &self.start_error {
                Some(message) => t!("terminal: {message}", message),
                None if self.remote || self.opening_host => {
                    t!("terminal on the host: opening… (remote terminal opens one)")
                }
                None => t!("terminal (not started)"),
            };
            view::draw_message(area, buf, &text);
            return;
        }
        let [strip, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        self.draw_tabs(strip, buf);
        if body.is_empty() {
            return;
        }
        // Background sub-tabs must format output at the same width as the visible one.
        self.resize((body.height, body.width));
        let body = self.draw_splits(body, buf);
        let selection = self.selection;
        let mut popup = self.completion_popup.take();
        if !focused || selection.is_some() {
            if let Some(open) = popup.take() {
                self.completion_engine.cancel(open.generation);
            }
        }
        if let Some(session) = self.sessions.get_mut(self.active) {
            session.unread = false;
            if let Some(mut open) = popup {
                let context = open.context.clone();
                if session
                    .screen_with_completion(&context, |screen| {
                        view::draw_screen(body, buf, screen, focused, selection.as_ref());
                        // Native images are deliberately hidden under terminal overlays.
                        completion::draw_popup(body, buf, &mut open);
                    })
                    .is_some()
                {
                    self.completion_popup = Some(open);
                } else {
                    self.completion_engine.cancel(open.generation);
                    session.screen_with(|screen| {
                        view::draw_screen(body, buf, screen, focused, selection.as_ref())
                    });
                }
            } else {
                let graphics = session.graphics_snapshot();
                let drawn = session.screen_with_suggestion(self.size, |screen, suggestion| {
                    view::draw_screen(body, buf, screen, focused, selection.as_ref());
                    if selection.is_none() {
                        graphics.draw(body, screen);
                    }
                    let suggestion = suggestion.filter(|_| focused && selection.is_none());
                    if let Some(ghost) = &suggestion {
                        view::draw_ghost(body, buf, ghost.cursor, &ghost.shown);
                    }
                    suggestion
                });
                self.displayed_suggestion = drawn.map(|suggestion| (self.active, suggestion));
            }
            let scrollback = session.scrollback();
            let mouse = session.screen_with(|screen| screen.mouse_protocol_mode());
            if scrollback > 0 && mouse == MouseProtocolMode::None {
                let shown = body.height as usize;
                let history = session.scrollback_len();
                let position = robotou_core::ScrollPosition::new(
                    history.saturating_add(shown),
                    shown,
                    history.saturating_sub(scrollback),
                );
                if let Some(region) = draw_terminal_scrollbar(
                    body,
                    position,
                    session.scroll_content.get(),
                    focused,
                    buf,
                ) {
                    scrollbars.push(region);
                }
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.kind == KeyEventKind::Release || self.sessions.is_empty() {
            return Handled::No;
        }
        // Every event not consumed by a live popup dismisses it before retaining normal behavior.
        if self.completion_popup.is_some() && !self.completion_popup_is_live() {
            self.dismiss_completion();
        }
        // Ctrl+Shift+C and Ctrl+Shift+V copy and paste, as in other terminals; the program never
        // sees them (it could not tell them from Ctrl+C and Ctrl+V).
        if key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        {
            match key.code {
                KeyCode::Char('c' | 'C') => {
                    self.dismiss_completion();
                    self.copy_selection(ctx);
                    return Handled::Yes;
                }
                KeyCode::Char('v' | 'V') => {
                    self.dismiss_completion();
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
            self.dismiss_completion();
            let page = self.size.0.max(1) as isize;
            let delta = if key.code == KeyCode::PageUp {
                page
            } else {
                -page
            };
            self.scroll(delta);
            return Handled::Yes;
        }
        if self.completion_popup.is_some() {
            if key.modifiers.is_empty() {
                match key.code {
                    KeyCode::Up => {
                        self.completion_popup.as_mut().unwrap().move_by(-1);
                        return Handled::Yes;
                    }
                    KeyCode::Down => {
                        self.completion_popup.as_mut().unwrap().move_by(1);
                        return Handled::Yes;
                    }
                    KeyCode::Enter => {
                        let displayed = self
                            .completion_popup
                            .as_ref()
                            .and_then(CompletionPopup::displayed_selection);
                        if let Some(displayed) = displayed {
                            if self.accept_completion_item(displayed, ctx) {
                                return Handled::Yes;
                            }
                        }
                        self.dismiss_completion();
                    }
                    KeyCode::Esc => {
                        self.dismiss_completion();
                        return Handled::Yes;
                    }
                    KeyCode::Tab | KeyCode::BackTab => self.dismiss_completion(),
                    _ => self.dismiss_completion(),
                }
            } else {
                self.dismiss_completion();
            }
        }
        let ctrl_space =
            key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char(' ' | '@'));
        if ctrl_space && self.open_completion() {
            return Handled::Yes;
        }
        if key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Right | KeyCode::End)
            && self.assistance_focused
            && self.selection.is_none()
        {
            if let Some((index, displayed)) = self.displayed_suggestion.clone() {
                if index == self.active {
                    let Some(session) = self.sessions.get_mut(self.active) else {
                        return Handled::No;
                    };
                    session.set_scrollback(0);
                    match session.accept_suggestion(&displayed) {
                        Ok(true) => {
                            self.displayed_suggestion = None;
                            self.selection = None;
                            return Handled::Yes;
                        }
                        Ok(false) => {}
                        Err(message) => {
                            self.displayed_suggestion = None;
                            ctx.notify(message);
                            self.selection = None;
                            return Handled::Yes;
                        }
                    }
                }
            }
        }
        let Some(session) = self.sessions.get_mut(self.active) else {
            return Handled::No;
        };
        let app_cursor = session.screen_with(|s| s.application_cursor());
        let Some(bytes) = keys::encode_key(key, app_cursor) else {
            return Handled::No;
        };
        session.set_scrollback(0);
        let kind = input_kind(key, app_cursor);
        let normal = session.scrollback() == 0
            && !app_cursor
            && !session.screen_with(|screen| screen.alternate_screen());
        if let Err(message) = session.write_user(&bytes, kind, normal) {
            ctx.notify(message);
        }
        self.selection = None;
        Handled::Yes
    }

    fn app_key(&mut self, _key: KeyEvent) {
        self.dismiss_completion();
    }

    fn app_mouse(&mut self, _event: MouseEvent) {
        self.dismiss_completion();
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let Some(ev) = self.split_mouse(ev, ctx.double_click()) else {
            return Handled::Yes;
        };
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

    fn sub_tab_count(&self) -> usize {
        self.sessions.len()
    }

    fn terminal_tab_at(&self, column: u16) -> Option<(u64, bool)> {
        let (index, _) = self.tab_hit(column)?;
        Some((self.sessions[index].tab_id, index == self.active))
    }

    fn recent_output_in(&self, name: &str, lines: usize) -> Option<String> {
        let session = self.sessions.iter().find(|s| s.name == name)?;
        Some(session.recent_lines(lines).join("\n"))
    }

    fn host_terminal_shown(&self, name: &str) -> bool {
        self.sessions
            .iter()
            .find(|session| session.name == name)
            .is_some_and(TermSession::host_is_shown)
    }

    fn host_terminal_sessions(&self) -> Vec<String> {
        TerminalPane::host_terminal_sessions(self)
    }

    fn end_host_terminal(&mut self, session: &str) -> Option<(String, bool)> {
        TerminalPane::end_host_terminal(self, session)
    }

    fn kept_prefix(&self) -> Option<String> {
        Some(kept::workspace_prefix(&self.root))
    }

    fn end_host_terminals(&mut self, deadline: Instant) -> Vec<String> {
        TerminalPane::end_host_terminals(self, deadline)
    }

    fn detach_host_terminals(&mut self, deadline: Instant) {
        TerminalPane::detach_host_terminals(self, deadline);
    }

    fn wait_host_terminals(&self, deadline: Instant) {
        TerminalPane::wait_host_terminals(self, deadline);
    }

    fn terminal_exit_options(&self) -> (bool, bool) {
        // A restored but not yet displayed kept shell is still ended by `end_kept`.
        let mut resumable = self.pending.iter().any(|tab| tab.kept.is_some());
        let mut temporary = false;
        for session in &self.sessions {
            if session.imported_instance().is_some() {
                continue;
            }
            if session.kept.is_some() || session.host_session_name().is_some() {
                resumable = true;
            } else if !self.detached && !session.exited() {
                temporary = true;
            }
        }
        (resumable, temporary)
    }

    fn kept_sessions(&self) -> Vec<(String, String)> {
        self.sessions
            .iter()
            .filter_map(|s| Some((s.name.clone(), s.kept.clone()?)))
            .collect()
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
            | PaneEvent::Moved { .. }
            | PaneEvent::Removed(_)
            | PaneEvent::FilesChanged(_)
            | PaneEvent::Locations { .. }
            | PaneEvent::AgentDraftAdd(_)
            | PaneEvent::AgentSendExpanded { .. }
            | PaneEvent::AgentToolResult { .. }
            | PaneEvent::AgentPreview { .. }
            | PaneEvent::DebugMarks(_)
            | PaneEvent::Debug(_)
            | PaneEvent::Sessions(_)
            | PaneEvent::SessionsEnded(_)
            | PaneEvent::DeleteGroupChecked { .. }
            | PaneEvent::DeleteEntryChecked { .. }
            | PaneEvent::WorkspaceFileOperationInterrupted { .. }
            | PaneEvent::WorkspaceFileOperationFinished { .. }
            | PaneEvent::ReplaceApplying
            | PaneEvent::ReplaceResults { .. } => Ok(()),
        };
        if let Err(message) = result {
            ctx.notify(message);
        }
    }

    fn menu(&self) -> Vec<MenuItem> {
        let mut items: Vec<_> = [
            ("Alt+T", "new session", "term.new"),
            ("Ctrl+Alt+\\", "Split right", "pane.split_right"),
            ("Ctrl+Alt+-", "Split down", "pane.split_down"),
            ("Alt+W", "close session", "term.close"),
            ("F2", "rename session", "term.rename_prompt"),
            ("u", "scroll to bottom", "term.scroll_bottom"),
            ("Ctrl+Shift+C", "copy selection", "term.copy"),
            ("Ctrl+Shift+V", "paste", "term.paste_clipboard"),
            ("d", "clear", "term.clear"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.to_string(),
            label: label.to_string(),
            command: command.into(),
        })
        .collect();
        if self.preview_selection().is_some() {
            items.push(MenuItem {
                key: String::new(),
                label: "Preview image in terminal".into(),
                command: "file.preview_image".into(),
            });
            items.push(MenuItem {
                key: String::new(),
                label: "Preview in editor".into(),
                command: "file.preview_window".into(),
            });
        }
        items
    }

    /// On a URL or a file place in the output: what Ctrl+click does with it.
    fn tooltip(&self, column: u16, row: u16) -> Option<Vec<String>> {
        if row == 0 {
            let (index, close) = self.tab_hit(column)?;
            let name = self.sessions[index].name.clone();
            return Some(if close {
                vec![t!("Close this terminal"), name]
            } else {
                vec![name]
            });
        }
        let session = self.sessions.get(self.active)?;
        if session.screen_with(|s| s.mouse_protocol_mode()) != MouseProtocolMode::None {
            return None;
        }
        match self.output_link(row - 1, column)? {
            output::Link::Url(url) => Some(vec![url, t!("Ctrl+click opens it in the browser")]),
            output::Link::Image(path) => Some(vec![
                path.clone(),
                if robotou_core::links::terminal_image(Path::new(&path)) {
                    t!("Ctrl+click previews this image in the terminal")
                } else {
                    t!("Ctrl+click previews this image in a separate window")
                },
            ]),
            output::Link::Source(place) => {
                let mut shown = place.path;
                if let Some(n) = place.line {
                    shown.push_str(&format!(":{n}"));
                }
                Some(vec![shown, t!("Ctrl+click opens it in the editor")])
            }
        }
    }

    fn preview_selection(&self) -> Option<PathBuf> {
        let selection = self.selection?;
        let session = self.sessions.get(self.active)?;
        if !self.can_preview_image(session) {
            return None;
        }
        let text = session.screen_with(|s| selection.text(s));
        output::image_path(&text).map(|image| self.place_path(image))
    }

    fn context_menu(&self) -> Vec<MenuItem> {
        // Copy and paste first; then the shortcut menu's entries.
        let mut items = self.menu();
        items.sort_by_key(|item| {
            !matches!(item.command.as_str(), "term.copy" | "term.paste_clipboard")
        });
        items
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("drag", "select and copy"),
            ("Ctrl+Shift+V", "paste"),
            (">subtab.new", "new"),
            (">subtab.close", "close"),
            (">subtab.prev|subtab.next", "switch"),
            ("Shift+PgUp", "scroll"),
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
                    kept: spec.kept.clone(),
                })
                .collect();
            (saved, self.pending_active)
        } else {
            // Commands run instead of a shell (remote terminals) mean nothing without their
            // connection, so they are not restored.
            let saved = self
                .sessions
                .iter()
                .filter(|s| s.relaunch.is_none() && s.endpoint().is_none())
                .map(|s| SavedSession {
                    name: s.name.clone(),
                    cwd: session_cwd(s).to_string_lossy().into_owned(),
                    kept: s.kept.clone(),
                })
                .collect();
            let before = self.sessions[..self.active.min(self.sessions.len())]
                .iter()
                .filter(|s| s.relaunch.is_none() && s.endpoint().is_none())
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
        self.tick_ctx(&mut Ctx::new())
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let now = Instant::now();
        let mut changed = self.relaunch_due(now, ctx);
        if let Some(popup) = &mut self.completion_popup {
            changed |= popup.poll(&mut self.completion_engine);
        }
        for session in &self.sessions {
            session.tick_probe(now);
            changed |= session.flush_stale_sync(now);
        }
        changed |= self.remove_ended(ctx);
        if let Some(name) = self.want_remote.take() {
            let args = if name.is_empty() {
                Vec::new()
            } else {
                vec![name]
            };
            ctx.run("remote.terminal_new", args);
        }
        if mem::take(&mut self.hide) {
            self.set_pane_focus(false);
            ctx.run("panel.hide_terminal", Vec::new());
            changed = true;
        }
        let mut copies = Vec::new();
        for (index, session) in self.sessions.iter_mut().enumerate() {
            if session.take_dirty() {
                changed = true;
                if index != self.active {
                    session.unread = true;
                }
                copies.extend(session.take_copies());
            }
        }
        // A program that copies with OSC 52 (Claude Code, vim, tmux) selected with the mouse
        // itself: its copy goes where robotou's own copies go.
        if let Some(text) = copies.pop() {
            self.copy_text(&text, ctx);
        }
        changed
    }

    fn esc_hint(&self) -> String {
        t!("goes to the program")
    }

    fn wants_esc(&self) -> bool {
        self.alternate_screen()
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        let result = match id {
            "term.assistance_focus" => {
                self.set_pane_focus(args == ["on"]);
                Ok(())
            }
            "term.resize" => match args {
                [rows, cols] => rows
                    .parse::<u16>()
                    .and_then(|rows| cols.parse::<u16>().map(|cols| (rows, cols)))
                    .map(|size| self.resize(size))
                    .map_err(|_| "usage: term.resize <rows> <cols>".to_string()),
                _ => Err("usage: term.resize <rows> <cols>".to_string()),
            },
            "term.new" => {
                let name = args.join(" ");
                let name = name.trim();
                self.open_session((!name.is_empty()).then(|| name.to_string()))
            }
            "term.rename" => self.rename_active(&args.join(" ")),
            "term.run" => {
                if args.is_empty() {
                    Err(t!("usage: term run <command>"))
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
            "term.close_tab" => {
                if let [id] = args {
                    if let Some(index) = id
                        .parse::<u64>()
                        .ok()
                        .and_then(|id| self.sessions.iter().position(|s| s.tab_id == id))
                    {
                        self.close_tab(index);
                    }
                }
                Ok(())
            }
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
                _ => Err(t!("usage: {id} <name> <program> [args…]", id)),
            },
            // The app can keep shells and `[terminal] keep_running` is on: new shells are kept.
            "term.keep_running" => {
                self.keep = args.first().is_some_and(|a| a == "on");
                Ok(())
            }
            "term.complete" => {
                let opened = self.open_completion();
                self.selection = None;
                if let Some(session) = self.sessions.get(self.active) {
                    session.set_scrollback(0);
                }
                if opened {
                    Ok(())
                } else if let Some(session) = self.sessions.get_mut(self.active) {
                    session.write_user(&[0], UserInputKind::Unsafe, false)
                } else {
                    Ok(())
                }
            }
            "term.configure_suggestions" => {
                self.suggestions = args.first().is_none_or(|value| value == "on");
                self.history_exclude = args.get(1..).unwrap_or_default().to_vec();
                match crate::history::configure_policy(
                    self.suggestions,
                    self.history_exclude.clone(),
                ) {
                    Ok(_) => {
                        if !self.suggestions {
                            crate::history::drop_all_rings();
                            self.dismiss_completion();
                        }
                        for session in &self.sessions {
                            session.configure_suggestions(self.suggestions);
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            "term.suggestions" => {
                self.suggestions = !self.suggestions;
                match crate::history::configure_policy(
                    self.suggestions,
                    self.history_exclude.clone(),
                ) {
                    Ok(_) => {
                        if !self.suggestions {
                            crate::history::drop_all_rings();
                            self.dismiss_completion();
                        }
                        for session in &self.sessions {
                            session.configure_suggestions(self.suggestions);
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            "term.history_clear" => {
                if args.first().is_some_and(|value| value == "all") {
                    let data = robotou_core::config::data_dir()
                        .unwrap_or_else(|| std::env::temp_dir().join("robotou"));
                    for session in &self.sessions {
                        session.clear_history_state();
                    }
                    crate::history::clear_all(&data);
                } else if self.sessions.is_empty() {
                    let data = robotou_core::config::data_dir()
                        .unwrap_or_else(|| std::env::temp_dir().join("robotou"));
                    crate::history::clear_identity(
                        &data,
                        crate::history::WorkspaceIdentity::local(&self.root, "bash"),
                    );
                } else {
                    for session in &self.sessions {
                        session.clear_history();
                    }
                }
                Ok(())
            }
            // `quit`: the kept shells end with robotou.
            "term.end_kept" => {
                self.end_kept();
                Ok(())
            }
            "term.attach_kept" => match args.first() {
                Some(name) => self.attach_kept(name),
                None => Err(t!("usage: term.attach_kept <session>")),
            },
            "term.show_named" => self.show_named(&args.join(" ")),
            "term.close_named" => {
                self.close_named(&args.join(" "));
                Ok(())
            }
            // The app opened or closed a remote workspace.
            "term.remote_mode" => {
                self.set_remote(args.first().is_some_and(|a| a == "on"));
                Ok(())
            }
            // The host's shared server connection came back.
            "term.connection_ready" => {
                self.connection_ready();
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
            "term.clear" => self.clear_active(),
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
