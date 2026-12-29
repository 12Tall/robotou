//! Structured workers. The parent alone owns join handles and results.
//! Children only see owned or immutable cells, scalar code and the stop protocol.
use super::scheduling::{self, Instant, JoinHandle, now};
use super::{
    resource::{Buffer, Lease, RangePermit, Recycle, Scratch},
    simd::{Block, prefix},
    task::Slot,
    waits::Waits,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU8, AtomicUsize, Ordering},
    mpsc::{self, RecvTimeoutError},
};
use std::task::Poll;
use std::time::Duration;

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "wait_tests.rs"]
mod wait_tests;

const LIMIT: usize = 16;
const RUNNING: u8 = 0;
const STOP: u8 = 1;
const COMMITTED: u8 = 2;
const SIBLING_FAILED: u8 = 3;
const EXPIRED: u8 = 4;
const GROUP_STOP: u8 = 5;
const SERVICE_FAILED: u8 = 6;
const DEADLINE_ERROR: &str = "task group deadline exceeded";
const CANCEL_ERROR: &str = "task group cancelled";

type Failure = &'static str;
type Notification = (Result<Instant, Failure>, Outcome);

// Closed scalar instruction set. VM formulas and AOT expressions share
// checked operations. Boolean intermediates cannot escape the type checker.
#[derive(Debug, Clone, Copy)]
pub enum Scalar {
    Add,
    Sub,
    Mul,
    Rem,
    And,
    Or,
    Xor,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl Scalar {
    #[inline]
    pub fn apply(self, a: i32, b: i32) -> Result<i32, Failure> {
        use Scalar::*;
        match self {
            Add => a.checked_add(b),
            Sub => a.checked_sub(b),
            Mul => a.checked_mul(b),
            Rem if b == 0 => return Err("worker remainder by zero"),
            Rem => a.checked_rem(b),
            And => Some(a & b),
            Or => Some(a | b),
            Xor => Some(a ^ b),
            Eq => Some(i32::from(a == b)),
            Ne => Some(i32::from(a != b)),
            Lt => Some(i32::from(a < b)),
            Le => Some(i32::from(a <= b)),
            Gt => Some(i32::from(a > b)),
            Ge => Some(i32::from(a >= b)),
        }
        .ok_or("worker i32 overflow")
    }
}

#[derive(Debug)]
enum Outcome {
    Completed(Option<Vec<i32>>),
    Written,
    Cancelled,
    Expired,
    Interrupted(Failure),
    Failed(Failure),
}

// Admission, expiration, cancellation and commits share one lock per group.
// Planned workers wait only on commit notifications, never on join handles.
#[derive(Default)]
struct Latch {
    fast: bool,
    first: Option<(usize, Failure)>,
    deadline: Option<Instant>,
    revision: Arc<AtomicUsize>,
    stopped: Option<Failure>,
    unwinding: bool,
    running: Vec<Weak<AtomicU8>>,
    waits: Waits,
    queue: VecDeque<Frame>,
    lanes: Vec<JoinHandle<()>>,
    lane_limit: Option<usize>,
    closing: bool,
}
type Control = Arc<Mutex<Latch>>;

// Worker-local snapshot. The group publishes a revision under its lock
// whenever it shortens the deadline. Cancellation has its own per-worker
// atomic, checked unconditionally by transform at the same checkpoint.
struct Watch {
    revision: Arc<AtomicUsize>,
    seen: usize,
    deadline: Option<Instant>,
}

impl Watch {
    fn checkpoint(&mut self, control: &Control) {
        if self.seen != usize::MAX && self.seen == self.revision.load(Ordering::Acquire) {
            let Some(deadline) = self.deadline else {
                return;
            };
            match now() {
                Ok(t) if t < deadline => return,
                Ok(_) => {}
                Err(e) => {
                    control.lock().unwrap().service_failed(e);
                    return;
                }
            }
        }
        let mut latch = control.lock().unwrap();
        latch.poll();
        self.deadline = latch.deadline;
        self.seen = self.revision.load(Ordering::Relaxed);
    }
}

fn duration(ms: i32) -> Result<Duration, Failure> {
    let millis = u64::try_from(ms).map_err(|_| "timeout must be non-negative")?;
    Ok(Duration::from_millis(millis))
}

impl Latch {
    fn poll(&mut self) -> Option<Failure> {
        if let Some((_, cause)) = self.first {
            return Some(cause);
        }
        if let (None, Some(deadline)) = (self.stopped, self.deadline) {
            match now() {
                Ok(t) if t >= deadline => {
                    self.stopped = Some(DEADLINE_ERROR);
                    self.broadcast(EXPIRED);
                }
                Err(e) => self.service_failed(e),
                _ => {}
            }
        }
        self.stopped
            .or(self.unwinding.then_some("task group is unwinding"))
    }

