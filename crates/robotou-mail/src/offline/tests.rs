use super::*;
use crate::net::{Security, Server};
use robotou_otp::{Cost, Unlocked};

fn owner(name: &str) -> Owner {
    Owner {
        address: "same@example.invalid".into(),
        login: name.into(),
        server: Server::new("127.0.0.1", 1143, Security::Plain),
    }
}
fn page(folder: &str, epoch: u32, title: &str) -> Reply {
    Reply::List {
        folder: folder.into(),
        total: 70,
        uid_validity: epoch,
        messages: vec![Summary {
            uid: 42,
            subject: title.into(),
            from: "Fixture".into(),
            size: 123,
            flagged: true,
            has_attachments: true,
            ..Summary::default()
        }],
    }
}
fn body(folder: &str, epoch: u32) -> Reply {
    Reply::Read {
        folder: folder.into(),
        uid_validity: Some(epoch),
        uid: 42,
        raw: vec![],
        message: Box::new(Message {
            text: "Full 秘密 Report 東京".into(),
            ..Message::default()
        }),
    }
}
fn receive(rx: Answer) -> Results {
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap()
        .expect("cache job")
}
fn search(c: &Client, o: &Owner, text: &str) -> Results {
    receive(c.request(
        o,
        Action::Search(SearchFilter {
            query: text.into(),
            ..SearchFilter::default()
        }),
    ))
}
fn observe(c: &Client, o: &Owner, r: Reply) {
    receive(c.observe(o, &r).unwrap());
}
fn opened(dir: &Path) -> (Arc<Keyring>, Client) {
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let client = Client::new(&ring, generation, &dir.join("accounts"));
    (ring, client)
}

#[test]
fn offline_scope_never_crosses_owner_server_folder_or_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let (_ring, c) = opened(dir.path());
    let a = owner("first");
    let b = owner("second");
    let mut other = a.clone();
    other.server.port += 1;
    observe(&c, &a, page("INBOX", 9, "untouched"));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    receive(c.request(&a, Action::Enable));
    observe(&c, &a, page("INBOX", 9, "Alpha"));
    observe(&c, &a, page("Other", 9, "Beta"));
    observe(&c, &b, page("INBOX", 9, "Not mine"));
    observe(&c, &a, body("INBOX", 9));
    for account in [&b, &other] {
        assert!(!search(&c, account, "").enabled);
        assert_eq!(search(&c, account, "").headers, 0);
    }
    let found = search(&c, &a, "秘密 report");
    assert_eq!(
        (found.headers, found.bodies, found.known, found.hits.len()),
        (2, 1, 140, 1)
    );
    assert_eq!(found.hits[0].summary.subject, "Alpha");
    let matches = receive(c.request(
        &a,
        Action::Search(SearchFilter {
            query: "東京".into(),
            unread_only: true,
            starred_only: true,
            has_attachment: true,
            ..SearchFilter::default()
        }),
    ));
    assert!(
        matches.hits.is_empty(),
        "opening the message marked it read"
    );
    observe(&c, &a, page("INBOX", 9, "Alpha"));
    assert_eq!(search(&c, &a, "東京").hits.len(), 1);
    observe(&c, &a, page("INBOX", 10, "Replacement"));
    assert_eq!(search(&c, &a, "東京").bodies, 0);
    assert_eq!(search(&c, &a, "").headers, 2);
    observe(&c, &a, page("Other", 0, "unsafe"));
    assert_eq!(search(&c, &a, "").headers, 1);
    observe(
        &c,
        &a,
        Reply::Done(Request::RenameFolder {
            from: "INBOX".into(),
            to: "Other".into(),
        }),
    );
    assert_eq!(search(&c, &a, "").headers, 0);
}

