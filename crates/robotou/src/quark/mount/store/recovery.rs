//! Client-only recovery. The mount helper cannot request a restore or supply a path.
use super::*;
use crate::quark::Folder;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

type Path = [(String, String)];
pub const PAGE_SIZE: usize = 8;
// Each archive requires a separate CLI call, even for already restored files.
const SCAN_LIMIT: usize = 3 * PAGE_SIZE;

pub struct Page {
    pub items: Vec<Backup>,
    pub more: Option<Cursor>,
    taken: Arc<HashSet<String>>,
}

struct ArchiveList {
    root: String,
    recovery: String,
    target: String,
    relative: Vec<String>,
    entries: Vec<(i64, Entry)>,
}

// Share the sorted snapshot so new backups cannot shift subsequent pages.
// Dropping an in-flight read leaves the picker's original cursor untouched.
#[derive(Clone)]
pub struct Cursor {
    list: Arc<ArchiveList>,
    taken: Arc<HashSet<String>>,
    offset: usize,
    version_bytes: usize,
}

#[derive(Clone)]
pub struct Backup {
    root: String,
    target: String,
    recovery: String,
    archive: Entry,
    pub item: Entry,
    pub target_name: String,
    pub time: String,
    pub lookup_original: bool,
}

// Each short tag selects a child from a listing. Check the complete chain and
// item together before offering it. Never treat archive text as a cloud ID.
// 31 levels fit within the Skill's 255-byte component limit.
const TAG: usize = 6;
const CHECK: usize = 32;

fn tag(id: &str) -> String {
    format!("{:x}", Sha256::digest(id))[..TAG].to_owned()
}

fn route<'a>(root: &str, ids: impl Iterator<Item = &'a str>, item: &Entry) -> String {
    let mut check = Sha256::new();
    check.update(root);
    let mut tags = String::new();
    for id in ids {
        tags.push_str(&tag(id));
        check.update([0]);
        check.update(id);
    }
    check.update([0]);
    check.update(&item.id);
    tags.push_str(&format!("{:x}", check.finalize())[..CHECK]);
    tags
}

pub(super) fn archive_name(stamp: u128, directory: &Directory, item: &Entry) -> String {
    let encoded = route(
        &directory.root,
        directory.descendants.iter().map(String::as_str),
        item,
    );
    format!("old-{stamp}-v1-{encoded}")
}

fn timestamp(entry: &Entry) -> Option<i64> {
    let name = entry
        .name
        .strip_prefix("old-")
        .or_else(|| entry.name.strip_prefix("tree-"))?;
    let digits = if let Some((digits, encoded)) = name.split_once("-v1-") {
        let len = encoded.len().checked_sub(CHECK)?;
        if len % TAG != 0
            || len / TAG >= drive::MAX_DEPTH
            || !encoded.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        digits
    } else {
        name
    };
    if !entry.dir || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let stamp = digits.parse::<i64>().ok()?;
    (stamp > 0).then_some(stamp)
}

fn available_name(item: &Entry, taken: &HashSet<String>) -> String {
    let original = &item.name;
    if !taken.contains(&original.to_lowercase()) {
        return original.clone();
    }
    let (stem, ext) = original
        .rfind('.')
        .filter(|&i| !item.dir && i > 0 && original.len() - i <= 220)
        .map_or((original.as_str(), ""), |i| original.split_at(i));
    for number in 1.. {
        let suffix = if number == 1 {
            " (restored)".to_owned()
        } else {
            format!(" (restored {number})")
        };
        let mut size = stem.len().min(255 - suffix.len() - ext.len());
        while !stem.is_char_boundary(size) {
            size -= 1;
        }
        let candidate = format!("{}{suffix}{ext}", &stem[..size]);
        if !taken.contains(&candidate.to_lowercase()) {
            return candidate;
        }
    }
    unreachable!()
}

fn destination(path: &Path) -> Result<&str> {
    if path.len() > drive::MAX_DEPTH + 1
        || path
            .iter()
            .any(|(_, name)| !normal_name(name) || name.eq_ignore_ascii_case(RECOVERY))
    {
        return Err(Error::RecoveryFolder);
    }
    Ok(path.last().map_or("0", |p| p.0.as_str()))
}

