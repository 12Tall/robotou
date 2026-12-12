//! The confirm box: one place where robotou asks before a risky action (losing unsaved work,
//! ending a host's terminals, running a plugin). It says what will happen and lists what it
//! touches; Cancel is chosen at first, so Enter alone never does harm.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::Frame;
use robotou_core::i18n::tr;
use robotou_core::{t, Confirm, CONFIRMED};
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::modes::Mode;
use crate::workspaces::Switch;

/// Items listed before "and N more".
const MAX_ITEMS: usize = 8;
const WIDTH: u16 = 64;

/// Shared visual and placement helpers for modal decision boxes. Transfer conflicts reuse these
/// without changing the existing boolean confirmation contract.
pub(crate) fn dialog_area(screen: Rect, wanted_width: u16, wanted_height: u16) -> Rect {
    let width = screen.width.min(wanted_width);
    let height = screen.height.min(wanted_height);
    Rect {
        x: screen.x + screen.width.saturating_sub(width) / 2,
        y: screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

pub(crate) fn dialog_block(title: String, informational: bool) -> Block<'static> {
    Block::bordered()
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

pub(crate) fn selected_style() -> Style {
    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

pub(crate) fn point_in(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x
        && column < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// What happens when the user agrees.
#[derive(Debug)]
pub enum Then {
    /// Run the command with [`CONFIRMED`] added.
    Run,
    /// Open another workspace.
    Switch(Switch),
    /// Nothing: the box only tells something, with one button that closes it.
    Info,
}

/// The open confirm box.
#[derive(Debug)]
pub struct ConfirmState {
    pub confirm: Confirm,
    pub then: Then,
    /// Whether the button that goes ahead is chosen (Cancel is at first).
    pub yes: bool,
}

impl ConfirmState {
    pub fn new(confirm: Confirm) -> Self {
        ConfirmState {
            confirm,
            then: Then::Run,
            yes: false,
        }
    }

    /// Everything the box says, on one line each: title, message, items, the button that goes
    /// ahead.
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut lines = vec![self.confirm.title.clone(), self.confirm.message.clone()];
        lines.extend(self.shown_items());
        lines.push(self.confirm.yes.clone());
        lines.join("\n")
    }

    /// The items shown: at most [`MAX_ITEMS`], then a line saying how many more there are.
    fn shown_items(&self) -> Vec<String> {
        let items = &self.confirm.items;
        let mut shown: Vec<String> = items
            .iter()
            .take(MAX_ITEMS)
            .map(|i| format!("• {i}"))
            .collect();
        if items.len() > MAX_ITEMS {
            let more = items.len() - MAX_ITEMS;
            shown.push(t!("and {more} more", more));
        }
        shown
    }

    /// Whether the box only tells something (one button).
    fn info(&self) -> bool {
        matches!(self.then, Then::Info)
    }

    /// The two buttons' labels: Cancel, then the one that goes ahead. An info box has no Cancel.
    fn buttons(&self) -> [String; 2] {
        [
            if self.info() {
                String::new()
            } else {
                format!(" {} ", tr("Cancel"))
            },
            format!(" {} ", self.confirm.yes),
        ]
    }
}

/// Where the box and its buttons are on `screen`.
struct Placed {
    area: Rect,
    cancel: Rect,
    yes: Rect,
}

fn place(screen: Rect, state: &ConfirmState) -> Placed {
    let width = screen.width.min(WIDTH);
    let inner_width = width.saturating_sub(4).max(1);
    let message_rows = wrapped_rows(&state.confirm.message, inner_width);
    let items = state.shown_items();
    let item_rows: u16 = items.iter().map(|i| wrapped_rows(i, inner_width)).sum();
    // Border, message, blank, items (and a blank), buttons, border.
    let wanted = 2 + message_rows + 1 + if items.is_empty() { 0 } else { item_rows + 1 } + 1;
    let height = screen.height.min(wanted);
    let area = dialog_area(screen, width, height);
    let [cancel, yes] = state.buttons();
    let row = area.y + area.height.saturating_sub(2);
    let yes_width = yes.width() as u16;
    let cancel_width = cancel.width() as u16;
    let right = area.x + area.width.saturating_sub(2);
    let yes_x = right.saturating_sub(yes_width).max(area.x + 1);
    let cancel_x = yes_x.saturating_sub(cancel_width + 2).max(area.x + 1);
    Placed {
        area,
        cancel: Rect::new(cancel_x, row, cancel_width, 1),
        yes: Rect::new(yes_x, row, yes_width.min(right.saturating_sub(yes_x)), 1),
    }
}

/// Rows `text` takes when wrapped at `width` columns (roughly, by words).
fn wrapped_rows(text: &str, width: u16) -> u16 {
    let width = usize::from(width.max(1));
    let mut rows = 0u16;
    for line in text.split('\n') {
        let mut used = 0usize;
        let mut line_rows = 1u16;
        for word in line.split(' ') {
            let w = word.width();
            if used > 0 && used + 1 + w > width {
                line_rows += 1;
                used = w;
            } else {
                used += if used > 0 { 1 + w } else { w };
            }
            while used > width {
                line_rows += 1;
                used -= width;
            }
        }
        rows += line_rows;
    }
    rows
}

pub fn render(frame: &mut Frame, screen: Rect, state: &ConfirmState) {
    let placed = place(screen, state);
    let area = placed.area;
    frame.render_widget(Clear, area);
    let block = dialog_block(state.confirm.title.clone(), state.info());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let text = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        height: inner.height.saturating_sub(1),
        ..inner
    };
    let mut lines = vec![Line::from(state.confirm.message.clone()), Line::from("")];
    for item in state.shown_items() {
        lines.push(Line::styled(item, Style::default().fg(Color::Gray)));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), text);
    let [cancel, yes] = state.buttons();
    let chosen = selected_style();
    let plain = Style::default();
    let (cancel_style, yes_style) = if state.info() {
        (plain, chosen)
    } else if state.yes {
        (plain, chosen.fg(Color::Red))
    } else {
        (chosen, plain.fg(Color::Red))
    };
    frame.render_widget(
        Paragraph::new(Span::styled(cancel, cancel_style)),
        placed.cancel,
    );
    frame.render_widget(Paragraph::new(Span::styled(yes, yes_style)), placed.yes);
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
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if state.info() {
            // Any of the answering keys closes it.
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char(' ' | 'y' | 'Y' | 'n' | 'N' | 'q')
            ) {
                self.answer_confirm(false);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.answer_confirm(false),
            KeyCode::Char('y' | 'Y') if plain => self.answer_confirm(true),
            KeyCode::Char('n' | 'N') if plain => self.answer_confirm(false),
            KeyCode::Enter => {
                let yes = state.yes;
                self.answer_confirm(yes)
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                state.yes = !state.yes
            }
            KeyCode::Char('h') if plain => state.yes = false,
            KeyCode::Char('l') if plain => state.yes = true,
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
        if ev.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        let Mode::Confirm(state) = &self.mode else {
            return;
        };
        let placed = place(screen, state);
        let inside = |r: Rect| point_in(r, ev.column, ev.row);
        if inside(placed.yes) {
            self.answer_confirm(true);
        } else if inside(placed.cancel) || !inside(placed.area) {
            self.answer_confirm(false);
        }
    }

    /// Closes the box; when the user agreed, does what it asked about.
    pub(crate) fn answer_confirm(&mut self, yes: bool) {
        let Mode::Confirm(state) = std::mem::take(&mut self.mode) else {
            return;
        };
        self.changed = true;
        if !yes {
            // Nothing is left half-agreed.
            self.quit_armed = false;
            self.workspace_switch_armed = false;
            return;
        }
        match state.then {
            Then::Run => {
                let mut args = state.confirm.args;
                args.push(CONFIRMED.to_string());
                self.run_command(state.confirm.command.as_str(), args);
            }
            Then::Switch(to) => {
                self.workspace_switch_armed = true;
                self.switch_workspace(to);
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
            (placed.yes.x + 1, placed.yes.y)
        }
        other => panic!("no confirm box is open: {}", other.label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_counts_rows_by_words() {
        assert_eq!(wrapped_rows("one two three", 7), 2);
        assert_eq!(wrapped_rows("a\nb", 10), 2);
        assert_eq!(wrapped_rows("", 10), 1);
        assert_eq!(wrapped_rows("abcdefghij", 4), 3);
    }
}
