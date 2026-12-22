use std::sync::{Arc, Mutex};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_core::i18n::tr;

use crate::agent::{
    AccountRenewedCallback, ComposedDraft, MailAgentConfig, MailAgentSession, MailBackend,
    MailChatItem, MutationOutcomeCode, MutationOutcomeTracker, Risk, SessionStatus,
    WorkerMailBackend,
};
use robotou_otp::Keyring;

pub(super) enum AgentPanelAction {
    Handled,
    Unfocus,
    Settings,
    LoadDraft(Box<ComposedDraft>),
    PassThrough,
}

pub(super) struct MailAgentPanel {
    pub(super) session: MailAgentSession,
    pub(super) input: String,
    pub(super) focused: bool,
    pub(super) visible: bool,
    scroll: usize,
    last_middle_height: usize,
    last_max_scroll: usize,
    last_area: Rect,
    pub(super) approve_rect: Option<Rect>,
    pub(super) reject_rect: Option<Rect>,
    settings_rect: Option<Rect>,
    load_draft_rect: Option<Rect>,
}

impl MailAgentPanel {
    pub(super) fn new(
        accounts: Vec<robotou_mail::account::Account>,
        on_account_renewed: Option<AccountRenewedCallback>,
    ) -> Self {
        let config = MailAgentConfig::from_user_config()
            .expect("mail agent configuration was validated at startup");
        let mut worker_backend = WorkerMailBackend::new(accounts, None);
        if let Some(cb) = on_account_renewed {
            worker_backend = worker_backend.with_on_account_renewed(cb);
        }
        let backend: Arc<Mutex<dyn MailBackend>> = Arc::new(Mutex::new(worker_backend));
        Self::with_session_inner(MailAgentSession::new(config, backend))
    }

    pub(super) fn new_bound(
        accounts: Vec<robotou_mail::account::Account>,
        path: &std::path::Path,
        on_account_renewed: Option<AccountRenewedCallback>,
        keyring: Arc<Keyring>,
        generation: u64,
        outcomes: MutationOutcomeTracker,
    ) -> Self {
        let config = MailAgentConfig::from_user_config()
            .expect("mail agent configuration was validated at startup");
        let mut worker_backend =
            WorkerMailBackend::bound(accounts, None, path, &keyring, generation);
        if let Some(cb) = on_account_renewed {
            worker_backend = worker_backend.with_on_account_renewed(cb);
        }
        let backend: Arc<Mutex<dyn MailBackend>> = Arc::new(Mutex::new(worker_backend));
        let session = MailAgentSession::new(config, backend);
        Self::with_bound_session(session, keyring, generation, outcomes)
    }

    pub(super) fn with_bound_session(
        mut session: MailAgentSession,
        keyring: Arc<Keyring>,
        generation: u64,
        outcomes: MutationOutcomeTracker,
    ) -> Self {
        session.bind_generation(keyring, generation);
        session.retain_mutation_outcomes_in(outcomes);
        Self::with_session_inner(session)
    }

    fn with_session_inner(session: MailAgentSession) -> Self {
        Self {
            session,
            input: String::new(),
            focused: false,
            visible: true,
            scroll: 0,
            last_middle_height: 0,
            last_max_scroll: 0,
            last_area: Rect::default(),
            approve_rect: None,
            reject_rect: None,
            settings_rect: None,
            load_draft_rect: None,
        }
    }

    fn page_step(&self) -> usize {
        self.last_middle_height.saturating_sub(1).max(3)
    }

    fn scroll_up(&mut self, amount: usize) {
        let next = self.scroll.saturating_add(amount);
        self.scroll = if self.last_area.height > 0 {
            next.min(self.last_max_scroll)
        } else {
            next
        };
    }

    fn scroll_down(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_sub(amount);
    }

    pub(super) fn poll(&mut self) -> bool {
        !self.session.poll().is_empty()
    }

