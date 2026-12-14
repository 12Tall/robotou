//! Bounded, deadline-aware delivery for optional unary requests.
//!
//! A ticket deadline bounds client-side delivery and retained state; it cannot interrupt a generic
//! `Write` blocked in the kernel. Future completion cancellation must remain typed and
//! capability-gated rather than turning this lane into a generic timed `open` API.
//!
//! Lock order when both registries are needed: `DeadlineLane::state` before `Shared::replies`.
//! Other nested acquisitions are `Shared::replies` -> ticket `inner` while `Shared::end` drains
//! waiters, and `writer` -> failure timestamp / `replies` / ticket `inner` in the sender. The
//! legacy channel paths retain the allowed `Shared::channels` -> `Window` state edge: window state
//! is a leaf lock, and no path acquires `channels` (or another client lock) while holding it.
//! `take_channel` likewise closes its fallback window while the channels lookup temporary remains
//! alive. Other registry scrutinees must not accidentally introduce nested application locks.

use std::collections::{HashMap, VecDeque};
use std::io;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{kind_of, lock, Reply, Shared};
use crate::proto::{write_frame, Frame};

pub(super) const MAX_QUEUED: usize = 32;
pub(super) const MAX_LIVE: usize = 64;
pub(super) const MAX_DEADLINE_REPLY: usize = 64 * 1024;

#[derive(Clone, Default)]
pub(super) struct DeadlineRuntime {
    #[cfg(test)]
    hooks: Arc<TestHooks>,
}

#[cfg(test)]
#[derive(Clone)]
struct TestHooks {
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
    worker_started: Arc<dyn Fn(WorkerKind) + Send + Sync>,
    worker_exited: Arc<dyn Fn(WorkerKind) + Send + Sync>,
    sender_holds_writer: Arc<dyn Fn() + Send + Sync>,
    sender_finished_write: Arc<dyn Fn() + Send + Sync>,
    deadline_before_wait: Arc<dyn Fn() + Send + Sync>,
    deadline_after_wake: Arc<dyn Fn() + Send + Sync>,
    admission_before_lock: Arc<dyn Fn() + Send + Sync>,
    admission_holds_lane: Arc<dyn Fn() + Send + Sync>,
    classification_before_lane: Arc<dyn Fn() + Send + Sync>,
    reader_received_frame: Arc<dyn Fn() + Send + Sync>,
    reader_before_receive: Arc<dyn Fn() + Send + Sync>,
    reader_between_failure_and_end: Arc<dyn Fn() + Send + Sync>,
    reader_after_deadline_wake: Arc<dyn Fn() + Send + Sync>,
    reader_after_owner_classified: Arc<dyn Fn() + Send + Sync>,
    reader_before_multipart_validation: Arc<dyn Fn() + Send + Sync>,
    legacy_before_window_close: Arc<dyn Fn() + Send + Sync>,
    legacy_before_credit_give: Arc<dyn Fn() + Send + Sync>,
    channels_lock_contended: Arc<dyn Fn() + Send + Sync>,
    retained_reply_bodies: Arc<AtomicUsize>,
}

