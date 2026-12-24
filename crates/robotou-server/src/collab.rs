//! Collaborative drafts with per-user recovery for scoped host text files.
mod recovery;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::files::NotWritten;
use crate::proto::{FileVersion, WriteBase};
use crate::scoped_files::{self, ScopedUpload};

pub const MAX_TEXT: usize = 128 * 1024;

const MAX_DOCUMENTS: usize = 64;
const MAX_DEVICES: usize = 64;
const MAX_RECEIPTS: usize = 128;
const MAX_ROOT_BYTES: usize = 32 * 1024;
const MAX_PATH_BYTES: usize = 32 * 1024;
const MAX_SESSION_CHARS: usize = 64;
const MAX_SESSION_BYTES: usize = MAX_SESSION_CHARS * 4;
const DEVICE_AGE: Duration = Duration::from_secs(30);
const DOCUMENT_AGE: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub root: String,
    pub session: String,
    pub path: String,
    pub device: String,
    pub known: Option<Version>,
    pub edit: Option<String>,
    /// Character index in the proposed edit. Never sent on a heartbeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<usize>,
    pub save: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub generation: [u8; 16],
    pub epoch: u64,
}

/// Last host-accepted edit in a project and collaboration, without document contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub path: String,
    pub version: Version,
    pub cursor: Option<usize>,
}

/// One random ID per write, independent of the user-visible device label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tracking {
    Apply([u8; 16]),
    Lookup([u8; 16]),
}

// Retain the original acknowledgement, never another copy of the text.
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    id: [u8; 16],
    device: String,
    base_epoch: u64,
    epoch: u64,
    dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: Version,
    pub text: Option<String>,
    pub dirty: bool,
    pub conflict: bool,
    pub devices: usize,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Key {
    root: String,
    session: String,
    path: String,
}

struct Document {
    state: Mutex<DocumentState>,
}

#[derive(Clone)]
struct DocumentState {
    recovered: bool,
    generation: [u8; 16],
    epoch: u64,
    text: String,
    base: FileVersion,
    dirty: bool,
    conflicted: bool,
    devices: HashMap<String, Instant>,
    receipts: VecDeque<Receipt>,
    last_active: Instant,
}

#[derive(Default)]
pub(crate) struct Hub {
    directory: Option<std::path::PathBuf>,
    recovery_key: Option<recovery::Secret>,
    documents: Mutex<HashMap<Key, Arc<Document>>>,
    dirty_documents: AtomicUsize,
    // One per project/session, newest first. Independent of clean draft eviction.
    progress: Mutex<VecDeque<(String, String, Progress)>>,
    // A stop (including an automatic upgrade) must not race an accepted edit.
    closed: std::sync::RwLock<bool>,
}

impl DocumentState {
    fn record(&mut self, id: [u8; 16], device: String, base_epoch: u64) {
        if self.receipts.len() == MAX_RECEIPTS {
            self.receipts.pop_front();
        }
        self.receipts.push_back(Receipt {
            id,
            device,
            base_epoch,
            epoch: self.epoch,
            dirty: self.dirty,
        });
    }
}

impl Hub {
    pub(crate) fn progress(&self, root: &str, session: &str) -> io::Result<Option<Progress>> {
        validate_project(root, session)?;
        let root = normalized_root(root)?;
        Ok(lock(&self.progress)
            .iter()
            .find(|(r, s, _)| r == &root && s == session)
            .map(|(_, _, progress)| progress.clone()))
    }

