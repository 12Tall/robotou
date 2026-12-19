use super::*;
fn page(list: &str, n: u32, items: Vec<Value>) -> Value {
    json!({"value":items,"@odata.deltaLink":format!("{LISTS}/{list}/tasks/delta?$deltatoken={n}")})
}
fn cursor(db: &Connection, list: &str) -> Result<Option<String>> {
    Ok(
        db.query_row("SELECT cursor FROM todo_lists WHERE id=?", [list], |r| {
            r.get(0)
        })?,
    )
}
#[test]
fn independent_list_bindings_never_match_by_title_or_adopt_existing_rows() -> Result<()> {
    let db = db()?;
    new_task(&db)?;
    db.execute(
        "INSERT INTO task_info(task_id,list_name) VALUES(2,'Work')",
        [],
    )?;
    let (id, _, available) = discover(&mut |_| {
        Ok((
            200,
            json!({"value":[
                {"id":"list","displayName":"Main","wellknownListName":"defaultList","isOwner":true,"isShared":false},
                {"id":"work","displayName":"Work","wellknownListName":"none","isOwner":true,"isShared":false},
                {"id":"shared","displayName":"Public","wellknownListName":"none","isOwner":true,"isShared":true},
                {"id":"x","displayName":"X","wellknownListName":"none","isOwner":false,"isShared":false}
            ]}),
        ))
    })?;
    assert_eq!(available.len(), 1);
    choose(&db, &available, &Consent(false))?;
    assert!(lists::name(&db, "work").is_err());
    choose(&db, &available, &Consent(true))?;
    assert_eq!(lists::name(&db, "work")?, "Work (2)");
    let mut calls = vec![];
    for n in 1..=2 {
        assert!(!sync_bound(
            &db,
            &id,
            &available,
            &mut |r| {
                assert_eq!(r.method, "GET");
                let list = if r.url.path().ends_with("/work/tasks/delta") {
                    "work"
                } else {
                    assert!(r.url.path().ends_with("/list/tasks/delta"));
                    "list"
                };
                if n == 2 {
                    assert_eq!(r.url.query(), Some("$deltatoken=1"));
                }
                calls.push(list);
                Ok((
                    200,
                    page(
                        list,
                        n,
                        if n == 1 {
                            vec![task("same", list)]
                        } else {
                            vec![]
                        },
                    ),
                ))
            },
            true,
            None
        )?);
    }
    assert_eq!(calls, ["list", "work", "list", "work"]);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM todo_link WHERE remote='same'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    assert_eq!(
        db.query_row(
            "SELECT list_name FROM task_info JOIN tasks ON task_id=id WHERE title='work'",
            [],
            |r| r.get::<_, String>(0)
        )?,
        "Work (2)"
    );
    assert!(sync_bound(
        &db,
        &id,
        &Directory::new(),
        &mut |r| {
            assert!(r.url.path().ends_with("/list/tasks/delta"));
            Ok((200, page("list", 3, vec![])))
        },
        true,
        None
    )?);
    Ok(())
}

#[test]
fn repeated_changes_and_tombstones_across_pages_are_verified_by_resource_id() -> Result<()> {
    let db = db()?;
    let mut calls = 0;
    let result = sync_bound(
        &db,
        "list",
        &Directory::new(),
        &mut |r| {
            calls += 1;
            assert_eq!(r.method, "GET");
            Ok((
                200,
                match calls {
                    1 => {
                        json!({"value":[task("a","old")],"@odata.nextLink":format!("{LISTS}/list/tasks/delta?$skiptoken=second")})
                    }
                    2 => {
                        assert_eq!(r.url.query(), Some("$skiptoken=second"));
                        page(
                            "list",
                            2,
                            vec![json!({"id":"a","@removed":{"reason":"deleted"}})],
                        )
                    }
                    3 => {
                        assert!(r.url.path().ends_with("/tasks/a"));
                        task("a", "current")
                    }
                    _ => panic!(),
                },
            ))
        },
        false,
        None,
    )?;
    assert!(!result);
    assert_eq!(calls, 3);
    assert_eq!(link(&db, 2)?.local.unwrap().title, "current");
    Ok(())
}

#[test]
fn no_cross_list_cursor_and_no_partial_import_on_lost_page() -> Result<()> {
    let db = db()?;
    for url in [
        format!("{LISTS}/work/tasks/delta?x=bad"),
        "https://invalid.example/path?x=1".into(),
        format!("{LISTS}/list/tasks/delta?x=ok"),
    ] {
        let mut n = 0;
        assert!(sync_bound(
            &db,
            "list",
            &Directory::new(),
            &mut |_| {
                n += 1;
                if n == 1 {
                    return Ok((
                        200,
                        json!({"value":[task("a","early")],"@odata.nextLink":url}),
                    ));
                }
                anyhow::bail!("offline")
            },
            false,
            None
        )
        .is_err());
        assert_eq!(n, if url.ends_with("ok") { 2 } else { 1 });
        assert!(cursor(&db, "list")?.is_none());
        assert_eq!(
            db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
            1
        );
    }
    Ok(())
}

