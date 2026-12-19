use super::*;
use crate::{
    testing::{
        stateful_imap_server_losing_responses, MockFolder, MockImapState, StatefulImapServer,
    },
    Reply, Request, Worker,
};
use std::time::Duration;

struct Inbox {
    server: StatefulImapServer,
    vault: Fixture,
    example: String,
}
impl Inbox {
    fn new(lost: &[&str]) -> Self {
        let mut state = MockImapState::default();
        let example = mail("Invoice tax", "payment");
        state
            .folder_mut("INBOX")
            .unwrap()
            .push(&[], example.as_bytes());
        state.folders.push(MockFolder::new("Research", &[], 5));
        Self {
            server: stateful_imap_server_losing_responses(state, lost),
            vault: Fixture::new(),
            example,
        }
    }
    fn connect(&self) -> Worker {
        let account = Account {
            address: "user@example.test".into(),
            login: "user".into(),
            display_name: String::new(),
            imap: self.server.server(),
            smtp: Server::new("localhost", 465, Security::Tls),
            auth: Auth::Password {
                password: Zeroizing::new("fixture".into()),
            },
        };
        Worker::shared(
            account,
            &self.vault.dir.path().join("vault"),
            &self.vault.ring,
            self.vault.ring.generation(),
            false,
        )
    }
    fn push(&self, subject: &str) -> u32 {
        self.server
            .state()
            .lock()
            .unwrap()
            .folder_mut("INBOX")
            .unwrap()
            .push(&[], mail(subject, "payment").into_bytes())
    }
    fn writes(&self) -> Vec<String> {
        self.server
            .log()
            .lock()
            .unwrap()
            .iter()
            .filter(|line| {
                line.starts_with("UID STORE")
                    || line.starts_with("UID MOVE")
                    || line.starts_with("UID COPY")
            })
            .cloned()
            .collect()
    }
    fn enable(&self, l: &Local, index: usize) {
        let p = edit(
            l,
            &self.example,
            Edit::Automatic {
                index,
                enabled: true,
            },
        );
        assert!(p.automation.enabled.contains(&index));
        assert!(p.automation.waiting);
    }
    fn add(&self, l: &Local, effect: Effect, stop: bool) {
        let mut r = rule(MatchField::Subject, "invoice", stop);
        r.effect = effect;
        if effect != Effect::Move {
            r.destination.clear();
        }
        edit(l, &self.example, Edit::Save { rule: r });
    }
}
fn list(w: &Worker) -> Reply {
    assert!(w.send(Request::List {
        folder: "INBOX".into(),
        count: 50
    }));
    w.recv_timeout(Duration::from_secs(5)).unwrap()
}
fn sync(w: &Worker) {
    let r = list(w);
    assert!(matches!(r, Reply::List { .. }), "{r:?}");
}
#[test]
fn shared_worker_only_applies_consented_rules_to_new_inbox_uids() {
    let f = Inbox::new(&[]);
    let w = f.connect();
    let other = f.connect();
    let l = w.local().unwrap();
    f.add(&l, Effect::Star, true);
    f.add(&l, Effect::Read, false);
    sync(&w);
    f.push("invoice before consent");
    sync(&other);
    assert!(f.writes().is_empty());
    f.enable(&l, 0);
    f.enable(&l, 1);
    sync(&w);
    assert!(f.writes().is_empty());
    let uid = f.push("Invoice after consent");
    f.push("Meeting");
    sync(&other);
    sync(&w);
    let writes = f.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(writes[0].contains(&format!("UID STORE {uid} ")) && writes[0].contains("Flagged"));
    let p = view(&l, &f.example);
    assert_eq!(p.automation.history[0].outcome, Outcome::Applied);
    assert!(!p.automation.waiting);
    let p = train(&l, &f.example, "Bills");
    assert!(p.automation.enabled.is_empty());
    f.push("invoice after edit");
    sync(&other);
    assert_eq!(f.writes().len(), 1);
    drop(w);
    drop(other);
    drop(l);
    let restarted = f.connect();
    let p = view(&restarted.local().unwrap(), &f.example);
    assert!(p.automation.enabled.is_empty());
    assert_eq!(p.automation.history[0].uid, uid);
    sync(&restarted);
    assert_eq!(f.writes().len(), 1);
}

#[test]
fn category_can_move_once_without_applying_later_actions() {
    let f = Inbox::new(&[]);
    let w = f.connect();
    let l = w.local().unwrap();
    train(&l, &f.example, "Bills");
    train(&l, &mail("Flight boarding", "hotel"), "Travel");
    edit(
        &l,
        &f.example,
        Edit::Save {
            rule: rule(MatchField::Category, "Bills", false),
        },
    );
    f.add(&l, Effect::Read, false);
    f.enable(&l, 0);
    f.enable(&l, 1);
    sync(&w);
    f.push("Invoice tax receipt");
    sync(&w);
    f.push("Invoice tax receipt");
    sync(&w);
    let writes = f.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(writes[0].starts_with("UID MOVE"));
    assert_eq!(
        f.server
            .state()
            .lock()
            .unwrap()
            .folder("Research")
            .unwrap()
            .messages
            .len(),
        1
    );
    assert!(l.outbox().unwrap().is_empty());
}