    pub(crate) fn handle(&self, req: Request, tracking: Option<Tracking>) -> io::Result<Snapshot> {
        let closed = self
            .closed
            .read()
            .map_err(|_| io::Error::other("draft service unavailable"))?;
        if *closed {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        validate_request(&req)?;
        if let Some(mode) = tracking {
            if req.known.is_none()
                || matches!(mode, Tracking::Apply(_)) != (req.edit.is_some() || req.save)
            {
                return Err(invalid("invalid collaboration receipt request"));
            }
        }

        let root = normalized_root(&req.root)?;
        let key = Key {
            root: root.clone(),
            session: req.session.clone(),
            path: req.path.clone(),
        };
        // Most polls use the stored spelling and need no filesystem I/O.
        #[cfg(windows)]
        let key = if self.find_document(&key).is_some() {
            key
        } else {
            windows_spelling(key)?
        };
        let document = match self.find_document(&key) {
            Some(document) => document,
            None => {
                if req.known.is_some() {
                    return Err(invalid("unknown collaboration generation"));
                }
                self.check_unloaded(&key)?;
                let document = Arc::new(Document {
                    state: Mutex::new(load_document(&key, None)?),
                });
                self.insert_document(key.clone(), document)?
            }
        };

        let mut state = lock(&document.state);
        let now = Instant::now();

        if state.recovered {
            // Recheck on first access, never follow stored paths at server startup.
            match scoped_files::read(&key.root, &key.path, MAX_TEXT as u64) {
                Ok((bytes, base)) if bytes == state.text.as_bytes() => {
                    // The project save reached disk just before the daemon stopped.
                    self.forget(&key)?;
                    state.base = base;
                    self.mark_clean(&mut state);
                }
                Ok((_, base)) if base == state.base => {}
                _ => state.conflicted = true,
            }
            state.recovered = false;
        }
        if req.known.is_none() {
            if !state.dirty {
                refresh_clean_document(&key, &mut state)?;
            } else if state.conflicted {
                // A user can recover outside the editor. Never treat a different
                // on-disk version as permission to overwrite it on the next save.
                if let Ok((bytes, base)) = scoped_files::read(&key.root, &key.path, MAX_TEXT as u64)
                {
                    if bytes == state.text.as_bytes() {
                        self.forget(&key)?;
                        state.base = base;
                        self.mark_clean(&mut state);
                    }
                }
            }
            touch_device(&mut state, req.device, now)?;
            return Ok(snapshot(&state, Some(state.text.clone()), false));
        }

        let known = req.known.expect("checked above");
        if known.generation != state.generation {
            return Err(invalid("unknown collaboration generation"));
        }
        if known.epoch > state.epoch {
            return Err(invalid("unknown collaboration epoch"));
        }

        if let Some(Tracking::Lookup(id)) = tracking {
            // A delayed acknowledgement advances the client to the original
            // accepted epoch only. Later changes arrive via normal version checks.
            let receipt = state
                .receipts
                .iter()
                .find(|r| r.id == id && r.device == req.device && r.base_epoch == known.epoch)
                .ok_or_else(|| invalid("unknown collaboration receipt"))?;
            let mut result = snapshot(&state, None, false);
            result.version.epoch = receipt.epoch;
            result.dirty = receipt.dirty;
            return Ok(result);
        }
        if let Some(Tracking::Apply(id)) = tracking {
            if state.receipts.iter().any(|r| r.id == id) {
                return Err(invalid("duplicate collaboration write"));
            }
        }
        touch_device(&mut state, req.device.clone(), now)?;
        if known.epoch < state.epoch || state.conflicted {
            return Ok(snapshot(&state, Some(state.text.clone()), false));
        }

        let mut recorded = false;
        if let Some(edit) = req.edit {
            if edit != state.text {
                let epoch = state
                    .epoch
                    .checked_add(1)
                    .ok_or_else(|| invalid("the collaboration epoch is exhausted"))?;
                let mut next = state.clone();
                next.text = edit;
                next.epoch = epoch;
                next.dirty = true;
                if !req.save {
                    if let Some(Tracking::Apply(id)) = tracking {
                        next.record(id, req.device.clone(), known.epoch);
                        recorded = true;
                    }
                }
                self.checkpoint(&key, &next, req.cursor)?;
                self.mark_dirty(&mut state);
                *state = next;
                // Serialize progress with the actual edit, never with a later read,
                // stale writer, receipt lookup or explicit save of unchanged text.
                let mut recent = lock(&self.progress);
                recent.retain(|(r, s, _)| r != &root || s != &req.session);
                recent.push_front((
                    root,
                    req.session,
                    Progress {
                        path: key.path.clone(),
                        version: Version {
                            generation: state.generation,
                            epoch,
                        },
                        cursor: req.cursor,
                    },
                ));
                recent.truncate(MAX_DOCUMENTS);
            }
        }

        if req.save {
            let mut upload =
                ScopedUpload::start(&key.root, &key.path, WriteBase::Version(state.base))?;
            upload.write(state.text.as_bytes())?;
            match upload.commit() {
                Ok(version) => {
                    state.base = version;
                    self.forget(&key)?;
                    self.mark_clean(&mut state);
                }
                Err(NotWritten::Conflict(_)) => {
                    // Only pin a draft when it contains an actual edit.
                    state.conflicted = state.dirty;
                    return Ok(snapshot(&state, None, true));
                }
                Err(NotWritten::Failed(error)) => return Err(error),
            }
        }
        if let Some(Tracking::Apply(id)) = tracking.filter(|_| !recorded) {
            state.record(id, req.device, known.epoch);
        }
        Ok(snapshot(&state, None, false))
    }

    pub(crate) fn close_if_clean(&self) -> bool {
        let Ok(mut closed) = self.closed.try_write() else {
            return false;
        };
        if self.has_dirty() {
            return false;
        }
        *closed = true;
        true
    }

    pub(crate) fn has_dirty(&self) -> bool {
        self.dirty_documents.load(Ordering::Acquire) != 0
    }

    fn find_document(&self, key: &Key) -> Option<Arc<Document>> {
        let mut documents = lock(&self.documents);
        remove_expired(&mut documents);
        documents.get(key).cloned()
    }

    fn insert_document(&self, key: Key, document: Arc<Document>) -> io::Result<Arc<Document>> {
        let mut documents = lock(&self.documents);
        remove_expired(&mut documents);
        if let Some(existing) = documents.get(&key) {
            return Ok(Arc::clone(existing));
        }
        if documents.len() >= MAX_DOCUMENTS {
            return Err(io::Error::other(format!(
                "at most {MAX_DOCUMENTS} collaborative documents may be active"
            )));
        }
        documents.insert(key, Arc::clone(&document));
        Ok(document)
    }

    fn mark_dirty(&self, state: &mut DocumentState) {
        if !state.dirty {
            state.dirty = true;
            self.dirty_documents.fetch_add(1, Ordering::Release);
        }
    }

    fn mark_clean(&self, state: &mut DocumentState) {
        state.conflicted = false;
        if state.dirty {
            state.dirty = false;
            self.dirty_documents.fetch_sub(1, Ordering::Release);
        }
    }
}

/// Normalize separators and redundant `.` on the *host*, without following
/// symlinks or collapsing `..` across a scoped root boundary.
fn normalized_root(root: &str) -> io::Result<String> {
    use std::path::{Component, PathBuf};
    let mut path = PathBuf::new();
    for part in Path::new(root).components() {
        match part {
            Component::ParentDir => return Err(invalid("invalid project root")),
            Component::CurDir => (),
            _ => path.push(part.as_os_str()),
        }
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| invalid("invalid project root"))
}

// Do not lowercase paths: two different entries can coexist in a Windows
// case-sensitive directory. Ask the scoped filesystem for the actual names.
#[cfg(any(windows, test))]
fn windows_spelling(mut key: Key) -> io::Result<Key> {
    use robotou_core::scoped_fs::{EndpointPlatform, EndpointRoot, ScopedPath, ScopedRoot};
    let platform = EndpointPlatform::Windows;
    let mut root = EndpointRoot::parse(&key.root, platform).map_err(io::Error::other)?;
    let parts = match &mut root {
        EndpointRoot::WindowsDrive { components, .. }
        | EndpointRoot::WindowsUnc { components, .. } => std::mem::take(components),
        EndpointRoot::Unix(_) => return Err(invalid("invalid Windows root")),
    };
    let anchor = root.map(&ScopedPath::root());
    let scope = ScopedRoot::open(Path::new(&anchor)).map_err(io::Error::other)?;
    let mut prefix = ScopedPath::root();
    let mut stored = Vec::new();
    for part in parts.iter().map(String::as_str).chain(key.path.split('/')) {
        prefix = prefix
            .join_name(part.as_ref(), platform, ScopedPath::DEFAULT_MAX_BYTES)
            .map_err(io::Error::other)?;
        let name = scope.existing_name(&prefix).map_err(io::Error::other)?;
        robotou_core::scoped_fs::validate_name(&name, platform).map_err(io::Error::other)?;
        stored.push(name);
    }
    let folders = ScopedPath::from_names(
        &stored[..parts.len()],
        platform,
        ScopedPath::DEFAULT_MAX_BYTES,
    )
    .map_err(io::Error::other)?;
    key.root = root.map(&folders);
    key.path = stored[parts.len()..].join("/");
    Ok(key)
}

fn validate_project(root: &str, session: &str) -> io::Result<()> {
    if root.is_empty()
        || root.len() > MAX_ROOT_BYTES
        || root.contains('\0')
        || !Path::new(root).is_absolute()
    {
        return Err(invalid("the collaboration root is invalid"));
    }
    if session.is_empty()
        || session.len() > MAX_SESSION_BYTES
        || session.chars().count() > MAX_SESSION_CHARS
        || session
            .chars()
            .any(|ch| ch.is_control() || ch == '/' || ch == '\\')
    {
        return Err(invalid("the collaboration session is invalid"));
    }
    Ok(())
}

pub(crate) fn validate_path(path: &str) -> io::Result<()> {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid("the collaboration path is invalid"));
    }
    Ok(())
}

