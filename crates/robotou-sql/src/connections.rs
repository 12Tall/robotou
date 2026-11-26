//! `connections.toml`: the saved databases (`[[databases]]` with `name`, `url`, `read_only`,
//! `color`) and the URL forms they use.
//!
//! URL forms: `sqlite:///abs/path.db` (absolute), `sqlite://relative.db`, `sqlite::memory:` (a
//! private in-memory database), and a bare path. Windows paths work in both the bare form
//! (`C:\data\x.db`) and the URL form (`sqlite:///C:/data/x.db`). `%XX` escapes are decoded.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// One saved database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseEntry {
    /// Name shown in the tree and in `Esc b`.
    pub name: String,
    /// Connection URL or bare path.
    pub url: String,
    /// Refuse writes on this connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Colour name or hex value for the tree entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// The whole file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionsFile {
    /// `[[databases]]` tables, in file order.
    #[serde(default)]
    pub databases: Vec<DatabaseEntry>,
}

/// Where a connection points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A database file (possibly relative to the working directory).
    File(PathBuf),
    /// A private in-memory database.
    Memory,
}

/// Parses the text of a connections file.
pub fn parse(text: &str) -> Result<ConnectionsFile> {
    toml::from_str(text).context("cannot parse connections.toml")
}

/// Serialises a connections file.
pub fn to_toml(file: &ConnectionsFile) -> Result<String> {
    toml::to_string_pretty(file).context("cannot write connections.toml")
}

/// Reads `path`; a missing file is an empty list.
pub fn load(path: &Path) -> Result<ConnectionsFile> {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ConnectionsFile::default()),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Writes `file` to `path`, creating the directory first.
pub fn save(path: &Path, file: &ConnectionsFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(path, to_toml(file)?).with_context(|| format!("cannot write {}", path.display()))
}

/// `~/.config/robotou/connections.toml` (the platform's config directory).
pub fn connections_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "robotou")
        .map(|dirs| dirs.config_dir().join("connections.toml"))
}

/// Interprets a connection URL or bare path.
pub fn parse_url(url: &str) -> Result<Location> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        bail!("empty connection");
    }
    let Some(rest) = strip_scheme(trimmed, "sqlite:") else {
        return Ok(Location::File(PathBuf::from(trimmed)));
    };
    if rest == ":memory:" {
        return Ok(Location::Memory);
    }
    let path = match rest.strip_prefix("//") {
        // `sqlite:///abs` leaves "/abs"; `sqlite:///C:/x` leaves "/C:/x", whose slash goes.
        Some(after) if after.starts_with('/') => {
            let bytes = after.as_bytes();
            let drive = bytes.len() >= 3 && bytes[1].is_ascii_alphabetic() && bytes[2] == b':';
            if drive {
                after[1..].to_string()
            } else {
                after.to_string()
            }
        }
        // `sqlite://rel.db` is relative.
        Some(after) => after.to_string(),
        None => rest.to_string(),
    };
    let path = percent_decode(&path);
    if path.is_empty() {
        bail!("no database path in {trimmed}");
    }
    Ok(Location::File(PathBuf::from(path)))
}

/// The URL form written for a file path: `sqlite:///abs/path.db`, `sqlite:///C:/x.db` on
/// Windows, `sqlite://relative.db` for relative paths. Backslashes become slashes.
pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode(&text);
    if has_drive(&text) {
        format!("sqlite:///{encoded}")
    } else {
        format!("sqlite://{encoded}")
    }
}

fn strip_scheme<'a>(url: &'a str, scheme: &str) -> Option<&'a str> {
    let head = url.get(..scheme.len())?;
    head.eq_ignore_ascii_case(scheme)
        .then(|| &url[scheme.len()..])
}

fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '%' | ' ' | '?' | '#' => out.push_str(&format!("%{:02X}", c as u32)),
            other => out.push(other),
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let digits = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(digits, 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> Location {
        Location::File(PathBuf::from(path))
    }

    #[test]
    fn url_forms() {
        assert_eq!(
            parse_url("sqlite:///abs/path.db").unwrap(),
            file("/abs/path.db")
        );
        assert_eq!(parse_url("sqlite://rel.db").unwrap(), file("rel.db"));
        assert_eq!(parse_url("sqlite:rel.db").unwrap(), file("rel.db"));
        assert_eq!(parse_url("sqlite::memory:").unwrap(), Location::Memory);
        assert_eq!(parse_url("  SQLITE:///x.db ").unwrap(), file("/x.db"));
        assert_eq!(parse_url("/var/data/x.db").unwrap(), file("/var/data/x.db"));
        assert_eq!(parse_url("notes.db").unwrap(), file("notes.db"));
        assert_eq!(
            parse_url("sqlite:///my%20file.db").unwrap(),
            file("/my file.db")
        );
        assert!(parse_url("").is_err());
        assert!(parse_url("sqlite://").is_err());
    }

    #[test]
    fn windows_paths_as_strings() {
        assert_eq!(
            parse_url("sqlite:///C:/Users/me/x.db").unwrap(),
            file("C:/Users/me/x.db")
        );
        assert_eq!(
            parse_url("sqlite:///d:/data/a%20b.db").unwrap(),
            file("d:/data/a b.db")
        );
        assert_eq!(
            parse_url(r"C:\data\robotou.db").unwrap(),
            file(r"C:\data\robotou.db")
        );
        assert_eq!(file_url(Path::new("C:/x.db")), "sqlite:///C:/x.db");
        assert_eq!(
            file_url(Path::new(r"relative\dir\x.db")),
            "sqlite://relative/dir/x.db"
        );
    }

    #[test]
    fn file_url_round_trips() {
        for path in ["/abs/x.db", "/tmp/a b?c#d%e.db", "rel/x.db"] {
            let url = file_url(Path::new(path));
            assert_eq!(parse_url(&url).unwrap(), file(path), "{url}");
        }
        assert_eq!(file_url(Path::new("/abs/x.db")), "sqlite:///abs/x.db");
    }

    #[test]
    fn percent_decoding_tolerates_bad_escapes() {
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a%zz"), "a%zz");
        assert_eq!(percent_decode("a%20"), "a ");
    }

    #[test]
    fn parses_connections_toml() {
        let text = r#"
[[databases]]
name = "demo"
url = "sqlite:///tmp/robotou-demo.db"
read_only = true
color = "green"

[[databases]]
name = "scratch"
url = "scratch.db"
"#;
        let file = parse(text).unwrap();
        assert_eq!(file.databases.len(), 2);
        assert!(file.databases[0].read_only);
        assert_eq!(file.databases[0].color.as_deref(), Some("green"));
        assert!(!file.databases[1].read_only);
        assert_eq!(file.databases[1].color, None);

        let written = to_toml(&file).unwrap();
        assert_eq!(parse(&written).unwrap(), file);
        assert!(
            !written.contains("read_only = false"),
            "defaults are not written"
        );
    }

    #[test]
    fn windows_style_entries_survive_a_round_trip() {
        let file = ConnectionsFile {
            databases: vec![DatabaseEntry {
                name: "win".into(),
                url: "sqlite:///C:/data/x.db".into(),
                read_only: false,
                color: None,
            }],
        };
        let back = parse(&to_toml(&file).unwrap()).unwrap();
        assert_eq!(back, file);
        assert!(matches!(
            parse_url(&back.databases[0].url).unwrap(),
            Location::File(_)
        ));
    }

    #[test]
    fn missing_file_loads_as_empty_and_save_creates_it() {
        let dir = std::env::temp_dir().join(format!("robotou-conn-{}", std::process::id()));
        let path = dir.join("connections.toml");
        assert!(load(&path).unwrap().databases.is_empty());
        let file = ConnectionsFile {
            databases: vec![DatabaseEntry {
                name: "x".into(),
                url: "sqlite://x.db".into(),
                read_only: true,
                color: Some("#ff8800".into()),
            }],
        };
        save(&path, &file).unwrap();
        assert_eq!(load(&path).unwrap(), file);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_toml_is_an_error() {
        assert!(parse("[[databases]]\nname = 3").is_err());
    }
}
