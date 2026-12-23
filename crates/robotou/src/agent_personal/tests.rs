use super::*;
fn preview(path: &Path, tool: &str, v: &Value) -> Result<Review> {
    let Response::Card(_, r) = local(path, tool, v, None)? else {
        panic!("no card")
    };
    Ok(r)
}
fn answer(path: &Path, tool: &str, v: &Value, review: Option<&Review>) -> Result<String> {
    let Response::Answer(s) = local(path, tool, v, review)? else {
        panic!("not approved")
    };
    Ok(s)
}
fn apply(path: &Path, tool: &str, v: &Value) -> Result<Value> {
    let r = preview(path, tool, v)?;
    Ok(serde_json::from_str(&answer(path, tool, v, Some(&r))?)?)
}

#[test]
fn memo_bodies_never_appear_in_the_automatic_projection_or_on_stale_approval() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let v = json!({"title":"推导","body":"**private**\n\n$$x^2$$"});
    let review = preview(root, "memo_save", &v)?;
    assert!(!root.join("local.sqlite3").exists());
    assert!(answer(
        root,
        "memo_save",
        &json!({"title":"changed","body":"other"}),
        Some(&review)
    )
    .is_err());
    let result = apply(root, "memo_save", &v)?;
    assert_eq!(result["id"], 1);
    let rows = answer(root, "personal_list", &json!({"module":"memo"}), None)?;
    assert!(rows.contains("推导") && !rows.contains("private"));
    assert_eq!(
        answer(
            root,
            "personal_list",
            &json!({"module":"memo","query":"private"}),
            None
        )?,
        "[]"
    );
    let req = json!({"module":"memo","id":1});
    let read = preview(root, "personal_read", &req)?;
    assert_eq!(answer(root, "personal_read", &req, Some(&read))?, v["body"]);
    let update = json!({"id":1,"title":"changed","body":"new"});
    let edit = preview(root, "memo_save", &update)?;
    apply(root, "memo_save", &update)?;
    assert!(answer(root, "personal_read", &req, Some(&read)).is_err());
    assert!(answer(root, "memo_save", &update, Some(&edit)).is_err());
    Ok(())
}
#[test]
fn outlook_destination_is_part_of_approval_and_is_not_a_cloud_receipt() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let db = personal::open(root, Calendar::SCHEMA)?;
    let mut v = json!({"title":"Review","start":"2027-01-02 13:00","end":"2027-01-02 13:45"});
    let unbound = preview(root, "calendar_save", &v)?;
    calendar::bind_test_calendar(&db, "example", "primary")?;
    assert!(answer(root, "calendar_save", &v, Some(&unbound)).is_err());
    let saved = apply(root, "calendar_save", &v)?;
    assert_eq!(saved["status"], tr("Pending upload"));
    v["local_only"] = json!(true);
    let saved = apply(root, "calendar_save", &v)?;
    assert_eq!(saved["status"], tr("Local only"));
    let rows = answer(root, "personal_list", &json!({"module":"calendar"}), None)?;
    assert!(rows.contains("Review") && !rows.contains("once"));
    db.execute_batch("UPDATE sync_link SET sent='frozen'")?;
    assert_eq!(
        calendar::destination::summary(&db, root, || false)?.1,
        [0, 1, 0, 0]
    );
    Ok(())
}
#[test]
fn task_edit_keeps_hidden_fields_and_completion_is_not_repeatable() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    apply(
        root,
        "todo_save",
        &json!({"title":"Call","due":"2027-02-03","priority":1}),
    )?;
    let db = personal::open(root, Tasks::SCHEMA)?;
    db.execute_batch("INSERT INTO task_info(task_id,note) VALUES(1,'private')")?;
    apply(root, "todo_save", &json!({"title":"Meeting","id":1}))?;
    let rows = answer(root, "personal_list", &json!({"module":"todo"}), None)?;
    assert!(rows.contains("2027-02-03") && !rows.contains("private"));
    let v = json!({"id":1,"done":true});
    apply(root, "todo_complete", &v)?;
    assert!(preview(root, "todo_complete", &v).is_err());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM tasks WHERE done=1 AND priority=1",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}
#[cfg(feature = "mail")]
#[test]
fn mail_reader_only_shares_the_approved_open_message() -> Result<()> {
    use robotou_core::PaneId;
    let mut app = App::new_default();
    let insert = |app: &mut App, text: &str| {
        app.panes.insert(
            PaneId(99999),
            Box::new(robotou_mail_addon::tui::MailPane::reading_for_test(
                text.into(),
            )),
        );
    };
    insert(&mut app, "private text");
    let Response::Answer(rows) =
        app.personal_mail("personal_list", &json!({"module":"mail"}), None)?
    else {
        panic!()
    };
    assert!(
        rows.contains("fixture message")
            && !rows.contains("private")
            && !rows.contains("sender")
            && !rows.contains("preview")
    );
    let req = json!({"module":"mail","id":1});
    let Response::Card(lines, stamp) = app.personal_mail("personal_read", &req, None)? else {
        panic!()
    };
    assert!(!lines.join("").contains("private"));
    assert!(app
        .personal_mail(
            "personal_read",
            &json!({"module":"mail","id":2}),
            Some(&stamp)
        )
        .is_err());
    assert!(
        matches!(app.personal_mail("personal_read",&req,Some(&stamp))?,Response::Answer(s) if s=="private text")
    );
    insert(&mut app, "different");
    assert!(app
        .personal_mail("personal_read", &req, Some(&stamp))
        .is_err());
    Ok(())
}
