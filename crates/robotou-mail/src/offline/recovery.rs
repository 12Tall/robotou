//! Durable edits have their own lock and budget. A stale editor cannot
//! overwrite a newer revision or recreate a deleted record.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::fs::File;
use std::sync::Mutex;

const PREFIX: &str = "RTO-DRAFTS-1\n";
const PURPOSE: &str = "robotou/mail/recovery/v1";
const MAX_FILE: u64 = 48 * 1024 * 1024;
const MAX_ATTACHMENTS: usize = 12 * 1024 * 1024;
static WRITES: Mutex<()> = Mutex::new(());
#[cfg(test)]
thread_local! {static STORAGE_FULL:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};}
#[cfg(test)]
impl Local {
    pub(crate) fn fail_next_write_for_test(&self) {
        STORAGE_FULL.set(true);
    }
}
fn write_sealed(tmp: &mut tempfile::NamedTempFile, sealed: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if STORAGE_FULL.replace(false) {
        tmp.write_all(&sealed.as_bytes()[..8])?;
        return Err(std::io::ErrorKind::StorageFull.into());
    }
    tmp.write_all(sealed.as_bytes())?;
    tmp.as_file().sync_all()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub id: String,
    pub version: u64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Edit {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    pub references: Vec<String>,
    pub in_reply_to: Option<String>,
    pub attachments: Vec<FileData>,
}

#[derive(Serialize, Deserialize)]
pub struct FileData {
    name: String,
    #[serde(default)]
    mime: Option<String>,
    data_base64: String,
}

impl Edit {
    // Local file paths never enter a recovery record or the Web API.
    pub fn capture(d: &crate::Draft) -> Option<Self> {
        let mut edit = Self {
            to: d.to.clone(),
            cc: d.cc.clone(),
            bcc: d.bcc.clone(),
            subject: d.subject.clone(),
            body: d.body.clone(),
            references: d.references.clone(),
            in_reply_to: d.in_reply_to.clone(),
            attachments: vec![],
        };
        let mut left = MAX_ATTACHMENTS;
        for a in &d.inline_attachments {
            left = left.checked_sub(a.bytes.len())?;
            edit.attachments.push(FileData {
                name: a.name.clone(),
                mime: Some(a.mime.clone()),
                data_base64: STANDARD.encode(&a.bytes),
            });
        }
        for path in &d.attachments {
            let meta = path.metadata().ok()?;
            if !meta.is_file() || meta.len() > left as u64 {
                return None;
            }
            let mut bytes = Zeroizing::new(Vec::new());
            File::open(path)
                .ok()?
                .take(left as u64 + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            left = left.checked_sub(bytes.len())?;
            edit.attachments.push(FileData {
                name: path.file_name()?.to_string_lossy().into_owned(),
                mime: None,
                data_base64: STANDARD.encode(&bytes),
            });
        }
        Some(edit)
    }

    pub(crate) fn valid(&self) -> bool {
        if self.attachments.len() > 128
            || self.references.len() > 1024
            || self.body.len() > 2 * 1024 * 1024
        {
            return false;
        }
        let mut left = MAX_ATTACHMENTS;
        for f in &self.attachments {
            if f.name.len() > 1024
                || f.name.chars().any(char::is_control)
                || f.mime
                    .as_deref()
                    .is_some_and(|s| s.len() > 512 || s.chars().any(char::is_control))
                || f.data_base64.len() > left.div_ceil(3) * 4
            {
                return false;
            }
            let Ok(bytes) = STANDARD.decode(&f.data_base64) else {
                return false;
            };
            let Some(remaining) = left.checked_sub(bytes.len()) else {
                return false;
            };
            left = remaining;
        }
        true
    }

    pub fn into_draft(self) -> Option<crate::Draft> {
        let mut draft = crate::Draft {
            to: self.to,
            cc: self.cc,
            bcc: self.bcc,
            subject: self.subject,
            body: self.body,
            references: self.references,
            in_reply_to: self.in_reply_to,
            ..Default::default()
        };
        for a in self.attachments {
            draft.inline_attachments.push(crate::AttachmentData {
                name: a.name,
                mime: a.mime.unwrap_or_else(|| "application/octet-stream".into()),
                bytes: STANDARD.decode(a.data_base64).ok()?,
            });
        }
        Some(draft)
    }
}

#[derive(Serialize)]
pub struct Listing {
    pub date: String,
    pub revision: Revision,
    pub subject: String,
    pub updated: i64,
    pub files: usize,
}

#[derive(Serialize, Deserialize)]
struct Record {
    owner: Owner,
    revision: Revision,
    updated: i64,
    edit: Edit,
}

#[derive(Serialize, Deserialize)]
struct Archive<R> {
    purpose: String,
    vault: PathBuf,
    records: Vec<R>,
}

/// A local handle has no network authority or retained credentials.
pub struct Local {
    pub(crate) feed: crate::sync::Feed,
    pub client: Client,
    pub owner: Owner,
}

impl Local {
    pub fn address(&self) -> &str {
        &self.owner.address
    }

    pub fn drafts(&self) -> Option<Vec<Listing>> {
        self.access(false, |records| {
            Some(
                records
                    .iter()
                    .filter(|r| r.owner == self.owner)
                    .map(|r| Listing {
                        date: chrono::DateTime::from_timestamp(r.updated, 0)
                            .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
                            .unwrap_or_default(),
                        revision: r.revision.clone(),
                        subject: r.edit.subject.clone(),
                        updated: r.updated,
                        files: r.edit.attachments.len(),
                    })
                    .collect(),
            )
        })
    }

    pub fn read(&self, revision: &Revision) -> Option<Edit> {
        self.access(false, |records| {
            let i = records
                .iter()
                .position(|r| r.owner == self.owner && &r.revision == revision)?;
            Some(records.remove(i).edit)
        })
    }

    pub fn discard(&self, revision: &Revision) -> Option<()> {
        self.access(true, |records| {
            let i = records
                .iter()
                .position(|r| r.owner == self.owner && &r.revision == revision)?;
            records.remove(i);
            Some(())
        })
    }

    pub fn save(&self, previous: Option<&Revision>, edit: Edit) -> Option<Revision> {
        if !edit.valid() {
            return None;
        }
        self.access(true, |records| {
            let revision = if let Some(expected) = previous {
                let i = records
                    .iter()
                    .position(|r| r.owner == self.owner && &r.revision == expected)?;
                records.remove(i);
                Revision {
                    id: expected.id.clone(),
                    version: expected.version.checked_add(1)?,
                }
            } else {
                if records.len() >= 64 {
                    return None;
                }
                Revision {
                    id: robotou_core::capability::random_text(18),
                    version: 1,
                }
            };
            records.insert(
                0,
                Record {
                    owner: self.owner.clone(),
                    revision: revision.clone(),
                    updated: chrono::Utc::now().timestamp(),
                    edit,
                },
            );
            Some(revision)
        })
    }

    fn access<T>(
        &self,
        write: bool,
        apply: impl FnOnce(&mut Vec<Record>) -> Option<T>,
    ) -> Option<T> {
        self.records("recovery", PREFIX, PURPOSE, write, apply)
    }

    /// Separate, purpose-bound archives share the same generation checks,
    /// cross-process write lock and atomic replacement as recovery drafts.
    pub(crate) fn records<R: Serialize + serde::de::DeserializeOwned, T>(
        &self,
        suffix: &str,
        prefix: &str,
        purpose: &str,
        write: bool,
        apply: impl FnOnce(&mut Vec<R>) -> Option<T>,
    ) -> Option<T> {
        // Keep room for both the editable attachment data and frozen MIME.
        let max_file = if suffix == "outbox" {
            80 * 1024 * 1024
        } else {
            MAX_FILE
        };
        let client = &self.client;
        let ring = client.ring.upgrade()?;
        let valid = || ring.is_generation_unlocked(client.generation);
        if !valid() {
            return None;
        }
        let _guard = WRITES.lock().ok()?;
        let mut path = client.vault.as_os_str().to_owned();
        path.push(".");
        path.push(suffix);
        let path = PathBuf::from(path);
        let _lock = if write {
            let f = File::options()
                .read(true)
                .write(true)
                .truncate(false)
                .create(true)
                .open(path.with_extension(format!("{suffix}.lock")))
                .ok()?;
            f.try_lock().ok()?;
            Some(f)
        } else {
            None
        };
        let (unlocked, generation) = ring.get();
        if generation != client.generation {
            return None;
        }
        let key = unlocked?.key;
        let mut archive = match File::open(&path) {
            Ok(file) => {
                let mut sealed = String::new();
                file.take(max_file + 1).read_to_string(&mut sealed).ok()?;
                if sealed.len() as u64 > max_file {
                    return None;
                }
                let plain = ente::open_with_key(sealed.strip_prefix(prefix)?, &key).ok()?;
                let archive: Archive<R> = serde_json::from_str(&plain).ok()?;
                if archive.purpose != purpose || archive.vault != client.vault {
                    return None;
                }
                archive
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Archive {
                purpose: purpose.into(),
                vault: client.vault.clone(),
                records: vec![],
            },
            _ => return None,
        };
        let result = apply(&mut archive.records)?;
        if write {
            let plain = Zeroizing::new(serde_json::to_vec(&archive).ok()?);
            if plain.len() as u64 > max_file * 3 / 4 {
                return None;
            }
            let sealed = format!("{prefix}{}", key.seal(&plain));
            if sealed.len() as u64 > max_file {
                return None;
            }
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
            write_sealed(&mut tmp, &sealed).ok()?;
            if !valid() {
                return None;
            }
            tmp.persist(&path).ok()?;
            #[cfg(unix)]
            File::open(path.parent()?).ok()?.sync_all().ok()?;
        }
        valid().then_some(result)
    }
}
