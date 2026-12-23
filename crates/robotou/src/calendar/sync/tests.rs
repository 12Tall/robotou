use super::*;
use crate::personal::open;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Mock {
    log: Vec<Change>,
    records: BTreeMap<String, Remote>,
    writes: usize,
    lose_response: bool,
    other: bool,
    reject: bool,
}

impl Mock {
    fn put(&mut self, id: &str, spec: &str, transaction: Option<String>) -> Remote {
        let event = Remote {
            id: id.into(),
            etag: format!("v{}", self.log.len() + 1),
            spec: spec.into(),
            transaction,
        };
        self.records.insert(id.into(), event.clone());
        self.log.push(Change::Put(event.clone()));
        event
    }
    fn remove(&mut self, id: &str) {
        self.records.remove(id);
        self.log.push(Change::Removed(id.into()));
    }
}

impl Peer for Mock {
    fn scope(&self) -> (&str, &str) {
        (if self.other { "other" } else { "account" }, "calendar")
    }
    fn changes(&mut self, cursor: &str) -> Result<Option<Page>> {
        let start = if cursor.is_empty() {
            0
        } else {
            cursor.parse::<usize>()?
        };
        let end = (start + 2).min(self.log.len());
        Ok(Some(Page {
            changes: self.log[start..end].to_vec(),
            cursor: end.to_string(),
            more: end < self.log.len(),
        }))
    }
    fn send(&mut self, write: &Write) -> Result<Change> {
        self.writes += 1;
        ensure!(!self.reject, "precondition failed");
        let reply = match write {
            Write::Create { transaction, spec } => {
                if let Some(existing) = self
                    .records
                    .values()
                    .find(|e| e.transaction.as_ref() == Some(transaction))
                {
                    ensure!(&existing.spec == spec, "changed retry payload");
                    Change::Put(existing.clone())
                } else {
                    let id = format!("new-{}", self.log.len());
                    Change::Put(self.put(&id, spec, Some(transaction.clone())))
                }
            }
            Write::Update { id, etag, spec } => {
                ensure!(&self.records[id].etag == etag, "precondition failed");
                Change::Put(self.put(id, spec, None))
            }
            Write::Delete { id, etag } => {
                ensure!(&self.records[id].etag == etag, "precondition failed");
                self.remove(id);
                Change::Removed(id.clone())
            }
        };
        ensure!(!std::mem::take(&mut self.lose_response), "response lost");
        Ok(reply)
    }
}

fn setup() -> Result<(Connection, Mock)> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    bind(&db, "account", "calendar")?;
    Ok((db, Mock::default()))
}

#[test]
fn local_and_remote_create_update_delete_without_echo() -> Result<()> {
    let (db, mut peer) = setup()?;
    let cal = Calendar::default();
    cal.save(&db, None, "2028-02-29 | Trip | yearly")?;
    peer.put("external", "2028-02-29 20:00 +08:00 | Review", None);
    run(&db, &mut peer)?;
    assert_eq!(peer.records.len(), 2);
    let rows = events(&db)?;
    assert_eq!(rows.len(), 2);
    cal.save(&db, Some(rows[0].0), "2028-02-29 | Holiday | yearly")?;
    peer.put("external", "2028-02-29 20:00 +08:00 | Dinner", None);
    run(&db, &mut peer)?;
    run(&db, &mut peer)?;
    assert_eq!(peer.writes, 2);
    assert!(peer.records["new-1"].spec.contains("Holiday"));
    let rows = events(&db)?;
    assert_eq!(rows[1].1.title, "Dinner");
    assert_eq!(rows[1].0 .1, 2);
    cal.delete(&db, rows[0].0)?;
    peer.remove("external");
    run(&db, &mut peer)?;
    assert!(events(&db)?.is_empty());
    assert_eq!(
        peer.records.len(),
        1,
        "a missing local row alone is not deletion approval"
    );
    assert!(approve_delete(&db, rows[0].0 .0, "wrong").is_err());
    approve_delete(&db, rows[0].0 .0, &peer.records["new-1"].etag)?;
    run(&db, &mut peer)?;
    run(&db, &mut peer)?;
    assert!(peer.records.is_empty());
    assert_eq!(peer.writes, 3);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sync_trash WHERE spec LIKE '%Dinner%'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn delayed_create_response_and_offline_edits_survive_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let db = open(home.path(), Calendar::SCHEMA)?;
    let cal = Calendar::default();
    cal.save(&db, None, "2027-01-01 | Private before opt-in")?;
    bind(&db, "account", "calendar")?;
    cal.save(&db, None, "2027-01-02 | Draft")?;
    let mut peer = Mock {
        lose_response: true,
        ..Mock::default()
    };
    assert!(run(&db, &mut peer).is_err());
    assert_eq!(peer.records.len(), 1);
    // Delta delivery can lag behind a successful POST. The retry must have
    // the same transaction ID and body even if a user edited the event.
    peer.log.clear();
    let key = events(&db)?[1].0;
    cal.save(&db, Some(key), "2027-01-02 | Revised offline")?;
    drop(db);
    let db = open(home.path(), Calendar::SCHEMA)?;
    bind(&db, "account", "calendar")?;
    run(&db, &mut peer)?;
    run(&db, &mut peer)?;
    assert_eq!(peer.records.len(), 1);
    assert!(peer.records["new-0"].spec.contains("Revised offline"));
    assert_eq!(events(&db)?.len(), 2);
    Ok(())
}

