//! Session model: what is saved on quit or `session save` and how it is read back.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use thiserror::Error;

use crate::layout::Layout;
use crate::pane::{PaneId, PaneKind};
use crate::workspace::{DockSizes, Tab, Workspace, WorkspaceTarget};

/// Current session file format version.
pub const SESSION_VERSION: u32 = 1;

/// Errors from reading or writing a session file.
#[derive(Debug, Error)]
pub enum SessionError {
    /// The file could not be read or written.
    #[error("session i/o: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not valid session JSON.
    #[error("session json: {0}")]
    Json(#[from] serde_json::Error),
    /// The file was written by a different format version.
    #[error("unsupported session version {0}")]
    UnsupportedVersion(u32),
}

/// The saved state of one pane: its id, kind and whatever the pane chooses to store.
///
/// For records read from JSON, the JSON text of `state` and of unknown future field values is
/// retained verbatim. The host owns and may normalize the record object itself (field spacing,
/// known-field order, and escaping of field names); only those JSON values are opaque bytes.
#[derive(Debug, Clone)]
pub struct PaneRecord {
    /// Pane id, matching the layout.
    pub id: PaneId,
    /// What kind of pane to recreate.
    pub kind: PaneKind,
    /// Pane-specific state (see `Pane::save_state`).
    pub state: serde_json::Value,
    raw_state: Option<Box<RawValue>>,
    future_fields: Vec<(String, Box<RawValue>)>,
}

impl PartialEq for PaneRecord {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.kind == other.kind
            && self.state == other.state
            && self.future_fields.len() == other.future_fields.len()
            && self.future_fields.iter().zip(&other.future_fields).all(
                |((left_name, left), (right_name, right))| {
                    left_name == right_name && left.get() == right.get()
                },
            )
    }
}

impl PaneRecord {
    /// Makes a host-owned record whose state will be serialized normally.
    pub fn new(id: PaneId, kind: PaneKind, state: serde_json::Value) -> Self {
        Self {
            id,
            kind,
            state,
            raw_state: None,
            future_fields: Vec::new(),
        }
    }

    /// Whether this record retains opaque JSON bytes loaded from a session.
    pub fn has_opaque_json(&self) -> bool {
        self.raw_state.is_some() || !self.future_fields.is_empty()
    }
}

impl Serialize for PaneRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(3 + self.future_fields.len()))?;
        map.serialize_entry("id", &self.id)?;
        map.serialize_entry("kind", &self.kind)?;
        if let Some(raw) = &self.raw_state {
            map.serialize_entry("state", raw)?;
        } else {
            map.serialize_entry("state", &self.state)?;
        }
        for (name, value) in &self.future_fields {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for PaneRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PaneRecordVisitor;

        impl<'de> Visitor<'de> for PaneRecordVisitor {
            type Value = PaneRecord;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a pane record")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut id = None;
                let mut kind = None;
                let mut raw_state: Option<Box<RawValue>> = None;
                let mut future_fields = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "id" => {
                            if id.is_some() {
                                return Err(serde::de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "state" => {
                            if raw_state.is_some() {
                                return Err(serde::de::Error::duplicate_field("state"));
                            }
                            raw_state = Some(map.next_value()?);
                        }
                        _ => future_fields.push((name, map.next_value()?)),
                    }
                }
                let raw_state = raw_state.unwrap_or_else(|| {
                    RawValue::from_string("null".into()).expect("valid null JSON")
                });
                let state =
                    serde_json::from_str(raw_state.get()).map_err(serde::de::Error::custom)?;
                Ok(PaneRecord {
                    id: id.ok_or_else(|| serde::de::Error::missing_field("id"))?,
                    kind: kind.ok_or_else(|| serde::de::Error::missing_field("kind"))?,
                    state,
                    raw_state: Some(raw_state),
                    future_fields,
                })
            }
        }

        deserializer.deserialize_map(PaneRecordVisitor)
    }
}

/// Opaque persistent identity, distinct from the mutable filename and any live slot.
/// This is public metadata, not a capability. Only canonical 128-bit values are valid.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct SessionId(String);

