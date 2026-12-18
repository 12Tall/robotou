//! Task deadlines use local civil time. Snoozes are absolute instants and
//! never move the deadline. Only completion creates the next occurrence.
//! notified: 0 = pending, 1 = delivered to the reminder inbox, 2 = dismissed.
use super::*;
use chrono::{DateTime, Days, NaiveTime, TimeDelta, TimeZone, Utc};
use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests;

pub(super) fn edit(db: &Connection, Key(id, rev): Key, snoozing: bool) -> Result<Action> {
    let text = db
        .query_row(
            "SELECT COALESCE(t.due,'') || ' | ' || COALESCE(s.clock,'') || ' | ' ||
                COALESCE(s.rule,'once') || ' | ' || COALESCE(s.lead,'')
         FROM tasks t LEFT JOIN task_timing s ON s.task_id=t.id
         WHERE t.id=? AND t.revision=? AND NOT t.done",
            [id, rev],
            |r| r.get(0),
        )
        .optional()?
        .context(tr("Select an open task and reload if changed"))?;
    if snoozing {
        Ok(Action::Edit(Form::Snooze, "10".into()))
    } else {
        Ok(Action::Edit(Form::Timing, text))
    }
}

pub(super) fn save(db: &Connection, Key(id, rev): Key, text: &str) -> Result<()> {
    let mut fields = text.split('|').map(str::trim);
    let date = fields
        .next()
        .filter(|s| !s.is_empty())
        .map(str::parse::<NaiveDate>)
        .transpose()?;
    let clock = fields
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| NaiveTime::parse_from_str(s, "%H:%M"))
        .transpose()?;
    let rule = fields.next().filter(|s| !s.is_empty()).unwrap_or("once");
    let lead = fields
        .next()
        .filter(|s| !s.is_empty())
        .map(str::parse::<i64>)
        .transpose()?;
    ensure!(
        fields.next().is_none()
            && date.is_none_or(|d| (1..=9999).contains(&d.year()))
            && matches!(rule, "once" | "daily" | "weekly" | "monthly" | "yearly")
            && lead.is_none_or(|n| (0..1440).contains(&n)),
        "{}",
        tr("Check the date, time, repeat and reminder")
    );
    ensure!(
        date.is_some() || (clock.is_none() && rule == "once"),
        "{}",
        tr("Set a due date first")
    );
    ensure!(
        clock.is_some() || lead.is_none(),
        "{}",
        tr("Set a due time for reminders")
    );
    let clock = clock.map(|t| t.format("%H:%M").to_string());
    let tx = db.unchecked_transaction()?;
    changed(tx.execute(
        "UPDATE tasks SET due=?,revision=revision+1 WHERE id=? AND revision=? AND NOT done",
        params![date.map(|d| d.to_string()), id, rev],
    )?)?;
    // Saving unrelated changes must not reissue a delivered reminder.
    tx.execute("INSERT INTO task_timing(task_id,clock,rule,lead) VALUES(?,?,?,?)
        ON CONFLICT(task_id) DO UPDATE SET clock=excluded.clock,rule=excluded.rule,lead=excluded.lead,
        notified=CASE WHEN clock IS excluded.clock AND lead IS excluded.lead THEN notified ELSE 0 END,
        snooze=CASE WHEN clock IS excluded.clock AND lead IS excluded.lead THEN snooze END",
        params![id,clock,rule,lead])?;
    tx.commit()?;
    Ok(())
}

pub(super) fn snooze(
    db: &Connection,
    Key(id, rev): Key,
    text: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let minutes: i64 = text.parse()?;
    ensure!(
        (0..=1440).contains(&minutes),
        "{}",
        tr("Choose up to one day")
    );
    let until = (minutes > 0).then(|| (now + TimeDelta::minutes(minutes)).timestamp());
    let tx = db.unchecked_transaction()?;
    changed(tx.execute(
        "UPDATE tasks SET revision=revision+1 WHERE id=? AND revision=? AND NOT done",
        [id, rev],
    )?)?;
    tx.execute(
        "INSERT INTO task_timing(task_id,snooze,notified) VALUES(?,?,?)
        ON CONFLICT(task_id) DO UPDATE SET snooze=excluded.snooze,notified=excluded.notified",
        params![id, until, if minutes == 0 { 2 } else { 0 }],
    )?;
    tx.commit()?;
    Ok(())
}

