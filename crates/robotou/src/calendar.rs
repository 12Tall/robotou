//! Each stored row is a series, not one row per occurrence.
pub(crate) mod destination;
mod recurrence;
use chrono_tz::Tz;
use recurrence::{Limit, Pattern, Rule};
mod sync;
use crate::personal::{changed, Action, Board, Draft, Field, Key, Row, Schedule};
use anyhow::{ensure, Context, Result};
use chrono::{
    DateTime, Datelike, Days, FixedOffset, Local, Months, NaiveDate, NaiveDateTime, TimeDelta,
    TimeZone, Utc,
};
use ratatui::{crossterm::event::KeyCode, style::Color};
use robotou_core::i18n::tr;
use rusqlite::{params, Connection, OpenFlags};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
#[cfg(test)]
pub(crate) use sync::bind as bind_test_calendar;
pub(crate) use sync::{outlook_sync, scheduled, todo_summary, SyncPanel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outlook {
    Client,
    Sync,
    Diagnose,
}

const VIEWS: [&str; 4] = ["Month view", "Week view", "Day view", "Agenda view"];
const FORMAT: &str = "Start | Title | Repeat | Alert (min) | End | Category";
pub(crate) const CATEGORIES: &[(&str, &str, Color)] = &[
    ("work", "Work", Color::Blue),
    ("personal", "Personal", Color::Green),
    ("family", "Family", Color::Magenta),
    ("travel", "Travel", Color::Yellow),
    ("health", "Health", Color::Red),
];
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

#[derive(PartialEq)]
struct Event {
    start: DateTime<FixedOffset>,
    duration: TimeDelta,
    all_day: bool,
    category: Option<&'static (&'static str, &'static str, Color)>,
    title: String,
    repeat: Rule,
    zone: Option<Tz>,
    alert: Option<i64>,
}
/// The workspace agent can reschedule individual items. Preserve reminders,
/// duration and categories, and leave recurrence changes to the series editor.
pub(crate) fn agent_event(
    previous: Option<&str>,
    title: &str,
    start: &str,
    end: &str,
) -> Result<String> {
    ensure!(
        ![title, start, end].iter().any(|s| s.contains('|')),
        "{}",
        tr(FORMAT)
    );
    let mut event = Event::parse(&format!("{start} | {title} | once | | {end}"))?;
    if let Some(previous) = previous {
        let old = Event::parse(previous)?;
        ensure!(
            old.repeat.once(),
            "{}",
            tr("Edit recurring events in Calendar.")
        );
        if end.is_empty() && old.all_day == event.all_day {
            event.duration = old.duration;
        }
        event.category = old.category;
        event.alert = old.alert;
    }
    let text = event.format(true);
    Event::parse(&text)?;
    Ok(text)
}

impl Event {
    fn parse(text: &str) -> Result<Self> {
        let mut fields = text.split('|').map(str::trim);
        let raw = fields.next().unwrap_or_default();
        // Date-only starts use midnight as a civil coordinate. Never convert
        // this placeholder across time zones; only alarms need a real instant.
        let day = raw.parse::<NaiveDate>().ok();
        let mut zone = None;
        let start = if let Some(day) = day {
            day.and_time(chrono::NaiveTime::MIN)
                .and_utc()
                .fixed_offset()
        } else if let Ok(t) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M") {
            Local
                .from_local_datetime(&t)
                .single()
                .context("Ambiguous or invalid local time")?
                .fixed_offset()
        } else if let Some((wall, name)) = raw.rsplit_once(' ').filter(|(_, s)| s.contains('/')) {
            let tz: Tz = name.parse().context(tr(FORMAT))?;
            let wall = NaiveDateTime::parse_from_str(wall, "%Y-%m-%d %H:%M")?;
            zone = Some(tz);
            named_time(tz, wall).context(tr(FORMAT))?
        } else {
            DateTime::parse_from_str(raw, "%Y-%m-%d %H:%M %:z")?
        };
        ensure!((1..=9999).contains(&start.year()), "{}", tr(FORMAT));
        let title = fields.next().unwrap_or_default();
        let repeat = fields.next().filter(|s| !s.is_empty()).unwrap_or("once");
        let alert = fields
            .next()
            .filter(|s| !s.is_empty())
            .map(str::parse::<i64>)
            .transpose()?;
        let duration = match fields.next().filter(|s| !s.is_empty()) {
            None if day.is_some() => TimeDelta::days(1),
            Some(raw) if day.is_some() => {
                let through: NaiveDate = raw.parse()?;
                ensure!((1..=9999).contains(&through.year()), "{}", tr(FORMAT));
                (through - start.date_naive()) + TimeDelta::days(1)
            }
            None => TimeDelta::hours(1),
            Some(raw) => {
                let end = if let Ok(t) = chrono::NaiveTime::parse_from_str(raw, "%H:%M") {
                    start.date_naive().and_time(t)
                } else {
                    NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M")?
                };
                ensure!(
                    (1..=9999).contains(&end.year())
                        || end == start.naive_local() + TimeDelta::hours(1),
                    "{}",
                    tr(FORMAT)
                );
                end - start.naive_local()
            }
        };
        let category = fields
            .next()
            .filter(|s| !s.is_empty())
            .map(|s| {
                CATEGORIES
                    .iter()
                    .find(|(id, _, _)| *id == s)
                    .context(tr(FORMAT))
            })
            .transpose()?;
        // Disallow overlapping instances.
        let repeat = Rule::parse(repeat, start.date_naive()).context(tr(FORMAT))?;
        if let Some(zone) = zone {
            let end = named_time(zone, start.naive_local() + duration).context(tr(FORMAT))?;
            ensure!(end > start, "{}", tr(FORMAT));
        }
        ensure!(
            duration > TimeDelta::zero()
                && duration <= repeat.max_duration()
                && !title.is_empty()
                && !text.chars().any(char::is_control)
                && fields.next().is_none()
                && alert.is_none_or(|n| (0..1440).contains(&n)),
            "{}",
            tr(FORMAT)
        );
        Ok(Self {
            start,
            duration,
            all_day: day.is_some(),
            category,
            title: title.to_owned(),
            repeat,
            zone,
            alert,
        })
    }
    // Keep the existing four-field encoding for a one-hour event. Editing
    // exposes the end even when the stored row predates this field.
    fn draft(&self) -> String {
        self.format(false)
    }
    fn format(&self, editing: bool) -> String {
        let mut draft = format!(
            "{} | {} | {} | {}",
            if self.all_day {
                self.start.format("%Y-%m-%d").to_string()
            } else if let Some(zone) = self.zone {
                format!("{} {zone}", self.start.format("%Y-%m-%d %H:%M"))
            } else {
                self.start.format("%Y-%m-%d %H:%M %:z").to_string()
            },
            self.title,
            self.repeat,
            self.alert.map(|n| n.to_string()).unwrap_or_default()
        );
        if self.all_day {
            let through = self.start.date_naive() + (self.duration - TimeDelta::days(1));
            draft.push_str(&format!(" | {through}"));
        } else if editing || self.duration != TimeDelta::hours(1) || self.category.is_some() {
            let end = self.start + self.duration;
            let pattern = if end.date_naive() == self.start.date_naive() {
                "%H:%M"
            } else {
                "%Y-%m-%d %H:%M"
            };
            draft.push_str(" | ");
            draft.push_str(&end.format(pattern).to_string());
        }
        if let Some((id, _, _)) = self.category {
            draft.push_str(&format!(" | {id}"));
        }
        draft
    }
    fn occurs(&self, date: NaiveDate) -> Option<DateTime<FixedOffset>> {
        if !self.repeat.includes(self.start.date_naive(), date) {
            return None;
        }
        let wall = date.and_time(self.start.time());
        if let Some(zone) = self.zone {
            let start = named_time(zone, wall)?;
            self.finish(start)?;
            Some(start)
        } else {
            self.start.offset().from_local_datetime(&wall).single()
        }
    }

    // Repeats retain both wall-clock boundaries, not the elapsed seconds of
    // their first occurrence. Never guess a side of a fold or normalize a gap.
    fn finish(&self, start: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
        match self.zone {
            Some(zone) => {
                named_time(zone, start.naive_local() + self.duration).filter(|end| *end > start)
            }
            None => Some(start + self.duration),
        }
    }
}