impl SessionId {
    pub fn generate() -> Self {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).expect("OS randomness for session identity");
        Self(format!("{:032x}", u128::from_be_bytes(bytes)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(Self(value))
        } else {
            Err("invalid session id")
        }
    }
}

/// A saved session: workspace layout plus pane records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionFile {
    /// Format version, always [`SESSION_VERSION`] when written.
    pub version: u32,
    /// Absent on legacy files and snapshots not bound to a storage owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Old name only for a pre-ID encrypted checkpoint awaiting review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_draft_name: Option<String>,
    /// Tabs with their layouts and docks.
    pub tabs: Vec<Tab>,
    /// Active tab index.
    pub active: usize,
    /// Dock sizes.
    pub docks: DockSizes,
    /// Pane id counter at save time.
    pub next_pane: u64,
    /// Every pane, including docked ones.
    pub panes: Vec<PaneRecord>,
    /// Where the workspace lives. Absent in sessions from before remote workspaces, which are
    /// local; left out when local, so those files read the same in older builds.
    #[serde(default, skip_serializing_if = "WorkspaceTarget::is_local")]
    pub target: WorkspaceTarget,
    /// The remote workspace that was open over this (local) session, to open again at the next
    /// start, with its terminals on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopen: Option<RemoteReopen>,
    /// The boxes of the top row's launchers that keep their panes between sessions (the DB
    /// box's consoles), by launcher name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boxes: Vec<BoxRecord>,
}

/// A launcher's box as saved: its name (`db`), its layout and its focused pane.
/// Unknown future field values loaded from JSON are retained verbatim.
#[derive(Debug, Clone)]
pub struct BoxRecord {
    pub name: String,
    pub layout: Layout,
    pub focus: PaneId,
    future_fields: Vec<(String, Box<RawValue>)>,
}

impl BoxRecord {
    pub fn new(name: String, layout: Layout, focus: PaneId) -> Self {
        Self {
            name,
            layout,
            focus,
            future_fields: Vec::new(),
        }
    }

    pub fn has_opaque_json(&self) -> bool {
        !self.future_fields.is_empty()
    }
}

impl PartialEq for BoxRecord {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.layout == other.layout
            && self.focus == other.focus
            && self.future_fields.len() == other.future_fields.len()
            && self.future_fields.iter().zip(&other.future_fields).all(
                |((left_name, left), (right_name, right))| {
                    left_name == right_name && left.get() == right.get()
                },
            )
    }
}

impl Serialize for BoxRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(3 + self.future_fields.len()))?;
        map.serialize_entry("name", &self.name)?;
        map.serialize_entry("layout", &self.layout)?;
        map.serialize_entry("focus", &self.focus)?;
        for (name, value) in &self.future_fields {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for BoxRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BoxRecordVisitor;

        impl<'de> Visitor<'de> for BoxRecordVisitor {
            type Value = BoxRecord;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a launcher box record")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut name = None;
                let mut layout = None;
                let mut focus = None;
                let mut future_fields = Vec::new();
                while let Some(field) = map.next_key::<String>()? {
                    match field.as_str() {
                        "name" => name = Some(map.next_value()?),
                        "layout" => layout = Some(map.next_value()?),
                        "focus" => focus = Some(map.next_value()?),
                        _ => future_fields.push((field, map.next_value()?)),
                    }
                }
                Ok(BoxRecord {
                    name: name.ok_or_else(|| serde::de::Error::missing_field("name"))?,
                    layout: layout.ok_or_else(|| serde::de::Error::missing_field("layout"))?,
                    focus: focus.ok_or_else(|| serde::de::Error::missing_field("focus"))?,
                    future_fields,
                })
            }
        }

        deserializer.deserialize_map(BoxRecordVisitor)
    }
}

/// A remote workspace to open again at start: what `remote open <target> <root>` opens, and the
/// terminals on the host to reattach (by the extra part of their names; empty for the first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteReopen {
    pub target: String,
    pub root: String,
    #[serde(default)]
    pub terminals: Vec<String>,
}

impl SessionFile {
    /// Captures a workspace and its pane records.
    pub fn capture(ws: &Workspace, panes: Vec<PaneRecord>) -> Self {
        SessionFile {
            version: SESSION_VERSION,
            session_id: None,
            legacy_draft_name: None,
            tabs: ws.tabs.clone(),
            active: ws.active,
            docks: ws.docks,
            next_pane: ws.next_pane,
            panes,
            target: ws.target.clone(),
            reopen: None,
            boxes: Vec::new(),
        }
    }

