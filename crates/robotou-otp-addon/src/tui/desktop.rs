//! The setup and empty screens share the pane's existing keyboard state machine.
use super::*;
use ratatui::widgets::{Block, Borders, Wrap};
use robotou_core::{cells, graphics};

const ACCENT: Color = Color::Rgb(114, 204, 220);
const PANEL: Color = Color::Rgb(21, 31, 43);
const FIELD: Color = Color::Rgb(33, 50, 69);
const MUTED: Color = Color::Rgb(163, 182, 204);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Screen {
    Create,
    Confirm,
    Locked,
    Busy,
    Empty,
}

#[derive(Default)]
pub(super) struct Card {
    screen: Option<Screen>,
    selected: usize,
    buttons: Vec<(Rect, KeyCode)>,
}

impl OtpPane {
    pub(super) fn desktop_screen(&self) -> Option<Screen> {
        match &self.state {
            State::Create { again: None, .. } => Some(Screen::Create),
            State::Create { .. } => Some(Screen::Confirm),
            State::Locked(_) if self.keyring.recall_state() != Recall::Running => {
                Some(Screen::Locked)
            }
            State::Locked(_) | State::Unlocking(..) => Some(Screen::Busy),
            State::Open(o)
                if o.vault.entries.is_empty()
                    && o.prompt.is_none()
                    && o.importing.is_none()
                    && o.verifying.is_none()
                    && o.filter.is_empty() =>
            {
                Some(Screen::Empty)
            }
            _ => None,
        }
    }

