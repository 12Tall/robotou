//! One bounded recovery record per dirty file under the private daemon directory.
//! No workspace file is touched until a client explicitly requests a checked save.
mod sealed;
use super::*;
pub(super) use sealed::Secret;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    key: Key,
    version: Version,
    base: FileVersion,
    text: String,
    cursor: Option<usize>,
    receipts: VecDeque<Receipt>,
    updated: u128,
}

fn path(dir: &Path, key: &Key) -> io::Result<PathBuf> {
    let digest = Sha256::digest(serde_json::to_vec(key)?);
    Ok(dir.join(format!("collab-v1-{digest:x}.json")))
}

fn records(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut complete = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((hash, extension)) = name
            .to_str()
            .and_then(|s| s.strip_prefix("collab-v1-"))
            .and_then(|s| s.split_once('.'))
        else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        match extension {
            "json" => complete.push(entry.path()),
            // Only called while opening or closing the hub under the daemon lock.
            "tmp" => remove(&entry.path())?,
            _ => {}
        }
    }
    Ok(complete)
}

fn load(file: &Path, secret: &Secret, migrate: bool) -> io::Result<Record> {
    let (record, legacy) = sealed::read(file, secret)?;
    validate_project(&record.key.root, &record.key.session)?;
    validate_path(&record.key.path)?;
    validate_text(&record.text)?;
    if record.receipts.len() > MAX_RECEIPTS
        || record
            .cursor
            .is_some_and(|i| i > record.text.chars().count())
    {
        return Err(invalid("invalid collaboration checkpoint"));
    }
    if path(
        file.parent().ok_or_else(|| invalid("missing directory"))?,
        &record.key,
    )? != file
    {
        return Err(invalid("incorrect checkpoint name"));
    }
    if legacy {
        if !migrate {
            return Err(invalid("plaintext checkpoint after migration"));
        }
        sealed::write(file, &record, secret)?;
    }
    Ok(record)
}

impl Hub {
    pub(crate) fn persistent(dir: &Path) -> io::Result<Self> {
        let files = records(dir)?;
        // Terminals remain usable if the draft key is unavailable.
        let hub = Self {
            recovery_key: sealed::key(dir, &files).ok(),
            directory: Some(dir.into()),
            ..Self::default()
        };
        let mut recent = Vec::new();
        let Some(secret) = hub.recovery_key.as_ref() else {
            return Ok(hub);
        };
        let marker = dir.join("collab-v2.ready");
        let migrate = !marker.try_exists()?;
        let mut complete = true;
        for file in files {
            if recent.len() >= MAX_DOCUMENTS {
                complete = false;
                break;
            }
            let Ok(r) = load(&file, secret, migrate) else {
                complete = false;
                continue;
            };
            let progress = Progress {
                path: r.key.path.clone(),
                version: r.version,
                cursor: r.cursor,
            };
            recent.push((
                r.updated,
                r.key.root.clone(),
                r.key.session.clone(),
                progress,
            ));
            let state = DocumentState {
                generation: r.version.generation,
                epoch: r.version.epoch,
                text: r.text,
                base: r.base,
                dirty: true,
                conflicted: false,
                recovered: true,
                devices: HashMap::new(),
                receipts: r.receipts,
                last_active: Instant::now(),
            };
            hub.insert_document(
                r.key,
                Arc::new(Document {
                    state: Mutex::new(state),
                }),
            )?;
            hub.dirty_documents.fetch_add(1, Ordering::Release);
        }
        if migrate && complete {
            replace_private(&marker, b"v2")?;
        }
        recent.sort_by_key(|r| std::cmp::Reverse(r.0));
        let mut seen = std::collections::HashSet::new();
        for (_, root, session, bookmark) in recent {
            if seen.insert((root.clone(), session.clone())) {
                lock(&hub.progress).push_back((root, session, bookmark));
            }
        }
        Ok(hub)
    }

