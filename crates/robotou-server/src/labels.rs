//! Private display names for a workspace's kept terminals. Never write to a
//! client-supplied working directory or use an attach name as a path.
use crate::place::Place;
use robotou_core::session::{atomic_write, AtomicWrite};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) fn valid(label: &str) -> bool {
    label.encode_utf16().count() <= 64
        && !label.chars().any(|c| c.is_control()
            || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}'))
}

fn path(place: &Place, cwd: &Path, name: &str, create: bool) -> io::Result<PathBuf> {
    let dir = place.dir().join("workspace-labels-v1");
    if create {
        match std::fs::create_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            other => other?,
        }
    }
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("invalid workspace label directory"));
    }
    let mut key = Sha256::new();
    let root = cwd.to_string_lossy();
    key.update((root.len() as u64).to_be_bytes());
    key.update(root.as_bytes());
    key.update(name.as_bytes());
    Ok(dir.join(format!("{:x}", key.finalize())))
}

pub(super) fn load(place: &Place, cwd: &Path, name: &str) -> Option<String> {
    let file = path(place, cwd, name, false).ok()?;
    if !file.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(file)
        .ok()?
        .take(257)
        .read_to_string(&mut text)
        .ok()?;
    valid(&text).then_some(text)
}

pub(super) fn save(place: &Place, cwd: &Path, name: &str, label: &str) -> io::Result<()> {
    if label.is_empty() {
        match path(place, cwd, name, false).and_then(std::fs::remove_file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    } else {
        let file = path(place, cwd, name, true)?;
        atomic_write(&file, label.as_bytes(), AtomicWrite::Replace)
    }
}