fn named_time(zone: Tz, wall: NaiveDateTime) -> Option<DateTime<FixedOffset>> {
    // The bundled transition table does not project seasonal rules forever.
    if !(1970..=2099).contains(&wall.year()) {
        return None;
    }
    let time = zone.from_local_datetime(&wall).single()?.fixed_offset();
    (time.offset().local_minus_utc() % 60 == 0).then_some(time)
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
    // Older projections without revisions and tags remain strictly read-only.
    let writable = {
        let schema = tasks.prepare("SELECT * FROM tasks LIMIT 0")?;
        schema.column_index("revision").is_ok() && schema.column_index("tags").is_ok()
    };
    let timed = writable
        && tasks.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='task_timing')",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    let mut q = tasks.prepare(if timed {
        "SELECT due,title,id,revision,priority,tags,s.clock,s.rule FROM tasks
         LEFT JOIN task_timing s ON s.task_id=id WHERE done=0 AND due>=? AND due<?
         ORDER BY s.clock IS NULL,s.clock,priority,id"
    } else if writable {
        "SELECT due,title,id,revision,priority,tags FROM tasks WHERE done=0 AND due>=? AND due<? ORDER BY priority,id"
    } else {
        "SELECT due,title FROM tasks WHERE done=0 AND due>=? AND due<? ORDER BY priority,id"
    })?;
    let mut rows = q.query([from.to_string(), end.to_string()])?;
    while let Some(r) = rows.next()? {
        let day: NaiveDate = r.get::<_, String>(0)?.parse()?;
        let title: String = r.get(1)?;
        let (task, draft) = if writable {
            let priority: i64 = r.get(4)?;
            let tags: String = r.get(5)?;
            (
                Some(Key(r.get(2)?, r.get(3)?)),
                format!("{title} | {day} | {priority} | {tags}"),
            )
        } else {
            (None, String::new())
        };
        let prefix = if timed {
            r.get::<_, Option<String>>(6)?
                .map_or_else(String::new, |t| format!("{t} "))
        } else {
            String::new()
        };
        let repeat = if timed && r.get::<_, Option<String>>(7)?.is_some_and(|s| s != "once") {
            " ↻"
        } else {
            ""
        };
        lines.push((
            day,
            i64::MIN,
            Row {
                task: None,
                key: None,
                date: Some(day),
                schedule: Some(Schedule::Due(task)),
                label: format!("{}  □  {prefix}{title}{repeat}", day.format("%m-%d")),
                draft,
            },
        ))
    }
    Ok(lines)
}

