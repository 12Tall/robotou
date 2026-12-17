//! Fixed-offset local calendar. Each stored row is a series, not one row per occurrence.
use crate::personal::{changed, Action, Board, Key, Row};
use anyhow::{ensure, Context, Result};
use chrono::{
    DateTime, Datelike, Days, FixedOffset, Local, Months, NaiveDate, NaiveDateTime, TimeDelta,
    TimeZone, Utc,
};
use ratatui::crossterm::event::KeyCode;
use robotou_core::i18n::tr;
use rusqlite::{params, Connection, OpenFlags};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const VIEWS: [&str; 4] = ["Month view", "Week view", "Day view", "Agenda view"];
const FORMAT: &str = "YYYY-MM-DD HH:MM ±HH:MM | Title | once/daily/weekly/monthly | alert minutes";
pub struct Calendar {
    date: NaiveDate,
    view: usize,
}
impl Default for Calendar {
    fn default() -> Self {
        Self {
            date: Local::now().date_naive(),
            view: 0,
        }
    }
}

struct Event {
    start: DateTime<FixedOffset>,
    title: String,
    repeat: String,
    alert: Option<i64>,
}
impl Event {
    fn parse(text: &str) -> Result<Self> {
        let mut fields = text.split('|').map(str::trim);
        let raw = fields.next().unwrap_or_default();
        let start = if let Ok(t) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M") {
            Local
                .from_local_datetime(&t)
                .single()
                .context("Ambiguous or invalid local time")?
                .fixed_offset()
        } else {
            DateTime::parse_from_str(raw, "%Y-%m-%d %H:%M %:z")?
        };
        let title = fields.next().unwrap_or_default();
        let repeat = fields.next().filter(|s| !s.is_empty()).unwrap_or("once");
        let alert = fields
            .next()
            .filter(|s| !s.is_empty())
            .map(str::parse::<i64>)
            .transpose()?;
        ensure!(
            !title.is_empty()
                && !text.chars().any(char::is_control)
                && fields.next().is_none()
                && (1..=9999).contains(&start.year())
                && matches!(repeat, "once" | "daily" | "weekly" | "monthly")
                && alert.is_none_or(|n| (0..1440).contains(&n)),
            "{}",
            tr(FORMAT)
        );
        Ok(Self {
            start,
            title: title.to_owned(),
            repeat: repeat.into(),
            alert,
        })
    }
    fn draft(&self) -> String {
        format!(
            "{} | {} | {} | {}",
            self.start.format("%Y-%m-%d %H:%M %:z"),
            self.title,
            self.repeat,
            self.alert.map(|n| n.to_string()).unwrap_or_default()
        )
    }
    fn occurs(&self, date: NaiveDate) -> Option<DateTime<FixedOffset>> {
        let first = self.start.date_naive();
        if date < first {
            return None;
        }
        match self.repeat.as_str() {
            "once" if date == first => {}
            "daily" => {}
            "weekly" if date.weekday() == first.weekday() => {}
            "monthly" if date.day() == first.day() => {}
            _ => return None,
        }
        self.start
            .offset()
            .from_local_datetime(&date.and_time(self.start.time()))
            .single()
    }
}
fn events(db: &Connection) -> Result<Vec<(Key, Event)>> {
    let mut q = db.prepare("SELECT id,revision,spec FROM events ORDER BY id")?;
    let mut rows = q.query([])?;
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        out.push((
            Key(r.get(0)?, r.get(1)?),
            Event::parse(&r.get::<_, String>(2)?)?,
        ));
    }
    Ok(out)
}

// A locked or incompatible optional database must not hide local events.
fn due_tasks(path: &Path, from: NaiveDate, end: NaiveDate) -> Result<Vec<(NaiveDate, i64, Row)>> {
    let mut lines = Vec::new();
    let tasks = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    tasks.busy_timeout(Duration::from_millis(50))?;
    tasks.execute_batch("PRAGMA trusted_schema=OFF;")?;
    let mut q = tasks.prepare(
        "SELECT due,title FROM tasks WHERE done=0 AND due>=? AND due<? ORDER BY priority,id",
    )?;
    let mut rows = q.query([from.to_string(), end.to_string()])?;
    while let Some(r) = rows.next()? {
        let day: NaiveDate = r.get::<_, String>(0)?.parse()?;
        let title: String = r.get(1)?;
        lines.push((
            day,
            i64::MIN,
            Row {
                key: None,
                date: Some(day),
                label: format!("{}  □  {title}", day.format("%m-%d")),
                draft: String::new(),
            },
        ))
    }
    Ok(lines)
}

