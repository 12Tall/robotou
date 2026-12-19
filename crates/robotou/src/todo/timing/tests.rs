use super::*;
use crate::personal::open;

fn current(db: &Connection) -> Result<Key> {
    Ok(db.query_row(
        "SELECT id,revision FROM tasks WHERE NOT done ORDER BY id LIMIT 1",
        [],
        |r| Ok(Key(r.get(0)?, r.get(1)?)),
    )?)
}

#[test]
fn independent_alarm_can_be_kept_cleared_or_replaced() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Tasks::SCHEMA)?;
    Tasks::default().save(&db, None, "Call")?;
    let at = "2027-04-12T11:30:00Z".parse::<DateTime<Utc>>()?;
    db.execute("INSERT INTO task_timing(task_id) VALUES(1)", [])?;
    db.execute("INSERT INTO task_alarm VALUES(1,?)", [at.timestamp()])?;
    let Action::Edit(Form::Timing, draft) = edit(&db, current(&db)?, false)? else {
        panic!("expected timing editor")
    };
    assert!(draft.ends_with(
        &at.with_timezone(&Local)
            .format("@%Y-%m-%d %H:%M %:z")
            .to_string()
    ));
    assert_eq!(due(&db, at)?, 1);
    let stale = current(&db)?;
    save(&db, stale, &draft)?;
    assert!(save(&db, stale, " | | once | ").is_err());
    assert_eq!(due(&db, at)?, 0);
    save(&db, current(&db)?, " | | once | ")?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM task_alarm", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    assert!(Tasks {
        view: 6,
        ..Default::default()
    }
    .rows(&db, Path::new("."))?
    .is_empty());
    save(&db, current(&db)?, " | | once | @2027-04-12 12:30 +01:00")?;
    assert_eq!(due(&db, at - TimeDelta::minutes(1))?, 0);
    assert_eq!(due(&db, at)?, 1);
    save(&db, current(&db)?, "2027-05-12 | 10:30 | once | 10")?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM task_alarm", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(due(&db, at)?, 0);
    Ok(())
}

#[test]
fn independent_alarm_survives_rescheduling_an_older_database() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = Connection::open(tmp.path().join("local.sqlite3"))?;
    db.execute_batch(
        "CREATE TABLE tasks(id INTEGER PRIMARY KEY,revision INTEGER DEFAULT 1,
        title TEXT,due TEXT,priority INTEGER,tags TEXT,done INTEGER DEFAULT 0);
        CREATE TRIGGER task_reschedule AFTER UPDATE OF due ON tasks
        WHEN NEW.due IS NOT OLD.due BEGIN
            UPDATE task_timing SET snooze=NULL,notified=0 WHERE task_id=NEW.id;
            DELETE FROM task_timing WHERE task_id=NEW.id AND NEW.due IS NULL;
        END;",
    )?;
    drop(db);
    let db = open(tmp.path(), Tasks::SCHEMA)?;
    let board = Tasks::default();
    board.save(&db, None, "Call | 2027-05-10")?;
    let at = "2027-04-12T11:30:00Z".parse::<DateTime<Utc>>()?;
    db.execute(
        "INSERT INTO task_timing(task_id,clock) VALUES(1,'10:00')",
        [],
    )?;
    db.execute("INSERT INTO task_alarm VALUES(1,?)", [at.timestamp()])?;
    assert_eq!(due(&db, at)?, 1);
    board.save(&db, Some(current(&db)?), "Call | 2027-05-12")?;
    assert_eq!(due(&db, at)?, 0);
    board.save(&db, Some(current(&db)?), "Call")?;
    drop(db);
    let db = open(tmp.path(), Tasks::SCHEMA)?;
    let (clock, alarm, notified) = db.query_row(
        "SELECT clock,at_utc,notified FROM task_timing JOIN task_alarm USING(task_id)",
        [],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )?;
    assert_eq!((clock, alarm, notified), (None, at.timestamp(), 1));
    snooze(&db, current(&db)?, "10", at)?;
    board.save(&db, Some(current(&db)?), "Call | 2027-06-12")?;
    assert_eq!(due(&db, at + TimeDelta::minutes(9))?, 0);
    assert_eq!(due(&db, at + TimeDelta::minutes(10))?, 1);
    assert_eq!(due(&db, at + TimeDelta::minutes(11))?, 0);
    Ok(())
}

#[test]
fn delivery_survives_restarts_and_snooze_changes_only_the_alarm() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let connect = || open(tmp.path(), Tasks::SCHEMA);
    let db = connect()?;
    let board = Tasks::default();
    board.save(&db, None, "Call | 2027-01-12")?;
    let deadline = Local
        .with_ymd_and_hms(2027, 1, 12, 10, 30, 0)
        .single()
        .unwrap()
        .to_utc();
    let stale = current(&db)?;
    save(&db, stale, "2027-01-12 | 10:30 | once | 15")?;
    assert!(save(&db, stale, "2027-01-12 | 10:30 | weekly | 0").is_err());
    assert_eq!(due(&db, deadline - TimeDelta::minutes(16))?, 0);
    assert_eq!(due(&db, deadline - TimeDelta::minutes(15))?, 1);
    drop(db);
    let db = connect()?;
    board.save(&db, Some(current(&db)?), "Call again | 2027-01-12")?;
    assert_eq!(due(&db, deadline)?, 0);
    snooze(&db, current(&db)?, "30", deadline)?;
    assert_eq!(due(&db, deadline + TimeDelta::minutes(29))?, 0);
    let other = connect()?;
    assert_eq!(due(&other, deadline + TimeDelta::minutes(30))?, 1);
    assert_eq!(due(&db, deadline + TimeDelta::hours(1))?, 0);
    assert!(board.rows(&db, tmp.path())?[0]
        .label
        .contains("2027-01-12 10:30"));
    snooze(&db, current(&db)?, "10", deadline)?;
    Tasks::default().action(KeyCode::Char('D'), Some((&db, current(&db)?)))?;
    assert_eq!(due(&db, deadline + TimeDelta::days(1))?, 0);
    Ok(())
}