    // Preserve an unreadable record instead of silently overwriting it.
    pub(super) fn check_unloaded(&self, key: &Key) -> io::Result<()> {
        if let Some(dir) = &self.directory {
            if path(dir, key)?.try_exists()? && self.find_document(key).is_none() {
                return Err(io::Error::other(
                    "cannot load the existing collaboration checkpoint",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn checkpoint(
        &self,
        key: &Key,
        state: &DocumentState,
        cursor: Option<usize>,
    ) -> io::Result<()> {
        let Some(dir) = &self.directory else {
            return Ok(());
        };
        let record = Record {
            key: key.clone(),
            version: Version {
                generation: state.generation,
                epoch: state.epoch,
            },
            base: state.base,
            text: state.text.clone(),
            cursor,
            receipts: state.receipts.clone(),
            updated: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        };
        let dest = path(dir, key)?;
        let secret = self
            .recovery_key
            .as_ref()
            .ok_or_else(|| io::Error::other("collaboration recovery key unavailable"))?;
        sealed::write(&dest, &record, secret)
    }

    pub(super) fn forget(&self, key: &Key) -> io::Result<()> {
        if let Some(dir) = &self.directory {
            remove(&path(dir, key)?)?;
        }
        Ok(())
    }

    pub(crate) fn discard_and_close(&self) -> io::Result<()> {
        let mut closed = self
            .closed
            .write()
            .map_err(|_| io::Error::other("draft service unavailable"))?;
        if let Some(dir) = &self.directory {
            for entry in records(dir)? {
                remove(&entry)?;
            }
        }
        *closed = true;
        Ok(())
    }
}
fn replace_private(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = dest.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // The daemon holds the place lock and the document mutex.
    remove(&temp)?;
    let mut file = options.open(&temp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result?;
    #[cfg(unix)]
    if let Ok(directory) = fs::File::open(dest.parent().unwrap()) {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn remove(file: &Path) -> io::Result<()> {
    match fs::remove_file(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(dir: &Path, project: &Path) -> (Request, Version) {
        let hub = Hub::persistent(dir).unwrap();
        fs::write(project.join("a.txt"), "original").unwrap();
        #[cfg(unix)]
        let project = project.canonicalize().unwrap();
        let mut request = Request {
            root: project.to_str().unwrap().to_string(),
            path: "a.txt".into(),
            session: "dev".into(),
            device: "one".into(),
            known: None,
            edit: None,
            cursor: None,
            save: false,
        };
        let initial = hub.handle(request.clone(), None).unwrap();
        request.known = Some(initial.version);
        let edit = Request {
            edit: Some("草稿".into()),
            cursor: Some(2),
            ..request.clone()
        };
        let updated = hub.handle(edit, Some(Tracking::Apply([3; 16]))).unwrap();
        (request, updated.version)
    }

    #[test]
    fn restart_recovers_draft_cursor_and_receipt_until_explicit_save() {
        let run = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (mut request, version) = edited(run.path(), project.path());
        let hub = Hub::persistent(run.path()).unwrap();
        let recent = hub
            .progress(&request.root, &request.session)
            .unwrap()
            .unwrap();
        assert_eq!(
            (recent.path.as_str(), recent.cursor, recent.version),
            ("a.txt", Some(2), version)
        );
        let receipt = hub
            .handle(request.clone(), Some(Tracking::Lookup([3; 16])))
            .unwrap();
        assert_eq!(receipt.version, version);
        assert!(receipt.dirty);
        request.known = None;
        let snapshot = hub.handle(request.clone(), None).unwrap();
        assert_eq!(snapshot.text.as_deref(), Some("草稿"));
        assert!(snapshot.dirty && !snapshot.conflict);
        assert_eq!(
            fs::read_to_string(project.path().join("a.txt")).unwrap(),
            "original"
        );
        request.known = Some(version);
        request.save = true;
        assert!(!hub.handle(request, None).unwrap().dirty);
        assert_eq!(
            fs::read_to_string(project.path().join("a.txt")).unwrap(),
            "草稿"
        );
        assert!(records(run.path()).unwrap().is_empty());
    }

    #[test]
    fn plaintext_import_is_atomic_and_never_downgrades() {
        let run = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (mut request, version) = edited(run.path(), project.path());
        let file = records(run.path()).unwrap().pop().unwrap();
        let key = sealed::key(run.path(), &[]).unwrap();
        let sealed = fs::read(&file).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("草稿"));
        assert!(!String::from_utf8_lossy(&sealed).contains("a.txt"));
        let legacy = serde_json::to_vec(&load(&file, &key, false).unwrap()).unwrap();
        fs::remove_file(run.path().join("collab-v2.ready")).unwrap();
        fs::remove_file(run.path().join(sealed::KEY_FILE)).unwrap();
        fs::write(&file, &legacy).unwrap();
        let hub = Hub::persistent(run.path()).unwrap();
        request.known = None;
        assert_eq!(hub.handle(request.clone(), None).unwrap().version, version);
        drop(hub);
        let migrated = fs::read(&file).unwrap();
        assert_ne!(migrated, legacy);
        assert!(!String::from_utf8_lossy(&migrated).contains("草稿"));
        fs::write(&file, legacy).unwrap();
        assert!(Hub::persistent(run.path())
            .unwrap()
            .handle(request, None)
            .is_err());
    }

    #[test]
    fn lost_key_or_tampering_cannot_overwrite_a_saved_record() {
        let run = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (mut request, _) = edited(run.path(), project.path());
        let file = records(run.path()).unwrap().pop().unwrap();
        let key = run.path().join(sealed::KEY_FILE);
        let original = fs::read(&file).unwrap();
        let mut tampered = original.clone();
        let i = tampered.len() / 2;
        tampered[i] = if tampered[i] == b'a' { b'b' } else { b'a' };
        fs::write(&file, &tampered).unwrap();
        request.known = None;
        assert!(Hub::persistent(run.path())
            .unwrap()
            .handle(request.clone(), None)
            .is_err());
        assert_eq!(fs::read(&file).unwrap(), tampered);
        fs::write(&file, &original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(Hub::persistent(run.path())
                .unwrap()
                .handle(request.clone(), None)
                .is_err());
        }
        fs::remove_file(&key).unwrap();
        assert!(Hub::persistent(run.path())
            .unwrap()
            .handle(request, None)
            .is_err());
        assert!(!key.exists());
        assert_eq!(fs::read(&file).unwrap(), original);
    }

    #[test]
    fn a_failed_checkpoint_never_advances_the_version_or_receipt() {
        let run = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (mut request, version) = edited(run.path(), project.path());
        let hub = Hub::persistent(run.path()).unwrap();
        request.known = Some(version);
        let record = records(run.path()).unwrap().pop().unwrap();
        let temporary = record.with_extension("tmp");
        fs::create_dir(&temporary).unwrap();
        let edit = Request {
            edit: Some("later".into()),
            ..request.clone()
        };
        assert!(hub.handle(edit, Some(Tracking::Apply([9; 16]))).is_err());
        assert!(hub
            .handle(request.clone(), Some(Tracking::Lookup([9; 16])))
            .is_err());
        fs::remove_dir(temporary).unwrap();
        request.known = None;
        let original = hub.handle(request, None).unwrap();
        assert_eq!(original.version, version);
        assert_eq!(original.text.as_deref(), Some("草稿"));
        assert_eq!(
            load(&record, hub.recovery_key.as_ref().unwrap(), false)
                .unwrap()
                .version,
            version
        );
    }

    #[test]
    fn restart_preserves_external_changes_and_discard_removes_records() {
        let run = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (mut request, version) = edited(run.path(), project.path());
        fs::write(project.path().join("a.txt"), "other").unwrap();
        fs::write(
            run.path()
                .join(format!("collab-v1-{}.json", "a".repeat(64))),
            "bad",
        )
        .unwrap();
        let hub = Hub::persistent(run.path()).unwrap();
        request.known = Some(version);
        request.save = true;
        let result = hub.handle(request, None).unwrap();
        assert!(result.conflict && result.dirty);
        assert_eq!(result.text.as_deref(), Some("草稿"));
        hub.discard_and_close().unwrap();
        assert_eq!(
            fs::read_to_string(project.path().join("a.txt")).unwrap(),
            "other"
        );
        assert!(records(run.path()).unwrap().is_empty());
    }
}
