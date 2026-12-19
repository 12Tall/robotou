use super::*;
use crate::net::{Security, Server};
use crate::testing::{
    fake_smtp_server_with_data_ack, stateful_imap_server, MockFolder, MockImapState,
};
use crate::{Auth, Draft, Reply, Request, Worker};
use robotou_otp::{Cost, Unlocked};

fn account() -> Account {
    Account {
        address: "me@example.test".into(),
        login: "me@example.test".into(),
        display_name: String::new(),
        imap: Server::new("127.0.0.1", 9, Security::Plain),
        smtp: Server::new("127.0.0.1", 9, Security::Plain),
        auth: Auth::Password {
            password: Zeroizing::new("fixture".into()),
        },
    }
}

fn unlock(ring: &Arc<Keyring>) -> u64 {
    ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    })
}

#[test]
fn headers_survive_reopen_but_stay_inside_their_owner_and_generation() {
    let mut initial = MockImapState::default();
    initial
        .folders
        .push(MockFolder::new("Quarantine", &["\\Junk"], 8));
    initial
        .folders
        .push(MockFolder::new("Quarantine/sub", &[], 9));
    let excluded = ["Trash", "Drafts", "Quarantine", "Quarantine/sub"];
    for folder in excluded {
        initial
            .folder_mut(folder)
            .unwrap()
            .push(&[], b"From: excluded@example.test\r\n\r\n".to_vec());
    }
    initial.folder_mut("INBOX").unwrap().push(&[], b"From: Alice <A.B+tag@Example.test>\r\nReply-To: contact@example.test\r\nTo: me@example.test, a.b+tag@example.test\r\nCc: copy@example.test\r\nBcc: invisible@example.test\r\n\r\nFrom: body@example.test".to_vec());
    let imap = stateful_imap_server(initial);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault");
    let mut a = account();
    a.imap = imap.server();
    let ring = Keyring::new();
    let generation = unlock(&ring);
    let worker = Worker::shared(a.clone(), &path, &ring, generation, false);
    worker.send(Request::Folders);
    assert!(matches!(worker.recv(), Some(Reply::Folders(_))));
    for folder in excluded.into_iter().chain(["INBOX"]) {
        worker.send(Request::List {
            folder: folder.into(),
            count: 10,
        });
        assert!(matches!(worker.recv(), Some(Reply::List { .. })));
    }
    let book = worker.contacts().unwrap();
    let data = book.snapshot().unwrap();
    let addresses: Vec<_> = data.contacts.iter().map(|c| c.address.as_str()).collect();
    assert_eq!(
        addresses,
        [
            "A.B+tag@example.test",
            "a.b+tag@example.test",
            "contact@example.test",
            "copy@example.test"
        ]
    );
    let disk = std::fs::read_to_string(path.with_extension("contacts")).unwrap();
    assert!(disk.starts_with(PREFIX) && !disk.contains("example.test") && !disk.contains("Alice"));
    drop(worker);
    crate::Vault::create_with_key(&path, ring.get().0.unwrap().key).unwrap();
    ring.lock();
    assert!(book.snapshot().is_none());
    assert!(book.change(Change::Clear).is_none());
    let fresh = Keyring::new();
    let vault = crate::Vault::open(&path, "fixture").unwrap();
    let gen2 = fresh.unlock(Unlocked {
        key: vault.key().clone(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let reopened = Book::new(&path, &fresh, gen2, &a);
    assert!(reopened.snapshot().unwrap().contacts == data.contacts);
    a.login = "different".into();
    assert!(Book::new(&path, &fresh, gen2, &a)
        .snapshot()
        .unwrap()
        .contacts
        .is_empty());
    std::fs::write(path.with_extension("contacts"), "damaged").unwrap();
    assert!(reopened.change(Change::Clear).is_none());
    assert_eq!(
        std::fs::read_to_string(path.with_extension("contacts")).unwrap(),
        "damaged"
    );
}

#[test]
fn only_acknowledged_smtp_counts_to_and_cc_once() {
    for (accept, ack) in [(false, true), (true, false), (true, true)] {
        let fixture = fake_smtp_server_with_data_ack("PLAIN", accept, ack);
        let mut a = account();
        a.smtp = fixture.server();
        let dir = tempfile::tempdir().unwrap();
        let ring = Keyring::new();
        let worker = Worker::shared(a, &dir.path().join("vault"), &ring, unlock(&ring), false);
        let book = worker.contacts().unwrap();
        let draft = Draft {
            to: "Test <one@example.test>".into(),
            cc: "two@example.test, one@example.test".into(),
            bcc: "hidden@example.test".into(),
            body: "body@example.test".into(),
            ..Draft::default()
        };
        assert!(book.snapshot().unwrap().contacts.is_empty());
        worker.local().unwrap().set_undo_seconds(0).unwrap();
        worker.send(Request::Send { draft, sent: None });
        let reply = worker.recv().unwrap();
        assert_eq!(matches!(reply, Reply::Sent { .. }), accept && ack);
        let data = book.snapshot().unwrap();
        if accept && ack {
            assert_eq!(data.contacts.len(), 2);
            assert_eq!(data.contacts[0].address, "one@example.test");
            assert_eq!(data.contacts[1].address, "two@example.test");
            assert!(data.contacts.iter().all(|c| c.use_count == 1));
        } else {
            assert!(data.contacts.is_empty());
        }
    }
}

#[test]
fn manual_names_rank_suppression_and_learning_controls() {
    let dir = tempfile::tempdir().unwrap();
    let ring = Keyring::new();
    let book = Book::new(&dir.path().join("vault"), &ring, unlock(&ring), &account());
    let addr = |s: &str| format!("{s}@example.test");
    let learn = |s: &str| {
        book.learn(
            std::iter::once((
                Mailbox {
                    address: addr(s),
                    name: "Fake".into(),
                },
                10,
            )),
            false,
        )
    };
    book.change(Change::Save {
        address: addr("z"),
        name: "小明".into(),
    })
    .unwrap();
    for s in ["a", "b", "d", "z", "c", "bad\u{202e}", "x,y", "x\n"] {
        learn(s);
    }
    let data = book
        .change(Change::Pin {
            address: addr("d"),
            pinned: true,
        })
        .unwrap();
    assert_eq!(data.contacts.len(), 5);
    assert_eq!(data.contacts[0].address, addr("d"));
    assert_eq!(data.contacts[1].name, "小明");
    assert_eq!(data.matches("小").next().unwrap().address, addr("z"));
    book.change(Change::Forget { address: addr("b") }).unwrap();
    book.change(Change::Block {
        address: addr("a"),
        blocked: true,
    })
    .unwrap();
    book.change(Change::Clear).unwrap();
    for s in ["a", "b", "c"] {
        learn(s);
    }
    let data = book.change(Change::Learning { enabled: false }).unwrap();
    assert_eq!(data.contacts.len(), 3);
    assert_eq!(data.matches("example").count(), 2);
    learn("e");
    assert_eq!(book.snapshot().unwrap().contacts.len(), 3);
    book.change(Change::Learning { enabled: true }).unwrap();
    learn("e");
    assert_eq!(book.snapshot().unwrap().contacts.len(), 4);
}

#[test]
fn learned_cap_preserves_manual_pinned_and_recently_used_entries() {
    let mut data = Data::default();
    let entry = |i: usize| Mailbox {
        address: format!("c{i}@example.test"),
        name: String::new(),
    };
    data.change(Change::Save {
        address: entry(0).address,
        name: "Saved".into(),
    })
    .unwrap();
    data.learn(vec![(entry(1), 1), (entry(2), 2)], false);
    data.change(Change::Pin {
        address: entry(1).address,
        pinned: true,
    })
    .unwrap();
    data.learn(vec![(entry(2), 3)], true);
    data.learn(
        (3..LIMIT + 3).map(|i| (entry(i), i as i64)).collect(),
        false,
    );
    assert_eq!(data.entries.len(), LIMIT + 2);
    for i in [0, 1, 2] {
        assert!(data.entries.contains_key(&entry(i).address));
    }
    assert!(!data.entries.contains_key(&entry(3).address));
    data.change(Change::Pin {
        address: entry(1).address,
        pinned: false,
    })
    .unwrap();
    assert_eq!(data.entries.len(), LIMIT + 1);
    assert_eq!(data.entries[&entry(0).address].name, "Saved");
}
