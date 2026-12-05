//! The demo database: users, issues and commits with foreign keys, a unique index, CHECK
//! constraints and 200 deterministic rows, so every SQL feature can be tried without data of
//! one's own. Ported from draft PR #8 (`demo.rs`).

use std::path::Path;

use anyhow::{Context, Result};
use robotou_core::t;
use rusqlite::Connection;

/// The file name in the data folder.
pub const FILE_NAME: &str = "robotou-demo.db";

const SCHEMA: &str = "
CREATE TABLE users(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    email TEXT UNIQUE,
    created DATE DEFAULT CURRENT_DATE
);
CREATE TABLE issues(
    id INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    state TEXT CHECK (state IN ('open', 'closed')) DEFAULT 'open',
    assignee TEXT REFERENCES users(name) ON UPDATE CASCADE ON DELETE SET NULL
);
CREATE TABLE commits(
    hash TEXT PRIMARY KEY,
    author TEXT REFERENCES users(name) ON UPDATE CASCADE ON DELETE RESTRICT,
    message TEXT,
    adds INTEGER CHECK (adds >= 0),
    dels INTEGER CHECK (dels >= 0)
);
CREATE INDEX issues_state ON issues(state);
";

const USERS: usize = 40;
const ISSUES: usize = 80;
const COMMITS: usize = 80;

const FIRST_NAMES: [&str; 8] = [
    "Ada", "Grace", "Linus", "Ken", "Barbara", "Edsger", "Margaret", "Dennis",
];
const LAST_NAMES: [&str; 5] = ["Lovelace", "Hopper", "Torvalds", "Thompson", "Liskov"];
const TOPICS: [&str; 8] = [
    "crash on startup",
    "slow search in large repos",
    "add dark theme",
    "docs for keymap",
    "wrong line numbers after edit",
    "export to CSV",
    "history panel flickers",
    "support sub-tabs",
];
const MESSAGES: [&str; 6] = [
    "fix off-by-one in pager",
    "add export formats",
    "tidy keymap parsing",
    "speed up index refresh",
    "document the worker",
    "handle empty result sets",
];

fn user_name(i: usize) -> String {
    format!(
        "{} {}",
        FIRST_NAMES[i % FIRST_NAMES.len()],
        LAST_NAMES[(i / FIRST_NAMES.len()) % LAST_NAMES.len()]
    )
}

/// The schema and rows, as one script in a transaction.
fn script() -> String {
    let mut script = String::from("BEGIN;\n");
    script.push_str(SCHEMA);
    for i in 0..USERS {
        let name = user_name(i);
        let email = if i % 7 == 6 {
            "NULL".to_string()
        } else {
            format!("'{}@example.com'", name.to_lowercase().replace(' ', "."))
        };
        script.push_str(&format!(
            "INSERT INTO users(name, email) VALUES ('{name}', {email});\n"
        ));
    }
    for i in 0..ISSUES {
        let title = format!("{} #{}", TOPICS[i % TOPICS.len()], i + 1);
        let state = if i % 3 == 0 { "closed" } else { "open" };
        let assignee = if i % 5 == 4 {
            "NULL".to_string()
        } else {
            format!("'{}'", user_name(i * 3 % USERS))
        };
        script.push_str(&format!(
            "INSERT INTO issues(id, title, state, assignee) VALUES ({}, '{title}', '{state}', {assignee});\n",
            i + 1
        ));
    }
    for i in 0..COMMITS {
        let hash = format!(
            "{:016x}",
            (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        );
        let author = user_name(i * 7 % USERS);
        let message = MESSAGES[i % MESSAGES.len()];
        script.push_str(&format!(
            "INSERT INTO commits(hash, author, message, adds, dels) VALUES ('{hash}', '{author}', '{message}', {}, {});\n",
            i * 37 % 400,
            i * 13 % 150
        ));
    }
    script.push_str("COMMIT;\n");
    script
}

/// Makes the demo database at `path` unless a file is already there (it is then used as it
/// is, never replaced). Built in a temporary file and renamed into place, so a failure leaves
/// nothing half made. Returns whether it was made now.
pub fn create(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| t!("cannot create {path}", path = parent.display()))?;
    }
    let temp = path.with_extension(format!("db.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let built = Connection::open(&temp)
        .and_then(|conn| {
            conn.execute_batch(&script())?;
            conn.close().map_err(|(_, err)| err)
        })
        .with_context(|| {
            t!(
                "cannot build the demo database {path}",
                path = temp.display()
            )
        })
        .and_then(|()| {
            std::fs::rename(&temp, path)
                .with_context(|| t!("cannot move it to {path}", path = path.display()))
        });
    if built.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    built.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_is_made_once_with_its_rows_and_keys() {
        let dir = std::env::temp_dir().join(format!("robotou-demo-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        assert!(create(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM users"), USERS as i64);
        assert_eq!(count("SELECT count(*) FROM issues"), ISSUES as i64);
        assert_eq!(count("SELECT count(*) FROM commits"), COMMITS as i64);
        assert_eq!(
            count("SELECT count(*) FROM issues WHERE assignee NOT IN (SELECT name FROM users)"),
            0,
            "every key resolves"
        );
        conn.execute("UPDATE commits SET adds = 1", []).unwrap();
        drop(conn);
        // Already there: used as it is.
        assert!(!create(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        let adds: i64 = conn
            .query_row("SELECT max(adds) FROM commits", [], |r| r.get(0))
            .unwrap();
        assert_eq!(adds, 1);
        drop(conn);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary file left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
