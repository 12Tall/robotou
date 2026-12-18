use super::*;

#[test]
fn concurrent_edit_keeps_both_versions_only_after_explicit_save() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    let other = open(home.path(), Tasks::SCHEMA)?;
    p.board
        .save(&other, None, "Plan | 2027-03-05 | 1 | #team")?;
    p.refresh();
    let key = p.rows[0].key;
    p.input(KeyCode::Char('e').into());
    p.input(KeyCode::Tab.into());
    p.popup_paste(" local", &mut Ctx::new());
    p.board.save(&other, key, "Plan remote")?;
    for _ in 0..2 {
        p.input(KeyCode::Enter.into());
    }
    assert_eq!(p.board.rows(&other, home.path())?.len(), 1);
    let buf = paint(&mut p, 35, 12);
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("F4"), "{text}");
    p.input(KeyCode::F(4).into());
    assert!(p.wants_esc());
    assert_eq!(p.board.rows(&other, home.path())?.len(), 1);
    p.input(KeyCode::Enter.into());
    let rows = p.board.rows(&other, home.path())?;
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|r| r.draft == "Plan local | 2027-03-05 | 1 | #team"));
    assert!(rows
        .iter()
        .any(|r| r.label.contains("Plan remote") && r.key.unwrap().0 == key.unwrap().0));
    Ok(())
}

#[test]
fn deleted_calendar_series_stays_deleted_on_retry_and_escape() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(home.path().to_owned()));
    let other = open(home.path(), Calendar::SCHEMA)?;
    let day = "2028-03-05".parse()?;
    p.board.focus_date(day);
    p.board.save(&other, None, "2028-03-05 | Review | weekly")?;
    p.refresh();
    let key = p.rows[p.selected].key.unwrap();
    p.input(KeyCode::Char('e').into());
    p.board.delete(&other, key)?;
    p.input(KeyCode::Enter.into());
    p.input(KeyCode::Enter.into());
    p.input(KeyCode::Esc.into());
    assert!(p.rows.iter().all(|row| row.key.is_none()));
    assert_eq!(
        other.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn abandoning_a_prepared_copy_reloads_the_winning_revision() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    let other = open(home.path(), Tasks::SCHEMA)?;
    p.board.save(&other, None, "Plan")?;
    p.refresh();
    p.input(KeyCode::Char('e').into());
    p.board.save(&other, p.rows[0].key, "New plan")?;
    for code in [KeyCode::Enter, KeyCode::F(4), KeyCode::Esc] {
        p.input(code.into());
    }
    assert_eq!(p.rows.len(), 1);
    assert!(p.rows[0].label.contains("New plan"));
    Ok(())
}

#[test]
fn linked_task_conflict_copy_never_writes_an_event() -> Result<()> {
    let home = tempfile::tempdir()?;
    let dir = home.path().join("todo");
    let other = open(&dir, Tasks::SCHEMA)?;
    let tasks = Tasks::default();
    tasks.save(&other, None, "Buy milk | 2027-01-02")?;
    crate::addons::set_runtime_enabled("todo", true).map_err(anyhow::Error::msg)?;
    let mut p = Planner::<Calendar>::new(Some(home.path().join("calendar")));
    p.board.focus_date("2027-01-02".parse()?);
    p.refresh();
    p.input(KeyCode::Char('e').into());
    tasks.delete(&other, tasks.rows(&other, &dir)?[0].key.unwrap())?;
    p.input(KeyCode::Enter.into());
    paint(&mut p, 35, 12);
    let target = p
        .hits
        .iter()
        .find(|(_, h)| matches!(h, view::Hit::Dialog(KeyCode::F(4))))
        .unwrap()
        .0;
    p.handle_mouse(click(target.x, target.y), &mut Ctx::new());
    assert!(tasks.rows(&other, &dir)?.is_empty());
    p.input(KeyCode::Enter.into());
    assert_eq!(tasks.rows(&other, &dir)?.len(), 1);
    assert!(p.rows.iter().all(|row| row.key.is_none()));
    crate::addons::set_runtime_enabled("todo", false).map_err(anyhow::Error::msg)?;
    Ok(())
}
