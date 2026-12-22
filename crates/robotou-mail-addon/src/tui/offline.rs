//! An isolated, read-only viewer. Cached UIDs are never installed in the
//! live mailbox, passed to the Agent or accepted by a mutation handler.
use super::*;
use robotou_mail::offline::{
    Action, Answer, Client, Cursor, Identity, Listing, Owner, Query, Results, Scope, CACHE_BYTES,
    MAX_RAW, PAGE_SIZE,
};

#[derive(Default)]
pub(super) struct Local {
    pub view: Option<Viewer>,
    writes: Vec<Answer>,
    keeping: Option<Answer>,
}

pub(super) struct Viewer {
    owner: Owner,
    account: String,
    scope: Scope,
    filter: SearchFilter,
    input: Option<String>,
    results: Results,
    pending: Option<Answer>,
    failed: bool,
    clearing: bool,
    cursor: ListCursor,
    reader: Option<ListCursor>,
    drafts: Option<Vec<Listing>>,
    export: Option<(usize, Field)>,
    notice: String,
}

impl MailPane {
    pub(super) fn cache_client(&self) -> Option<Client> {
        Some(Client::new(&self.keyring, self.seen, self.path.as_ref()?))
    }

    pub(super) fn cache_reply(&mut self, index: usize, reply: &Reply) {
        let State::Open(o) = &self.state else { return };
        let Some(b) = o.boxes.get(index) else { return };
        if b.worker.local().is_some() {
            return;
        }
        if let Some(rx) = self.cache_client().and_then(|c| c.observe(&b.owner, reply)) {
            self.offline.writes.push(rx);
        }
    }

    pub(super) fn forget_cached(&mut self, a: &Account) {
        if let Some(client) = self.cache_client() {
            self.offline.writes.push(client.forget(&Owner::from(a)));
        }
    }

    pub(super) fn show_offline(&mut self) {
        let State::Open(o) = &self.state else { return };
        if !matches!(o.view, View::List)
            || self.part != Part::Whole
            || !self.pane_actions_available()
        {
            return;
        }
        let Some(client) = self.cache_client() else {
            return;
        };
        let owner = o.boxes[o.current].owner.clone();
        let pending = Some(client.request(&owner, Action::Page(Query::default())));
        self.offline.view = Some(Viewer {
            owner,
            account: o.vault.accounts[o.current].address.clone(),
            pending,
            scope: Scope::Account,
            filter: SearchFilter::default(),
            input: None,
            results: Results::default(),
            failed: false,
            clearing: false,
            cursor: ListCursor::default(),
            reader: None,
            drafts: None,
            export: None,
            notice: String::new(),
        });
    }