    fn service_failed(&mut self, error: Failure) {
        if self.first.is_none() && self.stopped.is_none() {
            self.stopped = Some(error);
            self.broadcast(SERVICE_FAILED);
        }
    }

    fn abort(&mut self) {
        if self.poll().is_none() {
            self.broadcast(STOP);
        }
        self.unwinding = true;
    }

    fn shorten(&mut self, until: Instant) -> bool {
        if self.poll().is_some() || self.deadline.is_some_and(|old| old <= until) {
            return false;
        }
        self.deadline = Some(until);
        // One writer under the latch. Saturation permanently falls back to
        // locking rather than allowing an old snapshot to match again.
        let next = self.revision.load(Ordering::Relaxed).saturating_add(1);
        self.revision.store(next, Ordering::Release);
        self.waits.changed.notify_all();
        self.poll();
        true
    }

    fn cancel(&mut self) -> bool {
        if self.poll().is_some() {
            return false;
        }
        self.stopped = Some(CANCEL_ERROR);
        self.broadcast(GROUP_STOP);
        true
    }

    fn register(&mut self, signal: &Arc<AtomicU8>) -> Result<Watch, Failure> {
        if let Some(cause) = self.poll() {
            return Err(cause);
        }
        self.running.retain(|w| {
            w.upgrade()
                .is_some_and(|s| s.load(Ordering::Acquire) == RUNNING)
        });
        self.running.push(Arc::downgrade(signal));
        Ok(Watch {
            revision: self.revision.clone(),
            seen: self.revision.load(Ordering::Relaxed),
            deadline: self.deadline,
        })
    }

    fn fail(&mut self, id: usize, cause: Failure) {
        self.first = Some((id, cause));
        self.broadcast(SIBLING_FAILED);
    }

