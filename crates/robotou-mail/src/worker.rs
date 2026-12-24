//! One thread per account that does its network work: it keeps the IMAP session open between
//! requests, connects again when it broke, refreshes OAuth2 tokens, and answers on a channel the
//! pane reads when it draws.

mod service;
pub(crate) mod watch;
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use crate::account::Account;
use crate::compose::Draft;
use crate::imap::{Folder, Imap};
use crate::message::{self, Message, SearchFilter, Summary};
use crate::{credentials, smtp, Credentials, MailError};

/// Work for an account's thread.
#[derive(Debug, Clone)]
pub enum Request {
    Folders,
    /// The newest `count` messages of `folder`.
    List {
        folder: String,
        count: u32,
    },
    /// A bounded, exclusive history cursor; never used for search.
    Older {
        folder: String,
        epoch: u32,
        before: u32,
        id: u64,
    },
    /// Message `uid` of `folder`, which is then marked read.
    Read {
        folder: String,
        /// The folder's UIDVALIDITY the message was listed under; a reset folder refuses it.
        /// `None` when it was not listed (a jump to a message of another folder).
        uid_validity: Option<u32>,
        uid: u32,
    },
    /// Strictly read-only fetch of message `uid` in `folder` (`BODY.PEEK[]`), never mutating
    /// `\Seen` or any other flag.
    Peek {
        folder: String,
        /// The folder's UIDVALIDITY the message was listed under; a reset folder refuses it.
        uid_validity: Option<u32>,
        uid: u32,
    },
    SetFlag {
        batch: Option<u64>,
        folder: String,
        uid_validity: u32,
        uids: Vec<u32>,
        flag: String,
        on: bool,
    },
    /// To `trash` (deleted for good when `None` or the same folder).
    Delete {
        batch: Option<u64>,
        folder: String,
        uid_validity: u32,
        uids: Vec<u32>,
        trash: Option<String>,
    },
    Move {
        /// Resolve a display name and create a missing folder for one confirmed category.
        ensure_category: bool,
        junk: Option<crate::junk::Classification>,
        batch: Option<u64>,
        folder: String,
        uid_validity: u32,
        uids: Vec<u32>,
        to: String,
    },
    /// Sends `draft`, then keeps a copy in `sent` (when the server does not do it itself).
    Send {
        draft: Draft,
        sent: Option<String>,
    },
    /// Searches `folder` using `filter`, returning up to `limit` newest matching messages.
    Search {
        folder: String,
        filter: SearchFilter,
        limit: u32,
    },
    /// Saves `draft` to `drafts_folder`, optionally replacing an earlier `(uid_validity, uid)`.
    SaveDraft {
        drafts_folder: String,
        draft: Draft,
        replace_uid: Option<(u32, u32)>,
    },
    /// Creates a new mailbox folder.
    CreateFolder {
        name: String,
    },
    /// Renames a mailbox folder.
    RenameFolder {
        from: String,
        to: String,
    },
    /// Deletes a mailbox folder (refuses INBOX).
    DeleteFolder {
        name: String,
    },
    /// Permanently removes every message in `folder` (intended for Trash/Spam).
    EmptyFolder {
        folder: String,
    },
}

/// An answer from an account's thread.
#[derive(Debug)]
pub enum Reply {
    Older {
        folder: String,
        epoch: u32,
        before: u32,
        id: u64,
        messages: Vec<Summary>,
        total: u32,
        more: bool,
    },
    /// Authoritative count after a change to read flags or membership.
    InboxCount {
        epoch: u32,
        unread: u32,
    },
    /// TUI-only INBOX snapshots, never delivered to Agent/Web clients.
    Inbox {
        folder: String,
        messages: Vec<Summary>,
        total: u32,
        uid_validity: u32,
        unread: Option<u32>,
        push: bool,
    },
    Folders(Vec<Folder>),
    List {
        folder: String,
        messages: Vec<Summary>,
        total: u32,
        uid_validity: u32,
    },
    Search {
        folder: String,
        filter: SearchFilter,
        messages: Vec<Summary>,
        total: u32,
        uid_validity: u32,
        truncated: bool,
        examined: u32,
    },
    Read {
        folder: String,
        uid_validity: Option<u32>,
        uid: u32,
        raw: Vec<u8>,
        message: Box<Message>,
    },
    /// A flag set, message deleted/moved, or folder created/renamed/deleted.
    Done(Request),
    DraftSaved {
        folder: String,
        uid_validity: Option<u32>,
        uid: Option<u32>,
    },
    FolderEmptied {
        folder: String,
        removed: u32,
    },
    Sent {
        /// Keeping the copy in the sent folder failed (the mail itself went).
        not_kept: Option<MailError>,
    },
    /// The account's tokens changed: keep it in the vault.
    Account(Box<Account>),
    Failed {
        request: Request,
        error: MailError,
    },
}

impl Reply {
    /// A successful operation can have concurrent effects on other clients.
    /// Invalidate locally; don't infer a new count by subtracting visible rows.
    pub fn changes_inbox_count(&self) -> bool {
        let inbox = |s: &str| s.eq_ignore_ascii_case("INBOX");
        match self {
            Self::Read { folder, .. } | Self::FolderEmptied { folder, .. } => inbox(folder),
            Self::Done(Request::SetFlag { folder, flag, .. }) => inbox(folder) && flag == "\\Seen",
            Self::Done(Request::Delete { folder, trash, .. }) => {
                inbox(folder) || trash.as_deref().is_some_and(inbox)
            }
            Self::Done(Request::Move { folder, to, .. }) => inbox(folder) || inbox(to),
            _ => false,
        }
    }
}

struct QueuedRequest {
    outgoing: Option<(crate::outbox::Receipt, Arc<service::Service>)>,
    route: Option<Arc<service::Route>>,
    reports: Vec<Sender<bool>>,
    request: Request,
    background: bool,
}

/// The thread of one account.
pub struct Worker {
    route: Option<Arc<service::Route>>,
    service: Option<Arc<service::Service>>,
    tx: Sender<Option<QueuedRequest>>,
    control: watch::Control,
    rx: Receiver<Reply>,
}

impl Worker {
    pub fn spawn(account: Account) -> Self {
        Self::start(account, false)
    }
    pub fn mailbox(account: Account) -> Self {
        Self::start(account, true)
    }
    fn start(account: Account, counts: bool) -> Self {
        let (tx, requests) = channel();
        let control = watch::Control::default();
        let signal = control.clone();
        let (replies, rx) = channel::<Reply>();
        thread::Builder::new()
            .name(format!("mail {}", account.address))
            .spawn(move || {
                run(
                    account,
                    requests,
                    replies,
                    signal,
                    counts,
                    std::sync::Weak::new(),
                )
            })
            .expect("a thread starts");
        Self {
            tx,
            rx,
            control,
            route: None,
            service: None,
        }
    }
    fn queue(&self, item: QueuedRequest) -> bool {
        if self.route.as_ref().is_some_and(|r| !r.valid()) {
            return false;
        }
        let sent = self.tx.send(Some(item)).is_ok();
        self.control.interrupt();
        sent
    }

