use super::*;

#[test]
fn graph_write_count_excludes_reads_unconfirmed_and_rejected_requests() {
    let writes = CloudWrites::default();
    for (method, status) in [("GET", 200), ("POST", 202), ("PATCH", 412), ("DELETE", 404)] {
        writes.record(method, status);
    }
    assert_eq!(writes.count(), 0);
    for (method, status) in [("POST", 201), ("PATCH", 200), ("DELETE", 204)] {
        writes.record(method, status);
    }
    assert_eq!(writes.count(), 3);
}

fn expected_report(download_only: bool, writes: u32, pending: bool, local: i64) -> Outcome {
    Outcome::Planner(PlannerReport {
        download_only,
        writes,
        pending,
        local,
        skipped: false,
    })
}

#[test]
fn sealed_grant_rejects_another_profile_module_or_key_and_rotates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let _lease = lock(path)?;
    assert!(lock(path).is_err());
    let key = robotou_vault::SealKey::new("fixture password", robotou_vault::Cost::MIN)?;
    let wrong = robotou_vault::SealKey::new("other", robotou_vault::Cost::MIN)?;
    let mut grant = Grant::new(
        path,
        "calendar",
        "11111111-2222-4333-8444-555555555555",
        "primary",
        false,
        "fixture-private".into(),
    )?;
    grant.save(path, &key)?;
    assert!(!std::fs::read_to_string(path.join(FILE))?.contains("fixture-private"));
    assert!(Grant::load(path, "todo", &key).is_err());
    assert!(Grant::load(path, "calendar", &wrong).is_err());
    let other = tempfile::tempdir()?;
    std::fs::copy(path.join(FILE), other.path().join(FILE))?;
    assert!(Grant::load(other.path(), "calendar", &key).is_err());
    let reply = tokens(
        READ_SCOPE,
        json!({"token_type":"Bearer","scope":"Calendars.Read","access_token":"a","refresh_token":"new"}),
    )?;
    grant.rotate(path, &key, reply.refresh)?;
    grant.rotate(path, &key, None)?;
    let saved = Grant::load(path, "calendar", &key)?;
    assert_eq!(saved.refresh, "new");
    assert!(!saved.upload);
    Ok(())
}

#[test]
fn scope_and_transport_never_grant_background_deletion() {
    for module in ["calendar", "todo"] {
        assert!(scope(module, false).ends_with(".Read"));
        assert!(scope(module, true).ends_with(".ReadWrite"));
        for method in ["PATCH", "POST", "DELETE", "PUT"] {
            assert!(!allowed(false, method));
        }
        assert!(allowed(true, "PATCH") && allowed(true, "POST"));
        assert!(!allowed(true, "DELETE"));
    }
    assert!(tokens(
        scope("todo", true),
        json!({"token_type":"Bearer","scope":"Calendars.ReadWrite","access_token":"x"})
    )
    .is_err());
}

#[test]
fn scheduled_todo_tracks_only_the_explicitly_linked_lists_and_never_writes_in_read_mode(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let db = open_bound(root, "todo", "primary", true)?;
    db.execute(
        "INSERT INTO todo_lists(id,name,cutoff) VALUES('second','Work',0)",
        [],
    )?;
    let key = SealKey::new("fixture password", robotou_vault::Cost::MIN)?;
    let mut grant = Grant::new(
        root,
        "todo",
        "11111111-2222-4333-8444-555555555555",
        "primary",
        false,
        "old".into(),
    )?;
    grant.save(root, &key)?;
    let mut seen = Vec::new();
    for n in 1..=2 {
        let outcome = cycle(
            root,
            &key,
            &mut grant,
            || true,
            |_, _| {
                Ok((
                    200,
                    json!({
                        "token_type":"Bearer","scope":"Tasks.Read","access_token":"test","refresh_token":"rotated"
                    }),
                ))
            },
            |_, r| {
                assert_eq!(r.method, "GET");
                let lists = "https://graph.microsoft.com/v1.0/me/todo/lists";
                if r.url.as_str() == lists {
                    return Ok((
                        200,
                        json!({"value":[
                            {"id":"primary","displayName":"Main","wellknownListName":"defaultList","isOwner":true,"isShared":false},
                            {"id":"second","displayName":"Renamed","wellknownListName":"none","isOwner":true,"isShared":false},
                            {"id":"third","displayName":"Work","wellknownListName":"none","isOwner":true,"isShared":false}
                        ]}),
                    ));
                }
                if n == 2 {
                    assert_eq!(r.url.query(), Some("$deltatoken=1"));
                }
                seen.push(r.url.path().to_owned());
                Ok((
                    200,
                    json!({"value":[],"@odata.deltaLink":format!("https://graph.microsoft.com{}?$deltatoken={n}",r.url.path())}),
                ))
            },
        )?;
        assert!(outcome == expected_report(true, 0, false, 0));
    }
    assert_eq!(seen.len(), 4);
    for pair in seen.as_chunks::<2>().0 {
        assert!(
            pair[0].ends_with("/primary/tasks/delta") && pair[1].ends_with("/second/tasks/delta")
        );
    }
    Ok(())
}

