//! A peer only has a draft editor. It never opens paths supplied by the owner.
use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use robotou_core::clipboard::Copied;
use robotou_core::{t, Ctx, Pane};
use robotou_editor::EditorPane;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{
    browser::Browser,
    hosted::{self, Status},
    merge::merge,
    Document, Reply, Request,
};
#[cfg(target_os = "linux")]
use super::{local::Generation, MAX_TEXT};
#[cfg(target_os = "linux")]
use crate::live_ipc as ipc;
use crate::term_setup;

struct Draft {
    id: u64,
    epoch: u64,
    base: String,
    editor: EditorPane,
}

impl Draft {
    fn local_edit(&self) -> Option<String> {
        let rope = &self.editor.active_buffer()?.rope;
        (rope != &self.base).then(|| rope.to_string())
    }

    // The owner accepted either exactly the sent revision or nothing. When it
    // returns newer text, rebase only edits we can prove are non-overlapping.
    fn receive(&mut self, epoch: u64, incoming: Option<String>, sent: Option<String>) -> bool {
        if let Some(text) = incoming {
            let merged = match self.local_edit() {
                Some(local) => {
                    let Some(merged) = merge(&self.base, &text, &local) else {
                        return false;
                    };
                    merged
                }
                None => text.clone(),
            };
            if self.editor.sync_draft(&merged).is_err() {
                return false;
            }
            self.base = text;
        } else if let Some(accepted) = sent {
            self.base = accepted;
        }
        self.epoch = epoch;
        true
    }
}

const MAX_TABS: usize = 16;

struct Parked {
    generation: [u8; 16],
    dirty: bool,
    review_save: bool,
    draft: Draft,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum QuitChoice {
    #[default]
    Stay,
    Copy,
    Leave,
}

fn tail_with_ellipsis(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".into();
    }
    let mut tail = String::new();
    let mut used = 1;
    for ch in text.chars().rev() {
        let char_width = ch.width().unwrap_or(0);
        if used + char_width > width {
            break;
        }
        tail.insert(0, ch);
        used += char_width;
    }
    format!("…{tail}")
}

fn head_with_ellipsis(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".into();
    }
    let mut head = String::new();
    let mut used = 1;
    for ch in text.chars() {
        let char_width = ch.width().unwrap_or(0);
        if used + char_width > width {
            break;
        }
        head.push(ch);
        used += char_width;
    }
    head.push('…');
    head
}

// Preserve both ends: files may share either a long prefix or a long suffix.
pub(super) fn compact_title(title: &str, width: usize) -> String {
    if UnicodeWidthStr::width(title) <= width || width < 6 {
        return tail_with_ellipsis(title, width);
    }
    let mut prefix = head_with_ellipsis(title, width / 4 + 1);
    prefix.pop(); // the suffix supplies the one ellipsis
    let suffix = tail_with_ellipsis(title, width - UnicodeWidthStr::width(prefix.as_str()));
    prefix.push_str(&suffix);
    prefix
}

fn switch_header(current: &str, target: &str, unsynced: bool, width: usize) -> String {
    let separator = " → ";
    let separator_width = UnicodeWidthStr::width(separator);
    if width <= separator_width {
        return tail_with_ellipsis(target, width);
    }
    // Give the target most of the row: files with a shared long prefix remain
    // distinguishable by their basename suffix even in a narrow terminal.
    let target_width = (width * 2 / 3).max(1).min(width - separator_width);
    let current_width = width - separator_width - target_width;
    let current = format!("{current}{}", if unsynced { " *" } else { "" });
    format!(
        "{}{}{}",
        tail_with_ellipsis(&current, current_width),
        separator,
        compact_title(target, target_width)
    )
}

fn document_header(session: &str, title: &str, unsynced: bool, width: usize) -> String {
    let marker = if unsynced { " *" } else { "" };
    let full = format!("{session} · {title}{marker}");
    if UnicodeWidthStr::width(full.as_str()) <= width {
        full
    } else {
        compact_title(&format!("{title}{marker}"), width)
    }
}

fn compact_switch_hint(switching: bool, width: usize) -> String {
    let phase = if switching {
        t!("Switching")
    } else {
        t!("Syncing")
    };
    let paused = t!("Input paused");
    let separator = " · ";
    let separator_width = UnicodeWidthStr::width(separator);
    if width <= separator_width {
        return head_with_ellipsis(&phase, width);
    }
    let available = width - separator_width;
    let phase_width = UnicodeWidthStr::width(phase.as_str()).min((available / 2).max(1));
    let paused_width = available - phase_width;
    format!(
        "{}{}{}",
        head_with_ellipsis(&phase, phase_width),
        separator,
        head_with_ellipsis(&paused, paused_width)
    )
}

#[derive(Default)]
struct View {
    keymap: robotou_core::keymap::Keymap,
    prefix: crate::key_prefix::Prefix,
    draft: Option<Draft>,
    host: Option<Status>,
    browser: Option<Browser>,
    devices_at: Option<usize>,
    // Only acknowledged drafts can be parked. Reopening always asks the host
    // for current text before the old view may accept input again.
    parked: std::collections::HashMap<u64, Parked>,
    opening: Option<Document>,
    resume_original: bool,
    offline: bool,
    confirming: bool,
    retry_now: bool,
    // Ctrl+S is permission for exactly the text visible at that moment.
    save: Option<String>,
    review_save: bool,
    saving: bool,
    // The user can undo back to `base` while a different edit is in flight.
    // Without its acknowledgement even that apparently clean view is at risk.
    outstanding_edit: bool,
    documents: Vec<Document>,
    next: Option<u64>,
    switching: bool,
    switch_failed: bool,
    draining_switch: bool,
    stopped: Option<String>,
    notice_visible: bool,
    feedback: Option<String>,
    quitting: bool,
    quit_choice: QuitChoice,
    screen: Rect,
}

impl View {
    fn stop(&mut self, message: String) {
        // A second failure (e.g. overlapping edits plus a disk conflict)
        // must never drop the input barrier established by the first one.
        self.switch_failed |= self.next.take().is_some()
            || self.browser.as_ref().is_some_and(Browser::active)
            || self.devices_at.is_some();
        self.resume_original = false;
        if let Some(browser) = &mut self.browser {
            browser.close();
        }
        self.save = None;
        self.saving = false;
        self.devices_at = None;
        self.opening = None;
        self.draining_switch = self.switch_failed;
        self.switching = false;
        self.stopped = Some(if self.switch_failed && self.host.is_none() {
            t!("Switch failed. Input ignored. Esc to edit the original draft.")
        } else {
            message
        });
        self.notice_visible = true;
    }

