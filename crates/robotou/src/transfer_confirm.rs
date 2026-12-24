//! Typed, transfer-specific conflict confirmation.
//!
#![allow(dead_code)] // App coordinator wiring is intentionally a later plan leaf.

//! This deliberately does not reuse the boolean answer or repeated-command behavior of the
//! ordinary confirm box. A reply carries the job and conflict generations displayed to the user.

use std::cell::Cell;
use std::sync::Arc;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use ratatui::Frame;
use robotou_core::i18n::tr;
use robotou_core::{
    TransferConflict, TransferConflictDecision, TransferConflictRef, TransferConflictReply,
    TransferJobRef, TransferPath,
};

use crate::confirm::{
    clamped_scroll, decision_layout, dialog_area, dialog_block, point_in, selected_style,
};

/// Transfer progress displayed alongside the source and destination.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TransferConflictDetails {
    /// For example, "Upload to host" or "Download to this machine".
    pub direction: String,
    pub source_size: Option<u64>,
    /// One-based file ordinal in the complete regular-file inventory.
    pub current_file: u64,
    pub total_files: u64,
    pub copied: u64,
    pub skipped: u64,
    /// A nearby explanation when overwrite is disabled. A safe fallback is supplied if absent.
    pub overwrite_disabled_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransferConfirmFocus {
    ApplyToAll,
    Overwrite,
    Skip,
    Cancel,
}

/// An open transfer prompt. It starts on Cancel with apply-to-all unchecked.
#[derive(Clone, Debug)]
pub(crate) struct TransferConfirmState {
    conflict: Arc<TransferConflict>,
    details: TransferConflictDetails,
    focus: TransferConfirmFocus,
    apply_to_all: bool,
    // The last rendered viewport determines both the page step and the scroll limit.
    body_scroll: Cell<u16>,
    viewport: Cell<(u16, u16)>,
    active: bool,
}

impl TransferConfirmState {
    pub(crate) fn new(conflict: Arc<TransferConflict>, details: TransferConflictDetails) -> Self {
        Self {
            conflict,
            details,
            focus: TransferConfirmFocus::Cancel,
            apply_to_all: false,
            body_scroll: Cell::new(0),
            viewport: Cell::new((0, 0)),
            active: true,
        }
    }

    pub(crate) fn prompt(&self) -> (TransferJobRef, TransferConflictRef) {
        (self.conflict.job, self.conflict.conflict)
    }

    pub(crate) fn focus(&self) -> TransferConfirmFocus {
        self.focus
    }