#[test]
fn scheduled_sync_drains_a_legacy_cursor_and_rebases_only_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let db = open_bound(root, "calendar", "fixture", true)?;
    let old = format!("{DELTA}?$skiptoken=legacy");
    db.execute("UPDATE sync_scope SET cursor=?", [&old])?;
    let key = SealKey::new("fixture password", robotou_vault::Cost::MIN)?;
    let mut grant = Grant::new(
        root,
        "calendar",
        "11111111-2222-4333-8444-555555555555",
        "fixture",
        false,
        "old".into(),
    )?;
    grant.save(root, &key)?;
    let mut urls = Vec::new();
    for _ in 0..2 {
        let outcome = cycle(
            root,
            &key,
            &mut grant,
            || true,
            |_, _| {
                Ok((
                    200,
                    json!({
                        "token_type":"Bearer","scope":"Calendars.Read",
                        "access_token":"a","refresh_token":"rotated"
                    }),
                ))
            },
            |_, r| {
                assert_eq!(r.method, "GET");
                if r.url.as_str() == IDENTITY {
                    return Ok((
                        200,
                        json!({"id":"fixture","owner":{"address":"local@example.invalid"}}),
                    ));
                }
                urls.push(r.url);
                Ok((
                    200,
                    json!({"@odata.deltaLink":format!("{DELTA}?$deltatoken={}",urls.len()),"value":[]}),
                ))
            },
        )?;
        assert!(outcome == expected_report(true, 0, false, 0));
    }
    assert_eq!(urls.len(), 3);
    assert_eq!(urls[0].as_str(), old);
    assert!(urls[1].as_str().contains("startDateTime="));
    assert_eq!(urls[2].query(), Some("$deltatoken=2"));
    Ok(())
}

