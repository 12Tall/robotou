use super::*;

#[test]
fn upgrading_old_links_preserves_pending_nonces_and_private_tasks() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(crate::todo::Tasks::SCHEMA)?;
    db.execute_batch("CREATE TABLE todo_scope(singleton INTEGER PRIMARY KEY,list TEXT NOT NULL);
        INSERT INTO todo_scope VALUES(1,'list');
        CREATE TABLE todo_link(local INTEGER PRIMARY KEY,remote TEXT UNIQUE,base TEXT,tag TEXT,nonce TEXT UNIQUE NOT NULL,sent TEXT);
        INSERT INTO tasks(title,tags,priority) VALUES('private','',2),('new','',2);
        CREATE TRIGGER todo_track AFTER INSERT ON tasks BEGIN INSERT INTO todo_link(local,nonce) VALUES(NEW.id,lower(hex(randomblob(16))));END;")?;
    let old = json!({"title":"new","due":null,"priority":2,"done":false,"note":""}).to_string();
    db.execute(
        "INSERT INTO todo_link(local,nonce,sent) VALUES(2,'frozen',?)",
        [old],
    )?;
    assert!(bind_list(&db, "wrong", false).is_err());
    bind_list(&db, "list", false)?;
    bind_list(&db, "list", true)?;
    assert!(link(&db, 1).is_err());
    assert_eq!(link(&db, 2)?.nonce, "frozen");
    assert!(link(&db, 2)?.sent.is_some());
    let mut seen = 0;
    assert!(sync_bound(
        &db,
        "list",
        &Directory::new(),
        &mut |r| {
            seen += 1;
            assert_eq!(r.method, "GET");
            assert!(r.url.path().ends_with("/list/tasks"));
            Ok((200, json!({"value":[]})))
        },
        true,
        None
    )?);
    assert_eq!(seen, 1);
    new_task(&db)?;
    assert_eq!(link(&db, 3)?.nonce.len(), 32);
    Ok(())
}

fn checklist(id: &str, done: bool) -> Value {
    json!({"id":id,"displayName":"step","isChecked":done,"@odata.etag":"W/\"step1\""})
}

#[test]
fn child_updates_and_deletes_require_both_review_and_version() -> Result<()> {
    let db = db()?;
    let mut item = task("a", "parent");
    let mut child = checklist("child", false);
    child.as_object_mut().unwrap().remove("@odata.etag");
    item["checklistItems"] = json!([child]);
    let read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[item]})))
    };
    run(&db, "list", &mut read.clone(), false, None)?;
    db.execute("UPDATE tasks SET done=1 WHERE title='step'", [])?;
    assert!(run(
        &db,
        "list",
        &mut read.clone(),
        true,
        Some(&Consent(true))
    )?);
    db.execute("UPDATE tasks SET done=0 WHERE title='step'", [])?;
    item["checklistItems"] = json!([checklist("child", false)]);
    run(
        &db,
        "list",
        &mut |_| Ok((200, json!({"value":[item]}))),
        false,
        None,
    )?;
    db.execute("UPDATE tasks SET done=1 WHERE title='step'", [])?;
    for method in ["PATCH", "DELETE"] {
        let mut writes = 0;
        let mut send = |r: Request| {
            if r.method == "GET" {
                return Ok((200, json!({"value":[item]})));
            }
            assert_eq!(r.method, method);
            assert_eq!(r.if_match.as_deref(), Some("W/\"step1\""));
            assert!(r.url.path().ends_with("/tasks/a/checklistItems/child"));
            writes += 1;
            if method == "DELETE" {
                Ok((204, Value::Null))
            } else {
                Ok((200, checklist("child", true)))
            }
        };
        assert!(run(&db, "list", &mut send, true, None)?);
        assert!(!run(&db, "list", &mut send, true, Some(&Consent(true)))?);
        assert_eq!(writes, 1);
        item["checklistItems"] = json!([checklist("child", true)]);
        db.execute_batch("DELETE FROM task_info WHERE parent_id IS NOT NULL;DELETE FROM tasks WHERE title='step'")?;
    }
    Ok(())
}

#[test]
fn lost_checklist_post_is_not_retried_or_matched_without_review() -> Result<()> {
    let db = db()?;
    let mut item = task("a", "parent");
    item["checklistItems"] = json!([]);
    run(
        &db,
        "list",
        &mut |_| Ok((200, json!({"value":[item]}))),
        false,
        None,
    )?;
    db.execute_batch(
        "INSERT INTO tasks(title,priority,tags) VALUES('step',2,'');
        INSERT INTO task_info(task_id,parent_id) VALUES(3,2)",
    )?;
    let mut writes = 0;
    assert!(run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return Ok((200, json!({"value":[item]})));
            }
            assert!(r.url.path().ends_with("/tasks/a/checklistItems"));
            assert_eq!(r.body, json!({"displayName":"step","isChecked":false}));
            writes += 1;
            anyhow::bail!("lost")
        },
        true,
        Some(&Consent(true))
    )
    .is_err());
    assert_eq!(writes, 1);
    item["checklistItems"] = json!([checklist("step", false)]);
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[item]})))
    };
    assert!(run(&db, "list", &mut read, true, None)?);
    assert!(run(&db, "list", &mut read, true, Some(&Consent(false)))?);
    assert!(!run(&db, "list", &mut read, true, Some(&Consent(true)))?);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE title='step'", [], |r| r
            .get::<_, i64>(
            0
        ))?,
        1
    );
    Ok(())
}

