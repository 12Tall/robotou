//! Account-local templates and one-shot outbox controls.
pub(super) mod categories;
mod invite;
use super::*;
use ratatui::widgets::{Clear, Paragraph, Widget, Wrap};
use robotou_mail::{
    offline::Local,
    outbox::{CopyStatus, Entry, Phase, Status},
    templates::Template,
};

use robotou_mail::offline::Identity;
use robotou_mail::scheduler::{self, Due};
use robotou_mail::unsubscribe::{Outcome as HttpsStatus, Preview as HttpsPreview};
fn https_label(status: HttpsStatus) -> &'static str {
    match status{
        HttpsStatus::Manual=>"No verified one-click option. Use a mail draft if available or manage subscriptions on the official site.",
        HttpsStatus::Invalid=>"Invalid unsubscribe headers or destination. HTTPS disabled.",
        HttpsStatus::Ready=>"One-click unsubscribe",
        HttpsStatus::Denied=>"Unsubscribe request blocked. Reopen the message to check permissions.",
        HttpsStatus::Unavailable=>"Could not connect securely. No request sent.",
        HttpsStatus::Accepted=>"Request accepted. The list has not confirmed removal.",
        HttpsStatus::Refused=>"The site refused or redirected the request. No redirect was followed.",
        HttpsStatus::Unknown=>"Unsubscribe result unknown. Check with the list before retrying.",
    }
}
type Target = (String, u64);

fn translate(ja: bool, key: &str) -> &str {
    static JP: std::sync::LazyLock<std::collections::HashMap<String, String>> =
        std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!("../schedule-ja.json"))
                .expect("schedule translations")
        });
    if ja {
        JP.get(key).map_or(key, String::as_str)
    } else {
        robotou_core::i18n::tr(key)
    }
}
enum Page {
    Categories(Box<categories::Categories>),
    Invitation(Box<invite::Review>),
    MapJunk(String),
    Classify {
        group: MessageGroup,
        spam: bool,
        junk: String,
    },
    Unsubscribe(
        robotou_mail::offline::Identity,
        Vec<robotou_mail::unsubscribe::Offer>,
        u32,
        Option<Box<HttpsPreview>>,
    ),
    Https(Identity, Box<HttpsPreview>),
    Posting {
        rx: std::sync::mpsc::Receiver<HttpsStatus>,
        _open: Arc<()>,
    },
    Posted(HttpsStatus),
    When(Field, Option<Target>),
    Choose(Vec<Due>, Option<Target>),
    Immediate(Target, String),
    Export(Field, Target),
    Library(Vec<Template>),
    Preview(Template),
    Name(Field),
    Queue(Vec<Entry>, u8),
    Seconds(Field),
    Now,
    Confirm(String),
    DeleteTemplate(robotou_mail::offline::Revision),
}
pub(super) struct Tools {
    local: Arc<Local>,
    index: usize,
    page: Page,
    cursor: usize,
    error: bool,
    japanese: bool,
    checked: Instant,
    version: u64,
    scroll: u16,
    max_scroll: u16,
}
pub(super) fn controls(s: &Status) -> String {
    if matches!(s.phase, Phase::UndoWait | Phase::Ready) {
        format!("z · {}", label(s))
    } else {
        label(s)
    }
}
fn label(s: &Status) -> String {
    match s.phase {
        Phase::Scheduled => t!("Scheduled"),
        Phase::UndoWait | Phase::Ready => t!("Undo send · {n}s", n = s.seconds),
        Phase::Dispatching => t!("Sending · too late to undo"),
        Phase::Succeeded => match s.copy {
            Some(CopyStatus::Failed) => t!("Sent · copy failed"),
            Some(CopyStatus::Unknown) => t!("Sent · copy unconfirmed"),
            _ => t!("sent"),
        },
        Phase::DefinitivelyRejected => t!("Not sent"),
        Phase::Canceled => t!("Send canceled"),
        Phase::Unknown => t!("Delivery unknown · check Sent"),
        Phase::NeedsReview => t!("Interrupted · review before sending"),
    }
}
impl Tools {
    fn new(local: Arc<Local>, index: usize, page: Page) -> Self {
        Self {
            local,
            index,
            page,
            cursor: 0,
            error: false,
            japanese: false,
            checked: Instant::now(),
            version: 0,
            scroll: 0,
            max_scroll: 0,
        }
    }