impl Calendar {
    fn period(&self) -> (NaiveDate, NaiveDate) {
        let date = self.date;
        match self.view {
            0 => {
                let first = date.with_day(1).unwrap();
                (first, first + Months::new(1))
            }
            1 => {
                let first = date - Days::new(date.weekday().num_days_from_monday() as u64);
                (first, first + Days::new(7))
            }
            2 => (date, date + Days::new(1)),
            _ => (date, date + Days::new(30)),
        }
    }
    fn agenda(&self, db: &Connection, tasks: Option<&Path>) -> Result<Vec<Row>> {
        let (from, end) = self.period();
        let mut lines = Vec::new();
        for (key, event) in events(db)? {
            // Include the date on either side of the international date line.
            for n in -2..(end - from).num_days() + 2 {
                let Some(time) = event.occurs(from + TimeDelta::days(n)) else {
                    continue;
                };
                let local = time.with_timezone(&Local);
                let day = local.date_naive();
                if !(from..end).contains(&day) {
                    continue;
                }
                let repeat = if event.repeat == "once" { "" } else { " ↻" };
                let alarm = if event.alert.is_some() { " •" } else { "" };
                lines.push((
                    day,
                    time.timestamp(),
                    Row {
                        key: Some(key),
                        date: Some(day),
                        label: format!(
                            "{}  {}{repeat}{alarm}",
                            local.format("%m-%d %H:%M"),
                            event.title
                        ),
                        draft: event.draft(),
                    },
                ));
            }
        }
        if let Some(path) = tasks.filter(|path| path.is_file()) {
            match due_tasks(path, from, end) {
                Ok(tasks) => lines.extend(tasks),
                Err(_) => lines.push((
                    from,
                    i64::MIN,
                    Row {
                        key: None,
                        date: None,
                        label: tr("Todo unavailable; press r to retry").to_string(),
                        draft: String::new(),
                    },
                )),
            }
        }
        if self.view != 3 {
            for n in 0..(end - from).num_days() {
                let day = from + TimeDelta::days(n);
                if !lines.iter().any(|(date, _, _)| *date == day) {
                    lines.push((
                        day,
                        0,
                        Row {
                            key: None,
                            date: Some(day),
                            label: format!("{}  —", day.format("%m-%d %a")),
                            draft: String::new(),
                        },
                    ));
                }
            }
        }
        lines.sort_by_key(|(d, t, _)| (*d, *t));
        Ok(lines.into_iter().map(|(_, _, r)| r).collect())
    }
}