#[test]
fn local_timing_changes_need_manual_approval_even_on_an_already_linked_task() -> Result<()> {
    let db = db()?;
    let mut item = task("a", "existing");
    item["dueDateTime"] = json!({"dateTime":"2027-05-10T00:00:00","timeZone":"UTC"});
    let read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[item]})))
    };
    run(&db, "list", &mut read.clone(), false, None)?;
    db.execute(
        "INSERT INTO task_timing(task_id,clock,lead) VALUES(2,'13:30',15)",
        [],
    )?;
    assert!(run(&db, "list", &mut read.clone(), true, None)?);
    let mut sent = 0;
    run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return read(r);
            }
            assert_eq!(r.method, "PATCH");
            assert!(r.body.get("title").is_none());
            assert_eq!(r.body["isReminderOn"], true);
            sent += 1;
            let mut receipt = item.clone();
            for (k, v) in r.body.as_object().unwrap() {
                receipt[k] = v.clone();
            }
            Ok((200, receipt))
        },
        true,
        Some(&Consent(true)),
    )?;
    assert_eq!(sent, 1);
    Ok(())
}

#[test]
fn independent_alarm_stays_fixed_when_a_synced_deadline_moves_close() -> Result<()> {
    let db = db()?;
    let mut item = task("alarm", "call");
    item["isReminderOn"] = json!(true);
    item["reminderDateTime"] = json!({"dateTime":"2027-05-10T10:15:00","timeZone":"UTC"});
    let mut task = Task::decode(&item)?;
    let id = task.store(&db, None, "")?;
    let at = "2027-05-10T10:15:00Z".parse::<DateTime<Utc>>()?;
    assert_eq!(crate::todo::timing::due(&db, at)?, 1);
    let local = (at + TimeDelta::minutes(15)).with_timezone(&Local);
    task.due = Some(local.date_naive().to_string());
    task.clock = Some(local.format("%H:%M").to_string());
    task.store(&db, Some(id), "")?;
    assert_eq!(crate::todo::timing::due(&db, at)?, 0);
    assert_eq!(
        db.query_row("SELECT at_utc FROM task_alarm WHERE task_id=?", [id], |r| r
            .get::<_, i64>(0))?,
        at.timestamp()
    );
    task.reminder = None;
    task.store(&db, Some(id), "")?;
    task.read_schedule(&db, id)?;
    assert!(task.reminder.is_none());
    Ok(())
}

#[test]
fn absolute_reminder_without_due_survives_title_changes_and_fires_once() -> Result<()> {
    let db = db()?;
    let mut item = task("alarm", "remember");
    item["isReminderOn"] = json!(true);
    item["reminderDateTime"] = json!({"dateTime":"2027-05-10T10:15:00","timeZone":"UTC"});
    let now = "2027-05-10T10:15:00Z".parse::<DateTime<Utc>>()?;
    for seq in 1..=2 {
        item["title"] = json!(format!("remember {seq}"));
        assert!(!run(
            &db,
            "list",
            &mut |_| Ok((200, json!({"value":[item]}))),
            false,
            None
        )?);
        assert_eq!(
            crate::todo::timing::due(&db, now - TimeDelta::minutes(1))?,
            0
        );
        assert_eq!(crate::todo::timing::due(&db, now)?, usize::from(seq == 1));
    }
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM tasks WHERE due IS NULL AND title='remember 2'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn expanded_checklist_items_are_children_and_never_become_top_level_uploads() -> Result<()> {
    let db = db()?;
    let mut item = task("a", "parent");
    item["checklistItems"] = json!([{"id":"s1","displayName":"step","isChecked":false}]);
    for done in [false, true] {
        item["checklistItems"][0]["isChecked"] = json!(done);
        run(
            &db,
            "list",
            &mut |r| {
                assert_eq!(r.method, "GET");
                Ok((200, json!({"value":[item]})))
            },
            true,
            None,
        )?;
        assert_eq!(db.query_row("SELECT count(*) FROM tasks t JOIN task_info i ON t.id=i.task_id JOIN tasks p ON p.id=i.parent_id WHERE t.title='step' AND t.done=? AND p.title='parent'", [done], |r| r.get::<_,i64>(0))?,1);
    }
    Ok(())
}

#[test]
fn local_timed_reminder_is_sent_as_a_real_instant() -> Result<()> {
    let db = db()?;
    new_task(&db)?;
    db.execute("UPDATE tasks SET due='2027-05-10' WHERE title='new'", [])?;
    db.execute(
        "INSERT INTO task_timing(task_id,clock,lead) VALUES(2,'13:30',15)",
        [],
    )?;
    let mut posts = 0;
    run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return Ok((200, json!({"value":[]})));
            }
            posts += 1;
            assert_eq!(r.method, "POST");
            assert_eq!(r.body["isReminderOn"], true);
            let wall = NaiveDateTime::parse_from_str("2027-05-10 13:15", "%Y-%m-%d %H:%M")?;
            let utc = Local
                .from_local_datetime(&wall)
                .single()
                .unwrap()
                .naive_utc();
            assert_eq!(
                r.body["reminderDateTime"]["dateTime"],
                utc.format("%Y-%m-%dT%H:%M:%S").to_string()
            );
            let mut receipt = r.body;
            receipt["id"] = json!("created");
            receipt["@odata.etag"] = json!("W/\"1\"");
            receipt["recurrence"] = Value::Null;
            Ok((201, receipt))
        },
        true,
        Some(&Consent(true)),
    )?;
    assert_eq!(posts, 1);
    Ok(())
}
