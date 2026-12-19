use super::diagnostics::stored_reasons;
use super::*;
use std::collections::VecDeque;

mod recurrence;
mod window;
mod zones;

fn graph<F: FnMut(Request) -> Result<Reply>>(transport: F) -> Graph<F> {
    Graph {
        account: "fixture".into(),
        start: "2026-01-01".parse().unwrap(),
        end: "2028-01-01".parse().unwrap(),
        transport,
    }
}
fn event(id: &str, version: u32, title: &str) -> Value {
    json!({"id":id,"@odata.etag":format!("W/\"{version}\""),"subject":title,
        "type":"singleInstance","isAllDay":false,"isReminderOn":true,"reminderMinutesBeforeStart":15,
        "start":{"dateTime":"2027-06-10T23:00:00.0000000","timeZone":"UTC"},
        "end":{"dateTime":"2027-06-11T01:00:00.0000000","timeZone":"UTC"},
        "categories":["External", "robotou:work"],"attendees":[],"isOrganizer":true,"isCancelled":false})
}
fn delta(seq: usize, items: Vec<Value>) -> Value {
    json!({"@odata.deltaLink":format!("{DELTA}?$deltatoken={seq}"),"value":items})
}
fn local() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    bind(&db, "fixture", "primary")?;
    Ok(db)
}

#[test]
fn utc_offset_and_exclusive_all_day_boundaries_round_trip() -> Result<()> {
    let timed = "2027-06-11 07:00 +08:00 | Night | once | 15 | 09:00 | work";
    let v = encode(timed)?;
    assert_eq!(v["start"]["dateTime"], "2027-06-10T23:00:00");
    assert_eq!(v["end"]["dateTime"], "2027-06-11T01:00:00");
    assert_eq!(v["categories"], json!(["robotou:work"]));
    assert_eq!(v["isReminderOn"], true);
    assert_eq!(encode(&decode(&event("id", 1, "Night"))?.spec)?, v);
    for rule in ["once", "daily", "weekly", "monthly", "yearly"] {
        let spec = format!("2027-01-04 | 假期 | {rule} | 0 | 2027-01-04 | family");
        let mut data = encode(&spec)?;
        assert_eq!(data["end"]["dateTime"], "2027-01-05T00:00:00");
        assert_eq!(data["isAllDay"], true);
        assert_eq!(data["reminderMinutesBeforeStart"], 0);
        data["id"] = json!("item");
        data["@odata.etag"] = json!("W/\"v1\"");
        data["type"] = json!(if rule == "once" {
            "singleInstance"
        } else {
            "seriesMaster"
        });
        assert_eq!(decode(&data)?.spec, spec);
    }
    let holiday = encode("2028-02-28 | Trip | once | | 2028-02-29")?;
    assert_eq!(holiday["end"]["dateTime"], "2028-03-01T00:00:00");
    Ok(())
}

#[test]
fn unsupported_or_partial_graph_data_is_not_silently_rewritten() {
    for (field, value) in [
        ("subject", json!("bad | injected")),
        ("subject", json!("x\nline")),
        ("@odata.etag", json!("*")),
        ("type", json!("exception")),
        ("id", json!("")),
        (
            "start",
            json!({"dateTime":"2027-01-01T12:00:00","timeZone":"Unknown Standard Time"}),
        ),
        ("isAllDay", json!(true)),
        ("reminderMinutesBeforeStart", json!(1440)),
        (
            "recurrence",
            json!({"pattern":{"type":"weekly","interval":2},"range":{"type":"noEnd"}}),
        ),
    ] {
        let mut data = event("item", 1, "Plan");
        data[field] = value;
        assert!(decode(&data).is_err(), "{field}");
    }
    // No corresponding fixed Graph zone for this arbitrary offset.
    assert!(encode("2027-01-01 00:15 +08:17 | Month boundary | monthly").is_err());
}

