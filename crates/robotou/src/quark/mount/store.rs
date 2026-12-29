//! Only the client resolves inode numbers to cloud entries. Paths supplied by a
//! helper are single names under known directories, never local source paths.
mod moving;
pub(in crate::quark) mod recovery;
use super::*;
use crate::quark::drive::Change;
use std::time::SystemTime;

static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
// Use the local authenticated client even for SSH workspaces.
#[cfg(any(feature = "desktop", test))]
pub(super) fn save_background(drive: &dyn Drive, bytes: &[u8]) -> Result<()> {
    use sha2::{Digest, Sha256};
    let ext = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else {
        return Err(Error::Protocol);
    };
    if bytes.len() as u64 > MAX_COPY {
        return Err(Error::Limit);
    }
    let name = format!("{:x}.{ext}", Sha256::digest(bytes));
    let stop = AtomicBool::default();
    let temp = drive::private_dir()?;
    let path = temp.path().join(&name);
    std::fs::write(&path, bytes).map_err(|_| Error::Local)?;
    let _guard = WRITE_LOCK.lock().map_err(|_| Error::Write)?;
    let cloud = Cloud {
        drive,
        stop: &stop,
        end: Instant::now() + Duration::from_secs(180),
    };
    let folder = ensure_folder(&cloud, "喜欢的背景")?;
    if let Some(found) = cloud.find(&folder.id, &name)? {
        if found.dir || found.size != bytes.len() as u64 {
            return Err(Error::Exists);
        }
        let saved = drive::stage(drive, found, &stop)?;
        return if std::fs::read(saved.source).map_err(|_| Error::Local)? == bytes {
            Ok(())
        } else {
            Err(Error::Exists)
        };
    }
    cloud.apply(
        &folder.id,
        &name,
        Change::Upload(&path),
        false,
        bytes.len() as u64,
    )?;
    Ok(())
}

// Never replace a file, accept ambiguous case variants or replay a failed mkdir.
pub(super) fn workspace_folder(drive: &dyn Drive, stop: &AtomicBool, name: &str) -> Result<Entry> {
    if !writable_name(name) {
        return Err(Error::Name);
    }
    let _guard = WRITE_LOCK.lock().map_err(|_| Error::Write)?;
    let cloud = Cloud {
        drive,
        stop,
        end: Instant::now() + Duration::from_secs(90),
    };
    ensure_folder(&cloud, name)
}

fn ensure_folder(cloud: &Cloud<'_>, name: &str) -> Result<Entry> {
    let ensure = |parent: &str, label: &str| match cloud.find(parent, label)? {
        Some(entry) if entry.dir && entry.id != parent && entry.id != "0" => Ok(entry),
        Some(_) => Err(Error::Changed),
        None => cloud.folder(parent, label),
    };
    let root = ensure("0", "Robotou")?;
    ensure(&root.id, name)
}

enum Replacement<'a> {
    Delete,
    Upload(&'a Staged, u64),
    Rename(&'a str, &'a Entry),
}

struct Slot {
    original: Entry,
    parent: u32,
    size: u64,
    cache: Option<Staged>,
    dirty: bool,
    failed: bool,
    removed: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.dirty {
            // Preserve the user's unsynced file after a failed flush or disconnect.
            if let Some(staged) = self.cache.take() {
                let _ = staged.temp.keep();
            }
        }
    }
}

impl Slot {
    fn new(original: Entry, parent: u32) -> Self {
        Self {
            size: original.size,
            original,
            parent,
            cache: None,
            dirty: false,
            failed: false,
            removed: false,
        }
    }

    fn file(&mut self, drive: &dyn Drive, stop: &AtomicBool, empty: bool) -> Result<&Staged> {
        if self.original.dir {
            return Err(Error::Protocol);
        }
        if self.cache.is_none() {
            self.cache = Some(if empty || self.original.id.is_empty() {
                let temp = drive::private_dir()?;
                let source = temp.path().join(&self.original.name);
                File::create_new(&source).map_err(|_| Error::Local)?;
                Staged { temp, source }
            } else {
                drive::stage(drive, self.original.clone(), stop)?
            });
        }
        Ok(self.cache.as_ref().unwrap())
    }
}

pub(super) struct Source {
    files: Vec<Slot>,
}

// The chain is built from the client's verified inventory, never from helper data.
#[derive(Clone)]
struct Directory {
    root: String,
    descendants: Vec<String>,
}

impl Directory {
    fn id(&self) -> &str {
        self.descendants.last().unwrap_or(&self.root)
    }
}