    fn select_file(&mut self, title: String) {
        if let Some(doc) = self.documents.iter().find(|d| d.title == title) {
            if self.draft.as_ref().is_some_and(|draft| draft.id != doc.id) {
                self.next = Some(doc.id);
            }
            return;
        }
        let id = self.documents.len() as u64 + 1;
        self.next = Some(id);
        self.opening = Some(Document { id, title });
        // Check capacity only after the previous exchange has completed.
        // A file choice must not cancel or mask an in-flight save.
    }

    fn switch_error(&mut self, message: String) {
        self.stop(message);
        self.resume_original = true;
    }

    fn exchange_failed(&mut self, error: &io::Error) {
        let recovery = error
            .get_ref()
            .and_then(|e| e.downcast_ref::<hosted::Recovery>());
        if let (Some(_), Some(recovery)) = (&self.host, recovery) {
            match recovery {
                hosted::Recovery::AwaitingReceipt => {
                    self.retry_now = !self.confirming;
                    self.confirming = true;
                }
                hosted::Recovery::NotSent => {
                    // Poll before merging local edits. Saving needs fresh consent.
                    self.outstanding_edit = false;
                    self.review_save |= std::mem::take(&mut self.saving);
                }
            }
            self.read_failed(error);
        } else if self.host.is_some() && (self.confirming || self.saving || self.outstanding_edit) {
            self.confirming = false;
            self.retry_now = false;
            self.stop(t!(
                "Result unknown. Check the host before retrying. Alt+Q to copy."
            ));
        } else {
            self.read_failed(error);
        }
    }

    fn read_failed(&mut self, error: &io::Error) {
        if self.host.is_some() && self.switching {
            // The worker did not commit the requested target. Do not forward
            // any queued keys until the user acknowledges the original view.
            self.switch_error(t!("Cannot open file. Esc to return to the original file."));
        } else if self.host.is_some() && hosted::transient(error) {
            self.offline = true;
            self.review_save |= self.save.take().is_some();
            if self.next.is_some()
                || self.browser.as_ref().is_some_and(Browser::active)
                || self.devices_at.is_some()
            {
                self.switch_error(t!("Offline. Esc to return to the original file."));
            }
        } else {
            self.stop(t!("Disconnected. Copy your draft before leaving."));
        }
    }

    fn title(&self, id: u64) -> &str {
        self.documents
            .iter()
            .chain(self.opening.iter())
            .find(|document| document.id == id)
            .map_or("", |document| document.title.as_str())
    }

    fn has_unsynced_draft(&self) -> bool {
        self.outstanding_edit
            || self.draft.as_ref().is_some_and(|draft| {
                draft
                    .editor
                    .active_buffer()
                    .is_some_and(|buf| buf.rope != draft.base)
            })
    }

    fn offer_copy(&self) -> bool {
        self.has_unsynced_draft()
            || self
                .host
                .as_ref()
                .is_some_and(|host| host.dirty || self.stopped.is_some())
    }

    fn copy_draft(&mut self) {
        if !self.offer_copy() {
            return;
        }
        let Some(draft) = &mut self.draft else {
            return;
        };
        let Some(buffer) = draft.editor.active_buffer() else {
            return;
        };
        let text = buffer.rope.to_string();
        self.quit_choice = QuitChoice::Stay;
        self.feedback = Some(copy_feedback(draft.editor.copy_to_clipboard(&text)));
    }

    fn request(&mut self, name: &str) -> Request {
        let mut req = Request {
            session: name.into(),
            document: None,
            epoch: None,
            edit: None,
            open: None,
            cursor: None,
        };
        if let Some(draft) = &self.draft {
            // Recovery is always a read against the last acknowledged epoch.
            if !self.offline {
                req.edit = draft.local_edit();
                if self.host.is_some() && req.edit.is_some() {
                    req.cursor = draft
                        .editor
                        .active_buffer()
                        .map(|buf| buf.char_index(buf.cursor));
                }
            }
            if req.edit.is_none() && self.next.is_some() && self.save.is_none() && !self.offline {
                req.document = self.next;
                if let Some(id) = self.next.filter(|_| self.host.is_some()) {
                    req.open = Some(self.title(id).to_owned());
                }
                self.switching = true;
            } else {
                req.document = Some(draft.id);
                req.epoch = Some(draft.epoch);
            }
        }
        req
    }

    fn take_save(&mut self) -> bool {
        let Some(text) = self.save.take() else {
            return false;
        };
        if self
            .draft
            .as_ref()
            .and_then(|d| d.editor.active_buffer())
            .is_none_or(|b| b.rope != text)
        {
            self.reject_save();
            return false;
        }
        self.review_save = false;
        self.saving = true;
        true
    }

    fn reject_save(&mut self) {
        self.review_save = true;
        if self.next.is_some()
            || self.browser.as_ref().is_some_and(Browser::active)
            || self.devices_at.is_some()
        {
            self.switch_error(t!(
                "Not saved. Esc to review the original file before Ctrl+S."
            ));
        }
    }

    fn delivered(&mut self, reply: Reply, sent: Option<String>, host: Option<Status>) {
        self.confirming = false;
        self.saving = false;
        self.outstanding_edit = false;
        self.offline = false;
        self.retry_now = false;
        if self.switching
            && self.host.is_some()
            && matches!(&reply, Reply::View {id, text:Some(_), ..} if Some(*id) == self.next)
        {
            if let (Some(previous), Some(old)) = (&self.host, self.draft.take()) {
                self.parked.insert(
                    old.id,
                    Parked {
                        generation: previous.generation,
                        dirty: previous.dirty,
                        review_save: self.review_save,
                        draft: old,
                    },
                );
            }
            if let Some(doc) = self.opening.take() {
                self.documents.push(doc);
            }
            self.review_save = false;
        }
        self.host = host;
        self.receive(reply, sent);
        if let Some(host) = &self.host {
            if host.conflict {
                self.stop(t!(
                    "File changed on disk. Not saved. Alt+Q to copy your draft."
                ));
            } else if host.stale_save && self.stopped.is_none() {
                self.reject_save();
            }
        }
    }