    fn broadcast(&mut self, reason: u8) {
        self.waits.changed.notify_all();
        for sibling in self.running.drain(..).filter_map(|w| w.upgrade()) {
            let _ = sibling.compare_exchange(RUNNING, reason, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

// JoinHandle::is_finished() can become true before thread-local destructors
// finish. Only an actual join can publish a timed result. Lazily hand the
// worker to a single observer shared by all aliases, never one per retry.
#[derive(Debug)]
struct Observer {
    thread: Option<JoinHandle<()>>,
    done: mpsc::Receiver<Notification>,
    pending: Option<Notification>,
}

impl Observer {
    // Scheduled jobs publish directly after dropping the continuation. Only
    // dedicated threads need a helper to confirm thread-local destruction.
    fn channel() -> (mpsc::SyncSender<Notification>, Self) {
        let (publish, done) = mpsc::sync_channel(1);
        (
            publish,
            Self {
                thread: None,
                done,
                pending: None,
            },
        )
    }

    fn launch(worker: &mut Option<JoinHandle<Outcome>>) -> Result<Self, Failure> {
        let (send, receive) = mpsc::sync_channel::<JoinHandle<Outcome>>(1);
        let (publish, mut observer) = Self::channel();
        let error = "cannot start timed wait observer";
        let thread = scheduling::spawn("jx-wait", move || {
            if let Ok(handle) = receive.recv() {
                let result = handle.join().unwrap_or(Outcome::Failed("worker panicked"));
                let _ = publish.send((now(), result));
            }
        })
        .map_err(|_| error)?;
        observer.thread = Some(thread);
        // A failed spawn or handoff leaves ordinary joining available.
        if let Err(e) = send.send(worker.take().unwrap()) {
            *worker = Some(e.0);
            return Err(error);
        }
        Ok(observer)
    }

    fn observe(&mut self, until: Instant) -> Result<Option<Outcome>, Failure> {
        if self.pending.is_none() {
            let remaining = until - now()?.min(until);
            self.pending = Some(match self.done.recv_timeout(remaining) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    (now(), Outcome::Failed("timed wait observer failed"))
                }
            });
        }
        // Preserve the result for an ordinary join on clock failure or a
        // late notification. Neither case can confirm completion in time.
        if self.pending.as_ref().unwrap().0? > until {
            return Ok(None);
        }
        Ok(self.pending.take().map(|(_, outcome)| outcome))
    }

    fn wait(&mut self) -> Outcome {
        self.pending
            .take()
            .or_else(|| self.done.recv().ok())
            .map(|(_, outcome)| outcome)
            .unwrap_or(Outcome::Failed("timed wait observer failed"))
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug)]
enum Loan {
    Read(Lease),
    Range(RangePermit),
}

#[derive(Debug)]
struct Job {
    signal: Arc<AtomicU8>,
    control: Weak<Mutex<Latch>>,
    planned: Option<usize>,
    thread: Option<JoinHandle<Outcome>>,
    observer: Option<Observer>,
    // Parent only. Release on confirmed completion, not on stop or timeout.
    loan: Option<Loan>,
    recycle: Recycle,
    outcome: Option<Outcome>,
}

impl Job {
    fn stop(&self) -> bool {
        // Serialize explicit stops with the complete failure broadcast, not
        // just the CAS for this one sibling. Never retain the lock for join.
        let control = self.control.upgrade();
        let mut latch = control.as_ref().map(|f| f.lock().unwrap());
        let stopped = latch.as_mut().is_none_or(|l| l.poll().is_none())
            && self.outcome.is_none()
            && self
                .signal
                .compare_exchange(RUNNING, STOP, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        if let (true, Some(id), Some(group)) = (stopped, self.planned, latch.as_mut()) {
            group.waits.stop(id);
        }
        stopped
    }

    fn release_plan(&self) {
        if let (Some(id), Some(control)) = (self.planned, self.control.upgrade()) {
            let mut group = control.lock().unwrap();
            if group.waits.draft(id) && group.poll().is_none() {
                group.release(&control);
            }
        }
    }

    fn wait(&mut self) -> &mut Outcome {
        if self.outcome.is_none() {
            self.release_plan();
        }
        if let Some(thread) = self.thread.take() {
            self.outcome = Some(thread.join().unwrap_or(Outcome::Failed("worker panicked")));
        }
        if let Some(mut observer) = self.observer.take() {
            self.outcome.get_or_insert_with(|| observer.wait());
        }
        self.confirm()
    }

    fn confirm(&mut self) -> &mut Outcome {
        let outcome = self.outcome.as_mut().unwrap();
        match self.loan.take() {
            Some(Loan::Read(lease)) => drop(lease),
            Some(Loan::Range(permit)) if permit.writable() => {
                if let Outcome::Completed(data) = outcome {
                    permit.complete(data.take().unwrap(), std::mem::take(&mut self.recycle));
                    *outcome = Outcome::Written;
                }
            }
            Some(Loan::Range(_)) | None => {}
        }
        outcome
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // Backstop for parent unwinding. Dropping a bare JoinHandle detaches.
        if self.outcome.is_none() {
            self.stop();
            self.wait();
        }
    }
}

#[derive(Clone, Debug)]
pub struct Work(Rc<RefCell<Job>>);

impl PartialEq for Work {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl fmt::Display for Work {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<work>")
    }
}

fn run(
    signal: Arc<AtomicU8>,
    control: Option<Control>,
    id: usize,
    task: impl FnOnce(&AtomicU8) -> Outcome,
) -> Outcome {
    // A panic, a checked error and a successful computation all pass the
    // same arbitration point. Drop discarded data outside the latch lock.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(&signal)))
        .unwrap_or(Outcome::Failed("worker panicked"));
    commit(&signal, control.as_ref(), id, outcome)
}

fn commit(signal: &AtomicU8, control: Option<&Control>, id: usize, outcome: Outcome) -> Outcome {
    let mut latch = control.map(|f| f.lock().unwrap());
    if let Some(group) = &mut latch {
        group.poll();
    }
    let result =
        match signal.compare_exchange(RUNNING, COMMITTED, Ordering::AcqRel, Ordering::Acquire) {
            Err(SIBLING_FAILED) => Outcome::Interrupted(latch.as_ref().unwrap().first.unwrap().1),
            Err(EXPIRED) => Outcome::Expired,
            Err(SERVICE_FAILED) => Outcome::Failed(latch.as_ref().unwrap().stopped.unwrap()),
            Err(GROUP_STOP) => Outcome::Interrupted(CANCEL_ERROR),
            Err(_) => Outcome::Cancelled,
            Ok(_) => {
                if let (Outcome::Failed(cause), Some(group)) =
                    (&outcome, latch.as_mut().filter(|g| g.fast))
                {
                    group.fail(id, cause);
                }
                outcome
            }
        };
    // A terminal commit can unblock a whole fan-out. Publish failure or
    // cancellation under this same lock before considering more lanes.
    let (Some(mut group), Some(control)) = (latch, control) else {
        return result;
    };
    if group.waits.commit(id) {
        group.expand(control);
    }
    result
}

fn transform(
    mut data: Vec<i32>,
    signal: &AtomicU8,
    mut kernel: impl Block,
    checkpoint: impl FnMut(),
) -> Outcome {
    match transform_slice(
        &mut data,
        signal,
        |chunk| kernel.run(chunk, None),
        checkpoint,
    ) {
        Ok(()) => Outcome::Completed(Some(data)),
        Err(outcome) => outcome,
    }
}

fn transform_slice(
    data: &mut [i32],
    signal: &AtomicU8,
    mut run: impl FnMut(&mut [i32]) -> Result<(), Failure>,
    mut checkpoint: impl FnMut(),
) -> Result<(), Outcome> {
    for chunk in data.chunks_mut(256) {
        checkpoint();
        if signal.load(Ordering::Acquire) != RUNNING {
            return Err(Outcome::Cancelled);
        }
        run(chunk).map_err(Outcome::Failed)?;
    }
    Ok(())
}

// A planned scan/map is a stackless continuation. Its scalar state (including
// the prefix accumulator), buffer, cursor and watch migrate together. Dispatch
// once per slice, not once per element. Stop checks still run every 256 cells.
const QUANTUM: usize = 4096;
const BASE_LANES: usize = 2;
const MAX_LANES: usize = 8;
const LARGE_JOB: usize = 16 * QUANTUM;

impl Latch {
    fn add_lane(&mut self, control: &Control) -> Result<(), Failure> {
        let control = control.clone();
        let lane = scheduling::spawn("jx-plan", move || drive(control))
            .map_err(|_| "cannot start worker thread")?;
        self.lanes.push(lane);
        Ok(())
    }

    fn release(&mut self, control: &Control) -> bool {
        let released = self.waits.release();
        if released {
            self.expand(control);
        }
        released
    }

    fn expand(&mut self, control: &Control) {
        if self.closing || self.lanes.len() >= self.lane_limit.unwrap_or(MAX_LANES) {
            return;
        }
        let demand = self.waits.ready_large();
        if demand <= BASE_LANES || demand <= self.lanes.len() || self.poll().is_some() {
            return;
        }
        // Only query the OS for a real burst, not for every short batch.
        let limit = *self.lane_limit.get_or_insert_with(|| {
            scheduling::parallelism()
                .unwrap_or(BASE_LANES)
                .min(MAX_LANES)
        });
        while self.lanes.len() < demand.min(limit) {
            if self.add_lane(control).is_err() {
                // Already admitted: keep the base lanes and drain the queue.
                self.lane_limit = Some(self.lanes.len());
                break;
            }
        }
    }
}

type Resume = dyn FnMut(&Control, &AtomicU8) -> Poll<Outcome> + Send;
struct Frame {
    id: usize,
    signal: Arc<AtomicU8>,
    resume: Box<Resume>,
    publish: mpsc::SyncSender<Notification>,
}

fn next_frame(control: &Control, yielded: Option<Frame>) -> Option<Frame> {
    let mut latch = control.lock().unwrap();
    if let Some(frame) = yielded {
        if latch.queue.is_empty() {
            return Some(frame);
        }
        latch.queue.push_back(frame);
    }
    loop {
        let deadline = if latch.poll().is_none() {
            latch.deadline
        } else {
            None
        };
        // At most LIMIT entries. Skip blocked jobs without rotating them.
        // Removing the whole frame makes concurrent resumes impossible.
        if let Some(index) = latch.queue.iter().position(|frame| {
            frame.signal.load(Ordering::Acquire) != RUNNING || latch.waits.ready(frame.id)
        }) {
            return latch.queue.remove(index);
        }
        if latch.closing {
            return None;
        }
        let changed = latch.waits.changed.clone();
        let (guard, status) = changed.wait(control, latch, deadline);
        latch = guard;
        if let Err(error) = status {
            latch.service_failed(error);
            // Drain stopped frames, then retire the lane on permanent failure.
            return latch.queue.pop_front();
        }
    }
}

fn drive(control: Control) {
    let mut yielded = None;
    while let Some(mut frame) = next_frame(&control, yielded.take()) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (frame.resume)(&control, &frame.signal)
        }));
        let outcome = match result {
            Ok(Poll::Pending) => {
                yielded = Some(frame);
                continue;
            }
            Ok(Poll::Ready(result)) => result,
            Err(_) => Outcome::Failed("worker panicked"),
        };
        drop(frame.resume);
        let outcome = commit(&frame.signal, Some(&control), frame.id, outcome);
        let _ = frame.publish.send((now(), outcome));
    }
}

