//! The confirm box: one place where robotou asks before a risky action (losing unsaved work,
//! ending a host's terminals, running a plugin). It says what will happen and lists what it
//! touches; Cancel is chosen at first, so Enter alone never does harm.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::Frame;
use robotou_core::i18n::tr;
use robotou_core::{Confirm, CONFIRMED};

use crate::app::App;
use crate::modes::Mode;
use crate::workspaces::Switch;

const WIDTH: u16 = 64;
const MAX_HEIGHT: u16 = 13;
// Three slots plus two one-cell gaps fit the inner width at 60 columns.
const BUTTON_WIDTH: u16 = 18;

/// Keep title and actions on the same rows when the explanation, locale or item count changes.
/// Extra content scrolls inside the frame instead of moving it.
pub(crate) fn dialog_area(screen: Rect) -> Rect {
    let width = screen.width.min(WIDTH);
    let height = screen.height.min(MAX_HEIGHT);
    Rect {
        x: screen.x + screen.width.saturating_sub(width) / 2,
        y: screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

pub(crate) fn dialog_block(title: String, informational: bool) -> Block<'static> {
    robotou_core::theme::window_block()
        .border_style(Style::default().fg(if informational {
            Color::Cyan
        } else {
            Color::Yellow
        }))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().add_modifier(Modifier::BOLD),
        ))
}

// Keep at least two readable lines for context. In the fallback there is
// exactly one actionable row: Esc/Cancel, even if the title itself won't fit.
pub(crate) fn readable(body: Rect) -> bool {
    body.width >= 12 && body.height >= 2
}

pub(crate) fn cancel_row(area: Rect) -> Rect {
    Rect::new(
        area.x,
        area.bottom().saturating_sub(1),
        area.width,
        area.height.min(1),
    )
}

pub(crate) fn render_too_small(frame: &mut Frame, area: Rect) {
    let row = cancel_row(area);
    let message = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    frame.render_widget(
        Paragraph::new(tr("Enlarge the window to review")).wrap(Wrap { trim: false }),
        message,
    );
    frame.render_widget(
        Paragraph::new(format!("Esc  {}", tr("Cancel"))).style(selected_style()),
        row,
    );
}