impl Board for Calendar {
    const ID: &'static str = "calendar";
    const TITLE: &'static str = "Calendar";
    const ICON: &'static str = "▦";
    const OPEN: &'static str = "Calendar: local events";
    const COMMAND: &'static str = "calendar.open";
    const HELP: &'static str =
        "1 Month · 2 Week · 3 Day · 4 Agenda · ← → · t Today · edits affect series";
    const FORMAT: &'static str = FORMAT;
    const SCHEMA: &'static str = "CREATE TABLE IF NOT EXISTS events(
        id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL DEFAULT 1,
        spec TEXT NOT NULL,last_alert INTEGER)";
    fn header(&self) -> String {
        let (from, end) = self.period();
        format!(
            "{}  {} — {}",
            tr(VIEWS[self.view]),
            from,
            end - Days::new(1)
        )
    }
    fn initial(&self, date: Option<NaiveDate>) -> String {
        format!("{} 09:00 | ", date.unwrap_or(self.date))
    }
    fn rows(&self, db: &Connection, root: &Path) -> Result<Vec<Row>> {
        let tasks = if crate::addons::is_enabled("todo") {
            root.parent().map(|base| base.join("todo/local.sqlite3"))
        } else {
            None
        };
        self.agenda(db, tasks.as_deref())
    }
    fn save(&self, db: &Connection, key: Option<Key>, text: &str) -> Result<()> {
        let draft = Event::parse(text)?.draft();
        // last_alert is an occurrence timestamp. Editing a title shouldn't
        // repeat a notification, but moving the start should re-arm it.
        let affected = match key {
            None => db.execute("INSERT INTO events(spec) VALUES(?)", [draft])?,
            Some(Key(id, rev)) => db.execute(
                "UPDATE events SET spec=?1,revision=revision+1,
                 last_alert=CASE WHEN substr(spec,1,instr(spec,'|'))=substr(?1,1,instr(?1,'|'))
                                 THEN last_alert END WHERE id=?2 AND revision=?3",
                params![draft, id, rev],
            )?,
        };
        changed(affected)
    }
    fn delete(&self, db: &Connection, Key(id, rev): Key) -> Result<()> {
        changed(db.execute("DELETE FROM events WHERE id=? AND revision=?", [id, rev])?)
    }
    fn action(&mut self, code: KeyCode, _: Option<(&Connection, Key)>) -> Result<Action> {
        match code {
            KeyCode::Char(n @ '1'..='4') => self.view = n as usize - '1' as usize,
            KeyCode::Char('t') => self.date = Local::now().date_naive(),
            KeyCode::Left | KeyCode::Right => {
                let (from, end) = self.period();
                let d = match (self.view, code) {
                    (0, KeyCode::Left) => self.date - Months::new(1),
                    (0, _) => self.date + Months::new(1),
                    (_, KeyCode::Left) => self.date - (end - from),
                    _ => self.date + (end - from),
                };
                if (1..=9999).contains(&d.year()) {
                    self.date = d
                }
            }
            _ => return Ok(Action::Ignore),
        }
        Ok(Action::Refresh {
            reset_selection: true,
        })
    }
}

fn due(db: &Connection, now: DateTime<Utc>) -> Result<usize> {
    let mut count = 0;
    for (Key(id, rev), event) in events(db)? {
        let Some(minutes) = event.alert else { continue };
        let date = now.with_timezone(event.start.offset()).date_naive();
        for day in [date, date + Days::new(1)] {
            let Some(start) = event.occurs(day) else {
                continue;
            };
            let alarm = start - TimeDelta::minutes(minutes);
            if now >= alarm && now < start + TimeDelta::minutes(1) {
                count += db.execute(
                    "UPDATE events SET last_alert=?1 WHERE id=?2 AND revision=?3
                     AND (last_alert IS NULL OR last_alert<?1)",
                    params![start.timestamp(), id, rev],
                )?;
            }
        }
    }
    Ok(count)
}

#[derive(Default)]
pub struct Reminders {
    last: Option<Instant>,
}
impl Reminders {
    pub fn poll(&mut self) -> Option<String> {
        if self
            .last
            .is_some_and(|t| t.elapsed() < Duration::from_secs(20))
        {
            return None;
        }
        self.last = Some(Instant::now());
        if !crate::addons::is_enabled("calendar") {
            return None;
        }
        let root: PathBuf = crate::addons::registry()
            .lock()
            .ok()?
            .allocated_data_roots()
            .into_iter()
            .find(|r| r.addon.as_str() == "calendar")?
            .path;
        if !root.join("local.sqlite3").is_file() {
            return None;
        }
        let count = crate::personal::open(&root, Calendar::SCHEMA)
            .and_then(|db| due(&db, Utc::now()))
            .ok()?;
        (count > 0).then(|| format!("{}: {count}", tr("Calendar reminder")))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn planner_keeps_its_keys_when_storage_is_unavailable() {
        crate::personal::tests::unavailable::<Calendar>(KeyCode::Left, KeyCode::Char(' '));
    }
    #[test]
    fn planner_unhandled_keys_pass_through_without_reload() {
        let temp = tempfile::tempdir().unwrap();
        crate::personal::tests::browse::<Calendar>(temp.path());
    }
    #[test]
    fn planner_accepts_altgr_field_separator() {
        let temp = tempfile::tempdir().unwrap();
        crate::personal::tests::separator::<Calendar>(temp.path());
    }
    #[test]
    fn planner_keyboard_cancel_restart_and_escape() -> Result<()> {
        crate::personal::exercise::<Calendar>("Example")
    }
    use super::*;
    #[test]
    fn fixed_offset_recurrence_and_reminder_survive_restart() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let open = || crate::personal::open(profile.path(), Calendar::SCHEMA);
        let c = Calendar::default();
        let db = open()?;
        let spec = "2026-01-31 00:10 +09:00 | Review | monthly | 30";
        c.save(&db, None, spec)?;
        drop(db);
        let db = open()?;
        let (key, e) = events(&db)?.remove(0);
        assert_eq!(e.draft(), spec);
        assert!(e.occurs("2026-02-28".parse()?).is_none());
        assert!(e.occurs("2026-03-31".parse()?).is_some());
        assert_eq!(due(&db, "2026-01-30T14:39:00Z".parse()?)?, 0);
        assert_eq!(due(&db, "2026-01-30T14:40:00Z".parse()?)?, 1);
        assert_eq!(due(&open()?, "2026-01-30T14:41:00Z".parse()?)?, 0);
        assert_eq!(due(&db, "2026-03-30T14:40:00Z".parse()?)?, 1);
        c.save(&db, Some(key), "2026-03-31 01:10 -05:00 | Updated | weekly")?;
        assert!(c.delete(&db, key).is_err());
        let (key, event) = events(&open()?)?.remove(0);
        assert!(event.occurs("2026-04-07".parse()?).is_some());
        assert!(event.occurs("2026-04-08".parse()?).is_none());
        c.delete(&db, key)?;
        assert!(events(&open()?)?.is_empty());
        Ok(())
    }

