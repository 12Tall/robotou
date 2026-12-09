//! One thread per account that does its network work: it keeps the IMAP session open between
//! requests, connects again when it broke, refreshes OAuth2 tokens, and answers on a channel the
//! pane reads when it draws.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

use crate::account::Account;
use crate::compose::Draft;
use crate::imap::{Folder, Imap};
use crate::message::{self, Message, Summary};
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
    Read {
        folder: String,
        uid_validity: Option<u32>,
        uid: u32,
        raw: Vec<u8>,
        message: Box<Message>,
    },
    /// A flag set or a message deleted.
    Done(Request),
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

/// The thread of one account.
pub struct Worker {
    tx: Sender<Request>,
    rx: Receiver<Reply>,
}

impl Worker {
    pub fn spawn(account: Account) -> Self {
        let (tx, requests) = channel::<Request>();
        let (replies, rx) = channel::<Reply>();
        thread::Builder::new()
            .name(format!("mail {}", account.address))
            .spawn(move || run(account, requests, replies))
            .expect("a thread starts");
        Self { tx, rx }
    }

    /// Queues `request`; false when the thread has ended.
    pub fn send(&self, request: Request) -> bool {
        self.tx.send(request).is_ok()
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
                    let raw = i.fetch(folder, *uid)?;
                    i.set_flag(folder, *uid, "\\Seen", true)?;
                    Ok(raw)
                })
                .map(|raw| Reply::Read {
                    folder: folder.clone(),
                    uid_validity: *uid_validity,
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
        };
        result.unwrap_or_else(|error| Reply::Failed { request, error })
    }

    fn send_mail(&mut self, draft: &Draft, sent: Option<&str>) -> Result<Reply, MailError> {
        let recipients = draft
            .recipients()
            .map_err(|e| MailError::Compose(e.to_string()))?;
        let raw = draft
            .build(&self.account.display_name, &self.account.address)
            .map_err(|e| MailError::Compose(e.to_string()))?;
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

fn run(account: Account, requests: Receiver<Request>, replies: Sender<Reply>) {
    let mut state = State {
        account,
        imap: None,
        replies: replies.clone(),
    };
    while let Ok(request) = requests.recv() {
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
}