#[test]
fn lost_flag_ack_is_durable_never_replayed_and_stops_the_chain() {
    let f = Inbox::new(&["UID STORE"]);
    let w = f.connect();
    let l = w.local().unwrap();
    f.add(&l, Effect::Star, false);
    f.add(&l, Effect::Move, false);
    f.enable(&l, 0);
    f.enable(&l, 1);
    sync(&w);
    let uid = f.push("Invoice pending");
    assert!(matches!(list(&w), Reply::Failed { .. }));
    let p = view(&l, &f.example);
    assert!(p.automation.enabled.is_empty());
    assert_eq!(p.automation.history[0].outcome, Outcome::Unknown);
    f.enable(&l, 0);
    sync(&w);
    sync(&w);
    assert_eq!(f.writes().len(), 1);
    // Simulate a second owner starting from an older baseline.
    let snapshot = f
        .server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .messages
        .pop()
        .unwrap();
    assert_eq!(snapshot.uid, uid);
    let server = f.server.state();
    f.enable(&l, 0);
    sync(&w);
    server
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .messages
        .push(snapshot);
    sync(&w);
    assert_eq!(f.writes().len(), 1);
    assert_eq!(
        view(&l, &f.example).automation.history[0].outcome,
        Outcome::Unknown
    );
}

#[test]
fn epoch_change_and_manual_stop_disarm_session() {
    let f = Inbox::new(&[]);
    let w = f.connect();
    let l = w.local().unwrap();
    f.add(&l, Effect::Read, false);
    f.enable(&l, 0);
    sync(&w);
    f.server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .uid_validity = 42;
    f.push("invoice next epoch");
    sync(&w);
    assert!(view(&l, &f.example).automation.enabled.is_empty());
    f.enable(&l, 0);
    sync(&w);
    edit(&l, &f.example, Edit::StopAll);
    f.push("invoice after stop");
    sync(&w);
    assert!(f.writes().is_empty());
    f.enable(&l, 0);
    sync(&w);
    f.vault.ring.lock();
    assert!(l.automation_token().is_none());
}

#[test]
fn move_without_native_support_never_falls_back_to_copy_delete() {
    let f = Inbox::new(&[]);
    f.server.state().lock().unwrap().capabilities = "IMAP4rev1 UIDPLUS".into();
    let w = f.connect();
    let l = w.local().unwrap();
    f.add(&l, Effect::Move, false);
    f.enable(&l, 0);
    sync(&w);
    f.push("Invoice");
    sync(&w);
    let p = view(&l, &f.example);
    assert_eq!(p.automation.history[0].outcome, Outcome::Skipped);
    assert!(p.automation.enabled.is_empty());
    assert!(f.writes().is_empty());
}

#[test]
fn background_refresh_ignores_probes_search_history_and_other_folders() {
    let f = Inbox::new(&[]);
    let w = f.connect();
    let l = w.local().unwrap();
    f.add(&l, Effect::Read, false);
    f.enable(&l, 0);
    sync(&w);
    f.push("Invoice background");
    for request in [
        Request::Search {
            folder: "INBOX".into(),
            filter: Default::default(),
            limit: 20,
        },
        Request::Older {
            folder: "INBOX".into(),
            epoch: 1,
            before: 2,
            id: 9,
        },
        Request::List {
            folder: "INBOX".into(),
            count: 1,
        },
        Request::List {
            folder: "Research".into(),
            count: 50,
        },
    ] {
        assert!(w.send(request));
        let reply = w.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
    }
    assert!(f.writes().is_empty());
    let done = w.track_refresh("INBOX".into(), 50);
    assert!(done.recv_timeout(Duration::from_secs(5)).unwrap());
    assert_eq!(f.writes().len(), 1);
    assert!(
        matches!(w.recv_timeout(Duration::from_secs(5)),Ok(Reply::List{messages,..}) if messages[0].seen)
    );
}

#[test]
fn disabled_rules_never_stop_an_enabled_one_and_drafts_are_ignored() {
    let f = Inbox::new(&[]);
    let w = f.connect();
    let l = w.local().unwrap();
    f.add(&l, Effect::Star, true);
    f.add(&l, Effect::Read, false);
    f.enable(&l, 1);
    sync(&w);
    f.server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .push(&["\\Draft"], f.example.as_bytes());
    let uid = f.push("Invoice new");
    sync(&w);
    let writes = f.writes();
    assert_eq!(writes.len(), 1);
    assert!(writes[0].contains(&format!("UID STORE {uid} ")) && writes[0].contains("Seen"));
    assert_eq!(view(&l, &f.example).automation.history[0].index, 1);
}