    #[test]
    fn reminder_is_not_reissued_after_renaming_the_series() -> Result<()> {
        let home = tempfile::tempdir()?;
        let db = crate::personal::open(home.path(), Calendar::SCHEMA)?;
        let calendar = Calendar::default();
        let draft = "2026-12-01 12:00 +00:00 | Meeting | daily | 15";
        calendar.save(&db, None, draft)?;
        let now = "2026-12-01T11:50:00Z".parse()?;
        assert_eq!(due(&db, now)?, 1);
        let key = events(&db)?[0].0;
        calendar.save(&db, Some(key), &draft.replace("Meeting", "Team meeting"))?;
        assert_eq!(due(&db, now)?, 0);
        assert_eq!(due(&db, now + TimeDelta::days(1))?, 1);
        Ok(())
    }

    #[test]
    fn unreadable_todo_does_not_hide_calendar_events() -> Result<()> {
        let home = tempfile::tempdir()?;
        let db = crate::personal::open(home.path(), Calendar::SCHEMA)?;
        let calendar = Calendar {
            date: "2026-01-01".parse()?,
            view: 2,
        };
        calendar.save(&db, None, "2026-01-01 10:30 | Check")?;
        let path = home.path().join("bad.sqlite");
        std::fs::write(&path, "unreadable")?;
        let rows = calendar.agenda(&db, Some(&path))?;
        assert!(rows.iter().any(|r| r.label.contains("Check")));
        assert!(rows.iter().any(|r| r.key.is_none()));
        Ok(())
    }

    #[test]
    fn calendar_ranges_and_read_only_due_tasks() -> Result<()> {
        let home = tempfile::tempdir()?;
        let db = crate::personal::open(home.path(), Calendar::SCHEMA)?;
        let mut c = Calendar {
            date: "2024-02-29".parse()?,
            view: 0,
        };
        for days in [29, 7, 1, 30] {
            let (a, b) = c.period();
            assert_eq!((b - a).num_days(), days);
            c.view += 1;
        }
        c.view = 2;
        c.save(&db, None, "2024-02-29 09:00 | Review | daily")?;
        assert_eq!(c.agenda(&db, None)?.len(), 1);
        let file = home.path().join("test.sqlite");
        Connection::open(&file)?.execute_batch(
            "CREATE TABLE tasks(id,title,priority,due,done);
            INSERT INTO tasks VALUES(1,'Pay',1,'2024-02-29',0),(2,'Old',1,'2024-02-29',1);",
        )?;
        let rows = c.agenda(&db, Some(&file))?;
        assert_eq!(rows.len(), 2);
        assert!(rows[0].key.is_none() && rows[0].label.contains("Pay"));
        for bad in [
            "bad",
            "2026-02-29 15:00 | Impossible",
            "2026-03-10 09:00 | a | unknown",
            "2026-03-10 09:00 | a | daily | -1",
        ] {
            assert!(c.save(&db, None, bad).is_err());
        }
        Ok(())
    }
}