    pub(super) fn when(&mut self, target: Option<Target>) {
        self.page = Page::When(Field::line(""), target);
    }
    fn library(&mut self) -> Option<()> {
        self.page = Page::Library(self.local.templates()?);
        self.cursor = 0;
        Some(())
    }
    fn queue(&mut self) -> Option<()> {
        self.version = self.local.outbox_version();
        let entries = self.local.outbox()?;
        self.cursor = self.cursor.min(entries.len().saturating_sub(1));
        self.page = Page::Queue(entries, self.local.undo_seconds()?);
        self.checked = Instant::now();
        Some(())
    }
    pub(super) fn tick(&mut self) -> bool {
        if let Page::Categories(c) = &mut self.page {
            return c.tick();
        }
        if let Page::Posting { rx, .. } = &self.page {
            use std::sync::mpsc::TryRecvError;
            self.page = Page::Posted(match rx.try_recv() {
                Ok(outcome) => outcome,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => HttpsStatus::Unknown,
            });
            return true;
        }
        if self.checked.elapsed() < Duration::from_secs(1) {
            return false;
        }
        if let Page::Queue(entries, _) = &mut self.page {
            self.checked = Instant::now();
            let version = self.local.outbox_version();
            if self.version == version
                && !entries.iter().any(|e| {
                    matches!(
                        e.status.phase,
                        Phase::Ready | Phase::UndoWait | Phase::Dispatching
                    )
                })
            {
                return false;
            }
            if let Some(fresh) = self.local.outbox() {
                let selected = entries.get(self.cursor).map(|e| e.status.id.as_str());
                if let Some(i) = fresh
                    .iter()
                    .position(|e| Some(e.status.id.as_str()) == selected)
                {
                    self.cursor = i;
                } else {
                    self.cursor = 0;
                }
                *entries = fresh;
                self.version = version;
            }
            return true;
        }
        false
    }
    pub(super) fn paste(&mut self, s: &str) {
        if let Page::Categories(c) = &mut self.page {
            c.paste(s);
            return;
        }
        if let Page::When(f, _) | Page::Export(f, _) | Page::Name(f) | Page::Seconds(f) =
            &mut self.page
        {
            f.paste(s);
        }
    }
    pub(super) fn dropdown(&self) -> bool {
        matches!(&self.page,Page::Categories(c) if c.dropdown())
    }
    pub(super) fn category_click(&mut self, ev: MouseEvent) -> Option<KeyEvent> {
        match &mut self.page {
            Page::Categories(c) => c.mouse(ev),
            _ => None,
        }
    }
    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        Clear.render(area, buf);
        let mut lines = vec![Line::styled(
            self.local.address().to_owned(),
            Style::default().fg(Color::Cyan),
        )];
        let jp = self.japanese;
        let tr = |key: &'static str| translate(jp, key).to_owned();
        if matches!(
            self.page,
            Page::Queue(..)
                | Page::Invitation(_)
                | Page::Classify { .. }
                | Page::MapJunk(_)
                | Page::Unsubscribe(..)
                | Page::Https(..)
                | Page::Posting { .. }
                | Page::Posted(_)
                | Page::When(..)
                | Page::Choose(..)
                | Page::Immediate(..)
                | Page::Export(..)
        ) {
            lines.push(Line::raw("F2 日本語 / EN · 中文"));
        }
        if matches!(
            self.page,
            Page::When(..) | Page::Choose(..) | Page::Queue(..)
        ) {
            lines.push(Line::raw(tr(
                "Only sends while robotou is running with Mail enabled and the vault unlocked.",
            )));
            lines.push(Line::raw(tr("Missed mail stays encrypted for review on unlock. No background service or wake-up.")));
        }
        if self.error {
            lines.push(Line::styled(
                tr(match &self.page {
                    Page::When(..) => "Check the time and zone. This minute may not exist.",
                    Page::Choose(o, _)
                        if o.iter().all(|d| d.utc <= chrono::Utc::now().timestamp()) =>
                    {
                        "Choose a future time."
                    }
                    _ => "Check the value or reopen the list.",
                }),
                Style::default().fg(Color::Red),
            ));
        }
        let mut list = Vec::new();
        let naming = matches!(self.page, Page::Name(_));
        match &mut self.page {
            Page::Categories(c) if c.reporting() => {
                lines.push(Line::raw(format!("{} · F2 日本語", tr("Local categories"))));
                lines.extend(c.report_lines(jp));
            }
            Page::Categories(c) => {
                self.scroll = 0;
                return c.render(area, buf, self.local.address(), jp, self.error);
            }
            Page::Invitation(review) => lines.extend(review.lines(jp)),
            Page::MapJunk(name) => {
                lines.push(Line::raw(tr(
                    "Use this existing folder as Junk for this account?",
                )));
                lines.push(Line::raw(robotou_mail::imap::utf7_decode(name)));
                lines.push(Line::raw(tr("y Confirm · Esc Cancel")));
            }
            Page::Classify { group, spam, junk } => {
                let source = &group.boxes[0].2[0].folder;
                let dest = if *spam { junk.as_str() } else { "INBOX" };
                lines.push(Line::raw(format!(
                    "{} · {} · {} → {}",
                    tr(if *spam { "Spam" } else { "Not spam" }),
                    group.len(),
                    robotou_mail::imap::utf7_decode(source),
                    robotou_mail::imap::utf7_decode(dest)
                )));
                lines.push(Line::raw(tr("Move and update Junk keywords where supported. This does not unsubscribe or guarantee spam training.")));
                lines.push(Line::raw(tr("y Confirm · Esc Cancel")));
            }
            Page::Https(_, preview) => {
                lines.push(Line::raw(tr(https_label(preview.status))));
                if let Some(host) = &preview.host {
                    lines.push(Line::raw(format!("HTTPS · {host}")));
                    lines.push(Line::raw(tr(
                        "Delivery of this request reveals your subscription to this host.",
                    )));
                    lines.push(Line::raw(tr("y Send HTTPS request · Esc Cancel")));
                }
            }
            Page::Posting { .. } => lines.push(Line::raw(tr("Sending unsubscribe request…"))),
            Page::Posted(status) => lines.push(Line::raw(tr(https_label(*status)))),
            Page::Unsubscribe(_, offers, count, https) => {
                if let Some(preview) = https {
                    lines.push(Line::raw(tr(if preview.status == HttpsStatus::Ready {
                        "h Review HTTPS request"
                    } else {
                        https_label(preview.status)
                    })));
                }
                let choice = &offers[self.cursor];
                lines.push(Line::raw(tr("Unsubscribe by email")));
                lines.push(Line::raw(tr("Review the draft before sending. Sending reveals your address to this recipient.")));
                if *count > 0 {
                    lines.push(Line::styled(
                        tr("A draft was already requested for this message."),
                        Style::default().fg(Color::Yellow),
                    ));
                }
                if offers.len() > 1 {
                    lines.push(Line::raw(format!(
                        "↑ ↓  {}/{}",
                        self.cursor + 1,
                        offers.len()
                    )));
                }
                lines.push(Line::raw(format!("mailto:{}", choice.to)));
                lines.push(Line::raw(tr("y Create draft · Esc Cancel")));
                lines.push(Line::raw(choice.subject.clone()));
                lines.push(Line::raw(choice.body.clone()));
            }
            Page::When(f, _) => {
                lines.push(Line::raw(format!(
                    "YYYY-MM-DD HH:MM [Asia/Tokyo] · {} {}",
                    tr("Time zone"),
                    scheduler::default_zone()
                )));
                lines.extend(f.draw(true));
                lines.push(Line::raw(tr("Enter Preview · Esc Cancel")));
            }
            Page::Choose(v, _) => {
                if v.len() > 1 {
                    lines.push(Line::raw(tr("Choose the first or second occurrence.")));
                }
                for (i, d) in v.iter().enumerate() {
                    lines.push(Line::raw(format!(
                        "{} {}",
                        if v.len() > 1 {
                            (i + 1).to_string()
                        } else {
                            "y".into()
                        },
                        d.label()
                    )));
                }
                if v.len() == 1 {
                    lines.push(Line::raw(tr("y Confirm · Esc Cancel")));
                }
            }
            Page::Immediate(_, subject) => {
                lines.push(Line::raw(subject.clone()));
                lines.push(Line::raw(tr("Send now without an undo window?")));
                lines.push(Line::raw(tr("y Confirm · Esc Cancel")));
            }
            Page::Export(f, _) => {
                lines.push(Line::raw(tr("Export .eml")));
                lines.extend(f.draw(true));
            }
            Page::Now => lines.push(Line::raw(t!(
                "Send now without an undo window? y Yes · Esc Cancel"
            ))),
            Page::Confirm(_) | Page::DeleteTemplate(_) => {
                lines.push(Line::raw(t!("Delete this entry? y Yes · Esc Cancel")))
            }
            Page::Name(f) | Page::Seconds(f) => {
                lines.push(Line::raw(if naming {
                    t!("Template name")
                } else {
                    t!("Undo delay in seconds (0–30)")
                }));
                lines.extend(f.draw(true));
                lines.push(Line::raw(t!("Enter Save · Esc Cancel")));
            }
            Page::Library(items) => {
                lines.push(Line::raw(t!(
                    "Templates · Ctrl+S Save subject and body · Enter Preview · Delete"
                )));
                lines.push(Line::raw(t!(
                    "Use {{name}} for the first recipient and {{date}} for today."
                )));
                list.extend(items.iter().map(|v| v.name.clone()));
            }
            Page::Preview(v) => {
                lines.push(Line::raw(t!(
                    "Preview · a Append · r Replace subject and body · Esc Cancel"
                )));
                lines.push(Line::raw(v.subject.clone()));
                lines.extend(v.body.lines().map(|s| Line::raw(s.to_owned())));
            }
            Page::Queue(entries, seconds) => {
                lines.push(Line::raw(
                    tr("Outbox · {n}s · t Delay · z Undo · Enter Edit · Delete")
                        .replace("{n}", &seconds.to_string()),
                ));
                lines.push(Line::raw(tr(
                    "r Reschedule · s Send now · z Cancel · e Export orphan",
                )));
                for e in entries {
                    let status = if e.orphan && e.status.phase == Phase::NeedsReview {
                        tr("Identity unavailable")
                    } else if e.due.is_some() && e.status.phase == Phase::NeedsReview {
                        tr("Needs review")
                    } else if jp {
                        let en =
                            robotou_core::i18n::with_lang(robotou_core::i18n::Lang::En, || {
                                label(&e.status)
                            });
                        match e.status.phase {
                            Phase::UndoWait | Phase::Ready => {
                                tr("Undo send · {n}s").replace("{n}", &e.status.seconds.to_string())
                            }
                            Phase::Succeeded if e.status.copy.is_none() => tr("Email sent"),
                            _ => translate(true, &en).to_owned(),
                        }
                    } else {
                        label(&e.status)
                    };
                    let date = e.due.as_ref().map_or_else(String::new, Due::label);
                    list.push(format!(
                        "{status} {date}  {} {}",
                        if e.orphan { &e.from } else { "" },
                        e.subject
                    ));
                }
            }
        }
        // A translated policy or a long subject can span several rows.
        // Keep the selected job on screen even in a narrow terminal.
        if matches!(self.page, Page::Queue(..)) && area.width > 0 {
            let mut rendered: Vec<_> = lines
                .iter()
                .flat_map(|line| wrap_styled_line(line, area.width))
                .collect();
            let mut offset = 0;
            for (index, name) in list.iter().enumerate() {
                let selected = index == self.cursor;
                let line = if selected {
                    Line::styled(format!("› {name}"), Style::default().fg(Color::Cyan))
                } else {
                    Line::raw(format!("  {name}"))
                };
                let start = rendered.len();
                rendered.extend(wrap_styled_line(&line, area.width));
                if selected {
                    offset = start.min(rendered.len().saturating_sub(area.height as usize));
                }
                if index > self.cursor && rendered.len() >= offset + area.height as usize {
                    break;
                }
            }
            Paragraph::new(rendered)
                .scroll((offset.min(u16::MAX as usize) as u16, 0))
                .render(area, buf);
            return;
        }
        let height = (area.height as usize)
            .saturating_sub(lines.len() + 1)
            .max(1);
        for (i, name) in list
            .into_iter()
            .enumerate()
            .skip((self.cursor / height) * height)
            .take(height)
        {
            lines.push(if self.cursor == i {
                Line::styled(format!("› {name}"), Style::default().fg(Color::Cyan))
            } else {
                Line::raw(format!("  {name}"))
            });
        }
        if (matches!(
            self.page,
            Page::Invitation(_)
                | Page::Preview(_)
                | Page::Unsubscribe(..)
                | Page::Https(..)
                | Page::Posted(_)
        ) || matches!(&self.page,Page::Categories(c) if c.reporting()))
            && area.width > 0
        {
            let wrapped: Vec<_> = lines
                .iter()
                .flat_map(|line| wrap_styled_line(line, area.width))
                .collect();
            self.max_scroll = wrapped
                .len()
                .saturating_sub(area.height as usize)
                .min(u16::MAX as usize) as u16;
            self.scroll = self.scroll.min(self.max_scroll);
            Paragraph::new(wrapped)
                .scroll((self.scroll, 0))
                .render(area, buf);
        } else {
            self.scroll = 0;
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .render(area, buf);
        }
    }

    // true closes the overlay. No operation can rewrite recipients.
    fn key(&mut self, p: &mut MailPane, k: KeyEvent) -> Option<bool> {
        let code = k.code;
        if code == KeyCode::Esc && !matches!(self.page, Page::Categories(_)) {
            return Some(true);
        }
        if code == KeyCode::F(2) {
            self.japanese = !self.japanese;
            self.scroll = 0;
            return Some(false);
        }
        if code == KeyCode::Char('L')
            && !matches!(&self.page,Page::Categories(c) if c.entering())
            && !matches!(
                self.page,
                Page::When(..) | Page::Export(..) | Page::Name(_) | Page::Seconds(_)
            )
        {
            p.lock_on_purpose();
            return Some(true);
        }
        let open = p.open_mut()?;
        let mailbox = open.boxes.get(self.index);
        if mailbox.is_some_and(|b| {
            !b.worker
                .local()
                .is_some_and(|l| Arc::ptr_eq(&l, &self.local))
        }) || (mailbox.is_none() && !self.local.address().is_empty())
        {
            return Some(true);
        }
        // Keep the entire destination and confirmation readable on a small terminal.
        // Mailto alternatives reserve the arrow keys for selecting a recipient.
        if matches!(
            self.page,
            Page::Invitation(_)
                | Page::Preview(_)
                | Page::Unsubscribe(..)
                | Page::Https(..)
                | Page::Posted(_)
        ) || matches!(&self.page,Page::Categories(c) if c.reporting())
        {
            let arrows = !matches!(self.page, Page::Unsubscribe(..));
            match code {
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(8).min(self.max_scroll)
                }
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                KeyCode::Down if arrows => {
                    self.scroll = self.scroll.saturating_add(1).min(self.max_scroll)
                }
                KeyCode::Up if arrows => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::Up | KeyCode::Down | KeyCode::Char('h' | 'y') if !arrows => {
                    self.scroll = 0
                }
                KeyCode::Char('y') if matches!(self.page, Page::Https(..)) => self.scroll = 0,
                _ => (),
            }
        }
        let composer = match &mut open.view {
            View::Compose(c) if c.account == self.index && !c.sending => Some(c),
            _ => None,
        };
        match &mut self.page {
            Page::Categories(c) => return c.key(k, open, self.index, &self.local),
            Page::Invitation(review) => {
                if !matches!(
                    code,
                    KeyCode::PageUp | KeyCode::PageDown | KeyCode::Up | KeyCode::Down
                ) {
                    self.scroll = 0
                }
                if review.key(code, open, self.index, &self.local)? {
                    self.index = review.sender();
                    self.local = open.boxes.get(self.index)?.worker.local()?;
                    self.page = Page::Queue(vec![], 0);
                    self.queue()?;
                }
            }
            Page::MapJunk(name) => {
                if code == KeyCode::Char('y') {
                    if robotou_mail::junk::destination(&mailbox?.folders, Some(name)).as_ref()
                        != Some(name)
                    {
                        return None;
                    }
                    self.local.set_junk_folder(name)?;
                    p.say(t!("Junk folder saved."));
                    return Some(true);
                }
            }
            Page::Classify { group, spam, junk } => {
                if code == KeyCode::Char('y') {
                    let b = mailbox?;
                    let keys = &group.boxes[0].2;
                    if robotou_mail::junk::destination(
                        &b.folders,
                        self.local.junk_folder()?.as_deref(),
                    )
                    .as_ref()
                        != Some(junk)
                        || !MailPane::group_unchanged(open, group)
                        || keys.iter().any(|k| {
                            k.uid_validity == 0
                                || k.uid_validity != b.uid_validity
                                || k.folder != b.folder
                                || k.uid == 0
                        })
                    {
                        return None;
                    }
                    let to = if *spam { junk.clone() } else { "INBOX".into() };
                    if matches!(open.view, View::Read(_)) {
                        open.view = View::List;
                    }
                    p.start_move_group(group.clone(), to, Some(*spam));
                    return Some(true);
                }
            }
            Page::Https(message, preview) => {
                if code == KeyCode::Char('y') && preview.status == HttpsStatus::Ready {
                    let b = mailbox?;
                    if b.uid_validity != message.epoch
                        || b.folder != message.folder
                        || !matches!(&open.view,View::Read(r) if r.account==self.index && r.uid==message.uid && r.uid_validity==message.epoch && r.folder==message.folder)
                    {
                        self.page = Page::Posted(HttpsStatus::Denied);
                        return Some(false);
                    }
                    let ticket = preview.ticket.take()?;
                    let (tx, rx) = std::sync::mpsc::channel();
                    let guard = Arc::new(());
                    let alive = Arc::downgrade(&guard);
                    self.page = if std::thread::Builder::new()
                        .name("mail unsubscribe".into())
                        .spawn(move || {
                            let _ = tx.send(ticket.confirm(|| alive.upgrade().is_some()));
                        })
                        .is_ok()
                    {
                        Page::Posting { rx, _open: guard }
                    } else {
                        Page::Posted(HttpsStatus::Unavailable)
                    };
                }
            }
            Page::Posting { .. } | Page::Posted(_) => (),
            Page::Unsubscribe(message, offers, count, https) => match code {
                KeyCode::Char('h')
                    if https
                        .as_ref()
                        .is_some_and(|v| v.status == HttpsStatus::Ready) =>
                {
                    self.page = Page::Https(message.clone(), https.take()?);
                }
                KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
                KeyCode::Down if self.cursor + 1 < offers.len() => self.cursor += 1,
                KeyCode::Char('y') => {
                    let b = mailbox?;
                    if b.uid_validity != message.epoch
                        || b.folder != message.folder
                        || !matches!(&open.view,View::Read(r) if r.account==self.index && r.uid==message.uid && r.uid_validity==message.epoch && r.folder==message.folder)
                    {
                        return None;
                    }
                    self.local.unsubscribe_history(message, Some(*count))?;
                    let View::Read(reading) = std::mem::replace(&mut open.view, View::List) else {
                        return None;
                    };
                    p.compose(self.index, offers[self.cursor].draft(), Some(reading));
                    p.save_local();
                    return Some(true);
                }
                _ => (),
            },
            Page::When(f, _) | Page::Export(f, _) if code != KeyCode::Enter => {
                f.key(&k);
            }
            Page::Export(f, (id, rev)) => {
                use std::io::Write;
                let bytes = self.local.export_orphan(id, *rev)?;
                let mut opts = std::fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
                opts.open(f.text.trim()).ok()?.write_all(&bytes).ok()?;
                self.queue()?;
            }
            Page::When(f, target) => {
                let mut parts = f.text.split_whitespace();
                let local = format!("{} {}", parts.next()?, parts.next()?);
                let zone = parts
                    .next()
                    .map_or_else(scheduler::default_zone, str::to_owned);
                let options = scheduler::resolve(&local, &zone);
                if options.is_empty() || parts.next().is_some() {
                    return None;
                }
                self.page = Page::Choose(options, target.clone());
            }
            Page::Choose(options, target) => {
                let choice = match (options.len(), code) {
                    (1, KeyCode::Char('y')) | (2, KeyCode::Char('1')) => 0,
                    (2, KeyCode::Char('2')) => 1,
                    _ => return Some(false),
                };
                let due = options[choice].clone();
                if let Some((id, rev)) = target {
                    self.local.change_schedule(id, *rev, Some(due))?;
                    self.queue()?;
                } else {
                    let c = composer?;
                    let b = mailbox?;
                    if c.saving_draft || c.local.saving.is_some() {
                        return None;
                    }
                    b.worker.schedule(
                        &MailPane::compose_draft(c),
                        b.folder_with(Role::Sent),
                        due,
                    )?;
                    let cleaned = c.finish_local(&b.worker);
                    open.view = View::List;
                    if cleaned {
                        p.say(t!("Scheduled"));
                    } else {
                        p.warn(t!(
                            "Mailbox updated, but the local recovery copy could not be removed."
                        ));
                    }
                    return Some(true);
                }
            }
            Page::Immediate((id, rev), _) => {
                if code == KeyCode::Char('y') {
                    mailbox?.worker.send_scheduled(id, *rev)?;
                    self.queue()?;
                }
            }
            Page::Now => {
                if code == KeyCode::Char('y') {
                    composer?;
                    p.send_mode(true);
                    return Some(true);
                }
            }
            Page::Name(f) | Page::Seconds(f) if code != KeyCode::Enter => {
                f.key(&k);
            }
            Page::Name(f) => {
                let c = composer?;
                self.local
                    .save_template(None, &f.text, c.form.get(SUBJECT), c.form.get(BODY))?;
                self.library()?;
            }
            Page::Seconds(f) => {
                self.local.set_undo_seconds(f.text.trim().parse().ok()?)?;
                self.queue()?;
            }
            Page::Library(items) => match code {
                KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
                KeyCode::Down if self.cursor + 1 < items.len() => self.cursor += 1,
                _ if robotou_core::keymap::control(&k, 's') => {
                    self.page = Page::Name(Field::line(""))
                }
                KeyCode::Delete => {
                    self.page = Page::DeleteTemplate(items.get(self.cursor)?.revision.clone())
                }
                KeyCode::Enter => {
                    self.page = Page::Preview(self.local.preview_template(
                        &items.get(self.cursor)?.revision,
                        composer?.form.get(TO),
                    )?)
                }
                _ => (),
            },
            Page::DeleteTemplate(revision) if code == KeyCode::Char('y') => {
                self.local.remove_template(revision)?;
                self.library()?;
            }
            Page::Confirm(id) if code == KeyCode::Char('y') => {
                self.local.forget_send(id)?;
                self.queue()?;
            }
            Page::Confirm(_) | Page::DeleteTemplate(_) => (),
            Page::Preview(v) => {
                if matches!(code, KeyCode::Char('a' | 'r')) {
                    let c = composer?;
                    if code == KeyCode::Char('r') || c.form.get(SUBJECT).is_empty() {
                        c.form.set(SUBJECT, &v.subject);
                    }
                    let body = if code == KeyCode::Char('a') && !c.form.get(BODY).is_empty() {
                        format!("{}\n\n{}", c.form.get(BODY), v.body)
                    } else {
                        v.body.clone()
                    };
                    c.form.set(BODY, &body);
                    c.follow_caret = true;
                    return Some(true);
                }
            }
            Page::Queue(entries, seconds) => match code {
                KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
                KeyCode::Down if self.cursor + 1 < entries.len() => self.cursor += 1,
                KeyCode::Char('t') => self.page = Page::Seconds(Field::line(&seconds.to_string())),
                KeyCode::Char('r' | 's' | 'e') => {
                    let e = entries.get(self.cursor)?;
                    if e.due.is_none()
                        || !matches!(e.status.phase, Phase::Scheduled | Phase::NeedsReview)
                    {
                        return None;
                    }
                    let target = (e.status.id.clone(), e.revision);
                    match code {
                        KeyCode::Char('e') if e.orphan => {
                            self.page = Page::Export(Field::line(""), target)
                        }
                        KeyCode::Char('r') if !e.orphan => self.when(Some(target)),
                        KeyCode::Char('s') if !e.orphan => {
                            self.page = Page::Immediate(target, e.subject.clone())
                        }
                        _ => return None,
                    }
                }
                KeyCode::Char('z') => {
                    let e = entries.get(self.cursor)?;
                    if e.due.is_some() {
                        self.local.change_schedule(&e.status.id, e.revision, None)?;
                    } else {
                        self.local.undo(&e.status.id)?;
                    }
                    self.queue()?;
                }
                KeyCode::Delete => {
                    self.page = Page::Confirm(entries.get(self.cursor)?.status.id.clone())
                }
                KeyCode::Enter => {
                    let e = entries.get(self.cursor)?;
                    if e.orphan {
                        return None;
                    }
                    if e.due.is_some()
                        && matches!(e.status.phase, Phase::Scheduled | Phase::NeedsReview)
                    {
                        self.local.change_schedule(&e.status.id, e.revision, None)?;
                    } else if e.status.phase == Phase::NeedsReview {
                        self.local.undo(&e.status.id)?;
                    }
                    let d = self.local.outbox_edit(&e.status.id)?.into_draft()?;
                    p.compose(self.index, d, None);
                    p.save_local();
                    return Some(true);
                }
                _ => (),
            },
        }
        Some(false)
    }
}
impl MailPane {
    pub(super) fn show_tools(&mut self, now: bool) {
        let ring = self.keyring.clone();
        let generation = self.seen;
        let Some(open) = self.open_mut() else { return };
        let (index, compose) = match &open.view {
            View::Compose(c) if !c.sending && !c.saving_draft => (c.account, true),
            View::List if !now => (open.current, false),
            _ => return,
        };
        let local = match open.boxes.get(index).and_then(|b| b.worker.local()) {
            Some(local) => local,
            None if !compose && open.boxes.is_empty() => {
                Local::orphaned(&ring, generation, open.vault.path())
            }
            _ => return,
        };
        let mut tools = Tools::new(local, index, Page::Now);
        if !now
            && (if compose {
                tools.library()
            } else {
                tools.queue()
            })
            .is_none()
        {
            self.warn(t!("Cannot open encrypted mail data."));
            return;
        }
        self.outgoing = Some(tools);
    }
    pub(super) fn tools_key(&mut self, k: KeyEvent) {
        let Some(mut tools) = self.outgoing.take() else {
            return;
        };
        let result = tools.key(self, k);
        tools.error = result.is_none();
        if result != Some(true) {
            self.outgoing = Some(tools);
        }
    }
    pub(super) fn undo_send(&mut self) {
        let Some(open) = self.open_mut() else { return };
        let View::Compose(c) = &open.view else { return };
        let Some(ticket) = &c.ticket else { return };
        if open.boxes[c.account]
            .worker
            .local()
            .and_then(|l| l.undo(ticket.id()))
            .is_none()
        {
            self.warn(t!("Cannot undo. Check the outbox."));
        } else {
            self.say(t!("Send canceled"));
        }
    }
}