pub(crate) fn selected_style() -> Style {
    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

pub(crate) fn point_in(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x
        && column < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// Reserve the same three slots for Cancel, an optional middle action and
/// the affirmative action. Changing the labels must not move the hit targets.
pub(crate) fn decision_layout<T: Copy>(
    inner: Rect,
    labels: &[(T, String)],
) -> (Vec<(T, String, Rect)>, u16) {
    if labels.is_empty() || inner.is_empty() {
        return (Vec::new(), 0);
    }
    let width = BUTTON_WIDTH.min(inner.width);
    let horizontal = labels.len() == 1 || 3 * width + 2 <= inner.width;
    // Keep the middle row free for two-action dialogs unless that would
    // leave fewer than two rows of context in a short pane.
    let rows = if horizontal {
        1
    } else if inner.height < 6 {
        labels.len() as u16
    } else {
        3
    };
    let mut placed = Vec::with_capacity(labels.len());
    for (index, (choice, label)) in labels.iter().enumerate() {
        let last = index + 1 == labels.len();
        let x = if !horizontal || last {
            inner.right() - width
        } else if index == 0 {
            inner.x
        } else {
            inner.x + (inner.width - width) / 2
        };
        let y = if horizontal || last {
            inner.bottom() - 1
        } else {
            inner
                .bottom()
                .saturating_sub(rows)
                .saturating_add(index as u16)
        };
        placed.push((
            *choice,
            label.clone(),
            Rect::new(x, y, width, 1).intersection(inner),
        ));
    }
    (placed, rows)
}

pub(crate) fn clamped_scroll(requested: u16, content_rows: u16, viewport_rows: u16) -> u16 {
    requested.min(content_rows.saturating_sub(viewport_rows))
}

/// What happens when the user agrees.
#[derive(Debug)]
pub enum Then {
    /// Run the command with [`CONFIRMED`] added.
    Run,
    PickerDelete(Box<crate::workspaces::PickerState>),
    /// Continue the requested form after enabling its add-on.
    NewItem {
        addon: String,
        launcher: String,
        command: &'static str,
    },
    /// Quit with an extra option to leave resumable terminals running.
    Quit,
    ExitDesk(crate::desk::ExitPlan),
    AttachHost(Box<crate::term_sessions::import::Attach>),
    RestartServer(crate::term_sessions::Restart),
    ShareSession(u64, robotou_core::sessions::SessionPlace, String),
    SaveRemoteLayout {
        generation: u64,
        snapshot: Box<robotou_server::workspace_layout::Snapshot>,
    },
    /// Choose a source for unsaved files without submitting the chat.
    AgentFiles(Box<crate::agent::DraftBatch>),
    AgentAuto(u64, [u8; 32], bool),
    /// Open another workspace.
    Switch(Switch),
    InstallServer(Box<crate::remote_server::InstallJob>),
    InstallRecommendations(Box<crate::lsp::recommend::Batch>),
    LspPackage(crate::lsp::manage::Change),
    ProjectDownloads(Box<crate::lsp::recommend::Batch>),
    SaveNew(crate::file_actions::NewFile),
    MoveCut(Box<crate::file_actions::MovePlan>),
    CopyRemote(Box<crate::file_actions::CopyPlan>),
    PasteUpload(Box<crate::file_actions::paste::Upload>),
    #[cfg(any(target_os = "linux", windows))]
    Drafts(crate::drafts::Approval),
    /// Nothing: the box only tells something, with one button that closes it.
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Cancel,
    Keep,
    Saved,
    Deny,
    Yes,
}

/// The open confirm box.
#[derive(Debug)]
pub struct ConfirmState {
    pub confirm: Confirm,
    pub then: Then,
    selected: Choice,
    scroll: u16,
}

impl ConfirmState {
    pub fn new(confirm: Confirm) -> Self {
        ConfirmState {
            confirm,
            then: Then::Run,
            selected: Choice::Cancel,
            scroll: 0,
        }
    }

    /// Everything the box says, on one line each: title, message, items, the button that goes
    /// ahead.
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut lines = vec![self.confirm.title.clone(), self.confirm.message.clone()];
        lines.extend(self.shown_items());
        if matches!(self.then, Then::Quit) {
            lines.push(tr("Keep running").to_string());
        }
        lines.push(self.confirm.yes.clone());
        lines.join("\n")
    }

    fn shown_items(&self) -> Vec<String> {
        self.confirm
            .items
            .iter()
            .map(|i| format!("• {i}"))
            .collect()
    }

    /// Whether the box only tells something (one button).
    fn info(&self) -> bool {
        matches!(self.then, Then::Info)
    }

    fn choices(&self) -> &'static [Choice] {
        match self.then {
            Then::Info => &[Choice::Yes],
            Then::Quit => &[Choice::Cancel, Choice::Keep, Choice::Yes],
            Then::AgentFiles(_) => &[Choice::Cancel, Choice::Saved, Choice::Yes],
            Then::ProjectDownloads(_) => &[Choice::Cancel, Choice::Deny, Choice::Yes],
            _ => &[Choice::Cancel, Choice::Yes],
        }
    }

    pub(crate) fn on_resize(&mut self, screen: Rect) {
        if !readable(place(screen, self).body) {
            self.selected = Choice::Cancel;
        }
    }

    fn cycle(&mut self, forward: bool) {
        let choices = self.choices();
        let at = choices
            .iter()
            .position(|&c| c == self.selected)
            .unwrap_or(0);
        let step = if forward { 1 } else { choices.len() - 1 };
        self.selected = choices[(at + step) % choices.len()];
    }
}

/// Where the box and its buttons are on `screen`.
struct Placed {
    area: Rect,
    body: Rect,
    buttons: Vec<(Choice, String, Rect)>,
    content_rows: u16,
}

fn place(screen: Rect, state: &ConfirmState) -> Placed {
    let area = dialog_area(screen);
    let inner_width = area.width.saturating_sub(4).max(1);
    let items = state.shown_items();
    let content_rows = items.iter().fold(
        wrapped_rows(&state.confirm.message, inner_width).saturating_add(1),
        |rows, item| rows.saturating_add(wrapped_rows(item, inner_width)),
    );
    let labels: Vec<_> = state
        .choices()
        .iter()
        .map(|&choice| {
            let label = match choice {
                Choice::Cancel if matches!(state.then, Then::ProjectDownloads(_)) => {
                    tr("Later").to_string()
                }
                Choice::Cancel => tr("Cancel").to_string(),
                Choice::Deny => tr("Do not download").to_string(),
                Choice::Keep => tr("Keep running").to_string(),
                Choice::Saved => tr("S Saved copy").to_string(),
                Choice::Yes => state.confirm.yes.clone(),
            };
            (choice, label)
        })
        .collect();
    let inner = Rect::new(
        area.x.saturating_add(2),
        area.y.saturating_add(1),
        area.width.saturating_sub(4),
        area.height.saturating_sub(2),
    );
    let (buttons, button_rows) = decision_layout(inner, &labels);
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(button_rows.saturating_add(1)),
    );
    Placed {
        area,
        body,
        buttons,
        content_rows,
    }
}