#[test]
fn offline_calendar_rechecks_binding_before_rotation_and_never_sends_deletes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let db = open_bound(root, "calendar", "fixture", true)?;
    Calendar::default().save(
        &db,
        None,
        "2027-06-11 07:00 +08:00 | Night | once | 15 | 09:00 | work",
    )?;
    let key = robotou_vault::SealKey::new("fixture password", robotou_vault::Cost::MIN)?;
    let mut grant = Grant::new(
        root,
        "calendar",
        "11111111-2222-4333-8444-555555555555",
        "fixture",
        false,
        "old".into(),
    )?;
    grant.save(root, &key)?;
    let auth = |_: &Grant, permission: &str| {
        Ok((
            200,
            json!({"token_type":"Bearer","scope":permission,"access_token":"a","refresh_token":"rotated"}),
        ))
    };
    let identity = |account: &str| {
        Ok((
            200,
            json!({"id":account,"owner":{"address":"local@example.invalid"}}),
        ))
    };
    assert!(cycle(
        root,
        &key,
        &mut grant,
        || true,
        auth,
        |_, r| {
            assert_eq!(r.url.as_str(), IDENTITY);
            identity("other")
        }
    )
    .is_err());
    assert_eq!(Grant::load(root, "calendar", &key)?.refresh, "old");
    let mut post = 0;
    let mut exchange = |access: &str, r: Request| {
        assert_eq!(access, "a");
        if r.url.as_str() == IDENTITY {
            return identity("fixture");
        }
        if r.method == "GET" {
            return Ok((
                200,
                json!({"@odata.deltaLink":format!("{DELTA}?$deltatoken=1"),"value":[]}),
            ));
        }
        assert_eq!(r.method, "POST");
        post += 1;
        Ok((
            201,
            json!({"id":"returned","@odata.etag":"W/\"1\"","subject":"Night",
            "type":"singleInstance","isAllDay":false,"isReminderOn":true,"reminderMinutesBeforeStart":15,
            "start":{"dateTime":"2027-06-10T23:00:00.0000000","timeZone":"UTC"},
            "end":{"dateTime":"2027-06-11T01:00:00.0000000","timeZone":"UTC"},
            "transactionId":r.body["transactionId"],"categories":["robotou:work"],"attendees":[],"isOrganizer":true,"isCancelled":false}),
        ))
    };
    assert!(
        cycle(root, &key, &mut grant, || true, auth, &mut exchange)?
            == expected_report(true, 0, true, 0)
    );
    assert_eq!(Grant::load(root, "calendar", &key)?.refresh, "rotated");
    let overview = crate::calendar::destination::Overview::load(&db, root)?;
    assert_eq!(overview.pending, 1);
    assert_eq!(overview.review, 0);
    grant.upload = true;
    assert!(
        cycle(root, &key, &mut grant, || true, auth, &mut exchange)?
            == expected_report(false, 1, false, 0)
    );
    let overview = crate::calendar::destination::Overview::load(&db, root)?;
    assert_eq!(overview.pending, 0);
    assert_eq!(
        overview.status(Key(1, 1)),
        crate::calendar::destination::Status::Synced
    );
    db.execute("DELETE FROM events", [])?;
    assert!(
        cycle(root, &key, &mut grant, || true, auth, &mut exchange)?
            == expected_report(false, 0, true, 0)
    );
    assert_eq!(post, 1);
    assert!(cycle(
        root,
        &key,
        &mut grant,
        || false,
        |_, _| panic!(),
        |_, _| panic!()
    )
    .is_err());
    assert!(
        cycle(
            root,
            &key,
            &mut grant,
            || true,
            |_, _| Ok((400, json!({"error":"invalid_grant"}))),
            |_, _| panic!()
        )? == Outcome::Authorize
    );
    Ok(())
}

struct Answers<'a> {
    ask: &'a dyn Fn(&str) -> Result<bool>,
}
impl Dialog for Answers<'_> {
    fn ask(&self, text: String) -> Result<bool> {
        (self.ask)(&text)
    }
    fn finish(&self, text: String) -> Result<()> {
        assert!(text.contains(tr("Authorization saved.")));
        Ok(())
    }
    fn challenge(&self, _: String) -> Result<()> {
        unreachable!()
    }
}

#[test]
fn enroll_requires_separate_consent_and_uses_the_selected_direction() -> Result<()> {
    let no = Answers {
        ask: &|_| Ok(false),
    };
    after_enrollment(&no, "", || panic!("unapproved network request"))?;
    for module in ["calendar", "todo"] {
        let dir = tempfile::tempdir()?;
        let db = open_bound(dir.path(), module, "fixture", true)?;
        let grant = Grant::new(dir.path(), module, "app", "fixture", false, String::new())?;
        let mut calls = 0;
        let yes = Answers { ask: &|_| Ok(true) };
        after_enrollment(&yes, "download only", || {
            let result = run_bound(
                &db,
                &grant,
                &tasks::Directory::new(),
                || true,
                |r| {
                    calls += 1;
                    assert_eq!(r.method, "GET");
                    Ok((
                        200,
                        json!({"value":[],"@odata.deltaLink":format!("https://graph.microsoft.com{}?$deltatoken=1",r.url.path())}),
                    ))
                },
            )?;
            assert!(result == expected_report(true, 0, false, 0));
            Ok(result)
        })?;
        assert_eq!(calls, 1);
        let sql = if module == "todo" {
            "SELECT cursor FROM todo_lists"
        } else {
            "SELECT cursor FROM sync_scope"
        };
        assert!(db
            .query_row(sql, [], |r| r.get::<_, String>(0))?
            .ends_with("$deltatoken=1"));
    }
    Ok(())
}