    fn receive(&mut self, reply: Reply, sent: Option<String>) {
        if std::mem::take(&mut self.switching) {
            if !matches!(&reply, Reply::View {id, text:Some(_), ..} if Some(*id) == self.next) {
                self.stop(t!("Edit not accepted. Copy your draft before leaving."));
                return;
            }
            let parked = self.next.take().and_then(|id| self.parked.remove(&id));
            self.draft = None;
            if let Some(old) = parked {
                self.review_save = old.review_save;
                if self
                    .host
                    .as_ref()
                    .is_some_and(|s| s.generation == old.generation)
                {
                    self.draft = Some(old.draft);
                } else if old.dirty
                    && !matches!(&reply, Reply::View {text:Some(text), ..} if text == &old.draft.base)
                {
                    // A daemon restart may have lost the only other copy.
                    // Never apply queued keys to a replacement generation.
                    self.draft = Some(old.draft);
                    self.switch_failed = true;
                    self.stop(t!(
                        "Host draft changed. Copy your previous draft before leaving."
                    ));

                    return;
                }
            }
        }
        match reply {
            Reply::Waiting => (),
            // A poll for the old document can finish after F6. Keep both the
            // old draft and the queued target until its own response arrives.
            // Otherwise a closed file must never silently redirect typing to
            // whichever file now happens to be active in the owner's window.
            Reply::Closed
                if self.next.is_some()
                    && self.draft.as_ref().and_then(Draft::local_edit).is_none()
                    && sent.is_none() => {}
            Reply::Refused | Reply::Closed => {
                self.stop(t!("Edit not accepted. Copy your draft before leaving."))
            }
            Reply::View {
                documents,
                id,
                epoch,
                text,
            } => {
                if let Some(draft) = &mut self.draft {
                    if draft.id != id || !draft.receive(epoch, text, sent) {
                        self.stop(t!("Conflicting edits. Copy your draft before leaving."));
                    }
                } else if let Some(base) = text {
                    let title = documents
                        .iter()
                        .find(|d| d.id == id)
                        .map_or("", |d| &d.title);
                    self.draft = Some(Draft {
                        id,
                        epoch,
                        editor: EditorPane::draft_at(
                            title,
                            &base,
                            self.host
                                .as_ref()
                                .and_then(|host| host.resume_cursor)
                                .unwrap_or(0),
                        ),
                        base,
                    });
                }
                if self.host.is_none() || self.documents.is_empty() {
                    self.documents = documents;
                }
            }
        }
    }