/// Use the renderer's own wrapping for long paths, wide characters and combining marks.
fn wrapped_rows(text: &str, width: u16) -> u16 {
    Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
        .clamp(1, usize::from(u16::MAX)) as u16
}

pub fn render(frame: &mut Frame, screen: Rect, state: &ConfirmState) {
    let placed = place(screen, state);
    let area = placed.area;
    frame.render_widget(Clear, area);
    if !readable(placed.body) {
        return render_too_small(frame, area);
    }
    let block = dialog_block(state.confirm.title.clone(), state.info());
    frame.render_widget(block, area);
    let mut lines = state
        .confirm
        .message
        .split('\n')
        .map(Line::from)
        .collect::<Vec<_>>();
    lines.push(Line::from(""));
    for item in state.shown_items() {
        lines.extend(
            item.split('\n')
                .map(|line| Line::styled(line.to_owned(), Style::default().fg(Color::Gray))),
        );
    }
    let scroll = clamped_scroll(state.scroll, placed.content_rows, placed.body.height);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        placed.body,
    );
    for (choice, label, rect) in placed.buttons {
        let mut style = if state.info() || choice == state.selected {
            selected_style()
        } else {
            Style::default()
        };
        if matches!(state.then, Then::AgentFiles(_)) && choice != Choice::Cancel {
            style = style.fg(Color::LightCyan);
        } else if choice == Choice::Yes && !state.info() {
            style = style.fg(Color::Red);
        }
        frame.render_widget(
            Paragraph::new(Span::styled(label, style)).alignment(Alignment::Center),
            rect,
        );
    }
}

impl App {
    /// Opens the confirm box; the command runs only when the user agrees.
    pub(crate) fn ask(&mut self, confirm: Confirm) {
        self.ask_then(confirm, Then::Run);
    }

    pub(crate) fn ask_then(&mut self, confirm: Confirm, then: Then) {
        let mut state = ConfirmState::new(confirm);
        state.then = then;
        self.mode = Mode::Confirm(state);
        self.changed = true;
    }

    /// Closes the box without an answer: what it asked about went ahead another way (its key
    /// pressed twice).
    pub(crate) fn close_confirm(&mut self) {
        if matches!(self.mode, Mode::Confirm(_)) {
            self.mode = Mode::Normal;
        }
    }

