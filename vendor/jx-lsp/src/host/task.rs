//! Absolute CLOCK_MONOTONIC deadlines and group-local notifications.
use super::syscall;
use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU32, Ordering},
};
use std::time::Duration;

pub(crate) type Instant = Duration;
const CLOCK_ERROR: &str = "monotonic clock unavailable";

pub(crate) fn clock(id: i32) -> Option<(i64, i64)> {
    let mut ts = [0i64; 2];
    // SAFETY: clock_gettime writes one Linux LP64 timespec.
    unsafe { syscall(228, [id as usize, ts.as_mut_ptr() as usize, 0, 0, 0, 0]) }.ok()?;
    (0..1_000_000_000)
        .contains(&ts[1])
        .then_some((ts[0], ts[1]))
}

pub(crate) fn now() -> Result<Instant, &'static str> {
    let (seconds, nanos) = clock(1).ok_or(CLOCK_ERROR)?;
    Ok(Duration::new(
        u64::try_from(seconds).map_err(|_| CLOCK_ERROR)?,
        nanos as u32,
    ))
}

pub(crate) fn random(bytes: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: getrandom writes at most bytes.len() bytes into this live slice.
    unsafe { syscall(318, [bytes.as_mut_ptr() as usize, bytes.len(), 0, 0, 0, 0]) }
}

pub(crate) fn parallelism() -> Option<usize> {
    let mut mask = [0u64; 128];
    // SAFETY: sched_getaffinity for the calling thread, sized writable mask.
    unsafe {
        syscall(
            204,
            [0, size_of_val(&mask), mask.as_mut_ptr() as usize, 0, 0, 0],
        )
    }
    .ok()?;
    Some(mask.iter().map(|w| w.count_ones() as usize).sum())
}

#[derive(Default)]
pub(crate) struct Event(AtomicU32);

impl Event {
    pub(crate) fn notify_all(&self) {
        self.0.fetch_add(1, Ordering::Release);
        // SAFETY: private futex wake on a live, aligned atomic word.
        unsafe {
            let _ = syscall(
                202,
                [self.0.as_ptr() as usize, 129, i32::MAX as usize, 0, 0, 0],
            );
        }
    }

    // Sample under the same lock as the predicate. A concurrent notification
    // after unlocking changes the expected word and prevents sleeping.
    pub(crate) fn wait<'a, T>(
        &self,
        lock: &'a Mutex<T>,
        guard: MutexGuard<'a, T>,
        until: Option<Instant>,
    ) -> (MutexGuard<'a, T>, Result<(), &'static str>) {
        let ticket = self.0.load(Ordering::Acquire);
        let ts = until.map(|d| [d.as_secs(), d.subsec_nanos() as u64]);
        let timeout = ts.as_ref().map_or(0, |t| t.as_ptr() as usize);
        drop(guard);
        // SAFETY: WAIT_BITSET_PRIVATE consumes an absolute monotonic timespec
        // (or NULL). The atomic and optional timespec live through the call.
        let result = unsafe {
            syscall(
                202,
                [
                    self.0.as_ptr() as usize,
                    137,
                    ticket as usize,
                    timeout,
                    0,
                    u32::MAX as usize,
                ],
            )
        };
        let status = match result {
            Ok(_) => Ok(()),
            // EINTR, EAGAIN or ETIMEDOUT: recheck state and deadline under lock.
            Err(e) if matches!(e.raw_os_error(), Some(4 | 11 | 110)) => Ok(()),
            Err(_) => Err("worker wait failed"),
        };
        (lock.lock().unwrap(), status)
    }
}

#[cfg(any(target_env = "gnu", target_env = "musl"))]
#[path = "thread.rs"]
mod thread;
#[cfg(not(any(target_env = "gnu", target_env = "musl")))]
pub(crate) use std::thread::JoinHandle;
#[cfg(any(target_env = "gnu", target_env = "musl"))]
pub(crate) use thread::{JoinHandle, spawn};
#[cfg(not(any(target_env = "gnu", target_env = "musl")))]
pub(crate) fn spawn<T: Send + 'static>(
    name: &str,
    run: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<JoinHandle<T>> {
    std::thread::Builder::new().name(name.into()).spawn(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn repeated_notifications_recheck_state_across_unlock_and_wait() {
        let event = Arc::new(Event::default());
        let state = Arc::new(Mutex::new(0));
        let until = now().unwrap() + Duration::from_secs(5);
        let child = {
            let event = event.clone();
            let state = state.clone();
            spawn("jx-wake-test", move || {
                let mut guard = state.lock().unwrap();
                while *guard < 200 {
                    if *guard % 2 == 1 {
                        *guard += 1;
                        event.notify_all();
                    } else {
                        assert!(now().unwrap() < until);
                        let (next, status) = event.wait(&state, guard, Some(until));
                        status.unwrap();
                        guard = next;
                    }
                }
            })
            .unwrap()
        };
        let mut guard = state.lock().unwrap();
        while *guard < 200 {
            if *guard % 2 == 0 {
                *guard += 1;
                event.notify_all();
                event.notify_all();
            }
            assert!(now().unwrap() < until);
            let (next, status) = event.wait(&state, guard, Some(until));
            status.unwrap();
            guard = next;
        }
        drop(guard);
        child.join().unwrap();
    }
}