fn weekly_master() -> Value {
    let mut master = event("master", 4, "Weekly");
    master["type"] = json!("seriesMaster");
    master["recurrence"] = json!({"pattern":{"type":"weekly","interval":1,"daysOfWeek":["thursday"]},
        "range":{"type":"noEnd","startDate":"2027-06-10","recurrenceTimeZone":"UTC"}});
    master
}

#[test]
fn series_protection_survives_pages_resume_and_later_deltas() -> Result<()> {
    for (kind, cancelled) in [("exception", false), ("occurrence", true)] {
        for interrupted in [false, true] {
            let db = local()?;
            let next = format!("{DELTA}?$skiptoken=second");
            let first = json!({"@odata.nextLink":next,"value":[
                {"id":"changed","type":kind,"seriesMasterId":"master","isCancelled":cancelled}
            ]});
            let second = delta(
                2,
                vec![
                    json!({"id":"normal","type":"occurrence","seriesMasterId":"master"}),
                    event("other", 1, "Other"),
                ],
            );
            let mut replies = VecDeque::from([first, second, weekly_master()]);
            if interrupted {
                let mut worker = graph(|_| {
                    if replies.len() == 2 {
                        anyhow::bail!("lost connection");
                    }
                    Ok((200, replies.pop_front().unwrap()))
                });
                assert!(run(&db, &mut worker).is_err());
                assert_eq!(state(&db, ("fixture", "primary"))?.0, next);
            }
            let mut worker = graph(|r| {
                assert_eq!(r.method, "GET");
                if replies.len() == 2 {
                    assert_eq!(r.url.as_str(), next);
                }
                Ok((200, replies.pop_front().unwrap()))
            });
            run(&db, &mut worker)?;
            assert_eq!(
                events(&db)?.len(),
                1,
                "ordinary occurrence unblocked {kind}"
            );
            assert_eq!(events(&db)?[0].1.title, "Other");
            let mut unsupported = weekly_master();
            unsupported["subject"] = json!("");
            for (seq, item) in [(3, unsupported), (4, weekly_master())] {
                run(
                    &db,
                    &mut graph(|_| Ok((200, delta(seq, vec![item.clone()])))),
                )?;
                assert_eq!(events(&db)?.len(), 1);
            }
            assert_eq!(stored_reasons(&db)?.values().sum::<i64>(), 1);
        }
    }
    Ok(())
}

#[test]
fn series_exceptions_block_writes_and_preserve_pending_edits() -> Result<()> {
    let db = local()?;
    run(
        &db,
        &mut graph(|_| Ok((200, delta(1, vec![weekly_master()])))),
    )?;
    let key = events(&db)?[0].0;
    Calendar::default().save(&db, Some(key), "2027-06-10 | Unsent | weekly")?;
    let mut pages = VecDeque::from([
        json!({"@odata.nextLink":format!("{DELTA}?$skiptoken=two"),"value":[
            {"type":"exception","id":"ex","seriesMasterId":"master"}
        ]}),
        delta(2, vec![weekly_master()]),
    ]);
    reviewed_run(
        &db,
        &mut graph(|_| Ok((200, pages.pop_front().unwrap()))),
        |_, _, _| panic!("offered a write for a protected series"),
    )?;
    assert_eq!(events(&db)?[0].1.title, "Unsent");
    assert_eq!(stored_reasons(&db)?.get("exception"), Some(&1));
    Ok(())
}

#[test]
fn series_legacy_cancellation_stays_blocked_until_verified_removal() -> Result<()> {
    let db = local()?;
    receive(&db, &Change::Unsupported("master".into(), "cancelled"))?;
    receive(&db, &Change::Unsupported("master".into(), "timezone"))?;
    receive(&db, &Change::Put(decode(&weekly_master())?))?;
    assert!(events(&db)?.is_empty());
    assert_eq!(stored_reasons(&db)?.get("cancelled"), Some(&1));
    receive(&db, &Change::Removed("master".into()))?;
    assert!(stored_reasons(&db)?.is_empty());
    Ok(())
}

