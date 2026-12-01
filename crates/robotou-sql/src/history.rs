//! Statements the user ran, per database file, newest first: `/sql-history` in the SQL pane.
//! Ported from draft PR #8 (`pane/history.rs`), which kept them per named connection; main has
//! no named connections, so the key is the database path.
//!
//! One JSON file holds every database's list. It is read and written whole for each statement,
//! so two robotou processes lose at most each other's latest statement, never the file. That
//! happens on the UI thread, so the file stays small: [`MAX_STATEMENTS`] and
//! [`MAX_DATABASE_BYTES`] per database, [`MAX_DATABASES`] databases (about 5 MiB at most), and
//! statements over [`MAX_STATEMENT_BYTES`] are not kept. Statements can hold sensitive
//! literals: on Unix the file is readable by its owner only.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// File name in the data folder.
pub const FILE_NAME: &str = "sql-history.json";
/// Statements kept per database; the oldest are dropped.
pub const MAX_STATEMENTS: usize = 500;
/// Bytes of statements kept per database; the oldest are dropped.
pub const MAX_DATABASE_BYTES: usize = 256 * 1024;
/// Databases kept; the least recently used is dropped.
pub const MAX_DATABASES: usize = 20;
/// Longer statements (pasted scripts, say) are not kept.
pub const MAX_STATEMENT_BYTES: usize = 16 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct History {
    /// Most recently used first.
    databases: Vec<Database>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Database {
    path: String,
    /// Newest first, no repeats.
    statements: Vec<String>,
}

impl History {
    /// The history in `file`; empty when there is no file yet. A file that cannot be read or
    /// parsed is an error, so callers do not overwrite it with an empty history.
    pub fn load(file: &Path) -> io::Result<Self> {
        match fs::read_to_string(file) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Writes the history to `file` through a temporary file, creating the folder.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        // One temporary file per process, so two processes never write the same one.
        let temp = file.with_extension(format!("json.{}.tmp", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&temp)?;
        out.write_all(text.as_bytes())?;
        drop(out);
        fs::rename(&temp, file)
    }

    /// Adds `sql` (trimmed) as the newest statement of `database`, moving an identical older
    /// one up instead of repeating it. Empty and over-long statements are skipped.
    pub fn record(&mut self, database: &Path, sql: &str) {
        let sql = sql.trim();
        if sql.is_empty() || sql.len() > MAX_STATEMENT_BYTES {
            return;
        }
        let key = database.to_string_lossy();
        let mut entry = match self.databases.iter().position(|d| d.path == key) {
            Some(index) => self.databases.remove(index),
            None => Database {
                path: key.into_owned(),
                statements: Vec::new(),
            },
        };
        entry.statements.retain(|s| s != sql);
        entry.statements.insert(0, sql.to_string());
        let mut bytes = 0;
        let keep = entry
            .statements
            .iter()
            .take(MAX_STATEMENTS)
            .take_while(|s| {
                bytes += s.len();
                bytes <= MAX_DATABASE_BYTES
            })
            .count();
        entry.statements.truncate(keep);
        self.databases.insert(0, entry);
        self.databases.truncate(MAX_DATABASES);
    }

    /// `database`'s statements, newest first, that contain every word of `filter` (ignoring
    /// case). An empty filter matches all.
    pub fn matches(&self, database: &Path, filter: &str) -> Vec<String> {
        let key = database.to_string_lossy();
        let words: Vec<String> = filter.split_whitespace().map(str::to_lowercase).collect();
        self.databases
            .iter()
            .find(|d| d.path == key)
            .map(|d| {
                d.statements
                    .iter()
                    .filter(|s| {
                        let s = s.to_lowercase();
                        words.iter().all(|w| s.contains(w.as_str()))
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn statements_are_newest_first_without_repeats_and_capped() {
        let db = Path::new("/data/app.sqlite");
        let mut history = History::default();
        history.record(db, "SELECT 1");
        history.record(db, "  SELECT 2;\n");
        history.record(db, "SELECT 1");
        history.record(db, "   ");
        history.record(db, &"x".repeat(MAX_STATEMENT_BYTES + 1));
        assert_eq!(history.matches(db, ""), ["SELECT 1", "SELECT 2;"]);
        for i in 0..MAX_STATEMENTS + 3 {
            history.record(db, &format!("SELECT {i}"));
        }
        let all = history.matches(db, "");
        assert_eq!(all.len(), MAX_STATEMENTS);
        assert_eq!(all[0], format!("SELECT {}", MAX_STATEMENTS + 2));
        // And by size: long statements push the oldest out sooner.
        let long = "y".repeat(MAX_STATEMENT_BYTES - 4);
        for i in 0..MAX_DATABASE_BYTES / MAX_STATEMENT_BYTES + 2 {
            history.record(db, &format!("{long}{i}"));
        }
        let all = history.matches(db, "");
        assert!(all.iter().map(String::len).sum::<usize>() <= MAX_DATABASE_BYTES);
        assert!(all[0].ends_with(&(MAX_DATABASE_BYTES / MAX_STATEMENT_BYTES + 1).to_string()));
    }

    #[test]
    fn databases_are_separate_and_the_least_recent_is_dropped() {
        let mut history = History::default();
        history.record(Path::new("/a.db"), "SELECT 'a'");
        history.record(Path::new("/b.db"), "SELECT 'b'");
        assert_eq!(history.matches(Path::new("/a.db"), ""), ["SELECT 'a'"]);
        assert!(history.matches(Path::new("/c.db"), "").is_empty());
        for i in 0..MAX_DATABASES {
            history.record(&PathBuf::from(format!("/n{i}.db")), "SELECT 1");
        }
        assert!(history.matches(Path::new("/a.db"), "").is_empty());
        assert_eq!(history.databases.len(), MAX_DATABASES);
    }

    #[test]
    fn filter_needs_every_word_in_any_case() {
        let db = Path::new("/a.db");
        let mut history = History::default();
        history.record(db, "SELECT name FROM users");
        history.record(db, "select id from orders");
        history.record(db, "DELETE FROM users WHERE id = 3");
        assert_eq!(
            history.matches(db, "users select"),
            ["SELECT name FROM users"]
        );
        assert_eq!(history.matches(db, "FROM").len(), 3);
        assert!(history.matches(db, "nothing").is_empty());
    }

    #[test]
    fn saves_and_loads_and_tolerates_a_bad_file() {
        let dir = std::env::temp_dir().join(format!("robotou-sql-history-{}", std::process::id()));
        let file = dir.join("nested").join(FILE_NAME);
        let mut history = History::default();
        history.record(Path::new("/a.db"), "SELECT 1;\nSELECT 2;");
        history.save(&file).unwrap();
        assert_eq!(History::load(&file).unwrap(), history);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::write(&file, "not json").unwrap();
        assert!(History::load(&file).is_err());
        assert_eq!(
            History::load(&dir.join("missing.json")).unwrap(),
            History::default()
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
