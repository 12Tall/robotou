use super::tests::Mock;
use super::*;

#[test]
fn declining_does_not_freeze_a_create_or_approve_a_future_delete() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    bind(&db, "account", "calendar")?;
    let cal = Calendar::default();
    cal.save(&db, None, "2027-01-01 | Never send this draft")?;
    let mut peer = Mock::default();
    reviewed_run(&db, &mut peer, |_, _, _| Ok(false))?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sync_link WHERE sent IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    cal.save(&db, Some(events(&db)?[0].0), "2027-01-01 | Public")?;
    let mut count = 0;
    reviewed_run(&db, &mut peer, |write, _, _| {
        ensure!(
            matches!(write,Write::Create{spec,..} if spec.contains("Public")),
            "wrong proposal"
        );
        count += 1;
        Ok(true)
    })?;
    cal.delete(&db, events(&db)?[0].0)?;
    reviewed_run(&db, &mut peer, |write, base, approved| {
        ensure!(
            matches!(write, Write::Delete { .. }) && !approved && base.contains("Public"),
            "wrong deletion proposal"
        );
        count += 1;
        Ok(false)
    })?;
    assert_eq!(count, 2);
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_link", [], |r| r.get::<_, i64>(0))?,
        1
    );
    reviewed_run(&db, &mut peer, |_, _, _| Ok(true))?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_link", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn keep_both_detaches_local_copy_and_tracks_only_the_remote_version() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    bind(&db, "account", "calendar")?;
    let mut peer = Mock::default();
    let cal = Calendar::default();
    cal.save(&db, None, "2027-02-02 | Base")?;
    run(&db, &mut peer)?;
    let key = events(&db)?[0].0;
    cal.save(&db, Some(key), "2027-02-02 | Private")?;
    let record = Remote {
        id: "new-0".into(),
        etag: "v2".into(),
        spec: "2027-02-02 | From cloud".into(),
        transaction: None,
    };
    receive(&db, &Change::Put(record))?;
    resolve(&db, |_, _| Ok(false))?;
    assert_eq!(events(&db)?.len(), 1);
    // The same text on a newly bound link does not inherit earlier consent.
    assert!(resolve(&db, |_, _| {
        db.execute("UPDATE sync_link SET txid='replacement'", [])?;
        Ok(true)
    })
    .is_err());
    assert_eq!(events(&db)?.len(), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_conflicts", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    resolve(&db, |local, remote| {
        ensure!(
            local.unwrap().contains("Private") && remote.unwrap().contains("From cloud"),
            "wrong snapshots"
        );
        Ok(true)
    })?;
    let rows = events(&db)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1.title, "Private");
    assert_eq!(rows[1].1.title, "From cloud");
    assert_eq!(
        db.query_row("SELECT local_id FROM sync_link", [], |r| r.get::<_, i64>(0))?,
        rows[1].0 .0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_conflicts", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn edit_while_confirming_never_sends_an_unreviewed_payload() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    bind(&db, "account", "calendar")?;
    let cal = Calendar::default();
    cal.save(&db, None, "2027-01-01 | Original")?;
    let mut peer = Mock::default();
    let result = reviewed_run(&db, &mut peer, |_, _, _| {
        cal.save(&db, Some(events(&db)?[0].0), "2027-01-01 | New")?;
        Ok(true)
    });
    assert!(result.is_err());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sync_link WHERE sent IS NOT NULL OR remote_id IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    Ok(())
}