#[test]
fn series_exception_lists_block_import_and_write_preflight() -> Result<()> {
    for field in ["exceptionOccurrences", "cancelledOccurrences"] {
        let mut master = weekly_master();
        master[field] = json!(["special"]);
        let mut peer = graph(|r| {
            assert_eq!(r.method, "GET");
            Ok((200, master.clone()))
        });
        assert!(peer.check_write("master", "W/\"4\"").is_err());
        assert!(matches!(
            peer.read_change(&master, &mut HashSet::new())?,
            Some(Change::Unsupported(_, _))
        ));
    }
    Ok(())
}

#[test]
fn primary_calendar_follows_validated_paging_and_loads_one_series_master() -> Result<()> {
    let db = local()?;
    let next = format!("{DELTA}?$skiptoken=opaque%2Bvalue");
    let master = weekly_master();
    let mut replies = VecDeque::from([
        json!({"@odata.nextLink":next,"value":[{"id":"o1","type":"occurrence","seriesMasterId":"master"},{"id":"o2","type":"occurrence","seriesMasterId":"master"}]}),
        master,
        delta(2, vec![event("single", 1, "Another")]),
    ]);
    let mut paths = vec![];
    let mut peer = graph(|r| {
        assert_eq!(r.method, "GET");
        assert!(r.prefer.contains("ImmutableId") && r.prefer.contains("UTC"));
        paths.push(r.url.to_string());
        Ok((200, replies.pop_front().unwrap()))
    });
    run(&db, &mut peer)?;
    assert_eq!(paths.len(), 3);
    assert!(paths[0].starts_with(DELTA) && paths[0].contains("startDateTime=2026-01-01"));
    assert!(paths[1].ends_with("/me/events/master"));
    assert_eq!(paths[2], next);
    let rows = events(&db)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1.repeat.to_string(), "weekly");
    Ok(())
}

#[test]
fn foreign_or_wrong_resource_cursors_are_never_requested_or_saved() -> Result<()> {
    for link in [
        "https://graph.microsoft.com.evil.invalid/v1.0/me/calendarView/delta?a=b",
        "http://graph.microsoft.com/v1.0/me/calendarView/delta?a=b",
        "https://graph.microsoft.com/v1.0/me/messages?a=b",
        "https://graph.microsoft.com:444/v1.0/me/calendarView/delta?a=b",
    ] {
        let db = local()?;
        let mut calls = 0;
        let mut peer = graph(|_| {
            calls += 1;
            ensure!(calls == 1, "unexpected request");
            Ok((
                200,
                json!({"value":[event("one",1,"Private")],"@odata.nextLink":link}),
            ))
        });
        assert!(run(&db, &mut peer).is_err());
        assert_eq!(calls, 1);
        assert!(events(&db)?.is_empty());
        assert_eq!(state(&db, ("fixture", "primary"))?.0, "");
    }
    Ok(())
}