impl Work {
    // Reserve admission before spawning. A failed spawn leaves only a weak
    // entry in the latch, never a claim on the pending delivery.
    fn spawn(
        data: &mut Vec<i32>,
        control: Option<Control>,
        id: usize,
        scalar: impl Block,
    ) -> Result<Self, Failure> {
        let signal = Arc::new(AtomicU8::new(RUNNING));
        let mut watch = control
            .as_ref()
            .map(|group| group.lock().unwrap().register(&signal))
            .transpose()?;
        let gate = Arc::new(Mutex::new(Vec::new()));
        let mut input = gate.lock().unwrap();
        let child_gate = gate.clone();
        let child_signal = signal.clone();
        let parent_latch = control.as_ref().map(Arc::downgrade).unwrap_or_default();
        let thread = scheduling::spawn("jx-worker", move || {
            run(child_signal, control.clone(), id, |signal| {
                let data = std::mem::take(&mut *child_gate.lock().unwrap());
                transform(data, signal, scalar, || {
                    if let (Some(watch), Some(group)) = (&mut watch, &control) {
                        watch.checkpoint(group);
                    }
                })
            })
        })
        .map_err(|_| "cannot start worker thread")?;
        *input = std::mem::take(data);
        Ok(Self(Rc::new(RefCell::new(Job {
            signal,
            planned: None,
            control: parent_latch,
            thread: Some(thread),
            observer: None,
            loan: None,
            recycle: Recycle::default(),
            outcome: None,
        }))))
    }