    pub(super) fn sync_context(
        &mut self,
        account: Option<&str>,
        folder: Option<&str>,
        selected_uid: Option<u32>,
        selected_subject: Option<&str>,
    ) {
        self.session
            .set_context_hint(account.map(str::to_owned), folder.map(str::to_owned));
        self.session
            .set_selected_message_hint(selected_uid, selected_subject.map(str::to_owned));
    }

    pub(super) fn clear(&mut self) {
        self.session.clear();
        self.input.clear();
        self.focused = false;
        self.scroll = 0;
    }

    pub(super) fn suspend_pending_for_lock(&mut self) -> bool {
        self.focused = false;
        self.session.suspend_pending_for_lock()
    }

    pub(super) fn resume_pending_after_unlock(
        &mut self,
        accounts: Vec<robotou_mail::account::Account>,
        path: &std::path::Path,
        on_account_renewed: Option<AccountRenewedCallback>,
        keyring: Arc<Keyring>,
        generation: u64,
        outcomes: MutationOutcomeTracker,
    ) {
        let mut backend = WorkerMailBackend::bound(accounts, None, path, &keyring, generation);
        if let Some(callback) = on_account_renewed {
            backend = backend.with_on_account_renewed(callback);
        }
        let backend: Arc<Mutex<dyn MailBackend>> = Arc::new(Mutex::new(backend));
        self.session
            .resume_pending_after_unlock(backend, keyring, generation);
        self.session.retain_mutation_outcomes_in(outcomes);
    }

    pub(super) fn last_draft(&self) -> Option<&ComposedDraft> {
        self.session.last_draft()
    }

    /// A reader can use the unused height without hiding input, approvals or results.
    pub(super) fn can_fold(&self) -> bool {
        self.input.is_empty()
            && matches!(self.session.status(), SessionStatus::Idle)
            && self.session.items().is_empty()
            && self.session.last_draft().is_none()
            && self
                .session
                .mutation_outcome_tracker()
                .snapshot()
                .is_empty()
    }

