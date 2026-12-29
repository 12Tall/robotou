//! Linux end of the private, single-session stdio protocol.
use super::wire::*;
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEntry, ReplyOpen, Request, Session,
};
use fuser::{ReplyCreate, ReplyEmpty, ReplyWrite, TimeOrNow};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime};

const TTL: Duration = Duration::from_secs(60);
const MAX_MANIFEST: u64 = 1024 * 1024;
const OPTIONS: &[MountOption] = &[
    MountOption::RO,
    MountOption::NoDev,
    MountOption::NoSuid,
    MountOption::NoExec,
    MountOption::DefaultPermissions,
];

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

#[cfg(test)]
fn manifest(reader: impl BufRead) -> io::Result<Vec<Node>> {
    read_nodes(reader, MAX_ITEMS, MAX_COPY)
}

fn read_nodes(mut reader: impl BufRead, limit: usize, mut remaining: u64) -> io::Result<Vec<Node>> {
    let mut line = Vec::new();
    if reader
        .by_ref()
        .take(MAX_MANIFEST)
        .read_until(b'\n', &mut line)?
        == 0
        || line.last() != Some(&b'\n')
    {
        return Err(invalid());
    }
    let nodes: Vec<Node> = serde_json::from_slice(&line).map_err(|_| invalid())?;
    if nodes.is_empty() || nodes.len() > limit || !nodes[0].dir || nodes[0].parent != 1 {
        return Err(invalid());
    }
    let mut names = std::collections::HashSet::new();
    for (index, node) in nodes.iter().enumerate() {
        if !normal_name(&node.name)
            || (node.dir && node.size != 0)
            || (index > 0
                && (node.parent == 0
                    || node.parent as usize > index
                    || !nodes[node.parent as usize - 1].dir
                    || !names.insert((node.parent, node.name.to_lowercase()))))
        {
            return Err(invalid());
        }
        remaining = remaining.checked_sub(node.size).ok_or_else(invalid)?;
    }
    Ok(nodes)
}

// Refuse to hide existing data, follow links, or stack two mounts.
struct MountGuard {
    file: File,
    remove_on_drop: Option<std::path::PathBuf>,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.remove_on_drop {
            // Only clean up the empty mount point we created, never a replacement.
            if let (Ok(open), Ok(now)) = (self.file.metadata(), fs::symlink_metadata(path)) {
                if open.dev() == now.dev() && open.ino() == now.ino() {
                    let _ = fs::remove_dir(path);
                }
            }
        }
    }
}

fn read_workspace_root(mut input: impl Read) -> io::Result<std::path::PathBuf> {
    let mut len_buf = [0u8; 4];
    input.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if !(1..=4096).contains(&len) {
        return Err(invalid());
    }
    let mut buf = vec![0u8; len];
    input.read_exact(&mut buf)?;
    if buf.contains(&0) {
        return Err(invalid());
    }
    let path = std::path::PathBuf::from(
        <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(buf),
    );
    if !path.is_absolute()
        || path.components().any(|c| {
            matches!(c, std::path::Component::ParentDir)
                || matches!(c, std::path::Component::Normal(s) if s == OsStr::new(".drive"))
        })
    {
        return Err(invalid());
    }
    Ok(path)
}

// Refuse to hide existing data, follow links, or stack two mounts.
fn prepare(parent: &Path, path: &Path) -> io::Result<MountGuard> {
    let parent_meta = fs::metadata(parent)?;
    if !parent_meta.is_dir() {
        return Err(invalid());
    }
    let created = match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };

    let meta = fs::symlink_metadata(path)?;
    if meta.dev() != parent_meta.dev() {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o022 != 0
    {
        return Err(invalid());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let guard = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let fd_meta = guard.metadata()?;
    if !fd_meta.is_dir() || fd_meta.dev() != meta.dev() || fd_meta.ino() != meta.ino() {
        return Err(invalid());
    }
    guard.try_lock()?;
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        return Err(io::ErrorKind::DirectoryNotEmpty.into());
    }
    Ok(MountGuard {
        file: guard,
        remove_on_drop: (created && path.file_name() == Some(OsStr::new(".drive")))
            .then(|| path.to_path_buf()),
    })
}