struct Cloud<'a> {
    drive: &'a dyn Drive,
    stop: &'a AtomicBool,
    end: Instant,
}

impl Cloud<'_> {
    fn find(&self, parent: &str, name: &str) -> Result<Option<Entry>> {
        let mut matches = self
            .drive
            .browse(parent, self.stop, self.end)?
            .into_iter()
            .filter(|v| v.name.to_lowercase() == name.to_lowercase());
        let entry = matches.next();
        if matches.next().is_some() || entry.as_ref().is_some_and(|s| s.name != name) {
            return Err(Error::Changed);
        }
        Ok(entry)
    }
    fn apply(
        &self,
        parent: &str,
        name: &str,
        op: Change<'_>,
        dir: bool,
        size: u64,
    ) -> Result<Entry> {
        if self.find(parent, name)?.is_some() {
            return Err(Error::Changed);
        }
        let id = self.drive.change(parent, op, self.stop, self.end)?;
        // The write response can precede visibility in /file/sort. Only
        // repeat reads. A different ID is a conflict, never our new file.
        for delay in [0, 100, 200, 400, 800] {
            let wait = Duration::from_millis(delay);
            if self.stop.load(Ordering::Acquire) || Instant::now() + wait >= self.end {
                return Err(Error::Interrupted);
            }
            std::thread::sleep(wait);
            match self.find(parent, name) {
                Ok(Some(e)) if e.id != id || e.dir != dir => return Err(Error::Changed),
                Ok(Some(e)) if e.size == size => return Ok(e),
                Ok(_) => (),
                Err(Error::WebRequest) if delay < 800 => (),
                Err(err) => return Err(err),
            }
        }
        Err(Error::Write)
    }
    fn folder(&self, parent: &str, name: &str) -> Result<Entry> {
        self.apply(parent, name, Change::Folder(name), true, 0)
    }
    fn recovery(&self, root: &str) -> Result<String> {
        match self.find(root, RECOVERY)? {
            Some(entry) if entry.dir && entry.id != root => Ok(entry.id),
            Some(_) => Err(Error::Changed),
            None => Ok(self.folder(root, RECOVERY)?.id),
        }
    }
    fn relocate(&self, entry: &Entry, target: &str) -> Result<Entry> {
        self.apply(
            target,
            &entry.name,
            Change::Move(&entry.id),
            entry.dir,
            entry.size,
        )
    }
    fn verify(&self, parent: &str, entry: &Entry) -> Result<()> {
        let current = self.find(parent, &entry.name)?.ok_or(Error::Changed)?;
        if current.id != entry.id || current.dir != entry.dir || (!entry.dir && current != *entry) {
            return Err(Error::Changed);
        }
        Ok(())
    }
    fn rename(&self, parent: &str, from: &Entry, name: &str) -> Result<Entry> {
        self.verify(parent, from)?;
        self.apply(
            parent,
            name,
            Change::Rename(from, name),
            from.dir,
            from.size,
        )
    }

    fn require_empty_directory(&self, old: &Entry) -> Result<()> {
        if old.dir && !self.drive.browse(&old.id, self.stop, self.end)?.is_empty() {
            return Err(Error::Changed);
        }
        Ok(())
    }

    // A replacement is uploaded and verified before the original is moved.
    // Never repeat an ambiguous upload. A missing destination is restored if possible.
    fn archive(
        &self,
        directory: &Directory,
        old: &Entry,
        replacement: Replacement<'_>,
    ) -> Result<Option<Entry>> {
        let parent = directory.id();
        self.verify(parent, old)?;
        self.require_empty_directory(old)?;
        let recovery = self.recovery(&directory.root)?;
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| Error::Local)?
            .as_nanos();
        let name = recovery::archive_name(stamp, directory, old);
        let backup = self.folder(&recovery, &name)?;
        let staged = if let Replacement::Upload(file, size) = replacement {
            let pending = self.folder(&recovery, &format!("pending-{stamp}"))?;
            Some(self.apply(
                &pending.id,
                &old.name,
                Change::Upload(&file.source),
                false,
                size,
            )?)
        } else {
            None
        };
        self.verify(parent, old)?;
        self.require_empty_directory(old)?;
        if self.stop.load(Ordering::Acquire) {
            return Err(Error::Interrupted);
        }
        // Finish or reconcile this critical section even if the user closes the panel.
        let stable = Cloud {
            drive: self.drive,
            stop: &AtomicBool::new(false),
            end: Instant::now() + Duration::from_secs(180),
        };
        let publish = || {
            stable.relocate(old, &backup.id)?;
            // A different client may have added a child while the move was in flight.
            stable.require_empty_directory(old)?;
            if stable.find(parent, &old.name)?.is_some() {
                return Err(Error::Changed);
            }
            match replacement {
                Replacement::Rename(source, from) => {
                    stable.transfer(source, from, parent, &old.name).map(Some)
                }
                _ => staged
                    .as_ref()
                    .map(|new| stable.relocate(new, parent))
                    .transpose(),
            }
        };
        match publish() {
            Ok(result) => Ok(result),
            Err(err) => {
                let repair = Cloud {
                    drive: self.drive,
                    stop: stable.stop,
                    end: Instant::now() + Duration::from_secs(90),
                };
                if let Ok(None) = repair.find(parent, &old.name) {
                    if let Ok(Some(entry)) = repair.find(&backup.id, &old.name) {
                        if entry.id == old.id {
                            let _ = repair.relocate(&entry, parent);
                        }
                    }
                }
                Err(err)
            }
        }
    }
}