#[test]
fn lost_create_followed_by_two_edits_conflicts_without_blocking_other_records() -> Result<()> {
    let (db, mut peer) = setup()?;
    let cal = Calendar::default();
    cal.save(&db, None, "2027-03-02 | First")?;
    peer.lose_response = true;
    assert!(run(&db, &mut peer).is_err());
    let transaction = peer.records["new-0"].transaction.clone();
    cal.save(&db, Some(events(&db)?[0].0), "2027-03-02 | Offline edit")?;
    // A delta page may contain only the latest state, not the original create.
    peer.put("new-0", "2027-03-02 | Online edit", transaction);
    peer.log.remove(0);
    peer.put("another", "2027-03-03 | Another", None);
    run(&db, &mut peer)?;
    run(&db, &mut peer)?;
    let rows = events(&db)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1.title, "Offline edit");
    assert_eq!(rows[1].1.title, "Another");
    assert_eq!(peer.writes, 1);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sync_conflicts WHERE remote_spec LIKE '%Online edit%'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn approval_does_not_transfer_to_another_version_and_unshared_deletes_do_not_upload() -> Result<()>
{
    let (db, mut peer) = setup()?;
    peer.put("one", "2028-01-01 | One", None);
    run(&db, &mut peer)?;
    let key = events(&db)?[0].0;
    let cal = Calendar::default();
    cal.delete(&db, key)?;
    approve_delete(&db, key.0, "v1")?;
    peer.put("one", "2028-01-01 | One", None);
    cal.save(&db, None, "2028-01-02 | Never upload")?;
    cal.delete(&db, events(&db)?[0].0)?;
    run(&db, &mut peer)?;
    assert_eq!(peer.writes, 0);
    assert_eq!(peer.records.len(), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_link", [], |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn concurrent_changes_preserve_both_and_never_resurrect_deleted_events() -> Result<()> {
    let (db, mut peer) = setup()?;
    for id in ["a", "b", "c"] {
        peer.put(id, "2029-04-01 | Original", None);
    }
    run(&db, &mut peer)?;
    let rows = events(&db)?;
    let cal = Calendar::default();
    for (key, _) in &rows[..2] {
        cal.save(&db, Some(*key), "2029-04-01 | Local")?;
    }
    cal.delete(&db, rows[2].0)?;
    approve_delete(&db, rows[2].0 .0, "v3")?;
    peer.put("a", "2029-04-01 | Remote", None);
    peer.remove("b");
    peer.put("c", "2029-04-01 | Remote", None);
    for _ in 0..2 {
        run(&db, &mut peer)?;
    }
    assert_eq!(peer.writes, 0);
    assert_eq!(peer.records.len(), 2);
    let rows = events(&db)?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(_, e)| e.title == "Local"));
    let (all,deleted,edits):(i64,i64,i64)=db.query_row("SELECT count(*),sum(remote_spec IS NULL),sum(remote_spec LIKE '%Remote%') FROM sync_conflicts",[],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    assert_eq!((all, deleted, edits), (3, 1, 2));
    Ok(())
}