pub(super) fn run(writable: bool, shared: bool) -> io::Result<()> {
    serve(
        "Robotou-Quark",
        writable,
        if shared {
            SHARED_HELLO
        } else if writable {
            RW_HELLO
        } else {
            HELLO
        },
        MAX_ITEMS,
        MAX_COPY,
    )
}

fn startup_failure(code: &[u8; 4], error: io::Error) -> io::Error {
    let mut out = io::stdout().lock();
    let _ = out.write_all(code).and_then(|_| out.flush());
    error
}

pub(super) fn workspace() -> io::Result<()> {
    let root = read_workspace_root(io::stdin().lock()).map_err(|e| startup_failure(BAD_ROOT, e))?;
    if root.parent().is_none()
        || !fs::canonicalize(&root).is_ok_and(|p| p == root)
        || !fs::metadata(&root).is_ok_and(|m| m.is_dir() && m.mode() & 0o002 == 0)
    {
        return Err(startup_failure(BAD_ROOT, invalid()));
    }
    let path = root.join(".drive");
    serve_at(&root, &path, true, RW_HELLO, MAX_ITEMS, MAX_COPY)
}

pub(crate) fn usb_drive() -> io::Result<()> {
    serve("Robotou-USB", false, b"RUD1", 8192, u64::MAX)
}

fn serve(name: &str, writable: bool, greeting: &[u8], limit: usize, bytes: u64) -> io::Result<()> {
    let home = directories::BaseDirs::new()
        .ok_or_else(invalid)?
        .home_dir()
        .to_owned();
    let path = home.join(name);
    serve_at(&home, &path, writable, greeting, limit, bytes)
}

fn serve_at(
    parent: &Path,
    path: &Path,
    writable: bool,
    greeting: &[u8],
    limit: usize,
    bytes: u64,
) -> io::Result<()> {
    let workspace = path.file_name() == Some(OsStr::new(".drive"));
    let report = |code, e| {
        if workspace {
            startup_failure(code, e)
        } else {
            e
        }
    };
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .map_err(|e| report(DEVICE, e))?;
    // The previous session may still be unmounting after a workspace switch.
    // Wait here, before the greeting and before any cloud operation.
    let mut attempts = if workspace { 15 } else { 0 };
    let _guard = loop {
        match prepare(parent, path) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && attempts > 0 => {
                attempts -= 1;
                std::thread::sleep(POLL);
            }
            result => break result,
        }
    }
    .map_err(|e| {
        let code = match e.kind() {
            io::ErrorKind::WouldBlock => OCCUPIED,
            io::ErrorKind::DirectoryNotEmpty => NOT_EMPTY,
            _ => BAD_PATH,
        };
        report(code, e)
    })?;
    let mut stdout = io::stdout();
    stdout.write_all(greeting)?;
    stdout.flush()?;
    let nodes = read_nodes(io::stdin().lock(), limit, bytes)?;
    let (tx, rx) = mpsc::sync_channel(1);
    let fs = View {
        generation: (greeting == SHARED_HELLO).then_some(0),
        writable,
        nodes,
        rx,
        since: SystemTime::now(),
        times: Default::default(),
    };
    let mut options = OPTIONS.to_vec();
    if writable {
        options[0] = MountOption::RW;
    }
    let mut session = Session::new(fs, path, &options).map_err(|e| report(SESSION, e))?;
    let mut unmount = session.unmount_callable();
    // Watch stdin even while the kernel is idle. Closing the controlling pipe
    // releases a pending read and detaches this mount, including on SSH EOF.
    std::thread::Builder::new()
        .name("quark-stdin".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(data) = frame(&mut input) {
                if tx.try_send(data).is_err() {
                    break;
                }
            }
            drop(tx);
            let _ = unmount.unmount();
        })?;
    session.run()
}

fn frame(input: &mut impl Read) -> io::Result<Result<Vec<u8>, i32>> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header);
    if size == u32::MAX {
        return Ok(Err(libc::EIO));
    }
    if size == BUSY_FRAME {
        return Ok(Err(libc::EBUSY));
    }
    if size > CHUNK {
        return Err(invalid());
    }
    let mut bytes = vec![0; size as usize];
    input.read_exact(&mut bytes)?;
    Ok(Ok(bytes))
}

