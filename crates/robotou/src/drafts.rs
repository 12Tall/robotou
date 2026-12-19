//! Opt-in encrypted editor checkpoints. The session lock is the writer lease. A worker
//! can only prepare an encrypted temporary file; only the owning slot can publish it.
mod scope;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{load_key, open_regular};

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use crypto_secretstream::{Header, Key, PullStream, PushStream, Tag};
use robotou_core::{t, Confirm};
use robotou_editor::EditorPane;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use crate::app::App;
use crate::confirm::Then;
use scope::Scope;

pub(crate) fn remote_enabled() -> bool {
    std::env::var_os("ROBOTOU_REMOTE_DRAFTS").is_some_and(|value| value == "1")
}

const KEY_ENV: &str = "ROBOTOU_DRAFT_KEY_FILE";
const INTERVAL: Duration = Duration::from_secs(2);
const MAX_TEXT: usize = 4 * 1024 * 1024;
const MAX_FILES: usize = 64;
// Include JSON escaping, paths, header and tag. Never deserialize an unbounded file.
const MAX_PACKET: u64 = 28 * 1024 * 1024;
type Secret = Zeroizing<[u8; Key::BYTES]>;

#[cfg(target_os = "linux")]
fn open_regular(path: &Path) -> Result<File> {
    use rustix::fs::OFlags;
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "not a regular file");
    Ok(file)
}

#[cfg(target_os = "linux")]
fn load_key(path: &Path) -> Result<Secret> {
    ensure!(path.is_absolute(), "expected an absolute path");
    let mut file = open_regular(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            && meta.len() == Key::BYTES as u64,
        "expected a private 32-byte key"
    );
    let mut key = Zeroizing::new([0; Key::BYTES]);
    file.read_exact(key.as_mut())?;
    Ok(key)
}

#[cfg(test)]
pub(crate) fn write_test_key(path: &Path, key: [u8; 32]) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, key).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    fs::write(path, windows::protect(&key)).unwrap();
}

/// Older checkpoints encode a relative path as a JSON string. An untitled tab
/// uses a distinct type, so a real file named `untitled-1` never changes identity.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Source {
    File(PathBuf),
    Untitled { untitled: usize },
}

#[derive(Serialize, Deserialize)]
struct Draft {
    #[serde(rename = "relative")]
    source: Source,
    cursor: (usize, usize),
    text: String,
}

impl Drop for Draft {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.text);
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    scope: Scope,
    path: PathBuf,
    binding: [u8; 32],
}

pub(crate) fn has_legacy_checkpoint(data: &Path, name: &str, root: PathBuf) -> Result<bool> {
    Ok(Target::new(data, name, root).path.try_exists()?)
}