    /// Accept one real queue submission, then drop the reply channel without acknowledging it.
    #[cfg(feature = "testing")]
    pub fn disconnect_after_submission() -> (Self, thread::JoinHandle<Request>) {
        let (tx, requests) = channel::<Option<QueuedRequest>>();
        let (replies, rx) = channel::<Reply>();
        let handle = thread::spawn(move || {
            let item = requests.recv().unwrap().expect("test request submitted");
            drop(requests);
            drop(replies);
            item.request
        });
        (
            Self {
                tx,
                rx,
                control: watch::Control::default(),
                route: None,
                service: None,
            },
            handle,
        )
    }

    /// Queues an interactive `request`; false when the thread has ended.
    pub fn send(&self, request: Request) -> bool {
        if self.service.is_some() {
            if let Request::Send { draft, sent } = request {
                return self.submit(&draft, sent, None, None).is_some();
            }
        }
        self.queue(QueuedRequest {
            outgoing: None,
            route: self.route.clone(),
            request,
            background: false,
            reports: vec![],
        })
    }

    /// Queues a low-priority background refresh `request` (such as periodic `List`/`Folders`).
    ///
    /// Interactive requests sent via [`Worker::send`] always run ahead of queued background
    /// refreshes, and duplicate pending background `Folders`/`List` refreshes are coalesced.
    pub fn send_background(&self, request: Request) -> bool {
        if matches!(request, Request::Send { .. }) {
            return false;
        }
        self.queue(QueuedRequest {
            outgoing: None,
            route: self.route.clone(),
            request,
            background: true,
            reports: vec![],
        })
    }

    /// The next answer, if one is ready.
    pub fn try_recv(&self) -> Option<Reply> {
        self.rx.try_recv().ok()
    }

    /// Waits for the next answer (tests).
    pub fn recv(&self) -> Option<Reply> {
        if self.service.is_some() {
            return self.shared_recv();
        }
        self.rx.recv().ok()
    }

    /// Waits up to `timeout` while preserving timeout versus worker-disconnection diagnostics.
    #[cfg(any(test, feature = "testing"))]
    pub fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<Reply, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

/// Whether the server keeps sent mail itself (so a copy would be a duplicate).
fn server_keeps_sent(account: &Account) -> bool {
    let host = account.smtp.host.to_ascii_lowercase();
    host.ends_with("gmail.com") || host.ends_with("outlook.com") || host.ends_with("office365.com")
}

struct State {
    contacts: std::sync::Weak<crate::contacts::Book>,
    account: Account,
    imap: Option<Imap>,
    replies: Sender<Reply>,
}

impl State {
    fn credentials(&mut self) -> Result<Credentials, MailError> {
        let (c, changed) = credentials(&mut self.account)?;
        if changed {
            let _ = self
                .replies
                .send(Reply::Account(Box::new(self.account.clone())));
        }
        Ok(c)
    }

    /// Runs a safe read on the IMAP session, connecting first if need be, and once more on a new
    /// connection when the old one broke.
    fn with_imap<T>(
        &mut self,
        mut f: impl FnMut(&mut Imap) -> Result<T, MailError>,
    ) -> Result<T, MailError> {
        for attempt in 0..2 {
            if self.imap.is_none() {
                let c = self.credentials()?;
                let mut imap = Imap::connect(&self.account.imap, &c)?;
                imap.contacts = self.contacts.clone();
                self.imap = Some(imap);
            }
            let imap = self.imap.as_mut().expect("just connected");
            match f(imap) {
                Err(e) if attempt == 0 && e.is_connection() => self.imap = None,
                other => return other,
            }
        }
        unreachable!("the second attempt returns")
    }

    /// Runs a mutation exactly once. A connection failure while the operation is in progress may
    /// mean the server applied it but its response was lost, so the worker reports a typed unknown
    /// outcome instead of reconnecting and replaying it.
    fn with_imap_mutation<T>(
        &mut self,
        operation: &'static str,
        f: impl FnOnce(&mut Imap) -> Result<T, MailError>,
    ) -> Result<T, MailError> {
        if self.imap.is_none() {
            let c = self.credentials()?;
            let mut imap = Imap::connect(&self.account.imap, &c)?;
            imap.contacts = self.contacts.clone();
            self.imap = Some(imap);
        }
        let result = f(self.imap.as_mut().expect("just connected"));
        match result {
            Err(MailError::ImapOutcomeUncertain(detail))
            | Err(MailError::ImapMutationPartiallyCompleted(detail)) => {
                self.imap = None;
                Err(MailError::unknown_outcome(operation, detail))
            }
            other => other,
        }
    }