#[cfg(test)]
impl Default for TestHooks {
    fn default() -> Self {
        Self {
            now: Arc::new(Instant::now),
            worker_started: Arc::new(|_| {}),
            worker_exited: Arc::new(|_| {}),
            sender_holds_writer: Arc::new(|| {}),
            sender_finished_write: Arc::new(|| {}),
            deadline_before_wait: Arc::new(|| {}),
            deadline_after_wake: Arc::new(|| {}),
            admission_before_lock: Arc::new(|| {}),
            admission_holds_lane: Arc::new(|| {}),
            classification_before_lane: Arc::new(|| {}),
            reader_received_frame: Arc::new(|| {}),
            reader_before_receive: Arc::new(|| {}),
            reader_between_failure_and_end: Arc::new(|| {}),
            reader_after_deadline_wake: Arc::new(|| {}),
            reader_after_owner_classified: Arc::new(|| {}),
            reader_before_multipart_validation: Arc::new(|| {}),
            legacy_before_window_close: Arc::new(|| {}),
            legacy_before_credit_give: Arc::new(|| {}),
            channels_lock_contended: Arc::new(|| {}),
            retained_reply_bodies: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[derive(Clone, Default)]
struct RetainedReplyBodies {
    #[cfg(test)]
    count: Arc<AtomicUsize>,
}

impl RetainedReplyBodies {
    fn added(&self) {
        #[cfg(test)]
        self.count.fetch_add(1, Ordering::SeqCst);
    }

    fn removed(&self) {
        #[cfg(test)]
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkerKind {
    Sender,
    Deadline,
}

impl DeadlineRuntime {
    pub(super) fn now(&self) -> Instant {
        #[cfg(test)]
        return (self.hooks.now)();
        #[cfg(not(test))]
        Instant::now()
    }

    fn retained_reply_body_counter(&self) -> RetainedReplyBodies {
        RetainedReplyBodies {
            #[cfg(test)]
            count: Arc::clone(&self.hooks.retained_reply_bodies),
        }
    }

    fn worker_started(&self, kind: WorkerKind) {
        #[cfg(test)]
        (self.hooks.worker_started)(kind);
        #[cfg(not(test))]
        let _ = kind;
    }

    fn worker_exited(&self, kind: WorkerKind) {
        #[cfg(test)]
        (self.hooks.worker_exited)(kind);
        #[cfg(not(test))]
        let _ = kind;
    }

    fn sender_holds_writer(&self) {
        #[cfg(test)]
        (self.hooks.sender_holds_writer)();
    }

    fn sender_finished_write(&self) {
        #[cfg(test)]
        (self.hooks.sender_finished_write)();
    }

    fn deadline_before_wait(&self) {
        #[cfg(test)]
        (self.hooks.deadline_before_wait)();
    }

    #[cfg(test)]
    fn deadline_after_wake(&self) {
        (self.hooks.deadline_after_wake)();
    }

    fn admission_before_lock(&self) {
        #[cfg(test)]
        (self.hooks.admission_before_lock)();
    }

    fn admission_holds_lane(&self) {
        #[cfg(test)]
        (self.hooks.admission_holds_lane)();
    }

    pub(super) fn classification_before_lane(&self) {
        #[cfg(test)]
        (self.hooks.classification_before_lane)();
    }

    pub(super) fn reader_received_frame(&self) {
        #[cfg(test)]
        (self.hooks.reader_received_frame)();
    }

    pub(super) fn reader_before_receive(&self) {
        #[cfg(test)]
        (self.hooks.reader_before_receive)();
    }

    pub(super) fn reader_between_failure_and_end(&self) {
        #[cfg(test)]
        (self.hooks.reader_between_failure_and_end)();
    }

    pub(super) fn reader_after_deadline_wake(&self) {
        #[cfg(test)]
        (self.hooks.reader_after_deadline_wake)();
    }

    pub(super) fn reader_after_owner_classified(&self) {
        #[cfg(test)]
        (self.hooks.reader_after_owner_classified)();
    }

    pub(super) fn reader_before_multipart_validation(&self) {
        #[cfg(test)]
        (self.hooks.reader_before_multipart_validation)();
    }

    pub(super) fn legacy_before_window_close(&self) {
        #[cfg(test)]
        (self.hooks.legacy_before_window_close)();
    }

    pub(super) fn legacy_before_credit_give(&self) {
        #[cfg(test)]
        (self.hooks.legacy_before_credit_give)();
    }

    #[cfg(test)]
    pub(super) fn channels_lock_contended(&self) {
        (self.hooks.channels_lock_contended)();
    }

    #[cfg(test)]
    pub(super) fn testing(
        now: Arc<dyn Fn() -> Instant + Send + Sync>,
        worker_started: Arc<dyn Fn(WorkerKind) + Send + Sync>,
    ) -> Self {
        Self {
            hooks: Arc::new(TestHooks {
                now,
                worker_started,
                ..TestHooks::default()
            }),
        }
    }

    #[cfg(test)]
    pub(super) fn with_hooks(
        mut self,
        worker_exited: Arc<dyn Fn(WorkerKind) + Send + Sync>,
        sender_holds_writer: Arc<dyn Fn() + Send + Sync>,
        deadline_before_wait: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.worker_exited = worker_exited;
        hooks.sender_holds_writer = sender_holds_writer;
        hooks.deadline_before_wait = deadline_before_wait;
        self
    }

    #[cfg(test)]
    pub(super) fn with_reader_wait_hook(
        mut self,
        reader_before_receive: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).reader_before_receive = reader_before_receive;
        self
    }

    #[cfg(test)]
    pub(super) fn retained_reply_bodies(&self) -> usize {
        self.hooks.retained_reply_bodies.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn with_sender_finished_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        Arc::make_mut(&mut self.hooks).sender_finished_write = hook;
        self
    }

    #[cfg(test)]
    pub(super) fn with_deadline_after_wake_hook(
        mut self,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).deadline_after_wake = hook;
        self
    }

    #[cfg(test)]
    pub(super) fn with_lock_order_hooks(
        mut self,
        admission_holds_lane: Arc<dyn Fn() + Send + Sync>,
        classification_before_lane: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.admission_holds_lane = admission_holds_lane;
        hooks.classification_before_lane = classification_before_lane;
        self
    }

    #[cfg(test)]
    pub(super) fn with_reader_race_hooks(
        mut self,
        between_failure_and_end: Arc<dyn Fn() + Send + Sync>,
        after_deadline_wake: Arc<dyn Fn() + Send + Sync>,
        after_owner_classified: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.reader_between_failure_and_end = between_failure_and_end;
        hooks.reader_after_deadline_wake = after_deadline_wake;
        hooks.reader_after_owner_classified = after_owner_classified;
        self
    }

    #[cfg(test)]
    pub(super) fn with_multipart_validation_hook(
        mut self,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).reader_before_multipart_validation = hook;
        self
    }

    #[cfg(test)]
    pub(super) fn with_legacy_channel_hooks(
        mut self,
        before_window_close: Arc<dyn Fn() + Send + Sync>,
        before_credit_give: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let hooks = Arc::make_mut(&mut self.hooks);
        hooks.legacy_before_window_close = before_window_close;
        hooks.legacy_before_credit_give = before_credit_give;
        self
    }

    #[cfg(test)]
    pub(super) fn with_channels_contended_hook(
        mut self,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Arc::make_mut(&mut self.hooks).channels_lock_contended = hook;
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalKind {
    TimedOut,
    Canceled,
    ConnectionEnded,
    InvalidData,
}

enum Outcome {
    Pending,
    Reply(Reply),
    Error(TerminalKind),
    Consumed,
}

pub(super) struct TicketState {
    pub(super) id: u64,
    pub(super) deadline: Instant,
    inner: Mutex<Outcome>,
    ready: Condvar,
    retained_reply_bodies: RetainedReplyBodies,
}

impl TicketState {
    fn new(id: u64, deadline: Instant, retained_reply_bodies: RetainedReplyBodies) -> Self {
        Self {
            id,
            deadline,
            inner: Mutex::new(Outcome::Pending),
            ready: Condvar::new(),
            retained_reply_bodies,
        }
    }

    pub(super) fn is_pending(&self) -> bool {
        matches!(*lock(&self.inner), Outcome::Pending)
    }

    fn transition(&self, outcome: Outcome) -> bool {
        let mut inner = lock(&self.inner);
        if !matches!(*inner, Outcome::Pending) {
            return false;
        }
        if matches!(outcome, Outcome::Reply(_)) {
            self.retained_reply_bodies.added();
        }
        *inner = outcome;
        self.ready.notify_all();
        true
    }

    pub(super) fn timed_out(&self) -> bool {
        self.transition(Outcome::Error(TerminalKind::TimedOut))
    }

    pub(super) fn canceled(&self) -> bool {
        self.transition(Outcome::Error(TerminalKind::Canceled))
    }

    pub(super) fn connection_ended(&self) -> bool {
        self.transition(Outcome::Error(TerminalKind::ConnectionEnded))
    }

    pub(super) fn invalid_data(&self) -> bool {
        self.transition(Outcome::Error(TerminalKind::InvalidData))
    }

    pub(super) fn accept_reply(&self, reply: Reply, now: Instant) {
        if now >= self.deadline {
            self.timed_out();
        } else if !reply.opened().is_empty() {
            self.invalid_data();
        } else {
            self.transition(Outcome::Reply(reply));
        }
    }

    fn take_result(&self) -> Option<io::Result<Value>> {
        let mut inner = lock(&self.inner);
        let outcome = std::mem::replace(&mut *inner, Outcome::Consumed);
        match outcome {
            Outcome::Pending => {
                *inner = Outcome::Pending;
                None
            }
            Outcome::Consumed => None,
            Outcome::Reply(reply) => {
                self.retained_reply_bodies.removed();
                Some(reply_result(reply))
            }
            Outcome::Error(kind) => Some(Err(terminal_error(kind))),
        }
    }
}

impl Drop for TicketState {
    fn drop(&mut self) {
        if matches!(self.inner.get_mut(), Ok(Outcome::Reply(_))) {
            self.retained_reply_bodies.removed();
        }
    }
}

fn reply_result(reply: Reply) -> io::Result<Value> {
    match (reply.ok, reply.error) {
        (_, Some(error)) => Err(io::Error::new(kind_of(&error.code), error.message)),
        (ok, None) => Ok(ok.unwrap_or(Value::Null)),
    }
}

fn terminal_error(kind: TerminalKind) -> io::Error {
    let (kind, message) = match kind {
        TerminalKind::TimedOut => (io::ErrorKind::TimedOut, "the request deadline elapsed"),
        TerminalKind::Canceled => (io::ErrorKind::Interrupted, "the request was canceled"),
        TerminalKind::ConnectionEnded => (io::ErrorKind::ConnectionAborted, "the connection ended"),
        TerminalKind::InvalidData => (io::ErrorKind::InvalidData, "an invalid unary reply"),
    };
    io::Error::new(kind, message)
}

struct Job {
    id: u64,
    frame: Frame,
    ticket: Arc<TicketState>,
}

#[derive(Clone, Copy)]
struct ActiveSend {
    id: u64,
    deadline: Instant,
}

struct LaneState {
    queue: VecDeque<Job>,
    tickets: HashMap<u64, Weak<TicketState>>,
    live: usize,
    active: Option<ActiveSend>,
    stalled: bool,
    stopping: bool,
}

pub(super) struct DeadlineLane {
    shared: Weak<Shared>,
    runtime: DeadlineRuntime,
    state: Mutex<LaneState>,
    changed: Condvar,
}

impl DeadlineLane {
    pub(super) fn new(shared: &Arc<Shared>) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::downgrade(shared),
            runtime: shared.deadline_runtime.clone(),
            state: Mutex::new(LaneState {
                queue: VecDeque::new(),
                tickets: HashMap::new(),
                live: 0,
                active: None,
                stalled: false,
                stopping: false,
            }),
            changed: Condvar::new(),
        })
    }

    pub(super) fn start_workers(lane: &Arc<Self>) {
        for (kind, worker) in [
            (WorkerKind::Sender, sender_worker as fn(Weak<DeadlineLane>)),
            (
                WorkerKind::Deadline,
                deadline_worker as fn(Weak<DeadlineLane>),
            ),
        ] {
            let weak = Arc::downgrade(lane);
            let runtime = lane.runtime.clone();
            runtime.worker_started(kind);
            std::thread::spawn(move || {
                worker(weak);
                runtime.worker_exited(kind);
            });
        }
    }

    pub(super) fn admit(
        self: &Arc<Self>,
        shared: &Arc<Shared>,
        id: u64,
        deadline: Instant,
        frame: Frame,
    ) -> io::Result<RequestTicket> {
        self.runtime.admission_before_lock();
        let mut lane = lock(&self.state);
        self.runtime.admission_holds_lane();
        if lane.stopping || shared.ended.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the connection ended",
            ));
        }
        if lane.stalled || lane.queue.len() >= MAX_QUEUED || lane.live >= MAX_LIVE {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the deadline request lane is full",
            ));
        }
        let ticket = Arc::new(TicketState::new(
            id,
            deadline,
            self.runtime.retained_reply_body_counter(),
        ));
        {
            let mut replies = lock(&shared.replies);
            if shared.ended.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the connection ended",
                ));
            }
            replies.insert(id, super::ReplyWaiter::Deadline(Arc::downgrade(&ticket)));
        }
        lane.live += 1;
        lane.tickets.insert(id, Arc::downgrade(&ticket));
        lane.queue.push_back(Job {
            id,
            frame,
            ticket: Arc::clone(&ticket),
        });
        self.changed.notify_all();
        Ok(RequestTicket {
            state: ticket,
            shared: Arc::downgrade(shared),
            lane: Arc::downgrade(self),
            released: AtomicBool::new(false),
        })
    }

    fn remove_queued(&self, id: u64) {
        let mut lane = lock(&self.state);
        lane.queue.retain(|job| job.id != id);
        self.changed.notify_all();
    }

    fn release_slot(&self, id: u64) {
        let mut lane = lock(&self.state);
        if lane.tickets.remove(&id).is_some() {
            lane.live -= 1;
        }
        lane.queue.retain(|job| job.id != id);
        self.changed.notify_all();
    }

    pub(super) fn ticket(&self, id: u64) -> Option<Arc<TicketState>> {
        lock(&self.state).tickets.get(&id).and_then(Weak::upgrade)
    }

    pub(super) fn stop(&self) {
        lock(&self.state).stopping = true;
        self.changed.notify_all();
    }

    #[cfg(test)]
    pub(super) fn wake_for_test(&self) {
        self.changed.notify_all();
    }

    #[cfg(test)]
    pub(super) fn counts(&self) -> (usize, usize, Option<u64>, bool) {
        let lane = lock(&self.state);
        (
            lane.live,
            lane.queue.len(),
            lane.active.map(|active| active.id),
            lane.stalled,
        )
    }
}