impl Target {
    fn new(data: &Path, name: &str, root: PathBuf) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"robotou/local-editor-drafts/v1\0");
        hash.update(data.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(root.as_os_str().as_encoded_bytes());
        let digest = hash.finalize();
        let path = data.join("drafts").join(format!("{digest:x}.sealed"));
        Self {
            scope: Scope::Local(root),
            path,
            binding: digest.into(),
        }
    }

    /// Re-seal a pre-ID checkpoint only if this session recorded its old name
    /// during upgrade. Neither a wrong key nor a competing writer consumes it.
    fn import_legacy(&self, data: &Path, old: &str, secret: &Secret) -> Result<bool> {
        if !robotou_core::session::valid_session_name(old) {
            return Ok(false);
        }
        let Scope::Local(root) = &self.scope else {
            return Ok(false);
        };
        let legacy = Self::new(data, old, root.clone());
        if !legacy.path.try_exists()? {
            return Ok(false);
        }
        let (_, drafts) = legacy.read(secret).map_err(|_| {
            anyhow!(t!(
                "Cannot unlock drafts. Check the key and checkpoint file."
            ))
        })?;
        self.prepare(secret, &drafts)?
            .persist_noclobber(&self.path)?;
        fs::remove_file(legacy.path)?;
        Ok(true)
    }

    fn prepare(&self, secret: &Secret, drafts: &[Draft]) -> Result<NamedTempFile> {
        // Do not publish a checkpoint that the platform reader cannot open.
        #[cfg(windows)]
        windows::check_store_path(&self.path)?;
        let mut packet = Zeroizing::new(serde_json::to_vec(drafts)?);
        let (header, mut stream) = PushStream::init(rand_core::OsRng, &Key::from(**secret));
        stream
            .push(&mut *packet, &self.binding, Tag::Final)
            .map_err(|_| anyhow!("seal failed"))?;
        ensure!(
            packet.len() + Header::BYTES <= MAX_PACKET as usize,
            "packet too large"
        );
        let dir = self.path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(header.as_ref())?;
        tmp.write_all(&packet)?;
        tmp.as_file().sync_all()?;
        Ok(tmp)
    }

    fn read(&self, secret: &Secret) -> Result<([u8; 32], Vec<Draft>)> {
        let mut file = open_regular(&self.path)?.take(MAX_PACKET + 1);
        let mut header = [0; Header::BYTES];
        file.read_exact(&mut header)?;
        let mut packet = Zeroizing::new(Vec::new());
        file.read_to_end(&mut packet)?;
        ensure!(file.limit() > 0, "packet too large");
        let stamp = Sha256::new()
            .chain_update(header)
            .chain_update(&*packet)
            .finalize();
        let mut stream = PullStream::init(Header::from(header), &Key::from(**secret));
        ensure!(
            matches!(stream.pull(&mut *packet, &self.binding), Ok(Tag::Final)),
            "invalid checkpoint"
        );
        let drafts: Vec<Draft> = serde_json::from_slice(&packet)?;
        ensure!(
            (1..=MAX_FILES).contains(&drafts.len())
                && drafts.iter().map(|d| d.text.len()).sum::<usize>() <= MAX_TEXT,
            "invalid draft size"
        );
        for draft in &drafts {
            match &draft.source {
                Source::File(path) => ensure!(safe_relative(path), "invalid draft path"),
                Source::Untitled { untitled } => {
                    ensure!(
                        !self.scope.remote() && (1..=MAX_FILES).contains(untitled),
                        "invalid tab number"
                    )
                }
            }
        }
        Ok((stamp.into(), drafts))
    }
}

fn safe_name(name: &str) -> bool {
    #[cfg(windows)]
    {
        use robotou_core::scoped_fs::{validate_name, EndpointPlatform};
        if validate_name(name, EndpointPlatform::Windows).is_err() {
            return false;
        }
    }
    !name.chars().any(char::is_control)
}

fn safe_relative(path: &Path) -> bool {
    path.file_name().is_some()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(name) if name.to_str().is_some_and(safe_name)))
}

fn reservation_key(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    let path = PathBuf::from(
        crate::remote_files::without_verbatim(path)
            .to_string_lossy()
            .to_uppercase(),
    );
    path
}

/// A missing directory or a directory replaced by a symlink after the crash must
/// not redirect the proposed save outside the project. Fall back to its root.
fn copy_base(root: &Path, relative: &Path) -> PathBuf {
    let mut parent = root.to_owned();
    for part in relative.parent().unwrap().components() {
        parent.push(part);
        if !parent.symlink_metadata().is_ok_and(|m| {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return false;
                }
            }
            m.is_dir()
        }) {
            parent = root.to_owned();
            break;
        }
    }
    let name = relative.file_name().unwrap();
    if name.len() > 230 {
        parent.join("draft")
    } else {
        parent.join(name)
    }
}

#[derive(PartialEq, Eq)]
struct Revision {
    id: u64,
    version: u64,
    source: Source,
    cursor: (usize, usize),
}

struct Writer {
    revisions: Vec<Revision>,
    work: JoinHandle<Result<NamedTempFile>>,
}

struct Slot {
    target: Target,
    pending: bool,
    owned: bool,
    published: Vec<Revision>,
    exports: HashMap<u64, Source>,
    writer: Option<Writer>,
}

pub(crate) struct Recovery {
    secret: Secret,
    slot: Option<Slot>,
    next: Instant,
    failed: bool,
}