    fn handle(&mut self, request: Request, route: Option<&service::Route>) -> Reply {
        let result = match &request {
            Request::Folders => self.with_imap(|i| i.folders()).map(Reply::Folders),
            Request::Older {
                folder,
                epoch,
                before,
                id,
            } => self.with_imap(|i| i.older(folder, *epoch, *before)).map(
                |(messages, total, more)| Reply::Older {
                    folder: folder.clone(),
                    epoch: *epoch,
                    before: *before,
                    id: *id,
                    messages,
                    total,
                    more,
                },
            ),
            Request::List { folder, count } => {
                self.with_imap(|i| i.list(folder, *count))
                    .map(|(messages, total, uid_validity)| Reply::List {
                        folder: folder.clone(),
                        messages,
                        total,
                        uid_validity,
                    })
            }
            Request::Read {
                folder,
                uid_validity,
                uid,
            } => self
                .with_imap_mutation("mark message read", |i| {
                    if let Some(expected) = uid_validity {
                        i.require_uid_validity(folder, *expected)?;
                    }
                    let raw = i.read_with_peek(folder, *uid, true)?;
                    let resolved = uid_validity.or_else(|| i.selected_uid_validity(folder));
                    Ok((raw, resolved))
                })
                .map(|(raw, resolved_validity)| Reply::Read {
                    folder: folder.clone(),
                    uid_validity: resolved_validity,
                    uid: *uid,
                    message: Box::new(message::parse(&raw)),
                    raw,
                }),
            Request::Peek {
                folder,
                uid_validity,
                uid,
            } => self
                .with_imap(|i| {
                    if let Some(expected) = uid_validity {
                        i.require_uid_validity(folder, *expected)?;
                    }
                    let raw = i.peek(folder, *uid)?;
                    let resolved = uid_validity.or_else(|| i.selected_uid_validity(folder));
                    Ok((raw, resolved))
                })
                .map(|(raw, resolved_validity)| Reply::Read {
                    folder: folder.clone(),
                    uid_validity: resolved_validity,
                    uid: *uid,
                    message: Box::new(message::parse(&raw)),
                    raw,
                }),
            Request::SetFlag {
                folder,
                uid_validity,
                uids,
                flag,
                on,
                ..
            } => self
                .with_imap_mutation("set message flag", |i| {
                    i.require_uid_validity(folder, *uid_validity)?;
                    i.set_flags(folder, uids, flag, *on)
                })
                .map(|_| Reply::Done(request.clone())),
            Request::Delete {
                folder,
                uid_validity,
                uids,
                trash,
                ..
            } => self
                .with_imap_mutation("delete message", |i| {
                    i.require_uid_validity(folder, *uid_validity)?;
                    i.delete_many(folder, uids, trash.as_deref())
                })
                .map(|_| Reply::Done(request.clone())),
            Request::Move {
                folder,
                uid_validity,
                uids,
                to,
                junk: Some(mode),
                ..
            } => self
                .with_imap_mutation("classify message", |i| {
                    i.classify(folder, *uid_validity, uids, to, mode.spam, || {
                        // Re-read the mapping after LIST and SELECT. A folder
                        // from a stale preview cannot become a user mapping.
                        let Some(r) = route else { return Some(None) };
                        let mapping = r.local()?.junk_folder()?;
                        r.valid().then_some(mapping)
                    })
                })
                .map(|keywords| {
                    let mut done = request.clone();
                    if let Request::Move {
                        junk: Some(ref mut mode),
                        ..
                    } = done
                    {
                        mode.keywords = keywords;
                    }
                    Reply::Done(done)
                }),
            Request::Move {
                ensure_category: true,
                folder,
                uid_validity,
                uids,
                to,
                ..
            } => self
                .with_imap_mutation("move message", |i| {
                    if uids.len() != 1 || uids[0] == 0 || *uid_validity == 0 {
                        return Err(MailError::MailboxChanged);
                    }
                    i.require_uid_validity(folder, *uid_validity)?;
                    let target = i.ensure_filing_target(to)?;
                    i.require_uid_validity(folder, *uid_validity)?;
                    i.move_many(folder, uids, &target)?;
                    Ok(target)
                })
                .map(|target| {
                    let mut done = request.clone();
                    if let Request::Move { to, .. } = &mut done {
                        *to = target;
                    }
                    Reply::Done(done)
                }),
            Request::Move {
                folder,
                uid_validity,
                uids,
                to,
                ..
            } => self
                .with_imap_mutation("move message", |i| {
                    i.require_uid_validity(folder, *uid_validity)?;
                    i.move_many(folder, uids, to)
                })
                .map(|_| Reply::Done(request.clone())),
            // Only isolated transport fixtures have no vault. All live
            // accounts are admitted by the durable queue in run().
            #[cfg(any(test, feature = "testing"))]
            Request::Send { draft, sent } => self.send_mail(draft, sent.as_deref()),
            #[cfg(not(any(test, feature = "testing")))]
            Request::Send { .. } => Err(MailError::Smtp("outbox required".into())),
            Request::Search {
                folder,
                filter,
                limit,
            } => self.with_imap(|i| i.search(folder, filter, *limit)).map(
                |(messages, total, uid_validity, truncated, examined)| Reply::Search {
                    folder: folder.clone(),
                    filter: filter.clone(),
                    messages,
                    total,
                    uid_validity,
                    truncated,
                    examined,
                },
            ),
            Request::SaveDraft {
                drafts_folder,
                draft,
                replace_uid,
            } => self.save_draft(drafts_folder, draft, *replace_uid),
            Request::CreateFolder { name } => self
                .with_imap_mutation("create folder", |i| i.create_folder(name))
                .map(|_| Reply::Done(request.clone())),
            Request::RenameFolder { from, to } => self
                .with_imap_mutation("rename folder", |i| i.rename_folder(from, to))
                .map(|_| Reply::Done(request.clone())),
            Request::DeleteFolder { name } => self
                .with_imap_mutation("delete folder", |i| i.delete_folder(name))
                .map(|_| Reply::Done(request.clone())),
            Request::EmptyFolder { folder } => self
                .with_imap_mutation("empty folder", |i| i.empty_folder(folder))
                .map(|removed| Reply::FolderEmptied {
                    folder: folder.clone(),
                    removed,
                }),
        };
        result.unwrap_or_else(|error| Reply::Failed { request, error })
    }

    fn save_draft(
        &mut self,
        drafts_folder: &str,
        draft: &Draft,
        replace_uid: Option<(u32, u32)>,
    ) -> Result<Reply, MailError> {
        let raw = draft
            .build_draft(&self.account.display_name, &self.account.address)
            .map_err(MailError::Compose)?;
        let (uid_validity, uid) = self.with_imap_mutation("save draft", |i| {
            i.save_draft(drafts_folder, &raw, replace_uid)
        })?;
        Ok(Reply::DraftSaved {
            folder: drafts_folder.to_string(),
            uid_validity,
            uid,
        })
    }

    #[cfg(any(test, feature = "testing"))]
    fn send_mail(&mut self, draft: &Draft, sent: Option<&str>) -> Result<Reply, MailError> {
        let recipients = draft.recipients().map_err(MailError::Compose)?;
        let raw = draft
            .build(&self.account.display_name, &self.account.address)
            .map_err(MailError::Compose)?;
        self.deliver(
            crate::outbox::Envelope {
                raw: zeroize::Zeroizing::new(raw),
                recipients,
                sent: sent.map(str::to_owned),
                to: draft.to.clone(),
                cc: draft.cc.clone(),
            },
            |_| true,
        )
    }

