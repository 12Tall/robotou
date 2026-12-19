use super::*;

fn lose_receipt(db: &Connection) -> Result<Value> {
    new_task(db)?;
    let mut resources = Value::Null;
    let failed = run(
        db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return Ok((200, json!({"value":[]})));
            }
            assert_eq!(r.method, "POST");
            resources = r.body["linkedResources"].clone();
            anyhow::bail!("connection lost")
        },
        true,
        None,
    );
    assert!(failed.is_err() && resources.is_array());
    Ok(resources)
}

fn empty(r: Request) -> Result<Reply> {
    assert_eq!(r.method, "GET", "unexpected remote write");
    Ok((200, json!({"value":[]})))
}

#[test]
fn ambiguous_create_survives_restart_but_explicit_review_can_retry_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("todo.sqlite3");
    let db = Connection::open(&path)?;
    db.execute_batch(crate::todo::Tasks::SCHEMA)?;
    bind_list(&db, "list", true)?;
    let resources = lose_receipt(&db)?;
    drop(db);
    let db = Connection::open(path)?;
    db.execute("UPDATE tasks SET title='edited' WHERE title='new'", [])?;
    assert!(run(&db, "list", &mut empty, true, None)?);
    assert!(run(&db, "list", &mut empty, false, Some(&Consent(true)))?);
    assert!(run(&db, "list", &mut empty, true, Some(&Consent(false)))?);
    let mut posts = 0;
    let mut item = task("recovered", "edited");
    item["linkedResources"] = resources.clone();
    let pending = run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return empty(r);
            }
            assert_eq!(r.method, "POST");
            assert_eq!(r.body["linkedResources"], resources);
            assert_eq!(r.body["title"], "edited");
            posts += 1;
            Ok((201, item.clone()))
        },
        true,
        Some(&Consent(true)),
    )?;
    assert_eq!(posts, 1);
    assert!(!pending);
    assert!(!run(
        &db,
        "list",
        &mut |r| {
            assert_eq!(r.method, "GET");
            Ok((200, json!({"value":[item]})))
        },
        true,
        None
    )?);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM todo_link WHERE remote='recovered' AND sent IS NULL",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn late_original_after_an_uncertain_edited_retry_never_replaces_the_edit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retry.sqlite3");
    let db = Connection::open(&path)?;
    db.execute_batch(crate::todo::Tasks::SCHEMA)?;
    bind_list(&db, "list", true)?;
    let mut original = task("late", "new");
    original["linkedResources"] = lose_receipt(&db)?;
    db.execute("UPDATE tasks SET title='edited',revision=revision+1", [])?;
    let mut retried = false;
    let result = run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return empty(r);
            }
            assert_eq!(r.method, "POST");
            assert_eq!(r.body["title"], "edited");
            assert_eq!(r.body["linkedResources"], original["linkedResources"]);
            retried = true;
            anyhow::bail!("reply lost again")
        },
        true,
        Some(&Consent(true)),
    );
    assert!(retried && result.is_err());
    drop(db);

    let db = Connection::open(&path)?;
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[original, task("other", "unrelated")]})))
    };
    let pending = run(&db, "list", &mut read, true, None)?;
    let title = || {
        db.query_row("SELECT title FROM tasks WHERE id=1", [], |r| {
            r.get::<_, String>(0)
        })
    };
    assert_eq!(title()?, "edited");
    assert!(pending);
    assert!(run(&db, "list", &mut read, false, Some(&Consent(false)))?);
    assert_eq!(title()?, "edited");
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
        2
    );
    assert_eq!(link(&db, 2)?.remote.as_deref(), Some("other"));
    assert!(!run(&db, "list", &mut read, true, Some(&Consent(true)))?);
    assert!(!run(&db, "list", &mut read, true, None)?);
    assert_eq!(title()?, "edited");
    assert!(link(&db, 1).is_err());
    assert_eq!(link(&db, 3)?.remote.as_deref(), Some("late"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
        3
    );
    Ok(())
}

#[test]
fn late_marker_on_second_page_prevents_retry() -> Result<()> {
    let db = db()?;
    let mut item = task("late", "new");
    item["linkedResources"] = lose_receipt(&db)?;
    let mut calls = 0;
    assert!(!run(
        &db,
        "list",
        &mut |r| {
            assert_eq!(r.method, "GET");
            calls += 1;
            if calls == 1 {
                Ok((
                    200,
                    json!({"value":[],"@odata.nextLink":format!("{LISTS}/list/tasks?next=2")}),
                ))
            } else {
                Ok((200, json!({"value":[item]})))
            }
        },
        true,
        Some(&Consent(true))
    )?);
    assert_eq!(calls, 2);
    Ok(())
}

#[test]
fn refused_create_is_not_frozen_by_a_precondition_failure() -> Result<()> {
    let db = db()?;
    new_task(&db)?;
    let _ = run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                empty(r)
            } else {
                Ok((412, Value::Null))
            }
        },
        true,
        None,
    );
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
fn delayed_original_and_retry_cannot_block_unrelated_changes() -> Result<()> {
    let db = db()?;
    let resources = lose_receipt(&db)?;
    let mut first = task("a", "new");
    let mut retry = task("b", "new");
    first["linkedResources"] = resources.clone();
    retry["linkedResources"] = resources;
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[first,retry,task("ok","other")]})))
    };
    assert!(run(&db, "list", &mut read, true, Some(&Consent(true)))?);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE title='other'", [], |r| {
            r.get::<_, i64>(0)
        })?,
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE title='new'", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