    pub fn request_stop(&self) -> bool {
        self.0.borrow().stop()
    }
    pub fn joined(&self) -> bool {
        self.0.borrow().outcome.is_some()
    }

    // A timeout never releases an unjoined slot or requests cancellation.
    pub fn join_for(&self, ms: i32) -> Result<&'static str, Failure> {
        let timeout = duration(ms)?;
        let until = now()?
            .checked_add(timeout)
            .ok_or("wait deadline out of range")?;
        let mut job = self.0.borrow_mut();
        if let Some(result) = &job.outcome {
            return Self::status(result);
        }
        job.release_plan();
        if job.observer.is_none() {
            if ms == 0 && !job.thread.as_ref().unwrap().is_finished() {
                return Ok("timeout");
            }
            job.observer = Some(Observer::launch(&mut job.thread)?);
        }
        let Some(result) = job.observer.as_mut().unwrap().observe(until)? else {
            return Ok("timeout");
        };
        job.outcome = Some(result);
        Self::status(job.confirm())
    }

    pub fn join(&self) -> Result<&'static str, Failure> {
        Self::status(self.0.borrow_mut().wait())
    }

    fn status(outcome: &Outcome) -> Result<&'static str, Failure> {
        match outcome {
            Outcome::Completed(_) | Outcome::Written => Ok("completed"),
            Outcome::Cancelled | Outcome::Interrupted(_) => Ok("cancelled"),
            Outcome::Expired => Ok("expired"),
            Outcome::Failed(msg) => Err(*msg),
        }
    }

    pub fn result(&self) -> Result<Buffer, Failure> {
        let mut job = self.0.borrow_mut();
        match job.wait() {
            Outcome::Completed(data) => data
                .take()
                .map(|cells| Buffer::result(cells, std::mem::take(&mut job.recycle)))
                .ok_or("worker result already taken"),
            Outcome::Written => Err("planWriteMap writes back to its input; use join instead"),
            Outcome::Cancelled => Err("worker was cancelled"),
            Outcome::Expired => Err(DEADLINE_ERROR),
            // Don't mask the root failure with a secondary cancellation.
            Outcome::Interrupted(msg) | Outcome::Failed(msg) => Err(*msg),
        }
    }
}