    /// Rebuilds a workspace from the saved parts. The active index is clamped and a hidden
    /// active tab is replaced by the first visible one; the id counter stays above every
    /// id in use.
    pub fn into_parts(self) -> (Workspace, Vec<PaneRecord>) {
        let mut ws = Workspace::new(self.tabs);
        ws.docks = self.docks;
        ws.target = self.target;
        ws.active = self.active.min(ws.tabs.len() - 1);
        if ws.tabs[ws.active].hidden {
            if let Some(first) = ws.visible_indices().first() {
                ws.active = *first;
            }
        }
        let max_pane = self.panes.iter().map(|p| p.id.0).max().unwrap_or(0);
        ws.next_pane = ws.next_pane.max(self.next_pane).max(max_pane + 1);
        (ws, self.panes)
    }
}

/// Whether `name` is a portable session file stem. Besides limiting characters, this rejects
/// names Windows cannot create (`CON`, `NUL`, `COM1`, and so on) and trailing dots.
pub fn valid_session_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let numbered_device = |prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
    };
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !numbered_device("COM")
        && !numbered_device("LPT")
}

/// `<data dir>/sessions/<name>.json`, with the data dir from [`crate::config::data_dir`].
/// Returns `None` if there is no home directory or the name is not a portable plain file name.
pub fn session_path(name: &str) -> Option<PathBuf> {
    if !valid_session_name(name) {
        return None;
    }
    Some(
        crate::config::data_dir()?
            .join("sessions")
            .join(format!("{name}.json")),
    )
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// How an atomic file write commits its temporary sibling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicWrite {
    /// Replace an existing destination atomically.
    Replace,
}