// Skip absent month days and Feb 29 rather than drifting to a new anchor.
fn next(date: NaiveDate, rule: &str) -> Option<NaiveDate> {
    let next = match rule {
        "daily" => date.checked_add_days(Days::new(1))?,
        "weekly" => date.checked_add_days(Days::new(7))?,
        "monthly" => (1..=2).find_map(|n| {
            let month = date.month0() + n;
            NaiveDate::from_ymd_opt(
                date.year() + (month / 12) as i32,
                month % 12 + 1,
                date.day(),
            )
        })?,
        "yearly" => (1..=8).find_map(|n| date.with_year(date.year() + n))?,
        _ => return None,
    };
    (next.year() <= 9999).then_some(next)
}

pub(super) fn toggle(db: &Connection, key: Key) -> Result<()> {
    // Marked tasks already share a transaction. Never commit a partial batch.
    if !db.is_autocommit() {
        return toggle_in_transaction(db, key);
    }
    let tx = db.unchecked_transaction()?;
    toggle_in_transaction(&tx, key)?;
    tx.commit()?;
    Ok(())
}

fn toggle_in_transaction(db: &Connection, Key(id, rev): Key) -> Result<()> {
    changed(db.execute(
        "UPDATE tasks SET done=NOT done,revision=revision+1 WHERE id=? AND revision=?",
        [id, rev],
    )?)?;
    let series: Option<(String, String)> = db
        .query_row(
            "SELECT due,rule FROM tasks JOIN task_timing ON task_id=id
         WHERE id=? AND done AND due IS NOT NULL AND rule<>'once'",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((date, rule)) = series {
        if let Some(due) = next(date.parse()?, &rule) {
            db.execute(
                "INSERT INTO tasks(title,due,priority,tags)
                SELECT title,?,priority,tags FROM tasks WHERE id=?",
                params![due.to_string(), id],
            )?;
            let child = db.last_insert_rowid();
            db.execute(
                "INSERT INTO task_info(task_id,list_name,note,parent_id)
                SELECT ?,list_name,note,parent_id FROM task_info WHERE task_id=?",
                [child, id],
            )?;
            db.execute(
                "INSERT INTO task_timing(task_id,clock,rule,lead)
                SELECT ?,clock,rule,lead FROM task_timing WHERE task_id=?",
                [child, id],
            )?;
        }
    }
    // The series belongs to its new open occurrence. Reopening and completing
    // a historical row a second time cannot create a duplicate successor.
    db.execute(
        "UPDATE task_timing SET rule='once',snooze=NULL,notified=CASE WHEN notified=1 THEN 2 ELSE notified END
        WHERE task_id=? AND EXISTS(SELECT 1 FROM tasks WHERE id=task_id AND done)",
        [id],
    )?;
    Ok(())
}

pub(crate) fn due(db: &Connection, now: DateTime<Utc>) -> Result<usize> {
    let tx = db.unchecked_transaction()?;
    let mut ready = Vec::new();
    {
        let mut query=tx.prepare("SELECT task_id,snooze,due,clock,lead FROM task_timing JOIN tasks ON task_id=id
            WHERE NOT done AND NOT notified AND (snooze<=?1 OR (snooze IS NULL AND lead IS NOT NULL AND due<=?2))")?;
        let tomorrow = now.with_timezone(&Local).date_naive() + Days::new(1);
        let mut rows = query.query(params![now.timestamp(), tomorrow.to_string()])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, Option<i64>>(1)?.is_none() {
                let day: NaiveDate = row.get::<_, String>(2)?.parse()?;
                let clock = NaiveTime::parse_from_str(&row.get::<_, String>(3)?, "%H:%M")?;
                let wall = day.and_time(clock);
                let lead = TimeDelta::minutes(row.get(4)?);
                // Fall-back hours use the first occurrence. In a skipped hour
                // alert once the local clock has advanced past the deadline.
                let reached = match Local.from_local_datetime(&wall).earliest() {
                    Some(t) => now >= t - lead,
                    None => now.with_timezone(&Local).naive_local() >= wall,
                };
                if !reached {
                    continue;
                }
            }
            ready.push(row.get::<_, i64>(0)?);
        }
    }
    let mut count = 0;
    for id in ready {
        count += tx.execute(
            "UPDATE task_timing SET notified=1,snooze=NULL WHERE task_id=? AND NOT notified",
            [id],
        )?;
    }
    tx.commit()?;
    Ok(count)
}