impl Calendar {
    #[cfg(feature = "desktop")]
    pub(crate) fn day(date: NaiveDate) -> Self {
        Self { date, view: 2 }
    }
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
    // Both views must agree on recurrence, time zones and exclusive end dates.
    fn occurrences(
        &self,
        db: &Connection,
        mut visit: impl FnMut(Key, &Event, i64, NaiveDateTime, NaiveDateTime, NaiveDateTime),
    ) -> Result<()> {
        let (from, end) = self.period();
        for (key, event) in events(db)? {
            // Include ongoing events and both sides of the date line. A
            // one-off event requires only one probe regardless of its length.
            let (begin, until) = if event.repeat.once() {
                let day = (event.start.date_naive() - from).num_days();
                (day, day + 1)
            } else {
                (-2 - event.duration.num_days(), (end - from).num_days() + 2)
            };
            for n in begin..until {
                let Some(time) = event.occurs(from + TimeDelta::days(n)) else {
                    continue;
                };
                let Some(finish) = event.finish(time) else {
                    continue;
                };
                let wall = |t: DateTime<FixedOffset>| {
                    if event.all_day {
                        t.naive_local()
                    } else {
                        t.with_timezone(&Local).naive_local()
                    }
                };
                let start = wall(time);
                let last = wall(finish - TimeDelta::seconds(1));
                let day = start.date().max(from);
                if day >= end || last.date() < from {
                    continue;
                }
                visit(key, &event, time.timestamp(), start, last, wall(finish));
            }
        }
        Ok(())
    }
    fn agenda(&self, db: &Connection, tasks: Option<&Path>) -> Result<Vec<Row>> {
        let (from, end) = self.period();
        let mut lines = Vec::new();
        self.occurrences(db, |key, event, timestamp, start, last, finish| {
            let day = start.date().max(from);
            let range = if event.all_day {
                let mut s = start.format("%m-%d").to_string();
                if start.date() != last.date() {
                    s.push_str(&format!("–{}", last.format("%m-%d")));
                }
                format!("{s} {}", tr("All day"))
            } else {
                let end = finish;
                let format = if start.date() == end.date() {
                    "%H:%M"
                } else {
                    "%Y-%m-%d %H:%M"
                };
                format!("{}–{}", start.format("%m-%d %H:%M"), end.format(format))
            };
            let category = event
                .category
                .map_or_else(String::new, |(_, name, _)| format!("[{}] ", tr(name)));
            let repeat = if event.repeat.once() { "" } else { " ↻" };
            let alarm = if event.alert.is_some() { " •" } else { "" };
            // Grid views need a real, editable row on every covered date.
            // The agenda still lists a single row per occurrence.
            let through = if self.view < 2 {
                last.date().min(end - Days::new(1))
            } else {
                day
            };
            for date in day.iter_days().take_while(|d| *d <= through) {
                lines.push((
                    date,
                    if event.all_day {
                        i64::MIN + 1
                    } else {
                        timestamp
                    },
                    Row {
                        task: None,
                        key: Some(key),
                        date: Some(date),
                        // The end is exclusive, including for an event ending at midnight.
                        schedule: Some(Schedule::Event {
                            start,
                            last,
                            all_day: event.all_day,
                            recurring: !event.repeat.once(),
                            color: event.category.map(|c| c.2),
                        }),
                        label: format!("{range}  {category}{}{repeat}{alarm}", event.title),
                        draft: event.format(true),
                    },
                ));
            }
        })?;
        if let Some(path) = tasks.filter(|path| path.is_file()) {
            match due_tasks(path, from, end) {
                Ok(tasks) => lines.extend(tasks),
                Err(_) => lines.push((
                    from,
                    i64::MIN,
                    Row {
                        task: None,
                        key: None,
                        date: None,
                        schedule: None,
                        label: tr("Todo unavailable; press F5 to retry").to_string(),
                        draft: String::new(),
                    },
                )),
            }
        }
        if self.view != 3 {
            for n in 0..(end - from).num_days() {
                let day = from + TimeDelta::days(n);
                if !lines.iter().any(|(_, _, row)| row.date == Some(day)) {
                    lines.push((
                        day,
                        0,
                        Row {
                            task: None,
                            key: None,
                            date: Some(day),
                            schedule: None,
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

#[cfg(feature = "desktop")]
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Month {
    pub marked: [bool; 31],
    pub today: Vec<(String, String)>,
}

#[cfg(feature = "desktop")]
pub(crate) fn desktop_month(path: &Path, date: NaiveDate) -> Result<Month> {
    let mut month = Month::default();
    if !path.try_exists()? {
        return Ok(month);
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_millis(50))?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    let calendar = Calendar { date, view: 0 };
    let (from, end) = calendar.period();
    let mut today = Vec::new();
    calendar.occurrences(&db, |_, event, timestamp, start, last, _| {
        let first_day = start.date().max(from).day0() as usize;
        let last_day = last.date().min(end - Days::new(1)).day0() as usize;
        month.marked[first_day..=last_day].fill(true);
        if (start.date()..=last.date()).contains(&date) {
            let clock = if event.all_day {
                tr("All day").to_owned()
            } else if start.date() < date {
                tr("Ongoing").to_owned()
            } else {
                start.format("%H:%M").to_string()
            };
            today.push(((!event.all_day, timestamp), (clock, event.title.clone())));
        }
    })?;
    today.sort_by_key(|r| r.0);
    month.today = today.into_iter().map(|r| r.1).collect();
    Ok(month)
}

pub(crate) fn data_root(id: &str) -> Option<PathBuf> {
    if !crate::addons::is_enabled(id) {
        return None;
    }
    crate::addons::registry()
        .lock()
        .ok()?
        .allocated_data_roots()
        .into_iter()
        .find(|r| r.addon.as_str() == id)
        .map(|r| r.path)
}

pub(crate) fn linked_event_label(spec: &str) -> Result<String> {
    let event = Event::parse(spec)?;
    Ok(format!("{}  {}", event.local_date(), event.title))
}
impl Event {
    fn local_date(&self) -> NaiveDate {
        if self.all_day {
            self.start.date_naive()
        } else {
            self.start.with_timezone(&Local).date_naive()
        }
    }
}

impl Board for Calendar {
    fn reveal_link(&mut self, db: &Connection, source: i64, id: i64) -> Result<()> {
        let spec:String=db.query_row("SELECT e.spec FROM events e JOIN memo_sources s ON s.item=e.id WHERE s.memo=? AND e.id=?",[source,id],|r|r.get(0))?;
        self.date = Event::parse(&spec)?.local_date();
        self.view = 2;
        Ok(())
    }
    const ID: &'static str = "calendar";
    const TITLE: &'static str = "Calendar";
    const ICON: &'static str = "▦";
    const OPEN: &'static str = "Calendar: local events";
    const COMMAND: &'static str = "calendar.open";
    const NEW: &'static str = "calendar.new";
    const NEW_TITLE: &'static str = "New calendar event";
    const NEW_SLASH: &'static str = "calendar new";
    const TABS: &'static [&'static str] = &["1 Month", "2 Week", "3 Day", "4 Agenda"];
    const CONTROLS: &'static [(KeyCode, &'static str)] = &[
        (KeyCode::Char('g'), "Go to date"),
        (KeyCode::Left, "←"),
        (KeyCode::Char('t'), "Today"),
        (KeyCode::Right, "→"),
        (KeyCode::Char('a'), "All day"),
    ];
    const FIELDS: &'static [Field] = &[
        Field::Start,
        Field::Title,
        Field::Repeat,
        Field::Alert,
        Field::End,
        Field::Category,
    ];
    const SCHEMA: &'static str = "CREATE TABLE IF NOT EXISTS events(
        id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL DEFAULT 1,
        spec TEXT NOT NULL,last_alert INTEGER);
        CREATE TABLE IF NOT EXISTS memo_sources(item INTEGER PRIMARY KEY,memo INTEGER NOT NULL);
        CREATE TRIGGER IF NOT EXISTS clear_memo_source AFTER DELETE ON events
        BEGIN DELETE FROM memo_sources WHERE item=OLD.id; END;";
    fn view(&self) -> usize {
        self.view
    }
    fn task_anchor(&self) -> Option<NaiveDate> {
        Some(self.date)
    }
    fn grid_date(&self) -> Option<NaiveDate> {
        (self.view < 2).then_some(self.date)
    }
    fn focus_date(&mut self, date: NaiveDate) {
        self.date = date;
    }
    fn header(&self) -> String {
        let (from, end) = self.period();
        if self.view == 0 {
            return format!("{}  {}", from.format("%Y-%m"), tr(VIEWS[0]));
        }
        if self.view == 2 {
            return format!("{from}  {}", tr(VIEWS[2]));
        }
        format!(
            "{}  {} — {}",
            tr(VIEWS[self.view]),
            from,
            end - Days::new(1)
        )
    }
    fn all_day(&self, date: Option<NaiveDate>) -> Option<String> {
        Some(format!("{} | ", date.unwrap_or(self.date)))
    }
    fn initial(&self, date: Option<NaiveDate>, hour: Option<u32>) -> Draft {
        Draft::new(format!(
            "{} {:02}:00 | ",
            date.unwrap_or(self.date),
            hour.unwrap_or(9)
        ))
    }
    fn rows(&self, db: &Connection, root: &Path) -> Result<Vec<Row>> {
        let tasks = if crate::addons::is_enabled("todo") {
            root.parent().map(|base| base.join("todo/local.sqlite3"))
        } else {
            None
        };
        self.agenda(db, tasks.as_deref())
    }
    fn validate_new(text: &str) -> Result<()> {
        Event::parse(text).map(drop)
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
            KeyCode::Char('g') => return Ok(Action::Jump(self.date)),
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
        let date = if event.all_day {
            now.with_timezone(&Local).date_naive()
        } else if let Some(zone) = event.zone {
            now.with_timezone(&zone).date_naive()
        } else {
            now.with_timezone(event.start.offset()).date_naive()
        };
        // A 1439-minute lead can cross two midnights on a short DST day.
        for day in [date, date + Days::new(1), date + Days::new(2)] {
            let Some(start) = event.occurs(day) else {
                continue;
            };
            let start = if event.all_day {
                let Some(local) = Local.from_local_datetime(&start.naive_local()).earliest() else {
                    continue;
                };
                local.fixed_offset()
            } else {
                start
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
    pub fn poll(&mut self) -> Option<(&'static str, String)> {
        if self
            .last
            .is_some_and(|t| t.elapsed() < Duration::from_secs(20))
        {
            return None;
        }
        self.last = Some(Instant::now());
        let now = Utc::now();
        Self::collect(
            now,
            data_root(Calendar::ID),
            data_root(crate::todo::Tasks::ID),
        )
    }

    fn collect(
        now: DateTime<Utc>,
        calendar: Option<PathBuf>,
        tasks: Option<PathBuf>,
    ) -> Option<(&'static str, String)> {
        // Each add-on can run alone. A missing or locked store must not mask
        // the other's alerts. Do not put private titles into global notices.
        let mut messages = Vec::new();
        let mut module = "Calendar";
        if let Some(root) = calendar.filter(|p| p.join("local.sqlite3").is_file()) {
            if let Ok(n) =
                crate::personal::open(&root, Calendar::SCHEMA).and_then(|db| due(&db, now))
            {
                if n > 0 {
                    messages.push(format!("{}: {n}", tr("Calendar reminder")));
                }
            }
        }
        if let Some(root) = tasks.filter(|p| p.join("local.sqlite3").is_file()) {
            if let Ok(n) = crate::personal::open(&root, crate::todo::Tasks::SCHEMA)
                .and_then(|db| crate::todo::timing::due(&db, now))
            {
                if n > 0 {
                    module = if messages.is_empty() {
                        "Todo"
                    } else {
                        "Reminders"
                    };
                    messages.push(format!("{}: {n}", tr("Task reminders · Todo → 7")));
                }
            }
        }
        (!messages.is_empty()).then(|| (module, messages.join(" · ")))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn planner_keeps_its_keys_when_storage_is_unavailable() {
        crate::personal::tests::unavailable::<Calendar>(KeyCode::Left, KeyCode::Char('D'));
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
    #[cfg(feature = "desktop")]
    #[test]
    fn desktop_uses_local_calendar_days_and_does_not_create_or_edit_events() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("local.sqlite3");
        let date = "2028-02-29".parse()?;
        assert_eq!(desktop_month(&path, date)?, Month::default());
        assert!(!path.exists());
        let db = crate::personal::open(dir.path(), Calendar::SCHEMA)?;
        for spec in [
            "2028-02-28 22:00 | Midnight | once | | 2028-02-29 00:00",
            "2028-02-29 18:00 | 晚餐 | once | 10",
            "2028-02-29 | Holiday | once | | 2028-03-01",
            "2028-02-08 10:00 | Weekly | weekly",
            "2028-02-28 23:30 | Late",
        ] {
            db.execute("INSERT INTO events(spec) VALUES(?)", [spec])?;
        }
        let m = desktop_month(&path, date)?;
        let marked: Vec<_> = m
            .marked
            .iter()
            .enumerate()
            .filter_map(|(i, &on)| on.then_some(i + 1))
            .collect();
        assert_eq!(marked, [8, 15, 22, 28, 29]);
        assert_eq!(
            m.today
                .iter()
                .map(|(time, title)| (time.as_str(), title.as_str()))
                .collect::<Vec<_>>(),
            [
                (tr("All day"), "Holiday"),
                (tr("Ongoing"), "Late"),
                ("10:00", "Weekly"),
                ("18:00", "晚餐")
            ]
        );
        let march = desktop_month(&path, date.succ_opt().unwrap())?;
        assert!(march.marked[0] && !march.marked[1]);
        assert_eq!(march.today.len(), 1);
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM events WHERE revision=1 AND last_alert IS NULL",
                [],
                |r| r.get::<_, i32>(0)
            )?,
            5
        );
        Ok(())
    }
    #[test]
    fn legacy_end_is_editable_without_rewriting_storage_or_rearming_alerts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let open = || crate::personal::open(home.path(), Calendar::SCHEMA);
        let db = open()?;
        let old = "2026-12-31 23:30 +00:00 | Night | once | 10";
        db.execute("INSERT INTO events(spec) VALUES(?)", [old])?;
        let when: DateTime<Utc> = "2026-12-31T23:25:00Z".parse()?;
        assert_eq!(due(&db, when)?, 1);
        let cal = Calendar {
            date: when.with_timezone(&Local).date_naive(),
            view: 3,
        };
        let first = cal.agenda(&db, None)?.remove(0);
        assert_eq!(first.draft, format!("{old} | 2027-01-01 00:30"));
        assert_eq!(events(&db)?[0].1.draft(), old);
        let changed = format!("{old} | 2027-01-01 01:45");
        cal.save(&db, first.key, &changed)?;
        assert_eq!(due(&db, when)?, 0);
        drop(db);
        let db = open()?;
        assert_eq!(events(&db)?[0].1.draft(), changed);
        assert!(cal.save(&db, first.key, old).is_err());
        Ok(())
    }

    #[test]
    fn end_time_range_and_exclusive_midnight_survive_local_edit() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(Calendar::SCHEMA)?;
        let mut c = Calendar {
            date: "2027-03-03".parse()?,
            view: 2,
        };
        c.save(&db, None, "2027-03-03 09:30 | Demo | weekly | | 10:15")?;
        let row = c.agenda(&db, None)?.remove(0);
        assert!(row.label.contains("09:30–10:15"));
        assert!(row.draft.ends_with(" | 10:15"));
        c.date += TimeDelta::days(7);
        assert!(c.agenda(&db, None)?[0].label.contains("09:30–10:15"));
        for bad in [
            "09:30",
            "08:00",
            "24:15",
            "2027-02-29 10:15",
            "11:15 | extra",
        ] {
            assert!(c
                .save(
                    &db,
                    row.key,
                    &format!("2027-03-03 09:30 | Demo | once | | {bad}")
                )
                .is_err());
        }
        c.save(
            &db,
            row.key,
            "2027-03-03 23:00 | Demo | once | | 2027-03-05 00:00",
        )?;
        c.date = "2027-03-04".parse()?;
        assert!(c.agenda(&db, None)?[0].label.contains("Demo"));
        c.date += TimeDelta::days(1);
        assert!(c.agenda(&db, None)?[0].key.is_none());
        Ok(())
    }

    #[test]
    fn all_day_ranges_are_civil_dates_and_yearly_skips_missing_days() -> Result<()> {
        let mut c = Calendar {
            date: "2028-02-29".parse()?,
            view: 2,
        };
        let db = Connection::open_in_memory()?;
        db.execute_batch(Calendar::SCHEMA)?;
        let spec = "2028-02-29 | Holiday | yearly | 0 | 2028-03-01 | travel";
        c.save(&db, None, spec)?;
        let row = c.agenda(&db, None)?.remove(0);
        assert_eq!(row.draft, spec);
        assert!(row.label.contains("Holiday") && !row.label.contains("00:00"));
        assert!(
            matches!(row.schedule,Some(Schedule::Event{start,last,..}) if start.date()==c.date && last.date()==c.date.succ_opt().unwrap())
        );
        let midnight = Local
            .from_local_datetime(&c.date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .to_utc();
        assert_eq!(due(&db, midnight)?, 1);
        assert_eq!(due(&db, midnight)?, 0);
        for (day, expected) in [
            ("2028-03-01", true),
            ("2028-03-02", false),
            ("2029-02-28", false),
            ("2029-03-01", false),
            ("2032-02-29", true),
        ] {
            c.date = day.parse()?;
            assert_eq!(c.agenda(&db, None)?[0].key.is_some(), expected, "{day}");
        }
        for bad in [
            "2028-02-29 | Trip | daily | | 2028-03-01",
            "2028-02-29 | Trip | once | | 2028-02-28",
            "2028-02-29 | Trip | once | | 14:30",
        ] {
            assert!(c.save(&db, None, bad).is_err());
        }
        Ok(())
    }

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
    fn task_poll_without_calendar_is_private_and_delivers_once() -> Result<()> {
        use crate::todo::Tasks;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("todo");
        let db = crate::personal::open(&root, Tasks::SCHEMA)?;
        Tasks::default().save(&db, None, "hidden personal text")?;
        db.execute("INSERT INTO task_timing(task_id,snooze) VALUES(1,1)", [])?;
        let now = Utc::now();
        assert!(Reminders::collect(now, None, None).is_none());
        let (module, notice) = Reminders::collect(now, None, Some(root.clone())).unwrap();
        assert_eq!(module, "Todo");
        assert!(notice.contains('7') && !notice.contains("hidden personal text"));
        assert!(Reminders::collect(now, None, Some(root)).is_none());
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
    fn real_todo_calendar_consent_reload_and_completion() -> Result<()> {
        use crate::todo::Tasks;
        let tmp = tempfile::tempdir()?;
        let profile = tmp.path();
        let root = profile.join("calendar");
        let todo = profile.join("todo");
        let db = crate::personal::open(&root, Calendar::SCHEMA)?;
        let tasks = crate::personal::open(&todo, Tasks::SCHEMA)?;
        let mut board = Tasks::default();
        let view = Calendar {
            date: "2026-12-01".parse()?,
            view: 2,
        };
        let toggle =
            |on| crate::addons::set_runtime_enabled("todo", on).map_err(anyhow::Error::msg);
        board.save(&tasks, None, "Deadline | 2026-12-01 | 1 | tag")?;
        board.save(&tasks, None, "Other | 2026-12-02")?;
        view.save(&db, None, "2026-12-01 14:00 | Appointment")?;
        toggle(false)?;
        assert_eq!(view.rows(&db, &root)?.len(), 1);
        toggle(true)?;
        let rows = view.rows(&db, &root)?;
        assert_eq!(rows.len(), 2);
        assert!(rows[0].key.is_none() && rows[0].label.contains("Deadline"));
        assert!(rows[1].key.is_some() && rows[1].label.contains("Appointment"));
        let key = board.rows(&tasks, &todo)?[0].key;
        board.action(KeyCode::Char('D'), key.map(|k| (&tasks, k)))?;
        drop(tasks);
        assert_eq!(view.rows(&db, &root)?.len(), 1);
        let tasks = crate::personal::open(&todo, Tasks::SCHEMA)?;
        board.action(KeyCode::Char('4'), None)?;
        let key = board.rows(&tasks, &todo)?[0].key;
        board.action(KeyCode::Char('D'), key.map(|k| (&tasks, k)))?;
        assert_eq!(view.rows(&db, &root)?.len(), 2);
        toggle(false)?;
        assert_eq!(view.rows(&db, &root)?.len(), 1);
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
