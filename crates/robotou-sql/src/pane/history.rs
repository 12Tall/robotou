//! Query history per connection, kept in one file of the data folder, `sql-history.json`: a
//! JSON object from connection name to its statements, oldest first. Only the last
//! [`HISTORY_MAX`] statements of each connection are kept.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

/// Statements kept per connection; older ones are dropped.
pub const HISTORY_MAX: usize = 500;

/// File name in the data folder.
pub const FILE_NAME: &str = "sql-history.json";

/// Every connection's statements, by connection name. A missing or unreadable file is empty.
pub fn load_all(path: &Path) -> BTreeMap<String, Vec<String>> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Writes every connection's statements to `path`, creating the folder first.
pub fn save_all(path: &Path, all: &BTreeMap<String, Vec<String>>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(all).map_err(io::Error::other)?;
    fs::write(path, text)
}

/// Appends a statement, dropping the oldest when the history is full.
pub fn push(entries: &mut Vec<String>, sql: &str) {
    entries.push(sql.to_string());
    let excess = entries.len().saturating_sub(HISTORY_MAX);
    entries.drain(..excess);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_keeps_the_last_entries() {
        let mut entries = Vec::new();
        for i in 0..HISTORY_MAX + 3 {
            push(&mut entries, &format!("SELECT {i}"));
        }
        assert_eq!(entries.len(), HISTORY_MAX);
        assert_eq!(entries[0], "SELECT 3");
    }

    #[test]
    fn saves_and_loads_each_connection_separately() {
        let dir = std::env::temp_dir().join(format!("robotou-history-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let mut all = BTreeMap::new();
        all.insert("app".to_string(), vec!["SELECT 1;\nSELECT 2;".to_string()]);
        all.insert("demo".to_string(), vec!["SELECT 3;".to_string()]);
        save_all(&path, &all).unwrap();
        assert_eq!(load_all(&path), all);
        assert!(load_all(&dir.join("missing.json")).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