    fn deliver(
        &mut self,
        envelope: crate::outbox::Envelope,
        allowed: impl FnOnce(&Account) -> bool,
    ) -> Result<Reply, MailError> {
        let crate::outbox::Envelope {
            raw,
            recipients,
            sent,
            to,
            cc,
        } = envelope;
        let c = self.credentials()?;
        if !allowed(&self.account) {
            return Err(MailError::Smtp("check outbox before sending".into()));
        }
        smtp::send(
            &self.account.smtp,
            &c,
            &self.account.address,
            &recipients,
            &raw,
        )?;
        if let Some(book) = self.contacts.upgrade() {
            let now = chrono::Utc::now().timestamp_millis();
            let mailboxes = [&to, &cc]
                .into_iter()
                .flat_map(|field| crate::compose::parse_addresses(field).unwrap_or_default());
            book.learn(mailboxes.map(|m| (m, now)), true);
        }
        let not_kept = match sent.as_deref() {
            Some(folder) if !server_keeps_sent(&self.account) => self
                .with_imap_mutation("keep sent copy", |i| i.append(folder, &raw))
                .err(),
            _ => None,
        };
        Ok(Reply::Sent { not_kept })
    }
}

fn push_background(queue: &mut VecDeque<QueuedRequest>, mut item: QueuedRequest) {
    for existing in queue.iter_mut() {
        if !service::same(&item.route, &existing.route) {
            continue;
        }
        match (&mut existing.request, &item.request) {
            (Request::Folders, Request::Folders) => {}
            (
                Request::List { folder, count },
                Request::List {
                    folder: other,
                    count: next,
                },
            ) if folder == other => *count = *next,
            _ => continue,
        }
        existing.reports.append(&mut item.reports);
        return;
    }
    queue.push_back(item);
}

impl Worker {
    /// The scheduler sees only success/failure of this exact background request.
    pub fn track_refresh(&self, folder: String, count: u32) -> Receiver<bool> {
        let (tx, rx) = channel();
        let _ = self.queue(QueuedRequest {
            outgoing: None,
            route: self.route.clone(),
            request: Request::List { folder, count },
            background: true,
            reports: vec![tx],
        });
        rx
    }
}

fn run(
    account: Account,
    requests: Receiver<Option<QueuedRequest>>,
    replies: Sender<Reply>,
    control: watch::Control,
    counts: bool,
    contacts: std::sync::Weak<crate::contacts::Book>,
) {
    let mut monitor = watch::Monitor::default();
    let mut recount: Option<(Sender<Reply>, Option<Arc<service::Route>>)> = None;
    let mut state = State {
        contacts,
        account,
        imap: None,
        replies: replies.clone(),
    };
    // One bounded warm page belongs to this account worker, not to the UI
    // or a global address/UID map. Manual refresh always goes to the server.
    let mut warm: Option<(String, u32, Vec<Summary>)> = None;
    let mut interactive = VecDeque::new();
    let mut background = VecDeque::new();
    loop {
        control.reset();
        while let Ok(item) = requests.try_recv() {
            let Some(item) = item else { continue };
            if item.background {
                push_background(&mut background, item);
            } else {
                interactive.push_back(item);
            }
        }
        if interactive.is_empty() && background.is_empty() {
            if let Some((replies, route)) = recount.take() {
                if route.as_ref().is_some_and(|r| !r.valid()) {
                    continue;
                }
                if let Some(imap) = &mut state.imap {
                    let status = imap.unseen("INBOX");
                    if let Some(local) = route.as_ref().and_then(|r| r.local()) {
                        local.status("INBOX", status.as_ref().ok().copied().flatten());
                    }
                    match status {
                        Ok(Some((epoch, _, unread))) => {
                            if route.as_ref().is_none_or(|r| r.counts) {
                                let _ = replies.send(Reply::InboxCount { epoch, unread });
                            }
                        }
                        Err(err) if err.is_connection() => {
                            state.imap = None;
                            monitor.disconnected(&control);
                        }
                        _ => {}
                    }
                }
                continue;
            }
            if monitor.wait(&mut state, &mut warm, &control) {
                continue;
            }
            let next = if let Some(delay) = monitor.delay(&control) {
                match requests.recv_timeout(delay) {
                    Ok(job) => Ok(job),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                }
            } else {
                requests.recv()
            };
            match next {
                Ok(Some(item)) if item.background => push_background(&mut background, item),
                Ok(Some(item)) => interactive.push_back(item),
                Ok(None) => {}
                Err(_) => break,
            }
            continue;
        }
        let next = interactive.pop_front().or_else(|| background.pop_front());
        let Some(request) = next else {
            continue;
        };
        let counts = request.route.as_ref().map_or(counts, |r| r.counts);
        let replies = request.route.as_ref().map_or(&replies, |r| &r.replies);
        let scheduled = request
            .outgoing
            .as_ref()
            .is_some_and(|(ticket, _)| ticket.scheduled());
        if request.route.as_ref().is_some_and(|r| !r.valid()) {
            if scheduled {
                continue;
            }
            let _ = replies.send(Reply::Failed {
                request: request.request,
                error: MailError::SignIn("locked".into()),
            });
            continue;
        }
        state.replies = replies.clone();
        let peek = matches!(request.request, Request::Peek { .. });
        let list = match &request.request {
            Request::List { folder, count }
                if request.route.is_some() || (counts && folder.eq_ignore_ascii_case("INBOX")) =>
            {
                Some((folder.clone(), *count))
            }
            _ => None,
        };
        let automation = list
            .as_ref()
            .filter(|(name, count)| *count > 1 && name.eq_ignore_ascii_case("INBOX"))
            .and_then(|_| request.route.as_ref()?.local())
            .and_then(|l| Some((l.automation_token()?, l)));
        let mut reply = match (&request.request, &warm) {
            (Request::List { folder, count }, Some((previous, epoch, rows)))
                if request.background && previous == folder && *count <= 200 =>
            {
                match state.with_imap(|i| i.refresh_page(folder, *count, *epoch, rows)) {
                    Ok((messages, total, uid_validity)) => Reply::List {
                        folder: folder.clone(),
                        messages,
                        total,
                        uid_validity,
                    },
                    Err(error) => Reply::Failed {
                        request: request.request,
                        error,
                    },
                }
            }
            _ if request.outgoing.is_some() => {
                let (ticket, _keep_alive) = request.outgoing.unwrap();
                match ticket.admit(&state.account, std::time::Instant::now()) {
                    Some(envelope) => {
                        let reply = state
                            .deliver(envelope, |account| {
                                ticket.may_send(account)
                                    && (!scheduled
                                        || request.route.as_ref().is_some_and(|r| r.valid()))
                            })
                            .unwrap_or_else(|error| Reply::Failed {
                                request: request.request,
                                error,
                            });
                        ticket.finish(&reply);
                        reply
                    }
                    None => ticket.stopped(),
                }
            }
            _ => state.handle(request.request, request.route.as_deref()),
        };
        if let (
            Some((version, local)),
            Some((folder, limit)),
            Some(imap),
            Reply::List {
                messages,
                total,
                uid_validity,
                ..
            },
        ) = (automation, &list, &mut state.imap, &mut reply)
        {
            let valid = || request.route.as_ref().is_some_and(|r| r.valid());
            let result = local
                .automate(imap, version, *uid_validity, messages, *total, valid)
                .and_then(|changed| {
                    if changed && valid() {
                        (*messages, *total, *uid_validity) = imap.list(folder, *limit)?;
                    }
                    Ok(())
                });
            if let Err(error) = result {
                warm = None;
                reply = Reply::Failed {
                    request: Request::List {
                        folder: folder.clone(),
                        count: *limit,
                    },
                    error,
                };
            }
        }
        match &reply {
            Reply::List {
                folder,
                messages,
                uid_validity,
                ..
            } => {
                warm = (*uid_validity != 0 && !messages.is_empty() && messages.len() <= 200)
                    .then(|| (folder.clone(), *uid_validity, messages.clone()));
            }
            Reply::Done(
                Request::RenameFolder { .. }
                | Request::DeleteFolder { .. }
                | Request::CreateFolder { .. },
            )
            | Reply::Failed {
                error: MailError::MailboxChanged,
                ..
            } => warm = None,
            _ => {}
        }
        let mut unread = None;
        let reply = match (list, &mut state.imap, reply) {
            (
                Some((folder, limit)),
                Some(imap),
                Reply::List {
                    messages,
                    total,
                    uid_validity,
                    ..
                },
            ) => match watch::count(imap, &folder, uid_validity, total, &messages) {
                Ok(n) => {
                    unread = n;
                    if counts && folder.eq_ignore_ascii_case("INBOX") {
                        Reply::Inbox {
                            folder,
                            messages,
                            total,
                            uid_validity,
                            unread,
                            push: false,
                        }
                    } else {
                        Reply::List {
                            folder,
                            messages,
                            total,
                            uid_validity,
                        }
                    }
                }
                Err(error) => Reply::Failed {
                    request: Request::List {
                        folder,
                        count: limit,
                    },
                    error,
                },
            },
            (_, _, reply) => reply,
        };
        monitor.observe(&reply, request.background);
        if let Some(local) = request
            .route
            .as_ref()
            .filter(|r| r.valid())
            .and_then(|r| r.local())
        {
            local.publish(&reply, unread, peek);
        }
        for report in request.reports {
            let _ = report.send(matches!(reply, Reply::List { .. } | Reply::Inbox { .. }));
        }
        if matches!(&reply,Reply::Failed{error,..} if error.is_connection()) {
            state.imap = None;
            monitor.disconnected(&control);
        }
        if let Some(route) = &request.route {
            route.update(&state.account);
        }
        if !peek && reply.changes_inbox_count() {
            if counts || request.route.is_some() {
                recount = Some((replies.clone(), request.route.clone()));
            }
            if !counts {
                monitor.refresh = true;
            }
        }
        if matches!(reply, Reply::Inbox { .. }) {
            recount = None;
        }
        if !scheduled && replies.send(reply).is_err() && request.route.is_none() {
            break;
        }
    }
    if let Some(imap) = state.imap.take() {
        imap.logout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{Security, Server};
    use crate::testing::fake_imap as fake_server;
    use crate::Auth;
    use zeroize::Zeroizing;

    #[test]
    fn requests_run_on_one_session_and_failures_come_back_as_replies() {
        let (imap, log) = fake_server(|c| {
            if c.starts_with("LIST") {
                vec![r#"* LIST () "/" "INBOX""#.into()]
            } else if c.starts_with("SELECT") {
                vec!["* 0 EXISTS".into()]
            } else if c.starts_with("UID FETCH") {
                vec!["!NO no such message".into()]
            } else {
                vec![]
            }
        });
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            // Nothing listens there: sending fails.
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::Folders);
        worker.send(Request::List {
            folder: "INBOX".into(),
            count: 50,
        });
        worker.send(Request::Read {
            folder: "INBOX".into(),
            uid_validity: None,
            uid: 4,
        });
        match worker.recv().unwrap() {
            Reply::Folders(f) => assert_eq!(f[0].name, "INBOX"),
            other => panic!("{other:?}"),
        }
        match worker.recv().unwrap() {
            Reply::List {
                messages, total, ..
            } => assert!(messages.is_empty() && total == 0),
            other => panic!("{other:?}"),
        }
        match worker.recv().unwrap() {
            Reply::Failed { error, .. } => assert!(error.to_string().contains("no such message")),
            other => panic!("{other:?}"),
        }
        let draft = Draft {
            to: "a@example.com".into(),
            subject: "s".into(),
            ..Draft::default()
        };
        worker.send(Request::Send { draft, sent: None });
        assert!(matches!(worker.recv().unwrap(), Reply::Failed { .. }));
        let bad = Draft {
            to: "nobody".into(),
            ..Draft::default()
        };
        worker.send(Request::Send {
            draft: bad,
            sent: None,
        });
        match worker.recv().unwrap() {
            Reply::Failed { error, .. } => assert!(matches!(error, MailError::Compose(_))),
            other => panic!("{other:?}"),
        }
        drop(worker);
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|c| c.starts_with("LOGIN"))
                .count(),
            1
        );
    }