#[test]
fn offline_rejects_stale_clients_corruption_and_cross_vault_swaps() {
    let dir = tempfile::tempdir().unwrap();
    let (ring, c) = opened(dir.path());
    let o = owner("local");
    receive(c.request(&o, Action::Enable));
    observe(&c, &o, page("INBOX", 4, "PrivateSubject"));
    observe(&c, &o, body("INBOX", 4));
    let path = dir.path().join("accounts.offline");
    let bytes = std::fs::read_to_string(&path).unwrap();
    for secret in ["PrivateSubject", "秘密", "INBOX", "same@example.invalid"] {
        assert!(!bytes.contains(secret));
    }
    let other = Client::new(&ring, ring.generation(), &dir.path().join("other"));
    std::fs::copy(&path, dir.path().join("other.offline")).unwrap();
    assert!(other
        .request(&o, Action::Search(SearchFilter::default()))
        .recv()
        .unwrap()
        .is_none());
    ring.lock();
    assert!(c.request(&o, Action::Disable).recv().unwrap().is_none());
    let (_new, wrong) = opened(dir.path());
    assert!(wrong.request(&o, Action::Enable).recv().unwrap().is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
    std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    assert!(wrong.request(&o, Action::Enable).recv().unwrap().is_none());
    assert_eq!(
        std::fs::metadata(path).unwrap().len() as usize,
        bytes.len() / 2
    );
}

#[test]
fn offline_quota_and_clear_do_not_remove_other_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let (_ring, c) = opened(dir.path());
    let a = owner("first");
    let mut b = owner("second");
    b.address = "other@example.invalid".into();
    for o in [&a, &b] {
        receive(c.request(o, Action::Enable));
    }
    for n in 0..=MAX_FOLDERS {
        observe(&c, &a, page(&format!("F{n}"), 1, "Letter"));
    }
    let r = search(&c, &a, "");
    assert_eq!(r.headers, MAX_FOLDERS);
    assert!(!r.hits.iter().any(|h| h.folder == "F0"));
    observe(&c, &b, page("INBOX", 9, "Preserved"));
    receive(c.request(&a, Action::Disable));
    assert!(!search(&c, &a, "").enabled);
    receive(c.request(&a, Action::Enable));
    assert_eq!(search(&c, &a, "").headers, 0);
    assert_eq!(search(&c, &b, "preserved").hits.len(), 1);
    receive(c.forget(&b));
    assert!(!search(&c, &b, "").enabled);
    assert!(search(&c, &a, "").enabled);
    assert!(Body::new(&Message {
        text: "a".repeat(MAX_BODY + 1),
        ..Message::default()
    })
    .is_none());
}

#[test]
fn offline_flag_change_and_mailbox_reset_do_not_leave_false_matches() {
    let dir = tempfile::tempdir().unwrap();
    let (_ring, c) = opened(dir.path());
    let a = owner("first");
    receive(c.request(&a, Action::Enable));
    observe(&c, &a, page("INBOX", 9, "Alpha"));
    let change = Request::SetFlag {
        batch: None,
        folder: "INBOX".into(),
        uid_validity: 9,
        uids: vec![42],
        flag: "\\Flagged".into(),
        on: false,
    };
    if let Some(rx) = c.observe(&a, &Reply::Done(change.clone())) {
        receive(rx);
    }
    assert!(!search(&c, &a, "").hits[0].summary.flagged);
    if let Some(rx) = c.observe(
        &a,
        &Reply::Failed {
            request: change,
            error: MailError::MailboxChanged,
        },
    ) {
        receive(rx);
    }
    assert_eq!(search(&c, &a, "").headers, 0);
}