struct Children {
    handlers: usize,
    launched: usize,
    active: Vec<(usize, Work)>,
    control: Control,
    scratch: Scratch,
}

impl Children {
    fn schedule(
        &mut self,
        input: &mut Vec<i32>,
        len: usize,
        id: usize,
        run: impl FnMut(&mut [i32]) -> Result<(), Failure> + Send + 'static,
    ) -> Result<Work, Failure> {
        let signal = Arc::new(AtomicU8::new(RUNNING));
        let mut latch = self.control.lock().unwrap();
        let mut watch = latch.register(&signal)?;
        // Provision lanes before taking storage. Failed admission must leave
        // the mailbox, ticket and dependency graph intact.
        if latch.lanes.len() < BASE_LANES {
            latch.add_lane(&self.control)?;
        }
        debug_assert!(input.capacity() >= len && (input.is_empty() || input.len() == len));
        let large = len >= LARGE_JOB;
        let (publish, observer) = Observer::channel();
        let mut data = std::mem::take(input);
        let mut cursor = 0;
        let mut state = Some(run);
        let resume = move |control: &Control, signal: &AtomicU8| {
            // Keep the prefix accumulator local to the slice, not a store to
            // the heap frame on every addition. On exit the kernel is dropped
            // inside the lane's panic boundary; only a yield saves it again.
            let mut run = state.take().unwrap();
            let end = len.min(cursor + QUANTUM);
            // First-touch only fresh borrowed outputs. Reused storage is
            // already initialized, but its old values are never an input.
            // Only the cursor, not data.len(), tracks successful computation.
            if data.len() < end {
                data.resize(end, 0);
            }
            if let Err(outcome) = transform_slice(&mut data[cursor..end], signal, &mut run, || {
                watch.checkpoint(control)
            }) {
                return Poll::Ready(outcome);
            }
            cursor = end;
            if cursor == len {
                Poll::Ready(Outcome::Completed(Some(std::mem::take(&mut data))))
            } else {
                state = Some(run);
                Poll::Pending
            }
        };
        latch.waits.insert(id, large);
        latch.queue.push_back(Frame {
            id,
            signal: signal.clone(),
            resume: Box::new(resume),
            publish,
        });
        Ok(Work(Rc::new(RefCell::new(Job {
            signal,
            control: Arc::downgrade(&self.control),
            planned: Some(id),
            thread: None,
            observer: Some(observer),
            loan: None,
            recycle: Recycle::default(),
            outcome: None,
        }))))
    }
}

impl Drop for Children {
    fn drop(&mut self) {
        let lanes = {
            let mut latch = self.control.lock().unwrap();
            if latch.lanes.is_empty() {
                return;
            }
            // Normally finish has already drained all jobs. Also unblock
            // drafts if the Rust parent itself unwinds before joining them.
            latch.closing = true;
            latch.broadcast(STOP);
            std::mem::take(&mut latch.lanes)
        };
        for lane in lanes {
            let _ = lane.join();
        }
    }
}

thread_local! {
    // Dynamic nesting lets imported helpers start work in the caller's
    // group. Isolated scalar code never accesses this registry.
    static GROUPS: RefCell<Vec<Children>> = const { RefCell::new(Vec::new()) };
}

// An exception caught inside a group must not cancel that group. Keep
// the boundary active through cleanup, including calls in other modules.
pub struct CatchBoundary(bool);

pub fn protect_groups() -> CatchBoundary {
    GROUPS.with_borrow_mut(|groups| {
        if let Some(group) = groups.last_mut() {
            group.handlers += 1;
            return CatchBoundary(true);
        }
        CatchBoundary(false)
    })
}

impl Drop for CatchBoundary {
    fn drop(&mut self) {
        if self.0 {
            GROUPS.with_borrow_mut(|groups| groups.last_mut().unwrap().handlers -= 1);
        }
    }
}