#[test]
fn graph_create_echo_update_and_confirmed_delete_use_same_local_row() -> Result<()> {
    let db = local()?;
    let cal = Calendar::default();
    let original = "2027-06-11 07:00 +08:00 | Night | once | 15 | 09:00 | work";
    cal.save(&db, None, original)?;
    let mut calls = 0;
    let mut created = event("e/+id", 1, "Night");
    let mut edited = event("e/+id", 2, "Edited");
    edited["categories"] = json!(["External", "robotou:travel"]);
    let mut peer = graph(|r| {
        calls += 1;
        if matches!(calls, 4 | 5 | 7 | 8) {
            assert!(r.url.path().ends_with("/e%2F+id"), "{}", r.url.path());
        }
        Ok(match calls {
            1 => (200, delta(1, vec![])),
            2 => {
                assert_eq!(r.method, "POST");
                assert!(r.url.path().ends_with("/me/calendar/events"));
                assert!(r.body["transactionId"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()));
                created["transactionId"] = r.body["transactionId"].clone();
                (201, created.clone())
            }
            3 => (200, delta(2, vec![created.clone()])),
            4 => {
                assert_eq!(r.method, "GET");
                (200, created.clone())
            }
            5 => {
                assert_eq!(r.method, "PATCH");
                assert_eq!(r.if_match.as_deref(), Some("W/\"1\""));
                assert_eq!(
                    r.body,
                    json!({"subject":"Edited","categories":["External","robotou:travel"]})
                );
                (200, edited.clone())
            }
            6 => (200, delta(3, vec![edited.clone()])),
            7 => {
                assert_eq!(r.method, "GET");
                (200, edited.clone())
            }
            8 => {
                assert_eq!(r.method, "DELETE");
                assert_eq!(r.if_match.as_deref(), Some("W/\"2\""));
                (204, Value::Null)
            }
            _ => panic!("unexpected Graph request"),
        })
    });
    run(&db, &mut peer)?;
    let key = events(&db)?[0].0;
    cal.save(
        &db,
        Some(key),
        "2027-06-11 07:00 +08:00 | Edited | once | 15 | 09:00 | travel",
    )?;
    run(&db, &mut peer)?;
    let rows = events(&db)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].1.draft(),
        "2027-06-11 07:00 +08:00 | Edited | once | 15 | 09:00 | travel"
    );
    cal.delete(&db, rows[0].0)?;
    approve_delete(&db, key.0, "W/\"2\"")?;
    run(&db, &mut peer)?;
    assert_eq!(calls, 8);
    assert!(events(&db)?.is_empty());
    Ok(())
}

#[test]
fn removed_from_window_is_not_proof_of_deletion() -> Result<()> {
    let db = local()?;
    let removed = json!({"id":"e","@removed":{"reason":"deleted"}});
    let mut replies = VecDeque::from([
        (200, delta(1, vec![event("e", 1, "Before")])),
        (200, delta(2, vec![removed.clone()])),
        (200, event("e", 2, "Moved")),
        (200, delta(3, vec![removed.clone()])),
        (403, json!({"error":{"code":"ErrorAccessDenied"}})),
        (200, delta(3, vec![removed])),
        (404, json!({"error":{"code":"ErrorItemNotFound"}})),
    ]);
    let mut peer = graph(|r| {
        assert_eq!(r.method, "GET");
        Ok(replies.pop_front().unwrap())
    });
    run(&db, &mut peer)?;
    run(&db, &mut peer)?;
    assert_eq!(events(&db)?[0].1.title, "Moved");
    assert!(run(&db, &mut peer).is_err());
    assert_eq!(events(&db)?.len(), 1);
    run(&db, &mut peer)?;
    assert!(events(&db)?.is_empty());
    Ok(())
}

