use super::*;
use crate::module::tests::Fixture;
use std::io;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

// Rendezvous inside a real JX print, not between calls to the scheduler. The
// controller can hold one VM in its first task until another steals its work.
struct Probe(Sender<(String, thread::ThreadId, Sender<()>)>);
impl Write for Probe {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        unreachable!()
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
        let (release, rx) = mpsc::channel();
        self.0
            .send((args.to_string(), thread::current().id(), release))
            .unwrap();
        rx.recv_timeout(TIMEOUT).map_err(io::Error::other)
    }
}

#[test]
fn two_live_vms_steal_only_unstarted_work_and_pin_resumptions() {
    let dir = Fixture::new();
    let path = dir.write(
        "tasks.jx",
        r#"
fn hold(){ print(0); yieldNow(); print(3); return 0 }
fn other(){ print(1); return 0 }
fn third(){ print(2); awaitTask(0); print(4); return 0 }
"#,
    );
    let file = FileSource::open(&path).unwrap();
    dir.write("tasks.jx", "print(99)"); // workers must not reopen the path
    let names = ["hold".into(), "other".into(), "third".into()];
    for steal in [false, true] {
        let pool = Pool {
            state: Mutex::new(State::new(3, 2, steal)),
            changed: Condvar::new(),
        };
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let (pool, file, names) = (&pool, &file, &names);
            for worker in 0..2 {
                let mut probe = Probe(tx.clone());
                scope.spawn(move || {
                    if let Err(e) = pool.worker(worker, file, names, &mut probe) {
                        pool.fail(e);
                    }
                });
            }
            let next = || rx.recv_timeout(TIMEOUT).unwrap();
            let mut first = [next(), next()];
            first.sort_by_key(|row| row.0.clone());
            let [(a, left, release_a), (b, right, release_b)] = first;
            assert_eq!((a.as_str(), b.as_str()), ("0\n", "1\n"));
            assert_ne!(left, right);
            release_b.send(()).unwrap();
            if !steal {
                release_a.send(()).unwrap();
            }
            let (c, owner, release_c) = next();
            assert_eq!(c, "2\n");
            assert_eq!(owner, if steal { right } else { left });
            release_c.send(()).unwrap();
            if steal {
                release_a.send(()).unwrap();
            }
            for (expected, tid) in [("3\n", left), ("4\n", owner)] {
                let (text, actual, release) = next();
                assert_eq!((text.as_str(), actual), (expected, tid));
                release.send(()).unwrap();
            }
        });
        let state = pool.state.into_inner().unwrap();
        assert!(state.failure.is_none());
        assert_eq!(state.remaining, 0);
        assert_eq!(state.steals, usize::from(steal));
        assert!(
            state
                .queues
                .iter()
                .all(|q| q.fresh.is_empty() && q.pinned.is_empty())
        );
    }
}

#[test]
fn completion_and_wait_registration_commute_without_duplicate_wakeups() {
    for finish_first in [true, false] {
        let mut state = State::new(2, 2, true);
        assert_eq!(state.claim(0), Some(0));
        assert_eq!(state.claim(1), Some(1));
        if finish_first {
            state.report(1, None).unwrap();
        }
        state
            .report(0, Some((Request::Wait(1), Pos { line: 1, col: 1 })))
            .unwrap();
        if !finish_first {
            state.report(1, None).unwrap();
        }
        assert_eq!(state.claim(1), None);
        assert_eq!(state.claim(0), Some(0));
        assert_eq!(state.claim(0), None);
        state.report(0, None).unwrap();
        assert_eq!(state.remaining, 0);
    }
}