pub fn deletable(path: &Path, item: &Entry) -> bool {
    destination(path).is_ok() && writable_name(&item.name)
}

/// The browser, embedded editor and plugin file API share the mount's staged
/// replacement and recovery protocol. Missing revision means create only.
pub fn save(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    name: &str,
    old: Option<&Entry>,
    bytes: &[u8],
) -> Result<Entry> {
    destination(path)?;
    if !writable_name(name) || old.is_some_and(|e| e.name != name || e.dir) {
        return Err(Error::Name);
    }
    let size = bytes.len() as u64;
    if size > MAX_COPY {
        return Err(Error::Limit);
    }
    let temp = drive::private_dir()?;
    let source = temp.path().join(name);
    std::fs::write(&source, bytes).map_err(|_| Error::Local)?;
    let staged = Staged { temp, source };
    publish(drive, stop, path, old, &staged, size)
}

/// Stage local I/O before acquiring the cloud write lock. In particular the
/// source may itself be on a mount served by the same client.
pub fn upload(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    file: &std::path::Path,
) -> Result<Entry> {
    destination(path)?;
    let name = file
        .file_name()
        .and_then(|v| v.to_str())
        .filter(|v| writable_name(v))
        .ok_or(Error::Name)?;
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    let mut input = options.open(file).map_err(|_| Error::Local)?;
    let before = input.metadata().map_err(|_| Error::Local)?;
    if !before.is_file() {
        return Err(Error::Local);
    }
    if before.len() > MAX_COPY {
        return Err(Error::Limit);
    }
    let temp = drive::private_dir()?;
    let source = temp.path().join(name);
    let mut output = File::create_new(&source).map_err(|_| Error::Local)?;
    let mut buf = vec![0; 128 * 1024];
    let mut size = 0;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Interrupted);
        }
        let n = input.read(&mut buf).map_err(|_| Error::Local)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > before.len() {
            return Err(Error::Changed);
        }
        output.write_all(&buf[..n]).map_err(|_| Error::Local)?;
    }
    drop(output);
    let after = input.metadata().map_err(|_| Error::Local)?;
    if size != before.len()
        || size != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(Error::Changed);
    }
    publish(drive, stop, path, None, &Staged { temp, source }, size)
}

fn publish(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    old: Option<&Entry>,
    staged: &Staged,
    size: u64,
) -> Result<Entry> {
    let parent = destination(path)?;
    let name = staged
        .source
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or(Error::Name)?;
    let cloud = Cloud {
        drive,
        stop,
        end: Instant::now() + Duration::from_secs(600),
    };
    let _guard = loop {
        if stop.load(Ordering::Acquire) || Instant::now() >= cloud.end {
            return Err(Error::Interrupted);
        }
        match WRITE_LOCK.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(POLL),
            Err(_) => return Err(Error::Write),
        }
    };
    verify_path(&cloud, path)?;
    if let Some(item) = old {
        let directory = Directory {
            root: parent.to_owned(),
            descendants: Vec::new(),
        };
        cloud
            .archive(&directory, item, Replacement::Upload(staged, size))?
            .ok_or(Error::Write)
    } else {
        cloud.apply(parent, name, Change::Upload(&staged.source), false, size)
    }
}

pub fn organize(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    old: Option<&Entry>,
    name: &str,
) -> Result<Entry> {
    let parent = destination(path)?;
    if !writable_name(name) || old.is_some_and(|e| !writable_name(&e.name)) {
        return Err(Error::Name);
    }
    let _guard = super::WRITE_LOCK.lock().map_err(|_| Error::Write)?;
    let cloud = Cloud {
        drive,
        stop,
        end: Instant::now() + Duration::from_secs(180),
    };
    verify_path(&cloud, path)?;
    match old {
        Some(item) => cloud.transfer(parent, item, parent, name),
        None => cloud.folder(parent, name),
    }
}