    fn handle_quit_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let plain = modifiers.is_empty();
        if self.feedback.is_some() {
            if matches!(code, KeyCode::Enter | KeyCode::Esc) {
                self.feedback = None;
                self.quitting = false;
            }
            return false;
        }
        match code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') if plain => self.quitting = false,
            KeyCode::Char('y' | 'Y') if plain => return true,
            KeyCode::Char('c' | 'C') if plain && self.offer_copy() => self.copy_draft(),
            KeyCode::Enter => match self.quit_choice {
                QuitChoice::Stay => self.quitting = false,
                QuitChoice::Copy => self.copy_draft(),
                QuitChoice::Leave => return true,
            },
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => self.cycle_quit(false),
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => self.cycle_quit(true),
            _ => (),
        }
        false
    }

    fn quit_choices(&self) -> &'static [QuitChoice] {
        if self.offer_copy() {
            &[QuitChoice::Stay, QuitChoice::Copy, QuitChoice::Leave]
        } else {
            &[QuitChoice::Stay, QuitChoice::Leave]
        }
    }

    fn cycle_quit(&mut self, forward: bool) {
        let choices = self.quit_choices();
        let at = choices
            .iter()
            .position(|choice| *choice == self.quit_choice)
            .unwrap_or(0);
        let step = if forward { 1 } else { choices.len() - 1 };
        self.quit_choice = choices[(at + step) % choices.len()];
    }

    fn handle_quit_mouse(&mut self, mouse: MouseEvent) -> bool {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        if self.feedback.take().is_some() {
            self.quitting = false;
            return false;
        }
        let (area, buttons) = quit_layout(self.screen, self.offer_copy());
        if let Some((choice, _)) = buttons
            .iter()
            .find(|(_, rect)| rect.contains((mouse.column, mouse.row).into()))
        {
            self.quit_choice = *choice;
            return match choice {
                QuitChoice::Stay => {
                    self.quitting = false;
                    false
                }
                QuitChoice::Copy => {
                    self.copy_draft();
                    false
                }
                QuitChoice::Leave => true,
            };
        }
        if !area.contains((mouse.column, mouse.row).into()) {
            self.quitting = false;
        }
        false
    }

    fn handle(&mut self, event: Event) -> bool {
        if self.draining_switch {
            self.prefix.pending = false;
            // A queued Esc is not acknowledgement of a failure not yet shown.
            return false;
        }
        let event = match event {
            Event::Key(key) if !self.quitting => {
                let Some(key) = self.prefix.translate(key, &self.keymap, "editor") else {
                    return false;
                };
                Event::Key(key)
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved => event,
            Event::Paste(_) | Event::FocusLost | Event::Mouse(_) => {
                self.prefix.pending = false;
                event
            }
            other => other,
        };
        if let Some(browser) = self.browser.as_mut().filter(|b| b.active()) {
            if let Some(path) = browser.handle(event) {
                self.select_file(path);
            }
            return false;
        }
        if let Some(at) = &mut self.devices_at {
            if let Event::Key(k) = event {
                if k.kind != KeyEventKind::Release {
                    match k.code {
                        KeyCode::Esc | KeyCode::F(2) => self.devices_at = None,
                        KeyCode::Down => *at = at.saturating_add(1),
                        KeyCode::Up => *at = at.saturating_sub(1),
                        _ => (),
                    }
                }
            }
            return false;
        }
        let mut ctx = Ctx::new();
        match event {
            Event::Key(k) if k.kind == KeyEventKind::Release => (),
            Event::Key(k) if self.quitting => {
                return k.kind == KeyEventKind::Press && self.handle_quit_key(k.code, k.modifiers);
            }
            Event::Mouse(mouse) if self.quitting => return self.handle_quit_mouse(mouse),
            _ if self.quitting => (),
            Event::Key(k)
                if matches!(k.code, KeyCode::Char('q' | 'Q'))
                    && k.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.quitting = true;
                self.quit_choice = QuitChoice::Stay;
            }
            // After a failed F6 the terminal may still contain input meant for
            // the target. Never forward it into the old draft without acknowledgement.
            _ if self.switch_failed => {
                if matches!(event, Event::Key(k) if k.code == KeyCode::Esc && k.kind == KeyEventKind::Press)
                {
                    self.switch_failed = false;
                    self.notice_visible = false;
                    if std::mem::take(&mut self.resume_original) {
                        self.stopped = None;
                    } else if self.host.is_none() {
                        self.stopped =
                            Some(t!("Edit not accepted. Copy your draft before leaving."));
                    }
                }
            }
            // The timeout may be processed one frame *before* a queued
            // navigation key. Never interpret its filter/paste as draft input.
            Event::Key(k)
                if self.host.is_some()
                    && (self.offline || self.stopped.is_some())
                    && (matches!(k.code, KeyCode::F(2 | 6))
                        || (k.code == KeyCode::Char('o')
                            && k.modifiers == KeyModifiers::CONTROL)) =>
            {
                self.switch_failed = true;
                self.draining_switch = true;
                self.notice_visible = true;
                if self.stopped.is_none() {
                    self.switch_error(t!("Offline. Esc to return to the original file."));
                }
            }
            Event::Key(k) if k.code == KeyCode::Esc && self.notice_visible => {
                self.notice_visible = false
            }
            Event::Mouse(mouse)
                if self.notice_visible
                    && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && notice_area(self.screen).contains((mouse.column, mouse.row).into()) =>
            {
                self.notice_visible = false
            }
            Event::Key(k)
                if self.offline
                    && k.code == KeyCode::Char('r')
                    && k.modifiers == KeyModifiers::CONTROL =>
            {
                self.retry_now = self.stopped.is_none() && k.kind == KeyEventKind::Press;
            }
            Event::Key(k)
                if self.host.is_some()
                    && self.stopped.is_none()
                    && !self.offline
                    && k.code == KeyCode::F(2)
                    && k.kind == KeyEventKind::Press =>
            {
                self.devices_at = Some(0);
            }
            Event::Key(k)
                if self.host.is_some()
                    && k.code == KeyCode::Char('o')
                    && k.modifiers == KeyModifiers::CONTROL =>
            {
                if self.stopped.is_none() && !self.offline && k.kind == KeyEventKind::Press {
                    let current = self.draft.as_ref().map(|d| self.title(d.id).to_owned());
                    if let (Some(browser), Some(path)) = (&mut self.browser, current) {
                        browser.open(&path);
                    }
                }
            }
            Event::Key(k)
                if self.host.is_some()
                    && k.code == KeyCode::Char('s')
                    && k.modifiers == KeyModifiers::CONTROL =>
            {
                if self.stopped.is_none()
                    && !self.offline
                    && !self.saving
                    && k.kind == KeyEventKind::Press
                {
                    self.save = self
                        .draft
                        .as_ref()
                        .and_then(|d| d.editor.active_buffer())
                        .map(|b| b.rope.to_string());
                }
            }
            Event::Key(k)
                if k.code == KeyCode::F(6)
                    && self.stopped.is_none()
                    && !self.offline
                    && k.kind == KeyEventKind::Press =>
            {
                if let Some(doc) = &self.draft {
                    if let Some(i) = self.documents.iter().position(|d| d.id == doc.id) {
                        self.next = Some(self.documents[(i + 1) % self.documents.len()].id)
                            .filter(|id| *id != doc.id);
                    }
                }
            }
            event => {
                self.feedback = None;
                if let Some(doc) = &mut self.draft {
                    match event {
                        Event::Key(key) => {
                            doc.editor.handle_key(key, &mut ctx);
                        }
                        Event::Paste(text) => doc.editor.insert_text(&text),
                        Event::Mouse(mouse) => {
                            doc.editor.handle_mouse(mouse, &mut ctx);
                        }
                        _ => (),
                    }
                }
            }
        }
        false
    }

    fn render(&mut self, frame: &mut ratatui::Frame, name: &str) {
        let area = frame.area();
        self.screen = area;
        let body = Rect {
            height: area.height.saturating_sub(2),
            ..area
        };
        let current_id = self.draft.as_ref().map(|draft| draft.id);
        let current_title = current_id.map(|id| self.title(id).to_owned());
        let target_title = self.next.map(|id| self.title(id).to_owned());
        let unsynced = self.has_unsynced_draft();
        let footer_width = area.width as usize;
        let header;
        if let Some(doc) = &mut self.draft {
            doc.editor
                .render(body, frame.buffer_mut(), true, &mut Vec::new());
            if let Some(target) = &target_title {
                header = switch_header(
                    current_title.as_deref().unwrap_or(""),
                    target,
                    unsynced,
                    footer_width,
                );
            } else {
                header = document_header(
                    name,
                    current_title.as_deref().unwrap_or(""),
                    unsynced,
                    footer_width,
                );
            }
        } else {
            header = format!("{name} · {}", t!("Waiting for an open text file…"));
        }
        let hint = if self.prefix.pending {
            t!("Q leave · ↑/↓ page · Esc cancel")
        } else if self.switch_failed {
            t!("Esc: edit original draft · Alt+Q: leave")
        } else if target_title.is_some() {
            compact_switch_hint(self.switching, footer_width)
        } else if self.stopped.is_some() && unsynced {
            match &self.feedback {
                Some(feedback) => format!(
                    "{} · {feedback} · {}",
                    t!("Unsynced draft"),
                    t!("Alt+Q leave or copy draft")
                ),
                None => t!("Unsynced draft · Alt+Q leave or copy"),
            }
        } else if let Some(error) = &self.stopped {
            format!("{error}  Alt+Q")
        } else if self.confirming {
            t!("Checking last write · Ctrl+R retry · Alt+Q copy or leave")
        } else if self.offline {
            t!("Offline · Ctrl+R retry · Alt+Q copy or leave")
        } else if let Some(host) = &self.host {
            let state = if self.saving || self.save.is_some() {
                t!("Saving…")
            } else if self.review_save {
                t!("Changed · review before Ctrl+S")
            } else if unsynced {
                t!("Syncing…")
            } else if host.dirty {
                t!("Not saved")
            } else {
                t!("Saved")
            };
            format!(
                "{state} · {} · F2 {} · {}",
                t!("Ctrl+O open · F6 next"),
                t!("Devices: {count}", count = host.devices),
                t!("Ctrl+S save · Alt+Q leave")
            )
        } else if let Some(feedback) = &self.feedback {
            format!("{feedback} · {}", t!("F6 next file · Alt+Q leave"))
        } else {
            t!("Live · Save in the original window · F6 next file · Alt+Q leave")
        };
        frame.render_widget(
            Paragraph::new(format!("{header}\n{}", self.shortcut_hint(&hint))),
            Rect {
                y: body.bottom(),
                height: area.height - body.height,
                ..area
            },
        );
        if let Some(browser) = &mut self.browser {
            browser.render(frame);
        }
        if let (Some(host), Some(at)) = (&self.host, &mut self.devices_at) {
            host.render_devices(frame, at);
        }
        if self.notice_visible && !self.quitting {
            self.render_notice(frame);
        }
        if self.quitting {
            self.render_quit(frame);
        }
    }

    fn shortcut_hint(&self, text: &str) -> String {
        match crate::key_prefix::binding(&self.keymap, "editor") {
            Some(prefix) => text.replace("Alt+Q", &format!("{prefix} Q")),
            None => text.into(),
        }
    }

    fn render_notice(&self, frame: &mut ratatui::Frame) {
        let Some(message) = &self.stopped else {
            return;
        };
        let area = notice_area(self.screen);
        if area.is_empty() {
            return;
        }
        frame.render_widget(Clear, area);
        let block = robotou_core::theme::window_block()
            .border_style(Style::default().fg(Color::Red))
            .title(Span::styled(
                format!(" {} ", t!("Live recovery")),
                Style::default().add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let message = self.shortcut_hint(message);
        frame.render_widget(
            Paragraph::new(if self.switch_failed {
                message
            } else {
                format!("{message}\n{}", t!("Esc or click to dismiss"))
            })
            .wrap(Wrap { trim: false }),
            inner,
        );
    }

    fn render_quit(&self, frame: &mut ratatui::Frame) {
        let unsynced = self.has_unsynced_draft();
        let (area, buttons) = quit_layout(self.screen, self.offer_copy());
        if area.is_empty() {
            return;
        }
        frame.render_widget(Clear, area);
        // Copy feedback replaces the decision, including all Leave hit targets.
        // Even on a six-row screen we have room to explain an internal-only copy.
        if let Some(feedback) = &self.feedback {
            let block = robotou_core::theme::window_block().title(format!(
                " {} · Esc: {} ",
                t!("Copy draft"),
                t!("Stay")
            ));
            let body = if area.height < 4 || area.width < 18 {
                area
            } else {
                block.inner(area)
            };
            if body != area {
                frame.render_widget(block, area);
            }
            frame.render_widget(
                Paragraph::new(feedback.as_str()).wrap(Wrap { trim: false }),
                body,
            );
            return;
        }
        let title = if self.save.is_some() {
            t!("Leave and cancel the queued save?")
        } else if self.saving {
            t!("Save not confirmed. Leave?")
        } else if unsynced {
            t!("Leave and lose unsynced edits?")
        } else if self.parked.values().any(|p| p.dirty || p.review_save) {
            t!("Other files may be unsaved. Leave?")
        } else if self.host.as_ref().is_some_and(|h| h.dirty) {
            t!("Draft only in host memory. Leave?")
        } else {
            t!("Leave this view?")
        };
        let block = robotou_core::theme::window_block()
            .border_style(Style::default().fg(Color::Yellow))
            .title(Span::styled(
                format!(" {title} "),
                Style::default().add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let instructions = if unsynced && (self.saving || self.save.is_some()) {
            t!("Unsynced edits may be lost. Esc: stay · c: copy · y: leave.")
        } else if self.offer_copy() {
            t!("Stay is the default: Enter/Esc stay · Tab selects · y leaves · c copies draft.")
        } else {
            t!("Stay is the default: Enter/Esc stay · Tab selects · y leaves.")
        };
        frame.render_widget(
            Paragraph::new(instructions).wrap(Wrap { trim: false }),
            Rect {
                height: inner.height.saturating_sub(buttons.len() as u16 + 1),
                ..inner
            },
        );
        for (choice, rect) in buttons {
            let label = match choice {
                QuitChoice::Stay => t!("Stay"),
                QuitChoice::Copy => t!("Copy draft"),
                QuitChoice::Leave => t!("Leave"),
            };
            let style = if choice == self.quit_choice {
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else if choice == QuitChoice::Leave {
                Style::default().fg(Color::Red)
            } else {
                Style::default()
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(format!("[ {label} ]"), style))),
                rect,
            );
        }
    }
}

fn copy_feedback(copied: Copied) -> String {
    match copied {
        Copied::Internal => t!(
            "Internal copy lost on exit. Esc, then use terminal selection to copy outside robotou."
        ),
        Copied::Terminal => t!("Copy requested. Verify paste outside robotou before leaving."),
        Copied::System => t!("Draft copied. Verify paste outside robotou before leaving."),
    }
}

fn notice_area(screen: Rect) -> Rect {
    let body_height = screen.height.saturating_sub(2);
    let width = screen.width.min(56);
    let height = body_height.min(5);
    Rect::new(
        screen.right().saturating_sub(width),
        screen.y,
        width,
        height,
    )
}

fn quit_layout(screen: Rect, unsynced: bool) -> (Rect, Vec<(QuitChoice, Rect)>) {
    let choices: &[QuitChoice] = if unsynced {
        &[QuitChoice::Stay, QuitChoice::Copy, QuitChoice::Leave]
    } else {
        &[QuitChoice::Stay, QuitChoice::Leave]
    };
    let area = crate::confirm::dialog_area(screen);
    let mut buttons = Vec::new();
    let first_row = area.bottom().saturating_sub(choices.len() as u16 + 1);
    for (index, choice) in choices.iter().enumerate() {
        buttons.push((
            *choice,
            Rect::new(
                area.x.saturating_add(2),
                first_row.saturating_add(index as u16),
                area.width.saturating_sub(4),
                1,
            )
            .intersection(area),
        ));
    }
    (area, buttons)
}

#[cfg(target_os = "linux")]
fn exchange(stream: &mut UnixStream, req: &Request) -> io::Result<Reply> {
    ipc::send(stream, req)?;
    ipc::recv(stream)
}

// Only pure reads are repeatable. An unacknowledged write might have landed;
// never rebase or repeat it without knowing which revision was accepted.
#[cfg(target_os = "linux")]
fn exchange_with_retry(
    stream: &mut UnixStream,
    generation: Generation,
    req: &Request,
    connect: impl FnOnce(&str) -> io::Result<UnixStream>,
) -> io::Result<Reply> {
    match exchange(stream, req) {
        Err(_) if req.edit.is_none() => {
            let mut new = connect(&req.session)?;
            if ipc::recv::<Generation>(&mut new)? != generation {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            *stream = new;
            exchange(stream, req)
        }
        result => result,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn run_peer(name: &str, mut stream: UnixStream) -> anyhow::Result<()> {
    let generation = ipc::recv::<Generation>(&mut stream)?;
    run(name, MAX_TEXT, None, move |req, _| {
        exchange_with_retry(&mut stream, generation, &req, super::connect)
            .map(|reply| (reply, None))
    })
}

pub(super) fn run(
    name: &str,
    limit: usize,
    browser: Option<Browser>,
    mut exchange: impl FnMut(Request, bool) -> io::Result<(Reply, Option<Status>)> + Send + 'static,
) -> anyhow::Result<()> {
    let mut view = View {
        keymap: crate::persist::configured_keymap(&crate::persist::user_config_text()).0,
        browser,
        ..View::default()
    };
    // Verify that we have a live, matching protocol before entering raw mode.
    let (initial, host) = exchange(view.request(name), false)?;
    view.delivered(initial, None, host);
    let (send, requests) = mpsc::sync_channel::<(Request, bool)>(1);
    let (replies, recv) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("session-sync".into())
        .spawn(move || {
            while let Ok((req, save)) = requests.recv() {
                let result = exchange(req, save);
                if replies.send(result).is_err() {
                    break;
                }
            }
        })?;
    term_setup::install_panic_hook();
    let (mut terminal, _guard) = term_setup::enter()?;
    let mut pending = false;
    let mut sent = None;
    let mut next = Instant::now();
    let mut dirty = true;
    loop {
        if let Some(browser) = &mut view.browser {
            dirty |= browser.poll();
        }
        if pending {
            match recv.try_recv() {
                Ok(Ok((reply, host))) => {
                    dirty |= view.switching
                        || view.offline
                        || host != view.host
                        || view.saving
                        || !matches!(reply, Reply::View { text: None, .. } | Reply::Waiting)
                        || sent.is_some();
                    view.delivered(reply, sent.take(), host);
                    pending = false;
                }
                Err(TryRecvError::Empty) => (),
                Ok(Err(error)) => {
                    view.exchange_failed(&error);
                    next = Instant::now() + Duration::from_secs(5);
                    pending = false;
                    dirty = true;
                }
                Err(TryRecvError::Disconnected) => {
                    view.exchange_failed(&io::Error::other("session worker stopped"));
                    pending = false;
                    dirty = true;
                }
            }
        }
        if !pending
            && view.save.is_none()
            && view.opening.is_some()
            && view.documents.len() >= MAX_TABS
        {
            view.switch_error(t!("16 files open. Use F6 or start another view."));
            dirty = true;
        }
        // Do not dispatch a queued save while asking whether to cancel it.
        if view.stopped.is_none()
            && !pending
            && !(view.quitting && view.save.is_some())
            && (view.retry_now || Instant::now() >= next)
        {
            view.retry_now = false;
            let was_switching = view.switching;
            let req = view.request(name);
            dirty |= view.switching != was_switching;
            // A lookup carries no text. Keep the exact text sent before
            // disconnect so edits made while offline remain a separate delta.
            if !view.confirming {
                sent = req.edit.clone();
            }
            dirty |= view.save.is_some();
            let save = view.take_save();
            if view.stopped.is_some() {
                // take_save rejected a stale intent and interrupted a switch.
                dirty = true;
            } else if sent.as_ref().is_some_and(|s| s.len() > limit) {
                view.stop(t!("Edit not accepted. Copy your draft before leaving."));
                dirty = true;
            } else if send.try_send((req, save)).is_err() {
                view.stop(t!("Disconnected. Copy your draft before leaving."));
                dirty = true;
            } else {
                view.outstanding_edit = sent.is_some();
                pending = true;
            }
            next = Instant::now() + Duration::from_millis(90);
        }
        if dirty {
            terminal.draw(|f| view.render(f, name))?;
            dirty = false;
        }
        // Leave subsequent keystrokes in the terminal queue until the target
        // is visible. Don't consume a paste into the old file or an empty view.
        if view.next.is_some() && view.stopped.is_none() {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if event::poll(Duration::from_millis(25))? {
            let ev = event::read()?;
            dirty = !view.draining_switch || matches!(ev, Event::Resize(..));
            if view.handle(ev) {
                break;
            }
        } else {
            // Require an empty terminal input queue before accepting a new Esc.
            view.draining_switch = false;
        }
    }
    Ok(())
}

#[cfg(test)]
mod phase2_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::MouseEvent;
    use ratatui::Terminal;

    fn snapshot(id: u64, text: &str) -> Reply {
        snapshot_with_titles(id, text, "A", "B")
    }

    fn snapshot_with_titles(id: u64, text: &str, first: &str, second: &str) -> Reply {
        Reply::View {
            documents: vec![
                Document {
                    id: 1,
                    title: first.into(),
                },
                Document {
                    id: 2,
                    title: second.into(),
                },
            ],
            id,
            epoch: 1,
            text: Some(text.into()),
        }
    }

    fn screen(view: &mut View, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view.render(frame, "test")).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn quit_warns_for_an_undo_while_the_previous_edit_is_unconfirmed() {
        let mut view = View::default();
        view.receive(snapshot(1, "A"), None);
        view.handle(Event::Paste("B".into()));
        let sent = view.request("work").edit.unwrap();
        view.outstanding_edit = true;
        view.draft.as_mut().unwrap().editor.sync_draft("A").unwrap();
        assert!(view.has_unsynced_draft());
        view.quitting = true;
        assert!(screen(&mut view, 72, 16).contains("lose unsynced edits"));
        assert!(view.quit_choices().contains(&QuitChoice::Copy));
        view.stop("lost acknowledgement".into());
        assert!(view.has_unsynced_draft());
        assert_eq!(sent, "BA");
    }

    #[test]
    fn quitting_distinguishes_a_queued_save_from_an_unconfirmed_write() {
        let mut view = View::default();
        let host = Status {
            dirty: true,
            devices: 2,
            conflict: false,
            ..Status::default()
        };
        view.delivered(snapshot(1, "text"), None, Some(host));
        let key = |c, m| Event::Key(event::KeyEvent::new(KeyCode::Char(c), m));
        view.handle(key('s', KeyModifiers::CONTROL));
        view.handle(key('q', KeyModifiers::ALT));
        assert!(screen(&mut view, 72, 16).contains("cancel the queued save"));
        assert!(!view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        ))));
        assert!(view.take_save());
        view.handle(key('q', KeyModifiers::ALT));
        assert!(screen(&mut view, 72, 16).contains("Save not confirmed"));
        assert!(!view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        ))));
        assert!(!view.quitting);
    }

    #[test]
    fn hosted_save_permission_does_not_follow_new_input_or_a_stale_revision() {
        let mut view = View::default();
        let host = Status {
            dirty: true,
            devices: 2,
            conflict: false,
            ..Status::default()
        };
        view.delivered(snapshot(1, "a"), None, Some(host.clone()));
        let save = || {
            Event::Key(event::KeyEvent::new(
                KeyCode::Char('s'),
                KeyModifiers::CONTROL,
            ))
        };
        view.handle(save());
        view.handle(Event::Paste("later".into()));
        assert!(!view.take_save());
        assert!(view.review_save);
        view.handle(save());
        assert!(view.take_save());
        assert!(!view.take_save());
        view.delivered(
            snapshot(1, "ab"),
            Some("latera".into()),
            Some(Status {
                stale_save: true,
                ..host
            }),
        );
        assert!(view.review_save);
        assert!(!view.take_save());
        assert_eq!(view.request("work").edit.as_deref(), Some("laterab"));
    }

    #[test]
    fn closed_old_poll_does_not_cancel_f6_or_drop_queued_input() {
        let mut view = View::default();
        view.receive(snapshot(1, "a"), None);
        assert_eq!(view.request("test").document, Some(1));
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::F(6),
            KeyModifiers::NONE,
        )));
        view.receive(Reply::Closed, None);
        assert_eq!(view.next, Some(2));
        assert_eq!(view.request("test").document, Some(2));
        view.receive(snapshot(2, "b"), None);
        view.handle(Event::Paste("hello".into()));
        let req = view.request("test");
        assert_eq!(req.document, Some(2));
        assert_eq!(req.edit.as_deref(), Some("hellob"));
        view.receive(Reply::Closed, req.edit);
        assert!(view.stopped.is_some());
        assert_eq!(
            view.draft.as_ref().unwrap().local_edit().as_deref(),
            Some("hellob")
        );
    }

    #[test]
    fn refused_switch_never_redirects_queued_input_to_the_old_draft() {
        let key = |code| Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE));
        for stage in ["pending", "switching", "disconnect"] {
            let mut view = View::default();
            view.receive(snapshot(1, "a"), None);
            view.handle(key(KeyCode::F(6)));
            if stage != "pending" {
                assert_eq!(view.request("test").document, Some(2));
            }
            if stage == "disconnect" {
                view.stop("offline".into());
            } else {
                view.receive(Reply::Refused, None);
            }
            assert!(screen(&mut view, 40, 12).contains("Esc: edit original draft"));
            view.handle(key(KeyCode::Esc));
            view.handle(Event::Paste("queued after Esc".into()));
            assert!(view.switch_failed && !view.has_unsynced_draft());
            view.draining_switch = false;
            view.handle(Event::Paste("wrong file".into()));
            view.handle(key(KeyCode::Char('x')));
            assert_eq!(view.draft.as_ref().unwrap().id, 1);
            assert!(!view.has_unsynced_draft());
            view.handle(key(KeyCode::Esc));
            view.handle(Event::Paste("ok".into()));
            assert_eq!(
                view.draft.as_ref().unwrap().local_edit().as_deref(),
                Some("oka")
            );
        }
    }

    #[test]
    fn switch_wait_names_both_files_even_in_a_small_window() {
        let mut view = View::default();
        view.receive(snapshot(1, "a"), None);
        view.draft.as_mut().unwrap().editor.insert_text("x");
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::F(6),
            KeyModifiers::NONE,
        )));
        let shown = screen(&mut view, 32, 7);
        assert!(shown.contains("A * → B"), "{shown}");
        assert!(
            shown.contains("Syncing") && shown.contains("Input paused"),
            "{shown}"
        );
    }

    #[test]
    fn narrow_switch_footer_keeps_long_cjk_target_tail_and_pause_state() {
        let mut view = View::default();
        view.receive(
            snapshot_with_titles(
                1,
                "a",
                "共同前缀非常非常长的项目-当前甲.txt",
                "共同前缀非常非常长的项目-目标乙.txt",
            ),
            None,
        );
        view.draft.as_mut().unwrap().editor.insert_text("x");
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::F(6),
            KeyModifiers::NONE,
        )));

        use robotou_core::i18n::{with_lang, Lang};
        for lang in Lang::ALL {
            with_lang(lang, || {
                for width in [32, 40, 60] {
                    let shown = screen(&mut view, width, 7);
                    assert!(shown.contains("目标乙.txt"), "{shown}");
                    assert!(
                        shown.contains(&t!("Syncing")) && shown.contains(&t!("Input paused")),
                        "{shown}"
                    );
                }
            });
        }
    }

    #[test]
    fn narrow_switch_footer_keeps_long_english_target_tail_while_switching() {
        let mut view = View::default();
        view.receive(
            snapshot_with_titles(
                1,
                "a",
                "same-very-long-prefix-current-alpha.rs",
                "same-very-long-prefix-target-beta.rs",
            ),
            None,
        );
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::F(6),
            KeyModifiers::NONE,
        )));
        assert_eq!(view.request("long session name").document, Some(2));

        for width in [32, 40, 60] {
            let shown = screen(&mut view, width, 7);
            assert!(shown.contains("target-beta.rs"), "{shown}");
            assert!(
                shown.contains("Switching") && shown.contains("Input paused"),
                "{shown}"
            );
        }
    }

    #[test]
    fn identical_suffixes_do_not_hide_switched_file_names() {
        let a = "alpha-abcdefghijklmnopqrstuvwxyz-2026.txt";
        let b = "bravo-abcdefghijklmnopqrstuvwxyz-2026.txt";
        for width in [32, 40, 60] {
            for (title, prefix) in [(a, "alpha"), (b, "bravo")] {
                let header = document_header("project", title, true, width);
                assert!(
                    header.contains(prefix) && header.ends_with("2026.txt *"),
                    "{header}"
                );
                assert!(UnicodeWidthStr::width(header.as_str()) <= width);
                let pending = switch_header("old", title, false, width);
                assert!(
                    pending.contains(prefix) && pending.ends_with("2026.txt"),
                    "{pending}"
                );
            }
        }
    }

    #[test]
    fn narrow_localized_switch_labels_match_the_actual_input_destination() {
        use robotou_core::i18n::{with_lang, Lang};
        let titles = |id, text| {
            snapshot_with_titles(
                id,
                text,
                "共有の非常に長いファイル名-原甲.txt",
                "共有の非常に長いファイル名-新乙.txt",
            )
        };
        let key = |code| Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE));
        for lang in Lang::ALL {
            with_lang(lang, || {
                for width in [32, 40, 60] {
                    for accepted in [true, false] {
                        let mut view = View::default();
                        view.receive(titles(1, "a"), None);
                        view.handle(key(KeyCode::F(6)));
                        assert_eq!(view.request("test").document, Some(2));
                        assert!(screen(&mut view, width, 12).contains("新乙.txt"));
                        if accepted {
                            view.receive(titles(2, "b"), None);
                        } else {
                            view.receive(Reply::Refused, None);
                            view.handle(Event::Paste("queued".into()));
                            assert!(!view.has_unsynced_draft());
                            view.draining_switch = false;
                            view.handle(key(KeyCode::Esc));
                        }
                        view.handle(Event::Paste("x".into()));
                        let (id, suffix, text) = if accepted {
                            (2, "新乙.txt *", "xb")
                        } else {
                            (1, "原甲.txt *", "xa")
                        };
                        let shown = screen(&mut view, width, 12);
                        assert!(shown.contains(suffix), "{shown}");
                        let draft = view.draft.as_ref().unwrap();
                        assert_eq!(draft.id, id);
                        assert_eq!(draft.local_edit().as_deref(), Some(text));
                    }
                }
            });
        }
    }

    #[test]
    fn stable_footer_keeps_long_cjk_file_tail_after_switch_success() {
        let mut view = View::default();
        view.receive(
            snapshot_with_titles(
                1,
                "a",
                "共同前缀非常非常长的项目-当前甲.txt",
                "共同前缀非常非常长的项目-目标乙.txt",
            ),
            None,
        );
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::F(6),
            KeyModifiers::NONE,
        )));
        assert_eq!(view.request("非常长的会话标题").document, Some(2));
        view.receive(
            snapshot_with_titles(
                2,
                "b",
                "共同前缀非常非常长的项目-当前甲.txt",
                "共同前缀非常非常长的项目-目标乙.txt",
            ),
            None,
        );
        view.draft.as_mut().unwrap().editor.insert_text("x");

        for width in [32, 40, 60] {
            let shown = screen(&mut view, width, 7);
            assert!(shown.contains("目标乙.txt *"), "{shown}");
        }
    }

    #[test]
    fn quit_modal_defaults_to_stay_and_is_usable_in_a_small_window() {
        let mut view = View::default();
        view.receive(snapshot(1, "a"), None);
        view.draft.as_mut().unwrap().editor.insert_text("x");
        view.stop(t!("Disconnected. Copy your draft before leaving."));
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::ALT,
        )));
        let shown = screen(&mut view, 36, 10);
        assert!(shown.contains("lose unsynced edits?"), "{shown}");
        assert!(shown.contains("Copy draft"), "{shown}");
        assert!(!view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        assert!(!view.quitting);

        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::ALT,
        )));
        assert!(!view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        ))));
        assert!(!view.quitting);

        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::ALT,
        )));
        screen(&mut view, 36, 10);
        let (_, buttons) = quit_layout(view.screen, true);
        let stay = buttons[0].1;
        assert!(!view.handle(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: stay.x,
            row: stay.y,
            modifiers: KeyModifiers::NONE,
        })));
        assert!(!view.quitting);

        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::ALT,
        )));
        assert!(view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        ))));
    }

    #[test]
    fn internal_only_copy_warns_before_the_peer_exits() {
        let warning = copy_feedback(Copied::Internal);
        assert!(warning.contains("lost on exit") && warning.contains("terminal selection"));
        assert!(copy_feedback(Copied::Terminal).contains("Verify paste"));
        let mut view = View::default();
        view.receive(snapshot(1, "base"), None);
        view.handle(Event::Paste("change".into()));
        view.quitting = true;
        view.feedback = Some(warning);
        let shown = screen(&mut view, 64, 6);
        assert!(
            shown.contains("lost on exit") && shown.contains("outside robotou"),
            "{shown}"
        );
        assert!(!shown.contains("[ Leave ]"));
        assert!(!view.handle_quit_key(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(!view.handle_quit_key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!view.quitting && view.has_unsynced_draft());
    }

    #[test]
    fn dismissed_disconnect_notice_keeps_the_unsynced_bottom_signal() {
        let mut view = View::default();
        view.receive(snapshot(1, "a"), None);
        view.draft.as_mut().unwrap().editor.insert_text("x");
        view.stop(t!("Disconnected. Copy your draft before leaving."));
        let shown = screen(&mut view, 58, 9);
        assert!(shown.contains("Disconnected"), "{shown}");
        assert!(shown.contains("Unsynced draft"), "{shown}");
        view.handle(Event::Key(event::KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )));
        let dismissed = screen(&mut view, 58, 9);
        assert!(!dismissed.contains("Live recovery"), "{dismissed}");
        assert!(dismissed.contains("Unsynced draft"), "{dismissed}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_reads_reconnect_and_only_to_the_original_owner() {
        let mut req = View::default().request("test");
        let (mut stream, lost) = UnixStream::pair().unwrap();
        drop(lost);
        let (client, mut server) = UnixStream::pair().unwrap();
        ipc::send(&mut server, &[1u8; 16]).unwrap();
        ipc::send(&mut server, &Reply::Waiting).unwrap();
        assert!(matches!(
            exchange_with_retry(&mut stream, [1; 16], &req, |_| Ok(client)),
            Ok(Reply::Waiting)
        ));
        let _: Request = ipc::recv(&mut server).unwrap();
        drop(server);
        let (client, mut server) = UnixStream::pair().unwrap();
        ipc::send(&mut server, &[2u8; 16]).unwrap();
        assert!(exchange_with_retry(&mut stream, [1; 16], &req, |_| Ok(client)).is_err());
        req.edit = Some("unsure".into());
        assert!(exchange_with_retry(&mut stream, [1; 16], &req, |_| panic!(
            "must not replay a write"
        ))
        .is_err());
    }

    #[test]
    fn conflicting_snapshot_preserves_draft_and_edits_typed_during_ack() {
        let mut draft = Draft {
            id: 7,
            epoch: 1,
            base: "abc".into(),
            editor: EditorPane::draft("test", "Xabc"),
        };
        draft.editor.insert_text("Y");
        assert!(draft.receive(2, None, Some("Xabc".into())));
        assert_eq!(draft.local_edit().as_deref(), Some("YXabc"));
        assert!(draft.receive(3, Some("Xabc!".into()), None));
        assert_eq!(draft.local_edit().as_deref(), Some("YXabc!"));
        draft.editor.sync_draft("Zabc!").unwrap();
        assert!(!draft.receive(4, Some("Wabc!".into()), None));
        assert_eq!(draft.local_edit().as_deref(), Some("Zabc!"));
        assert_eq!(draft.epoch, 3);
    }

    #[test]
    fn merges_separate_changes_and_same_point_insertions_but_not_overwrites() {
        assert_eq!(merge("ab", "a中b", "a🚀b").as_deref(), Some("a中🚀b"));
        assert_eq!(merge("a中b", "a文b", "a中b!").as_deref(), Some("a文b!"));
        assert_eq!(merge("a中b", "a中b!", "a文b").as_deref(), Some("a文b!"));
        assert_eq!(merge("ab", "aX", "aY"), None);
        assert_eq!(merge("abcabc", "abc", "Xbcabc"), None);
        assert_eq!(merge("abcabc", "Xbcabc", "abc"), None);
        assert_eq!(merge("中中", "中", "中!中"), None);
    }
}