    pub(crate) fn apply_to_all(&self) -> bool {
        self.apply_to_all
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    #[cfg(test)]
    pub(crate) fn overwrite_allowed(&self) -> bool {
        self.conflict.overwrite_allowed
    }

    /// Invalidate a box when its job closes or a newer generation replaces it.
    pub(crate) fn invalidate(&mut self) {
        self.active = false;
        self.apply_to_all = false;
        self.focus = TransferConfirmFocus::Cancel;
    }

    fn scroll(&self, down: bool, step: u16) {
        let (height, max) = self.viewport.get();
        let step = step.min(height);
        let old = self.body_scroll.get();
        self.body_scroll.set(if down {
            old.saturating_add(step).min(max)
        } else {
            old.saturating_sub(step)
        });
    }

    pub(crate) fn on_resize(&mut self, screen: Rect) {
        if !crate::confirm::readable(place(screen).body) {
            self.focus = TransferConfirmFocus::Cancel;
            self.apply_to_all = false;
        }
    }

    pub(crate) fn handle_key_at(
        &mut self,
        key: KeyEvent,
        screen: Rect,
    ) -> Option<TransferConflictReply> {
        if !crate::confirm::readable(place(screen).body) {
            return match (key.kind, key.code) {
                (KeyEventKind::Press, KeyCode::Esc | KeyCode::Enter) => {
                    self.reply(TransferConflictDecision::Cancel)
                }
                _ => None,
            };
        }
        self.handle_key(key)
    }

    /// Handle a fresh key press. Repeat/release events and command letters never authorize an
    /// overwrite. Enter on the checkbox is intentionally inert; Space toggles it.
    fn handle_key(&mut self, key: KeyEvent) -> Option<TransferConflictReply> {
        if !self.active || key.kind != KeyEventKind::Press {
            return None;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc => self.reply(TransferConflictDecision::Cancel),
            KeyCode::Tab if shift => {
                self.cycle(false);
                None
            }
            KeyCode::Tab => {
                self.cycle(true);
                None
            }
            KeyCode::BackTab => {
                self.cycle(false);
                None
            }
            KeyCode::Left | KeyCode::Up if self.focus != TransferConfirmFocus::ApplyToAll => {
                self.cycle_buttons(false);
                None
            }
            KeyCode::Right | KeyCode::Down if self.focus != TransferConfirmFocus::ApplyToAll => {
                self.cycle_buttons(true);
                None
            }
            KeyCode::PageUp => {
                self.scroll(false, u16::MAX);
                None
            }
            KeyCode::PageDown => {
                self.scroll(true, u16::MAX);
                None
            }
            KeyCode::Char(' ') if self.focus == TransferConfirmFocus::ApplyToAll => {
                self.apply_to_all = !self.apply_to_all;
                None
            }
            KeyCode::Char(' ') | KeyCode::Enter => self.activate_focus(),
            _ => None,
        }
    }

    /// Handle an explicit click. Clicking outside is Cancel; blank space inside does nothing.
    pub(crate) fn handle_mouse(
        &mut self,
        event: MouseEvent,
        screen: Rect,
    ) -> Option<TransferConflictReply> {
        if !self.active {
            return None;
        }
        let placed = place(screen);
        if !crate::confirm::readable(placed.body) {
            if event.kind == MouseEventKind::Down(MouseButton::Left)
                && (point_in(
                    crate::confirm::cancel_row(placed.area),
                    event.column,
                    event.row,
                ) || !point_in(placed.area, event.column, event.row))
            {
                return self.reply(TransferConflictDecision::Cancel);
            }
            return None;
        }
        match event.kind {
            MouseEventKind::ScrollUp if point_in(placed.body, event.column, event.row) => {
                self.scroll(false, 3);
                return None;
            }
            MouseEventKind::ScrollDown if point_in(placed.body, event.column, event.row) => {
                self.scroll(true, 3);
                return None;
            }
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return None,
        }
        if point_in(placed.checkbox, event.column, event.row) {
            self.focus = TransferConfirmFocus::ApplyToAll;
            self.apply_to_all = !self.apply_to_all;
            None
        } else if point_in(placed.overwrite, event.column, event.row) {
            self.focus = TransferConfirmFocus::Overwrite;
            if self.overwrite_enabled() {
                self.reply(TransferConflictDecision::Overwrite)
            } else {
                None
            }
        } else if point_in(placed.skip, event.column, event.row) {
            self.focus = TransferConfirmFocus::Skip;
            self.reply(TransferConflictDecision::Skip)
        } else if point_in(placed.cancel, event.column, event.row)
            || !point_in(placed.area, event.column, event.row)
        {
            self.focus = TransferConfirmFocus::Cancel;
            self.reply(TransferConflictDecision::Cancel)
        } else {
            None
        }
    }

    /// Build a reply only for the prompt currently displayed. Coordinator code can use this for
    /// asynchronous actions; a late reply carrying an old prompt ID is rejected here as well as by
    /// the transfer engine.
    pub(crate) fn answer_prompt(
        &mut self,
        job: TransferJobRef,
        conflict: TransferConflictRef,
        decision: TransferConflictDecision,
    ) -> Option<TransferConflictReply> {
        if (job, conflict) != self.prompt() {
            return None;
        }
        self.reply(decision)
    }

    fn activate_focus(&mut self) -> Option<TransferConflictReply> {
        match self.focus {
            TransferConfirmFocus::ApplyToAll => None,
            TransferConfirmFocus::Overwrite if self.overwrite_enabled() => {
                self.reply(TransferConflictDecision::Overwrite)
            }
            TransferConfirmFocus::Overwrite => None,
            TransferConfirmFocus::Skip => self.reply(TransferConflictDecision::Skip),
            TransferConfirmFocus::Cancel => self.reply(TransferConflictDecision::Cancel),
        }
    }

    fn reply(&mut self, decision: TransferConflictDecision) -> Option<TransferConflictReply> {
        if !self.active
            || (decision == TransferConflictDecision::Overwrite && !self.overwrite_enabled())
        {
            return None;
        }
        self.active = false;
        let apply_to_all = decision != TransferConflictDecision::Cancel && self.apply_to_all;
        if decision == TransferConflictDecision::Cancel {
            self.apply_to_all = false;
        }
        Some(TransferConflictReply {
            job: self.conflict.job,
            conflict: self.conflict.conflict,
            decision,
            apply_to_all,
        })
    }

    fn overwrite_enabled(&self) -> bool {
        self.conflict.overwrite_allowed
            && (self.conflict.observed_version.is_some()
                || self.conflict.target_kind == robotou_core::TransferTargetKind::Directory)
    }

    fn focus_order(&self) -> Vec<TransferConfirmFocus> {
        let mut order = vec![TransferConfirmFocus::Cancel, TransferConfirmFocus::Skip];
        if self.overwrite_enabled() {
            order.push(TransferConfirmFocus::Overwrite);
        }
        order.push(TransferConfirmFocus::ApplyToAll);
        order
    }

    fn cycle(&mut self, forward: bool) {
        let order = self.focus_order();
        let at = order
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        self.focus = if forward {
            order[(at + 1) % order.len()]
        } else {
            order[(at + order.len() - 1) % order.len()]
        };
    }

    fn cycle_buttons(&mut self, forward: bool) {
        let mut buttons = vec![TransferConfirmFocus::Cancel, TransferConfirmFocus::Skip];
        if self.overwrite_enabled() {
            buttons.push(TransferConfirmFocus::Overwrite);
        }
        let at = buttons
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(buttons.len() - 1);
        self.focus = if forward {
            buttons[(at + 1) % buttons.len()]
        } else {
            buttons[(at + buttons.len() - 1) % buttons.len()]
        };
    }
}

struct Placed {
    area: Rect,
    body: Rect,
    checkbox: Rect,
    overwrite: Rect,
    skip: Rect,
    cancel: Rect,
}

fn place(screen: Rect) -> Placed {
    let area = dialog_area(screen);
    let inner = Rect::new(
        area.x.saturating_add(2),
        area.y.saturating_add(1),
        area.width.saturating_sub(4),
        area.height.saturating_sub(2),
    );
    let labels = [
        (TransferConfirmFocus::Cancel, tr("Cancel").to_string()),
        (TransferConfirmFocus::Skip, tr("Skip").to_string()),
        (TransferConfirmFocus::Overwrite, tr("Overwrite").to_string()),
    ];
    let (buttons, button_rows) = decision_layout(inner, &labels);
    let button = |focus| {
        buttons
            .iter()
            .find(|(candidate, _, _)| *candidate == focus)
            .map(|(_, _, rect)| *rect)
            .unwrap_or_default()
    };
    let checkbox_y = inner.bottom().saturating_sub(button_rows.saturating_add(2));
    let checkbox = Rect::new(
        inner.x,
        checkbox_y,
        inner.width,
        u16::from(inner.height > button_rows.saturating_add(1)),
    );
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        checkbox.y.saturating_sub(inner.y),
    );
    Placed {
        area,
        body,
        checkbox,
        cancel: button(TransferConfirmFocus::Cancel),
        skip: button(TransferConfirmFocus::Skip),
        overwrite: button(TransferConfirmFocus::Overwrite),
    }
}

