//! SSH hand-off. Only portable editor positions are persisted, never buffers,
//! local cache paths, shell commands, plugin state or connection settings.
use crate::Place;
use robotou_core::layout::{SplitDir, MAX_RATIO, MIN_RATIO};
use robotou_core::session::{atomic_write, AtomicWrite};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{self, Read};
use std::path::Path;

const MAX_BYTES: usize = 64 * 1024;
pub const HISTORY_LIMIT: usize = 8;
static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub saved_at: u64,
    pub snapshot: Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub view: View,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum View {
    Split {
        dir: SplitDir,
        ratio: u16,
        a: Box<View>,
        b: Box<View>,
    },
    Leaf {
        groups: Vec<Group>,
        active: usize,
        focused: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub files: Vec<Position>,
    pub active: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub path: String,
    pub line: u32,
    pub col: u32,
    pub top: u32,
    pub left: u32,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or oversized workspace layout",
    )
}

impl Snapshot {
    /// Fingerprint of the complete validated view. None denotes an empty slot.
    pub fn revision(&self) -> [u8; 32] {
        Sha256::digest(serde_json::to_vec(self).expect("serializable editor positions")).into()
    }

    /// Validate both ends, including layouts loaded from a previous server process.
    pub fn paths(&self) -> io::Result<Vec<&str>> {
        fn visit<'a>(node: &'a View, depth: usize, paths: &mut Vec<&'a str>) -> io::Result<()> {
            if depth > 8 {
                return Err(invalid());
            }
            match node {
                View::Split { ratio, a, b, .. } => {
                    if !(MIN_RATIO..=MAX_RATIO).contains(&(*ratio as f32 / 1000.0)) {
                        return Err(invalid());
                    }
                    visit(a, depth + 1, paths)?;
                    visit(b, depth + 1, paths)?;
                }
                View::Leaf { groups, active, .. } => {
                    if *active >= groups.len() {
                        return Err(invalid());
                    }
                    for group in groups {
                        if group.active >= group.files.len() {
                            return Err(invalid());
                        }
                        for file in &group.files {
                            crate::collab::validate_path(&file.path)?;
                            if file.path.contains(':') || paths.len() >= 32 {
                                return Err(invalid());
                            }
                            paths.push(&file.path);
                        }
                    }
                }
            }
            Ok(())
        }
        let mut paths = Vec::new();
        visit(&self.view, 0, &mut paths)?;
        if paths.iter().collect::<HashSet<_>>().len() != paths.len()
            || serde_json::to_vec(self)?.len() > MAX_BYTES
        {
            return Err(invalid());
        }
        Ok(paths)
    }
}

#[cfg(test)]
fn exchange(place: &Place, root: &str, save: Option<Snapshot>) -> io::Result<Option<Snapshot>> {
    exchange_checked(place, root, save, None)
}

/// Conditional writes return the current layout on contention. Only an explicit
/// save may replace a layout the writer has never seen.
pub(crate) fn exchange_checked(
    place: &Place,
    root: &str,
    save: Option<Snapshot>,
    expected: Option<[u8; 32]>,
) -> io::Result<Option<Snapshot>> {
    let path = layout_file(place, root)?;
    if let Some(snapshot) = save {
        let _guard = WRITES
            .lock()
            .map_err(|_| io::Error::other("layout lock unavailable"))?;
        let stored = read_layout(&path)?;
        if let Some(revision) = expected {
            if stored.as_ref().map(Snapshot::revision).unwrap_or_default() != revision {
                return stored
                    .map(Some)
                    .ok_or_else(|| io::ErrorKind::NotFound.into());
            }
        }
        snapshot.paths()?;
        if let Some(previous) = stored {
            if previous == snapshot {
                return Ok(None);
            }
            let mut older = archive(&path)?;
            older.retain(|entry| entry.snapshot != previous && entry.snapshot != snapshot);
            older.insert(0, revision(&path, previous)?);
            older.truncate(HISTORY_LIMIT - 1);
            // Publish the archive first. A crash between replacements can
            // duplicate the latest entry but cannot lose the current layout.
            atomic_write(
                &path.with_extension("history"),
                &serde_json::to_vec(&older)?,
                AtomicWrite::Replace,
            )?;
        }
        atomic_write(&path, &serde_json::to_vec(&snapshot)?, AtomicWrite::Replace)?;
        return Ok(None);
    }
    read_layout(&path)
}

pub(crate) fn canonical_root(root: &str) -> io::Result<String> {
    let invalid_root = || io::Error::new(io::ErrorKind::InvalidData, "invalid workspace root");
    let root = Path::new(root);
    if !root.is_absolute()
        || root
            .components()
            .any(|p| p == std::path::Component::ParentDir)
    {
        return Err(invalid_root());
    }
    let root = root.canonicalize()?;
    if !root.is_dir() {
        return Err(invalid_root());
    }
    root.into_os_string()
        .into_string()
        .map_err(|_| invalid_root())
}

pub(crate) fn workspace_id(root: &str) -> String {
    format!("{:x}", Sha256::digest(root.as_bytes()))
}

fn layout_file(place: &Place, root: &str) -> io::Result<std::path::PathBuf> {
    let key = workspace_id(&canonical_root(root)?);
    // The server owns this private directory. Never write into the project itself.
    let path = place.dir().join(format!("workspace-layout-v1-{key}.json"));
    Ok(path)
}

fn revision(path: &Path, snapshot: Snapshot) -> io::Result<Revision> {
    let saved_at = path
        .metadata()?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(Revision { saved_at, snapshot })
}

