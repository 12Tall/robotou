//! Personal tasks, not the source-comment TODO scanner.
mod details;
pub(crate) mod timing;
use crate::personal::{changed, Action, Board, Draft, Field, Form, Key, Row};
use anyhow::{ensure, Context, Result};
use chrono::{Datelike, Local, NaiveDate};
use ratatui::crossterm::event::KeyCode;
use robotou_core::i18n::tr;
use rusqlite::{params, Connection};
use std::path::Path;

#[derive(Default)]
pub struct Tasks {
    view: usize,
    priority_first: bool,
    grouped: bool,
    filter: String,
}

const VIEWS: [&str; 7] = [
    "Open tasks",
    "Due today",
    "Overdue tasks",
    "Completed tasks",
    "Due tomorrow",
    "Due this week",
    "Task reminders",
];
const FORMAT: &str = "Title | YYYY-MM-DD | 1-3 | tags · Enter / Esc";

struct TaskFields<'a> {
    title: &'a str,
    due: Option<String>,
    p: i64,
    tags: &'a str,
}

impl<'a> TaskFields<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        let mut parts = text.split('|').map(str::trim);
        let title = parts.next().unwrap_or_default();
        let due = parts
            .next()
            .filter(|s| !s.is_empty())
            .map(str::parse::<NaiveDate>)
            .transpose()?;
        // SQLite compares ISO dates as text; keep the year fixed-width.
        ensure!(
            due.is_none_or(|d| (1..=9999).contains(&d.year())),
            "{}",
            tr(FORMAT)
        );
        let due = due.map(|d| d.to_string());
        let p = parts
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("2")
            .parse::<i64>()?;
        let tags = parts.next().unwrap_or_default();
        ensure!(
            !title.is_empty()
                && parts.next().is_none()
                && (1..=3).contains(&p)
                && !text.chars().any(char::is_control),
            "{}",
            tr(FORMAT)
        );
        Ok(Self {
            title,
            due,
            p,
            tags,
        })
    }
}

impl Tasks {
    fn list(&self, db: &Connection, today: NaiveDate) -> Result<Vec<Row>> {
        self.list_at(db, today, Local::now().time())
    }