/// Writes bytes through a unique temporary sibling and commits them atomically.
pub fn atomic_write(path: &Path, bytes: &[u8], mode: AtomicWrite) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("robotou");
    let mut temporary = None;
    for _ in 0..100 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{stem}.{}.{}.tmp", std::process::id(), sequence));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temporary = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let (temporary, mut file) = temporary.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "cannot create a unique temporary file",
        )
    })?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        match mode {
            AtomicWrite::Replace => fs::rename(&temporary, path),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Writes a session as pretty JSON using an atomic replacement.
pub fn save_session(path: &Path, file: &SessionFile) -> Result<(), SessionError> {
    let json = serde_json::to_string_pretty(file)?;
    atomic_write(path, json.as_bytes(), AtomicWrite::Replace)?;
    Ok(())
}

/// Reads a session file. Fails if the version is not [`SESSION_VERSION`].
pub fn load_session(path: &Path) -> Result<SessionFile, SessionError> {
    let text = fs::read_to_string(path)?;
    let file: SessionFile = serde_json::from_str(&text)?;
    if file.version != SESSION_VERSION {
        return Err(SessionError::UnsupportedVersion(file.version));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::SplitDir;

    fn sample() -> SessionFile {
        let mut ws = Workspace::default_tabs();
        let notes = ws.alloc_pane_id();
        ws.tabs.push(crate::workspace::Tab::new("notes", notes));
        let extra = ws.alloc_pane_id();
        let first = ws.tabs[0].layout.pane_ids()[0];
        ws.tabs[0].layout.split(first, SplitDir::Right, extra);
        ws.tabs[0].focus = extra;
        ws.tabs[0].docks.agent = false;
        ws.active = 1;
        let panes = vec![
            PaneRecord::new(
                first,
                PaneKind::Editor,
                serde_json::json!({ "path": "src/main.rs", "cursor": [3, 4] }),
            ),
            PaneRecord::new(
                extra,
                PaneKind::Placeholder("sql".into()),
                serde_json::Value::Null,
            ),
        ];
        SessionFile::capture(&ws, panes)
    }

    #[test]
    fn legacy_snapshots_are_read_only_until_the_owner_supplies_an_id() {
        let mut file = sample();
        let legacy = serde_json::to_string(&file).unwrap();
        assert!(!legacy.contains("session_id"));
        assert!(serde_json::from_str::<SessionFile>(&legacy)
            .unwrap()
            .session_id
            .is_none());
        let id = SessionId::generate();
        assert_ne!(id, SessionId::generate());
        file.session_id = Some(id.clone());
        let mut json = serde_json::to_value(&file).unwrap();
        assert_eq!(json["session_id"], id.as_str());
        assert_eq!(
            serde_json::from_value::<SessionFile>(json.clone())
                .unwrap()
                .session_id,
            Some(id)
        );
        for bad in [
            "",
            "../A",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "0123456789abcdef0123456789abcdeg",
        ] {
            json["session_id"] = bad.into();
            assert!(serde_json::from_value::<SessionFile>(json.clone()).is_err());
        }
    }

    #[test]
    fn json_round_trip_keeps_everything() {
        let file = sample();
        let json = serde_json::to_string(&file).unwrap();
        let back: SessionFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, file);
        assert_eq!(back.version, SESSION_VERSION);
    }

    #[test]
    fn target_is_local_when_absent_and_left_out_when_local() {
        let file = sample();
        let mut json = serde_json::to_value(&file).unwrap();
        assert!(
            json.get("target").is_none(),
            "a local session is written as before remote workspaces"
        );
        json.as_object_mut().unwrap().remove("target");
        let back: SessionFile = serde_json::from_value(json).unwrap();
        assert_eq!(back.target, WorkspaceTarget::Local);
    }

    #[test]
    fn ssh_target_round_trips_into_the_workspace() {
        let mut file = sample();
        file.target = WorkspaceTarget::Ssh {
            host: "deb@dev".into(),
            root: "/home/deb/project".into(),
        };
        let json = serde_json::to_value(&file).unwrap();
        assert_eq!(
            json["target"],
            serde_json::json!({ "kind": "ssh", "host": "deb@dev", "root": "/home/deb/project" })
        );
        let back: SessionFile = serde_json::from_value(json).unwrap();
        let (ws, _) = back.into_parts();
        assert_eq!(ws.target.label(), "ssh deb@dev:/home/deb/project");
        assert!(!ws.target.is_local());
    }

    #[test]
    fn into_parts_restores_workspace() {
        let file = sample();
        let (ws, panes) = file.clone().into_parts();
        assert_eq!(ws.active, 1);
        assert!(!ws.tabs[0].docks.agent);
        assert_eq!(ws.tabs[0].layout, file.tabs[0].layout);
        assert_eq!(panes, file.panes);
        // Above the tabs' panes and the split.
        assert!(ws.next_pane > 3);
    }

    #[test]
    fn into_parts_clamps_bad_active_index() {
        let mut file = sample();
        file.active = 99;
        // Clamped to the last tab, which is hidden: the first visible one instead.
        let last = file.tabs.len() - 1;
        file.tabs[last].hidden = true;
        let (ws, _) = file.into_parts();
        assert_eq!(ws.active, 0);
    }

    #[test]
    fn save_and_load_in_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("work.json");
        let file = sample();
        save_session(&path, &file).unwrap();
        assert_eq!(load_session(&path).unwrap(), file);

        let mut wrong = file.clone();
        wrong.version = 99;
        save_session(&path, &wrong).unwrap();
        assert!(matches!(
            load_session(&path),
            Err(SessionError::UnsupportedVersion(99))
        ));
    }

    #[test]
    fn atomic_replace_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("value");
        atomic_write(&path, b"first", AtomicWrite::Replace).unwrap();
        atomic_write(&path, b"second", AtomicWrite::Replace).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
    }

    #[test]
    fn session_path_uses_sessions_folder_and_rejects_bad_names() {
        let path = session_path("work").expect("home dir available");
        assert!(path.ends_with(Path::new("sessions").join("work.json")));
        assert!(session_path("../escape").is_none());
        assert!(session_path("a/b").is_none());
        assert!(session_path("").is_none());
        assert!(session_path(".hidden").is_none());
        assert!(session_path("trailing.").is_none());
        assert!(session_path("CON").is_none());
        assert!(session_path("com1.log").is_none());
        assert!(session_path("lpt9").is_none());
        assert!(session_path("com10").is_some());
    }
}