#[test]
fn expired_delta_resets_once_and_missing_task_needs_verification_and_review() -> Result<()> {
    let db = db()?;
    let available = Directory::new();
    sync_bound(
        &db,
        "list",
        &available,
        &mut |_| Ok((200, page("list", 1, vec![task("a", "before")]))),
        false,
        None,
    )?;
    let mut n = 0;
    assert!(sync_bound(
        &db,
        "list",
        &available,
        &mut |r| {
            n += 1;
            assert_eq!(r.method, "GET");
            Ok(match n {
                1 => (410, Value::Null),
                2 => {
                    assert!(r.url.query().unwrap().contains("expand"));
                    (200, page("list", 2, vec![]))
                }
                3 => {
                    assert!(r.url.path().ends_with("/tasks/a"));
                    (404, json!({"error":{"code":"ErrorItemNotFound"}}))
                }
                _ => panic!(),
            })
        },
        true,
        None
    )?);
    assert_eq!(n, 3);
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE title='before'", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    let old = cursor(&db, "list")?;
    n = 0;
    assert!(sync_bound(
        &db,
        "list",
        &available,
        &mut |_| {
            n += 1;
            Ok((410, Value::Null))
        },
        false,
        None
    )
    .is_err());
    assert_eq!(n, 2);
    assert_eq!(cursor(&db, "list")?, old);
    Ok(())
}

#[test]
fn delta_queue_survives_interrupted_item_lookup_and_offline_edit() -> Result<()> {
    let db = db()?;
    let available = Directory::new();
    assert!(sync_bound(
        &db,
        "list",
        &available,
        &mut |r| {
            if r.url.path().ends_with("/delta") {
                return Ok((200, page("list", 1, vec![json!({"id":"a"})])));
            }
            anyhow::bail!("offline")
        },
        false,
        None
    )
    .is_err());
    let mut n = 0;
    sync_bound(
        &db,
        "list",
        &available,
        &mut |r| {
            n += 1;
            if r.url.path().ends_with("/delta") {
                assert_eq!(r.url.query(), Some("$deltatoken=1"));
                return Ok((200, page("list", 2, vec![])));
            }
            Ok((200, task("a", "cloud")))
        },
        false,
        None,
    )?;
    assert_eq!(n, 2);
    db.execute("UPDATE tasks SET title='edit' WHERE title='cloud'", [])?;
    let mut patches = 0;
    sync_bound(
        &db,
        "list",
        &available,
        &mut |r| {
            if r.url.path().ends_with("/delta") {
                return Ok((200, page("list", 3, vec![])));
            }
            if r.method == "PATCH" {
                patches += 1;
                assert_eq!(r.body, json!({"title":"edit"}));
                assert_eq!(r.if_match.as_deref(), Some("W/\"1\""));
                return Ok((200, task("a", "edit")));
            }
            Ok((200, task("a", "cloud")))
        },
        true,
        None,
    )?;
    assert_eq!(patches, 1);
    Ok(())
}

#[test]
fn named_create_needs_review_and_moving_a_bound_task_never_retargets_it() -> Result<()> {
    let db = db()?;
    let available = Directory::from([("other".into(), "Work".into())]);
    choose(&db, &available, &Consent(true))?;
    new_task(&db)?;
    db.execute(
        "INSERT INTO task_info(task_id,list_name) VALUES(2,'Work')",
        [],
    )?;
    let mut posts = 0;
    let mut transport = |r: Request| {
        let list = if r.url.path().contains("/other/") {
            "other"
        } else {
            "list"
        };
        if r.method == "POST" {
            assert_eq!(list, "other");
            posts += 1;
            return Ok((201, task("id", "new")));
        }
        assert_eq!(r.method, "GET");
        if r.url.path().ends_with("/tasks/id") {
            return Ok((200, task("id", "new")));
        }
        Ok((200, page(list, 1, vec![])))
    };
    assert!(sync_bound(
        &db,
        "list",
        &available,
        &mut transport,
        true,
        None
    )?);
    assert!(!sync_bound(
        &db,
        "list",
        &available,
        &mut transport,
        true,
        Some(&Consent(true))
    )?);
    db.execute("UPDATE task_info SET list_name='' WHERE task_id=2", [])?;
    assert!(sync_bound(
        &db,
        "list",
        &available,
        &mut transport,
        true,
        Some(&Consent(true))
    )?);
    assert_eq!(posts, 1);
    Ok(())
}