fn validate_request(req: &Request) -> io::Result<()> {
    validate_project(&req.root, &req.session)?;
    validate_path(&req.path)?;
    if req.device.is_empty()
        || req.device.len() > 64
        || !req
            .device
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(invalid("the collaboration device is invalid"));
    }
    if req.known.is_none() && (req.edit.is_some() || req.save) {
        return Err(invalid("an initial collaboration join cannot edit or save"));
    }
    if let Some(edit) = &req.edit {
        validate_text(edit)?;
        if req.cursor.is_some_and(|at| at > edit.chars().count()) {
            return Err(invalid("invalid collaboration cursor"));
        }
    } else if req.cursor.is_some() {
        return Err(invalid("a collaboration cursor requires an edit"));
    }
    Ok(())
}

fn validate_text(text: &str) -> io::Result<()> {
    if text.len() > MAX_TEXT {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("collaborative text is over {MAX_TEXT} bytes"),
        ));
    }
    if text.contains('\0') {
        return Err(invalid("collaborative text contains NUL"));
    }
    Ok(())
}

fn load_document(key: &Key, previous_generation: Option<[u8; 16]>) -> io::Result<DocumentState> {
    let (bytes, base) = scoped_files::read(&key.root, &key.path, (MAX_TEXT + 1) as u64)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the scoped file is not UTF-8"))?;
    validate_text(&text)?;
    Ok(DocumentState {
        recovered: false,
        generation: random_generation(previous_generation)?,
        epoch: 0,
        text,
        base,
        dirty: false,
        conflicted: false,
        devices: HashMap::new(),
        receipts: VecDeque::new(),
        last_active: Instant::now(),
    })
}