#[test]
fn sealed_mime_is_opt_in_identity_bound_and_deleted_with_its_catalog_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (ring, c) = opened(dir.path());
    let o = owner("first");
    let message = Identity {
        folder: "INBOX".into(),
        epoch: 9,
        uid: 42,
    };
    let raw = crate::testing::message_with_attachments();
    let keep = || {
        c.request(&o, Action::Keep(message.clone(), raw.clone()))
            .recv()
            .unwrap()
    };
    let get = || c.request(&o, Action::Raw(message.clone())).recv().unwrap();
    assert!(keep().is_none());
    receive(c.request(&o, Action::Enable));
    observe(&c, &o, page("INBOX", 9, "PrivateSubject"));
    receive(c.observe_peek(&o, &body("INBOX", 9)).unwrap());
    assert!(!search(&c, &o, "").hits[0].summary.seen);
    let r = keep().unwrap();
    assert!(r.hits[0].complete && r.bytes <= CACHE_BYTES);
    assert!(r.hits[0].attachments.iter().any(|n| n == "report.bin"));
    assert_eq!(get().unwrap().raw.unwrap(), raw);
    assert!(c
        .request(&owner("second"), Action::Raw(message.clone()))
        .recv()
        .unwrap()
        .is_none());
    let parts = dir.path().join("accounts.offline.parts");
    let file = parts.read_dir().unwrap().next().unwrap().unwrap().path();
    let data = std::fs::read(&file).unwrap();
    for needle in [
        "PrivateSubject",
        "alice@",
        "report.bin",
        "AAECAwQ=",
        "Fixture",
    ] {
        assert!(!String::from_utf8_lossy(&data).contains(needle));
    }
    let path = dir.path().join("accounts");
    let key = ring.get().0.unwrap().key;
    let mut model = Store::load(&path, &path.with_extension("offline"), &key).unwrap();
    model.trim_blobs(1);
    assert_eq!(model.blob_bytes(), 0);
    std::fs::write(&file, &data[..data.len() / 2]).unwrap();
    assert!(get().is_none());
    std::fs::write(&file, &data).unwrap();
    let orphan = parts.join("a".repeat(32) + ".seal");
    std::fs::write(&orphan, &data).unwrap();
    observe(&c, &o, page("INBOX", 9, "PrivateSubject"));
    assert!(file.exists() && !orphan.exists());
    observe(&c, &o, page("INBOX", 10, "New UID epoch"));
    assert!(get().is_none() && !file.exists());
    assert!(keep().is_none());
    ring.lock();
    assert!(get().is_none());
}

#[test]
fn independent_recovery_archive_rejects_stale_editors_and_preserves_corrupt_files() {
    let dir = tempfile::tempdir().unwrap();
    let (ring, c) = opened(dir.path());
    let local = Local {
        feed: Default::default(),
        client: c,
        owner: owner("one"),
    };
    let other = Local {
        feed: Default::default(),
        client: Client::new(&ring, ring.generation(), &dir.path().join("accounts")),
        owner: owner("two"),
    };
    let draft = crate::Draft {
        body: "sensitive body 私密".into(),
        bcc: "blind@example.invalid".into(),
        inline_attachments: vec![crate::AttachmentData {
            name: "report.bin".into(),
            mime: "application/octet-stream".into(),
            bytes: b"attachment contents".to_vec(),
        }],
        ..Default::default()
    };
    let first = local.save(None, Edit::capture(&draft).unwrap()).unwrap();
    assert!(other.read(&first).is_none() && other.discard(&first).is_none());
    let mut edit = Edit::capture(&draft).unwrap();
    edit.subject = "New edit".into();
    let latest = local.save(Some(&first), edit).unwrap();
    assert!(local.discard(&first).is_none() && local.save(Some(&first), Edit::default()).is_none());
    assert!(local
        .save(
            Some(&latest),
            Edit {
                body: "x".repeat(2 * 1024 * 1024 + 1),
                ..Default::default()
            }
        )
        .is_none());
    receive(local.client.request(&local.owner, Action::Enable));
    receive(local.client.request(&local.owner, Action::Disable));
    let read = local.read(&latest).unwrap().into_draft().unwrap();
    assert_eq!(read.subject, "New edit");
    assert_eq!(read.inline_attachments, draft.inline_attachments);
    assert_eq!(read.bcc, draft.bcc);
    let filename = dir.path().join("accounts.recovery");
    let sealed = std::fs::read_to_string(&filename).unwrap();
    for secret in [
        "New edit",
        "sensitive body",
        "blind@example",
        "report.bin",
        "attachment contents",
    ] {
        assert!(!sealed.contains(secret));
    }
    std::fs::write(&filename, "damaged").unwrap();
    assert!(local.save(None, Edit::default()).is_none());
    assert_eq!(std::fs::read_to_string(&filename).unwrap(), "damaged");
    std::fs::write(&filename, sealed).unwrap();
    assert!(local.discard(&latest).is_some());
    assert!(local.drafts().unwrap().is_empty());
    ring.lock();
    assert!(local.drafts().is_none() && local.save(None, Edit::default()).is_none());
}

