//! Panic-safe temporary paths for tests that need to hand bare paths to production types.

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

thread_local! {
    static ROOT: Root = make_root();
    static NEXT: Cell<usize> = const { Cell::new(0) };
}

/// The lock is declared first so it is closed before `TempDir` removes the directory on Windows.
struct Root {
    _owner: File,
    dir: tempfile::TempDir,
}

/// Returns a fresh directory owned by the current test thread.
///
/// libtest gives each test its own thread, so the thread-local root is dropped on success and
/// while unwinding from a panic. Keeping all paths below this short root also leaves room for
/// Unix-domain socket names.
pub fn dir(name: &str) -> PathBuf {
    ROOT.with(|root| {
        NEXT.with(|next| {
            let n = next.get();
            next.set(n + 1);
            let path = root.dir.path().join(format!("{name}-{n}"));
            std::fs::create_dir_all(&path).expect("create test temporary directory");
            path
        })
    })
}

fn sweep_lock(parent: &std::path::Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(".sweep.lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn make_root() -> Root {
    let parent = std::env::temp_dir();
    // On macOS /var points to /private/var. SQLite NOFOLLOW and scoped
    // workspace reads require a physical path even for the test root.
    #[cfg(unix)]
    let parent = parent
        .canonicalize()
        .expect("resolve test temporary directory");
    make_root_in(&parent, || {})
}

fn make_root_in(parent: &std::path::Path, before_owner_lock: impl FnOnce()) -> Root {
    let sweep = sweep_lock(parent).expect("lock test temporary root parent");
    sweep_stale_roots_locked(parent);
    let dir = tempfile::Builder::new()
        .prefix(&format!("robotou-test-{}-", std::process::id()))
        .tempdir_in(parent)
        .expect("create test temporary root");
    let owner = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.path().join(".owner"))
        .expect("create test temporary ownership lock");
    before_owner_lock();
    owner.lock().expect("lock test temporary root");
    let _ = sweep.unlock();
    Root { _owner: owner, dir }
}

fn sweep_stale_roots_in(parent: &std::path::Path) {
    let Ok(sweep) = sweep_lock(parent) else {
        return;
    };
    sweep_stale_roots_locked(parent);
    let _ = sweep.unlock();
}

fn sweep_stale_roots_locked(parent: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix("robotou-test-") else {
            continue;
        };
        let Some(pid) = rest.split('-').next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let path = entry.path();
        let owner_path = path.join(".owner");
        match OpenOptions::new().read(true).write(true).open(&owner_path) {
            Ok(owner) => {
                if owner.try_lock().is_ok() {
                    let _ = owner.unlock();
                    drop(owner);
                    let _ = std::fs::remove_dir_all(path);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Old roots had no ownership lock. Only Linux gives us a conservative liveness
                // check; everywhere else uncertainty vetoes deletion.
                #[cfg(target_os = "linux")]
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    let _ = std::fs::remove_dir_all(path);
                }
                #[cfg(not(target_os = "linux"))]
                let _ = pid;
            }
            Err(_) => {
                // An unreadable ownership marker is uncertainty, which always vetoes deletion.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn join_before<T: Send + 'static>(
        thread: std::thread::JoinHandle<T>,
        deadline: Instant,
    ) -> Option<std::thread::Result<T>> {
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("robotou-test-temp-join".into())
            .spawn(move || {
                let _ = tx.send(thread.join());
            })
            .ok()?;
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    }

    fn root(parent: &std::path::Path) -> (tempfile::TempDir, File) {
        let dir = tempfile::Builder::new()
            .prefix(&format!("robotou-test-{}-", std::process::id()))
            .tempdir_in(parent)
            .unwrap();
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join(".owner"))
            .unwrap();
        (dir, owner)
    }

    #[test]
    fn sweep_keeps_a_locked_root_and_removes_it_after_release() {
        let parent = tempfile::tempdir().unwrap();
        let (dir, owner) = root(parent.path());
        let path = dir.keep();
        owner.lock().unwrap();
        sweep_stale_roots_in(parent.path());
        assert!(path.exists(), "a live owner's root was removed");
        owner.unlock().unwrap();
        drop(owner);
        sweep_stale_roots_in(parent.path());
        assert!(!path.exists(), "a released root was retained");
    }

    #[test]
    fn creation_is_ordered_before_two_competing_sweepers() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().to_path_buf();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let creator = std::thread::spawn(move || {
            make_root_in(&path, || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            })
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..2 {
            let parent = parent.path().to_path_buf();
            let done = done_tx.clone();
            std::thread::spawn(move || {
                sweep_stale_roots_in(&parent);
                done.send(()).unwrap();
            });
        }
        assert!(
            done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "a sweeper passed creation's parent lock"
        );
        release_tx.send(()).unwrap();
        let root = match join_before(creator, Instant::now() + Duration::from_secs(2)) {
            Some(Ok(root)) => root,
            Some(Err(error)) => std::panic::resume_unwind(error),
            None => panic!("temporary-root creator did not finish before its deadline"),
        };
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            root.dir.path().exists(),
            "a sweeper removed the new live root"
        );
    }
}