pub(crate) fn render(frame: &mut Frame, screen: Rect, state: &TransferConfirmState) {
    let placed = place(screen);
    frame.render_widget(Clear, placed.area);
    if !crate::confirm::readable(placed.body) {
        state.viewport.set((0, 0));
        return crate::confirm::render_too_small(frame, placed.area);
    }
    let block = dialog_block(tr("File already exists").to_string(), false);
    frame.render_widget(block, placed.area);

    let source_size = state
        .details
        .source_size
        .map(format_size)
        .unwrap_or_else(|| tr("unknown").to_string());
    let target_size = state
        .conflict
        .observed_version
        .map(|version| format_size(version.size))
        .unwrap_or_else(|| tr("unknown").to_string());
    let source = format!("{}  {}", display_path(&state.conflict.source), source_size);
    let target = format!("{}  {}", display_path(&state.conflict.target), target_size);
    let progress = robotou_core::t!(
        "{current} / {total} files · {copied} copied · {skipped} skipped",
        current = state.details.current_file,
        total = state.details.total_files,
        copied = state.details.copied,
        skipped = state.details.skipped
    );
    let disabled_reason = (!state.overwrite_enabled()).then(|| {
        state
            .details
            .overwrite_disabled_reason
            .clone()
            .unwrap_or_else(|| tr("Overwrite is unavailable for this destination.").to_string())
    });
    let mut lines = vec![
        Line::styled(
            state.details.direction.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::from(vec![
            Span::styled(
                format!("{}: ", tr("Source")),
                Style::default().fg(Color::Gray),
            ),
            Span::raw(source),
        ]),
        Line::from(vec![
            Span::styled(
                format!("{}: ", tr("Destination")),
                Style::default().fg(Color::Gray),
            ),
            Span::raw(target),
        ]),
        Line::from(progress),
    ];
    if let Some(reason) = &disabled_reason {
        lines.push(Line::styled(
            reason.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }
    let body = Paragraph::new(lines).wrap(Wrap { trim: false });
    let content_rows = body
        .line_count(placed.body.width.max(1))
        .min(usize::from(u16::MAX)) as u16;
    let scroll = clamped_scroll(state.body_scroll.get(), content_rows, placed.body.height);
    state.viewport.set((
        placed.body.height,
        content_rows.saturating_sub(placed.body.height),
    ));
    state.body_scroll.set(scroll);
    frame.render_widget(body.scroll((scroll, 0)), placed.body);

    let checkbox = format!(
        "[{}] {}",
        if state.apply_to_all { 'x' } else { ' ' },
        tr("Apply to all remaining file conflicts in this job")
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            checkbox,
            focus_style(state.focus == TransferConfirmFocus::ApplyToAll, false, true),
        )),
        placed.checkbox,
    );
    render_button(
        frame,
        placed.overwrite,
        tr("Overwrite"),
        state.focus == TransferConfirmFocus::Overwrite,
        true,
        state.overwrite_enabled(),
    );
    render_button(
        frame,
        placed.skip,
        tr("Skip"),
        state.focus == TransferConfirmFocus::Skip,
        false,
        true,
    );
    render_button(
        frame,
        placed.cancel,
        tr("Cancel"),
        state.focus == TransferConfirmFocus::Cancel,
        false,
        true,
    );
}

fn render_button(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    focused: bool,
    dangerous: bool,
    enabled: bool,
) {
    let style = focus_style(focused, dangerous, enabled);
    frame.render_widget(
        Paragraph::new(Span::styled(label, style)).alignment(Alignment::Center),
        area,
    );
}

fn focus_style(focused: bool, dangerous: bool, enabled: bool) -> Style {
    let mut style = if focused {
        selected_style()
    } else {
        Style::default()
    };
    if !enabled {
        style = style.fg(Color::DarkGray);
    } else if dangerous {
        style = style.fg(Color::Red);
    }
    style
}

fn display_path(path: &TransferPath) -> String {
    match path {
        TransferPath::Local(path) => path.display().to_string(),
        TransferPath::Workspace(path) => path.to_string(),
        TransferPath::Remote(path) => path.clone(),
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEventState;
    use ratatui::Terminal;
    use robotou_core::{
        TransferConflictGeneration, TransferConflictId, TransferJobGeneration, TransferJobId,
        TransferTargetKind, TransferTargetVersion,
    };

    fn prompt(overwrite_allowed: bool) -> TransferConfirmState {
        TransferConfirmState::new(
            Arc::new(TransferConflict {
                job: TransferJobRef {
                    id: TransferJobId(7),
                    generation: TransferJobGeneration(2),
                },
                conflict: TransferConflictRef {
                    id: TransferConflictId(4),
                    generation: TransferConflictGeneration(3),
                },
                source: TransferPath::Local(PathBuf::from("/source/long/report.md")),
                target: TransferPath::Workspace(
                    robotou_core::workspace_fs::RelPath::parse("project/docs/report.md").unwrap(),
                ),
                target_kind: TransferTargetKind::RegularFile,
                observed_version: Some(TransferTargetVersion {
                    size: 12 * 1024,
                    modified_ns: None,
                    content_hash: Some(9),
                }),
                overwrite_allowed,
            }),
            TransferConflictDetails {
                direction: "Upload to host".into(),
                source_size: Some(14 * 1024),
                current_file: 7,
                total_files: 31,
                copied: 4,
                skipped: 2,
                overwrite_disabled_reason: (!overwrite_allowed)
                    .then(|| "Overwrite is unavailable: file and folder types differ.".into()),
            },
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn rendered(state: &TransferConfirmState, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), state))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn no_transfer_action_without_readable_context_even_after_resizing() {
        for (w, h) in [(24, 7), (24, 5), (10, 12), (40, 3)] {
            let screen = Rect::new(0, 0, w, h);
            let mut state = prompt(true);
            state.focus = TransferConfirmFocus::Overwrite;
            state.apply_to_all = true;
            state.on_resize(screen);
            let shown = rendered(&state, w, h);
            assert!(
                shown.contains("Esc") && !shown.contains("Overwrite"),
                "{shown}"
            );
            for code in [
                KeyCode::Tab,
                KeyCode::Tab,
                KeyCode::PageDown,
                KeyCode::Char(' '),
            ] {
                assert!(state.handle_key_at(key(code), screen).is_none());
            }
            let rect = place(screen).overwrite;
            // At three rows the old button coordinates can now be the sole Cancel row.
            let click = state.handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: rect.x,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                },
                screen,
            );
            assert!(click
                .is_none_or(|reply| reply.decision == TransferConflictDecision::Cancel
                    && !reply.apply_to_all));
            assert_eq!(state.focus(), TransferConfirmFocus::Cancel);
            assert!(!state.apply_to_all());
            let mut state = prompt(true);
            state.focus = TransferConfirmFocus::Overwrite;
            let reply = state.handle_key_at(key(KeyCode::Enter), screen).unwrap();
            assert_eq!(reply.decision, TransferConflictDecision::Cancel);
            assert!(!reply.apply_to_all);
            let mut state = prompt(true);
            assert_eq!(
                state
                    .handle_key_at(key(KeyCode::Esc), screen)
                    .unwrap()
                    .decision,
                TransferConflictDecision::Cancel
            );
        }
    }

    #[test]
    fn starts_cancel_unchecked_and_tab_cycles_both_directions() {
        let mut state = prompt(true);
        assert_eq!(state.focus(), TransferConfirmFocus::Cancel);
        assert!(!state.apply_to_all());
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus(), TransferConfirmFocus::Skip);
        state.handle_key(key(KeyCode::BackTab));
        assert_eq!(state.focus(), TransferConfirmFocus::Cancel);
        state.handle_key(key(KeyCode::BackTab));
        assert_eq!(state.focus(), TransferConfirmFocus::ApplyToAll);
    }

    #[test]
    fn space_toggles_checkbox_and_enter_activates_only_a_focused_action() {
        let mut state = prompt(true);
        state.handle_key(key(KeyCode::BackTab));
        assert!(state.handle_key(key(KeyCode::Enter)).is_none());
        state.handle_key(key(KeyCode::Char(' ')));
        assert!(state.apply_to_all());
        state.handle_key(key(KeyCode::BackTab));
        let reply = state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(reply.decision, TransferConflictDecision::Overwrite);
        assert!(reply.apply_to_all);
    }

    #[test]
    fn escape_and_outside_click_cancel_without_apply_all() {
        let mut escaped = prompt(true);
        escaped.handle_key(key(KeyCode::BackTab));
        escaped.handle_key(key(KeyCode::Char(' ')));
        let reply = escaped.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(reply.decision, TransferConflictDecision::Cancel);
        assert!(!reply.apply_to_all);

        let mut clicked = prompt(true);
        let reply = clicked
            .handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                },
                Rect::new(0, 0, 100, 30),
            )
            .unwrap();
        assert_eq!(reply.decision, TransferConflictDecision::Cancel);
    }

    #[test]
    fn mouse_checkbox_and_explicit_buttons_have_matching_hit_targets() {
        let screen = Rect::new(0, 0, 100, 30);
        let mut state = prompt(true);
        let placed = place(screen);
        assert!(state
            .handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: placed.checkbox.x,
                    row: placed.checkbox.y,
                    modifiers: KeyModifiers::NONE,
                },
                screen,
            )
            .is_none());
        assert!(state.apply_to_all());
        let reply = state
            .handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: placed.skip.x,
                    row: placed.skip.y,
                    modifiers: KeyModifiers::NONE,
                },
                screen,
            )
            .unwrap();
        assert_eq!(reply.decision, TransferConflictDecision::Skip);
        assert!(reply.apply_to_all);
    }

    #[test]
    fn disabled_overwrite_is_skipped_and_explained() {
        let mut state = prompt(false);
        state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.focus(), TransferConfirmFocus::Skip);
        let shown = rendered(&state, 80, 24);
        assert!(shown.contains("Overwrite is unavailable"));
        assert!(shown.contains("Skip"));
        assert!(shown.contains("Cancel"));
        let (job, conflict) = state.prompt();
        assert!(state
            .answer_prompt(job, conflict, TransferConflictDecision::Overwrite)
            .is_none());
    }

    #[test]
    fn repeat_command_keys_do_not_authorize_and_stale_prompt_ids_cannot_answer() {
        let mut state = prompt(true);
        let repeated = KeyEvent {
            code: KeyCode::Char('u'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Repeat,
            state: KeyEventState::NONE,
        };
        assert!(state.handle_key(repeated).is_none());
        assert!(state.handle_key(key(KeyCode::Char('u'))).is_none());
        assert!(state.is_active());

        let (job, mut conflict) = state.prompt();
        conflict.generation = TransferConflictGeneration(conflict.generation.0 + 1);
        assert!(state
            .answer_prompt(job, conflict, TransferConflictDecision::Overwrite)
            .is_none());
        assert!(state.is_active());
    }

    #[test]
    fn cancel_has_the_same_position_for_delete_quit_and_overwrite() {
        use crate::confirm::{ConfirmState, Then};
        use robotou_core::i18n::{with_lang, Lang};

        for lang in Lang::ALL {
            with_lang(lang, || {
                for width in [24, 40, 60, 80, 100] {
                    let position = |text: &str| {
                        text.lines()
                            .enumerate()
                            .find_map(|(y, row)| row.find(tr("Cancel")).map(|x| (x, y)))
                            .expect("visible Cancel button")
                    };
                    let expected = position(&rendered(&prompt(true), width, 22));
                    for (action, then) in [
                        ("Delete session", Then::Run),
                        ("Delete permanently", Then::Run),
                        ("Discard and leave", Then::Run),
                        ("Close terminals", Then::Quit),
                    ] {
                        let mut state = ConfirmState::new(robotou_core::Confirm {
                            title: "Confirm".into(),
                            message: "Review".into(),
                            items: vec![],
                            yes: tr(action).to_string(),
                            command: "test.confirm".into(),
                            args: vec![],
                        });
                        state.then = then;
                        let mut term = Terminal::new(TestBackend::new(width, 22)).unwrap();
                        term.draw(|f| crate::confirm::render(f, f.area(), &state))
                            .unwrap();
                        assert_eq!(
                            position(&term.backend().to_string()),
                            expected,
                            "{lang:?} {width} {action}"
                        );
                    }
                }
            });
        }
    }

    #[test]
    fn action_layout_is_cancel_first_equal_width_and_semantically_stacked() {
        let normal = place(Rect::new(0, 0, 100, 30));
        assert!(normal.cancel.x < normal.skip.x && normal.skip.x < normal.overwrite.x);
        assert_eq!(normal.cancel.width, normal.skip.width);
        assert_eq!(normal.skip.width, normal.overwrite.width);

        let narrow = place(Rect::new(0, 0, 24, 18));
        assert!(narrow.cancel.y < narrow.skip.y && narrow.skip.y < narrow.overwrite.y);
        assert_eq!(narrow.cancel.width, narrow.skip.width);
        assert_eq!(narrow.skip.width, narrow.overwrite.width);
    }

    #[test]
    fn page_keys_scroll_long_conflict_context_without_moving_actions() {
        let mut state = prompt(false);
        state.details.direction = "Upload with a long localized action description ".repeat(4);
        state.details.overwrite_disabled_reason = Some(format!(
            "{}END-OF-REASON",
            "Cannot overwrite this destination. ".repeat(12)
        ));
        rendered(&state, 44, 18);
        for _ in 0..8 {
            state.handle_key(key(KeyCode::PageDown));
        }
        let shown = rendered(&state, 44, 18);
        assert!(
            shown.contains("END-OF-REASON"),
            "last context is not visible:\n{shown}"
        );
        let last = state.body_scroll.get();
        state.handle_key(key(KeyCode::PageUp));
        assert!(state.body_scroll.get() < last);
        for action in ["Cancel", "Skip", "Overwrite"] {
            assert!(
                shown.contains(action),
                "missing fixed action {action:?}:\n{shown}"
            );
        }
    }

    #[test]
    fn wheel_scrolls_only_over_the_context_viewport() {
        let screen = Rect::new(0, 0, 44, 18);
        let placed = place(screen);
        let mut state = prompt(false);
        state.details.direction = "远程文件".repeat(120);
        rendered(&state, 44, 18);
        assert!(state
            .handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: placed.body.x,
                    row: placed.body.y,
                    modifiers: KeyModifiers::NONE,
                },
                screen,
            )
            .is_none());
        assert_eq!(state.body_scroll.get(), 3);
        assert!(state.is_active());
    }

    #[test]
    fn compact_terminal_keeps_context_checkbox_and_all_actions_visible() {
        let shown = rendered(&prompt(true), 60, 18);
        for expected in [
            "Upload to host",
            "Source",
            "Destination",
            "7 / 31 files",
            "Apply to all",
            "Overwrite",
            "Skip",
            "Cancel",
        ] {
            assert!(
                shown.contains(expected),
                "missing {expected:?} from:\n{shown}"
            );
        }
    }

    #[test]
    fn render_shows_source_destination_sizes_and_progress() {
        let shown = rendered(&prompt(true), 100, 30);
        for expected in [
            "/source/long/report.md",
            "project/docs/report.md",
            "14.0 KiB",
            "12.0 KiB",
            "4 copied",
            "2 skipped",
        ] {
            assert!(
                shown.contains(expected),
                "missing {expected:?} from:\n{shown}"
            );
        }
    }
}