    pub(super) fn show_recovery(&mut self) {
        self.show_offline();
        let State::Open(o) = &self.state else { return };
        let Some(v) = &mut self.offline.view else {
            return;
        };
        v.pending = None;
        let drafts = o.boxes[o.current].worker.local().and_then(|l| l.drafts());
        if let Some(drafts) = drafts {
            v.drafts = Some(drafts);
        } else {
            self.offline.view = None;
            self.warn(t!("Local draft unavailable or changed. Reopen the list."));
        }
    }
    pub(super) fn keep_offline(&mut self, r: &Reading) {
        let Some(client) = self.cache_client() else {
            return;
        };
        let State::Open(o) = &self.state else { return };
        let Some(b) = o.boxes.get(r.account) else {
            return;
        };
        if self.offline.keeping.is_some() {
            return;
        }
        if r.raw.len() > MAX_RAW {
            self.warn(t!("Message exceeds the 12 MiB offline limit."));
            return;
        }
        let message = Identity {
            folder: r.folder.clone(),
            epoch: r.uid_validity,
            uid: r.uid,
        };
        self.offline.keeping = Some(client.request(&b.owner, Action::Keep(message, r.raw.clone())));
        self.say(t!("Saving offline copy…"));
    }
    pub(super) fn poll_offline(&mut self) -> bool {
        let mut completed = false;
        if let Some(rx) = &self.offline.keeping {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                result => {
                    self.offline.keeping = None;
                    if matches!(result, Ok(Some(_))) {
                        self.say(t!("Saved for offline reading."));
                    } else {
                        self.warn(t!(
                            "Offline save failed. Enable caching and refresh the folder first."
                        ));
                    }
                    completed = true;
                }
            }
        }
        if let State::Open(o) = &self.state {
            for b in &o.boxes {
                if let Some(local) = b.worker.local() {
                    self.offline.writes.extend(local.take_sync_writes());
                }
            }
        }
        let mut error = false;
        self.offline.writes.retain(|rx| match rx.try_recv() {
            Err(TryRecvError::Empty) => true,
            Ok(Some(_)) => false,
            _ => {
                error = true;
                false
            }
        });
        if error {
            self.warn(t!("Offline cache update failed; cached mail may be stale."));
        }
        error |= completed;
        let Some(view) = &mut self.offline.view else {
            return error;
        };
        if !matches!(&self.state,State::Open(o) if matches!(o.view,View::List) && o.boxes.get(o.current).is_some_and(|b|b.owner==view.owner))
            || !self.keyring.is_generation_unlocked(self.seen)
        {
            self.offline.view = None;
            return true;
        }
        let Some(rx) = view.pending.as_ref() else {
            return error;
        };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => return error,
            Ok(Some(results)) => {
                view.results = results;
                view.failed = false;
            }
            _ => {
                view.results = Results::default();
                view.failed = true;
            }
        }
        view.pending = None;
        view.cursor = ListCursor::default();
        true
    }

    pub(super) fn offline_key(&mut self, key: KeyEvent) {
        let Some(client) = self.cache_client() else {
            return;
        };
        let Some(v) = self.offline.view.as_mut() else {
            return;
        };
        let code = key.code;
        if let Some((index, mut field)) = v.export.take() {
            if code == KeyCode::Enter {
                v.notice = if v
                    .export_attachment(&client, index, expand_home(field.text.trim()))
                    .is_some()
                {
                    t!("Attachment saved.")
                } else {
                    t!("Cannot save this attachment. Choose an unused path.")
                };
            } else if code != KeyCode::Esc {
                field.key(&key);
                v.export = Some((index, field));
            }
            return;
        }
        if let Some(items) = &mut v.drafts {
            if code == KeyCode::Char('L') {
                self.lock_on_purpose();
                return;
            }
            if v.clearing {
                v.clearing = false;
                if code == KeyCode::Char('y')
                    && key.kind == KeyEventKind::Press
                    && key.modifiers.is_empty()
                {
                    let State::Open(o) = &self.state else { return };
                    let Some(row) = items.get(v.cursor.selected) else {
                        return;
                    };
                    if o.boxes[o.current]
                        .worker
                        .local()
                        .and_then(|l| l.discard(&row.revision))
                        .is_some()
                    {
                        items.remove(v.cursor.selected);
                        v.cursor.clamp(items.len());
                    } else {
                        v.notice = t!("Local draft unavailable or changed. Reopen the list.");
                    }
                }
            } else if code == KeyCode::Esc {
                self.offline.view = None;
            } else if code == KeyCode::Enter && !items.is_empty() {
                let rev = items[v.cursor.selected].revision.clone();
                self.offline.view = None;
                self.recover(rev);
            } else if code == KeyCode::Delete && !items.is_empty() {
                v.clearing = true;
            } else {
                v.cursor.handle_key(&key, items.len());
            }
            return;
        }
        if let Some(input) = &mut v.input {
            match code {
                KeyCode::Esc => v.input = None,
                KeyCode::Enter => {
                    v.filter.query = v.input.take().unwrap_or_default();
                    v.search(&client);
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) && c == 'v' => {
                    if let Some(text) = self.clipboard.get() {
                        v.paste(&text);
                    }
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && input.len() < 512 =>
                {
                    input.push(c)
                }
                _ => {}
            }
            return;
        }
        if code == KeyCode::Char('L') {
            self.lock_on_purpose();
            return;
        }
        if v.clearing {
            v.clearing = false;
            if code == KeyCode::Char('y')
                && key.kind == KeyEventKind::Press
                && key.modifiers.is_empty()
            {
                v.filter = SearchFilter::default();
                v.scope = Scope::Account;
                v.pending = Some(client.request(&v.owner, Action::Disable));
                if let State::Open(o) = &mut self.state {
                    o.boxes[o.current].cached.clear();
                    o.boxes[o.current].startup = None;
                }
            }
            return;
        }
        if let Some(reader) = &mut v.reader {
            if let KeyCode::Char(d @ '1'..='9') = code {
                let index = d as usize - '1' as usize;
                if let Some(name) = v
                    .results
                    .hits
                    .get(v.cursor.selected)
                    .and_then(|h| h.attachments.get(index))
                {
                    v.export = Some((index, Field::line(&safe_file_name(name))));
                }
            } else if code == KeyCode::Esc {
                v.reader = None;
                v.notice.clear();
            } else {
                reader.handle_key(&key, reader.total);
            }
            return;
        }
        if code == KeyCode::Esc {
            if v.pending.is_none() && !v.filter.is_empty() {
                v.filter = SearchFilter::default();
                v.search(&client);
            } else {
                self.offline.view = None;
            }
            return;
        }
        // Allow a new query while the previous filter is being cleared.
        if v.results.enabled && robotou_core::keymap::control(&key, 'f') {
            v.input = Some(String::new());
            return;
        }
        if v.pending.is_none() && code == KeyCode::F(5) {
            v.search(&client);
            return;
        }
        if v.pending.is_some() || v.failed || v.results.stale {
            return;
        }
        if !v.results.enabled {
            if code == KeyCode::Char('y')
                && key.kind == KeyEventKind::Press
                && key.modifiers.is_empty()
            {
                v.pending = Some(client.request(&v.owner, Action::Enable));
                if let State::Open(open) = &self.state {
                    let b = &open.boxes[open.current];
                    if !b.search_active && b.uid_validity != 0 {
                        let page = Reply::List {
                            folder: b.folder.clone(),
                            messages: b.messages.iter().take(200).cloned().collect(),
                            uid_validity: b.uid_validity,
                            total: b.total,
                        };
                        if let Some(rx) = client.observe(&b.owner, &page) {
                            self.offline.writes.push(rx);
                        }
                        if let Some(rx) = v.pending.take() {
                            self.offline.writes.push(rx);
                        }
                        v.search(&client);
                    }
                }
            }
            return;
        }
        let n = v.results.hits.len();
        if v.cursor.handle_key(&key, n) {
            return;
        }
        match code {
            KeyCode::Tab => {
                let State::Open(o) = &self.state else { return };
                v.scope = match &v.scope {
                    Scope::Account => Scope::Folder(o.boxes[o.current].folder.clone()),
                    Scope::Folder(_) => {
                        Scope::Accounts(o.boxes.iter().map(|b| b.owner.clone()).collect())
                    }
                    Scope::Accounts(_) => Scope::Account,
                };
                v.search(&client);
            }
            KeyCode::Char('[' | ']') => {
                let cursor = if code == KeyCode::Char('[') {
                    &v.results.previous
                } else {
                    &v.results.next
                };
                if let Some(cursor) = cursor {
                    v.page(&client, Some(cursor.clone()));
                }
            }
            KeyCode::Char('D') if !matches!(v.scope, Scope::Accounts(_)) => v.clearing = true,
            KeyCode::Enter if n > 0 => v.read(&client),
            KeyCode::Char('!' | '*' | '@') => {
                match code {
                    KeyCode::Char('!') => v.filter.unread_only ^= true,
                    KeyCode::Char('*') => v.filter.starred_only ^= true,
                    KeyCode::Char('@') => v.filter.has_attachment ^= true,
                    _ => {}
                }
                v.search(&client);
            }
            _ => {}
        }
    }
}