impl Recovery {
    fn poll(&mut self, app: &mut App) -> Result<bool> {
        let now = Instant::now();
        if now < self.next
            && !self
                .slot
                .as_ref()
                .and_then(|s| s.writer.as_ref())
                .is_some_and(|w| w.work.is_finished())
        {
            return Ok(false);
        }
        self.next = now + INTERVAL;
        if app.remote.opening_outstanding() {
            // A failed switch must not turn this slot's own checkpoint into a
            // previous run's pending recovery. Never publish during the switch.
            return Ok(false);
        }
        let Some(target) = app.draft_target() else {
            self.slot = None;
            return Ok(false);
        };
        if self.slot.as_ref().is_none_or(|s| s.target != target) {
            // Do not let a manual JSON copy become a second checkpoint writer.
            let lock = app.session_lock.as_mut().unwrap();
            if let Err(error) = lock.check_draft_owner(&app.session_name) {
                self.slot = None;
                if !self.failed {
                    app.alert(error.to_string());
                }
                self.failed = true;
                return Ok(true);
            }
            let pending = match target.path.symlink_metadata() {
                Ok(_) => true,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(err) => return Err(err.into()),
            };
            // Only an explicit migration recorded while the old session existed
            // can authorize the legacy lookup. Never probe by the current name.
            let pending = if let Some(old) = lock.legacy_draft_name.as_ref().filter(|_| !pending) {
                let data = robotou_core::config::data_dir().context("profile unavailable")?;
                match target.import_legacy(&data, old, &self.secret) {
                    Ok(true) => {
                        lock.legacy_draft_name = None;
                        true
                    }
                    Ok(false) => false,
                    Err(error) => {
                        if !self.failed {
                            app.alert(error.to_string());
                        }
                        self.failed = true;
                        return Ok(true);
                    }
                }
            } else {
                pending
            };
            self.slot = Some(Slot {
                target,
                pending,
                owned: false,
                published: Vec::new(),
                exports: HashMap::new(),
                writer: None,
            });
            if pending {
                app.alert(t!(
                    "Saved editor drafts: review with session recover. Checkpoints paused."
                ));
                return Ok(true);
            }
        }
        let slot = self.slot.as_mut().unwrap();
        if slot.pending {
            return Ok(false);
        }
        if let Some(writer) = slot.writer.take() {
            if !writer.work.is_finished() {
                slot.writer = Some(writer);
                return Ok(false);
            }
            let tmp = writer
                .work
                .join()
                .map_err(|_| anyhow!("draft worker stopped"))??;
            if slot.owned {
                tmp.persist(&slot.target.path)?;
            } else {
                tmp.persist_noclobber(&slot.target.path)?;
            }
            slot.owned = true;
            slot.published = writer.revisions;
        }
        let cache = app.remote.cache_base();
        let mut revisions = Vec::new();
        let mut texts = Vec::new();
        let mut size = 0;
        // Stable pane and tab order keeps the numbered labels independent of hash order.
        let mut editors = app
            .panes
            .iter()
            .filter_map(|(id, pane)| {
                Some((
                    id.0,
                    (pane.as_ref() as &dyn Any).downcast_ref::<EditorPane>()?,
                ))
            })
            .collect::<Vec<_>>();
        editors.sort_by_key(|(id, _)| *id);
        let mut untitled = 0;
        for (_, editor) in editors {
            for buf in editor.checkpoint_buffers(slot.target.scope.remote()) {
                let Some(source) = slot.source(app, buf, cache.as_deref(), &mut untitled) else {
                    continue;
                };
                size += buf.rope.len_bytes();
                ensure!(
                    size <= MAX_TEXT && texts.len() < MAX_FILES,
                    "checkpoint limit exceeded"
                );
                revisions.push(Revision {
                    id: buf.identity(),
                    version: buf.version(),
                    source,
                    cursor: buf.cursor,
                });
                texts.push(buf.rope.clone());
            }
        }
        slot.exports
            .retain(|id, _| revisions.iter().any(|rev| rev.id == *id));
        if revisions.is_empty() {
            slot.clear()?;
        } else if revisions != slot.published {
            let metadata: Vec<_> = revisions
                .iter()
                .map(|r| (r.source.clone(), r.cursor))
                .collect();
            let secret = self.secret.clone();
            let target = slot.target.clone();
            let work = std::thread::Builder::new()
                .name("draft-checkpoint".into())
                .spawn(move || {
                    let drafts = metadata
                        .into_iter()
                        .zip(texts)
                        .map(|((source, cursor), rope)| Draft {
                            source,
                            cursor,
                            text: rope.to_string(),
                        })
                        .collect::<Vec<_>>();
                    target.prepare(&secret, &drafts)
                })?;
            slot.writer = Some(Writer { revisions, work });
        }
        Ok(false)
    }
}