struct Edit<'a>(&'a Connection);
impl Dialog for Edit<'_> {
    fn ask(&self, message: String) -> Result<bool> {
        assert!(message.contains("new"));
        self.0
            .execute("UPDATE tasks SET title='changed' WHERE title='new'", [])?;
        Ok(true)
    }
    fn finish(&self, _: String) -> Result<()> {
        unreachable!()
    }
    fn challenge(&self, _: String) -> Result<()> {
        unreachable!()
    }
}

#[test]
fn mismatched_recovery_rechecks_review_and_accepts_convergence() -> Result<()> {
    let db = db()?;
    let mut item = task("late", "changed");
    item["linkedResources"] = lose_receipt(&db)?;
    let mut read = |r: Request| {
        assert_eq!(r.method, "GET");
        Ok((200, json!({"value":[item]})))
    };
    db.execute(
        "INSERT INTO task_info(task_id,list_name) VALUES(2,'private')",
        [],
    )?;
    assert!(run(&db, "list", &mut read, true, Some(&Consent(true)))?);
    assert!(link(&db, 2)?.sent.is_some());
    db.execute("DELETE FROM task_info WHERE task_id=2", [])?;
    let error = run(&db, "list", &mut read, true, Some(&Edit(&db))).unwrap_err();
    assert_eq!(error.to_string(), "stale proposal");
    let row = link(&db, 2)?;
    assert!(row.remote.is_none() && row.sent.is_some());
    assert_eq!(row.local.unwrap().title, "changed");
    // Both versions now agree; no extra upload, prompt or private copy.
    assert!(!run(&db, "list", &mut read, false, None)?);
    let row = link(&db, 2)?;
    assert_eq!(row.remote.as_deref(), Some("late"));
    assert!(row.sent.is_none() && row.base == row.local);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
fn retry_declined_after_edit_or_local_delete_never_posts() -> Result<()> {
    let db = db()?;
    lose_receipt(&db)?;
    assert!(run(&db, "list", &mut empty, true, Some(&Edit(&db))).is_err());
    assert!(run(&db, "list", &mut empty, true, None)?);
    db.execute("DELETE FROM tasks WHERE title='changed'", [])?;
    assert!(run(&db, "list", &mut empty, true, Some(&Consent(true)))?);
    Ok(())
}

#[test]
fn transport_failure_before_body_retries_latest_version_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("offline.sqlite3");
    let db = Connection::open(&path)?;
    db.execute_batch(crate::todo::Tasks::SCHEMA)?;
    bind_list(&db, "list", true)?;
    new_task(&db)?;
    let mut nonce = Value::Null;
    let err = run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return empty(r);
            }
            assert_eq!(r.method, "POST");
            nonce = r.body["linkedResources"].clone();
            let mut wire = graph_request("fixture", r)?;
            // HTTPS-only transport stops before touching the socket or body.
            *wire.uri_mut() = "http://127.0.0.1:0/tasks".parse()?;
            post_task(&agent(), wire)
        },
        true,
        None,
    )
    .unwrap_err();
    assert!(err.is::<NotSent>());
    drop(db);
    let db = Connection::open(path)?;
    db.execute("UPDATE tasks SET title='after restart'", [])?;
    assert!(run(&db, "list", &mut empty, false, None)?);
    let mut posted = 0;
    assert!(!run(
        &db,
        "list",
        &mut |r| {
            if r.method == "GET" {
                return empty(r);
            }
            assert_eq!(r.method, "POST");
            assert_eq!(r.body["title"], "after restart");
            assert_eq!(r.body["linkedResources"], nonce);
            posted += 1;
            Ok((201, task("saved", "after restart")))
        },
        true,
        None
    )?);
    assert_eq!(posted, 1);
    Ok(())
}

#[test]
fn rejected_manual_retry_cannot_enable_background_replay() -> Result<()> {
    let db = db()?;
    lose_receipt(&db)?;
    db.execute("UPDATE tasks SET title='later' WHERE title='new'", [])?;
    for rejection in [false, true] {
        let failed = run(
            &db,
            "list",
            &mut |r| {
                if r.method == "GET" {
                    return empty(r);
                }
                if rejection {
                    Ok((429, Value::Null))
                } else {
                    anyhow::bail!(NotSent)
                }
            },
            true,
            Some(&Consent(true)),
        );
        assert!(failed.is_err());
        assert!(run(&db, "list", &mut empty, true, None)?);
        assert_eq!(link(&db, 2)?.sent.unwrap().title, "new");
    }
    Ok(())
}

#[test]
fn post_transport_does_not_confuse_response_loss_with_non_delivery() -> Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || -> Result<()> {
        for status in [None, Some(429), Some(201)] {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(4)))?;
            let mut reader = BufReader::new(&stream);
            let mut length = None;
            loop {
                let mut line = String::new();
                ensure!(reader.read_line(&mut line)? > 0, "unexpected EOF");
                if line == "\r\n" {
                    break;
                }
                if let Some((name, size)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = Some(size.trim().parse::<usize>()?);
                    }
                }
            }
            let mut bytes = vec![0; length.context("missing length")?];
            reader.read_exact(&mut bytes)?;
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes)?,
                json!({"title":"待办"})
            );
            if let Some(code) = status {
                let body = if code == 201 { "{}" } else { "" };
                write!(
                    stream,
                    "HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
        }
        Ok(())
    });
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .build(),
    );
    let send = || -> Result<Reply> {
        let mut wire = graph_request(
            "fixture",
            request("POST", Url::parse(LISTS)?, None, json!({"title":"待办"})),
        )?;
        *wire.uri_mut() = format!("http://{address}/tasks").parse()?;
        post_task(&agent, wire)
    };
    let lost = send().unwrap_err();
    assert!(!lost.is::<NotSent>());
    assert_eq!(send()?.0, 429);
    assert_eq!(send()?.0, 201);
    server.join().unwrap()?;
    Ok(())
}