    fn list_at(
        &self,
        db: &Connection,
        today: NaiveDate,
        time: chrono::NaiveTime,
    ) -> Result<Vec<Row>> {
        let monday = today - chrono::Days::new(today.weekday().num_days_from_monday().into());
        let mut query = db.prepare(
            "WITH visible AS (
                SELECT t.*, COALESCE(pi.list_name,i.list_name,'') AS list_name,
                    COALESCE(i.note,'') AS note, i.parent_id, p.title AS parent_title,
                    s.clock,s.rule,s.lead,s.snooze,s.notified,a.at_utc,
                    (t.due<?2 OR (t.due=?2 AND s.clock<?8)) AS late
                FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id
                LEFT JOIN task_timing s ON s.task_id=t.id
                LEFT JOIN task_alarm a ON a.task_id=t.id
                LEFT JOIN tasks p ON p.id=i.parent_id LEFT JOIN task_info pi ON pi.task_id=p.id
                WHERE t.done=(?1=3) AND CASE ?1
                    WHEN 1 THEN t.due=?2 WHEN 2 THEN late WHEN 4 THEN t.due=?3
                    WHEN 5 THEN t.due BETWEEN ?4 AND ?5
                    WHEN 6 THEN s.notified=1 OR s.snooze IS NOT NULL ELSE 1 END
            )
            SELECT id,revision,title,due,priority,tags,done,list_name,note,parent_title,
                (SELECT COUNT(*) FROM task_info WHERE parent_id=visible.id),
                clock, rule, lead, snooze, COALESCE(late,0),COALESCE(notified,0),at_utc
            FROM visible
            ORDER BY CASE WHEN ?7 THEN list_name END COLLATE NOCASE,
                CASE WHEN ?7 THEN COALESCE(parent_id,id) END,
                CASE WHEN ?7 THEN parent_id IS NOT NULL END,
                CASE WHEN ?6 THEN priority END, due IS NULL, due, clock IS NULL, clock, priority, id",
        )?;
        let today_iso = today.to_string();
        let dates = params![
            self.view as i64,
            today_iso,
            (today + chrono::Days::new(1)).to_string(),
            monday.to_string(),
            (monday + chrono::Days::new(6)).to_string(),
            self.priority_first,
            self.grouped,
            time.format("%H:%M").to_string(),
        ];
        let filter = self.filter.to_lowercase();
        let rows = query.query_map(dates, |r| {
            let title: String = r.get(2)?;
            let due = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            let p: i64 = r.get(4)?;
            let tags: String = r.get(5)?;
            let list: String = r.get(7)?;
            let note: String = r.get(8)?;
            let parent: Option<String> = r.get(9)?;
            let children: i64 = r.get(10)?;
            if !filter.is_empty()
                && ![&title, &tags, &list, &note]
                    .iter()
                    .any(|s| s.to_lowercase().contains(&filter))
            {
                return Ok(None);
            }
            let done = r.get::<_, bool>(6)?;
            let late = r.get::<_, bool>(15)?;
            let mark = if done {
                "✓"
            } else if late {
                "!"
            } else {
                "·"
            };
            let mut label = format!("{mark} P{p} ");
            let due_start = label.len();
            if !due.is_empty() {
                label.push_str(&format!("{due} "));
                if let Some(clock) = r.get::<_, Option<String>>(11)? {
                    label.push_str(&format!("{clock} "));
                }
            }
            let title_start = label.len();
            if parent.is_some() {
                label.push_str("  ↳ ");
            }
            label.push_str(&title);
            if r.get::<_, Option<String>>(12)?
                .is_some_and(|rule| rule != "once")
            {
                label.push_str(" ↻");
            }
            if let Some(until) = r
                .get::<_, Option<i64>>(14)?
                .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            {
                label.push_str(&format!(
                    " ⏰ {}",
                    until.with_timezone(&Local).format("%m-%d %H:%M")
                ));
            } else if r.get::<_, i64>(16)? == 1 {
                label.push_str(" ⏰");
            } else if let Some(at) = r
                .get::<_, Option<i64>>(17)?
                .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            {
                label.push_str(&format!(
                    " ⏰ {}",
                    at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
                ));
            } else if r.get::<_, i64>(16)? == 0 && r.get::<_, Option<i64>>(13)?.is_some() {
                label.push_str(" •");
            }
            if children > 0 {
                label.push_str(&format!(" ({children})"));
            }
            if !list.is_empty() {
                label.push_str(&format!(" [{list}]"));
            }
            if let Some(parent) = parent {
                label.push_str(&format!(" ← {parent}"));
            }
            let title_end = label.len();
            if !tags.is_empty() {
                label.push_str(&format!("  {tags}"));
            }
            if !note.is_empty() {
                label.push_str(&format!("  · {note}"));
            }
            Ok(Some(Row {
                task: Some(crate::personal::TaskColumns {
                    priority: p,
                    done,
                    late,
                    due: due_start..title_start,
                    title: title_start..title_end,
                }),
                date: None,
                schedule: None,
                key: Some(Key(r.get(0)?, r.get(1)?)),
                label,
                draft: format!("{title} | {due} | {p} | {tags}"),
            }))
        })?;
        Ok(rows
            .filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()?)
    }
}
impl Board for Tasks {
    const ID: &'static str = "todo";
    const TITLE: &'static str = "Todo";
    const ICON: &'static str = "☑";
    const OPEN: &'static str = "Todo: personal tasks";
    const COMMAND: &'static str = "todo.open";
    const NEW: &'static str = "todo.new";
    const NEW_TITLE: &'static str = "New task";
    const NEW_SLASH: &'static str = "todo new";
    const TABS: &'static [&'static str] = &[
        "1 Open",
        "2 Today",
        "3 Overdue",
        "4 Done",
        "5 Tomorrow",
        "6 This week",
        "7 Reminders",
    ];
    const CONTROLS: &'static [(KeyCode, &'static str)] = &[
        (KeyCode::Char('f'), "Filter"),
        (KeyCode::Char('s'), "Sort"),
        (KeyCode::Char('g'), "Group"),
        (KeyCode::Char('d'), "Details"),
        (KeyCode::Char('t'), "Timing"),
        (KeyCode::Char('z'), "Snooze"),
        (KeyCode::Char('+'), "Subtask"),
        (KeyCode::Char(' '), "Mark"),
        (KeyCode::Char('a'), "All"),
    ];
    const FIELDS: &'static [Field] = &[Field::Title, Field::Due, Field::Priority, Field::Tags];
    fn reveal_link(&mut self, db: &Connection, source: i64, id: i64) -> Result<()> {
        let done:bool=db.query_row("SELECT t.done FROM tasks t JOIN memo_sources s ON s.item=t.id WHERE s.memo=? AND t.id=?",[source,id],|r|r.get(0))?;
        self.view = if done { 3 } else { 0 };
        self.filter.clear();
        Ok(())
    }
    fn view(&self) -> usize {
        self.view
    }
    fn initial(&self, _: Option<NaiveDate>, _: Option<u32>) -> Draft {
        let today = Local::now().date_naive();
        match self.view {
            1 => Draft::task(today),
            4 => Draft::task(today + chrono::Days::new(1)),
            _ => Draft::new(String::new()),
        }
    }
    fn filter(&mut self) -> Option<&mut String> {
        Some(&mut self.filter)
    }
    fn filtered(&self) -> bool {
        !self.filter.is_empty()
    }
    const BATCH: bool = true;
    fn completed_view(&self) -> bool {
        self.view == 3
    }
    const SCHEMA: &'static str = "CREATE TABLE IF NOT EXISTS tasks(
        id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL DEFAULT 1,
        title TEXT NOT NULL,due TEXT,priority INTEGER NOT NULL CHECK(priority BETWEEN 1 AND 3),
        tags TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS memo_sources(item INTEGER PRIMARY KEY,memo INTEGER NOT NULL);
        CREATE TRIGGER IF NOT EXISTS clear_memo_source AFTER DELETE ON tasks
        BEGIN DELETE FROM memo_sources WHERE item=OLD.id; END;
        CREATE TABLE IF NOT EXISTS task_info(
            task_id INTEGER PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
            list_name TEXT NOT NULL DEFAULT '',note TEXT NOT NULL DEFAULT '',
            parent_id INTEGER REFERENCES tasks(id) ON DELETE RESTRICT CHECK(parent_id<>task_id));
        CREATE INDEX IF NOT EXISTS task_children ON task_info(parent_id);
        CREATE TABLE IF NOT EXISTS task_timing(
            task_id INTEGER PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
            clock TEXT,rule TEXT NOT NULL DEFAULT 'once',lead INTEGER CHECK(lead BETWEEN 0 AND 1439),
            snooze INTEGER,notified INTEGER NOT NULL DEFAULT 0 CHECK(notified BETWEEN 0 AND 2));
        CREATE TABLE IF NOT EXISTS task_alarm(
            task_id INTEGER PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,at_utc INTEGER NOT NULL);
        CREATE TRIGGER IF NOT EXISTS task_alarm_clear AFTER DELETE ON task_timing BEGIN
            DELETE FROM task_alarm WHERE task_id=OLD.task_id;
        END;
        CREATE TRIGGER IF NOT EXISTS task_reschedule_v2 AFTER UPDATE OF due ON tasks
        WHEN NEW.due IS NOT OLD.due BEGIN
            UPDATE task_timing SET snooze=NULL,notified=0 WHERE task_id=NEW.id
                AND NOT EXISTS(SELECT 1 FROM task_alarm WHERE task_id=NEW.id);
            DELETE FROM task_timing WHERE task_id=NEW.id AND NEW.due IS NULL
                AND NOT EXISTS(SELECT 1 FROM task_alarm WHERE task_id=NEW.id);
            UPDATE task_timing SET clock=NULL,rule='once',lead=NULL
                WHERE task_id=NEW.id AND NEW.due IS NULL;
        END";
    fn header(&self) -> String {
        let sort = if self.grouped {
            "Task list"
        } else if self.priority_first {
            "Priority"
        } else {
            "Due date"
        };
        let mut title = format!(
            "{} / {} · ↑ {}",
            tr(Self::TITLE),
            tr(VIEWS[self.view]),
            tr(sort)
        );
        if !self.filter.is_empty() {
            title.push_str(&format!(" · {} {}", tr("Filtered:"), self.filter));
        }
        title
    }
    fn rows(&self, db: &Connection, _: &Path) -> Result<Vec<Row>> {
        self.list(db, Local::now().date_naive())
    }
    fn validate_new(text: &str) -> Result<()> {
        TaskFields::parse(text).map(drop)
    }
    fn save(&self, db: &Connection, key: Option<Key>, text: &str) -> Result<()> {
        let TaskFields {
            title,
            due,
            p,
            tags,
        } = TaskFields::parse(text)?;
        let affected = match key {
            None => db.execute(
                "INSERT INTO tasks(title,due,priority,tags) VALUES(?,?,?,?)",
                params![title, due, p, tags],
            )?,
            Some(Key(id, rev)) => db.execute(
                "UPDATE tasks SET title=?,due=?,priority=?,tags=?,revision=revision+1
                 WHERE id=? AND revision=?",
                params![title, due, p, tags, id, rev],
            )?,
        };
        changed(affected)
    }
    fn save_form(&self, db: &Connection, key: Option<Key>, text: &str, form: &Form) -> Result<()> {
        match form {
            Form::Main => self.save(db, key, text),
            Form::Timing => timing::save(db, key.context("Missing task")?, text),
            Form::Snooze => {
                timing::snooze(db, key.context("Missing task")?, text, chrono::Utc::now())
            }
            Form::LinkedTask(_) => anyhow::bail!("Expected a local task form"),
            Form::Child => details::save_child(self, db, key.context("Missing parent")?, text),
            Form::Details(_) | Form::ChildNote => {
                details::save(db, key.context("Missing task")?, form, text)
            }
        }
    }
    fn delete(&self, db: &Connection, key: Key) -> Result<()> {
        details::delete(db, key)
    }
    fn action(&mut self, code: KeyCode, selected: Option<(&Connection, Key)>) -> Result<Action> {
        match code {
            KeyCode::Char(n @ '1'..='7') => self.view = n as usize - '1' as usize,
            KeyCode::Char('s') => {
                self.grouped = false;
                self.priority_first = !self.priority_first;
            }
            KeyCode::Char('g') => self.grouped = !self.grouped,
            KeyCode::Char('d' | '+' | 't' | 'z') => {
                if let Some((db, key)) = selected {
                    return match code {
                        KeyCode::Char('d') => details::details(db, key),
                        KeyCode::Char('+') => details::new_child(db, key),
                        _ => timing::edit(db, key, code == KeyCode::Char('z')),
                    };
                }
                return Ok(Action::Refresh {
                    reset_selection: false,
                });
            }
            KeyCode::Char('D') => {
                if let Some((db, key)) = selected {
                    timing::toggle(db, key)?;
                }
                return Ok(Action::Refresh {
                    reset_selection: false,
                });
            }
            _ => return Ok(Action::Ignore),
        }
        Ok(Action::Refresh {
            reset_selection: true,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn planner_keeps_its_keys_when_storage_is_unavailable() {
        crate::personal::tests::unavailable::<Tasks>(KeyCode::Char('D'), KeyCode::Left);
    }
    #[test]
    fn planner_unhandled_keys_pass_through_without_reload() {
        let temp = tempfile::tempdir().unwrap();
        crate::personal::tests::browse::<Tasks>(temp.path());
    }
    #[test]
    fn planner_accepts_altgr_field_separator() {
        let temp = tempfile::tempdir().unwrap();
        crate::personal::tests::separator::<Tasks>(temp.path());
    }
    #[test]
    fn planner_keyboard_cancel_restart_and_escape() -> Result<()> {
        crate::personal::exercise::<Tasks>("Example")
    }
    use super::*;
    #[test]
    fn tomorrow_and_iso_week_exclude_done_and_undated_tasks() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(Tasks::SCHEMA)?;
        let mut board = Tasks::default();
        for task in [
            "old | 2024-12-29",
            "monday | 2024-12-30",
            "tomorrow | 2025-01-01",
            "sunday | 2025-01-05",
            "next week | 2025-01-06",
            "done | 2025-01-01",
            "no date",
        ] {
            board.save(&db, None, task)?;
        }
        db.execute("UPDATE tasks SET done=1 WHERE title='done'", [])?;
        let today = "2024-12-31".parse()?;
        board.action(KeyCode::Char('5'), None)?;
        let tomorrow = board.list(&db, today)?;
        assert_eq!(tomorrow.len(), 1);
        assert!(tomorrow[0].label.contains("tomorrow"));
        board.action(KeyCode::Char('6'), None)?;
        for date in [today, "2025-01-05".parse()?] {
            let week = board.list(&db, date)?;
            assert_eq!(week.len(), 3);
            assert!(week[0].label.contains("monday"));
            assert!(week[2].label.contains("sunday"));
        }
        Ok(())
    }

    #[test]
    fn todo_round_trip_filter_completion_and_stale_writes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let open = || crate::personal::open(home.path(), Tasks::SCHEMA);
        let now = "2026-12-01".parse()?;
        let mut tasks = Tasks::default();
        let db = open()?;
        for bad in [
            "",
            " | bad",
            "x | 2026-02-29",
            "x | 0000-12-31",
            "x | +10000-01-01",
            "a || 4",
            "a|||b|c",
        ] {
            assert!(tasks.save(&db, None, bad).is_err())
        }
        for t in [
            "Coffee",
            "Review | 2026-12-01 | 1 | #dev",
            "Older | 2026-11-30",
        ] {
            tasks.save(&db, None, t)?
        }
        drop(db);
        let db = open()?;
        assert_eq!(tasks.list(&db, now)?.len(), 3);
        tasks.action(KeyCode::Char('3'), None)?;
        assert_eq!(tasks.list(&db, now)?.len(), 1);
        tasks.action(KeyCode::Char('2'), None)?;
        let row = tasks.list(&db, now)?.remove(0);
        assert!(row.label.contains("#dev") && row.label.contains("P1"));
        let key = row.key.unwrap();
        tasks.action(KeyCode::Char('D'), Some((&db, key)))?;
        assert!(tasks.save(&db, Some(key), "stale").is_err());
        assert!(tasks.delete(&db, key).is_err());
        assert!(tasks.list(&db, now)?.is_empty());
        tasks.action(KeyCode::Char('4'), None)?;
        let done = tasks.list(&open()?, now)?.remove(0);
        tasks.delete(&db, done.key.unwrap())?;
        assert!(tasks.list(&db, now)?.is_empty());
        Ok(())
    }
}