#[test]
fn pre_binding_items_stay_private_in_background_and_need_per_item_consent() -> Result<()> {
    for module in ["calendar", "todo"] {
        let dir = tempfile::tempdir()?;
        let todo = module == "todo";
        let db = crate::personal::open(
            dir.path(),
            if todo {
                crate::todo::Tasks::SCHEMA
            } else {
                Calendar::SCHEMA
            },
        )?;
        if todo {
            db.execute(
                "INSERT INTO tasks(title,tags,priority) VALUES('Night','',2)",
                [],
            )?;
            tasks::bind_list(&db, "fixture", true)?;
        } else {
            Calendar::default().save(
                &db,
                None,
                "2027-06-11 07:00 +08:00 | Night | once | 15 | 09:00 | work",
            )?;
            bind(&db, "fixture", "primary")?;
        }
        let grant = Grant::new(dir.path(), module, "app", "fixture", true, String::new())?;
        let outcome = run_bound(
            &db,
            &grant,
            &tasks::Directory::new(),
            || true,
            |r| {
                assert_eq!(r.method, "GET");
                Ok((
                    200,
                    json!({"value":[],"@odata.deltaLink":format!("https://graph.microsoft.com{}?$deltatoken=1",r.url.path())}),
                ))
            },
        )?;
        assert!(outcome == expected_report(false, 0, false, 1));
        let mut posts = 0;
        for consent in [false, true, true] {
            let ui = Answers {
                ask: &|text| Ok(!text.contains("Night") || consent),
            };
            let mut transport = |r: Request| {
                assert_eq!(r.method, "POST");
                posts += 1;
                let mut reply = r.body;
                reply["id"] = json!("cloud");
                reply["@odata.etag"] = json!("W/\"1\"");
                if todo {
                    assert_eq!(reply["title"], "Night");
                    reply["recurrence"] = Value::Null;
                } else {
                    assert_eq!(reply["subject"], "Night");
                    reply["type"] = json!("singleInstance");
                    reply["isOrganizer"] = json!(true);
                    reply["isCancelled"] = json!(false);
                    reply["attendees"] = json!([]);
                }
                Ok((201, reply))
            };
            let local = if todo {
                tasks::offer_tasks(&db, "fixture", &mut transport, &ui)?;
                tasks::local_tasks(&db)?
            } else {
                let mut peer = Graph {
                    account: "fixture".into(),
                    start: "2026-01-01".parse()?,
                    end: "2028-01-01".parse()?,
                    transport,
                };
                offer_events(&db, &mut peer, &ui)?;
                local_events(&db)?
            };
            assert_eq!(local, i64::from(!consent));
            assert_eq!(posts, usize::from(consent));
        }
    }
    Ok(())
}

#[test]
fn approval_cannot_link_a_different_version_of_a_local_item() -> Result<()> {
    for module in ["calendar", "todo"] {
        let db = Connection::open_in_memory()?;
        let ui = Answers {
            ask: &|s| {
                if s.contains("Night") {
                    db.execute(
                        if module == "todo" {
                            "UPDATE tasks SET title='Changed'"
                        } else {
                            "UPDATE events SET spec='Changed'"
                        },
                        [],
                    )?;
                }
                Ok(true)
            },
        };
        if module == "todo" {
            db.execute_batch(crate::todo::Tasks::SCHEMA)?;
            db.execute(
                "INSERT INTO tasks(title,tags,priority) VALUES('Night','',2)",
                [],
            )?;
            tasks::bind_list(&db, "fixture", true)?;
            assert!(tasks::offer_tasks(&db, "fixture", &mut |_| panic!(), &ui).is_err());
            assert_eq!(tasks::local_tasks(&db)?, 1);
        } else {
            db.execute_batch(Calendar::SCHEMA)?;
            Calendar::default().save(
                &db,
                None,
                "2027-06-11 07:00 +08:00 | Night | once | 15 | 09:00 | work",
            )?;
            bind(&db, "fixture", "primary")?;
            let mut peer = Graph {
                account: "fixture".into(),
                start: "2026-01-01".parse()?,
                end: "2028-01-01".parse()?,
                transport: |_: Request| -> Result<Reply> { panic!() },
            };
            assert!(offer_events(&db, &mut peer, &ui).is_err());
            assert_eq!(local_events(&db)?, 1);
        }
    }
    Ok(())
}

