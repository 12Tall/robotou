//! Desktop setup views. All actions go through the same form and key handlers as the terminal.
use super::*;
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};
use robotou_core::{cells, graphics};

const BG: Color = Color::Rgb(21, 31, 43);
const STRIP: Color = Color::Rgb(33, 50, 69);
const ACCENT: Color = Color::Rgb(114, 204, 220);
const MUTED: Color = Color::Rgb(163, 182, 204);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Create,
    Confirm,
    Locked,
    Busy,
    Empty,
    Account,
}

#[derive(Default)]
pub(super) struct Setup {
    screen: Option<Screen>,
    buttons: Vec<(Rect, KeyEvent)>,
    fields: Vec<(Rect, usize)>,
}

impl Setup {
    pub(super) fn is_empty_screen(&self) -> bool {
        self.screen == Some(Screen::Empty)
    }

    fn button(
        &mut self,
        area: Rect,
        rect: Rect,
        buf: &mut Buffer,
        text: &str,
        key: KeyEvent,
        primary: bool,
    ) {
        let style = if primary {
            Style::default()
                .fg(BG)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White).bg(STRIP)
        };
        Paragraph::new(text).style(style).render(rect, buf);
        self.buttons.push((
            Rect::new(rect.x - area.x, rect.y - area.y, rect.width, 1),
            key,
        ));
    }
}

impl MailPane {
    fn setup_screen(&self) -> Option<Screen> {
        match &self.state {
            State::Create { again: None, .. } => Some(Screen::Create),
            State::Create { .. } => Some(Screen::Confirm),
            State::Locked(_) if self.keyring.recall_state() != Recall::Running => {
                Some(Screen::Locked)
            }
            State::Unlocking(..) | State::Locked(_) => Some(Screen::Busy),
            State::Open(o) if o.confirm.is_none() && matches!(o.view, View::AddAccount(_)) => {
                Some(Screen::Account)
            }
            State::Open(o)
                if o.confirm.is_none()
                    && matches!(o.view, View::List)
                    && o.boxes.is_empty()
                    && (self.part == Part::Panel || !o.agent.visible || !o.agent.focused) =>
            {
                Some(Screen::Empty)
            }
            _ => None,
        }
    }

    pub(super) fn setup_click(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> bool {
        let Some(screen) = self.setup.screen else {
            return false;
        };
        if self.setup_screen() != Some(screen) || ev.kind != MouseEventKind::Down(MouseButton::Left)
        {
            return true;
        }
        let at = Position::new(ev.column, ev.row);
        if let Some(&(_, key)) = self.setup.buttons.iter().find(|(r, _)| r.contains(at)) {
            if !ctx.double_click() {
                self.handle_key(key, ctx);
            }
        } else if let Some(&(_, index)) = self.setup.fields.iter().find(|(r, _)| r.contains(at)) {
            if let State::Open(o) = &mut self.state {
                if let View::AddAccount(form) = &mut o.view {
                    if form.focused_label() == ADDRESS {
                        Self::fill_from_address(form);
                    }
                    if let Some(field) = form.focused_text_mut() {
                        field.suggestions.close();
                    }
                    if !form.fields[index].hidden {
                        form.focus = index;
                    }
                }
            }
        }
        true
    }

    pub(super) fn render_setup(&mut self, area: Rect, buf: &mut Buffer, focused: bool) -> bool {
        self.setup = Setup::default();
        let Some(screen) = self.setup_screen() else {
            return false;
        };
        if graphics::cell_size().is_none()
            || area.height < 8
            || area.width < 26
            || (screen == Screen::Empty && self.part == Part::Panel && area.width < 42)
        {
            return false;
        }
        self.setup.screen = Some(screen);
        self.whole_layout = WholeLayout::default();
        if screen == Screen::Account {
            self.draw_account(area, buf);
            return true;
        }
        let w = area.width.min(64);
        let h = area.height.min(if screen == Screen::Busy { 7 } else { 15 });
        let rect = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let base = Style::default().bg(BG);
        let strong = base.fg(ACCENT).add_modifier(Modifier::BOLD);
        Block::default()
            .borders(Borders::ALL)
            .style(base)
            .border_style(base.fg(if focused { ACCENT } else { MUTED }))
            .render(rect, buf);
        let pad = if w >= 36 { 3 } else { 2 };
        let x = rect.x + pad;
        let width = w - pad * 2;
        let top = rect.y + if h >= 12 { 2 } else { 1 };
        let bottom = rect.bottom() - if h >= 12 { 3 } else { 2 };
        let row = |y| Rect::new(x, y, width, 1);
        let (title, step, action) = match screen {
            Screen::Create => (tr("New mail vault"), "1 / 2", tr("Continue")),
            Screen::Confirm => (tr("New mail vault"), "2 / 2", tr("Create vault")),
            Screen::Locked => (tr("Mail — locked"), "", tr("Unlock")),
            Screen::Empty => (tr("Mail accounts"), "", tr("Add a mail account")),
            _ => (tr("Unlocking…"), "", ""),
        };
        Paragraph::new(format!(
            "✉  {}",
            cells::cut(title, width as usize - 3 - step.len())
        ))
        .style(strong)
        .render(row(top), buf);
        graphics::icon(x, top, "✉", ACCENT);
        if !step.is_empty() {
            Paragraph::new(step)
                .style(strong)
                .render(Rect::new(x + width - 5, top, 5, 1), buf);
        }
        if screen == Screen::Busy {
            return true;
        }
        let y = top + if h >= 12 { 3 } else { 2 };
        let mut info_y = y + 1;
        let mut key = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let hint = if screen == Screen::Empty {
            info_y = y - 1;
            key = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT);
            t!("No accounts yet. Add your email address to set up the inbox.\n\nUse a password or sign in with Microsoft.")
        } else {
            let (label, field, hint) = match &self.state {
                State::Create {
                    again: Some(field), ..
                } => (
                    tr("Type it again:"),
                    field,
                    t!("Repeat the same passphrase to create your vault."),
                ),
                State::Create { first, .. } => (
                    tr("Choose a passphrase:"),
                    first,
                    t!(
                        "At least {n} characters. A lost passphrase cannot be recovered.",
                        n = MIN_PASSPHRASE
                    ),
                ),
                State::Locked(f) => (
                    tr("Passphrase:"),
                    f,
                    t!("Enter your vault passphrase to continue."),
                ),
                _ => unreachable!(),
            };
            Paragraph::new(label)
                .style(base.fg(Color::White))
                .render(row(y - 1), buf);
            let input = field.draw(focused).remove(0);
            let cursor = input
                .spans
                .iter()
                .take_while(|s| !robotou_core::caret::is_in(s))
                .map(Span::width)
                .sum::<usize>();
            let scroll = cursor
                .saturating_sub(width as usize - 3)
                .min(u16::MAX as usize) as u16;
            Paragraph::new(input)
                .scroll((0, scroll))
                .style(base.fg(ACCENT).bg(STRIP))
                .render(row(y), buf);
            if bottom - info_y >= 4 {
                format!("{hint}\n\n{}", tr("Mail and OTP share one passphrase."))
            } else {
                hint
            }
        };
        let problem = self.message.as_ref().filter(|(_, bad)| *bad);
        Paragraph::new(problem.map_or(hint, |(text, _)| text.clone()))
            .wrap(Wrap { trim: true })
            .style(base.fg(if problem.is_some() { Color::Red } else { MUTED }))
            .render(Rect::new(x, info_y, width, bottom - info_y), buf);
        let size = (cells::width(action) as u16 + 4).min(width);
        self.setup.button(
            area,
            Rect::new(x, bottom, size, 1),
            buf,
            &format!("  {action}"),
            key,
            true,
        );
        if screen == Screen::Confirm && width > size + 3 {
            self.setup.button(
                area,
                Rect::new(x + size + 2, bottom, (width - size - 2).min(8), 1),
                buf,
                &format!(" {} ", tr("Back")),
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                false,
            );
        }
        true
    }

