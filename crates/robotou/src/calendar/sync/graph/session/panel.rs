//! Run the same reviewed sync as the CLI without blocking the TUI. Each
//! proposal owns a fresh reply channel. Closing the panel drops that channel;
//! keystrokes or clicks cannot approve a later proposal.
use super::*;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::Rect,
    style::{Color, Style},
    widgets::{Paragraph, Widget},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

enum Screen {
    Start,
    Linked,
    Client(String),
    Waiting(String),
    Question(String, mpsc::Sender<bool>),
    Conflict(String, mpsc::Sender<bool>),
    Done(String),
    Enrolled(String),
    Settings,
    Quick(crate::sync_hub::Outcome),
}

struct Worker {
    module: &'static str,
    send: mpsc::Sender<Screen>,
    cancelled: Arc<AtomicBool>,
}
impl Worker {
    fn question(
        &self,
        message: String,
        screen: fn(String, mpsc::Sender<bool>) -> Screen,
    ) -> Result<bool> {
        let (tx, rx) = mpsc::channel();
        self.show(screen(message, tx))?;
        let answer = rx.recv()?;
        ensure!(self.active(), "cancelled");
        Ok(answer)
    }
    fn show(&self, screen: Screen) -> Result<()> {
        ensure!(self.active(), "cancelled");
        self.send
            .send(screen)
            .map_err(|_| anyhow::anyhow!("closed"))
    }
}
impl Dialog for Worker {
    fn active(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && crate::addons::is_enabled(self.module)
    }
    fn challenge(&self, message: String) -> Result<()> {
        self.show(Screen::Waiting(message))
    }
    fn ask(&self, message: String) -> Result<bool> {
        self.question(message, Screen::Question)
    }
    fn conflict(&self, message: String) -> Result<bool> {
        self.question(message, Screen::Conflict)
    }
    fn finish(&self, message: String) -> Result<()> {
        self.show(Screen::Done(message))
    }
    fn enrolled(&self, message: String) -> Result<()> {
        self.show(Screen::Enrolled(message))
    }
}

pub(crate) struct SyncPanel {
    module: &'static str,
    action: automatic::Action,
    root: PathBuf,
    screen: Screen,
    rx: Option<mpsc::Receiver<Screen>>,
    cancelled: Arc<AtomicBool>,
    scroll: usize,
    buttons: Vec<(Rect, KeyCode)>,
    reviewed: bool,
}

impl Drop for SyncPanel {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl SyncPanel {
    #[cfg(test)]
    pub(crate) fn new(root: PathBuf) -> Self {
        Self::for_module(root, Calendar::ID)
    }
    pub(crate) fn for_module(root: PathBuf, module: &'static str) -> Self {
        Self {
            module,
            action: automatic::Action::Once,
            root,
            screen: Screen::Start,
            rx: None,
            cancelled: Arc::default(),
            scroll: 0,
            buttons: vec![],
            reviewed: false,
        }
    }
    pub(crate) fn setup(&mut self) {
        if self.root.join(automatic::FILE).is_file() {
            self.replace(Screen::Linked);
        } else {
            self.action = automatic::Action::Enroll;
            if let Err(err) = self.start(None) {
                self.replace(Screen::Done(err.to_string()));
            }
        }
    }

    /// Only an existing grant may take the one-step path. A missing grant
    /// opens the sign-in choices without initiating a device login.
    pub(crate) fn quick(&mut self) -> Result<()> {
        if self.rx.is_some() || !self.root.join(automatic::FILE).is_file() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let root = self.root.clone();
        let module = self.module;
        let cancel = self.cancelled.clone();
        std::thread::Builder::new()
            .name(format!("{module}-quick"))
            .spawn(move || {
                let outcome = automatic::background_at(root, module, &cancel)
                    .unwrap_or(crate::sync_hub::Outcome::Failed);
                let _ = tx.send(Screen::Quick(outcome));
            })?;
        self.rx = Some(rx);
        self.wait();
        Ok(())
    }

    pub(crate) fn quick_result(&self) -> Option<String> {
        use crate::sync_hub::Outcome;
        if let Screen::Quick(result) = self.screen {
            Some(match result {
                Outcome::Failed => tr("Sync failed. Press F5 to retry.").to_owned(),
                _ => result.label(),
            })
        } else {
            None
        }
    }