#[test]
fn history_requires_a_known_anchor_and_never_crosses_a_reset() {
    let dir = tempfile::tempdir().unwrap();
    let (_ring, c) = opened(dir.path());
    let a = owner("first");
    receive(c.request(&a, Action::Enable));
    observe(&c, &a, page("INBOX", 9, "Head"));
    let older = |epoch, before| Reply::Older {
        folder: "INBOX".into(),
        epoch,
        before,
        id: 0,
        total: 70,
        more: true,
        messages: vec![Summary {
            uid: 18,
            subject: "Historical mail".into(),
            ..Default::default()
        }],
    };
    observe(&c, &a, older(9, 41));
    assert_eq!(search(&c, &a, "").headers, 1);
    observe(&c, &a, older(9, 42));
    observe(&c, &a, page("INBOX", 9, "Checked"));
    assert_eq!(search(&c, &a, "historical").hits.len(), 1);
    observe(&c, &a, page("INBOX", 10, "Reset"));
    observe(&c, &a, older(9, 42));
    assert_eq!(search(&c, &a, "").headers, 1);
    assert_eq!(search(&c, &a, "reset").hits[0].epoch, 10);
}

#[test]
fn indexed_pages_bind_filters_accounts_and_the_sealed_revision() {
    let dir = tempfile::tempdir().unwrap();
    let (ring, c) = opened(dir.path());
    let a = owner("first");
    let mut b = owner("second");
    b.address = "second@example.invalid".into();
    for o in [&a, &b] {
        receive(c.request(o, Action::Enable));
        observe(
            &c,
            o,
            Reply::List {
                folder: "INBOX".into(),
                uid_validity: 10,
                total: 80,
                messages: (1..=53)
                    .rev()
                    .map(|uid| Summary {
                        uid,
                        subject: format!("Café 東京 {uid}"),
                        flagged: true,
                        ..Default::default()
                    })
                    .collect(),
            },
        );
    }
    observe(&c, &a, page("other", 10, "other"));
    let query = Query {
        scope: Scope::Accounts(vec![a.clone(), b.clone()]),
        filter: SearchFilter {
            query: "CAFE\u{301} 東".into(),
            starred_only: true,
            ..Default::default()
        },
        cursor: None,
    };
    let run = |q| receive(c.request(&a, Action::Page(q)));
    let mut next = query.clone();
    let mut seen = HashSet::new();
    for n in 1..=3 {
        let page = run(next.clone());
        assert_eq!(
            (page.matches, page.page, page.headers, page.known),
            (106, n, 107, 230)
        );
        assert_eq!(page.hits.len(), if n == 3 { 6 } else { 50 });
        for h in page.hits {
            assert!(seen.insert((h.account, h.summary.uid)));
        }
        if n == 2 {
            let back = run(Query {
                cursor: page.previous,
                ..query.clone()
            });
            assert_eq!((back.page, back.hits[0].summary.uid), (1, 53));
        }
        next.cursor = page.next;
    }
    assert!(next.cursor.is_none());
    let mut later = query.clone();
    later.cursor = run(query.clone()).next;
    let mut changed = later.clone();
    changed.filter.unread_only = true;
    assert!(run(changed).stale);
    assert!(
        run(Query {
            scope: Scope::Account,
            ..later.clone()
        })
        .stale
    );
    assert_eq!(
        run(Query {
            scope: Scope::Accounts(vec![b]),
            ..query.clone()
        })
        .matches,
        53
    );
    assert_eq!(
        run(Query {
            scope: Scope::Folder("other".into()),
            ..query.clone()
        })
        .headers,
        1
    );
    observe(
        &c,
        &a,
        Reply::Done(Request::Delete {
            batch: None,
            folder: "INBOX".into(),
            uid_validity: 10,
            uids: vec![53],
            trash: None,
        }),
    );
    let stale = run(later);
    assert!(stale.stale && stale.hits.is_empty());
    assert_eq!(run(query.clone()).matches, 105);
    observe(&c, &a, page("INBOX", 11, "Mailbox reset"));
    assert_eq!(run(query.clone()).matches, 53);
    let path = dir.path().join("accounts.offline");
    let mut sealed = std::fs::read(&path).unwrap();
    sealed[50] ^= 1;
    std::fs::write(path, sealed).unwrap();
    assert!(c
        .request(&a, Action::Page(query.clone()))
        .recv()
        .unwrap()
        .is_none());
    ring.lock();
    assert!(c.request(&a, Action::Page(query)).recv().unwrap().is_none());
}