impl Slot {
    fn clear(&mut self) -> Result<()> {
        if self.owned {
            fs::remove_file(&self.target.path)?;
            self.owned = false;
            self.published.clear();
        }
        Ok(())
    }
}

/// The confirm box carries identity and destinations, never the draft text or key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Approval {
    binding: [u8; 32],
    stamp: [u8; 32],
    generation: u64,
    discard: bool,
    copies: Vec<PathBuf>,
}

impl App {
    pub(crate) fn configure_drafts(&mut self) {
        let Some(path) = std::env::var_os(KEY_ENV) else {
            return;
        };
        match load_key(Path::new(&path)) {
            Ok(secret) => {
                self.desk.drafts = Some(Recovery {
                    secret,
                    slot: None,
                    next: Instant::now(),
                    failed: false,
                });
            }
            #[cfg(target_os = "linux")]
            Err(_) => self.alert(t!(
                "Draft recovery disabled: ROBOTOU_DRAFT_KEY_FILE must point to a private 32-byte key."
            )),
            #[cfg(windows)]
            Err(_) => self.alert(t!("Draft recovery disabled: check the Windows DPAPI key file and user account.")),
        }
    }

    fn draft_target(&self) -> Option<Target> {
        let lock = self.session_lock.as_ref()?;
        if !self.persist
            || !lock.owns(&self.session_name)
            || self.remote.opening_outstanding()
            || self.session_reopen.is_some()
        {
            return None;
        }
        let data = robotou_core::config::data_dir()?;
        if let Some(ws) = &self.remote.workspace {
            if !remote_enabled()
                || self
                    .session_place
                    .as_ref()
                    .is_some_and(|(key, root)| key != &ws.key || root != &ws.root)
            {
                return None;
            }
            return Target::for_host(&data, &lock.id, ws);
        }
        if self.session_place.is_some() {
            return None;
        }
        let root = self.files_root();
        root.is_absolute().then_some(())?;
        // ':' cannot occur in any portable session name. This domain stays
        // disjoint from all historical name-based authenticated checkpoints.
        Some(Target::new(
            &data,
            &format!("id:{}", lock.id.as_str()),
            root,
        ))
    }

    pub(crate) fn poll_drafts(&mut self) -> bool {
        let Some(mut recovery) = self.desk.drafts.take() else {
            return false;
        };
        let due = Instant::now() >= recovery.next;
        let changed = match recovery.poll(self) {
            Ok(changed) => {
                if due && recovery.slot.as_ref().is_some_and(|s| s.writer.is_none()) {
                    recovery.failed = false;
                }
                changed
            }
            Err(_) => {
                if !recovery.failed {
                    self.alert(t!(
                        "Draft checkpoint failed. Save your files; limit: 64 files, 4 MiB total."
                    ));
                }
                recovery.failed = true;
                true
            }
        };
        self.desk.drafts = Some(recovery);
        changed
    }

    pub(crate) fn clear_owned_drafts(&mut self) {
        let Some(mut recovery) = self.desk.drafts.take() else {
            return;
        };
        if let Some(slot) = &mut recovery.slot {
            if Some(&slot.target) == self.draft_target().as_ref() && slot.clear().is_err() {
                tracing::warn!("could not clear editor checkpoint on close");
            }
        }
    }

    pub(crate) fn has_pending_drafts(&self) -> bool {
        self.desk
            .drafts
            .as_ref()
            .and_then(|r| r.slot.as_ref())
            .is_some_and(|slot| slot.pending && Some(&slot.target) == self.draft_target().as_ref())
    }