#[test]
fn bad_page_rolls_back_and_wrong_account_or_rejected_write_cannot_advance_baseline() -> Result<()> {
    let (db, mut peer) = setup()?;
    assert!(bind(&db, "account", "other calendar").is_err());
    peer.put("first", "2027-01-01 | First", None);
    peer.put("bad", "not an event", None);
    assert!(run(&db, &mut peer).is_err());
    assert!(events(&db)?.is_empty());
    peer.log.pop();
    peer.other = true;
    assert!(run(&db, &mut peer).is_err());
    assert!(events(&db)?.is_empty());
    peer.other = false;
    run(&db, &mut peer)?;
    Calendar::default().save(&db, Some(events(&db)?[0].0), "2027-01-01 | Local")?;
    peer.reject = true;
    assert!(run(&db, &mut peer).is_err());
    peer.reject = false;
    run(&db, &mut peer)?;
    assert_eq!(peer.writes, 2);
    assert!(peer.records["first"].spec.contains("Local"));
    Ok(())
}

#[test]
fn calendar_destination_uploads_once_and_cannot_detach_a_frozen_post() -> Result<()> {
    use crate::calendar::destination::{Overview, Status};
    let (db, mut peer) = setup()?;
    let cal = Calendar::default();
    let dir = tempfile::tempdir()?;
    let overview = || Overview::load(&db, dir.path());
    let mut choice = overview()?.choice(None);
    assert!(choice.outlook);
    choice.outlook = false;
    let tx = db.unchecked_transaction()?;
    cal.save(&tx, None, "2028-02-29 | Private")?;
    let id = tx.last_insert_rowid();
    choice.apply(&tx, id)?;
    tx.commit()?;
    run(&db, &mut peer)?;
    assert_eq!(peer.writes, 0);
    let key = Key(id, 1);
    let mut choice = overview()?.choice(Some(key));
    assert!(!choice.outlook);
    choice.outlook = true;
    let tx = db.unchecked_transaction()?;
    choice.apply(&tx, id)?;
    tx.commit()?;
    assert_eq!(overview()?.status(key), Status::Queued);
    let mut stale = overview()?.choice(Some(key));
    stale.outlook = false;
    peer.lose_response = true;
    assert!(run(&db, &mut peer).is_err());
    assert_eq!(overview()?.status(key), Status::Unconfirmed);
    assert!(!overview()?.choice(Some(key)).selectable);
    let tx = db.unchecked_transaction()?;
    cal.save(&tx, Some(key), "2028-02-29 | Not public")?;
    assert!(stale.apply(&tx, id).is_err());
    tx.rollback()?;
    run(&db, &mut peer)?;
    run(&db, &mut peer)?;
    assert_eq!(overview()?.status(key), Status::Synced);
    assert_eq!(peer.writes, 1);
    assert_eq!(peer.records.len(), 1);
    assert!(events(&db)?[0].1.title == "Private");
    Ok(())
}

#[test]
fn summary_counts_large_calendars_without_changing_upload_state() -> Result<()> {
    use crate::calendar::destination::{summary, Access};
    let (db, _) = setup()?;
    let home = tempfile::tempdir()?;
    db.execute_batch(
        "WITH RECURSIVE series(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM series WHERE i<10000)
         INSERT INTO events(id,spec) SELECT i,'2027-01-01 | private' FROM series;
         UPDATE sync_link SET remote_id=local_id,base='2027-01-01 | private' WHERE local_id>10;
         UPDATE sync_link SET sent='unconfirmed' WHERE local_id IN (1,2,3);
         INSERT INTO sync_conflicts(local_id) VALUES(2);
         INSERT INTO sync_unsupported(remote_id) VALUES('12');
         UPDATE events SET spec='2027-01-02 | changed' WHERE id=11;
         DELETE FROM events WHERE id IN (10,13);",
    )?;
    let rows_before = db.total_changes();
    let calls = std::cell::Cell::new(0);
    assert!(summary(&db, home.path(), || {
        calls.set(calls.get() + 1);
        calls.get() == 50
    })
    .is_err());
    assert_eq!(calls.get(), 50);
    // Six unsent creates, one edit, two uncertain creates, three reviews.
    assert_eq!(
        summary(&db, home.path(), || false)?,
        (Access::Manual, [7, 2, 3, 9987])
    );
    assert_eq!(db.total_changes(), rows_before);
    Ok(())
}

#[test]
fn local_count_survives_binding_without_enrolling_private_events() -> Result<()> {
    use crate::calendar::destination::local_events;
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    db.execute(
        "INSERT INTO events(spec) VALUES('2027-01-01 | private')",
        [],
    )?;
    assert_eq!(local_events(&db)?, 1);
    bind(&db, "account", "calendar")?;
    db.execute("INSERT INTO events(spec) VALUES('2027-01-02 | queued')", [])?;
    assert_eq!(local_events(&db)?, 1);
    Ok(())
}