pub(in crate::quark) fn relocate(
    drive: &dyn Drive,
    stop: &AtomicBool,
    from: &Folder,
    item: &Entry,
    to: &Folder,
) -> Result<Entry> {
    crate::quark::organize::check(from, item, to)?;
    let _guard = super::WRITE_LOCK.lock().map_err(|_| Error::Write)?;
    let cloud = Cloud {
        drive,
        stop,
        end: Instant::now() + Duration::from_secs(180),
    };
    verify_path(&cloud, from)?;
    verify_path(&cloud, to)?;
    let source = destination(from)?;
    let target = destination(to)?;
    if cloud.find(target, &item.name)?.is_some() {
        return Err(Error::Exists);
    }
    cloud.transfer(source, item, target, &item.name)
}

fn verify_path<'a>(cloud: &Cloud<'_>, path: &'a Path) -> Result<HashSet<&'a str>> {
    let mut parent = "0";
    let mut ids = HashSet::from([parent]);
    for (id, name) in path {
        if !ids.insert(id)
            || !cloud
                .find(parent, name)?
                .is_some_and(|v| v.id == *id && v.dir)
        {
            return Err(Error::Changed);
        }
        parent = id;
    }
    Ok(ids)
}

/// The picker moves a selected folder as a unit. Mount rmdir and old archives
/// retain their empty-directory invariant. No recursive delete API is needed.
pub fn remove(drive: &dyn Drive, stop: &AtomicBool, path: &Path, item: &Entry) -> Result<()> {
    let target = destination(path)?;
    if !writable_name(&item.name) {
        return Err(Error::RecoveryFolder);
    }
    let cloud = Cloud {
        drive,
        stop,
        end: Instant::now() + Duration::from_secs(180),
    };
    let _guard = super::WRITE_LOCK.lock().map_err(|_| Error::Write)?;
    let mut ids = verify_path(&cloud, path)?;
    if !ids.insert(&item.id) || cloud.find(target, &item.name)?.as_ref() != Some(item) {
        return Err(Error::Changed);
    }
    // Use the nearest existing recovery directory so deleting a file here
    // does not hide previous backups belonging to an ancestor mount.
    let mut depth = path.len();
    for (index, (id, _)) in path.iter().enumerate().rev() {
        if cloud.find(id, RECOVERY)?.is_some() {
            depth = index + 1;
            break;
        }
    }
    let root = path[..depth].last().map_or("0", |p| p.0.as_str());
    let recovery = cloud.recovery(root)?;
    if !ids.insert(&recovery) {
        return Err(Error::Changed);
    }
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| Error::Local)?
        .as_nanos();
    let directory = Directory {
        root: root.to_owned(),
        descendants: path[depth..].iter().map(|p| p.0.clone()).collect(),
    };
    let mut name = archive_name(stamp, &directory, item);
    if item.dir {
        name.replace_range(..3, "tree");
    }
    let archive = cloud.folder(&recovery, &name)?;
    if !ids.insert(&archive.id)
        || cloud.find(target, &item.name)?.as_ref() != Some(item)
        || !drive.browse(&archive.id, stop, cloud.end)?.is_empty()
    {
        return Err(Error::Changed);
    }
    cloud.transfer(target, item, &archive.id, &item.name)?;
    if cloud.find(target, &item.name)?.is_some() {
        return Err(Error::Changed);
    }
    Ok(())
}

pub fn history(drive: &dyn Drive, stop: &AtomicBool, path: &Path, query: &str) -> Result<Page> {
    let target = destination(path)?;
    let end = Instant::now() + Duration::from_secs(90);
    let mut taken = HashSet::new();
    // At the drive root only look for its own backups. A mounted subtree
    // must never implicitly import backups from the whole drive.
    let drive_root = "0".to_string();
    let roots = path
        .iter()
        .enumerate()
        .rev()
        .map(|(i, p)| (i + 1, &p.0))
        .chain(path.is_empty().then_some((0, &drive_root)));
    for (depth, root) in roots {
        let children = drive.browse(root, stop, end)?;
        if root == target {
            taken.extend(children.iter().map(|e| e.name.to_lowercase()));
        }
        let mut matching = children
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case(RECOVERY));
        let Some(folder) = matching.next() else {
            continue;
        };
        if !folder.dir || folder.name != RECOVERY || matching.next().is_some() {
            return Err(Error::Changed);
        }
        let mut archives: Vec<_> = drive
            .browse(&folder.id, stop, end)?
            .into_iter()
            .filter_map(|entry| Some((timestamp(&entry)?, entry)))
            .collect();
        archives.sort_unstable_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.id.cmp(&y.id)));
        let list = ArchiveList {
            root: root.clone(),
            recovery: folder.id.clone(),
            target: target.to_owned(),
            relative: path[depth..].iter().map(|v| v.0.clone()).collect(),
            entries: archives,
        };
        return Cursor {
            list: Arc::new(list),
            taken: Arc::new(taken),
            offset: 0,
            version_bytes: 0,
        }
        .read(drive, stop, query, end);
    }
    Ok(Page {
        items: Vec::new(),
        more: None,
        taken: Arc::new(taken),
    })
}

