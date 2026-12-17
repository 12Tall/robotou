//! Personal tasks, not the source-comment TODO scanner.
use crate::personal::{changed, Action, Board, Key, Row};
use anyhow::{ensure, Result};
use chrono::{Datelike, Local, NaiveDate};
use ratatui::crossterm::event::KeyCode;
use robotou_core::i18n::tr;
use rusqlite::{params, Connection};
use std::path::Path;

#[derive(Default)]
pub struct Tasks(usize);

const VIEWS: [&str; 4] = [
    "Open tasks",
    "Due today",
    "Overdue tasks",
    "Completed tasks",
];
const FORMAT: &str = "Title | YYYY-MM-DD | 1-3 | tags · Enter / Esc";

impl Tasks {
    fn list(&self, db: &Connection, today: NaiveDate) -> Result<Vec<Row>> {
        let mut query = db.prepare(
            "SELECT id,revision,title,due,priority,tags,done FROM tasks
            WHERE CASE ?1 WHEN 0 THEN done=0 WHEN 1 THEN done=0 AND due=?2
            WHEN 2 THEN done=0 AND due<?2 ELSE done=1 END
            ORDER BY due IS NULL, due, priority, id",
        )?;
        let rows = query.query_map(params![self.0 as i64, today.to_string()], |r| {
            let title: String = r.get(2)?;
            let due = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            let p: i64 = r.get(4)?;
            let tags: String = r.get(5)?;
            let mark = if r.get::<_, bool>(6)? {
                "✓"
            } else if !due.is_empty() && due < today.to_string() {
                "!"
            } else {
                "·"
            };
            Ok(Row {
                date: None,
                key: Some(Key(r.get(0)?, r.get(1)?)),
                label: format!("{mark} P{p} {due:10}  {title}   {tags}"),
                draft: format!("{title} | {due} | {p} | {tags}"),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
impl Board for Tasks {
    const ID: &'static str = "todo";
    const TITLE: &'static str = "Todo";
    const ICON: &'static str = "☑";
    const OPEN: &'static str = "Todo: personal tasks";
    const COMMAND: &'static str = "todo.open";
    const HELP: &'static str = "1 Open · 2 Today · 3 Overdue · 4 Done · Space Toggle";
    const FORMAT: &'static str = FORMAT;
    const SCHEMA: &'static str = "CREATE TABLE IF NOT EXISTS tasks(
        id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL DEFAULT 1,
        title TEXT NOT NULL,due TEXT,priority INTEGER NOT NULL CHECK(priority BETWEEN 1 AND 3),
        tags TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0)";
    fn header(&self) -> String {
        format!("{}  /  {}", tr(Self::TITLE), tr(VIEWS[self.0]))
    }
    fn rows(&self, db: &Connection, _: &Path) -> Result<Vec<Row>> {
        self.list(db, Local::now().date_naive())
    }
    fn save(&self, db: &Connection, key: Option<Key>, text: &str) -> Result<()> {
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
    fn delete(&self, db: &Connection, Key(id, rev): Key) -> Result<()> {
        changed(db.execute("DELETE FROM tasks WHERE id=? AND revision=?", [id, rev])?)
    }
    fn action(&mut self, code: KeyCode, selected: Option<(&Connection, Key)>) -> Result<Action> {
        match code {
            KeyCode::Char(n @ '1'..='4') => self.0 = n as usize - '1' as usize,
            KeyCode::Char(' ') => {
                if let Some((db, Key(id, rev))) = selected {
                    changed(db.execute(
                        "UPDATE tasks SET done=NOT done, revision=revision+1 WHERE id=? AND revision=?",
                        [id,rev],
                    )?)?;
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
        crate::personal::tests::unavailable::<Tasks>(KeyCode::Char(' '), KeyCode::Left);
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
        assert_eq!(Tasks(2).list(&db, now)?.len(), 1);
        let row = Tasks(1).list(&db, now)?.remove(0);
        assert!(row.label.contains("#dev") && row.label.contains("P1"));
        let key = row.key.unwrap();
        tasks.action(KeyCode::Char(' '), Some((&db, key)))?;
        assert!(tasks.save(&db, Some(key), "stale").is_err());
        assert!(tasks.delete(&db, key).is_err());
        assert!(Tasks(1).list(&db, now)?.is_empty());
        let done = Tasks(3).list(&open()?, now)?.remove(0);
        tasks.delete(&db, done.key.unwrap())?;
        assert!(Tasks(3).list(&db, now)?.is_empty());
        Ok(())
    }
}