#[test]
fn unsupported_recurrence_and_cancellation_do_not_block_other_items_or_allow_overwrite(
) -> Result<()> {
    let db = local()?;
    let mut cancelled = event("previous", 2, "Cancelled");
    cancelled["isCancelled"] = json!(true);
    let mut finite = event("finite", 1, "Short series");
    finite["type"] = json!("seriesMaster");
    finite["recurrence"] = json!({"range":{"type":"numbered","numberOfOccurrences":3}});
    let mut pages = VecDeque::from([
        delta(1, vec![event("previous", 1, "Original")]),
        delta(
            2,
            vec![cancelled, finite, event("regular", 1, "Still received")],
        ),
        delta(3, vec![event("previous", 3, "Resumed")]),
    ]);
    let mut peer = graph(|r| {
        assert_eq!(r.method, "GET");
        Ok((200, pages.pop_front().unwrap()))
    });
    run(&db, &mut peer)?;
    let key = events(&db)?[0].0;
    Calendar::default().save(&db, Some(key), "2027-06-11 | Unsent edit")?;
    run(&db, &mut peer)?;
    let rows = events(&db)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1.title, "Unsent edit");
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_unsupported", [], |r| r
            .get::<_, i64>(0))?,
        2
    );
    run(&db, &mut peer)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_unsupported", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_conflicts", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn diagnose_legacy_skips_uses_only_scoped_get_and_no_database_writes() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE sync_scope(account TEXT,folder TEXT);
        INSERT INTO sync_scope VALUES('fixture','primary');
        CREATE TABLE sync_unsupported(remote_id TEXT PRIMARY KEY);
        INSERT INTO sync_unsupported VALUES('one'),('two'),('three');
        PRAGMA query_only=ON;",
    )?;
    let mut wrong = graph(|_| panic!("wrong calendar must not be queried"));
    wrong.account = "different".into();
    assert!(wrong.diagnose(&db).is_err());
    let mut peer = graph(|req| {
        assert_eq!(req.method, "GET");
        assert!(req.if_match.is_none() && req.body.is_null());
        let id = req.url.path_segments().unwrap().next_back().unwrap();
        let mut data = event(id, 1, "Private title");
        // A projection may omit the edit token. Diagnosis never prepares a write.
        data.as_object_mut().unwrap().remove("@odata.etag");
        match id {
            "one" => data["isCancelled"] = json!(true),
            "two" => data["reminderMinutesBeforeStart"] = json!(1440),
            "three" => return Ok((404, json!({"error":{"code":"ErrorItemNotFound"}}))),
            _ => panic!("not a skipped ID"),
        }
        Ok((200, data))
    });
    let report = peer.diagnose(&db)?;
    for key in ["cancelled", "reminder", "not_found"] {
        assert_eq!(report.get(key), Some(&1));
    }
    assert_eq!(report.len(), 3);
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sync_unsupported')",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn sync_migrates_old_skips_and_retains_non_private_reasons() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Calendar::SCHEMA)?;
    db.execute_batch(
        "CREATE TABLE sync_unsupported(remote_id TEXT PRIMARY KEY);
        INSERT INTO sync_unsupported VALUES('old');",
    )?;
    bind(&db, "fixture", "primary")?;
    bind(&db, "fixture", "primary")?;
    assert_eq!(stored_reasons(&db)?.get("legacy"), Some(&1));
    let mut item = event("one", 1, "Private | title");
    let mut p = graph(|req| {
        if req.url.path().ends_with("/events/old") {
            return Ok((404, json!({"error":{"code":"ErrorItemNotFound"}})));
        }
        Ok((200, delta(1, vec![item.clone()])))
    });
    run(&db, &mut p)?;
    let reasons = stored_reasons(&db)?;
    assert_eq!(reasons.get("title"), Some(&1));
    assert_eq!(reasons.get("not_found"), Some(&1));
    item["isCancelled"] = json!(true);
    let mut p = graph(|_| Ok((200, delta(2, vec![item.clone()]))));
    run(&db, &mut p)?;
    assert_eq!(stored_reasons(&db)?.get("cancelled"), Some(&1));
    Ok(())
}

#[test]
fn stale_etags_and_meeting_updates_fail_closed() {
    for kind in ["different version", "invited meeting", "missing organizer"] {
        let mut data = event("e", 1, "Meeting");
        match kind {
            "different version" => data["@odata.etag"] = json!("W/\"2\""),
            "invited meeting" => data["attendees"] = json!([{"type":"required"}]),
            _ => data["isOrganizer"] = Value::Null,
        }
        let mut peer = graph(|r| {
            assert_eq!(r.method, "GET");
            Ok((200, data.clone()))
        });
        assert!(peer
            .send(&Write::Delete {
                id: "e".into(),
                etag: "W/\"1\"".into()
            })
            .is_err());
    }
}