#[test]
fn overdue_and_calendar_projection_use_time_but_keep_date_only_tasks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("todo");
    let db = open(&dir, Tasks::SCHEMA)?;
    let mut board = Tasks::default();
    board.save(&db, None, "Morning | 2027-05-13")?;
    save(&db, current(&db)?, "2027-05-13 | 10:15 | daily | 5")?;
    board.save(&db, None, "All day | 2027-05-13")?;
    board.view = 2;
    let day = "2027-05-13".parse()?;
    assert!(board
        .list_at(&db, day, NaiveTime::from_hms_opt(10, 14, 0).unwrap())?
        .is_empty());
    let rows = board.list_at(&db, day, NaiveTime::from_hms_opt(10, 16, 0).unwrap())?;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].label.starts_with('!'));
    let mut cal = crate::calendar::Calendar::default();
    cal.focus_date(day);
    cal.action(KeyCode::Char('3'), None)?;
    let root = tmp.path().join("calendar");
    let calendar = open(&root, crate::calendar::Calendar::SCHEMA)?;
    crate::addons::set_runtime_enabled("todo", true).map_err(anyhow::Error::msg)?;
    let events = cal.rows(&calendar, &root)?;
    crate::addons::set_runtime_enabled("todo", false).map_err(anyhow::Error::msg)?;
    assert!(events.iter().any(|row| row.label.contains("10:15")
        && row.label.contains("Morning")
        && row.label.contains("↻")));
    Ok(())
}

#[test]
fn reminder_inbox_catches_up_once_and_dismissal_survives_reload() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = open(temp.path(), Tasks::SCHEMA)?;
    let mut board = Tasks::default();
    board.save(&db, None, "Hidden title")?;
    board.action(KeyCode::Char('7'), None)?;
    assert!(board.rows(&db, temp.path())?.is_empty());
    let now = Utc::now();
    snooze(&db, current(&db)?, "10", now)?;
    assert_eq!(board.rows(&db, temp.path())?.len(), 1);
    assert_eq!(due(&db, now + TimeDelta::days(1))?, 1);
    assert_eq!(board.rows(&db, temp.path())?.len(), 1);
    snooze(&db, current(&db)?, "0", now + TimeDelta::days(1))?;
    drop(db);
    let db = open(temp.path(), Tasks::SCHEMA)?;
    assert_eq!(due(&db, now + TimeDelta::days(2))?, 0);
    assert!(board.rows(&db, temp.path())?.is_empty());
    Ok(())
}

#[test]
fn timing_validation_and_rescheduling_clear_old_alarms() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Tasks::SCHEMA)?;
    let board = Tasks::default();
    board.save(&db, None, "Lunch")?;
    for bad in [
        " | 10:30",
        " | | weekly",
        "2027-01-10 | 24:59",
        "2027-01-10 | | once | 5",
        "2027-01-10|12:00|other",
        "2027-01-10 | 12:00 | daily | -1",
        " | | once | @2027-02-29 08:00",
        " | | once | @2027-01-10 25:00",
        " | | once | @2027-01-10 10:00 +36:00",
    ] {
        assert!(save(&db, current(&db)?, bad).is_err(), "{bad}");
    }
    save(&db, current(&db)?, "2027-01-10 | 12:00 | once | 0")?;
    let time = Local
        .with_ymd_and_hms(2027, 1, 10, 12, 0, 0)
        .single()
        .unwrap()
        .to_utc();
    snooze(&db, current(&db)?, "30", time)?;
    board.save(&db, Some(current(&db)?), "Lunch | 2027-01-11")?;
    assert_eq!(due(&db, time + TimeDelta::hours(1))?, 0);
    assert_eq!(due(&db, time + TimeDelta::days(1))?, 1);
    board.save(&db, Some(current(&db)?), "Lunch")?;
    assert!(!board.rows(&db, Path::new("."))?[0].label.contains("12:00"));
    Ok(())
}

#[test]
fn next_occurrence_copies_metadata_and_participates_in_batch_rollback() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(Tasks::SCHEMA)?;
    let mut board = Tasks::default();
    board.save(&db, None, "Paper | 2027-01-31 | 1 | #review")?;
    details::save(
        &db,
        current(&db)?,
        &Form::Details(vec![]),
        "Lab | Check data",
    )?;
    save(&db, current(&db)?, "2027-01-31 | 17:05 | monthly | 10")?;
    let key = current(&db)?;
    let tx = db.unchecked_transaction()?;
    board.action(KeyCode::Char('D'), Some((&tx, key)))?;
    assert!(board.action(KeyCode::Char('D'), Some((&tx, key))).is_err());
    tx.rollback()?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?,
        1
    );
    board.action(KeyCode::Char('D'), Some((&db, key)))?;
    let rows = board.rows(&db, Path::new("."))?;
    assert_eq!(rows.len(), 1);
    for value in [
        "2027-03-31 17:05",
        "Lab",
        "Check data",
        "#review",
        "P1",
        "↻",
    ] {
        assert!(rows[0].label.contains(value), "{value}");
    }
    assert!(board.action(KeyCode::Char('D'), Some((&db, key))).is_err());
    Ok(())
}
