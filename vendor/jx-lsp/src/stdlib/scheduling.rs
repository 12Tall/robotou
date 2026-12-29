// Standard library reference for generated Rust and other hosts.
use std::sync::{Condvar, Mutex, MutexGuard};
pub use std::thread::JoinHandle;
pub use std::time::Instant;

pub fn now() -> Result<Instant, &'static str> {
    Ok(Instant::now())
}

pub fn spawn<T: Send + 'static>(
    name: &str,
    run: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<JoinHandle<T>> {
    std::thread::Builder::new().name(name.into()).spawn(run)
}

pub fn parallelism() -> Option<usize> {
    std::thread::available_parallelism().ok().map(|n| n.get())
}

#[derive(Default)]
pub struct Event(Condvar);

impl Event {
    pub fn notify_all(&self) {
        self.0.notify_all();
    }

    pub fn wait<'a, T>(
        &self,
        _: &'a Mutex<T>,
        guard: MutexGuard<'a, T>,
        until: Option<Instant>,
    ) -> (MutexGuard<'a, T>, Result<(), &'static str>) {
        let guard = match until {
            Some(until) => {
                self.0
                    .wait_timeout(guard, until.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .0
            }
            None => self.0.wait(guard).unwrap(),
        };
        (guard, Ok(()))
    }
}