    fn draft_plan(&self, discard: bool) -> Result<(Approval, Vec<Draft>)> {
        // A second session file could have been copied since opening the review.
        // Recheck at confirmation as well as reporting the actual pause reason.
        if self.desk.drafts.is_some() && self.draft_target().is_some() {
            self.session_lock
                .as_ref()
                .unwrap()
                .check_draft_owner(&self.session_name)?;
        }
        ensure!(
            self.has_pending_drafts(),
            t!("No pending editor drafts for this workspace.")
        );
        let recovery = self.desk.drafts.as_ref().unwrap();
        let target = &recovery.slot.as_ref().unwrap().target;
        let (stamp, drafts) = target.read(&recovery.secret).map_err(|_| {
            anyhow!(t!(
                "Cannot unlock drafts. Check the key and checkpoint file."
            ))
        })?;
        let mut copies = Vec::new();
        if !discard {
            let root = target.scope.copy_root(self)?;
            let mut reserved: HashSet<_> = self
                .panes
                .values()
                .flat_map(|p| p.open_file_paths())
                .map(reservation_key)
                .collect();
            for draft in &drafts {
                let source = target.scope.copy_source(&root, &draft.source);
                let mut choice = None;
                for i in 1..=1000 {
                    let mut name = source.as_os_str().to_owned();
                    name.push(if i == 1 {
                        ".recovered".into()
                    } else {
                        format!(".recovered-{i}")
                    });
                    let path = PathBuf::from(name);
                    if matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                        && !self.replace_writes_path(&path)
                        && !self.transfer_reserves_local_path(&path)
                        && reserved.insert(reservation_key(path.clone()))
                    {
                        choice = Some(path);
                        break;
                    }
                }
                copies.push(choice.context(t!("No free recovery filename."))?);
            }
        }
        Ok((
            Approval {
                binding: target.binding,
                stamp,
                generation: self.workspace_generation,
                discard,
                copies,
            },
            drafts,
        ))
    }