impl Viewer {
    fn raw(&self, client: &Client) -> Option<Vec<u8>> {
        let h = self.results.hits.get(self.cursor.selected)?;
        let message = Identity {
            folder: h.folder.clone(),
            epoch: h.epoch,
            uid: h.summary.uid,
        };
        client
            .request(&h.owner, Action::Raw(message))
            .recv()
            .ok()??
            .raw
    }
    fn read(&mut self, client: &Client) {
        self.reader = Some(ListCursor::default());
        if self
            .results
            .hits
            .get(self.cursor.selected)
            .is_some_and(|h| h.complete && h.body.is_none())
        {
            if let Some(raw) = self.raw(client) {
                let parsed = message::parse(&raw);
                self.results.hits[self.cursor.selected].body = Some(robotou_mail::offline::Body {
                    participants: String::new(),
                    text: parsed.text,
                });
            } else {
                self.notice = t!("Offline copy unavailable. Download again.");
            }
        }
    }
    fn export_attachment(&self, client: &Client, index: usize, path: PathBuf) -> Option<()> {
        use std::io::Write;
        let bytes = message::attachment(&self.raw(client)?, index)?;
        let mut file = std::fs::File::create_new(path).ok()?;
        file.write_all(&bytes).ok()?;
        file.sync_all().ok()
    }
    fn search(&mut self, client: &Client) {
        self.page(client, None);
    }
    fn page(&mut self, client: &Client, cursor: Option<Cursor>) {
        self.pending = Some(client.request(
            &self.owner,
            Action::Page(Query {
                filter: self.filter.clone(),
                scope: self.scope.clone(),
                cursor,
            }),
        ));
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some((_, field)) = &mut self.export {
            field.paste(text);
            return;
        }
        if let Some(input) = &mut self.input {
            for c in text.chars().filter(|c| !c.is_control()) {
                if input.len() >= 512 {
                    break;
                }
                input.push(c);
            }
        }
    }