    fn replace(&mut self, screen: Screen) {
        self.screen = screen;
        self.buttons.clear();
        self.scroll = 0;
        self.reviewed = false;
    }
    fn start(&mut self, manual: Option<&str>) -> Result<()> {
        ensure!(
            crate::addons::is_enabled(self.module),
            "{}",
            tr("Enable Calendar first (calendar.open)")
        );
        if self.action == automatic::Action::Forget {
            return self.launch(String::new());
        }
        let ring = robotou_vault::Keyring::shared();
        if self.action == automatic::Action::Enroll
            && !ring.is_generation_unlocked(ring.generation())
        {
            self.replace(Screen::Done(tr("Unlock Mail or 2FA first").into()));
            return Ok(());
        }
        let path = robotou_core::config::config_dir()
            .context("no profile directory")?
            .join("outlook-client-id");
        let Some(client) = sync_client(
            &path,
            self.module,
            option_env!("ROBOTOU_OUTLOOK_CLIENT_ID"),
            manual,
        )?
        else {
            self.replace(Screen::Client(String::new()));
            return Ok(());
        };
        self.launch(client)
    }
    fn launch(&mut self, client: String) -> Result<()> {
        let action = self.action;
        let module = self.module;
        let (send, rx) = mpsc::channel();
        let worker = Worker {
            module,
            send,
            cancelled: self.cancelled.clone(),
        };
        let root = self.root.clone();
        let lang = robotou_core::i18n::current();
        std::thread::Builder::new()
            .name(format!("{module}-sync"))
            .spawn(move || {
                robotou_core::i18n::with_lang(lang, || {
                    // Never forward raw transport errors, account data or cursors to a status log.
                    if automatic::interactive(&root,module,&client,action,&worker).is_err() {
                        let _ = worker.finish(
                            tr("Sync failed. Check sign-in, permissions, connection and other running syncs.")
                                .to_owned(),
                        );
                    }
                });
            })?;
        self.rx = Some(rx);
        self.wait();
        Ok(())
    }
    fn wait(&mut self) {
        self.replace(Screen::Waiting(tr("Syncing…").to_owned()));
    }
    pub(crate) fn wants_settings(&self) -> bool {
        matches!(self.screen, Screen::Settings)
    }
    pub(crate) fn tick(&mut self) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        match rx.try_recv() {
            Ok(next) => {
                if matches!(
                    next,
                    Screen::Done(_) | Screen::Enrolled(_) | Screen::Quick(_)
                ) {
                    self.rx = None;
                }
                if matches!(next, Screen::Quick(crate::sync_hub::Outcome::Authorize)) {
                    self.replace(Screen::Start);
                } else {
                    self.replace(next);
                }
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                self.replace(Screen::Done(
                    tr("Sync stopped. Already applied changes are kept.").into(),
                ));
                true
            }
        }
    }
    pub(crate) fn paste(&mut self, text: &str) {
        if let Screen::Client(id) = &mut self.screen {
            let value = text.trim();
            if id.len() + value.len() <= 64
                && value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                id.push_str(value);
            }
        }
    }
    // true closes this panel. Only an explicit Y can grant consent.
    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return false;
        }
        match key.code {
            KeyCode::Esc => return true,
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(5),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(5),
            _ => {}
        }
        let result = match (&mut self.screen, key.code) {
            (Screen::Linked, KeyCode::Char('y' | 'Y')) if self.reviewed => self.quick(),
            (Screen::Linked, KeyCode::Char('n' | 'N') | KeyCode::Enter) => return true,
            (Screen::Linked | Screen::Start, KeyCode::Char('a' | 'A' | 'x' | 'X')) => {
                self.action = if matches!(key.code, KeyCode::Char('a' | 'A')) {
                    automatic::Action::Enroll
                } else {
                    automatic::Action::Forget
                };
                self.start(None)
            }
            (Screen::Start, KeyCode::Char('y' | 'Y')) if self.reviewed => self.start(None),
            (Screen::Start, KeyCode::Char('n' | 'N') | KeyCode::Enter) => return true,
            (Screen::Client(id), KeyCode::Char(c))
                if (c.is_ascii_hexdigit() || c == '-') && id.len() < 64 =>
            {
                id.push(c);
                Ok(())
            }
            (Screen::Client(id), KeyCode::Backspace) => {
                id.pop();
                Ok(())
            }
            (Screen::Client(id), KeyCode::Enter) => {
                let input = std::mem::take(id);
                if input.is_empty() {
                    return true;
                }
                self.start(Some(&input))
            }
            (
                Screen::Question(_, reply) | Screen::Conflict(_, reply),
                KeyCode::Char('y' | 'Y' | 'n' | 'N') | KeyCode::Enter,
            ) => {
                let yes = matches!(key.code, KeyCode::Char('y' | 'Y'));
                if yes && !self.reviewed {
                    return false;
                }
                let _ = reply.send(yes);
                self.wait();
                Ok(())
            }
            (Screen::Enrolled(_) | Screen::Linked, KeyCode::Char('s' | 'S')) => {
                self.replace(Screen::Settings);
                Ok(())
            }
            (Screen::Done(_) | Screen::Enrolled(_), KeyCode::Enter) => return true,
            _ => Ok(()),
        };
        if let Err(err) = result {
            self.replace(Screen::Done(err.to_string()));
        }
        false
    }
    pub(crate) fn mouse(&mut self, ev: MouseEvent) -> bool {
        let code = match ev.kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(&(_, code)) = self
                    .buttons
                    .iter()
                    .find(|(r, _)| r.contains((ev.column, ev.row).into()))
                else {
                    return false;
                };
                code
            }
            _ => return false,
        };
        self.key(code.into())
    }
    pub(crate) fn draw(&mut self, area: Rect, buf: &mut Buffer) {
        self.buttons.clear();
        self.reviewed = false;
        if area.width == 0 || area.height < 3 {
            return;
        }
        use robotou_core::cells::{rows, width};
        let text = match &self.screen {
            Screen::Linked => tr("Sync the previously linked calendar now? It may belong to a different account. Saved upload settings apply.").into(),
            Screen::Quick(_) => self.quick_result().unwrap_or_default(),
            Screen::Start => format!("{}\n{}",tr("Sign in to Microsoft for this sync only?"),tr("A: Set up automatic sync · X: Forget saved authorization")) ,
            Screen::Client(id) => format!(
                "{}\n{}\n{id}▏",
                tr("Use only a Microsoft app authorized for robotou. Do not enter a client secret."),
                tr("Application (client) ID for this run (Enter to cancel):")
            ),
            Screen::Question(s, _) | Screen::Conflict(s, _) | Screen::Waiting(s) | Screen::Done(s) | Screen::Enrolled(s) => s.clone(),
            Screen::Settings => tr("Automatic sync").into(),
        };
        let lines: Vec<String> = text
            .lines()
            .flat_map(|line| {
                let mut chars = line.chars();
                rows(line, area.width.into())
                    .into_iter()
                    .map(move |range| chars.by_ref().take(range.len()).collect::<String>())
            })
            .collect();
        let page = usize::from(area.height - 2);
        let last = lines.len().saturating_sub(page);
        self.scroll = self.scroll.min(last);
        self.reviewed = self.scroll == last;
        let accent = Style::default().fg(Color::Cyan);
        let name = if self.module == "todo" {
            "Microsoft To Do"
        } else {
            "Outlook"
        };
        let header = if last > 0 {
            format!("{name} ↑↓ {}/{}", self.scroll + 1, last + 1)
        } else {
            name.into()
        };
        Paragraph::new(header)
            .style(accent)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        let body = lines
            .iter()
            .skip(self.scroll)
            .take(page)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        Paragraph::new(body).render(
            Rect::new(area.x, area.y + 1, area.width, area.height - 2),
            buf,
        );
        let mut x = 0;
        let mut button = |label: &str, code: KeyCode| {
            let text = format!(" {} ", tr(label));
            let w = width(&text) as u16;
            if x + w <= area.width {
                Paragraph::new(text)
                    .style(accent)
                    .render(Rect::new(area.x + x, area.bottom() - 1, w, 1), buf);
                self.buttons
                    .push((Rect::new(x, area.height - 1, w, 1), code));
                x += w;
            }
        };
        match self.screen {
            Screen::Conflict(..) => {
                if self.reviewed {
                    button("Y Apply", KeyCode::Char('y'));
                } else {
                    button("↓ More", KeyCode::PageDown);
                }
                button("N Later", KeyCode::Char('n'));
            }
            Screen::Question(..) | Screen::Start | Screen::Linked => {
                if self.reviewed {
                    button("Y Yes", KeyCode::Char('y'));
                } else {
                    button("↓ More", KeyCode::PageDown);
                }
                button("N No", KeyCode::Char('n'));
            }
            Screen::Client(_) => button("Enter", KeyCode::Enter),
            _ => {}
        }
        if matches!(self.screen, Screen::Enrolled(_) | Screen::Linked) {
            button("S Settings", KeyCode::Char('s'));
        }
        if matches!(self.screen, Screen::Start | Screen::Linked) {
            button("A Auto", KeyCode::Char('a'));
            button("X Forget", KeyCode::Char('x'));
        }
        button("Esc Close", KeyCode::Esc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calendar_setup_checks_the_previous_link_and_offers_timer_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(automatic::FILE), b"fixture").unwrap();
        let mut panel = SyncPanel::new(dir.path().to_owned());
        panel.setup();
        assert!(matches!(panel.screen, Screen::Linked));
        assert!(panel.rx.is_none());
        assert!(panel.key(KeyCode::Enter.into()));
        let (tx, rx) = mpsc::channel();
        panel.rx = Some(rx);
        tx.send(Screen::Enrolled("Linked".into())).unwrap();
        assert!(panel.tick());
        assert!(panel.rx.is_none());
        render(&mut panel, 40, 8);
        assert!(!panel.key(KeyCode::Char('s').into()));
        assert!(panel.wants_settings());
    }

    #[test]
    fn quick_sync_never_starts_login_and_returns_only_finished_results() {
        use crate::sync_hub::Outcome;
        let dir = tempfile::tempdir().unwrap();
        let mut panel = SyncPanel::new(dir.path().to_owned());
        panel.quick().unwrap();
        assert!(panel.rx.is_none() && matches!(panel.screen, Screen::Start));
        for result in [Outcome::Authorize, Outcome::Synced] {
            let (tx, rx) = mpsc::channel();
            panel.rx = Some(rx);
            panel.wait();
            panel.quick().unwrap();
            assert!(!panel.tick());
            tx.send(Screen::Quick(result)).unwrap();
            assert!(panel.tick());
            assert!(panel.rx.is_none());
            assert!(!panel.tick());
            if matches!(result, Outcome::Authorize) {
                assert!(matches!(panel.screen, Screen::Start));
                assert!(panel.quick_result().is_none());
            } else {
                assert_eq!(panel.quick_result().as_deref(), Some(tr("Synced")));
            }
        }
    }

    fn render(p: &mut SyncPanel, width: u16, height: u16) {
        let area = Rect::new(7, 4, width, height);
        p.draw(area, &mut Buffer::empty(area));
    }

    #[test]
    fn calendar_conflicts_explain_each_deletion_and_require_explicit_review() {
        let mut p = SyncPanel::new(PathBuf::new());
        let mut questions = std::collections::BTreeSet::new();
        for (local, remote) in [
            (Some("local"), Some("cloud")),
            (None, Some("cloud")),
            (Some("local"), None),
            (None, None),
        ] {
            let text = conflict_message(local, remote);
            assert!(text.contains(local.unwrap_or(tr("(deleted)"))));
            assert!(text.contains(remote.unwrap_or(tr("(deleted)"))));
            assert!(questions.insert(text.lines().last().unwrap().to_string()));
            let (tx, rx) = mpsc::channel();
            p.replace(Screen::Conflict(text, tx));
            render(&mut p, 26, 5);
            p.key(KeyCode::Char('y').into());
            assert!(rx.try_recv().is_err());
            p.key(KeyCode::Enter.into());
            assert!(!rx.try_recv().unwrap());
        }
        let (tx, rx) = mpsc::channel();
        p.replace(Screen::Conflict(
            conflict_message(Some("one"), Some("two")),
            tx,
        ));
        render(&mut p, 88, 16);
        let rect = p.buttons[0].0;
        p.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(rx.try_recv().unwrap());
        assert!(p.buttons.is_empty());
    }

    #[test]
    fn uniform_sync_review_requires_explicit_consent_after_display() {
        let mut p = SyncPanel::new(PathBuf::new());
        let (tx, rx) = mpsc::channel();
        p.replace(Screen::Question("日程预览\n".repeat(9), tx));
        for (w, h) in [(0, 0), (1, 3), (27, 5)] {
            render(&mut p, w, h);
            p.key(KeyCode::Char('y').into());
            assert!(rx.try_recv().is_err());
        }
        render(&mut p, 65, 18);
        p.key(KeyCode::Char(' ').into());
        p.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(rx.try_recv().is_err());
        p.key(KeyCode::Enter.into());
        assert!(!rx.try_recv().unwrap());
        let (tx, rx) = mpsc::channel();
        p.replace(Screen::Question("second proposal".into(), tx));
        p.key(KeyCode::Char('y').into());
        assert!(rx.try_recv().is_err());
        render(&mut p, 65, 18);
        let rect = p.buttons[0].0;
        assert!(!p.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.right() - 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE
        }));
        assert!(rx.try_recv().unwrap());
        assert!(p.buttons.is_empty());
    }

    #[test]
    fn dropping_sync_panel_unblocks_pending_review_and_cancels_worker() {
        let mut p = SyncPanel::new(PathBuf::new());
        let cancel = p.cancelled.clone();
        let (tx, rx) = mpsc::channel();
        let (reply, waiting) = mpsc::channel();
        p.rx = Some(rx);
        assert!(tx.send(Screen::Question("proposal".into(), reply)).is_ok());
        assert!(p.tick());
        assert!(p.key(KeyCode::Esc.into()));
        drop(p);
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(waiting.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
