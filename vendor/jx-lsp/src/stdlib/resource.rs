// Shared by the interpreter and generated Rust. Neither object holds a JX
// value: the only edges are Lease -> Buffer -> i32 storage. Only an immutable
// Arc of the cells can be lent to a worker; all admission stays on the parent.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

#[cfg(test)]
#[path = "resource_tests.rs"]
mod tests;

const MAX_ELEMENTS: i32 = 1_048_576;

#[derive(Clone, Debug)]
pub struct Buffer(Rc<RefCell<State>>);

#[derive(Clone, Debug)]
pub struct Lease(Rc<Permit>);

#[derive(Debug)]
struct State {
    // Closed and transferred handles retain only their identity, never the
    // allocation or a link to the next generation. Empty open buffers are valid.
    data: Storage,
    phase: Phase,
    access: Access,
    partitions: Option<Box<Partitions>>,
    recycle: Recycle,
}

// Ordinary buffers pay no Arc allocation. Move the Vec header (not its
// elements) into shared storage on first cross-task read. Never use make_mut:
// a writer must get this exact allocation back or be rejected.
#[derive(Debug)]
enum Storage {
    Local(Vec<i32>),
    Shared(Arc<Vec<i32>>),
}

impl Storage {
    fn cells(&self) -> &Vec<i32> {
        match self {
            Self::Local(data) => data,
            Self::Shared(data) => data,
        }
    }

    fn share(&mut self) -> Arc<Vec<i32>> {
        match self {
            Self::Shared(data) => data.clone(),
            Self::Local(data) => {
                let view = Arc::new(std::mem::take(data));
                *self = Self::Shared(view.clone());
                view
            }
        }
    }

    fn make_local(&mut self) -> Result<&mut Vec<i32>, Rejection> {
        if let Self::Shared(data) = self {
            let cells = Arc::get_mut(data).ok_or(Rejection::Borrowed)?;
            *self = Self::Local(std::mem::take(cells));
        }
        let Self::Local(data) = self else {
            unreachable!()
        };
        Ok(data)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    Closing,
    Closed,
    Transferred,
}

#[derive(Debug)]
pub(super) enum Rejection {
    Borrowed,
    Closing,
    Closed,
    Transferred,
}

impl Rejection {
    pub(super) fn status(&self) -> &'static str {
        match self {
            Self::Borrowed => "borrowed",
            Self::Closing => "closing",
            Self::Closed => "closed",
            Self::Transferred => "transferred",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Borrowed => "cannot transfer a borrowed buffer",
            Self::Closing => "buffer is closing",
            Self::Closed => "buffer is closed",
            Self::Transferred => "buffer ownership transferred",
        }
    }
}

#[derive(Debug)]
enum Access {
    Idle,
    Readers(usize),
    Writer,
}

// Parent-only cache shared by nested groups. Match capacity exactly: a
// small range must never pin a much larger allocation while it is active.
#[derive(Clone, Debug, Default)]
pub(super) struct Scratch(Rc<RefCell<Vec<Vec<i32>>>>);

// A result can outlive the group. Its handle never owns the cache.
#[derive(Debug, Default)]
pub(super) struct Recycle(std::rc::Weak<RefCell<Vec<Vec<i32>>>>);

impl Scratch {
    const SLOTS: usize = 8;
    const MIN: usize = 4096;

    pub(super) fn link(&self) -> Recycle {
        Recycle(Rc::downgrade(&self.0))
    }

    // Only borrowed kernels may use this storage. A hit contains old values;
    // the kernel reads a separate view and overwrites every cell on success.
    // A miss has no initialized cells and is first-touched by the worker.
    pub(super) fn take_output(&self, len: usize) -> Result<Vec<i32>, &'static str> {
        if len < Self::MIN {
            return Buffer::reserve(len);
        }
        let mut free = self.0.borrow_mut();
        if let Some(index) = free.iter().rposition(|v| v.capacity() == len) {
            return Ok(free.swap_remove(index));
        }
        Buffer::reserve(len)
    }

    fn recycle(&self, cells: Vec<i32>) {
        let size = cells.capacity();
        // Keep the initialized length, not just the reservation. A partial
        // allocation must never be mistaken for a full-length output.
        if cells.len() != size || !(Self::MIN..=MAX_ELEMENTS as usize).contains(&size) {
            return;
        }
        let mut free = self.0.borrow_mut();
        let mut total = size + free.iter().map(Vec::capacity).sum::<usize>();
        while free.len() == Self::SLOTS || total > MAX_ELEMENTS as usize {
            total -= free.remove(0).capacity();
        }
        if free.try_reserve(1).is_ok() {
            free.push(cells);
        }
    }
}