impl Source {
    pub(super) fn is_file(&self, ino: u32) -> bool {
        self.index(ino).is_ok_and(|i| !self.files[i].original.dir)
    }

    pub(super) fn snapshot(&self, generation: u64) -> Result<Vec<u8>> {
        let nodes: Vec<_> = self
            .files
            .iter()
            .map(|slot| Node {
                parent: if slot.removed { 0 } else { slot.parent },
                name: slot.original.name.clone(),
                size: slot.size,
                dir: slot.original.dir,
            })
            .collect();
        serde_json::to_vec(&(generation, nodes)).map_err(|_| Error::Protocol)
    }

    pub(super) fn inventory(
        drive: &dyn Drive,
        root: Entry,
        stop: &AtomicBool,
    ) -> Result<(Self, Vec<Node>)> {
        if !root.dir || root.name.eq_ignore_ascii_case(RECOVERY) {
            return Err(Error::Folder);
        }
        let mut files = Vec::new();
        let mut nodes = Vec::new();
        drive::walk(
            drive,
            root,
            stop,
            Instant::now() + Duration::from_secs(300),
            1,
            Some(RECOVERY),
            |entry, parent| {
                files.push(Slot::new(entry.clone(), *parent));
                nodes.push(Node {
                    parent: *parent,
                    name: entry.name.clone(),
                    size: entry.size,
                    dir: entry.dir,
                });
                Ok(files.len() as u32)
            },
        )?;
        Ok((Self { files }, nodes))
    }

    fn index(&self, ino: u32) -> Result<usize> {
        let i = (ino as usize).wrapping_sub(1);
        self.files
            .get(i)
            .filter(|slot| !slot.removed)
            .map(|_| i)
            .ok_or(Error::Protocol)
    }
    fn directory(&self, cloud: &Cloud<'_>, ino: u32) -> Result<Directory> {
        let mut current = self.index(ino)?;
        let mut descendants = Vec::new();
        for _ in 0..drive::MAX_DEPTH {
            let slot = &self.files[current];
            if !slot.original.dir {
                return Err(Error::Protocol);
            }
            if current == 0 {
                descendants.reverse();
                return Ok(Directory {
                    root: slot.original.id.clone(),
                    descendants,
                });
            }
            descendants.push(slot.original.id.clone());
            let up = self.index(slot.parent)?;
            cloud.verify(&self.files[up].original.id, &slot.original)?;
            current = up;
        }
        Err(Error::Limit)
    }

    pub(super) fn read(
        &mut self,
        drive: &dyn Drive,
        stop: &AtomicBool,
        req: [u8; 16],
    ) -> Result<Vec<u8>> {
        let (ino, offset, size) = fields(&req);
        let i = self.index(ino)?;
        let slot = &mut self.files[i];
        if slot.original.dir || size > CHUNK || offset > slot.size || stop.load(Ordering::Acquire) {
            return Err(Error::Protocol);
        }
        let len = (slot.size - offset).min(u64::from(size)) as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut bytes = vec![0; len];
        let mut file =
            File::open(&slot.file(drive, stop, false)?.source).map_err(|_| Error::Local)?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(|_| Error::Local)?;
        Ok(bytes)
    }