impl MailPane {
    pub(super) fn map_junk(&mut self, index: usize, name: String) {
        let Some(b) = self.open_mut().and_then(|o| o.boxes.get(index)) else {
            return;
        };
        if robotou_mail::junk::destination(&b.folders, Some(&name)).as_ref() != Some(&name) {
            self.warn(t!(
                "Choose an eligible folder. A unique server Junk folder takes priority."
            ));
            return;
        }
        if let Some(local) = b.worker.local() {
            self.outgoing = Some(Tools::new(local, index, Page::MapJunk(name)));
        }
    }
    pub(super) fn classify_group(&mut self, group: MessageGroup, spam: bool) {
        let [(index, _, keys)] = group.boxes.as_slice() else {
            self.warn(t!("Select messages in one account and folder."));
            return;
        };
        let Some(b) = self.open_mut().and_then(|o| o.boxes.get(*index)) else {
            return;
        };
        let Some(local) = b.worker.local() else {
            return;
        };
        let Some(junk) =
            robotou_mail::junk::destination(&b.folders, local.junk_folder().flatten().as_deref())
        else {
            self.warn(t!(
                "Choose the Junk folder with F, then J. No messages moved."
            ));
            return;
        };
        if keys.is_empty()
            || keys.iter().any(|k| {
                (k.folder == junk) == spam
                    || k.folder != b.folder
                    || k.uid_validity == 0
                    || k.uid_validity != b.uid_validity
            })
        {
            self.warn(t!("Check the Junk folder and refresh the mailbox."));
            return;
        }
        self.outgoing = Some(Tools::new(
            local,
            *index,
            Page::Classify { group, spam, junk },
        ));
    }
    pub(super) fn unsubscribe_preview(
        &mut self,
        index: usize,
        identity: robotou_mail::offline::Identity,
    ) {
        let Some(open) = self.open_mut() else { return };
        let View::Read(r) = &open.view else { return };
        let offers = robotou_mail::unsubscribe::offers(&r.raw);
        let Some(local) = open.boxes.get(index).and_then(|b| b.worker.local()) else {
            return;
        };
        let https = local.one_click(&identity, &r.raw).map(Box::new);
        let page = if offers.is_empty() {
            let Some(preview) = https else {
                self.warn(t!("No supported mailto unsubscribe address."));
                return;
            };
            Page::Https(identity, preview)
        } else {
            let Some(count) = local.unsubscribe_history(&identity, None) else {
                self.warn(t!("Check the value or reopen the list."));
                return;
            };
            Page::Unsubscribe(identity, offers, count, https)
        };
        self.outgoing = Some(Tools::new(local, index, page));
    }
}
