//! Optional Web Mail signatures. Keep preferences separate from both the
//! disposable offline cache and the account vault written by other clients.
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use robotou_mail::offline::Owner;
use robotou_otp::{ente, Keyring};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const PURPOSE: &str = "robotou/mail/signatures/v1";
const MAX_FILE: u64 = 1024 * 1024;
pub(crate) const MAX_CHARS: usize = 2048;

#[derive(Serialize, Deserialize)]
struct Signatures {
    purpose: String,
    vault: PathBuf,
    entries: Vec<(Owner, String)>,
}

/// None reads, an empty replacement removes. Fail closed on a foreign or
/// unreadable file. Never hold the keyring mutex during file operations.
pub(crate) fn access(
    vault: &Path,
    ring: &Keyring,
    generation: u64,
    owner: Owner,
    replace: Option<&str>,
) -> Option<String> {
    let mut path = vault.as_os_str().to_owned();
    path.push(".signatures");
    let path = PathBuf::from(path);
    let valid = || ring.is_generation_unlocked(generation);
    if !valid() || replace.is_some_and(|s| s.chars().count() > MAX_CHARS) {
        return None;
    }
    let _lock = if replace.is_some() {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("signatures.lock"))
            .ok()?;
        lock.try_lock().ok()?;
        Some(lock)
    } else {
        None
    };
    let (unlocked, current) = ring.get();
    if current != generation {
        return None;
    }
    let key = unlocked?.key;
    let mut store = match File::open(&path) {
        Ok(file) => {
            let mut sealed = String::new();
            file.take(MAX_FILE + 1).read_to_string(&mut sealed).ok()?;
            if sealed.len() as u64 > MAX_FILE {
                return None;
            }
            let plain =
                ente::open_with_key(sealed.strip_prefix("RTO-SIGNATURES-1\n")?, &key).ok()?;
            let data: Signatures = serde_json::from_str(&plain).ok()?;
            if data.vault != vault || data.purpose != PURPOSE {
                return None;
            }
            data
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Signatures {
            purpose: PURPOSE.into(),
            vault: vault.into(),
            entries: vec![],
        },
        Err(_) => return None,
    };
    let previous = store
        .entries
        .iter()
        .find(|(o, _)| o == &owner)
        .map_or("", |(_, s)| s.as_str());
    let Some(value) = replace.filter(|s| *s != previous) else {
        return valid().then(|| previous.to_owned());
    };
    store.entries.retain(|(o, _)| o != &owner);
    if !value.is_empty() {
        store.entries.push((owner, value.to_owned()));
    }
    let plain = Zeroizing::new(serde_json::to_vec(&store).ok()?);
    let sealed = format!("RTO-SIGNATURES-1\n{}", key.seal(&plain));
    if sealed.len() as u64 > MAX_FILE {
        return None;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
    tmp.write_all(sealed.as_bytes()).ok()?;
    tmp.as_file().sync_all().ok()?;
    if !valid() {
        return None;
    }
    tmp.persist(path).ok()?;
    valid().then(|| value.to_owned())
}