// The original allocation stays immutable until the last worker view has
// gone. A successful range remains reserved until then, so another map
// cannot consume a stale input. Only the parent touches this index.
#[derive(Debug, Default)]
struct Partitions {
    // At most the unjoined task limit. Duplicate read ranges are distinct.
    readers: Vec<Range<usize>>,
    writers: usize,
    // Successful writes remain reserved even after their task is joined.
    patches: BTreeMap<usize, Patch>,
    recycle: Recycle,
}

impl Partitions {
    fn has_writes(&self) -> bool {
        self.writers != 0 || !self.patches.is_empty()
    }

    fn reserve(&mut self, range: Range<usize>, writable: bool) -> Result<(), &'static str> {
        if !range.is_empty() {
            // Writes are disjoint. Only the last one starting before hi
            // could intersect [lo, hi). Readers may overlap one another.
            if self
                .patches
                .range(..range.end)
                .next_back()
                .is_some_and(|(_, p)| p.end > range.start)
            {
                return Err(if writable {
                    "overlapping buffer write ranges"
                } else {
                    "buffer borrow conflict"
                });
            }
            if writable {
                if self
                    .readers
                    .iter()
                    .any(|r| r.start.max(range.start) < r.end.min(range.end))
                {
                    return Err("buffer borrow conflict");
                }
                self.patches.insert(
                    range.start,
                    Patch {
                        end: range.end,
                        output: None,
                    },
                );
            }
        }
        if writable {
            self.writers += 1;
        } else {
            self.readers.push(range);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Patch {
    end: usize,
    output: Option<Vec<i32>>,
}

#[derive(Debug)]
pub(super) struct RangePermit {
    buffer: Buffer,
    range: Range<usize>,
    writable: bool,
    output: Option<(Vec<i32>, Recycle)>,
}

impl RangePermit {
    pub(super) fn writable(&self) -> bool {
        self.writable
    }

    pub(super) fn input(&self) -> (Arc<Vec<i32>>, Range<usize>) {
        (self.buffer.0.borrow_mut().data.share(), self.range.clone())
    }

    pub(super) fn complete(mut self, output: Vec<i32>, recycle: Recycle) {
        assert!(self.writable);
        assert_eq!(output.len(), self.range.len());
        self.output = Some((output, recycle));
    }
}

impl Drop for RangePermit {
    fn drop(&mut self) {
        let mut state = self.buffer.0.borrow_mut();
        let parts = state.partitions.as_mut().unwrap();
        if self.writable {
            parts.writers -= 1;
            if !self.range.is_empty() {
                if let Some((output, recycle)) = self.output.take() {
                    parts.recycle = recycle;
                    parts.patches.get_mut(&self.range.start).unwrap().output = Some(output);
                } else {
                    // Failed admission, cancellation or failed kernel.
                    parts.patches.remove(&self.range.start);
                }
            }
        } else {
            let index = parts.readers.iter().position(|r| *r == self.range).unwrap();
            parts.readers.swap_remove(index);
        }
        if parts.writers != 0 || !parts.readers.is_empty() {
            return;
        }
        let parts = state.partitions.take().unwrap();
        // A range reader also holds an Arc to the original allocation. Only
        // the last confirmed range may flush. Pure reads can coexist with
        // whole-buffer scans and never need exclusive storage.
        if !parts.patches.is_empty() {
            // Closing prevents new leases. If this is the last permission,
            // no observer can see a writeback immediately before disposal.
            let closing = state.phase == Phase::Closing;
            let data = state
                .data
                .make_local()
                .expect("all range views must exit before writeback");
            let scratch = parts.recycle.0.upgrade().map(Scratch);
            for (start, patch) in parts.patches {
                let output = patch.output.unwrap();
                if !closing {
                    data[start..patch.end].copy_from_slice(&output);
                }
                if let Some(cache) = &scratch {
                    cache.recycle(output);
                }
            }
        }
        state.finish();
    }
}

#[derive(Debug)]
struct Permit {
    // All aliases share one revocation point. A spent permit must not keep
    // an otherwise unreachable, still open buffer alive.
    owner: RefCell<Option<Buffer>>,
    writable: bool,
}

impl State {
    fn require_open(&self) -> Result<(), Rejection> {
        match self.phase {
            Phase::Open => Ok(()),
            Phase::Closing => Err(Rejection::Closing),
            Phase::Closed => Err(Rejection::Closed),
            Phase::Transferred => Err(Rejection::Transferred),
        }
    }

    fn idle(&self) -> bool {
        matches!(self.access, Access::Idle) && self.partitions.is_none()
    }

    fn transferable(&mut self) -> Result<(), Rejection> {
        self.require_open()?;
        if !self.idle() {
            return Err(Rejection::Borrowed);
        }
        self.data.make_local().map(|_| ())
    }

    fn detach(&mut self) -> Vec<i32> {
        let Storage::Local(data) = &mut self.data else {
            unreachable!()
        };
        self.phase = Phase::Transferred;
        std::mem::take(data)
    }

    fn finish(&mut self) -> bool {
        if self.phase == Phase::Closing && self.idle() {
            let old = std::mem::replace(&mut self.data, Storage::Local(Vec::new()));
            self.phase = Phase::Closed;
            if let Some(free) = std::mem::take(&mut self.recycle).0.upgrade() {
                let cells = match old {
                    Storage::Local(cells) => Some(cells),
                    Storage::Shared(view) => Arc::into_inner(view),
                };
                if let Some(cells) = cells {
                    Scratch(free).recycle(cells);
                }
            }
        }
        self.phase == Phase::Closed
    }
}

impl Buffer {
    pub fn new(size: i32) -> Result<Self, &'static str> {
        if !(0..=MAX_ELEMENTS).contains(&size) {
            return Err("buffer size must be in 0..=1048576");
        }
        let mut data = Self::reserve(size as usize)?;
        data.resize(size as usize, 0);
        Ok(Self::open(data))
    }

    pub(super) fn reserve(size: usize) -> Result<Vec<i32>, &'static str> {
        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| "buffer allocation failed")?;
        Ok(data)
    }

    pub(super) fn open(data: Vec<i32>) -> Self {
        Self::result(data, Recycle::default())
    }

    pub(super) fn result(data: Vec<i32>, recycle: Recycle) -> Self {
        Self(Rc::new(RefCell::new(State {
            recycle,
            data: Storage::Local(data),
            phase: Phase::Open,
            access: Access::Idle,
            partitions: None,
        })))
    }

    // The task slot is already reserved when this is called. The caller
    // receives only the storage; the old Rc never leaves this thread.
    pub(super) fn detach(&self) -> Result<Vec<i32>, Rejection> {
        let mut state = self.0.borrow_mut();
        state.transferable()?;
        Ok(state.detach())
    }

    pub fn transfer(&self) -> Result<Self, &'static str> {
        let mut state = self.0.borrow_mut();
        state.transferable().map_err(Rejection::message)?;
        // Prepare the successor before committing. No allocation, fallible
        // operation or JX callback between detaching storage and revocation.
        let next = Self::open(Vec::new());
        next.0.borrow_mut().data = Storage::Local(state.detach());
        Ok(next)
    }

    pub fn try_transfer(&self) -> Self {
        // Identity carries the outcome without a check-then-transfer gap.
        self.transfer().unwrap_or_else(|_| self.clone())
    }

    pub fn acquire(&self, writable: bool) -> Result<Lease, &'static str> {
        let mut state = self.0.borrow_mut();
        state.require_open().map_err(Rejection::message)?;
        if state
            .partitions
            .as_ref()
            .is_some_and(|p| writable || p.has_writes())
        {
            return Err("buffer borrow conflict");
        }
        state.access = match (&state.access, writable) {
            (Access::Idle, true) => {
                state
                    .data
                    .make_local()
                    .map_err(|_| "buffer borrow conflict")?;
                Access::Writer
            }
            (Access::Idle, false) => Access::Readers(1),
            (Access::Readers(n), false) => Access::Readers(n + 1),
            _ => return Err("buffer borrow conflict"),
        };
        Ok(Lease(Rc::new(Permit {
            owner: RefCell::new(Some(self.clone())),
            writable,
        })))
    }

    pub(super) fn task_read(&self) -> Result<(Lease, Arc<Vec<i32>>), &'static str> {
        let lease = self.acquire(false)?;
        let view = self.0.borrow_mut().data.share();
        Ok((lease, view))
    }

    pub(super) fn task_write(&self, lo: i32, hi: i32) -> Result<RangePermit, &'static str> {
        self.task_range(lo, hi, true)
    }

    pub(super) fn task_range(
        &self,
        lo: i32,
        hi: i32,
        writable: bool,
    ) -> Result<RangePermit, &'static str> {
        let mut state = self.0.borrow_mut();
        state.require_open().map_err(Rejection::message)?;
        if lo < 0 || lo > hi || hi as usize > state.data.cells().len() {
            return Err(if writable {
                "buffer write range out of bounds"
            } else {
                "buffer read range out of bounds"
            });
        }
        if matches!(state.access, Access::Writer)
            || (writable && !matches!(state.access, Access::Idle))
        {
            return Err("buffer borrow conflict");
        }
        if writable && state.partitions.is_none() {
            state
                .data
                .make_local()
                .map_err(|_| "buffer borrow conflict")?;
        }
        let range = lo as usize..hi as usize;
        state
            .partitions
            .get_or_insert_with(Box::default)
            .reserve(range.clone(), writable)?;
        Ok(RangePermit {
            buffer: self.clone(),
            range,
            writable,
            output: None,
        })
    }

    // Stale cleanups are harmless, even when captured before a transfer.
    fn request_close(&self, allow_busy: bool) -> bool {
        let mut state = self.0.borrow_mut();
        if state.phase == Phase::Open && (allow_busy || state.idle()) {
            state.phase = Phase::Closing;
        }
        state.finish()
    }

    pub fn close(&self) -> bool {
        self.request_close(true)
    }

    pub fn try_close(&self) -> bool {
        self.request_close(false)
    }

    pub fn state(&self) -> &'static str {
        match self.0.borrow().phase {
            Phase::Open => "open",
            Phase::Closing => "closing",
            Phase::Closed => "closed",
            Phase::Transferred => "transferred",
        }
    }
}

