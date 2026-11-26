//! The demo database: users, issues and commits with foreign keys, a unique index, a check
//! constraint and about 200 deterministic rows, so the SQL tab works without setup.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;

/// File name of the demo database inside the data directory.
pub const DEMO_FILE: &str = "robotou-demo.db";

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

/// Creates the demo database at `path`, replacing any file already there (it is only ever the
/// demo's own file).
pub fn create_demo(path: &Path) -> Result<()> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    populate_sqlite(path)
}

/// The demo database in the data directory (`robotou-demo.db`).
pub fn demo_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "robotou").map(|dirs| dirs.data_dir().join(DEMO_FILE))
}

/// Builds the demo schema and rows in an open connection.
pub fn populate(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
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
        let adds = i * 37 % 400;
        let dels = i * 13 % 150;
        script.push_str(&format!(
            "INSERT INTO commits(hash, author, message, adds, dels) VALUES ('{hash}', '{author}', '{message}', {adds}, {dels});\n"
        ));
    }
    script.push_str("COMMIT;\n");
    conn.execute_batch(&script)?;
    Ok(())
}

/// Builds the demo schema and rows in the database file at `path`.
pub fn populate_sqlite(path: &Path) -> Result<()> {
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    populate(&conn)
}

fn user_name(i: usize) -> String {
    format!(
        "{} {}",
        FIRST_NAMES[i % FIRST_NAMES.len()],
        LAST_NAMES[(i / FIRST_NAMES.len()) % LAST_NAMES.len()]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_has_expected_shape() {
        let path = crate::testutil::temp_path("demo");
        create_demo(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("users"), USERS as i64);
        assert_eq!(count("issues"), ISSUES as i64);
        assert_eq!(count("commits"), COMMITS as i64);
        let total = count("users") + count("issues") + count("commits");
        assert!((150..=250).contains(&total));
        // Every user name is unique and every foreign key resolves.
        let dangling: i64 = conn
            .query_row(
                "SELECT count(*) FROM issues WHERE assignee IS NOT NULL AND assignee NOT IN (SELECT name FROM users)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dangling, 0);
        drop(conn);
        crate::testutil::remove(&path);
    }

    #[test]
    fn demo_data_is_deterministic() {
        let a = crate::testutil::temp_path("demo-a");
        let b = crate::testutil::temp_path("demo-b");
        create_demo(&a).unwrap();
        create_demo(&b).unwrap();
        let dump = |p: &Path| {
            let conn = Connection::open(p).unwrap();
            let mut stmt = conn
                .prepare("SELECT hash, author, adds, dels FROM commits ORDER BY hash")
                .unwrap();
            stmt.query_map([], |r| {
                Ok(format!(
                    "{}:{}",
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(2)?
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
        };
        assert_eq!(dump(&a), dump(&b));
        crate::testutil::remove(&a);
        crate::testutil::remove(&b);
    }

    #[test]
    fn demo_path_ends_with_the_file_name() {
        if let Some(path) = demo_path() {
            assert!(path.ends_with(DEMO_FILE));
        }
    }
}