    #[test]
    fn worker_handles_search_drafts_and_folder_management() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        initial.folder_mut("INBOX").unwrap().push(
            &[],
            b"From: Ann <ann@example.com>\r\nSubject: Budget\r\n\r\nNumbers\r\n".to_vec(),
        );
        let trash = initial.folder_mut("Trash").unwrap();
        trash.push(&["\\Seen"], b"Subject: junk 1\r\n\r\na\r\n".to_vec());
        trash.push(&["\\Seen"], b"Subject: junk 2\r\n\r\nb\r\n".to_vec());

        let (imap, state, _) = stateful_imap(initial);
        let account = Account {
            address: "me@example.com".into(),
            display_name: "Me".into(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);

        let filter = SearchFilter {
            subject: Some("Budget".into()),
            unread_only: true,
            ..SearchFilter::default()
        };
        worker.send(Request::Search {
            folder: "INBOX".into(),
            filter: filter.clone(),
            limit: 10,
        });
        match worker.recv().unwrap() {
            Reply::Search {
                folder,
                filter: got,
                messages,
                total,
                uid_validity,
                ..
            } => {
                assert_eq!(folder, "INBOX");
                assert_eq!(got, filter);
                assert_eq!((total, uid_validity), (1, 1));
                assert_eq!(messages.len(), 1);
                assert_eq!(messages[0].subject, "Budget");
            }
            other => panic!("{other:?}"),
        }

        // Save draft then replace it.
        worker.send(Request::SaveDraft {
            drafts_folder: "Drafts".into(),
            draft: Draft {
                body: "wip".into(),
                ..Draft::default()
            },
            replace_uid: None,
        });
        let first_uid = match worker.recv().unwrap() {
            Reply::DraftSaved {
                folder,
                uid_validity,
                uid,
            } => {
                assert_eq!(folder, "Drafts");
                assert_eq!(uid_validity, Some(2));
                uid.unwrap()
            }
            other => panic!("{other:?}"),
        };
        worker.send(Request::SaveDraft {
            drafts_folder: "Drafts".into(),
            draft: Draft {
                subject: "Draft v2".into(),
                body: "updated".into(),
                ..Draft::default()
            },
            replace_uid: Some((2, first_uid)),
        });
        match worker.recv().unwrap() {
            Reply::DraftSaved {
                folder,
                uid_validity,
                uid,
            } => {
                assert_eq!(folder, "Drafts");
                assert_eq!(uid_validity, Some(2));
                assert_eq!(uid, Some(2));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            state
                .lock()
                .unwrap()
                .folder("Drafts")
                .unwrap()
                .messages
                .len(),
            1
        );

        // Folder management.
        worker.send(Request::CreateFolder {
            name: "Temp".into(),
        });
        assert!(matches!(
            worker.recv().unwrap(),
            Reply::Done(Request::CreateFolder { .. })
        ));
        worker.send(Request::RenameFolder {
            from: "Temp".into(),
            to: "Renamed".into(),
        });
        assert!(matches!(
            worker.recv().unwrap(),
            Reply::Done(Request::RenameFolder { .. })
        ));
        worker.send(Request::DeleteFolder {
            name: "INBOX".into(),
        });
        assert!(matches!(worker.recv().unwrap(), Reply::Failed { .. }));
        worker.send(Request::DeleteFolder {
            name: "Renamed".into(),
        });
        assert!(matches!(
            worker.recv().unwrap(),
            Reply::Done(Request::DeleteFolder { .. })
        ));
        worker.send(Request::EmptyFolder {
            folder: "Trash".into(),
        });
        match worker.recv().unwrap() {
            Reply::FolderEmptied { folder, removed } => {
                assert_eq!(folder, "Trash");
                assert_eq!(removed, 2);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn offline_background_reuses_only_the_same_folder_and_epoch_and_refreshes_flags() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let round = AtomicUsize::new(0);
        let (imap, log) = fake_server(move |c| {
            if c.starts_with("SELECT") {
                let n = round.fetch_add(1, Ordering::SeqCst) + 1;
                return vec![
                    format!("* {} EXISTS", if n == 3 { 2 } else { 1 }),
                    format!("* OK [UIDVALIDITY {}] ok", if n >= 4 { 91 } else { 90 }),
                ];
            }
            let n = round.load(Ordering::SeqCst);
            if c.starts_with("FETCH") && !c.contains("HEADER") {
                let mut resp =
                    vec![r"* 1 FETCH (UID 7 FLAGS (\Seen \Flagged) RFC822.SIZE 120)".into()];
                if n == 3 {
                    resp.push("* 2 FETCH (UID 9 FLAGS () RFC822.SIZE 123)".into());
                }
                return resp;
            }
            if c.contains("HEADER") {
                let (seq, uid, size) = if n == 3 { (2, 9, 123) } else { (1, 7, 120) };
                let header = format!("From: fixture@example.invalid\r\nSubject: round-{n}\r\n\r\n");
                return vec![format!("* {seq} FETCH (UID {uid} FLAGS () RFC822.SIZE {size} BODY[HEADER] {{{}}}\r\n{header})",header.len())];
            }
            if c.starts_with("UID FETCH") {
                let uid = if n == 3 { 9 } else { 7 };
                return vec![format!(
                    "* 1 FETCH (UID {uid} BODY[] {{10}}\r\n\r\nContents)"
                )];
            }
            vec![]
        });
        let worker = Worker::spawn(Account {
            address: "fixture@example.invalid".into(),
            display_name: String::new(),
            login: "me".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });
        for (n, folder) in ["INBOX", "INBOX", "INBOX", "INBOX", "Other"]
            .into_iter()
            .enumerate()
        {
            let receipt = worker.track_refresh(folder.into(), 50);
            let Reply::List { messages, .. } = worker.recv().unwrap() else {
                panic!("missing list")
            };
            assert!(receipt.recv().unwrap());
            match n {
                1 => {
                    assert!(messages[0].seen && messages[0].flagged);
                    assert_eq!(messages[0].subject, "round-1");
                }
                2 => {
                    assert_eq!(messages.len(), 2);
                    assert_eq!(messages[0].subject, "round-3");
                    assert_eq!(messages[1].subject, "round-1");
                }
                _ => assert_eq!(messages[0].subject, format!("round-{}", n + 1)),
            }
        }
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|s| s.contains("HEADER")).count(), 4);
        assert_eq!(log.iter().filter(|s| s.contains("BODY.PEEK[]")).count(), 4);
        assert!(!log.iter().any(|s| s.contains("STORE")));
    }

    #[test]
    fn background_refreshes_coalesce_and_yield_to_interactive_reads() {
        use std::sync::{Arc, Barrier};

        let gate_start = Arc::new(Barrier::new(2));
        let gate_release = Arc::new(Barrier::new(2));
        let start_s = gate_start.clone();
        let release_s = gate_release.clone();
        let first_list = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let (imap, _) = fake_server(move |c| {
            let upper = c.to_ascii_uppercase();
            if upper.starts_with("LIST") {
                vec![r#"* LIST () "/" "INBOX""#.into()]
            } else if upper.starts_with("SELECT") {
                if first_list.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    start_s.wait();
                    release_s.wait();
                }
                vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 1] ok".into()]
            } else if upper.starts_with("FETCH") {
                let hdr = "From: a@example.com\r\nSubject: S\r\n\r\n";
                vec![format!(
                    "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 10 BODY[HEADER] {{{}}}\r\n{hdr})",
                    hdr.len()
                )]
            } else if upper.starts_with("UID FETCH") {
                let body = "Subject: S\r\n\r\nBody\r\n";
                vec![format!(
                    "* 1 FETCH (UID 1 BODY[] {{{}}}\r\n{body})",
                    body.len()
                )]
            } else {
                vec![]
            }
        });
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);