struct View {
    generation: Option<u64>,
    writable: bool,
    nodes: Vec<Node>,
    rx: Receiver<Result<Vec<u8>, i32>>,
    since: SystemTime,
    // Quark has no utimens operation. Keep explicit access and modification
    // times for this mount only. Inodes are never reused within a session.
    times: std::collections::HashMap<u64, (SystemTime, SystemTime, SystemTime)>,
}

impl View {
    fn ttl(&self) -> Duration {
        if self.generation.is_some() {
            Duration::ZERO
        } else {
            TTL
        }
    }

    fn refresh(&mut self) -> Result<(), i32> {
        let Some(gen) = self.generation else {
            return Ok(());
        };
        let bytes = self.change(SYNC, 1, gen, &[])?;
        if !bytes.is_empty() {
            let (updated, nodes): (u64, Vec<Node>) =
                serde_json::from_slice(&bytes).map_err(|_| libc::EIO)?;
            if nodes.len() < self.nodes.len()
                || nodes.len() > MAX_ITEMS
                || !nodes[0].dir
                || nodes[0].parent != 1
                || nodes.iter().any(|n| {
                    n.parent as usize > nodes.len() || !normal_name(&n.name) || n.size > MAX_COPY
                })
            {
                return Err(libc::EIO);
            }
            self.nodes = nodes;
            self.generation = Some(updated);
        }
        Ok(())
    }

    fn node(&self, ino: u64) -> Option<&Node> {
        self.nodes
            .get(usize::try_from(ino.checked_sub(1)?).ok()?)
            .filter(|node| node.parent != 0)
    }
    fn set_times(&mut self, ino: u64, atime: Option<TimeOrNow>, mtime: Option<TimeOrNow>) {
        let now = SystemTime::now();
        let times = self
            .times
            .entry(ino)
            .or_insert((self.since, self.since, self.since));
        let resolve = |time| match time {
            TimeOrNow::Now => now,
            TimeOrNow::SpecificTime(t) => t,
        };
        if let Some(t) = atime {
            times.0 = resolve(t);
        }
        if let Some(t) = mtime {
            times.1 = resolve(t);
        }
        times.2 = now;
    }

