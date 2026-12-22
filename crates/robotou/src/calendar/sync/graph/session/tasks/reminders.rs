//! Graph alarms are absolute instants; local task leads are relative to a
//! civil deadline. Keep an independent alarm when no lead can represent it.
use super::*;
use chrono::{NaiveTime, Timelike};

fn instant(value: &Value) -> Result<DateTime<Utc>> {
    let wall = required(value, "dateTime")?
        .strip_suffix('Z')
        .unwrap_or(required(value, "dateTime")?)
        .parse::<NaiveDateTime>()?;
    ensure!(
        wall.second() == 0 && wall.nanosecond() == 0 && (1..=9999).contains(&wall.year()),
        "unsupported task precision"
    );
    Ok(zones::local(required(value, "timeZone")?, wall)?.to_utc())
}

pub(super) fn wire(t: DateTime<Utc>) -> Value {
    json!({"dateTime":t.format("%Y-%m-%dT%H:%M:%S").to_string(),"timeZone":"UTC"})
}

impl Task {
    pub(super) fn deadline(&self) -> Option<DateTime<Utc>> {
        let date = self.due.as_ref()?.parse::<NaiveDate>().ok()?;
        match &self.clock {
            None => Some(date.and_time(NaiveTime::MIN).and_utc()),
            Some(clock) => {
                let wall = date.and_time(NaiveTime::parse_from_str(clock, "%H:%M").ok()?);
                Some(Local.from_local_datetime(&wall).single()?.to_utc())
            }
        }
    }

    pub(super) fn decode_schedule(&mut self, item: &Value) -> Result<()> {
        let due = &item["dueDateTime"];
        if !due.is_null() {
            let t = instant(due)?;
            if t.time() == NaiveTime::MIN && due["timeZone"] == "UTC" {
                self.due = Some(t.date_naive().to_string());
            } else {
                let local = t.with_timezone(&Local);
                self.due = Some(local.date_naive().to_string());
                self.clock = Some(local.format("%H:%M").to_string());
                ensure!(self.deadline() == Some(t), "ambiguous task time");
            }
        }
        if item["isReminderOn"]
            .as_bool()
            .context("missing reminder flag")?
        {
            self.reminder = Some(instant(&item["reminderDateTime"])?.timestamp());
        }
        Ok(())
    }

    pub(super) fn read_schedule(&mut self, db: &Connection, id: i64) -> Result<()> {
        let (clock,lead,alarm) = db.query_row("SELECT s.clock,s.lead,a.at_utc FROM task_timing s LEFT JOIN task_alarm a USING(task_id) WHERE s.task_id=?",
            [id], |r|Ok((r.get(0)?,r.get::<_,Option<i64>>(1)?,r.get::<_,Option<i64>>(2)?))).optional()?.unwrap_or_default();
        self.clock = clock;
        self.reminder = if let Some(lead) = lead {
            ensure!(
                alarm.is_none() && self.clock.is_some(),
                "invalid task alarm"
            );
            Some(
                (self.deadline().context("invalid local deadline")? - TimeDelta::minutes(lead))
                    .timestamp(),
            )
        } else {
            alarm
        };
        Ok(())
    }

    pub(super) fn store_schedule(&self, db: &Connection, id: i64) -> Result<()> {
        let lead = self.reminder.zip(self.deadline()).and_then(|(alarm, due)| {
            let seconds = due.timestamp() - alarm;
            (self.clock.is_some() && (0..86400).contains(&seconds) && seconds % 60 == 0)
                .then_some(seconds / 60)
        });
        crate::todo::timing::store_schedule(
            db,
            id,
            self.clock.as_deref(),
            None,
            lead,
            self.reminder,
        )
    }
}
