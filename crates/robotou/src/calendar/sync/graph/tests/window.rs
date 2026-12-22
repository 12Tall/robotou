use super::*;

fn shift(peer: &mut Graph<impl FnMut(Request) -> Result<Reply>>, days: i64) {
    peer.start += TimeDelta::days(days);
    peer.end += TimeDelta::days(days);
}

fn pull(db: &Connection, days: i64, replies: Vec<Reply>) -> Result<()> {
    let mut replies = VecDeque::from(replies);
    let mut peer = graph(|r| {
        assert_eq!(r.method, "GET");
        replies.pop_front().context("unexpected request")
    });
    shift(&mut peer, days);
    reviewed_run(db, &mut peer, |_, _, _| panic!("unexpected upload"))?;
    assert!(replies.is_empty());
    Ok(())
}

#[test]
fn drains_the_old_delta_before_rolling_and_preserves_missing_rows() -> Result<()> {
    let db = local()?;
    let mut calls = Vec::new();
    let mut replies = VecDeque::from([
        delta(1, vec![event("keep", 1, "Keep"), event("old", 1, "Old")]),
        delta(2, vec![]),
        json!({"@odata.nextLink":format!("{DELTA}?$skiptoken=old"),"value":[]}),
        delta(3, vec![event("old", 2, "Drained")]),
        delta(4, vec![event("new", 1, "New")]),
        delta(5, vec![]),
    ]);
    for days in [0, 29, 30, 31] {
        let mut peer = graph(|r| {
            assert_eq!(r.method, "GET");
            calls.push(r.url);
            Ok((200, replies.pop_front().context("unexpected request")?))
        });
        shift(&mut peer, days);
        run(&db, &mut peer)?;
    }
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[1].query(), Some("$deltatoken=1"));
    assert_eq!(calls[2].query(), Some("$deltatoken=2"));
    assert_eq!(calls[3].query(), Some("$skiptoken=old"));
    let window = calls[4].query_pairs().collect::<Vec<_>>();
    assert_eq!(window[0].1, "2026-01-31T00:00:00Z");
    assert_eq!(window[1].1, "2028-01-31T00:00:00Z");
    assert_eq!(calls[5].query(), Some("$deltatoken=4"));
    let rows = events(&db)?;
    assert_eq!(
        rows.iter()
            .map(|(_, e)| e.title.as_str())
            .collect::<Vec<_>>(),
        ["Keep", "Drained", "New"]
    );
    Ok(())
}

#[test]
fn interrupted_roll_resumes_the_new_page_and_protects_offline_edits() -> Result<()> {
    let db = local()?;
    pull(&db, 0, vec![(200, delta(1, vec![event("e", 1, "Base")]))])?;
    Calendar::default().save(&db, Some(events(&db)?[0].0), "2027-06-10 | Local")?;
    let next = format!("{DELTA}?$skiptoken=new");
    let first = json!({"@odata.nextLink":next,"value":[
        {"id":"ex","type":"exception","seriesMasterId":"master"}
    ]});
    assert!(pull(
        &db,
        30,
        vec![(200, delta(2, vec![])), (200, first), (503, json!({}))]
    )
    .is_err());
    assert_eq!(state(&db, ("fixture", "primary"))?.0, next);
    let mut peer = graph(|r| {
        assert_eq!(r.url.as_str(), next);
        Ok((200, delta(3, vec![weekly_master(), event("e", 2, "Cloud")])))
    });
    shift(&mut peer, 31);
    run(&db, &mut peer)?;
    assert_eq!(events(&db)?.len(), 1);
    assert_eq!(events(&db)?[0].1.title, "Local");
    let spec: String = db.query_row("SELECT remote_spec FROM sync_conflicts", [], |r| r.get(0))?;
    assert_eq!(Event::parse(&spec)?.title, "Cloud");
    assert_eq!(stored_reasons(&db)?.get("exception"), Some(&1));
    Ok(())
}

#[test]
fn failed_new_window_keeps_the_drained_cursor_until_a_page_commits() -> Result<()> {
    let db = local()?;
    pull(&db, 0, vec![(200, delta(1, vec![]))])?;
    let invalid = delta(3, vec![event("partial", 1, "Rollback"), json!({})]);
    assert!(pull(&db, 32, vec![(200, delta(2, vec![])), (200, invalid)]).is_err());
    assert!(events(&db)?.is_empty());
    assert_eq!(
        state(&db, ("fixture", "primary"))?.0,
        format!("{DELTA}?$deltatoken=2")
    );
    pull(
        &db,
        33,
        vec![(200, delta(4, vec![])), (200, delta(5, vec![]))],
    )?;
    pull(&db, 34, vec![(200, delta(6, vec![]))])
}

#[test]
fn an_expired_page_of_the_fresh_scan_does_not_start_a_reset_loop() -> Result<()> {
    let db = local()?;
    pull(&db, 0, vec![(200, delta(1, vec![]))])?;
    let next = format!("{DELTA}?$skiptoken=fresh");
    let mut tries = 0;
    let mut peer = graph(|r| {
        tries += 1;
        assert_eq!(r.method, "GET");
        Ok(match tries {
            1 | 3 => (410, Value::Null),
            2 => (200, json!({"@odata.nextLink":next,"value":[]})),
            _ => panic!("restarted a second time"),
        })
    });
    assert!(run(&db, &mut peer).is_err());
    assert_eq!(tries, 3);
    assert_eq!(state(&db, ("fixture", "primary"))?.0, next);
    Ok(())
}

#[test]
fn expiry_restarts_once_but_other_errors_never_reset_the_cursor() -> Result<()> {
    let db = local()?;
    pull(&db, 0, vec![(200, delta(1, vec![event("e", 1, "Keep")]))])?;
    let before = state(&db, ("fixture", "primary"))?;
    for status in [401, 403, 429, 503] {
        let mut tries = 0;
        let mut peer = graph(|_| {
            tries += 1;
            Ok((status, json!({})))
        });
        assert!(run(&db, &mut peer).is_err());
        assert_eq!(tries, 1);
        assert_eq!(state(&db, ("fixture", "primary"))?, before);
    }
    let mut tries = 0;
    let mut peer = graph(|r| {
        tries += 1;
        assert!(tries <= 2);
        assert_eq!(r.url.as_str().contains("startDateTime="), tries == 2);
        Ok((410, json!({"error":{"code":"syncStateNotFound"}})))
    });
    assert!(run(&db, &mut peer).is_err());
    assert_eq!(tries, 2);
    assert_eq!(state(&db, ("fixture", "primary"))?, before);
    pull(
        &db,
        8,
        vec![
            (410, json!({"error":{"code":"syncStateNotFound"}})),
            (200, delta(2, vec![])),
        ],
    )?;
    assert_eq!(events(&db)?[0].1.title, "Keep");
    pull(&db, 31, vec![(200, delta(3, vec![]))])
}