    /// Keys of the confirm box: y or the chosen button with Enter goes ahead; n, Esc or Cancel
    /// takes the question back. Pressing the key of the command again also goes ahead, as
    /// "press again" did before the box.
    pub(crate) fn handle_confirm_key(&mut self, key: KeyEvent) {
        let Mode::Confirm(state) = &mut self.mode else {
            return;
        };
        if !readable(place(self.screen, state).body) {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('n' | 'N')
            ) {
                self.answer_confirm(false);
            }
            return;
        }
        // Only a deliberate second press can confirm quitting. Holding the
        // shortcut down must leave the default Cancel choice in place.
        if key.kind == KeyEventKind::Repeat
            && matches!(state.confirm.command.as_str(), "app.quit" | "app.detach")
        {
            return;
        }
        if matches!(state.then, Then::AgentFiles(_)) {
            if key.kind != KeyEventKind::Press
                || key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return;
            }
            match key.code {
                KeyCode::Char('s' | 'S') => return self.choose_confirm(Choice::Saved),
                KeyCode::Char('e' | 'E') => return self.choose_confirm(Choice::Yes),
                KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Enter
                | KeyCode::Esc => {}
                _ => return,
            }
        }
        // A late project prompt must never turn typing or a held key into consent.
        if matches!(state.then, Then::ProjectDownloads(_) | Then::LspPackage(_))
            && (key.kind == KeyEventKind::Repeat
                || !matches!(
                    key.code,
                    KeyCode::Tab
                        | KeyCode::BackTab
                        | KeyCode::Up
                        | KeyCode::Down
                        | KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                        | KeyCode::Enter
                        | KeyCode::Esc
                ))
        {
            return;
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if state.info()
            && matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char(' ' | 'y' | 'Y' | 'n' | 'N' | 'q')
            )
        {
            self.answer_confirm(false);
            return;
        }
        match key.code {
            KeyCode::Esc => self.answer_confirm(false),
            KeyCode::Char('y' | 'Y') if plain => self.answer_confirm(true),
            KeyCode::Char('n' | 'N') if plain => self.answer_confirm(false),
            KeyCode::Enter => {
                let selected = state.selected;
                self.choose_confirm(selected);
            }
            KeyCode::Char('k' | 'K') if plain && matches!(state.then, Then::Quit) => {
                self.choose_confirm(Choice::Keep)
            }
            KeyCode::PageUp => {
                let page = place(self.screen, state).body.height.max(1);
                state.scroll = state.scroll.saturating_sub(page);
            }
            KeyCode::PageDown => {
                let placed = place(self.screen, state);
                state.scroll = clamped_scroll(
                    state.scroll.saturating_add(placed.body.height.max(1)),
                    placed.content_rows,
                    placed.body.height,
                );
            }
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => state.cycle(false),
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => state.cycle(true),
            KeyCode::Char('h') if plain => state.selected = Choice::Cancel,
            KeyCode::Char('l') if plain => state.selected = Choice::Yes,
            _ => {
                let command = state.confirm.command.as_str().to_string();
                let again = self
                    .keymap
                    .lookup(&key, None)
                    .is_some_and(|binding| binding.command.as_str() == command);
                if again {
                    self.answer_confirm(true);
                }
            }
        }
    }

    /// A click on a button answers; a click outside the box takes the question back.
    pub(crate) fn handle_confirm_mouse(&mut self, ev: MouseEvent, screen: Rect) {
        let Mode::Confirm(state) = &mut self.mode else {
            return;
        };
        let placed = place(screen, state);
        if !readable(placed.body) {
            if ev.kind == MouseEventKind::Down(MouseButton::Left)
                && (point_in(cancel_row(placed.area), ev.column, ev.row)
                    || !point_in(placed.area, ev.column, ev.row))
            {
                self.answer_confirm(false);
            }
            return;
        }
        match ev.kind {
            MouseEventKind::ScrollUp if point_in(placed.body, ev.column, ev.row) => {
                state.scroll = state.scroll.saturating_sub(3);
                self.changed = true;
                return;
            }
            MouseEventKind::ScrollDown if point_in(placed.body, ev.column, ev.row) => {
                state.scroll = clamped_scroll(
                    state.scroll.saturating_add(3),
                    placed.content_rows,
                    placed.body.height,
                );
                self.changed = true;
                return;
            }
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return,
        }
        let inside = |r: Rect| point_in(r, ev.column, ev.row);
        if let Some((choice, _, _)) = placed.buttons.iter().find(|(_, _, rect)| inside(*rect)) {
            let choice = *choice;
            self.choose_confirm(choice);
        } else if !inside(placed.area) {
            self.answer_confirm(false);
        }
    }

    /// Closes the box; when the user agreed, does what it asked about.
    pub(crate) fn answer_confirm(&mut self, yes: bool) {
        self.choose_confirm(if yes { Choice::Yes } else { Choice::Cancel });
    }

    fn choose_confirm(&mut self, choice: Choice) {
        let Mode::Confirm(state) = std::mem::take(&mut self.mode) else {
            return;
        };
        self.changed = true;
        if let Then::AgentFiles(batch) = state.then {
            self.finish_agent_file_choice(
                *batch,
                match choice {
                    Choice::Saved => Some(false),
                    Choice::Yes => Some(true),
                    _ => None,
                },
            );
            return;
        }
        if let Then::LspPackage(change) = state.then {
            self.decide_lsp_package(change, choice == Choice::Yes);
            return;
        }
        if let Then::ProjectDownloads(batch) = state.then {
            let answer = match choice {
                Choice::Yes => Some(true),
                Choice::Deny => Some(false),
                _ => None,
            };
            self.decide_project_downloads(*batch, answer);
            return;
        }
        if let Then::PickerDelete(picker) = state.then {
            if choice == Choice::Yes {
                let mut args = state.confirm.args;
                args.push(CONFIRMED.to_string());
                self.run_command(state.confirm.command.as_str(), args);
                if matches!(self.mode, Mode::Normal) {
                    self.restore_workspace_picker(
                        picker.deleting_sessions,
                        picker.query,
                        picker.selected,
                    );
                }
            } else {
                self.mode = Mode::Workspaces(*picker);
            }
            return;
        }
        if choice == Choice::Cancel {
            // Nothing is left half-agreed.
            self.quit_armed = false;
            self.workspace_switch_armed = false;
            return;
        }
        match state.then {
            Then::AgentAuto(id, scope, all_tools) => {
                self.enable_auto_approval(id, scope, all_tools)
            }
            Then::AttachHost(target) => self.accept_host_attachment(*target),
            Then::RestartServer(target) => self.schedule_server_restart(target),
            Then::ShareSession(generation, place, name) => {
                if generation == self.workspace_generation {
                    self.run_command("sessions.show", vec![place.word().into(), name]);
                } else {
                    self.notify(tr("Refresh the host session list and try again."));
                }
            }
            Then::ExitDesk(plan) => self.desk.confirmed_exit = Some(plan),
            Then::SaveRemoteLayout {
                generation,
                snapshot,
            } => {
                if generation != self.workspace_generation {
                    self.alert(tr("Workspace changed. Save the layout again."));
                } else if let Err(e) = self.share_layout(Some(*snapshot)) {
                    self.alert(e.to_string());
                }
            }
            Then::Quit if choice == Choice::Keep => {
                self.run_command("app.detach", vec![CONFIRMED.to_string()]);
            }
            Then::Run | Then::Quit => {
                let mut args = state.confirm.args;
                args.push(CONFIRMED.to_string());
                self.run_command(state.confirm.command.as_str(), args);
            }
            Then::NewItem {
                addon,
                launcher,
                command,
            } => {
                if let Err(error) = self.launch_addon(&addon, &launcher, true, Some(command)) {
                    self.alert(error.to_string());
                }
            }
            Then::Switch(to) => {
                self.workspace_switch_armed = true;
                self.switch_workspace(to);
            }
            Then::InstallServer(job) => self.start_server_install(*job),
            Then::InstallRecommendations(batch) => self.install_recommendations(*batch),
            Then::PickerDelete(_)
            | Then::LspPackage(_)
            | Then::ProjectDownloads(_)
            | Then::AgentFiles(_) => unreachable!(),
            Then::PasteUpload(plan) => {
                if let Err(err) = self.confirm_paste_upload(*plan) {
                    self.alert(err.to_string());
                }
            }
            Then::CopyRemote(approved) => {
                if let Err(err) = self.confirm_remote_copy(*approved) {
                    self.alert(err.to_string());
                }
            }
            Then::MoveCut(approved) => {
                if let Err(err) = self.confirm_cut(*approved) {
                    self.alert(err.to_string());
                }
            }
            Then::SaveNew(approved) => {
                if let Err(err) = self.confirm_new_file(approved) {
                    self.alert(err.to_string());
                }
            }
            #[cfg(any(target_os = "linux", windows))]
            Then::Drafts(approval) => {
                if let Err(err) = self.accept_drafts(approval) {
                    self.alert(err.to_string());
                }
            }
            Then::Info => {}
        }
    }
}

