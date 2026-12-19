use super::*;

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
        assert!(outcome == Outcome::Synced);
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
        assert!(outcome == Outcome::Synced);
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
    assert!(cycle(root, &key, &mut grant, || true, auth, &mut exchange)? == Outcome::Pending);
    assert_eq!(Grant::load(root, "calendar", &key)?.refresh, "rotated");
    grant.upload = true;
    assert!(cycle(root, &key, &mut grant, || true, auth, &mut exchange)? == Outcome::Synced);
    db.execute("DELETE FROM events", [])?;
    assert!(cycle(root, &key, &mut grant, || true, auth, &mut exchange)? == Outcome::Pending);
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