    fn add(&mut self, cloud: &Cloud<'_>, ino: u32, name: &str, dir: bool) -> Result<Vec<u8>> {
        if !writable_name(name) {
            return Err(Error::Protocol);
        }
        if self.files.len() >= MAX_ITEMS {
            return Err(Error::Limit);
        }
        if self.files.iter().skip(1).any(|s| {
            !s.removed && s.parent == ino && s.original.name.to_lowercase() == name.to_lowercase()
        }) {
            return Err(Error::Changed);
        }
        let parent = self.directory(cloud, ino)?;
        let slot = if dir {
            Slot::new(cloud.folder(parent.id(), name)?, ino)
        } else {
            if cloud.find(parent.id(), name)?.is_some() {
                return Err(Error::Changed);
            }
            let mut slot = Slot::new(
                Entry {
                    id: String::new(),
                    name: name.into(),
                    dir: false,
                    size: 0,
                    version: String::new(),
                },
                ino,
            );
            slot.file(cloud.drive, cloud.stop, true)?;
            slot.dirty = true;
            slot
        };
        self.files.push(slot);
        Ok((self.files.len() as u32).to_be_bytes().to_vec())
    }

    fn edit(
        &mut self,
        cloud: &Cloud<'_>,
        i: usize,
        offset: u64,
        data: Option<&[u8]>,
    ) -> Result<()> {
        let other: u64 = self
            .files
            .iter()
            .enumerate()
            .filter(|(j, s)| *j != i && !s.removed)
            .map(|(_, s)| s.size)
            .sum();
        let slot = &mut self.files[i];
        if slot.failed || slot.original.dir {
            return Err(Error::Write);
        }
        let new_size = match data {
            Some(bytes) => offset
                .checked_add(bytes.len() as u64)
                .ok_or(Error::Limit)?
                .max(slot.size),
            None => offset,
        };
        if new_size > MAX_COPY - other {
            return Err(Error::Limit);
        }
        let staged = slot.file(cloud.drive, cloud.stop, data.is_none() && offset == 0)?;
        let mut file = File::options()
            .write(true)
            .open(&staged.source)
            .map_err(|_| Error::Local)?;
        slot.dirty = true;
        match data {
            Some(bytes) => file
                .seek(SeekFrom::Start(offset))
                .and_then(|_| file.write_all(bytes)),
            None => file.set_len(offset),
        }
        .map_err(|_| Error::Local)?;
        slot.size = new_size;
        Ok(())
    }

    fn commit(&mut self, cloud: &Cloud<'_>, i: usize) -> Result<()> {
        let slot = &self.files[i];
        if slot.failed {
            return Err(Error::Write);
        }
        if !slot.dirty {
            return Ok(());
        }
        let parent = self.directory(cloud, slot.parent)?;
        let staged = slot.cache.as_ref().ok_or(Error::Local)?;
        File::options()
            .write(true)
            .open(&staged.source)
            .and_then(|f| f.sync_all())
            .map_err(|_| Error::Local)?;
        let old = &slot.original;
        let uploaded = if old.id.is_empty() {
            cloud.apply(
                parent.id(),
                &old.name,
                Change::Upload(&staged.source),
                false,
                slot.size,
            )?
        } else {
            cloud
                .archive(&parent, old, Replacement::Upload(staged, slot.size))?
                .ok_or(Error::Write)?
        };
        self.files[i].original = uploaded;
        self.files[i].dirty = false;
        Ok(())
    }