/// What the open confirm box says; fails when none is open.
#[cfg(test)]
pub fn asked(app: &App) -> String {
    match &app.mode {
        Mode::Confirm(state) => state.text(),
        other => panic!("no confirm box is open: {}", other.label()),
    }
}

/// Where the open box's button that goes ahead is drawn.
#[cfg(test)]
pub fn yes_button(app: &App) -> (u16, u16) {
    match &app.mode {
        Mode::Confirm(state) => {
            let placed = place(app.screen, state);
            let yes = placed.buttons.last().unwrap().2;
            (yes.x + 1, yes.y)
        }
        other => panic!("no confirm box is open: {}", other.label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(items: usize) -> ConfirmState {
        ConfirmState::new(Confirm {
            title: "Delete?".into(),
            message: "This cannot be undone.".into(),
            items: (0..items)
                .map(|i| format!("/a/very/long/path/to/item-{i}"))
                .collect(),
            yes: "Delete permanently".into(),
            command: "test.delete".into(),
            args: Vec::new(),
        })
    }

    #[test]
    fn tiny_confirmation_cannot_be_accepted_by_hotkey_click_or_stale_selection() {
        let mut app = App::new_default();
        app.mode = Mode::Confirm(state(2));
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(press(KeyCode::Tab));
        for (w, h) in [(24, 5), (10, 12), (24, 12)] {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            if !readable(place(app.screen, &state(2)).body) {
                app.handle_key(press(KeyCode::Char('y')));
                app.handle_key(press(KeyCode::Tab));
                app.handle_mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: w - 3,
                    row: h - 2,
                    modifiers: KeyModifiers::NONE,
                });
            }
            assert!(matches!(&app.mode, Mode::Confirm(s) if s.selected == Choice::Cancel));
        }
        app.handle_key(press(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn wrapping_counts_rows_by_words() {
        assert_eq!(wrapped_rows("one two three", 7), 2);
        assert_eq!(wrapped_rows("a\nb", 10), 2);
        assert_eq!(wrapped_rows("", 10), 1);
        assert_eq!(wrapped_rows("abcdefghij", 4), 3);
    }

    #[test]
    fn translated_labels_cannot_move_a_decision_or_change_the_number_of_rows() {
        use unicode_width::UnicodeWidthStr;
        for width in [20, 55, 56, 57, 60] {
            let inner = Rect::new(2, 1, width, 10);
            let slots = |text: &str| {
                let (buttons, rows) =
                    decision_layout(inner, &[(0, "Cancel".into()), (1, text.into())]);
                (
                    buttons
                        .into_iter()
                        .map(|(_, _, rect)| rect)
                        .collect::<Vec<_>>(),
                    rows,
                )
            };
            assert_eq!(slots("Save"), slots("Leave without saving"));
            assert_eq!(slots("Save"), slots("不保存就离开"));
        }
        for lang in robotou_core::i18n::Lang::ALL {
            robotou_core::i18n::with_lang(lang, || {
                assert!(tr("Discard and leave").width() <= usize::from(BUTTON_WIDTH));
            });
        }
    }

    #[test]
    fn decisions_are_cancel_first_equal_width_and_stack_in_the_same_order() {
        let normal = place(Rect::new(0, 0, 80, 24), &state(0));
        assert_eq!(
            normal.buttons,
            place(Rect::new(0, 0, 80, 24), &state(30)).buttons
        );
        assert_eq!(normal.buttons[0].0, Choice::Cancel);
        assert_eq!(normal.buttons[1].0, Choice::Yes);
        assert_eq!(normal.buttons[0].2.width, normal.buttons[1].2.width);
        assert_eq!(normal.buttons[0].2.y, normal.buttons[1].2.y);

        let narrow = place(Rect::new(0, 0, 24, 12), &state(0));
        assert_eq!(narrow.buttons[0].0, Choice::Cancel);
        assert_eq!(narrow.buttons[1].0, Choice::Yes);
        assert!(narrow.buttons[0].2.y < narrow.buttons[1].2.y);
        assert_eq!(narrow.buttons[0].2.width, narrow.buttons[1].2.width);
    }

    #[test]
    fn long_cjk_paths_reach_the_last_item_without_moving_the_actions() {
        use robotou_core::i18n::{with_lang, Lang};
        for lang in Lang::ALL {
            with_lang(lang, || {
                for (width, height) in [(120, 36), (80, 24), (60, 16), (40, 12)] {
                    let screen = Rect::new(0, 0, width, height);
                    let mut state = state(0);
                    state.confirm.items = vec!["目录/ファイル/".repeat(35); 15];
                    state.confirm.items.push("LAST".into());
                    let before = place(screen, &state);
                    state.scroll = u16::MAX;
                    let mut term =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                            .unwrap();
                    term.draw(|f| render(f, screen, &state)).unwrap();
                    assert_eq!(before.buttons, place(screen, &state).buttons);
                    let buf = term.backend().buffer();
                    let last = before.body.bottom() - 1;
                    let text: String = (0..width).map(|x| buf[(x, last)].symbol()).collect();
                    assert!(text.contains("LAST"), "{width}x{height} {lang:?}: {text}");
                }
            });
        }
    }

    #[test]
    fn long_item_lists_are_not_truncated_and_have_a_bounded_scroll_viewport() {
        let state = state(20);
        assert_eq!(state.shown_items().len(), 20);
        let placed = place(Rect::new(0, 0, 80, 24), &state);
        assert!(placed.area.height <= MAX_HEIGHT);
        assert!(placed.content_rows > placed.body.height);
        assert!(clamped_scroll(u16::MAX, placed.content_rows, placed.body.height) > 0);
    }
}