        // Kick off an initial list that blocks on the barrier.
        worker.send(Request::List {
            folder: "INBOX".into(),
            count: 20,
        });
        gate_start.wait();

        // While busy, queue duplicate background refreshes followed by an interactive Read.
        worker.send_background(Request::Folders);
        worker.send_background(Request::Folders);
        let first = worker.track_refresh("INBOX".into(), 10);
        let second = worker.track_refresh("INBOX".into(), 50);
        assert!(first.try_recv().is_err());
        worker.send(Request::Read {
            folder: "INBOX".into(),
            uid_validity: None,
            uid: 1,
        });

        gate_release.wait();

        // 1. Initial List finishes.
        assert!(matches!(worker.recv().unwrap(), Reply::List { .. }));
        // 2. Interactive Read jumps ahead of all queued background refreshes!
        assert!(matches!(worker.recv().unwrap(), Reply::Read { uid: 1, .. }));
        // 3. Coalesced background Folders (once) and List (once).
        assert!(matches!(worker.recv().unwrap(), Reply::Folders(_)));
        assert!(matches!(worker.recv().unwrap(), Reply::List { .. }));
        assert!(first.recv().unwrap());
        assert!(second.recv().unwrap());
    }

    fn assert_unknown(reply: Reply) {
        match reply {
            Reply::Failed {
                error: MailError::UnknownOutcome { .. },
                ..
            } => {}
            other => panic!("expected unknown outcome, got {other:?}"),
        }
    }

    #[test]
    fn create_timeout_and_malformed_completion_discard_session_without_replay() {
        use crate::testing::{fake_imap_server, TestBarrier};
        use std::time::Duration;

        for timeout in [true, false] {
            let release = TestBarrier::default();
            let gate = release.clone();
            let server = fake_imap_server(move |command| {
                if !command.starts_with("CREATE ") {
                    return vec![];
                }
                if timeout {
                    // Leave the socket open until the client has classified the read timeout.
                    gate.wait(Duration::from_secs(5));
                    vec![]
                } else {
                    vec!["!GARBLED invalid completion".into()]
                }
            });
            let mut state = State {
                contacts: std::sync::Weak::new(),
                account: Account {
                    address: "me@example.com".into(),
                    display_name: String::new(),
                    login: "me@example.com".into(),
                    imap: server.server(),
                    smtp: Server::new("127.0.0.1", 9, Security::Plain),
                    auth: Auth::Password {
                        password: Zeroizing::new("pw".into()),
                    },
                },
                imap: timeout.then(|| {
                    // Allow time for the loopback greeting and login, but expire
                    // well before the server's five-second CREATE gate opens.
                    Imap::test_session_with_deadline(&server.server(), Duration::from_secs(1))
                }),
                replies: channel().0,
            };
            let reply = state.handle(
                Request::CreateFolder {
                    name: "Once".into(),
                },
                None,
            );
            release.release();
            assert_unknown(reply);
            assert!(state.imap.is_none());
            assert!(matches!(
                state.handle(Request::Folders, None),
                Reply::Folders(_)
            ));
            let log = server.log();
            let log = log.lock().unwrap();
            assert_eq!(
                log.iter().filter(|cmd| cmd.starts_with("CREATE ")).count(),
                1
            );
            assert_eq!(
                log.iter().filter(|cmd| cmd.starts_with("LOGIN ")).count(),
                2
            );
        }
    }

    #[test]
    fn safe_read_reconnects_after_a_lost_response() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let (imap, _, log) = stateful_imap_losing_responses(MockImapState::default(), &["LIST "]);
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::Folders);

        assert!(matches!(worker.recv().unwrap(), Reply::Folders(_)));
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("LIST "))
                .count(),
            2
        );
    }

    #[test]
    fn mutation_connect_failure_before_dispatch_is_not_unknown() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap: Server::new("127.0.0.1", port, Security::Plain),
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::CreateFolder {
            name: "Never sent".into(),
        });

        match worker.recv().unwrap() {
            Reply::Failed {
                error: MailError::Io(_),
                ..
            } => {}
            other => panic!("expected known pre-dispatch failure, got {other:?}"),
        }
    }

    #[test]
    fn lost_append_response_is_unknown_and_draft_is_appended_once() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let (imap, state, log) =
            stateful_imap_losing_responses(MockImapState::default(), &["APPEND "]);
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::SaveDraft {
            drafts_folder: "Drafts".into(),
            draft: Draft {
                body: "one copy".into(),
                ..Draft::default()
            },
            replace_uid: None,
        });

        assert_unknown(worker.recv().unwrap());
        assert_eq!(
            state
                .lock()
                .unwrap()
                .folder("Drafts")
                .unwrap()
                .messages
                .len(),
            1
        );
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("APPEND "))
                .count(),
            1
        );

        worker.send(Request::Folders);
        assert!(matches!(worker.recv().unwrap(), Reply::Folders(_)));
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("LOGIN "))
                .count(),
            2,
            "UNKNOWN must discard the old session before the next read"
        );
    }

    #[test]
    fn acknowledged_draft_append_then_lost_select_is_unknown_and_discards_session() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let mut initial = MockImapState {
            return_appenduid: false,
            ..MockImapState::default()
        };
        initial
            .folder_mut("Drafts")
            .unwrap()
            .push(&["\\Draft"], b"Subject: old\r\n\r\nold".to_vec());
        let (imap, state, log) = stateful_imap_losing_responses(initial, &["SELECT "]);
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });
        worker.send(Request::SaveDraft {
            drafts_folder: "Drafts".into(),
            draft: Draft {
                subject: "new".into(),
                ..Draft::default()
            },
            replace_uid: Some((0, 1)),
        });

        assert_unknown(worker.recv().unwrap());
        assert_eq!(
            state
                .lock()
                .unwrap()
                .folder("Drafts")
                .unwrap()
                .messages
                .len(),
            2
        );
        worker.send(Request::Folders);
        assert!(matches!(worker.recv().unwrap(), Reply::Folders(_)));
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("LOGIN "))
                .count(),
            2,
            "a post-APPEND failure must discard the failed session"
        );
    }

    #[test]
    fn lost_draft_replacement_cleanup_ack_is_unknown_and_not_replayed() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let mut initial = MockImapState::default();
        initial
            .folder_mut("Drafts")
            .unwrap()
            .push(&["\\Draft"], b"Subject: old\r\n\r\nold".to_vec());
        let (imap, state, log) = stateful_imap_losing_responses(initial, &["UID STORE "]);
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });
        worker.send(Request::SaveDraft {
            drafts_folder: "Drafts".into(),
            draft: Draft {
                subject: "new".into(),
                ..Draft::default()
            },
            replace_uid: Some((2, 1)),
        });
        assert_unknown(worker.recv().unwrap());
        let state = state.lock().unwrap();
        let drafts = state.folder("Drafts").unwrap();
        assert_eq!(drafts.messages.len(), 2);
        assert!(drafts.messages[0]
            .flags
            .iter()
            .any(|flag| flag == "\\Deleted"));
        drop(state);
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("UID STORE "))
                .count(),
            1
        );
    }

    #[test]
    fn lost_sent_copy_append_response_reports_partial_unknown_once() {
        use crate::testing::{
            fake_smtp_server, stateful_imap_server_losing_responses, MockImapState,
        };

        let imap_fixture =
            stateful_imap_server_losing_responses(MockImapState::default(), &["APPEND "]);
        let smtp_fixture = fake_smtp_server("PLAIN", true);
        let state = imap_fixture.state();
        let imap_log = imap_fixture.log();
        let smtp_log = smtp_fixture.log();
        let imap = imap_fixture.server();
        let smtp = smtp_fixture.server();
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp,
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::Send {
            draft: Draft {
                to: "you@example.com".into(),
                body: "mail was sent".into(),
                ..Draft::default()
            },
            sent: Some("Sent".into()),
        });

        match worker.recv().unwrap() {
            Reply::Sent {
                not_kept: Some(MailError::UnknownOutcome { .. }),
            } => {}
            other => panic!("expected sent with unknown copy outcome, got {other:?}"),
        }
        assert_eq!(
            state.lock().unwrap().folder("Sent").unwrap().messages.len(),
            1
        );
        assert_eq!(
            imap_log
                .lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("APPEND "))
                .count(),
            1
        );
        assert_eq!(
            smtp_log
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.as_str() == ".")
                .count(),
            1,
            "Sent-copy uncertainty must not dispatch SMTP DATA again"
        );
        drop(worker);
        drop(imap_fixture);
        drop(smtp_fixture);
    }

    #[test]
    fn lost_move_response_is_unknown_and_message_is_moved_once() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let mut initial = MockImapState::default();
        initial
            .folder_mut("INBOX")
            .unwrap()
            .push(&[], b"Subject: once\r\n\r\nbody".to_vec());
        let (imap, state, log) = stateful_imap_losing_responses(initial, &["UID MOVE "]);
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::Move {
            ensure_category: false,
            junk: None,
            batch: None,
            folder: "INBOX".into(),
            uid_validity: 1,
            uids: vec![1],
            to: "Trash".into(),
        });

        assert_unknown(worker.recv().unwrap());
        let state = state.lock().unwrap();
        assert!(state.folder("INBOX").unwrap().messages.is_empty());
        assert_eq!(state.folder("Trash").unwrap().messages.len(), 1);
        drop(state);
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("UID MOVE "))
                .count(),
            1
        );
    }

    #[test]
    fn acknowledged_copy_then_rejected_store_is_partial_unknown() {
        use crate::testing::fake_imap;

        let (imap, log) = fake_imap(|command| {
            let upper = command.to_ascii_uppercase();
            if upper.starts_with("SELECT ") {
                vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 1] ok".into()]
            } else if upper.starts_with("CAPABILITY") {
                vec!["* CAPABILITY IMAP4rev1 UIDPLUS".into()]
            } else if upper.starts_with("UID STORE ") {
                vec!["!NO refused after copy".into()]
            } else {
                vec![]
            }
        });
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });
        worker.send(Request::Move {
            ensure_category: false,
            junk: None,
            batch: None,
            folder: "INBOX".into(),
            uid_validity: 1,
            uids: vec![1],
            to: "Trash".into(),
        });

        assert_unknown(worker.recv().unwrap());
        let log = log.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("UID COPY "))
                .count(),
            1
        );
        assert_eq!(
            log.iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("UID STORE "))
                .count(),
            1
        );
    }

    #[test]
    fn lost_copy_fallback_ack_is_unknown_and_copy_is_not_replayed() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let mut initial = MockImapState {
            capabilities: "IMAP4rev1 UIDPLUS LITERAL+".into(),
            ..MockImapState::default()
        };
        initial
            .folder_mut("INBOX")
            .unwrap()
            .push(&[], b"Subject: copy once\r\n\r\nbody".to_vec());
        let (imap, state, log) = stateful_imap_losing_responses(initial, &["UID COPY "]);
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });
        worker.send(Request::Move {
            ensure_category: false,
            junk: None,
            batch: None,
            folder: "INBOX".into(),
            uid_validity: 1,
            uids: vec![1],
            to: "Trash".into(),
        });
        assert_unknown(worker.recv().unwrap());
        assert_eq!(
            state
                .lock()
                .unwrap()
                .folder("Trash")
                .unwrap()
                .messages
                .len(),
            1
        );
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("UID COPY "))
                .count(),
            1
        );
    }

    #[test]
    fn lost_store_and_folder_operation_acks_are_unknown_without_replay() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let mut initial = MockImapState::default();
        initial
            .folder_mut("INBOX")
            .unwrap()
            .push(&[], b"Subject: flags\r\n\r\nbody".to_vec());
        let (imap, state, log) = stateful_imap_losing_responses(
            initial,
            &["UID STORE ", "CREATE ", "RENAME ", "DELETE "],
        );
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });

        worker.send(Request::SetFlag {
            batch: None,
            folder: "INBOX".into(),
            uid_validity: 1,
            uids: vec![1],
            flag: "\\Seen".into(),
            on: true,
        });
        assert_unknown(worker.recv().unwrap());
        worker.send(Request::CreateFolder { name: "One".into() });
        assert_unknown(worker.recv().unwrap());
        worker.send(Request::RenameFolder {
            from: "One".into(),
            to: "Two".into(),
        });
        assert_unknown(worker.recv().unwrap());
        worker.send(Request::DeleteFolder { name: "Two".into() });
        assert_unknown(worker.recv().unwrap());

        let state = state.lock().unwrap();
        assert!(state.folder("INBOX").unwrap().messages[0]
            .flags
            .iter()
            .any(|flag| flag == "\\Seen"));
        assert!(state.folder("One").is_none() && state.folder("Two").is_none());
        drop(state);
        let log = log.lock().unwrap();
        for prefix in ["UID STORE ", "CREATE ", "RENAME ", "DELETE "] {
            assert_eq!(
                log.iter()
                    .filter(|command| command.to_ascii_uppercase().starts_with(prefix))
                    .count(),
                1,
                "{prefix} must not be replayed"
            );
        }
    }

    #[test]
    fn lost_expunge_response_is_unknown_and_messages_are_expunged_once() {
        use crate::testing::{stateful_imap_losing_responses, MockImapState};

        let mut initial = MockImapState::default();
        initial
            .folder_mut("Trash")
            .unwrap()
            .push(&[], b"Subject: gone\r\n\r\nbody".to_vec());
        let (imap, state, log) = stateful_imap_losing_responses(initial, &["EXPUNGE"]);
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap,
            smtp: Server::new("127.0.0.1", 9, Security::Plain),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::EmptyFolder {
            folder: "Trash".into(),
        });

        assert_unknown(worker.recv().unwrap());
        assert!(state
            .lock()
            .unwrap()
            .folder("Trash")
            .unwrap()
            .messages
            .is_empty());
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|command| command.to_ascii_uppercase().starts_with("EXPUNGE"))
                .count(),
            1
        );
    }

    #[test]
    fn lost_smtp_data_acknowledgement_is_unknown_and_data_is_sent_once() {
        use crate::testing::fake_smtp_with_data_ack;

        let (smtp, log) = fake_smtp_with_data_ack("PLAIN", true, false);
        let account = Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap: Server::new("127.0.0.1", 9, Security::Plain),
            smtp,
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        };
        let worker = Worker::spawn(account);
        worker.send(Request::Send {
            draft: Draft {
                to: "you@example.com".into(),
                body: "sent once".into(),
                ..Draft::default()
            },
            sent: None,
        });

        assert_unknown(worker.recv().unwrap());
        let log = log.lock().unwrap();
        assert_eq!(
            log.iter().filter(|line| line.as_str() == ".").count(),
            1,
            "the fake counts completed DATA transactions at the terminating dot"
        );
        assert_eq!(log.iter().filter(|line| line.as_str() == "DATA").count(), 1);
    }

    #[test]
    fn smtp_disconnect_during_rcpt_is_definite_and_never_sends_data() {
        use crate::testing::{scripted_smtp, SmtpBehavior};

        let server = scripted_smtp("PLAIN", true, SmtpBehavior::DropOnRecipient);
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap: Server::new("127.0.0.1", 9, Security::Plain),
            smtp: server.server(),
            auth: Auth::Password {
                password: Zeroizing::new("pw".into()),
            },
        });
        assert!(worker.send(Request::Send {
            draft: Draft {
                to: "you@example.com".into(),
                body: "not accepted".into(),
                ..Draft::default()
            },
            sent: None,
        }));
        assert!(matches!(
            worker
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            Reply::Failed {
                error: MailError::Smtp(_),
                ..
            }
        ));
        let log = server.log();
        let log = log.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|line| line.starts_with("RCPT TO:"))
                .count(),
            1
        );
        assert!(!log.iter().any(|line| line == "DATA" || line == "."));
    }

    #[test]
    fn smtp_failure_before_data_is_definite_and_accepts_no_message() {
        use crate::testing::fake_smtp;

        let (smtp, log) = fake_smtp("PLAIN", false);
        let worker = Worker::spawn(Account {
            address: "me@example.com".into(),
            display_name: String::new(),
            login: "me@example.com".into(),
            imap: Server::new("127.0.0.1", 9, Security::Plain),
            smtp,
            auth: Auth::Password {
                password: Zeroizing::new("wrong".into()),
            },
        });
        worker.send(Request::Send {
            draft: Draft {
                to: "you@example.com".into(),
                body: "not accepted".into(),
                ..Draft::default()
            },
            sent: None,
        });
        match worker.recv().unwrap() {
            Reply::Failed {
                error: MailError::SignIn(_),
                ..
            } => {}
            other => panic!("expected definite pre-DATA refusal, got {other:?}"),
        }
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|line| line.as_str() == ".")
                .count(),
            0
        );
    }
}