fn refresh_clean_document(key: &Key, state: &mut DocumentState) -> io::Result<()> {
    let (bytes, base) = scoped_files::read(&key.root, &key.path, (MAX_TEXT + 1) as u64)?;
    if base == state.base {
        return Ok(());
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the scoped file is not UTF-8"))?;
    validate_text(&text)?;
    state.generation = random_generation(Some(state.generation))?;
    state.epoch = 0;
    state.text = text;
    state.base = base;
    state.devices.clear();
    state.receipts.clear();
    Ok(())
}

fn random_generation(previous: Option<[u8; 16]>) -> io::Result<[u8; 16]> {
    loop {
        let mut generation = [0; 16];
        getrandom::getrandom(&mut generation)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if Some(generation) != previous {
            return Ok(generation);
        }
    }
}

fn touch_device(state: &mut DocumentState, device: String, now: Instant) -> io::Result<()> {
    state
        .devices
        .retain(|_, seen| now.saturating_duration_since(*seen) <= DEVICE_AGE);
    if !state.devices.contains_key(&device) && state.devices.len() >= MAX_DEVICES {
        return Err(io::Error::other(format!(
            "at most {MAX_DEVICES} devices may join a document"
        )));
    }
    state.devices.insert(device, now);
    state.last_active = now;
    Ok(())
}

fn snapshot(state: &DocumentState, text: Option<String>, conflict: bool) -> Snapshot {
    let mut labels: Vec<_> = state.devices.keys().cloned().collect();
    labels.sort_unstable();
    Snapshot {
        version: Version {
            generation: state.generation,
            epoch: state.epoch,
        },
        text,
        dirty: state.dirty,
        conflict: conflict || state.conflicted,
        devices: state.devices.len(),
        labels,
    }
}

fn remove_expired(documents: &mut HashMap<Key, Arc<Document>>) {
    let now = Instant::now();
    documents.retain(|_, document| {
        if Arc::strong_count(document) != 1 {
            return true;
        }
        let state = match document.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return true,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        state.dirty || now.saturating_duration_since(state.last_active) <= DOCUMENT_AGE
    });
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> DocumentState {
        DocumentState {
            recovered: false,
            generation: [0; 16],
            epoch: 0,
            text: String::new(),
            base: FileVersion {
                size: 0,
                mtime: None,
                hash: 0,
            },
            dirty: false,
            conflicted: false,
            devices: HashMap::new(),
            receipts: VecDeque::new(),
            last_active: Instant::now(),
        }
    }

    #[test]
    fn labels_are_deduplicated_sorted_and_expire_with_devices() {
        let mut state = state();
        let start = Instant::now();
        touch_device(&mut state, "zeta".into(), start).unwrap();
        touch_device(&mut state, "alpha".into(), start + DEVICE_AGE).unwrap();
        touch_device(&mut state, "zeta".into(), start + DEVICE_AGE).unwrap();

        let current = snapshot(&state, None, false);
        assert_eq!(current.devices, 2);
        assert_eq!(current.labels, ["alpha", "zeta"]);

        touch_device(
            &mut state,
            "middle".into(),
            start + DEVICE_AGE + Duration::from_nanos(1),
        )
        .unwrap();
        let expired = snapshot(&state, None, false);
        assert_eq!(expired.devices, 3);
        assert_eq!(expired.labels, ["alpha", "middle", "zeta"]);

        touch_device(
            &mut state,
            "last".into(),
            start + DEVICE_AGE + DEVICE_AGE + Duration::from_nanos(1),
        )
        .unwrap();
        let later = snapshot(&state, None, false);
        assert_eq!(later.devices, 2);
        assert_eq!(later.labels, ["last", "middle"]);
    }

    #[test]
    fn snapshot_without_labels_deserializes_to_an_empty_list() {
        let mut value = serde_json::to_value(snapshot(&state(), None, false)).unwrap();
        value.as_object_mut().unwrap().remove("labels");
        let decoded: Snapshot = serde_json::from_value(value).unwrap();
        assert!(decoded.labels.is_empty());
    }
}

#[cfg(all(test, not(windows)))]
#[test]
fn windows_spelling_rejects_invalid_roots_before_lookup() {
    let key = Key {
        root: "relative".into(),
        session: "s".into(),
        path: "a".into(),
    };
    assert!(windows_spelling(key).is_err());
}
