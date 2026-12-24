//! Folder roles guessed from names are display hints only.
use crate::{
    imap::{Folder, Role},
    offline::{Local, Owner},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy)]
pub struct Classification {
    pub spam: bool,
    /// True only in an acknowledged reply.
    pub keywords: bool,
}
impl Classification {
    pub fn new(spam: bool) -> Self {
        Self {
            spam,
            keywords: false,
        }
    }
}
pub fn eligible(f: &Folder) -> bool {
    !f.name.eq_ignore_ascii_case("INBOX")
        && !f.name.chars().any(char::is_control)
        && (!f.special_use || f.role == Some(Role::Junk))
}
/// Prefer an unambiguous server designation. An explicit mapping can
/// resolve multiple designations or supply a missing designation.
pub fn destination(folders: &[Folder], mapping: Option<&str>) -> Option<String> {
    let mut marked = folders.iter().filter(|f| eligible(f) && f.special_use);
    let first = marked.next();
    if let Some(folder) = first {
        if marked.next().is_none() {
            return Some(folder.name.clone());
        }
    }
    let name = mapping?;
    folders
        .iter()
        .find(|f| f.name == name && eligible(f) && (first.is_none() || f.special_use))
        .map(|f| f.name.clone())
}

#[derive(Serialize, Deserialize)]
struct Mapping {
    owner: Owner,
    name: String,
}
impl Local {
    pub fn junk_folder(&self) -> Option<Option<String>> {
        self.records(
            "junk",
            "RTO-JUNK-1\n",
            "robotou/mail/junk/v1",
            false,
            |rows: &mut Vec<Mapping>| {
                Some(
                    rows.iter()
                        .find(|r| r.owner == self.owner)
                        .map(|r| r.name.clone()),
                )
            },
        )
    }
    pub fn set_junk_folder(&self, name: &str) -> Option<()> {
        if name.is_empty()
            || name.len() > 1024
            || name.eq_ignore_ascii_case("INBOX")
            || name.chars().any(char::is_control)
        {
            return None;
        }
        self.records(
            "junk",
            "RTO-JUNK-1\n",
            "robotou/mail/junk/v1",
            true,
            |rows: &mut Vec<Mapping>| {
                rows.retain(|r| r.owner != self.owner);
                rows.push(Mapping {
                    owner: self.owner.clone(),
                    name: name.to_string(),
                });
                Some(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        testing::{
            stateful_imap_server_losing_responses, MockFolder, MockImapState, StatefulImapServer,
        },
        Account, Auth, MailError, Reply, Request, Worker,
    };
    use zeroize::Zeroizing;

    fn fixture(flags: Option<&str>, reject: bool, lost: &[&str]) -> (Worker, StatefulImapServer) {
        let mut state = MockImapState::default();
        state
            .folders
            .push(MockFolder::new("Quarantine", &["\\Junk"], 7));
        for f in &mut state.folders {
            f.permanent_flags = flags.map(str::to_owned);
            f.reject_keywords = reject
        }
        let inbox = state.folder_mut("INBOX").unwrap();
        for _ in 0..2 {
            inbox.push(&["$NotJunk"], b"Subject: sample\r\n\r\n".to_vec());
        }
        let server = stateful_imap_server_losing_responses(state, lost);
        let worker = Worker::spawn(Account {
            address: "a@example.test".into(),
            login: "a@example.test".into(),
            display_name: String::new(),
            imap: server.server(),
            smtp: server.server(),
            auth: Auth::Password {
                password: Zeroizing::new("test".into()),
            },
        });
        (worker, server)
    }
    fn run(w: &Worker, spam: bool, epoch: u32) -> Reply {
        let (folder, to) = if spam {
            ("INBOX", "Quarantine")
        } else {
            ("Quarantine", "INBOX")
        };
        assert!(w.send(Request::Move {
            ensure_category: false,
            folder: folder.into(),
            uid_validity: epoch,
            to: to.into(),
            uids: vec![1, 2],
            batch: Some(2),
            junk: Some(Classification::new(spam))
        }));
        w.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
    }
    #[test]
    fn names_are_hints_and_ambiguous_designations_require_mapping() {
        let mut f = Folder {
            name: "Spam".into(),
            shown: "Spam".into(),
            delimiter: None,
            role: Some(Role::Junk),
            special_use: false,
        };
        assert_eq!(destination(std::slice::from_ref(&f), None), None);
        assert_eq!(
            destination(std::slice::from_ref(&f), Some("Spam")).as_deref(),
            Some("Spam")
        );
        f.special_use = true;
        let mut other = f.clone();
        other.name = "Quarantine".into();
        assert_eq!(
            destination(std::slice::from_ref(&other), Some("Spam")).as_deref(),
            Some("Quarantine")
        );
        let both = [f, other];
        assert_eq!(destination(&both, None), None);
        assert_eq!(destination(&both, Some("Spam")).as_deref(), Some("Spam"));
    }
    #[test]
    fn junk_batch_sets_and_clears_keywords_then_returns_to_inbox() {
        for flags in ["\\*", "$Junk $NotJunk"] {
            let (w, server) = fixture(Some(flags), false, &[]);
            for spam in [true, false] {
                let reply = run(&w, spam, if spam { 1 } else { 7 });
                assert!(
                    matches!(&reply,Reply::Done(Request::Move{junk:Some(mode),..}) if mode.keywords),
                    "{reply:?}"
                );
                let state = server.state();
                let state = state.lock().unwrap();
                let moved = &state
                    .folder(if spam { "Quarantine" } else { "INBOX" })
                    .unwrap()
                    .messages;
                assert_eq!(moved.len(), 2);
                for m in moved {
                    assert_eq!(m.flags.iter().any(|k| k == "$Junk"), spam);
                    assert_eq!(m.flags.iter().any(|k| k == "$NotJunk"), !spam);
                }
            }
        }
    }
    #[test]
    fn absent_or_refused_keywords_still_move_and_unsafe_providers_stop() {
        for flags in [None, Some("\\*")] {
            let (w, server) = fixture(flags, true, &[]);
            let reply = run(&w, true, 1);
            assert!(
                matches!(&reply,Reply::Done(Request::Move{junk:Some(mode),..}) if !mode.keywords),
                "{reply:?}"
            );
            assert_eq!(
                server
                    .state()
                    .lock()
                    .unwrap()
                    .folder("Quarantine")
                    .unwrap()
                    .messages
                    .len(),
                2
            );
            assert_eq!(
                server
                    .log()
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|s| s.starts_with("UID STORE")),
                flags.is_some()
            );
        }
        let (w, server) = fixture(Some("\\*"), false, &[]);
        assert!(matches!(
            run(&w, true, 99),
            Reply::Failed {
                error: MailError::MailboxChanged,
                ..
            }
        ));
        server.state().lock().unwrap().capabilities = "IMAP4rev1".into();
        assert!(matches!(run(&w, true, 1), Reply::Failed { .. }));
        assert!(!server
            .log()
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.starts_with("UID ") || s.starts_with("EXPUNGE")));
    }
    #[test]
    fn changed_special_use_cannot_turn_a_preview_into_a_mapping() {
        let (w, server) = fixture(Some("\\*"), false, &[]);
        server
            .state()
            .lock()
            .unwrap()
            .folder_mut("Quarantine")
            .unwrap()
            .attributes
            .clear();
        assert!(matches!(
            run(&w, true, 1),
            Reply::Failed {
                error: MailError::MailboxChanged,
                ..
            }
        ));
        assert!(!server
            .log()
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.starts_with("UID ")));
    }
    #[test]
    fn lost_keyword_or_move_ack_never_replays() {
        for lost in ["UID STORE ", "UID MOVE "] {
            let (w, server) = fixture(Some("\\*"), false, &[lost]);
            assert!(matches!(
                run(&w, true, 1),
                Reply::Failed {
                    error: MailError::UnknownOutcome { .. },
                    ..
                }
            ));
            let log = server.log();
            let log = log.lock().unwrap();
            assert_eq!(log.iter().filter(|s| s.starts_with(lost)).count(), 1);
            if lost == "UID STORE " {
                assert!(!log.iter().any(|s| s.starts_with("UID MOVE ")))
            }
        }
    }
}