fn archive(path: &Path) -> io::Result<Vec<Revision>> {
    let file = path.with_extension("history");
    const LIMIT: u64 = (HISTORY_LIMIT * MAX_BYTES) as u64;
    match file.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
        Ok(m) if !m.is_file() || m.len() > LIMIT => return Err(invalid()),
        Ok(_) => {}
    }
    let entries: Vec<Revision> =
        serde_json::from_reader(std::fs::File::open(file)?.take(LIMIT + 1))?;
    if entries.len() >= HISTORY_LIMIT {
        return Err(invalid());
    }
    for entry in &entries {
        entry.snapshot.paths()?;
    }
    Ok(entries)
}

pub(crate) fn history(place: &Place, root: &str) -> io::Result<Vec<Revision>> {
    let path = layout_file(place, root)?;
    let _guard = WRITES
        .lock()
        .map_err(|_| io::Error::other("layout lock unavailable"))?;
    let Some(current) = read_layout(&path)? else {
        return Ok(Vec::new());
    };
    let mut older = archive(&path)?;
    older.retain(|entry| entry.snapshot != current);
    older.insert(0, revision(&path, current)?);
    Ok(older)
}

fn read_layout(path: &Path) -> io::Result<Option<Snapshot>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(m) if !m.is_file() || m.len() > MAX_BYTES as u64 => return Err(invalid()),
        Ok(_) => {}
    }
    let snapshot: Snapshot =
        serde_json::from_reader(std::fs::File::open(path)?.take(MAX_BYTES as u64 + 1))?;
    snapshot.paths()?;
    Ok(Some(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(name: &str) -> Snapshot {
        Snapshot {
            view: View::Leaf {
                groups: vec![Group {
                    files: vec![Position {
                        path: name.into(),
                        line: 2,
                        col: 3,
                        top: 1,
                        left: 0,
                    }],
                    active: 0,
                }],
                active: 0,
                focused: true,
            },
        }
    }

    #[test]
    fn layouts_are_private_to_the_server_and_canonical_project_and_survive_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        let first = tmp.path().join("one");
        let second = tmp.path().join("two");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let snapshot = layout("sub/文件.rs");
        exchange(
            &Place::at(&run),
            first.to_str().unwrap(),
            Some(snapshot.clone()),
        )
        .unwrap();
        assert_eq!(std::fs::read_dir(&first).unwrap().count(), 0);
        assert_eq!(
            exchange(&Place::at(&run), second.to_str().unwrap(), None).unwrap(),
            None
        );
        assert_eq!(
            exchange(
                &Place::at(tmp.path().join("another")),
                first.to_str().unwrap(),
                None
            )
            .unwrap(),
            None
        );
        assert_eq!(
            exchange(&Place::at(&run), first.join(".").to_str().unwrap(), None).unwrap(),
            Some(snapshot)
        );
    }

    #[test]
    fn stale_devices_cannot_replace_newer_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let place = Place::at(tmp.path().join("run"));
        let root = tmp.path().to_str().unwrap();
        let put =
            |name, rev| exchange_checked(&place, root, Some(layout(name)), Some(rev)).unwrap();
        assert_eq!(put("one", [0; 32]), None);
        assert_eq!(put("two", [0; 32]), Some(layout("one")));
        let previous = layout("one").revision();
        assert_eq!(put("two", previous), None);
        assert_eq!(put("three", previous), Some(layout("two")));
        assert_eq!(exchange(&place, root, None).unwrap(), Some(layout("two")));
    }

    #[test]
    fn history_is_bounded_deduplicated_and_rejects_stale_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let place = Place::at(tmp.path().join("run"));
        let root = tmp.path().to_str().unwrap();
        for n in 0..12 {
            exchange(&place, root, Some(layout(&format!("{n}.txt")))).unwrap();
        }
        let before = history(&place, root).unwrap();
        assert_eq!(before.len(), 8);
        assert_eq!(before[0].snapshot, layout("11.txt"));
        assert_eq!(before[7].snapshot, layout("4.txt"));
        exchange(&place, root, Some(layout("11.txt"))).unwrap();
        exchange_checked(&place, root, Some(layout("lost.txt")), Some([0; 32])).unwrap();
        assert_eq!(history(&place, root).unwrap(), before);
        exchange(&place, root, Some(layout("7.txt"))).unwrap();
        let entries = history(&place, root).unwrap();
        assert_eq!(entries.len(), 8);
        assert_eq!(entries[0].snapshot, layout("7.txt"));
        assert_eq!(entries[1].snapshot, layout("11.txt"));
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.snapshot == layout("7.txt"))
                .count(),
            1
        );
    }

    #[test]
    fn invalid_layouts_cannot_replace_a_valid_one() {
        let tmp = tempfile::tempdir().unwrap();
        let place = Place::at(tmp.path().join("run"));
        let root = tmp.path().to_str().unwrap();
        let save = |view| exchange(&place, root, Some(view));
        save(layout("ok.rs")).unwrap();
        for name in [
            "",
            "../file",
            "d/../f",
            "/root",
            "d//f",
            "C:/outside",
            "x\\file",
            "a\nb",
        ] {
            assert!(save(layout(name)).is_err(), "{name}");
        }
        let mut bad = layout("a");
        if let View::Leaf { groups, .. } = &mut bad.view {
            groups[0].active = 1;
        }
        assert!(save(bad).is_err());
        assert!(save(Snapshot {
            view: View::Split {
                dir: SplitDir::Right,
                ratio: 900,
                a: Box::new(layout("same").view),
                b: Box::new(layout("same").view)
            }
        })
        .is_err());
        assert_eq!(exchange(&place, root, None).unwrap(), Some(layout("ok.rs")));
    }
}
