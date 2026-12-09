//! `connections.toml` in the config folder: the databases the db panel lists even when they are
//! closed. Ported from draft PR #8 (`connections.rs`), which named them by URL; main opens
//! literal file paths only, so an entry has a path.
//!
//! ```toml
//! [[databases]]
//! name = "shop"
//! path = "/home/me/shop.db"
//! read_only = true   # writable mode is refused for it
//! color = "green"    # in the tree: a colour name or #rrggbb
//! ```

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The file's name in the config folder.
pub const FILE_NAME: &str = "connections.toml";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    /// Never offer writable mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connections {
    #[serde(default)]
    pub databases: Vec<Entry>,
}

impl Connections {
    /// Reads `file`; a missing file is an empty list. A file that does not parse is an error,
    /// so it is reported and never overwritten.
    pub fn load(file: &Path) -> io::Result<Self> {
        match fs::read_to_string(file) {
            Ok(text) => {
                toml::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Writes `file` through a temporary file, creating the folder.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let temp = file.with_extension(format!("toml.{}.tmp", std::process::id()));
        let mut out = fs::File::create(&temp)?;
        out.write_all(text.as_bytes())?;
        drop(out);
        fs::rename(&temp, file)
    }

    /// The entry for the database at `path`.
    pub fn for_path(&self, path: &Path) -> Option<&Entry> {
        self.databases.iter().find(|e| e.path == path)
    }

    /// Saves `entry`, replacing one with the same path or the same name.
    pub fn put(&mut self, entry: Entry) {
        match self
            .databases
            .iter()
            .position(|e| e.path == entry.path || e.name == entry.name)
        {
            Some(i) => self.databases[i] = entry,
            None => self.databases.push(entry),
        }
    }

    /// Removes the entry named `name` (or with that path). True when there was one.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.databases.len();
        self.databases
            .retain(|e| e.name != name && e.path != Path::new(name));
        self.databases.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_read_saved_replaced_and_removed() {
        let dir = std::env::temp_dir().join(format!("robotou-conns-{}", std::process::id()));
        let file = dir.join("sub").join(FILE_NAME);
        assert_eq!(Connections::load(&file).unwrap(), Connections::default());
        let mut list = Connections::default();
        list.put(Entry {
            name: "shop".into(),
            path: "/data/shop.db".into(),
            read_only: true,
            color: Some("green".into()),
        });
        list.put(Entry {
            name: "notes".into(),
            path: "/data/notes.db".into(),
            read_only: false,
            color: None,
        });
        list.save(&file).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("[[databases]]") && !text.contains("read_only = false"),
            "{text}"
        );
        assert_eq!(Connections::load(&file).unwrap(), list);
        // Same path: replaced, renamed.
        list.put(Entry {
            name: "store".into(),
            path: "/data/shop.db".into(),
            read_only: false,
            color: None,
        });
        assert_eq!(list.databases.len(), 2);
        assert_eq!(
            list.for_path(Path::new("/data/shop.db")).unwrap().name,
            "store"
        );
        assert!(list.remove("store"));
        assert!(list.remove("/data/notes.db"));
        assert!(!list.remove("nothing"));
        // A file that does not parse is an error.
        fs::write(&file, "databases = 3").unwrap();
        assert!(Connections::load(&file).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