    pub(super) fn card_key(&mut self, key: &KeyEvent) -> Option<Handled> {
        if self.card.screen != Some(Screen::Empty)
            || self.desktop_screen() != Some(Screen::Empty)
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        let n = self.card.buttons.len();
        match key.code {
            KeyCode::Enter => {
                if key.kind == ratatui::crossterm::event::KeyEventKind::Press {
                    let code = self.card.buttons.get(self.card.selected)?.1;
                    return Some(self.open_key(&KeyEvent::new(code, KeyModifiers::NONE)));
                }
            }
            KeyCode::Up | KeyCode::BackTab => self.card.selected = (self.card.selected + n - 1) % n,
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.card.selected = (self.card.selected + n - 1) % n
            }
            KeyCode::Down | KeyCode::Tab => self.card.selected = (self.card.selected + 1) % n,
            _ => return None,
        }
        Some(Handled::Yes)
    }

    pub(super) fn card_click(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> bool {
        let Some(screen) = self.card.screen else {
            return false;
        };
        if self.desktop_screen() != Some(screen) {
            return true;
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left) && !ctx.double_click() {
            if let Some(&(_, key)) = self
                .card
                .buttons
                .iter()
                .find(|(rect, _)| rect.contains((ev.column, ev.row).into()))
            {
                self.handle_key(KeyEvent::new(key, KeyModifiers::NONE), ctx);
            }
        }
        true
    }

    pub(super) fn draw_card(&mut self, area: Rect, buf: &mut Buffer, focused: bool) -> bool {
        self.card.buttons.clear();
        self.card.screen = None;
        if graphics::cell_size().is_none() || area.width < 22 || area.height < 8 {
            return false;
        }
        let Some(screen) = self.desktop_screen() else {
            return false;
        };
        if screen != Screen::Empty {
            self.card.selected = 0;
        }
        self.card.screen = Some(screen);
        let w = area.width.saturating_sub(2).clamp(22, 64).min(area.width);
        let h = area.height.min(if screen == Screen::Busy { 8 } else { 15 });
        let rect = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let style = Style::default().bg(PANEL);
        let strong = style.fg(ACCENT).add_modifier(Modifier::BOLD);
        Block::default()
            .borders(Borders::ALL)
            .border_style(style.fg(if focused { ACCENT } else { MUTED }))
            .style(style)
            .render(rect, buf);
        let pad = if w >= 38 { 3 } else { 2 };
        let x = rect.x + pad;
        let width = w - 2 * pad;
        let top = rect.y + if h >= 12 { 2 } else { 1 };
        let bottom = rect.bottom() - if h >= 12 { 3 } else { 2 };
        let line = |y| Rect::new(x, y, width, 1);
        let (title, step) = match screen {
            Screen::Create => (tr("New 2FA vault"), "1 / 2"),
            Screen::Confirm => (tr("New 2FA vault"), "2 / 2"),
            Screen::Locked => (tr("2FA vault — locked"), ""),
            Screen::Busy => (tr("Unlocking…"), ""),
            Screen::Empty => (tr("No codes yet"), ""),
        };
        let space = width.saturating_sub(3 + step.len() as u16);
        Paragraph::new(format!("⚷  {}", cells::cut(title, space as usize)))
            .style(strong)
            .render(line(top), buf);
        graphics::icon(x, top, "⚷", ACCENT);
        if !step.is_empty() {
            Paragraph::new(step)
                .style(strong)
                .render(Rect::new(x + width - 5, top, 5, 1), buf);
        }
        let problem = self
            .message
            .as_ref()
            .filter(|(_, problem)| *problem)
            .map(|(text, _)| text.as_str());
        if screen == Screen::Busy {
            Paragraph::new(tr("Please wait…"))
                .style(style.fg(MUTED))
                .render(line(top + 2), buf);
            return true;
        }
        if screen == Screen::Empty {
            let start = top + if h >= 12 { 3 } else { 1 };
            if start > top + 1 {
                Paragraph::new(tr("Vault unlocked · Choose how to add your first code."))
                    .style(style.fg(MUTED))
                    .render(line(top + 1), buf);
            }
            let step = if bottom - start >= 7 { 2 } else { 1 };
            for (i, (key, title)) in [
                ('n', tr("Add by URI")),
                ('s', tr("Scan a QR code")),
                ('i', tr("Import a file")),
                ('L', tr("Lock vault")),
            ]
            .into_iter()
            .enumerate()
            {
                let row = line(start + i as u16 * step);
                let label = format!(
                    " {key}   {}",
                    cells::cut(title, width.saturating_sub(5) as usize)
                );
                self.card.button(
                    area,
                    row,
                    buf,
                    &label,
                    KeyCode::Char(key),
                    i == self.card.selected,
                );
            }
            if let Some(error) = problem {
                Paragraph::new(cells::cut(error, width as usize))
                    .style(style.fg(Color::Red))
                    .render(line(bottom), buf);
            }
            return true;
        }
        let (label, input, action) = match &self.state {
            State::Create {
                again: Some(input), ..
            } => (tr("Type it again:"), input, tr("Create vault")),
            State::Create { first, .. } => (tr("Choose a passphrase:"), first, tr("Continue")),
            State::Locked(input) => (tr("Passphrase:"), input, tr("Unlock")),
            _ => unreachable!(),
        };
        let y = top + if h >= 12 { 3 } else { 2 };
        Paragraph::new(label)
            .style(style.fg(Color::White))
            .render(line(y - 1), buf);
        let field = Style::default().bg(FIELD).fg(ACCENT);
        let dots = "•".repeat(input.text.chars().count().min(width as usize - 3));
        let mut spans = vec![Span::raw(format!(" {dots}"))];
        if focused {
            spans.push(robotou_core::caret::bar(field));
        }
        Paragraph::new(Line::from(spans))
            .style(field)
            .render(line(y), buf);
        let hint = match screen {
            Screen::Create => t!(
                "At least {n} characters. A lost passphrase cannot be recovered.",
                n = MIN_PASSPHRASE
            ),
            Screen::Confirm => t!("Repeat the same passphrase to create your vault."),
            _ => t!("Enter your vault passphrase to continue."),
        };
        let info = problem.unwrap_or(&hint);
        let room = bottom - y - 1;
        let note = if screen == Screen::Locked {
            tr("An OTP lock leaves Mail open.")
        } else {
            tr("Mail and OTP share one passphrase.")
        };
        let text = if room >= 4 && problem.is_none() {
            format!("{info}\n\n{note}")
        } else {
            info.to_string()
        };
        Paragraph::new(text)
            .style(style.fg(if problem.is_some() { Color::Red } else { MUTED }))
            .wrap(Wrap { trim: true })
            .render(Rect::new(x, y + 1, width, room), buf);
        let reserved = if screen == Screen::Confirm {
            2 + cells::width(tr("Back")) as u16 + 2
        } else {
            0
        };
        let action_width = (cells::width(action) as u16 + 4).min(width.saturating_sub(reserved));
        let action = cells::cut(action, action_width.saturating_sub(2) as usize);
        self.card.button(
            area,
            Rect::new(x, bottom, action_width, 1),
            buf,
            &format!(" {action} "),
            KeyCode::Enter,
            true,
        );
        if screen == Screen::Confirm && width > action_width + 2 {
            let back = format!(" {} ", tr("Back"));
            self.card.button(
                area,
                Rect::new(
                    x + action_width + 2,
                    bottom,
                    (cells::width(&back) as u16).min(width - action_width - 2),
                    1,
                ),
                buf,
                &back,
                KeyCode::Esc,
                false,
            );
        }
        true
    }
}

impl Card {
    fn button(
        &mut self,
        area: Rect,
        rect: Rect,
        buf: &mut Buffer,
        label: &str,
        key: KeyCode,
        primary: bool,
    ) {
        let style = if primary {
            Style::default()
                .fg(PANEL)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White).bg(FIELD)
        };
        Paragraph::new(label).style(style).render(rect, buf);
        self.buttons.push((
            Rect::new(rect.x - area.x, rect.y - area.y, rect.width, rect.height),
            key,
        ));
    }
}
