//! The sending side of a channel's flow control: how many bytes the reader still takes.

#[cfg(test)]
use std::sync::Arc;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::proto::WINDOW;

/// What a [`Window::take`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    Yes,
    /// The channel or its connection ended.
    Closed,
    /// The reader took nothing back for the whole wait.
    TimedOut,
}

/// Bytes a sender may still send on a channel. It starts at [`WINDOW`]; sending takes from it,
/// the reader's credit gives back.
#[derive(Debug)]
pub struct Window {
    state: Mutex<State>,
    changed: Condvar,
    #[cfg(test)]
    hooks: TestHooks,
}

#[cfg(test)]
struct TestHooks {
    before_close: Arc<dyn Fn() + Send + Sync>,
    before_give: Arc<dyn Fn() + Send + Sync>,
    after_give: Arc<dyn Fn() + Send + Sync>,
}

#[cfg(test)]
impl std::fmt::Debug for TestHooks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("TestHooks").finish_non_exhaustive()
    }
}

#[cfg(test)]
impl Default for TestHooks {
    fn default() -> Self {
        Self {
            before_close: Arc::new(|| {}),
            before_give: Arc::new(|| {}),
            after_give: Arc::new(|| {}),
        }
    }
}

#[derive(Debug)]
struct State {
    available: u64,
    /// Bytes sent since this channel opened.
    taken: u64,
    /// Credit received since this channel opened.
    credited: u64,
    closed: bool,
}

impl Default for Window {
    fn default() -> Window {
        Window {
            state: Mutex::new(State {
                available: WINDOW,
                taken: 0,
                credited: 0,
                closed: false,
            }),
            changed: Condvar::new(),
            #[cfg(test)]
            hooks: TestHooks::default(),
        }
    }
}

impl Window {
    #[cfg(test)]
    pub(crate) fn with_test_hooks(
        before_close: Arc<dyn Fn() + Send + Sync>,
        before_give: Arc<dyn Fn() + Send + Sync>,
        after_give: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            hooks: TestHooks {
                before_close,
                before_give,
                after_give,
            },
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes `n` bytes (at most [`WINDOW`]), waiting while fewer are left, up to `wait` (`None`:
    /// as long as it takes).
    pub fn take(&self, n: usize, wait: Option<Duration>) -> Taken {
        let n = (n as u64).min(WINDOW);
        let since = Instant::now();
        let mut state = self.state();
        loop {
            if state.closed {
                return Taken::Closed;
            }
            if state.available >= n {
                state.available -= n;
                state.taken = state.taken.saturating_add(n);
                return Taken::Yes;
            }
            let left = match wait {
                None => Duration::from_secs(3600),
                Some(wait) => match wait.checked_sub(since.elapsed()) {
                    Some(left) if !left.is_zero() => left,
                    _ => return Taken::TimedOut,
                },
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// The reader took back `n` bytes.
    pub fn give(&self, n: u32) {
        #[cfg(test)]
        (self.hooks.before_give)();
        let mut state = self.state();
        state.available = state.available.saturating_add(u64::from(n));
        state.credited = state.credited.saturating_add(u64::from(n));
        self.changed.notify_all();
        #[cfg(test)]
        (self.hooks.after_give)();
    }

    /// Bytes taken since this channel opened.
    pub fn taken(&self) -> u64 {
        self.state().taken
    }

    /// Waits until at least `wanted` bytes have been credited, or until the channel ends or the
    /// wait elapses.
    pub fn wait_credited(&self, wanted: u64, wait: Duration) -> Taken {
        let since = Instant::now();
        let mut state = self.state();
        loop {
            if state.credited >= wanted {
                return Taken::Yes;
            }
            if state.closed {
                return Taken::Closed;
            }
            let Some(left) = wait.checked_sub(since.elapsed()).filter(|d| !d.is_zero()) else {
                return Taken::TimedOut;
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Whether the channel ended.
    pub fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// The channel ended: whoever waits stops waiting.
    pub fn close(&self) {
        #[cfg(test)]
        (self.hooks.before_close)();
        self.state().closed = true;
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_sender_waits_for_credit_and_stops_at_the_end() {
        let window = Arc::new(Window::default());
        assert_eq!(window.take(WINDOW as usize, None), Taken::Yes);
        assert_eq!(
            window.take(1, Some(Duration::from_millis(30))),
            Taken::TimedOut
        );
        let giver = {
            let window = Arc::clone(&window);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                window.give(10);
            })
        };
        assert_eq!(window.take(10, Some(Duration::from_secs(10))), Taken::Yes);
        giver.join().unwrap();
        let closer = {
            let window = Arc::clone(&window);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                window.close();
            })
        };
        assert_eq!(window.take(1, None), Taken::Closed);
        closer.join().unwrap();
    }
}
