use super::*;
mod extended;
mod feed;
mod recovery;

fn db() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(crate::todo::Tasks::SCHEMA)?;
    db.execute(
        "INSERT INTO tasks(title,tags,priority) VALUES('private','',2)",
        [],
    )?;
    bind_list(&db, "list", true)?;
    Ok(db)
}
fn task(id: &str, title: &str) -> Value {
    json!({"id":id,"@odata.etag":"W/\"1\"","title":title,"status":"notStarted","importance":"normal","dueDateTime":null,
    "body":{"contentType":"text","content":""},"recurrence":null,"isReminderOn":false})
}
fn new_task(db: &Connection) -> Result<()> {
    db.execute(
        "INSERT INTO tasks(title,tags,priority) VALUES('new','',2)",
        [],
    )?;
    Ok(())
}

#[test]
fn download_does_not_upload_and_conflicts_never_overwrite() -> Result<()> {
    let db = db()?;
    new_task(&db)?;
    let snapshot = |title: &str| json!({"value":[task("a",title)]});
    let read = |_: Request| Ok((200, snapshot("remote")));
    assert!(run(&db, "list", &mut read.clone(), false, None)?);
    db.execute(
        "UPDATE tasks SET title='edited',revision=revision+1 WHERE title='remote'",
        [],
    )?;
    db.execute("DELETE FROM tasks WHERE title='new'", [])?;
    assert!(run(
        &db,
        "list",
        &mut |r| {
            assert_eq!(r.method, "GET");
            Ok((200, snapshot("different")))
        },
        true,
        None
    )?);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM tasks WHERE title IN ('private','edited')",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    assert!(bind_list(&db, "wrong", true).is_err());
    Ok(())
}

#[test]
fn lost_post_and_later_edits_reconcile_without_another_create() -> Result<()> {
    let db = db()?;
    new_task(&db)?;
    let mut created = task("returned", "new");
    let fail = run(
        &db,
        "list",
        &mut |r| match r.method {
            "GET" => Ok((200, json!({"value":[]}))),
            "POST" => {
                assert_eq!(r.body["title"], "new");
                created["linkedResources"] = r.body["linkedResources"].clone();
                anyhow::bail!("lost reply")
            }
            _ => panic!(),
        },
        true,
        None,
    );
    assert!(fail.is_err());
    assert_eq!(counts(&db, || false)?, [0, 1, 1, 0]);
    db.execute("UPDATE tasks SET title='later' WHERE title='new'", [])?;
    let mut patches = 0;
    assert!(!run(
        &db,
        "list",
        &mut |r| match r.method {
            "GET" => Ok((200, json!({"value":[created]}))),
            "PATCH" => {
                patches += 1;
                assert_eq!(r.if_match.as_deref(), Some("W/\"1\""));
                assert_eq!(r.body, json!({"title":"later"}));
                Ok((200, task("returned", "later")))
            }
            _ => panic!(),
        },
        true,
        None
    )?);
    assert_eq!(patches, 1);
    assert_eq!(counts(&db, || false)?, [0, 0, 1, 1]);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
fn delete_requires_manual_review_even_when_uploads_enabled() -> Result<()> {
    let db = db()?;
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[task("a","title")]})))
    };
    run(&db, "list", &mut read, true, None)?;
    db.execute("DELETE FROM tasks WHERE title='title'", [])?;
    assert!(run(&db, "list", &mut read, true, None)?);
    Ok(())
}
#[test]
fn invalid_pagination_does_not_leak_or_apply_partial_lists() -> Result<()> {
    let db = db()?;
    let mut n = 0;
    assert!(run(&db,"list",&mut |_|{n+=1;Ok((200,json!({"value":[task("a","unsafe")],"@odata.nextLink":"https://example.invalid/steal"})))},false,None).is_err());
    assert_eq!(n, 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}

struct Consent(bool);
impl Dialog for Consent {
    fn ask(&self, _: String) -> Result<bool> {
        Ok(self.0)
    }
    fn finish(&self, _: String) -> Result<()> {
        unreachable!()
    }
    fn challenge(&self, _: String) -> Result<()> {
        unreachable!()
    }
}

#[test]
fn accepted_delete_only_applies_to_reviewed_version_and_unsupported_tasks_stay_private(
) -> Result<()> {
    let db = db()?;
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[task("a","delete")]})))
    };
    run(&db, "list", &mut read, true, None)?;
    db.execute("DELETE FROM tasks WHERE title='delete'", [])?;
    new_task(&db)?;
    db.execute(
        "INSERT INTO task_info(task_id,list_name) VALUES(last_insert_rowid(),'private')",
        [],
    )?;
    assert!(run(&db, "list", &mut read, true, Some(&Consent(false)))?);
    let mut deleted = false;
    assert!(!run(
        &db,
        "list",
        &mut |r| {
            if r.method == "DELETE" {
                assert_eq!(r.if_match.as_deref(), Some("W/\"1\""));
                assert!(r.url.path().ends_with("/tasks/a"));
                deleted = true;
                Ok((204, Value::Null))
            } else {
                read(r)
            }
        },
        true,
        Some(&Consent(true))
    )?);
    assert!(deleted);
    Ok(())
}