impl Drop for DeadlineLane {
    fn drop(&mut self) {
        lock(&self.state).stopping = true;
        self.changed.notify_all();
    }
}

/// A single bounded unary request. Dropping it only releases local memory and registration.
pub struct RequestTicket {
    state: Arc<TicketState>,
    shared: Weak<Shared>,
    lane: Weak<DeadlineLane>,
    released: AtomicBool,
}

impl std::fmt::Debug for RequestTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestTicket")
            .field("pending", &self.state.is_pending())
            .finish_non_exhaustive()
    }
}

impl RequestTicket {
    pub fn try_result(&mut self) -> Option<io::Result<Value>> {
        let result = self.state.take_result();
        if result.is_some() {
            self.release();
        }
        result
    }

    pub fn wait(mut self) -> io::Result<Value> {
        loop {
            if let Some(result) = self.try_result() {
                return result;
            }
            let mut inner = lock(&self.state.inner);
            while matches!(*inner, Outcome::Pending) {
                inner = self
                    .state
                    .ready
                    .wait(inner)
                    .unwrap_or_else(|error| error.into_inner());
            }
        }
    }

    pub fn cancel(&mut self) {
        if self.state.canceled() {
            self.deregister();
        }
    }

    fn deregister(&self) {
        if let Some(shared) = self.shared.upgrade() {
            let mut replies = lock(&shared.replies);
            if matches!(replies.get(&self.state.id), Some(super::ReplyWaiter::Deadline(waiter)) if waiter.ptr_eq(&Arc::downgrade(&self.state)))
            {
                replies.remove(&self.state.id);
            }
            drop(replies);
            shared.wake_reader();
        }
        if let Some(lane) = self.lane.upgrade() {
            lane.remove_queued(self.state.id);
        }
    }

