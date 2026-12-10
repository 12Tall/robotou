//! One thread per account that does its network work: it keeps the IMAP session open between
//! requests, connects again when it broke, refreshes OAuth2 tokens, and answers on a channel the
//! pane reads when it draws.

use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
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

struct QueuedRequest {
    request: Request,
    background: bool,
}

/// The thread of one account.
pub struct Worker {
    tx: Sender<QueuedRequest>,
    rx: Receiver<Reply>,
}

impl Worker {
    pub fn spawn(account: Account) -> Self {
        let (tx, requests) = channel::<QueuedRequest>();
        let (replies, rx) = channel::<Reply>();
        thread::Builder::new()
            .name(format!("mail {}", account.address))
            .spawn(move || run(account, requests, replies))
            .expect("a thread starts");
        Self { tx, rx }
    }

    /// Queues an interactive `request`; false when the thread has ended.
    pub fn send(&self, request: Request) -> bool {
        self.tx
            .send(QueuedRequest {
                request,
                background: false,
            })
            .is_ok()
    }

    /// Queues a low-priority background refresh `request` (such as periodic `List`/`Folders`).
    ///
    /// Interactive requests sent via [`Worker::send`] always run ahead of queued background
    /// refreshes, and duplicate pending background `Folders`/`List` refreshes are coalesced.
    pub fn send_background(&self, request: Request) -> bool {
        self.tx
            .send(QueuedRequest {
                request,
                background: true,
            })
            .is_ok()
    }

    /// The next answer, if one is ready.
    pub fn try_recv(&self) -> Option<Reply> {
        self.rx.try_recv().ok()
    }

    /// Waits for the next answer (tests).
    pub fn recv(&self) -> Option<Reply> {
        self.rx.recv().ok()
    }
}

/// Whether the server keeps sent mail itself (so a copy would be a duplicate).
fn server_keeps_sent(account: &Account) -> bool {
    let host = account.smtp.host.to_ascii_lowercase();
    host.ends_with("gmail.com") || host.ends_with("outlook.com") || host.ends_with("office365.com")
}

struct State {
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

    /// Runs `f` on the IMAP session, connecting first if need be, and once more on a new
    /// connection when the old one broke.
    fn with_imap<T>(
        &mut self,
        mut f: impl FnMut(&mut Imap) -> Result<T, MailError>,
    ) -> Result<T, MailError> {
        for attempt in 0..2 {
            if self.imap.is_none() {
                let c = self.credentials()?;
                self.imap = Some(Imap::connect(&self.account.imap, &c)?);
            }
            let imap = self.imap.as_mut().expect("just connected");
            match f(imap) {
                Err(e) if attempt == 0 && e.is_connection() => self.imap = None,
                other => return other,
            }
        }
        unreachable!("the second attempt returns")
    }

    fn handle(&mut self, request: Request) -> Reply {
        let result = match &request {
            Request::Folders => self.with_imap(|i| i.folders()).map(Reply::Folders),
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
                .with_imap(|i| {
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
                .with_imap(|i| {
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
                .with_imap(|i| {
                    i.require_uid_validity(folder, *uid_validity)?;
                    i.delete_many(folder, uids, trash.as_deref())
                })
                .map(|_| Reply::Done(request.clone())),
            Request::Move {
                folder,
                uid_validity,
                uids,
                to,
                ..
            } => self
                .with_imap(|i| {
                    i.require_uid_validity(folder, *uid_validity)?;
                    i.move_many(folder, uids, to)
                })
                .map(|_| Reply::Done(request.clone())),
            Request::Send { draft, sent } => self.send_mail(draft, sent.as_deref()),
            Request::Search {
                folder,
                filter,
                limit,
            } => self.with_imap(|i| i.search(folder, filter, *limit)).map(
                |(messages, total, uid_validity)| Reply::Search {
                    folder: folder.clone(),
                    filter: filter.clone(),
                    messages,
                    total,
                    uid_validity,
                },
            ),
            Request::SaveDraft {
                drafts_folder,
                draft,
                replace_uid,
            } => self.save_draft(drafts_folder, draft, *replace_uid),
            Request::CreateFolder { name } => self
                .with_imap(|i| i.create_folder(name))
                .map(|_| Reply::Done(request.clone())),
            Request::RenameFolder { from, to } => self
                .with_imap(|i| i.rename_folder(from, to))
                .map(|_| Reply::Done(request.clone())),
            Request::DeleteFolder { name } => self
                .with_imap(|i| i.delete_folder(name))
                .map(|_| Reply::Done(request.clone())),
            Request::EmptyFolder { folder } => {
                self.with_imap(|i| i.empty_folder(folder))
                    .map(|removed| Reply::FolderEmptied {
                        folder: folder.clone(),
                        removed,
                    })
            }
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
        let (uid_validity, uid) =
            self.with_imap(|i| i.save_draft(drafts_folder, &raw, replace_uid))?;
        Ok(Reply::DraftSaved {
            folder: drafts_folder.to_string(),
            uid_validity,
            uid,
        })
    }

    fn send_mail(&mut self, draft: &Draft, sent: Option<&str>) -> Result<Reply, MailError> {
        let recipients = draft.recipients().map_err(MailError::Compose)?;
        let raw = draft
            .build(&self.account.display_name, &self.account.address)
            .map_err(MailError::Compose)?;
        let c = self.credentials()?;
        smtp::send(
            &self.account.smtp,
            &c,
            &self.account.address,
            &recipients,
            &raw,
        )?;
        let not_kept = match sent {
            Some(folder) if !server_keeps_sent(&self.account) => {
                self.with_imap(|i| i.append(folder, &raw)).err()
            }
            _ => None,
        };
        Ok(Reply::Sent { not_kept })
    }
}

fn push_background(queue: &mut VecDeque<Request>, request: Request) {
    match &request {
        Request::Folders => {
            if queue.iter().any(|r| matches!(r, Request::Folders)) {
                return;
            }
        }
        Request::List { folder, count } => {
            if let Some(existing) = queue.iter_mut().find_map(|r| match r {
                Request::List {
                    folder: f,
                    count: c,
                } if f == folder => Some(c),
                _ => None,
            }) {
                *existing = *count;
                return;
            }
        }
        _ => {}
    }
    queue.push_back(request);
}

fn run(account: Account, requests: Receiver<QueuedRequest>, replies: Sender<Reply>) {
    let mut state = State {
        account,
        imap: None,
        replies: replies.clone(),
    };
    let mut interactive: VecDeque<Request> = VecDeque::new();
    let mut background: VecDeque<Request> = VecDeque::new();
    loop {
        if interactive.is_empty() && background.is_empty() {
            match requests.recv() {
                Ok(item) => {
                    if item.background {
                        push_background(&mut background, item.request);
                    } else {
                        interactive.push_back(item.request);
                    }
                }
                Err(_) => break,
            }
        }
        while let Ok(item) = requests.try_recv() {
            if item.background {
                push_background(&mut background, item.request);
            } else {
                interactive.push_back(item.request);
            }
        }
        let next = interactive.pop_front().or_else(|| background.pop_front());
        let Some(request) = next else {
            continue;
        };
        let reply = state.handle(request);
        if replies.send(reply).is_err() {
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
        worker.send_background(Request::List {
            folder: "INBOX".into(),
            count: 10,
        });
        worker.send_background(Request::List {
            folder: "INBOX".into(),
            count: 50,
        });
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
    }
}
