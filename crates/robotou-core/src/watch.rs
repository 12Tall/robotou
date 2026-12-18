//! Watching a folder tree for changes (M8-3b): the files tree follows what changes on disk, here
//! and, through robotou's server, on a host.
//!
//! [`watch_dir`] gathers the operating system's notices into batches: a batch goes out once
//! nothing has changed for [`QUIET`], or [`LONGEST`] after its first change while changes keep
//! coming, so a build writing thousands of files sends a batch a second at most. A batch past
//! [`MOST_PATHS`] paths, or one the system lost track of, is [`Changed::All`].

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long nothing must change before a batch goes out.
pub const QUIET: Duration = Duration::from_millis(150);
/// The longest a batch waits once its first change came.
pub const LONGEST: Duration = Duration::from_secs(1);
/// More paths than this in one batch: [`Changed::All`].
pub const MOST_PATHS: usize = 1000;
/// Keep slow consumers from accumulating a backlog at each mapping step.
pub const QUEUED_BATCHES: usize = 2;

/// One batch of changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Changed<P> {
    /// These were made, changed, removed or renamed (each once, in order).
    Paths(Vec<P>),
    /// Too much to name, or the system lost track: everything may have changed.
    All,
}

/// The watching has ended: the root went away, or the connection to the host did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ended;

/// Changes under a watched root, as batches. Dropping it stops the watching.
pub struct Watch<P> {
    changes: Receiver<Changed<P>>,
    // What keeps the watching going (the system's watcher, or a server's channel); dropped with
    // the watch.
    _guard: Box<dyn Send>,
}

impl<P> Watch<P> {
    /// A watch whose batches arrive on `changes` while `guard` is kept.
    pub fn new(changes: Receiver<Changed<P>>, guard: impl Send + 'static) -> Watch<P> {
        Watch {
            changes,
            _guard: Box::new(guard),
        }
    }

    /// The batches that have arrived, without waiting; `None` once the watching has ended (the
    /// root went away, or the connection to the host did).
    pub fn take(&self) -> Option<Vec<Changed<P>>> {
        let mut out = Vec::new();
        loop {
            match self.changes.try_recv() {
                Ok(batch) => out.push(batch),
                Err(std::sync::mpsc::TryRecvError::Empty) => return Some(out),
                Err(std::sync::mpsc::TryRecvError::Disconnected) if out.is_empty() => return None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Some(out),
            }
        }
    }

    /// Waits up to `timeout` for the next batch; `Err` when the watching has ended.
    pub fn next(&self, timeout: Duration) -> Result<Option<Changed<P>>, Ended> {
        match self.changes.recv_timeout(timeout) {
            Ok(batch) => Ok(Some(batch)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Ended),
        }
    }
}

impl<P: Send + 'static> Watch<P> {
    /// The same changes with each path turned by `f`; paths it gives `None` for are left out.
    pub fn map<Q: Send + 'static>(self, f: impl Fn(P) -> Option<Q> + Send + 'static) -> Watch<Q> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (tx, changes) = sync_channel(QUEUED_BATCHES);
        thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let batch = match self.next(Duration::from_millis(250)) {
                    Ok(Some(Changed::All)) => Changed::All,
                    Ok(Some(Changed::Paths(paths))) => {
                        let paths: Vec<Q> = paths.into_iter().filter_map(&f).collect();
                        if paths.is_empty() {
                            continue;
                        }
                        Changed::Paths(paths)
                    }
                    Ok(None) => continue,
                    Err(Ended) => return,
                };
                if tx.send(batch).is_err() {
                    return;
                }
            }
        });
        Watch::new(changes, StopOnDrop(stop))
    }
}

/// Sets its flag when dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Watches `root` and everything below it; the paths in the batches are absolute.
pub fn watch_dir(root: &Path) -> io::Result<Watch<PathBuf>> {
    use notify::Watcher as _;
    // Merge notices even while the consumer is stalled. One outstanding wakeup
    // suffices: the callback never waits for channel credit or queues raw events.
    let batch = Arc::new(Mutex::new(Batch::default()));
    let pending = Arc::clone(&batch);
    let (wake, notices) = sync_channel(1);
    let mut watcher = notify::recommended_watcher(move |notice| {
        pending.lock().unwrap().add(notice);
        let _ = wake.try_send(());
    })
    .map_err(to_io)?;
    watcher
        .watch(root, notify::RecursiveMode::Recursive)
        .map_err(to_io)?;
    let (tx, changes) = sync_channel(QUEUED_BATCHES);
    thread::spawn(move || gather(&notices, &batch, &tx));
    Ok(Watch::new(changes, watcher))
}

fn to_io(e: notify::Error) -> io::Error {
    match e.kind {
        notify::ErrorKind::Io(e) => e,
        notify::ErrorKind::PathNotFound => {
            io::Error::new(io::ErrorKind::NotFound, "no such folder to watch")
        }
        _ => io::Error::other(e.to_string()),
    }
}