    fn release(&mut self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.deregister();
            if let Some(lane) = self.lane.upgrade() {
                lane.release_slot(self.state.id);
            }
        }
    }
}

impl Drop for RequestTicket {
    fn drop(&mut self) {
        if self.state.is_pending() {
            self.state.canceled();
        }
        self.release();
    }
}

fn sender_worker(weak: Weak<DeadlineLane>) {
    loop {
        let Some(lane) = weak.upgrade() else {
            return;
        };
        let job = {
            let mut state = lock(&lane.state);
            while state.queue.is_empty() && !state.stopping {
                state = lane
                    .changed
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
            if state.stopping {
                return;
            }
            let job = state.queue.pop_front().expect("queue was not empty");
            state.active = Some(ActiveSend {
                id: job.id,
                deadline: job.ticket.deadline,
            });
            job
        };
        let Some(shared) = lane.shared.upgrade() else {
            return;
        };
        let sent = {
            let mut writer = lock(&shared.writer);
            lane.runtime.sender_holds_writer();
            // This post-lock check prevents an expired or canceled queued request reaching wire.
            let registered = matches!(
                lock(&shared.replies).get(&job.id),
                Some(super::ReplyWaiter::Deadline(waiter))
                    if waiter.ptr_eq(&Arc::downgrade(&job.ticket))
            );
            let now = lane.runtime.now();
            if !registered || !job.ticket.is_pending() || now >= job.ticket.deadline {
                if now >= job.ticket.deadline && job.ticket.timed_out() {
                    lock(&shared.replies).remove(&job.id);
                    shared.wake_reader();
                }
                Ok(())
            } else if shared.ended.load(Ordering::Acquire) {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the connection ended",
                ))
            } else {
                write_frame(&mut *writer, &job.frame)
            }
        };
        lane.runtime.sender_finished_write();
        if sent.is_err() {
            shared.note_write_failed(lane.runtime.now(), job.frame.body.len());
            lock(&shared.replies).remove(&job.id);
            job.ticket.connection_ended();
        }
        let mut state = lock(&lane.state);
        if state.active.is_some_and(|active| active.id == job.id) {
            state.active = None;
            state.stalled = false;
        }
        lane.changed.notify_all();
    }
}