#[test]
fn encrypted_index_tracks_new_bodies_short_queries_and_legacy_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (ring, c) = opened(dir.path());
    let a = owner("first");
    receive(c.request(&a, Action::Enable));
    observe(&c, &a, page("INBOX", 9, "Meeting"));
    let mut reply = body("INBOX", 9);
    if let Reply::Read { message, .. } = &mut reply {
        message.to.push(crate::message::Mailbox {
            name: "山田太郎".into(),
            address: "recipient@example.invalid".into(),
        });
        message.text = "履歴を見る · 预算 · Re\u{301}sume\u{301} abcd".into();
    }
    receive(c.observe_peek(&a, &reply).unwrap());
    let run = |q: &str| {
        receive(c.request(
            &a,
            Action::Page(Query {
                filter: SearchFilter {
                    query: q.into(),
                    unread_only: true,
                    starred_only: true,
                    has_attachment: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        ))
        .matches
    };
    for q in [
        "山田",
        "recipient@",
        "履歴を見",
        "预",
        "算",
        "RÉSUMÉ",
        "b",
        "bc",
    ] {
        assert_eq!(run(q), 1, "{q}");
    }
    for q in ["履歴を見る预算", "abcde", "MeetingFixture"] {
        assert_eq!(run(q), 0);
    }
    let key = ring.get().0.unwrap().key;
    let path = dir.path().join("accounts.offline");
    let mut store = Store::load(&c.vault, &path, &key).unwrap();
    let row = &mut store.folders[0].rows[0];
    assert!(!row.grams_v1.is_empty());
    // Simulate a saturated signature, then an old catalog without signatures.
    row.grams_v1.fill(u64::MAX);
    let write = |store: &Store| {
        std::fs::write(
            &path,
            format!(
                "RTO-MAIL-1\n{}",
                key.seal(&serde_json::to_vec(store).unwrap())
            ),
        )
        .unwrap()
    };
    write(&store);
    assert_eq!(run("unrelated"), 0);
    store.folders[0].rows[0].grams_v1.clear();
    write(&store);
    assert_eq!(run("résumé"), 1);
    receive(c.observe_peek(&a, &body("INBOX", 9)).unwrap());
    assert_eq!(run("履歴"), 0);
    assert_eq!(run("秘密"), 1);
    let sealed = std::fs::read_to_string(path).unwrap();
    for s in ["秘密", "grams_v1", "recipient@", "Meeting"] {
        assert!(!sealed.contains(s));
    }
}

#[test]
fn cached_search_large_fixture() {
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    let (ring, c) = opened(dir.path());
    let a = owner("bench");
    let key = ring.get().0.unwrap().key;
    let path = dir.path().join("accounts.offline");
    let mut store = Store::load(&c.vault, &path, &key).unwrap();
    store.enabled.push(a.clone());
    // Stress the query engine beyond the production 12-folder retention cap.
    for n in 0..50 {
        let mut rows = Vec::new();
        for uid in 1..=200 {
            rows.push(Row {
                summary: Summary {
                    uid,
                    from: "Sender".into(),
                    subject: format!("Meeting {n}-{uid}"),
                    ..Default::default()
                },
                body: (uid <= 2).then(|| Body {
                    participants: "Support".into(),
                    text: format!("{} 東京 / 测试", "x".repeat(2048)),
                }),
                blob: None,
                folded: OnceLock::new(),
                grams_v1: vec![],
            });
        }
        store.folders.push(Folder {
            owner: a.clone(),
            name: format!("Folder {n}"),
            epoch: 1,
            total: 200,
            synced: 1,
            high_uid: 200,
            unread: Some(200),
            rows,
        });
    }
    let checks = std::cell::Cell::new(0);
    let cancel = || {
        checks.set(checks.get() + 1);
        checks.get() < 3
    };
    assert!(store
        .search(&a, &Query::default(), &[0; 32], 1, true, cancel)
        .is_none());
    assert_eq!(checks.get(), 3);
    let sealed = store.encode(&key, || true).unwrap();
    assert!(store.folders[0].rows[0].grams_v1.len() > 1);
    std::fs::write(&path, sealed).unwrap();
    let read = |query: &str| {
        let start = Instant::now();
        let result = receive(c.request(
            &a,
            Action::Page(Query {
                filter: SearchFilter {
                    query: query.into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        ));
        let elapsed = start.elapsed();
        assert_eq!(
            (result.headers, result.bodies, result.hits.len()),
            (10000, 100, 50)
        );
        assert_eq!(result.matches, if query.is_empty() { 10000 } else { 100 });
        elapsed
    };
    let cold = read("");
    for q in ["", "東京 / 测试"] {
        let mut times = (0..20).map(|_| read(q)).collect::<Vec<_>>();
        times.sort();
        eprintln!(
            "10k headers, 100 bodies, cold {cold:?}, query {q:?}, warm p95 {:?}",
            times[18]
        );
    }
}

#[test]
fn shared_feed_tracks_only_new_inbox_uids_and_seals_its_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let (ring, client) = opened(dir.path());
    let local = Local {
        client,
        owner: owner("feed"),
        feed: Default::default(),
    };
    receive(local.client.request(&local.owner, Action::Enable));
    let push = |epoch, uid: Option<u32>, seen| {
        let reply = Reply::Inbox {
            folder: "INBOX".into(),
            uid_validity: epoch,
            total: u32::from(uid.is_some()),
            messages: uid
                .into_iter()
                .map(|uid| Summary {
                    uid,
                    seen,
                    subject: "Private arrival".into(),
                    ..Default::default()
                })
                .collect(),
            unread: Some(u32::from(uid.is_some() && !seen)),
            push: true,
        };
        local.publish(&reply, Some(u32::from(uid.is_some() && !seen)), false);
        for answer in local.take_sync_writes() {
            receive(answer);
        }
        local.sync_snapshot(None).unwrap().arrivals
    };
    assert_eq!(push(9, None, false), 0);
    assert_eq!(push(9, Some(200), false), 1);
    assert_eq!(push(9, Some(200), true), 1);
    assert_eq!(push(9, Some(200), false), 1);
    assert_eq!(push(9, None, false), 1);
    assert_eq!(push(9, Some(150), false), 1);
    let key = ring.get().0.unwrap().key;
    let path = dir.path().join("accounts.offline");
    let stored = || {
        Store::load(&local.client.vault, &path, &key)
            .unwrap()
            .folders
            .remove(0)
    };
    let old = stored();
    assert_eq!((old.epoch, old.high_uid, old.unread), (9, 200, Some(1)));
    let sealed = std::fs::read_to_string(&path).unwrap();
    for text in ["Private arrival", "high_uid", "unread", "INBOX"] {
        assert!(!sealed.contains(text));
    }
    assert_eq!(push(10, Some(5), false), 1);
    assert_eq!(stored().high_uid, 5);
    let revision = local.sync_snapshot(None).unwrap().revision;
    assert!(local.sync_snapshot(Some(revision)).is_none());
    local.status("INBOX", Some((9, 10, 7)));
    assert_eq!(
        local
            .sync_snapshot(Some(revision))
            .unwrap()
            .folder("INBOX")
            .unwrap()
            .unread,
        None
    );
    local.status("Archive", Some((20, 100, 99)));
    assert_eq!(local.sync_snapshot(None).unwrap().arrivals, 1);
    ring.lock();
    assert!(local.sync_snapshot(None).is_none());
}
