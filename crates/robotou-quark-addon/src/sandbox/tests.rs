use super::*;

fn signed_in(root: &Path) -> Sandbox {
    let mut db = Sandbox::open(root).unwrap();
    db.authorize(Flow::Device, &false.into()).unwrap();
    db
}

#[test]
fn lost_replies_reconcile_exactly_once_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = signed_in(dir.path());
    for _ in 0..16 {
        db.upload_sample(true).unwrap();
    }
    assert_eq!(db.summary().unwrap().uncertain, 16);
    drop(db);
    let mut db = Sandbox::open(dir.path()).unwrap();
    assert_eq!(db.sync(), Err(Error::SignedOut));
    db.authorize(Flow::Device, &false.into()).unwrap();
    for _ in 0..4 {
        db.sync().unwrap();
        assert_eq!(db.list().unwrap().len(), 17);
        assert_eq!(db.summary().unwrap(), Summary::default());
    }
}

#[test]
fn offline_revocation_blocks_io_and_preserves_queue() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = signed_in(dir.path());
    db.set_online(false).unwrap();
    db.upload_sample(false).unwrap();
    assert_eq!(db.list(), Err(Error::Offline));
    db.revoke();
    assert_eq!(db.access(), Access::PendingRevocation);
    assert_eq!(db.download("welcome.txt", ""), Err(Error::SignedOut));
    assert_eq!(db.upload_sample(false), Err(Error::SignedOut));
    db.set_online(true).unwrap();
    assert_eq!(db.access(), Access::SignedOut);
    assert_eq!(db.summary().unwrap().queued, 1);
    assert_eq!(db.list(), Err(Error::SignedOut));
    drop(db);
    let mut db = signed_in(dir.path());
    assert_eq!(db.list().unwrap().len(), 1);
    db.set_online(false).unwrap();
    db.set_online(true).unwrap();
    assert_eq!(db.list().unwrap().len(), 2);
    assert_eq!(db.summary().unwrap(), Summary::default());
    db.revoke();
    assert_eq!(db.access(), Access::SignedOut);
}

#[test]
fn missing_evidence_never_replays_and_changed_file_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let db = signed_in(dir.path());
    let hash = digest(SAMPLE);
    let id = db.journal.enqueue("unknown", &hash).unwrap();
    db.journal.begin(id).unwrap();
    db.journal.enqueue("welcome.txt", &hash).unwrap();
    assert_eq!(db.download("welcome.txt", &hash).unwrap(), SAMPLE);
    db.server
        .execute("UPDATE samples SET body = x'42'", [])
        .unwrap();
    assert_eq!(db.download("welcome.txt", &hash), Err(Error::Conflict));
    for _ in 0..2 {
        db.sync().unwrap();
        assert_eq!(
            db.summary().unwrap(),
            Summary {
                queued: 0,
                uncertain: 1,
                conflicts: 1
            }
        );
        assert_eq!(db.list().unwrap().len(), 1);
        assert_eq!(db.list().unwrap()[0].2, 1);
    }
}