fn deadline_worker(weak: Weak<DeadlineLane>) {
    loop {
        let Some(lane) = weak.upgrade() else {
            return;
        };
        let expired = {
            let mut state = lock(&lane.state);
            loop {
                if state.stopping {
                    return;
                }
                let now = lane.runtime.now();
                if state.active.is_some_and(|active| now >= active.deadline) {
                    state.stalled = true;
                }
                let mut expired = Vec::new();
                let mut nearest = state
                    .active
                    .and_then(|active| (now < active.deadline).then_some(active.deadline));
                state.tickets.retain(|id, weak| {
                    let Some(ticket) = weak.upgrade() else {
                        return false;
                    };
                    if ticket.is_pending() {
                        if now >= ticket.deadline {
                            expired.push((*id, ticket));
                        } else {
                            nearest =
                                Some(nearest.map_or(ticket.deadline, |at| at.min(ticket.deadline)));
                        }
                    }
                    true
                });
                if !expired.is_empty() {
                    break expired;
                }
                let wait = nearest.map_or(Duration::from_secs(3600), |at| {
                    at.saturating_duration_since(now)
                });
                lane.runtime.deadline_before_wait();
                let (next, _) = lane
                    .changed
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|error| error.into_inner());
                state = next;
                #[cfg(test)]
                {
                    drop(state);
                    lane.runtime.deadline_after_wake();
                    state = lock(&lane.state);
                }
                // Re-evaluate every predicate under the same guard before sleeping again.
            }
        };
        if let Some(shared) = lane.shared.upgrade() {
            for (id, ticket) in expired {
                if ticket.timed_out() {
                    lock(&shared.replies).remove(&id);
                }
                lane.remove_queued(id);
            }
            shared.wake_reader();
        } else {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