    pub(super) fn mouse(&mut self, ev: MouseEvent, double: bool, client: Option<&Client>) {
        if self.drafts.is_some() || self.export.is_some() {
            return;
        }
        if self.input.is_some() || self.pending.is_some() || self.clearing {
            return;
        }
        if let Some(r) = &mut self.reader {
            match ev.kind {
                MouseEventKind::ScrollDown => {
                    r.selected = (r.selected + WHEEL_STEP).min(r.total.saturating_sub(1))
                }
                MouseEventKind::ScrollUp => r.selected = r.selected.saturating_sub(WHEEL_STEP),
                _ => {}
            }
        } else {
            let rows = rows_from(3, self.results.hits.len());
            if matches!(ev.kind, MouseEventKind::Down(_)) && ev.row < 3 {
                return;
            }
            if self.cursor.mouse(&ev, double, &rows) == Some(ListMouse::Activate) {
                if let Some(c) = client {
                    self.read(c);
                }
            }
        }
    }

    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        use ratatui::widgets::{Clear, Paragraph, Widget, Wrap};
        Clear.render(area, buf);
        if let Some(items) = &self.drafts {
            let help = if self.clearing {
                t!("Delete this local draft? y confirms · Esc cancels")
            } else if !self.notice.is_empty() {
                self.notice.clone()
            } else {
                t!("Enter Recover as new · Delete · Esc Back · L Lock")
            };
            let mut rows = vec![
                Line::raw(format!("{} · {}", tr("Local drafts"), self.account)),
                Line::raw(help),
            ];
            if items.is_empty() {
                rows.push(Line::raw(t!("No local drafts.")));
            }
            rows.extend(super::recovery::draft_rows(items));
            render_rows(area, buf, rows, 2 + self.cursor.selected, &mut self.cursor);
            return;
        }
        if let Some((_, field)) = &self.export {
            let mut rows = vec![Line::raw(t!(
                "Save attachment to a new file · Enter Save · Esc Cancel"
            ))];
            rows.extend(field.draw(true));
            Paragraph::new(rows)
                .wrap(Wrap { trim: false })
                .render(area, buf);
            return;
        }
        let data = &self.results;
        let prompt = if self.pending.is_some() {
            Some(t!("Reading encrypted cache…"))
        } else if self.failed {
            Some(t!(
                "Offline cache unavailable. Check the vault and disk. Esc: back"
            ))
        } else if data.stale {
            Some(t!("Cached mail changed. Press g to restart the search."))
        } else if self.clearing {
            Some(t!(
                "Clear cached mail and disable caching for this account? y: confirm · Esc: cancel"
            ))
        } else if !data.enabled {
            Some(t!("Enable encrypted offline mail for this account? Saves recent headers, previews and opened text, not attachments. y: enable · Esc: cancel"))
        } else {
            None
        };
        if let Some(p) = prompt {
            Paragraph::new(format!("{}\n{p}", self.account))
                .wrap(Wrap { trim: false })
                .render(area, buf);
            return;
        }
        if let Some(reader) = &mut self.reader {
            let Some(hit) = data.hits.get(self.cursor.selected) else {
                return;
            };
            let mut rows = vec![
                Line::styled(
                    t!("Offline · read-only · Esc: back"),
                    Style::default().fg(Color::Cyan),
                ),
                Line::raw(hit.account.clone()),
                Line::raw(hit.summary.subject.clone()),
                Line::raw(hit.summary.from.clone()),
            ];
            if !self.notice.is_empty() {
                rows.push(Line::raw(self.notice.clone()));
            }
            if hit.complete {
                for (i, name) in hit.attachments.iter().enumerate() {
                    rows.push(Line::raw(format!(
                        "{} · {} · {}",
                        i + 1,
                        tr("save attachment"),
                        name
                    )));
                }
            } else if hit.summary.has_attachments {
                rows.push(Line::raw(t!("Attachments not downloaded.")));
            }
            if let Some(body) = &hit.body {
                rows.extend(wrap_body(&body.participants, area.width));
                rows.push(Line::default());
                rows.extend(wrap_body(&body.text, area.width));
            } else {
                rows.push(Line::raw(t!("Body not cached · preview only")));
                if let Some(text) = &hit.summary.preview.text {
                    rows.extend(wrap_body(text, area.width));
                }
            }
            reader.page = area.height as usize;
            reader.total = rows.len().saturating_sub(reader.page).saturating_add(1);
            reader.clamp(reader.total);
            render_text(
                area,
                buf,
                rows.into_iter()
                    .skip(reader.selected)
                    .take(reader.page)
                    .collect(),
            );
            return;
        }
        let flags = format!(
            "{}{}{}",
            if self.filter.unread_only { "!" } else { "" },
            if self.filter.starred_only { "*" } else { "" },
            if self.filter.has_attachment { "@" } else { "" }
        );
        let help = t!(
            "Ctrl+F Search · Tab Scope · [ ] Pages · !/*/@ Filters · Enter Read · F5 Reload · Esc Back"
        );
        let scope = match &self.scope {
            Scope::Account => self.account.clone(),
            Scope::Folder(folder) => robotou_mail::imap::utf7_decode(folder),
            Scope::Accounts(_) => t!("All cached accounts"),
        };
        let clear = if matches!(self.scope, Scope::Accounts(_)) {
            String::new()
        } else {
            t!("D Clear")
        };
        let mut rows = vec![
            Line::styled(
                t!(
                    "Offline · cached only · Matches: {n} · Headers: {h}/{t} · Bodies: {b}",
                    n = data.matches,
                    h = data.headers,
                    t = data.known,
                    b = data.bodies
                ),
                Style::default().fg(Color::Cyan),
            ),
            Line::raw(format!("{help}  {clear}")),
            Line::raw(format!(
                "{} / {} · {scope} · {flags} · {} / {} MiB · / {}{}",
                data.page.max(1),
                data.matches.div_ceil(PAGE_SIZE).max(1),
                data.bytes.div_ceil(1024 * 1024),
                CACHE_BYTES / (1024 * 1024),
                self.input.as_ref().unwrap_or(&self.filter.query),
                if self.input.is_some() { "▏" } else { "" }
            )),
        ];
        if data.hits.is_empty() {
            rows.push(Line::raw(t!("No cached matches")));
            Paragraph::new(rows).render(area, buf);
            return;
        }
        let skip = area.height.min(3);
        let list = Rect::new(area.x, area.y + skip, area.width, area.height - skip);
        Paragraph::new(rows).render(Rect::new(area.x, area.y, area.width, skip), buf);
        let rows = data
            .hits
            .iter()
            .map(|hit| {
                Line::raw(format!(
                    "{} {}[{}] {} · {} · {}",
                    if hit.body.is_some() { "●" } else { "○" },
                    if matches!(self.scope, Scope::Accounts(_)) {
                        format!("{} ", hit.account)
                    } else {
                        String::new()
                    },
                    robotou_mail::imap::utf7_decode(&hit.folder),
                    hit.summary.subject,
                    hit.summary.from,
                    hit.synced_utc()
                ))
            })
            .collect();
        render_rows(list, buf, rows, self.cursor.selected, &mut self.cursor);
    }
}