    // The destination inode is the one the helper saw (zero for an unused name).
    // Recheck both sides before moving any existing cloud data.
    fn rename(&mut self, cloud: &Cloud<'_>, i: usize, expected: u64, name: &str) -> Result<()> {
        if i == 0 || !writable_name(name) {
            return Err(Error::Protocol);
        }
        let parent_ino = self.files[i].parent;
        // Upper half is the destination directory. Zero keeps the original
        // sibling-rename wire format; the lower half pins the target inode.
        let target_ino = match (expected >> 32) as u32 {
            0 => parent_ino,
            n => n,
        };
        let expected = expected as u32;
        if target_ino != parent_ino {
            self.check_move(i, target_ino)?;
        }
        let to = self.files.iter().enumerate().skip(1).find(|(_, s)| {
            !s.removed
                && s.parent == target_ino
                && s.original.name.to_lowercase() == name.to_lowercase()
        });
        if to.map_or(0, |(j, _)| j as u32 + 1) != expected {
            return Err(Error::Changed);
        }
        let dest = match to {
            Some((j, slot)) if i == j && slot.original.name == name => {
                return Ok(());
            }
            Some((j, slot)) if i != j => {
                if slot.original.name != name
                    || slot.dirty
                    || slot.failed
                    || slot.original.dir != self.files[i].original.dir
                    || (slot.original.dir
                        && self
                            .files
                            .iter()
                            .any(|s| !s.removed && s.parent == expected))
                {
                    return Err(Error::Changed);
                }
                Some(j)
            }
            // A case-only rename refers to the source itself, never a replacement.
            _ => None,
        };

        let parent = self.directory(cloud, parent_ino)?;
        let target = if parent_ino == target_ino {
            parent.clone()
        } else {
            self.directory(cloud, target_ino)?
        };
        // Some editors rename a temporary file before closing its writer.
        if let Err(error) = self.commit(cloud, i) {
            self.files[i].failed = true;
            return Err(error);
        }
        let from = &self.files[i].original;
        let new = if let Some(j) = dest {
            cloud.verify(parent.id(), from)?;
            let entry = cloud
                .archive(
                    &target,
                    &self.files[j].original,
                    Replacement::Rename(parent.id(), from),
                )?
                .ok_or(Error::Write)?;
            self.files[j].removed = true;
            self.files[j].cache = None;
            entry
        } else {
            cloud.transfer(parent.id(), from, target.id(), name)?
        };
        let slot = &mut self.files[i];
        slot.parent = target_ino;
        let renamed = slot.original.name != name;
        slot.original = new;
        if !renamed {
            return Ok(());
        }
        // Upload uses the local basename. A fresh directory keeps case-only
        // renames distinct even on a case-insensitive client filesystem.
        slot.cache = slot.cache.take().and_then(|cache| {
            let temp = drive::private_dir().ok()?;
            let source = temp.path().join(name);
            std::fs::rename(&cache.source, &source).ok()?;
            Some(Staged { temp, source })
        });
        Ok(())
    }

    pub(super) fn draft_path(&self, request: [u8; 16]) -> Option<std::path::PathBuf> {
        let index = self.index(fields(&request).0 & MASK).ok()?;
        let slot = &self.files[index];
        if !slot.dirty {
            return None;
        }
        Some(slot.cache.as_ref()?.source.clone())
    }

    pub(super) fn mutate(
        &mut self,
        drive: &dyn Drive,
        stop: &AtomicBool,
        req: [u8; 16],
        payload: &[u8],
    ) -> Result<Vec<u8>> {
        let _guard = WRITE_LOCK.lock().map_err(|_| Error::Write)?;
        let (tag, offset, len) = fields(&req);
        let ino = tag & MASK;
        let op = tag >> 28;
        let i = self.index(ino)?;
        if stop.load(Ordering::Acquire) || len > CHUNK || payload.len() != len as usize {
            return Err(Error::Protocol);
        }
        let cloud = Cloud {
            drive,
            stop,
            end: Instant::now() + Duration::from_secs(600),
        };
        match op {
            RENAME => self.rename(
                &cloud,
                i,
                offset,
                std::str::from_utf8(payload).map_err(|_| Error::Protocol)?,
            )?,
            CREATE | MKDIR if offset == 0 => {
                return self.add(
                    &cloud,
                    ino,
                    std::str::from_utf8(payload).map_err(|_| Error::Protocol)?,
                    op == MKDIR,
                )
            }
            WRITE | RESIZE if i != 0 && (op == WRITE || len == 0) => {
                if let Err(err) = self.edit(&cloud, i, offset, (op == WRITE).then_some(payload)) {
                    if self.files[i].dirty {
                        self.files[i].failed = true;
                    }
                    return Err(err);
                }
            }
            COMMIT if i != 0 && offset == 0 && len == 0 => {
                if let Err(err) = self.commit(&cloud, i) {
                    self.files[i].failed = true;
                    return Err(err);
                }
            }
            UNLINK | RMDIR if i != 0 && offset == 0 && len == 0 => {
                let slot = &self.files[i];
                if slot.dirty
                    || slot.original.dir != (op == RMDIR)
                    || self.files.iter().any(|e| !e.removed && e.parent == ino)
                {
                    return Err(Error::Changed);
                }
                let parent = self.directory(&cloud, slot.parent)?;
                cloud.archive(&parent, &slot.original, Replacement::Delete)?;
                self.files[i].removed = true;
                self.files[i].cache = None;
            }
            _ => return Err(Error::Protocol),
        }
        Ok(Vec::new())
    }
}

fn fields(req: &[u8; 16]) -> (u32, u64, u32) {
    (
        u32::from_be_bytes(req[..4].try_into().unwrap()),
        u64::from_be_bytes(req[4..12].try_into().unwrap()),
        u32::from_be_bytes(req[12..].try_into().unwrap()),
    )
}

#[cfg(test)]
pub(super) mod tests;