    fn draw_account(&mut self, area: Rect, buf: &mut Buffer) {
        let State::Open(open) = &mut self.state else {
            return;
        };
        let View::AddAccount(form) = &mut open.view else {
            return;
        };
        let width = area.width.min(86);
        let x = area.x + (area.width - width) / 2;
        let h = area.height.min(19);
        let y = area.y + (area.height - h) / 2;
        let row = |i| Rect::new(x, y + i, width, 1);
        let base = Style::default().bg(BG);
        let strong = base.fg(ACCENT).bg(STRIP).add_modifier(Modifier::BOLD);
        Paragraph::new(format!(" ✉  {}", tr("Add a mail account")))
            .style(strong)
            .render(row(0), buf);
        graphics::icon(x + 1, y, "✉", ACCENT);
        let error = self.message.as_ref().filter(|(_, bad)| *bad);
        let help = error.map_or_else(
            || tr("Known providers fill the servers in from the address. Ctrl+S adds it."),
            |(message, _)| message.as_str(),
        );
        let help_rows = if h >= 16 { 2 } else { 1 };
        Paragraph::new(help)
            .wrap(Wrap { trim: true })
            .style(base.fg(if error.is_some() { Color::Red } else { MUTED }))
            .render(Rect::new(x, y + 1, width, help_rows), buf);
        let inner = Rect::new(x, y + 1 + help_rows, width, h - 2 - help_rows);
        let mut lines = form.draw();
        let total = lines.len();
        self.account_radios = form.account_rows(&mut lines, 0, inner, (area.x, area.y));
        for (i, ((index, _), line)) in form
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.hidden)
            .skip(total - lines.len())
            .zip(lines)
            .take(inner.height as usize)
            .enumerate()
        {
            let r = Rect::new(x, inner.y + i as u16, width, 1);
            let style = if index == form.focus {
                strong
            } else if i % 2 == 0 {
                base
            } else {
                Style::default()
            };
            Paragraph::new(line).style(style).render(r, buf);
            self.setup
                .fields
                .push((Rect::new(x - area.x, r.y - area.y, width, 1), index));
        }
        let save = format!(" Ctrl+S  {} ", tr("add"));
        let w = cells::width(&save) as u16;
        self.setup.button(
            area,
            Rect::new(x, y + h - 1, w.min(width), 1),
            buf,
            &save,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            true,
        );
        if width > w + 2 {
            self.setup.button(
                area,
                Rect::new(x + w + 2, y + h - 1, (width - w - 2).min(14), 1),
                buf,
                &format!(" Esc  {}", tr("Cancel")),
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                false,
            );
        }
        if let Some(caret) = robotou_core::caret::position(buf, inner) {
            if let Some(f) = form.focused_text_mut() {
                f.suggestions.render(
                    inner,
                    Rect::new(x, caret.y, width, 1),
                    (area.x, area.y),
                    buf,
                );
            }
        }
    }
}
