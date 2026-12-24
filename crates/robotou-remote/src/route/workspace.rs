//! Keep overrides separate from the original client-wide policy. The typed
//! path must resolve before the first network connection, even for ~/ paths.
use std::fs::{self, File};
use std::io;
use std::path::Path;

use robotou_core::session::{atomic_write, AtomicWrite};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{read_policy, root, valid_selection};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    destination: String,
    ids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    ids: Vec<String>,
    names: Vec<String>,
}

const FILE: &str = "workspaces.json";

// A concurrent fork can briefly hold another descriptor for the same open
// file. Release the advisory lock explicitly on success and on early returns.
struct WorkspaceLock(File);

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn read(dir: &Path) -> io::Result<Vec<Entry>> {
    let bytes = match fs::read(dir.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
    if entries.iter().any(|e| {
        e.ids.is_empty()
            || e.names.is_empty()
            || !valid_selection(&e.names)
            || e.ids
                .iter()
                .any(|s| s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()))
    }) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(entries)
}

impl Workspace {
    pub fn new(destination: &str, key: &str, path: &str) -> Self {
        let mut scope = Self {
            destination: destination.to_owned(),
            ids: Vec::new(),
        };
        scope.add_path(key, path);
        scope
    }

    // Save the absolute and home-relative forms together so a restored
    // session and a fresh command-line open resolve to the same restriction.
    pub fn add_path(&mut self, key: &str, path: &str) {
        let id = format!("{:x}", Sha256::digest(format!("{key}\0{path}")));
        if !self.ids.contains(&id) {
            self.ids.push(id);
        }
    }

    pub fn matches(&self, destination: &str) -> bool {
        self.destination == destination
    }

    fn overlaps(&self, ids: &[String]) -> bool {
        ids.iter().any(|id| self.ids.contains(id))
    }

    pub fn same_folder(&self, other: &Self) -> bool {
        self.destination == other.destination && self.overlaps(&other.ids)
    }

    fn load_at(&self, dir: &Path) -> io::Result<Option<Vec<String>>> {
        Ok(read(dir)?
            .into_iter()
            .find(|e| self.overlaps(&e.ids))
            .map(|e| e.names))
    }

    pub fn selected(&self) -> io::Result<Option<Vec<String>>> {
        self.load_at(&root()?)
    }

    /// An empty selection restores inheritance. It must never bypass a
    /// client-wide VPN restriction by silently falling back to an unbound socket.
    pub fn save(&self, names: &[String]) -> io::Result<()> {
        self.save_at(&root()?, names)
    }

    fn save_at(&self, dir: &Path, names: &[String]) -> io::Result<()> {
        if !valid_selection(names) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::create_dir_all(dir)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("workspaces.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        let _guard = WorkspaceLock(lock);
        let mut entries = read(dir)?;
        let mut ids = self.ids.clone();
        entries.retain(|e| {
            if !self.overlaps(&e.ids) {
                return true;
            }
            ids.extend(e.ids.iter().cloned());
            false
        });
        if !names.is_empty() {
            ids.sort();
            ids.dedup();
            entries.push(Entry {
                ids,
                names: names.to_vec(),
            });
        }
        atomic_write(
            &dir.join(FILE),
            &serde_json::to_vec(&entries)?,
            AtomicWrite::Replace,
        )
    }
}

pub(super) fn effective(
    dir: &Path,
    scope: Option<&Workspace>,
    destination: &str,
) -> io::Result<Vec<String>> {
    if let Some(scope) = scope.filter(|s| s.matches(destination)) {
        if let Some(names) = scope.load_at(dir)? {
            return Ok(names);
        }
    }
    read_policy(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_host_separate_folders_absolute_and_relative_restore() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(d.join(super::super::POLICY), r#"["vpn0"]"#).unwrap();
        let mut one = Workspace::new("dev", "studio", "/home/u/project");
        one.add_path("studio", "~/project");
        let relative = Workspace::new("dev", "studio", "~/project");
        let two = Workspace::new("dev", "studio", "/home/u/other");
        let other = Workspace::new("dev", "different-profile", "~/project");
        let route = |scope: &Workspace| effective(d, Some(scope), "dev").unwrap();
        assert_eq!(route(&one), ["vpn0"]);
        one.save_at(d, &["wlan0".into(), "eno1".into()]).unwrap();
        assert_eq!(route(&relative), ["wlan0", "eno1"]);
        assert_eq!(route(&two), ["vpn0"]);
        assert_eq!(route(&other), ["vpn0"]);
        assert_eq!(effective(d, Some(&one), "newhost").unwrap(), ["vpn0"]);
        two.save_at(d, &["wg0".into()]).unwrap();
        relative.save_at(d, &["eth0".into()]).unwrap();
        assert_eq!(route(&one), ["eth0"]);
        relative.save_at(d, &[]).unwrap();
        assert_eq!(route(&one), ["vpn0"]);
        assert_eq!(route(&two), ["wg0"]);
        assert_eq!(read_policy(d).unwrap(), ["vpn0"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_duplicate_descriptor_cannot_extend_a_completed_save_lock() {
        let temp = tempfile::tempdir().unwrap();
        let file = File::create(temp.path().join("workspaces.lock")).unwrap();
        file.try_lock().unwrap();
        let inherited = file.try_clone().unwrap();
        let guard = WorkspaceLock(file);
        let scope = Workspace::new("server", "server", "/src");
        assert_eq!(
            scope.save_at(temp.path(), &[]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(guard);
        scope.save_at(temp.path(), &["vpn0".into()]).unwrap();
        drop(inherited);
        assert_eq!(scope.load_at(temp.path()).unwrap().unwrap(), ["vpn0"]);
    }

    #[test]
    fn invalid_scope_file_or_concurrent_edit_cannot_erase_restrictions() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let scope = Workspace::new("server", "server", "/src");
        scope.save_at(dir, &["vpn0".into()]).unwrap();
        let guard = File::open(dir.join("workspaces.lock")).unwrap();
        guard.try_lock().unwrap();
        assert!(scope.save_at(dir, &[]).is_err());
        assert_eq!(scope.load_at(dir).unwrap().unwrap(), ["vpn0"]);
        drop(guard);
        for text in ["{", r#"[{"ids":[],"names":[]}]"#] {
            fs::write(dir.join(FILE), text).unwrap();
            assert!(effective(dir, Some(&scope), "server").is_err());
            assert!(scope.save_at(dir, &[]).is_err());
            assert_eq!(fs::read_to_string(dir.join(FILE)).unwrap(), text);
        }
    }
}
