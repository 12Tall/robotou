//! Publish complete ciphertext before adding its opaque ID to the catalog.
//! Sweep only our own unreferenced ciphertext under the catalog write lock.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::fs::File;

pub const MAX_RAW: usize = 12 * 1024 * 1024;
pub const CACHE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SEALED: u64 = 24 * 1024 * 1024;
const PREFIX: &str = "RTO-MIME-1\n";

#[derive(Serialize, Deserialize)]
pub(super) struct Blob {
    id: String,
    bytes: u64,
    saved: i64,
    pub names: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    purpose: String,
    vault: PathBuf,
    id: String,
    owner: Owner,
    message: Identity,
    data: String,
}
const PURPOSE: &str = "robotou/mail/offline/mime/v1";

fn directory(path: &Path) -> Option<PathBuf> {
    let dir = path.with_extension("offline.parts");
    if !dir.try_exists().ok()? {
        std::fs::create_dir(&dir).ok()?;
    }
    dir.symlink_metadata().ok()?.is_dir().then_some(dir)
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

impl Store {
    fn row(&mut self, owner: &Owner, message: &Identity) -> Option<&mut Row> {
        if message.uid == 0 || message.epoch == 0 || !self.enabled.contains(owner) {
            return None;
        }
        self.folders
            .iter_mut()
            .find(|f| &f.owner == owner && f.name == message.folder && f.epoch == message.epoch)?
            .rows
            .iter_mut()
            .find(|r| r.summary.uid == message.uid)
    }

    pub(super) fn keep(
        &mut self,
        path: &Path,
        key: &SealKey,
        owner: &Owner,
        message: Identity,
        raw: Vec<u8>,
    ) -> Option<()> {
        if raw.is_empty() || raw.len() > MAX_RAW {
            return None;
        }
        self.row(owner, &message)?;
        let parsed = crate::message::parse(&raw);
        let names: Vec<_> = parsed.attachments.iter().map(|a| a.name.clone()).collect();
        if names.len() > 256 || names.iter().map(String::len).sum::<usize>() > 32768 {
            return None;
        }
        let dir = directory(path)?;
        let id = robotou_core::capability::random_text(24);
        let record = Payload {
            purpose: PURPOSE.into(),
            vault: self.vault.clone(),
            owner: owner.clone(),
            message,
            id: id.clone(),
            data: STANDARD.encode(&raw),
        };
        let plain = Zeroizing::new(serde_json::to_vec(&record).ok()?);
        let sealed = format!("{PREFIX}{}", key.seal(&plain));
        let bytes = sealed.len() as u64;
        if bytes > MAX_SEALED {
            return None;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&dir).ok()?;
        tmp.write_all(sealed.as_bytes()).ok()?;
        tmp.as_file().sync_all().ok()?;
        tmp.persist_noclobber(dir.join(format!("{id}.seal"))).ok()?;
        let row = self.row(owner, &record.message)?;
        row.set_body(Body::new(&parsed));
        row.blob = Some(Blob {
            id,
            bytes,
            saved: chrono::Utc::now().timestamp_millis(),
            names,
        });
        self.trim_blobs(CACHE_BYTES - MAX_FILE);
        Some(())
    }

    pub(super) fn raw(
        &mut self,
        path: &Path,
        key: &SealKey,
        owner: &Owner,
        message: &Identity,
    ) -> Option<Vec<u8>> {
        let blob = self.row(owner, message)?.blob.as_ref()?;
        if !valid_id(&blob.id) || blob.bytes > MAX_SEALED {
            return None;
        }
        let file = directory(path)?.join(format!("{}.seal", blob.id));
        if !file.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut sealed = String::new();
        File::open(file)
            .ok()?
            .take(MAX_SEALED + 1)
            .read_to_string(&mut sealed)
            .ok()?;
        if sealed.len() as u64 != blob.bytes {
            return None;
        }
        let plain = ente::open_with_key(sealed.strip_prefix(PREFIX)?, key).ok()?;
        let record: Payload = serde_json::from_str(&plain).ok()?;
        if record.purpose != PURPOSE
            || record.id != blob.id
            || &record.owner != owner
            || &record.message != message
            || record.vault != self.vault
            || record.data.len() > MAX_RAW.div_ceil(3) * 4
        {
            return None;
        }
        STANDARD.decode(record.data).ok()
    }

    pub(super) fn blob_bytes(&self) -> u64 {
        self.folders
            .iter()
            .flat_map(|f| &f.rows)
            .filter_map(|r| r.blob.as_ref())
            .map(|b| b.bytes)
            .sum()
    }

    pub(super) fn trim_blobs(&mut self, limit: u64) {
        let mut used = self.blob_bytes();
        if used <= limit {
            return;
        }
        let mut rows: Vec<_> = self
            .folders
            .iter_mut()
            .flat_map(|f| &mut f.rows)
            .filter(|r| r.blob.is_some())
            .collect();
        rows.sort_by_key(|r| r.blob.as_ref().map(|b| b.saved));
        for row in rows {
            if used <= limit {
                break;
            }
            if let Some(b) = row.blob.take() {
                used = used.saturating_sub(b.bytes);
            }
        }
    }

    pub(super) fn sweep(&self, path: &Path) -> Option<()> {
        let dir = path.with_extension("offline.parts");
        if !dir.try_exists().ok()? {
            return Some(());
        }
        let dir = directory(path)?;
        let live: HashSet<_> = self
            .folders
            .iter()
            .flat_map(|f| &f.rows)
            .filter_map(|r| Some(r.blob.as_ref()?.id.as_str()))
            .collect();
        for entry in dir.read_dir().ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".seal")) {
                if valid_id(id) && !live.contains(id) && entry.file_type().ok()?.is_file() {
                    std::fs::remove_file(entry.path()).ok()?;
                }
            }
        }
        Some(())
    }
}