#[test]
fn server_completion_and_civil_due_date_round_trip_with_notes() -> Result<()> {
    let db = db()?;
    let mut t = task("a", "date");
    t["dueDateTime"] = json!({"dateTime":"2026-12-31T00:00:00.0000000","timeZone":"UTC"});
    t["importance"] = json!("high");
    t["status"] = json!("completed");
    t["body"]["content"] = json!("memo");
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[t]})))
    };
    assert!(!run(&db, "list", &mut read, false, None)?);
    assert!(!run(&db, "list", &mut read, true, None)?);
    assert_eq!(db.query_row("SELECT count(*) FROM tasks JOIN task_info ON tasks.id=task_id WHERE done=1 AND priority=1 AND due='2026-12-31' AND note='memo'",[],|r|r.get::<_,i64>(0))?,1);
    Ok(())
}

#[test]
fn verified_remote_removal_needs_review_and_preserves_recovery_copy() -> Result<()> {
    let db = db()?;
    run(
        &db,
        "list",
        &mut |_| Ok((200, json!({"value":[task("gone","remote")]}))),
        false,
        None,
    )?;
    let mut missing = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok(if r.url.path().ends_with("/tasks/gone") {
            (404, json!({"error":{"code":"ErrorItemNotFound"}}))
        } else {
            (200, json!({"value":[]}))
        })
    };
    assert!(run(&db, "list", &mut missing, false, None)?);
    assert!(run(&db, "list", &mut missing, true, Some(&Consent(false)))?);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE title='remote'", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    assert!(!run(&db, "list", &mut missing, true, Some(&Consent(true)))?);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE title='remote'", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM todo_trash WHERE remote='gone'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn edits_during_confirmation_are_not_uploaded() -> Result<()> {
    struct Edit<'a>(&'a Connection);
    impl Dialog for Edit<'_> {
        fn ask(&self, _: String) -> Result<bool> {
            self.0.execute(
                "UPDATE tasks SET title='not reviewed' WHERE title='new'",
                [],
            )?;
            Ok(true)
        }
        fn finish(&self, _: String) -> Result<()> {
            unreachable!()
        }
        fn challenge(&self, _: String) -> Result<()> {
            unreachable!()
        }
    }
    let db = db()?;
    new_task(&db)?;
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[]})))
    };
    assert!(run(&db, "list", &mut read, true, Some(&Edit(&db))).is_err());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM todo_link WHERE sent IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    Ok(())
}

#[test]
fn protected_new_task_never_reports_a_clean_sync() -> Result<()> {
    let db = db()?;
    new_task(&db)?;
    db.execute(
        "INSERT INTO task_timing(task_id,rule) VALUES(2,'daily')",
        [],
    )?;
    for ui in [None, Some(&Consent(true) as &dyn Dialog)] {
        assert!(run(
            &db,
            "list",
            &mut |r| {
                assert_eq!(r.method, "GET");
                Ok((200, json!({"value":[]})))
            },
            true,
            ui
        )?);
    }
    Ok(())
}