    pub(super) fn render(
        &mut self,
        area: Rect,
        origin: (u16, u16),
        buf: &mut Buffer,
        pane_focused: bool,
    ) {
        self.last_area = local_rect(area, origin);
        self.approve_rect = None;
        self.reject_rect = None;
        self.settings_rect = None;
        self.load_draft_rect = None;
        if area.height == 1 && area.width >= 10 {
            let style = Style::default().bg(Color::Rgb(30, 47, 65)).fg(Color::Cyan);
            buf.set_style(area, style);
            let settings = Rect::new(area.right() - 3, area.y, 3, 1);
            self.settings_rect = Some(local_rect(settings, origin));
            let label = format!(" ▸ {}   Ctrl+J", tr("Mail Agent"));
            buf.set_stringn(area.x, area.y, label, usize::from(area.width - 3), style);
            buf.set_string(settings.x, settings.y, " ⚙ ", style);
            return;
        }
        if area.height < 4 || area.width < 10 {
            return;
        }

        let active = pane_focused && self.focused;
        let accent = if active { Color::Cyan } else { Color::DarkGray };
        let bold = Style::default().fg(accent).add_modifier(Modifier::BOLD);
        let status = match self.session.status() {
            SessionStatus::Streaming | SessionStatus::RunningTool { .. } => tr("streaming…"),
            SessionStatus::WaitingConfirmation { .. } => tr("waiting confirmation"),
            SessionStatus::Idle | SessionStatus::Error { .. } => tr("ready"),
        };
        let hint = tr("[Ctrl+T] use current folder");
        let mut header = format!("─ {} ─ [{}]", tr("Mail Agent"), status);
        if let Some(target) = self.session.target() {
            let folders = target.folders.join(", ");
            if robotou_core::cells::width(&header) + robotou_core::cells::width(tr("Target")) + 6
                > area.width as usize
            {
                header = format!("{} · {}", tr("Mail Agent"), status);
            }
            header.push_str(&format!(
                " [{}: {} / {}]",
                tr("Target"),
                target.account,
                folders
            ));
        }
        let settings = if area.width as usize
            >= robotou_core::cells::width(&header) + robotou_core::cells::width(tr("Settings")) + 4
        {
            format!("⚙ {}", tr("Settings"))
        } else {
            "⚙".into()
        };
        let w = robotou_core::cells::width(&settings) as u16;
        let button = Rect::new(area.right() - w, area.y, w, 1);
        self.settings_rect = Some(local_rect(button, origin));
        buf.set_string(
            button.x,
            button.y,
            settings,
            Style::default().fg(Color::Cyan),
        );
        let header_room = area.width.saturating_sub(w + 1);
        let hint_width = robotou_core::cells::width(hint) as u16;
        if self.session.last_draft().is_some() {
            let chip = tr("[Ctrl+O] Load draft");
            if robotou_core::cells::width(&header)
                + robotou_core::cells::width(chip)
                + robotou_core::cells::width(hint)
                + 2
                <= header_room as usize
            {
                header.push(' ');
                let x = area.x + robotou_core::cells::width(&header) as u16;
                header.push_str(chip);
                self.load_draft_rect = Some(local_rect(
                    Rect::new(x, area.y, robotou_core::cells::width(chip) as u16, 1),
                    origin,
                ));
            }
        }
        let header_width = robotou_core::cells::width(&header) as u16;
        buf.set_line(area.x, area.y, &Line::styled(header, bold), header_room);
        if header_width.saturating_add(hint_width).saturating_add(1) <= header_room {
            buf.set_string(
                area.x + header_room - hint_width,
                area.y,
                hint,
                Style::default().fg(Color::DarkGray),
            );
        }

        let middle_height = area.height.saturating_sub(2) as usize;
        let width = area.width.max(1) as usize;
        let mut lines = self.transcript_lines(width);
        if let Some(pending) = self.session.pending_action() {
            let card = Style::default()
                .fg(if pending.risk == Risk::High {
                    Color::Red
                } else {
                    Color::Yellow
                })
                .add_modifier(Modifier::BOLD);
            let badge = if pending.risk == Risk::High {
                tr("[HIGH]")
            } else {
                tr("[CONFIRM]")
            };
            let title_text = format!("{badge} {}", pending.title);
            for chunk in wrap(&title_text, width) {
                lines.push(Line::styled(chunk, card));
            }
            for preview in &pending.preview_lines {
                let preview_text = format!("  {preview}");
                for chunk in wrap(&preview_text, width) {
                    lines.push(Line::styled(chunk, Style::default().fg(Color::Yellow)));
                }
            }
            lines.push(Line::raw(""));
        }
        let max_scroll = lines.len().saturating_sub(middle_height);
        self.last_middle_height = middle_height;
        self.last_max_scroll = max_scroll;
        self.scroll = self.scroll.min(max_scroll);
        let start = if self.scroll == 0 {
            lines.len().saturating_sub(middle_height)
        } else {
            lines.len().saturating_sub(middle_height + self.scroll)
        };
        for (row, line) in lines
            .into_iter()
            .skip(start)
            .take(middle_height)
            .enumerate()
        {
            buf.set_line(area.x, area.y + 1 + row as u16, &line, area.width);
        }

        let bottom = area.bottom() - 1;
        if self.session.pending_action().is_some() {
            let approve = tr("[y] Approve");
            let reject = tr("[n] Reject");
            let text = format!("{approve}   {reject}");
            buf.set_string(
                area.x,
                bottom,
                &text,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            );
            let approve_width = robotou_core::cells::width(approve) as u16;
            let reject_width = robotou_core::cells::width(reject) as u16;
            self.approve_rect = Some(local_rect(
                Rect::new(area.x, bottom, approve_width, 1),
                origin,
            ));
            self.reject_rect = Some(local_rect(
                Rect::new(area.x + approve_width + 3, bottom, reject_width, 1),
                origin,
            ));
        } else {
            // Reserve one cell for the caret, including when the input ends in CJK.
            let mut room = usize::from(area.width.saturating_sub(2 + u16::from(active)));
            let mut start = self.input.len();
            for (index, ch) in self.input.char_indices().rev() {
                let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if width > room {
                    break;
                }
                room -= width;
                start = index;
            }
            let shown = &self.input[start..];
            let mut spans = vec![Span::raw(format!("> {shown}"))];
            if active {
                spans.push(robotou_core::caret::bar(Style::default()));
            }
            buf.set_line(area.x, bottom, &Line::from(spans), area.width);
        }
    }