    fn attr(&self, ino: u64) -> Option<FileAttr> {
        let n = self.node(ino)?;
        let (atime, mtime, ctime) = self
            .times
            .get(&ino)
            .copied()
            .unwrap_or((self.since, self.since, self.since));
        Some(FileAttr {
            ino,
            size: n.size,
            blocks: n.size.div_ceil(512),
            atime,
            mtime,
            ctime,
            crtime: self.since,
            kind: if n.dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: (if n.dir { 0o500 } else { 0o400 }) | if self.writable { 0o200 } else { 0 },
            nlink: if n.dir { 2 } else { 1 },
            uid: rustix::process::geteuid().as_raw(),
            gid: rustix::process::getegid().as_raw(),
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }
    fn children(&self, parent: u64) -> impl Iterator<Item = (u64, &str)> {
        self.nodes
            .iter()
            .enumerate()
            .skip(1)
            .filter(move |(_, n)| u64::from(n.parent) == parent)
            .map(|(index, n)| (index as u64 + 1, n.name.as_str()))
    }

    fn change(&self, op: u32, ino: u64, offset: u64, data: &[u8]) -> Result<Vec<u8>, i32> {
        if !self.writable {
            return Err(libc::EROFS);
        }
        self.node(ino).ok_or(libc::ENOENT)?;
        if data.len() > CHUNK as usize {
            return Err(libc::EFBIG);
        }
        let mut out = io::stdout().lock();
        let mut packet = [0u8; 16];
        packet[..4].copy_from_slice(&((op << 28) | ino as u32).to_be_bytes());
        packet[4..12].copy_from_slice(&offset.to_be_bytes());
        packet[12..].copy_from_slice(&(data.len() as u32).to_be_bytes());
        // Linux delivers RELEASE asynchronously after close(2). Give the other
        // helper time to hand off its lease. Never retry an uncertain cloud write.
        let started = std::time::Instant::now();
        loop {
            out.write_all(&packet)
                .and_then(|_| out.write_all(data))
                .and_then(|_| out.flush())
                .map_err(|_| libc::EIO)?;
            match self.rx.recv().map_err(|_| libc::EIO)? {
                Err(libc::EBUSY)
                    if self.generation.is_some()
                        && started.elapsed() < Duration::from_millis(350) =>
                {
                    std::thread::sleep(Duration::from_millis(15));
                }
                result => return result,
            }
        }
    }
    fn add(&mut self, parent: u64, name: &OsStr, dir: bool) -> Result<FileAttr, i32> {
        self.refresh()?;
        let name = name.to_str().ok_or(libc::EINVAL)?;
        if !self.node(parent).ok_or(libc::ENOENT)?.dir {
            return Err(libc::ENOTDIR);
        }
        if !writable_name(name) {
            return Err(libc::EINVAL);
        }
        if self
            .children(parent)
            .any(|(_, old)| old.to_lowercase() == name.to_lowercase())
        {
            return Err(libc::EEXIST);
        }
        if self.nodes.len() >= MAX_ITEMS {
            return Err(libc::ENOSPC);
        }
        let answer = self.change(if dir { MKDIR } else { CREATE }, parent, 0, name.as_bytes())?;
        let ino = self.nodes.len() as u32 + 1;
        if answer != ino.to_be_bytes() {
            return Err(libc::EIO);
        }
        self.nodes.push(Node {
            parent: parent as u32,
            name: name.into(),
            size: 0,
            dir,
        });
        self.set_times(ino.into(), Some(TimeOrNow::Now), Some(TimeOrNow::Now));
        self.attr(ino.into()).ok_or(libc::EIO)
    }
    fn rename_child(
        &mut self,
        parent: u64,
        old: &OsStr,
        newparent: u64,
        new: &OsStr,
        flags: u32,
    ) -> Result<(), i32> {
        self.refresh()?;
        if !self.writable {
            return Err(libc::EROFS);
        }
        if !self.node(newparent).ok_or(libc::ENOENT)?.dir {
            return Err(libc::ENOTDIR);
        }
        if flags & !libc::RENAME_NOREPLACE != 0 {
            return Err(libc::EOPNOTSUPP);
        }
        let name = new
            .to_str()
            .filter(|s| writable_name(s))
            .ok_or(libc::EINVAL)?;
        let from = self
            .children(parent)
            .find(|(_, s)| OsStr::new(s) == old)
            .map(|(ino, _)| ino)
            .ok_or(libc::ENOENT)?;
        let target = self
            .children(newparent)
            .find(|(_, s)| s.to_lowercase() == name.to_lowercase())
            .map(|(ino, _)| ino);
        if target == Some(from) && old == new {
            return if flags & libc::RENAME_NOREPLACE != 0 {
                Err(libc::EEXIST)
            } else {
                Ok(())
            };
        }
        let replaced = target.filter(|dest| *dest != from);
        if let Some(dest) = replaced {
            if flags & libc::RENAME_NOREPLACE != 0 {
                return Err(libc::EEXIST);
            }
            let prior = self.node(dest).ok_or(libc::ENOENT)?;
            if prior.name != name {
                return Err(libc::EEXIST);
            }
            if self.node(from).ok_or(libc::ENOENT)?.dir != prior.dir {
                return Err(if prior.dir {
                    libc::EISDIR
                } else {
                    libc::ENOTDIR
                });
            }
            if prior.dir && self.children(dest).next().is_some() {
                return Err(libc::ENOTEMPTY);
            }
        }
        let dest_dir = if newparent == parent {
            0
        } else {
            newparent << 32
        };
        self.change(
            RENAME,
            from,
            dest_dir | target.unwrap_or(0),
            name.as_bytes(),
        )?;
        // Publish both directory changes together in this single-threaded view.
        if let Some(dest) = replaced {
            self.nodes[dest as usize - 1].parent = 0;
        }
        self.nodes[from as usize - 1].parent = newparent as u32;
        self.nodes[from as usize - 1].name = name.into();
        Ok(())
    }
    fn remove(&mut self, parent: u64, name: &OsStr, dir: bool) -> Result<(), i32> {
        self.refresh()?;
        let ino = self
            .children(parent)
            .find(|(_, old)| OsStr::new(old) == name)
            .map(|(id, _)| id)
            .ok_or(libc::ENOENT)?;
        if self.node(ino).ok_or(libc::ENOENT)?.dir != dir {
            return Err(if dir { libc::ENOTDIR } else { libc::EISDIR });
        }
        if dir && self.children(ino).next().is_some() {
            return Err(libc::ENOTEMPTY);
        }
        self.change(if dir { RMDIR } else { UNLINK }, ino, 0, &[])?;
        self.nodes[ino as usize - 1].parent = 0;
        Ok(())
    }
    fn resize(&mut self, ino: u64, size: u64) -> Result<(), i32> {
        self.change(RESIZE, ino, size, &[])?;
        self.nodes[ino as usize - 1].size = size;
        self.set_times(ino, None, Some(TimeOrNow::Now));
        Ok(())
    }
    fn sync(&self, ino: u64, reply: ReplyEmpty) {
        if !self.writable || self.node(ino).is_none() {
            return reply.ok();
        }
        match self.change(COMMIT, ino, 0, &[]) {
            Ok(_) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
    fn range(&self, out: &mut impl Write, ino: u64, offset: i64, len: u32) -> Result<Vec<u8>, i32> {
        let node = self.node(ino).ok_or(libc::ENOENT)?;
        if node.dir {
            return Err(libc::EISDIR);
        }
        let offset = u64::try_from(offset).map_err(|_| libc::EINVAL)?;
        let size = node.size.saturating_sub(offset).min(u64::from(len)) as u32;
        if size == 0 {
            return Ok(Vec::new());
        }
        if size > CHUNK {
            return Err(libc::EINVAL);
        }
        let mut packet = [0; 16];
        packet[..4].copy_from_slice(&(ino as u32).to_be_bytes());
        packet[4..12].copy_from_slice(&offset.to_be_bytes());
        packet[12..].copy_from_slice(&size.to_be_bytes());
        out.write_all(&packet)
            .and_then(|_| out.flush())
            .map_err(|_| libc::EIO)?;
        self.rx
            .recv()
            .ok()
            .and_then(Result::ok)
            .filter(|data| data.len() == size as usize)
            .ok_or(libc::EIO)
    }
}

impl Filesystem for View {
    fn init(&mut self, _: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        if self.writable {
            config
                .add_capabilities(fuser::consts::FUSE_ATOMIC_O_TRUNC)
                .map_err(|_| libc::EIO)?;
        }
        let mut out = io::stdout();
        out.write_all(READY)
            .and_then(|_| out.flush())
            .map_err(|_| libc::EIO)
    }
    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if let Err(e) = self.refresh() {
            return reply.error(e);
        }
        match self
            .children(parent)
            .find(|(_, s)| OsStr::new(s) == name)
            .and_then(|(ino, _)| self.attr(ino))
        {
            Some(a) => reply.entry(&self.ttl(), &a, 0),
            None => reply.error(libc::ENOENT),
        }
    }
    fn getattr(&mut self, _: &Request<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        if let Err(e) = self.refresh() {
            return reply.error(e);
        }
        match self.attr(ino) {
            Some(a) => reply.attr(&self.ttl(), &a),
            None => reply.error(libc::ENOENT),
        }
    }
    fn open(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if let Err(e) = self.refresh() {
            return reply.error(e);
        }
        if !self.writable && flags & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY {
            return reply.error(libc::EROFS);
        }
        match self.node(ino) {
            Some(n) if !n.dir => {
                let writer = flags & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY;
                let handle = if writer { ino } else { 0 };
                if writer && self.generation.is_some() && self.change(ACQUIRE, ino, 0, &[]).is_err()
                {
                    return reply.error(libc::EBUSY);
                }
                if flags & libc::O_TRUNC != 0 {
                    if let Err(e) = self.resize(ino, 0) {
                        if self.generation.is_some() {
                            let _ = self.change(RELEASE, ino, 0, &[]);
                        }
                        return reply.error(e);
                    }
                }
                reply.opened(handle, fuser::consts::FOPEN_DIRECT_IO)
            }
            Some(_) => reply.error(libc::EISDIR),
            None => reply.error(libc::ENOENT),
        }
    }
    fn read(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        _: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        if let Err(e) = self.refresh() {
            return reply.error(e);
        }
        match self.range(&mut io::stdout(), ino, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        }
    }

    fn create(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _: u32,
        _: u32,
        _: i32,
        reply: ReplyCreate,
    ) {
        match self.add(parent, name, false) {
            Ok(a) => reply.created(&self.ttl(), &a, 0, a.ino, fuser::consts::FOPEN_DIRECT_IO),
            Err(e) => reply.error(e),
        }
    }
    fn mkdir(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _: u32,
        _: u32,
        reply: ReplyEntry,
    ) {
        match self.add(parent, name, true) {
            Ok(a) => reply.entry(&self.ttl(), &a, 0),
            Err(e) => reply.error(e),
        }
    }
    fn rename(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        match self.rename_child(parent, name, newparent, newname, flags) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
    fn unlink(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        match self.remove(parent, name, false) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
    fn rmdir(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        match self.remove(parent, name, true) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
    fn write(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        _: u64,
        off: i64,
        data: &[u8],
        _: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyWrite,
    ) {
        let Ok(off) = u64::try_from(off) else {
            return reply.error(libc::EINVAL);
        };
        match self.change(WRITE, ino, off, data) {
            Ok(_) => {
                let n = &mut self.nodes[ino as usize - 1];
                n.size = n.size.max(off + data.len() as u64);
                self.set_times(ino, None, Some(TimeOrNow::Now));
                reply.written(data.len() as u32);
            }
            Err(e) => reply.error(e),
        }
    }
    fn setattr(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _: Option<SystemTime>,
        fh: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u32>,
        reply: ReplyAttr,
    ) {
        if !self.writable {
            return reply.error(libc::EROFS);
        }
        if mode.is_some() || uid.is_some() || gid.is_some() {
            return reply.error(libc::EPERM);
        }
        if let Err(e) = self.refresh() {
            return reply.error(e);
        }
        if self.node(ino).is_none() {
            return reply.error(libc::ENOENT);
        }
        if let Some(size) = size {
            if let Err(e) = self.resize(ino, size) {
                return reply.error(e);
            }
            if fh.is_none() {
                if let Err(e) = self.change(COMMIT, ino, 0, &[]) {
                    return reply.error(e);
                }
            }
        } else if atime.is_none() && mtime.is_none() {
            return reply.error(libc::EOPNOTSUPP);
        }
        if atime.is_some() || mtime.is_some() {
            self.set_times(ino, atime, mtime);
        }
        match self.attr(ino) {
            Some(a) => reply.attr(&self.ttl(), &a),
            None => reply.error(libc::ENOENT),
        }
    }
    fn release(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        if self.generation.is_some() && fh != 0 {
            let _ = self.change(RELEASE, ino, 0, &[]);
        }
        reply.ok();
    }
    fn flush(&mut self, _: &Request<'_>, ino: u64, fh: u64, _: u64, reply: ReplyEmpty) {
        if fh == 0 {
            return reply.ok();
        }
        self.sync(ino, reply);
    }
    fn fsync(&mut self, _: &Request<'_>, ino: u64, fh: u64, _: bool, reply: ReplyEmpty) {
        if fh == 0 {
            return reply.ok();
        }
        self.sync(ino, reply);
    }
    fn readdir(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        _: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        if let Err(e) = self.refresh() {
            return reply.error(e);
        }
        let Some(node) = self.node(ino) else {
            return reply.error(libc::ENOENT);
        };
        if !node.dir {
            return reply.error(libc::ENOTDIR);
        }
        let Ok(start) = usize::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let entries = [(ino, "."), (u64::from(node.parent), "..")]
            .into_iter()
            .chain(self.children(ino));
        for (index, (id, name)) in entries.enumerate().skip(start) {
            if reply.add(id, index as i64 + 1, self.attr(id).unwrap().kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

#[cfg(test)]
#[path = "linux/tests.rs"]
mod tests;