impl Backup {
    pub fn matches(&self, lower_query: &str) -> bool {
        lower_query.is_empty()
            || self.item.name.to_lowercase().contains(lower_query)
            || self.time.contains(lower_query)
    }
}

impl Cursor {
    pub fn read(
        mut self,
        drive: &dyn Drive,
        stop: &AtomicBool,
        query: &str,
        end: Instant,
    ) -> Result<Page> {
        let list = &self.list;
        let query = query.to_lowercase();
        let mut items = Vec::new();
        let mut matches = 0;
        let started = Instant::now();
        let start_offset = self.offset;
        for (stamp, archive) in list.entries.iter().skip(self.offset).take(SCAN_LIMIT) {
            if stop.load(Ordering::Acquire) || Instant::now() >= end {
                return Err(Error::Interrupted);
            }
            // Return progress on slow links instead of losing the whole batch to a timeout.
            if self.offset > start_offset && started.elapsed() >= Duration::from_secs(15) {
                break;
            }
            self.offset += 1;
            let children = drive.browse(&archive.id, stop, end)?;
            let [item] = children.as_slice() else {
                continue;
            };
            if !writable_name(&item.name)
                || (item.dir
                    && !archive.name.starts_with("tree-")
                    && !drive.browse(&item.id, stop, end)?.is_empty())
            {
                continue;
            }
            // Each item's version came from a separate, individually bounded listing.
            self.version_bytes += item.version.len();
            if self.version_bytes > 16 * 1024 * 1024 {
                return Err(Error::Limit);
            }
            let lookup_original = archive.name.split_once("-v1-").is_some_and(|(_, encoded)| {
                encoded != route(&list.root, list.relative.iter().map(String::as_str), item)
            });
            let backup = Backup {
                lookup_original,
                root: list.root.clone(),
                target: list.target.clone(),
                recovery: list.recovery.clone(),
                archive: archive.clone(),
                item: item.clone(),
                target_name: available_name(item, &self.taken),
                time: chrono::DateTime::from_timestamp_nanos(*stamp)
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string(),
            };
            matches += usize::from(backup.matches(&query));
            items.push(backup);
            if matches == PAGE_SIZE {
                break;
            }
        }
        Ok(Page {
            items,
            taken: self.taken.clone(),
            more: (self.offset < list.entries.len()).then_some(self),
        })
    }
}

impl Page {
    // Reserve names in display order, including earlier versions of the same file.
    pub fn plan(&self, indices: impl Iterator<Item = usize>) -> Vec<Backup> {
        let mut taken = (*self.taken).clone();
        indices
            .map(|index| {
                let mut backup = self.items[index].clone();
                backup.target_name = available_name(&backup.item, &taken);
                taken.insert(backup.target_name.to_lowercase());
                backup
            })
            .collect()
    }

    pub fn completed(&mut self, restored: &[Entry], here: bool) {
        self.items
            .retain(|b| !restored.iter().any(|entry| entry.id == b.item.id));
        if !here || restored.is_empty() {
            return;
        }
        let taken = Arc::make_mut(&mut self.taken);
        taken.extend(restored.iter().map(|e| e.name.to_lowercase()));
        for backup in &mut self.items {
            if taken.contains(&backup.target_name.to_lowercase()) {
                backup.target_name = available_name(&backup.item, taken);
            }
        }
        if let Some(cursor) = &mut self.more {
            cursor.taken = self.taken.clone();
        }
    }
}

pub struct Outcome {
    pub restored: Vec<Entry>,
    pub error: Option<Error>,
}