impl Permit {
    fn revoke(&self) -> bool {
        let Some(buffer) = self.owner.borrow_mut().take() else {
            return false;
        };
        let mut state = buffer.0.borrow_mut();
        state.access = match state.access {
            Access::Readers(n) if n > 1 => Access::Readers(n - 1),
            Access::Readers(1) | Access::Writer => Access::Idle,
            _ => unreachable!("each active permit owns one admission"),
        };
        state.finish();
        true
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl Lease {
    pub fn release(&self) -> bool {
        self.0.revoke()
    }

    pub fn read(&self, index: i32) -> Result<i32, &'static str> {
        let owner = self.0.owner.borrow();
        let buffer = owner.as_ref().ok_or("buffer lease already released")?;
        let state = buffer.0.borrow();
        state
            .data
            .cells()
            .get(index as usize)
            .copied()
            .ok_or("buffer index out of bounds")
    }

    pub fn write(&self, index: i32, value: i32) -> Result<i32, &'static str> {
        let owner = self.0.owner.borrow();
        let buffer = owner.as_ref().ok_or("buffer lease already released")?;
        if !self.0.writable {
            return Err("buffer lease is read-only");
        }
        let mut state = buffer.0.borrow_mut();
        let Storage::Local(data) = &mut state.data else {
            unreachable!()
        };
        let slot = data
            .get_mut(index as usize)
            .ok_or("buffer index out of bounds")?;
        *slot = value;
        Ok(value)
    }
}

impl PartialEq for Buffer {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl PartialEq for Lease {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl fmt::Display for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<buffer>")
    }
}
impl fmt::Display for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<lease>")
    }
}