// Seal exiting groups before a deferred join can release a draft.
pub fn stop_unwinding() {
    GROUPS.with_borrow(|groups| {
        for group in groups.iter().rev() {
            if group.handlers != 0 {
                break;
            }
            let mut latch = group.control.lock().unwrap();
            if latch.unwinding {
                break;
            }
            latch.abort();
        }
    });
}

fn current() -> Result<Control, Failure> {
    GROUPS.with_borrow(|groups| {
        groups
            .last()
            .map(|g| g.control.clone())
            .ok_or("task group operation requires a parallel or parallel all block")
    })
}

pub fn set_deadline(ms: i32) -> Result<bool, Failure> {
    let timeout = duration(ms)?;
    let until = now()?
        .checked_add(timeout)
        .ok_or("task group deadline out of range")?;
    Ok(current()?.lock().unwrap().shorten(until))
}

pub fn cancel_group() -> Result<bool, Failure> {
    Ok(current()?.lock().unwrap().cancel())
}

pub fn run_plan() -> Result<bool, Failure> {
    let control = current()?;
    let mut latch = control.lock().unwrap();
    if let Some(cause) = latch.poll() {
        return Err(cause);
    }
    Ok(latch.release(&control))
}

pub fn after(
    work: &Work,
    first: &Work,
    second: Option<&Work>,
    either: bool,
    site: &str,
) -> Result<bool, String> {
    let control = current()?;
    let id = |work: &Work| {
        let job = work.0.borrow();
        job.planned
            .filter(|_| job.control.ptr_eq(&Arc::downgrade(&control)))
            .ok_or("dependencies require workers in the same open plan")
    };
    let worker = id(work)?;
    let a = id(first)?;
    let b = second.map_or(Ok(a), id)?;
    let mut latch = control.lock().unwrap();
    if let Some(cause) = latch.poll() {
        return Err(cause.into());
    }
    latch.waits.register(worker, [a, b], either, site)
}

pub fn plan_scan(slot: &Slot) -> Result<Work, Failure> {
    start(
        slot,
        true,
        "planScan requires a parallel block or parallel all block",
        prefix(),
    )
}

pub fn plan_read_scan(buffer: &Buffer) -> Result<Work, Failure> {
    admit(
        "planReadScan requires a parallel block or parallel all block",
        |group, id| {
            let (lease, view) = buffer.task_read()?;
            let range = 0..view.len();
            schedule_borrowed(group, id, Loan::Read(lease), view, range, prefix())
        },
    )
}

pub fn plan_range_scan(buffer: &Buffer, lo: i32, hi: i32) -> Result<Work, Failure> {
    admit(
        "planRangeScan requires a parallel block or parallel all block",
        |group, id| {
            let permit = buffer.task_range(lo, hi, false)?;
            let (view, range) = permit.input();
            schedule_borrowed(group, id, Loan::Range(permit), view, range, prefix())
        },
    )
}

pub fn plan_write_map(
    buffer: &Buffer,
    lo: i32,
    hi: i32,
    scalar: impl Block,
) -> Result<Work, Failure> {
    admit(
        "planWriteMap requires a parallel block or parallel all block",
        |group, id| {
            let permit = buffer.task_write(lo, hi)?;
            let (view, range) = permit.input();
            schedule_borrowed(group, id, Loan::Range(permit), view, range, scalar)
        },
    )
}

fn schedule_borrowed(
    group: &mut Children,
    id: usize,
    loan: Loan,
    view: Arc<Vec<i32>>,
    range: std::ops::Range<usize>,
    mut kernel: impl Block,
) -> Result<Work, Failure> {
    // Capture the view only for borrowed jobs, before any fallible allocation.
    // Failed admission must drop it before the parent permission.
    let mut cursor = range.start;
    let run = move |chunk: &mut [i32]| {
        let start = cursor;
        cursor += chunk.len();
        kernel.run(chunk, Some(&view[start..cursor]))
    };
    let mut output = group.scratch.take_output(range.len())?;
    let work = group.schedule(&mut output, range.len(), id, run)?;
    {
        let mut job = work.0.borrow_mut();
        job.recycle = group.scratch.link();
        job.loan = Some(loan);
    }
    Ok(work)
}

pub fn plan_map(slot: &Slot, scalar: impl Block) -> Result<Work, Failure> {
    start(
        slot,
        true,
        "planMap requires a parallel block or parallel all block",
        scalar,
    )
}