pub fn restore_selection(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    backups: &[Backup],
) -> Result<Outcome> {
    if backups.is_empty() || backups.len() > PAGE_SIZE {
        return Err(Error::Limit);
    }
    let _guard = super::WRITE_LOCK.lock().map_err(|_| Error::Write)?;
    let mut outcome = Outcome {
        restored: Vec::new(),
        error: None,
    };
    // Each confirmed move finishes or reconciles before observing cancellation.
    for backup in backups {
        if stop.load(Ordering::Acquire) {
            outcome.error = Some(Error::Interrupted);
            break;
        }
        match restore(drive, &AtomicBool::new(false), path, backup) {
            Ok(entry) => outcome.restored.push(entry),
            Err(err) => {
                outcome.error = Some(err);
                break;
            }
        }
    }
    Ok(outcome)
}

pub struct Original {
    pub folder: Folder,
    pub backup: Backup,
}

// A missing, ambiguous or replaced directory leaves only the explicit
// restore-here choice. No tree-wide scan, folder creation or cloud write.
pub fn original(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    mut backup: Backup,
) -> Result<Option<Box<Original>>> {
    let end = Instant::now() + Duration::from_secs(90);
    let depth = path
        .iter()
        .position(|(id, _)| id == &backup.root)
        .ok_or(Error::Changed)?;
    let mut folder = path[..=depth].to_vec();
    let Some((_, encoded)) = backup.archive.name.split_once("-v1-") else {
        return Ok(None);
    };
    timestamp(&backup.archive).ok_or(Error::Changed)?;
    let mut parent = backup.root.clone();
    for hint in encoded.as_bytes()[..encoded.len() - CHECK]
        .as_chunks::<TAG>()
        .0
    {
        let children = drive.browse(&parent, stop, end)?;
        let mut matches = children
            .into_iter()
            .filter(|e| e.dir && tag(&e.id).as_bytes() == hint);
        let Some(entry) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some()
            || folder.iter().any(|(id, _)| id == &entry.id)
            || !normal_name(&entry.name)
            || entry.name.eq_ignore_ascii_case(RECOVERY)
        {
            return Ok(None);
        }
        parent = entry.id;
        folder.push((parent.clone(), entry.name));
    }
    if destination(&folder).is_err()
        || parent == backup.target
        || encoded
            != route(
                &backup.root,
                folder[depth + 1..].iter().map(|v| v.0.as_str()),
                &backup.item,
            )
    {
        return Ok(None);
    }
    let taken = drive
        .browse(&parent, stop, end)?
        .into_iter()
        .map(|e| e.name.to_lowercase())
        .collect();
    backup.target = parent;
    backup.target_name = available_name(&backup.item, &taken);
    Ok(Some(Box::new(Original { folder, backup })))
}

pub fn restore(
    drive: &dyn Drive,
    stop: &AtomicBool,
    path: &Path,
    backup: &Backup,
) -> Result<Entry> {
    let target = destination(path)?;
    let end = Instant::now() + Duration::from_secs(90);
    let cloud = Cloud { drive, stop, end };
    let mut parent = "0";
    let mut ids = HashSet::from([parent]);
    for (id, name) in path {
        if !ids.insert(id)
            || !cloud
                .find(parent, name)?
                .is_some_and(|e| e.dir && e.id == *id)
        {
            return Err(Error::Changed);
        }
        parent = id;
    }
    let archive = &backup.archive;
    if target != backup.target
        || !ids.contains(backup.root.as_str())
        || !ids.insert(&backup.recovery)
        || !ids.insert(&archive.id)
        || !ids.insert(&backup.item.id)
        || !cloud
            .find(&backup.root, RECOVERY)?
            .is_some_and(|e| e.dir && e.id == backup.recovery)
        || timestamp(archive).is_none()
        || !writable_name(&backup.target_name)
        || !writable_name(&backup.item.name)
    {
        return Err(Error::Changed);
    }
    cloud.verify(&backup.recovery, archive)?;
    if drive.browse(&archive.id, stop, end)?.as_slice() != std::slice::from_ref(&backup.item) {
        return Err(Error::Changed);
    }
    if !archive.name.starts_with("tree-") {
        cloud.require_empty_directory(&backup.item)?;
    }
    cloud.transfer(&archive.id, &backup.item, target, &backup.target_name)
}