    pub(crate) fn review_drafts(&mut self, discard: bool) -> Result<()> {
        let (approval, drafts) = self.draft_plan(discard)?;
        let scope = &self
            .desk
            .drafts
            .as_ref()
            .unwrap()
            .slot
            .as_ref()
            .unwrap()
            .target
            .scope;
        let items = drafts
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let source = scope.label(&d.source);
                if discard {
                    source
                } else {
                    format!("{source} → {}", approval.copies[i].display())
                }
            })
            .collect();
        self.ask_then(
            Confirm {
                title: if discard {
                    t!("Discard saved drafts…")
                } else {
                    t!("Recover editor drafts…")
                },
                message: if discard {
                    t!("Delete this encrypted checkpoint permanently?")
                } else if scope.remote() {
                    t!("Open remote drafts as local copies? Ctrl+S saves locally, not to the host.")
                } else {
                    t!("Open as unsaved copies? Original files stay unchanged.")
                },
                items,
                yes: if discard {
                    t!("Discard drafts")
                } else {
                    t!("Open copies")
                },
                command: if discard {
                    "session.discard_drafts"
                } else {
                    "session.recover"
                }
                .into(),
                args: Vec::new(),
            },
            Then::Drafts(approval),
        );
        Ok(())
    }

    pub(crate) fn accept_drafts(&mut self, approved: Approval) -> Result<()> {
        let (current, drafts) = self.draft_plan(approved.discard)?;
        ensure!(
            current == approved,
            t!("Drafts or destinations changed. Review again.")
        );
        let mut exports = HashMap::new();
        if approved.discard {
            let slot = self.desk.drafts.as_mut().unwrap().slot.as_mut().unwrap();
            fs::remove_file(&slot.target.path)?;
        } else {
            let mut editor = EditorPane::new();
            for (draft, path) in drafts.iter().zip(approved.copies) {
                editor.open_recovered(path, &draft.text, draft.cursor);
                if self.remote.workspace.is_some() {
                    exports.insert(
                        editor.active_buffer().unwrap().identity(),
                        draft.source.clone(),
                    );
                }
            }
            self.open_in_stack(Box::new(editor));
        }
        let recovery = self.desk.drafts.as_mut().unwrap();
        let slot = recovery.slot.as_mut().unwrap();
        slot.pending = false;
        slot.exports = exports;
        // Keep the authenticated snapshot until the replacement has been committed.
        slot.owned = !approved.discard;
        recovery.next = Instant::now();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[cfg(target_os = "linux")]
    #[test]
    fn key_must_be_private_regular_absolute_and_exactly_32_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        fs::write(&path, [3u8; 32]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_key(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(*load_key(&path).unwrap(), [3u8; 32]);
        symlink(&path, dir.path().join("link")).unwrap();
        assert!(load_key(&dir.path().join("link")).is_err());
        assert!(load_key(Path::new("key")).is_err());
        fs::write(&path, [3u8; 33]).unwrap();
        assert!(load_key(&path).is_err());
    }

    #[test]
    fn saved_and_untitled_buffers_survive_restart_with_the_platform_key() {
        use crate::workspaces::{self, SessionLock};
        const CHILD: &str = "ROBOTOU_PLATFORM_KEY_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let key = home.path().join("key");
            write_test_key(&key, [17; 32]);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "drafts::tests::saved_and_untitled_buffers_survive_restart_with_the_platform_key", "--nocapture"])
                .env(CHILD, "1").env(KEY_ENV, &key)
                .env(robotou_core::config::HOME_ENV, home.path()).status().unwrap();
            assert!(status.success());
            return;
        }
        let data = robotou_core::config::data_dir().unwrap();
        let _data = workspaces::test_data_dir(&data);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let original = root.join("notes.txt");
        fs::write(&original, "original").unwrap();
        let mut app = App::new_with_root(&root);
        app.execute("session.save", vec!["work".into()]).unwrap();
        app.configure_drafts();
        app.open_file(original.clone());
        app.execute("editor.insert_text", vec!["edited-".into()])
            .unwrap();
        app.execute("subtab.new", vec![]).unwrap();
        app.execute("editor.insert_text", vec!["scratch-note".into()])
            .unwrap();
        let checkpoint = app.draft_target().unwrap().path;
        let deadline = Instant::now() + Duration::from_secs(8);
        while !checkpoint.exists() {
            assert!(Instant::now() < deadline, "checkpoint not published");
            app.poll_drafts();
            std::thread::sleep(Duration::from_millis(3));
        }
        drop(app); // No clean-close callback.
        fs::write(&original, "changed externally").unwrap();
        let start = || {
            let (_, lock) = SessionLock::acquire_resolved("work").unwrap();
            let mut app = crate::persist::start("work", false, None, Some(lock));
            app.poll_drafts();
            assert!(app.has_pending_drafts());
            app
        };
        let key = PathBuf::from(std::env::var_os(KEY_ENV).unwrap());
        write_test_key(&key, [18; 32]);
        assert!(start().review_drafts(false).is_err());
        write_test_key(&key, [17; 32]);
        let mut app = start();
        app.review_drafts(false).unwrap();
        let occupied = root.join("notes.txt.recovered");
        fs::write(&occupied, "reserved").unwrap();
        app.answer_confirm(true);
        assert!(app.has_pending_drafts());
        app.review_drafts(false).unwrap();
        app.answer_confirm(true);
        assert!(!app.has_pending_drafts());
        for (name, text) in [
            ("notes.txt.recovered-2", "edited-original"),
            ("untitled-1.recovered", "scratch-note"),
        ] {
            let path = root.join(name);
            assert!(!path.exists());
            assert_eq!(
                app.panes
                    .values()
                    .find_map(|p| p.open_file_text(&path))
                    .as_deref(),
                Some(text)
            );
        }
        assert_eq!(fs::read_to_string(original).unwrap(), "changed externally");
        assert_eq!(fs::read_to_string(occupied).unwrap(), "reserved");
        app.clear_owned_drafts();
        assert!(!checkpoint.exists());
    }

    #[test]
    fn authenticated_checkpoint_cannot_cross_sessions_roots_or_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let target = Target::new(dir.path(), "A", "/project".into());
        let key = Zeroizing::new([23; 32]);
        let drafts = [Draft {
            source: Source::File("目录/test.txt".into()),
            text: "secret message".into(),
            cursor: (1, 2),
        }];
        target
            .prepare(&key, &drafts)
            .unwrap()
            .persist(&target.path)
            .unwrap();
        let (_, opened) = target.read(&key).unwrap();
        assert_eq!(opened[0].text, drafts[0].text);
        assert_eq!(opened[0].cursor, drafts[0].cursor);
        assert!(target.read(&Zeroizing::new([24; 32])).is_err());
        for mut other in [
            Target::new(dir.path(), "B", "/project".into()),
            Target::new(dir.path(), "A", "/another".into()),
            Target::new(Path::new("/other-profile"), "A", "/project".into()),
        ] {
            assert_ne!(other.path, target.path);
            other.path.clone_from(&target.path);
            assert!(other.read(&key).is_err());
        }
        let mut bytes = fs::read(&target.path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("secret message"));
        bytes[Header::BYTES + 1] ^= 1;
        fs::write(&target.path, bytes).unwrap();
        assert!(target.read(&key).is_err());
        assert!(!safe_relative(Path::new("../../other")));
        assert!(!safe_relative(Path::new("/etc/test")));
        assert!(!safe_relative(Path::new("dir/esc\x1b")));
    }

    #[test]
    fn untitled_and_real_names_remain_distinct_in_legacy_compatible_checkpoints() {
        let file: Draft =
            serde_json::from_str(r#"{"relative":"untitled-1","cursor":[3,0],"text":"named"}"#)
                .unwrap();
        assert!(matches!(&file.source, Source::File(path) if path == Path::new("untitled-1")));
        assert_eq!(
            serde_json::to_value(&file).unwrap()["relative"],
            "untitled-1"
        );
        let dir = tempfile::tempdir().unwrap();
        let target = Target::new(dir.path(), "A", dir.path().to_owned());
        let key = Zeroizing::new([2; 32]);
        let blank = Draft {
            source: Source::Untitled { untitled: 1 },
            cursor: (0, 0),
            text: String::new(),
        };
        target
            .prepare(&key, &[file, blank])
            .unwrap()
            .persist(&target.path)
            .unwrap();
        let (_, opened) = target.read(&key).unwrap();
        assert!(matches!(opened[0].source, Source::File(_)));
        assert!(matches!(opened[1].source, Source::Untitled { untitled: 1 }));
        assert!(opened[1].text.is_empty());
    }

    #[test]
    fn legacy_import_requires_the_original_scope_key_and_an_unused_destination() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let legacy = Target::new(data, "Old", "/workspace".into());
        let target = Target::new(data, "id:session", "/workspace".into());
        let key = Zeroizing::new([5; 32]);
        let drafts = [Draft {
            source: Source::File("note".into()),
            text: "pending".into(),
            cursor: (0, 3),
        }];
        legacy
            .prepare(&key, &drafts)
            .unwrap()
            .persist(&legacy.path)
            .unwrap();
        let before = fs::read(&legacy.path).unwrap();
        assert!(!target.import_legacy(data, "Other", &key).unwrap());
        assert!(target
            .import_legacy(data, "Old", &Zeroizing::new([6; 32]))
            .is_err());
        fs::write(&target.path, "occupied").unwrap();
        assert!(target.import_legacy(data, "Old", &key).is_err());
        assert_eq!(fs::read(&legacy.path).unwrap(), before);
        assert_eq!(fs::read(&target.path).unwrap(), b"occupied");
        fs::remove_file(&target.path).unwrap();
        assert!(target.import_legacy(data, "Old", &key).unwrap());
        assert!(!legacy.path.exists());
        assert_eq!(target.read(&key).unwrap().1[0].text, "pending");
        fs::write(&target.path, before).unwrap();
        assert!(target.read(&key).is_err());
    }

    #[test]
    fn copies_do_not_follow_replaced_directories_out_of_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let relative = Path::new("sub/notes.txt");
        assert_eq!(copy_base(&root, relative), root.join(relative));
        fs::remove_dir(root.join("sub")).unwrap();
        assert_eq!(copy_base(&root, relative), root.join("notes.txt"));
        #[cfg(target_os = "linux")]
        {
            symlink(dir.path(), root.join("sub")).unwrap();
            assert_eq!(copy_base(&root, relative), root.join("notes.txt"));
        }
    }

    #[test]
    fn even_an_empty_recovery_copy_is_dirty_and_cannot_replace_a_late_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.recovered");
        let mut pane = EditorPane::new();
        pane.open_recovered(path.clone(), "", (100, 100));
        let buf = pane.active_buffer().unwrap();
        assert!(buf.dirty());
        assert_eq!(buf.cursor, (0, 0));
        assert!(!path.exists());
        fs::write(&path, "late").unwrap();
        let mut ctx = robotou_core::Ctx::new();
        robotou_core::Pane::run_command(&mut pane, "editor.save", &[], &mut ctx);
        assert!(pane.active_buffer().unwrap().dirty());
        assert_eq!(fs::read_to_string(path).unwrap(), "late");
    }
}