#[test]
fn task_summary_is_read_only_across_binding_pause_and_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let db = crate::personal::open(root, crate::todo::Tasks::SCHEMA)?;
    db.execute_batch(
        "INSERT INTO tasks(title,tags,priority) VALUES('private','',2),('step','',1);
         INSERT INTO task_info(task_id,parent_id) VALUES(2,1);",
    )?;
    let before = db.total_changes();
    assert_eq!(
        todo_summary(&db, root, || false)?,
        (Access::Setup, [0, 0, 1, 0])
    );
    assert_eq!(db.total_changes(), before);
    tasks::bind_list(&db, "fixture", true)?;
    db.execute_batch(
        "WITH RECURSIVE series(i) AS (VALUES(3) UNION ALL SELECT i+1 FROM series WHERE i<10002)
         INSERT INTO tasks(id,title,tags,priority) SELECT i,'private','',2 FROM series;
         INSERT INTO todo_lists(id,name,cutoff,enabled) VALUES('a','paused',0,0),('b','old',7,1);
         UPDATE todo_link SET remote='linked',bucket='' WHERE local=3;
         UPDATE todo_link SET sent='uncertain',bucket='' WHERE local=4;
         UPDATE todo_link SET remote='linked',bucket='paused' WHERE local=5;
         UPDATE todo_link SET sent='uncertain',bucket='paused' WHERE local=6;
         INSERT INTO task_info(task_id,list_name) VALUES(7,'old'),(8,'old'),(9,'unbound');
         INSERT INTO task_info(task_id,parent_id) VALUES(10,1);
         UPDATE tasks SET title='edited' WHERE id=3;",
    )?;
    drop(db);
    let db = Connection::open_with_flags(
        root.join("local.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    assert_eq!(tasks::local_tasks(&db)?, 5);
    assert!(todo_summary(&db, root, || true).is_err());
    assert_eq!(
        todo_summary(&db, root, || false)?,
        (Access::Manual, [9993, 2, 4, 1])
    );
    assert_eq!(db.total_changes(), 0);
    Ok(())
}

#[test]
fn new_task_after_binding_needs_write_access_then_uploads_exactly_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = open_bound(dir.path(), "todo", "fixture", true)?;
    db.execute(
        "INSERT INTO tasks(title,tags,priority) VALUES('After binding','',2)",
        [],
    )?;
    let mut grant = Grant::new(dir.path(), "todo", "app", "fixture", false, String::new())?;
    let mut posts = 0;
    for (upload, expected) in [
        (false, expected_report(true, 0, true, 0)),
        (true, expected_report(false, 1, false, 0)),
        (true, expected_report(false, 0, false, 0)),
    ] {
        grant.upload = upload;
        let outcome = run_bound(
            &db,
            &grant,
            &tasks::Directory::new(),
            || true,
            |r| match r.method {
                "GET" => Ok((
                    200,
                    json!({"value":[],"@odata.deltaLink":format!("https://graph.microsoft.com{}?$deltatoken=1",r.url.path())}),
                )),
                "POST" => {
                    assert!(upload);
                    assert!(r.url.path().ends_with("/fixture/tasks"));
                    assert_eq!(r.body["title"], "After binding");
                    posts += 1;
                    let mut task = r.body;
                    task["id"] = json!("cloud");
                    task["@odata.etag"] = json!("W/\"1\"");
                    task["recurrence"] = Value::Null;
                    Ok((201, task))
                }
                _ => panic!("unexpected request"),
            },
        )?;
        assert!(outcome == expected);
        assert_eq!(posts, usize::from(upload));
        let counts = if upload { [0, 0, 0, 1] } else { [1, 0, 0, 0] };
        assert_eq!(todo_summary(&db, dir.path(), || false)?.1, counts);
    }
    Ok(())
}