/// Gathers the system's notices into batches until either side goes away.
fn gather(notices: &Receiver<()>, pending: &Mutex<Batch>, tx: &SyncSender<Changed<PathBuf>>) {
    loop {
        let mut batch = pending.lock().unwrap();
        let wait = batch.first.map_or(Duration::from_secs(3600), |first| {
            QUIET
                .saturating_sub(batch.last.elapsed())
                .min(LONGEST.saturating_sub(first.elapsed()))
        });
        if wait.is_zero() {
            let changes = batch.take();
            drop(batch);
            if tx.send(changes).is_err() {
                return;
            }
            continue;
        }
        drop(batch);
        if notices.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

/// The batch being gathered.
struct Batch {
    paths: BTreeSet<PathBuf>,
    order: Vec<PathBuf>,
    all: bool,
    first: Option<Instant>,
    last: Instant,
}

impl Default for Batch {
    fn default() -> Batch {
        Batch {
            paths: BTreeSet::new(),
            order: Vec::new(),
            all: false,
            first: None,
            last: Instant::now(),
        }
    }
}

impl Batch {
    fn add(&mut self, notice: notify::Result<notify::Event>) {
        let all = match &notice {
            // Reading a file is no change (and the tree reads them).
            Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
            Ok(event) => event.need_rescan(),
            Err(_) => true,
        };
        self.first.get_or_insert_with(Instant::now);
        self.last = Instant::now();
        if all {
            self.all = true;
        }
        if self.all {
            return;
        }
        if let Ok(event) = notice {
            for path in event.paths {
                if self.paths.insert(path.clone()) {
                    self.order.push(path);
                    if self.order.len() > MOST_PATHS {
                        self.all = true;
                        break;
                    }
                }
            }
        }
    }

    fn take(&mut self) -> Changed<PathBuf> {
        let batch = std::mem::take(self);
        if batch.all {
            Changed::All
        } else {
            Changed::Paths(batch.order)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next batch naming `wanted`, within a few seconds (a system may send others first).
    fn wait_for(watch: &Watch<PathBuf>, wanted: &Path) -> Changed<PathBuf> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            match watch.next(Duration::from_millis(100)) {
                Ok(Some(Changed::Paths(paths))) if paths.iter().any(|p| p.ends_with(wanted)) => {
                    return Changed::Paths(paths)
                }
                Ok(Some(Changed::All)) => return Changed::All,
                Ok(_) => {}
                Err(Ended) => panic!("the watch ended"),
            }
        }
        panic!("no batch named {}", wanted.display())
    }

    #[test]
    fn new_changed_and_removed_files_come_in_batches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let watch = watch_dir(&root).unwrap();
        std::fs::write(root.join("src/new.rs"), "fn main() {}").unwrap();
        wait_for(&watch, Path::new("src/new.rs"));
        std::fs::rename(root.join("src/new.rs"), root.join("src/old.rs")).unwrap();
        wait_for(&watch, Path::new("src/old.rs"));
        std::fs::remove_file(root.join("src/old.rs")).unwrap();
        wait_for(&watch, Path::new("src/old.rs"));
    }

    #[test]
    fn many_changes_at_once_are_one_batch_and_too_many_are_all() {
        let mut batch = Batch::default();
        for i in 0..3 {
            batch.add(Ok(notify::Event::new(notify::EventKind::Any)
                .add_path(PathBuf::from(format!("/r/{}", i % 2)))));
        }
        assert_eq!(
            batch.take(),
            Changed::Paths(vec![PathBuf::from("/r/0"), PathBuf::from("/r/1")]),
            "each path once, in order"
        );
        for i in 0..=MOST_PATHS {
            batch.add(Ok(notify::Event::new(notify::EventKind::Any)
                .add_path(PathBuf::from(format!("/r/{i}")))));
        }
        assert_eq!(batch.take(), Changed::All);
        // Reading is not a change.
        batch.add(Ok(notify::Event::new(notify::EventKind::Access(
            notify::event::AccessKind::Any,
        ))
        .add_path(PathBuf::from("/r/read"))));
        assert!(batch.first.is_none());
    }

    #[test]
    fn a_stalled_mapped_watch_backpressures_and_drop_releases_the_producer() {
        let (tx, rx) = sync_channel(0);
        let mapped = Watch::new(rx, ()).map(Some);
        // Two queued batches plus one being forwarded. The next send must wait.
        for i in 0..=QUEUED_BATCHES {
            tx.send(Changed::Paths(vec![i])).unwrap();
        }
        assert!(matches!(
            tx.try_send(Changed::All),
            Err(std::sync::mpsc::TrySendError::Full(_))
        ));
        assert_eq!(
            mapped.next(Duration::from_secs(1)),
            Ok(Some(Changed::Paths(vec![0])))
        );
        tx.send(Changed::All).unwrap();
        drop(mapped);
        assert!(tx.send(Changed::All).is_err());
    }

    #[test]
    fn dropping_the_watch_ends_it_and_a_missing_root_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let watch = watch_dir(dir.path()).unwrap();
        drop(watch);
        assert!(watch_dir(&dir.path().join("nowhere")).is_err());
    }
}