pub fn start_scan(slot: &Slot) -> Result<Work, Failure> {
    start(
        slot,
        false,
        "startScan requires a parallel all block or parallel block",
        prefix(),
    )
}

pub fn start_map(slot: &Slot, scalar: impl Block) -> Result<Work, Failure> {
    start(
        slot,
        false,
        "startMap requires a parallel block or parallel all block",
        scalar,
    )
}

fn start(
    slot: &Slot,
    planned: bool,
    outside: Failure,
    mut scalar: impl Block,
) -> Result<Work, Failure> {
    admit(outside, |group, id| {
        slot.launch(|data| {
            if planned {
                group.schedule(data, data.len(), id, move |chunk| scalar.run(chunk, None))
            } else {
                Work::spawn(data, Some(group.control.clone()), id, scalar)
            }
        })
    })
}

fn admit(
    outside: Failure,
    launch: impl FnOnce(&mut Children, usize) -> Result<Work, Failure>,
) -> Result<Work, Failure> {
    // Drop completed observers only after releasing the registry borrow.
    let mut retired = Vec::new();
    GROUPS.with_borrow_mut(|groups| {
        let mut count = 0;
        for group in groups.iter_mut() {
            group.active.retain(|(_, w)| {
                let mut job = w.0.borrow_mut();
                if job.outcome.is_none() {
                    return true;
                }
                if let Some(observer) = job.observer.take() {
                    retired.push(observer);
                }
                false
            });
            count += group.active.len();
        }
        let group = groups.last_mut().ok_or(outside)?;
        // Prefer an already published failure to secondary limit/slot
        // errors. Registration under the lock rechecks before spawning.
        if let Some(cause) = group.control.lock().unwrap().poll() {
            return Err(cause);
        }
        if count >= LIMIT {
            return Err("worker limit exceeded (16 unjoined workers)");
        }
        group.active.reserve(1);
        let id = group.launched + 1;
        let work = launch(group, id)?;
        group.launched = id;
        group.active.push((id, work.clone()));
        Ok(work)
    })
}

// Owned only by a lexical cleanup, never by a user-visible Work alias.
pub struct Group {
    active: bool,
    local: std::marker::PhantomData<Rc<()>>,
}

impl Group {
    pub fn enter(fast: bool) -> Self {
        GROUPS.with_borrow_mut(|groups| {
            // Only the JX parent can change a group's deadline or explicitly
            // cancel it, and only while it is innermost. Copying the absolute
            // deadline preserves the remaining budget at any nesting depth.
            // Fast-fail broadcasts remain local to that group's siblings.
            let mut latch = Latch {
                fast,
                ..Latch::default()
            };
            if let Some(parent) = groups.last() {
                let mut outer = parent.control.lock().unwrap();
                outer.poll();
                latch.deadline = outer.deadline;
                latch.stopped = outer.stopped;
            }
            let scratch = groups
                .last()
                .map(|parent| parent.scratch.clone())
                .unwrap_or_default();
            groups.push(Children {
                handlers: 0,
                scratch,
                control: Arc::new(Mutex::new(latch)),
                active: Vec::new(),
                launched: 0,
            })
        });
        Self {
            active: true,
            local: std::marker::PhantomData,
        }
    }

    pub fn finish(&mut self, failing: bool) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        // Never wait while holding the registry borrow or a mailbox lock.
        let children = GROUPS.with_borrow_mut(|groups| groups.pop().unwrap());
        {
            let mut group = children.control.lock().unwrap();
            if failing {
                group.abort();
            } else if group.poll().is_none() {
                group.release(&children.control);
            }
        }
        let mut errors = Vec::new();
        for (id, w) in &children.active {
            if let Err(error) = w.join() {
                errors.push(format!("#{id}: {error}"));
            }
        }
        if failing {
            return Ok(());
        }
        let (first, stopped) = {
            let mut latch = children.control.lock().unwrap();
            latch.poll();
            (latch.first, latch.stopped)
        };
        if let Some((id, cause)) = first {
            return Err(format!("parallel: #{id}: {cause}"));
        }
        if let Some(cause) = stopped {
            if errors.is_empty() {
                return Err(cause.into());
            }
            errors.push(cause.into());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("parallel all: {}", errors.join("; ")))
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.finish(true);
    }
}