    fn transcript_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        for outcome in self.session.mutation_outcome_tracker().snapshot() {
            let code = match outcome.code {
                MutationOutcomeCode::Pending => tr("pending"),
                MutationOutcomeCode::Succeeded => tr("succeeded"),
                MutationOutcomeCode::DefinitivelyRejected => tr("not completed"),
                MutationOutcomeCode::Unknown => tr("unknown"),
            };
            let action = outcome_action_label(&outcome.action_kind);
            let copy = if outcome.copy_outcome == Some(crate::agent::MailCopyOutcome::Unknown) {
                format!(" · {}", tr("Sent copy unknown"))
            } else {
                String::new()
            };
            let text = format!(
                "{}{} · {} · {}{}",
                tr("Outcome: "),
                action,
                outcome.account,
                code,
                copy
            );
            for chunk in wrap(&text, width.max(1)) {
                out.push(Line::styled(chunk, Style::default().fg(Color::DarkGray)));
            }
        }
        for item in self.session.items() {
            let (prefix, text, style) = match item {
                MailChatItem::User { text, .. } => {
                    (tr("You: "), text.as_str(), Style::default().fg(Color::Cyan))
                }
                MailChatItem::Assistant { text, .. } => {
                    (tr("Agent: "), text.as_str(), Style::default())
                }
                MailChatItem::ToolActivity { summary, .. } => (
                    tr("Tool: "),
                    summary.as_str(),
                    Style::default().fg(Color::Magenta),
                ),
                MailChatItem::Confirmation { action, .. } => (
                    tr("Confirm: "),
                    action.title.as_str(),
                    Style::default().fg(Color::Yellow),
                ),
                MailChatItem::Notice { text, .. } => {
                    ("", text.as_str(), Style::default().fg(Color::DarkGray))
                }
                MailChatItem::Error { message, .. } => (
                    tr("Error: "),
                    message.as_str(),
                    Style::default().fg(Color::Red),
                ),
            };
            let text = format!("{prefix}{text}");
            for chunk in wrap(&text, width.max(1)) {
                out.push(Line::styled(chunk, style));
            }
        }
        out
    }

    pub(super) fn paste(&mut self, text: &str) -> bool {
        if self.session.pending_action().is_some() {
            return false;
        }
        let text = text.replace("\r\n", "\n").replace(['\r', '\n'], " ");
        self.input.push_str(&text);
        true
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> AgentPanelAction {
        if let Some(id) = self.session.pending_action().map(|p| p.id.clone()) {
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    let _ = self.session.approve(&id);
                    self.scroll = 0;
                    return AgentPanelAction::Handled;
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    let _ = self.session.reject(&id, None);
                    self.scroll = 0;
                    return AgentPanelAction::Handled;
                }
                KeyCode::Up => {
                    self.scroll_up(1);
                    return AgentPanelAction::Handled;
                }
                KeyCode::Down => {
                    self.scroll_down(1);
                    return AgentPanelAction::Handled;
                }
                KeyCode::PageUp => {
                    let step = self.page_step();
                    self.scroll_up(step);
                    return AgentPanelAction::Handled;
                }
                KeyCode::PageDown => {
                    let step = self.page_step();
                    self.scroll_down(step);
                    return AgentPanelAction::Handled;
                }
                _ => return AgentPanelAction::Handled,
            }
        }
        if key.code == KeyCode::Esc {
            if self.session.is_busy() {
                self.session.cancel();
                return AgentPanelAction::Handled;
            }
            self.focused = false;
            return AgentPanelAction::Unfocus;
        }
        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let _ = self.session.use_current_context_as_target();
            return AgentPanelAction::Handled;
        }
        if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self
                .session
                .last_draft()
                .cloned()
                .map_or(AgentPanelAction::Handled, |d| {
                    AgentPanelAction::LoadDraft(Box::new(d))
                });
        }
        match key.code {
            KeyCode::Enter => {
                let msg = self.input.trim().to_string();
                if !msg.is_empty() && self.session.send_user_message(msg).is_ok() {
                    self.input.clear();
                    self.scroll = 0;
                }
                AgentPanelAction::Handled
            }
            KeyCode::Backspace => {
                self.input.pop();
                AgentPanelAction::Handled
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.clear();
                AgentPanelAction::Handled
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.input.push(c);
                AgentPanelAction::Handled
            }
            KeyCode::Up => {
                self.scroll_up(1);
                AgentPanelAction::Handled
            }
            KeyCode::Down => {
                self.scroll_down(1);
                AgentPanelAction::Handled
            }
            KeyCode::PageUp => {
                let step = self.page_step();
                self.scroll_up(step);
                AgentPanelAction::Handled
            }
            KeyCode::PageDown => {
                let step = self.page_step();
                self.scroll_down(step);
                AgentPanelAction::Handled
            }
            _ => AgentPanelAction::PassThrough,
        }
    }

    pub(super) fn handle_mouse(&mut self, ev: MouseEvent) -> AgentPanelAction {
        let at = Position::new(ev.column, ev.row);
        if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
            if self.settings_rect.is_some_and(|r| r.contains(at)) {
                return AgentPanelAction::Settings;
            }
            if self.approve_rect.is_some_and(|r| r.contains(at)) {
                self.focused = true;
                if let Some(id) = self.session.pending_action().map(|p| p.id.clone()) {
                    let _ = self.session.approve(&id);
                }
                return AgentPanelAction::Handled;
            }
            if self.reject_rect.is_some_and(|r| r.contains(at)) {
                self.focused = true;
                if let Some(id) = self.session.pending_action().map(|p| p.id.clone()) {
                    let _ = self.session.reject(&id, None);
                }
                return AgentPanelAction::Handled;
            }
            if self.load_draft_rect.is_some_and(|r| r.contains(at)) {
                return self
                    .session
                    .last_draft()
                    .cloned()
                    .map_or(AgentPanelAction::Handled, |d| {
                        AgentPanelAction::LoadDraft(Box::new(d))
                    });
            }
            if self.last_area.contains(at) {
                self.focused = true;
                return AgentPanelAction::Handled;
            }
        }
        if self.last_area.contains(at) {
            match ev.kind {
                MouseEventKind::ScrollUp => self.scroll_up(3),
                MouseEventKind::ScrollDown => self.scroll_down(3),
                _ => return AgentPanelAction::PassThrough,
            }
            return AgentPanelAction::Handled;
        }
        AgentPanelAction::PassThrough
    }
}

fn outcome_action_label(kind: &str) -> &str {
    match kind {
        "send message" => tr("send message"),
        "save draft" => tr("save draft"),
        "delete messages" => tr("delete messages"),
        "move messages" => tr("move messages"),
        "change message flags" => tr("change message flags"),
        "create folder" => tr("create folder"),
        "rename folder" => tr("rename folder"),
        "delete folder" => tr("delete folder"),
        "empty folder" => tr("empty folder"),
        other => other,
    }
}

fn local_rect(rect: Rect, origin: (u16, u16)) -> Rect {
    Rect::new(
        rect.x.saturating_sub(origin.0),
        rect.y.saturating_sub(origin.1),
        rect.width,
        rect.height,
    )
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar as _;

    let max_width = width.max(1);
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        let mut current = String::new();
        let mut current_w = 0usize;
        for ch in raw_line.chars() {
            if ch == '\r' {
                continue;
            }
            let ch_w = ch.width().unwrap_or(0);
            if current_w > 0 && current_w + ch_w > max_width {
                lines.push(std::mem::take(&mut current));
                current_w = 0;
            }
            current.push(ch);
            current_w += ch_w;
        }
        lines.push(current);
    }
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}
