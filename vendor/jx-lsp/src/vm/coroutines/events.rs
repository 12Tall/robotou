//! A task has at most one pending event. Only the scheduler takes its
//! continuation, and only when the event has a result.
use super::{Pos, Result, Task, Value, VecDeque};
use crate::value::ArrayConstraintUndo;
use std::io;
use std::time::{Duration, Instant};

#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use crate::host::stream;

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
mod stream {
    use std::io;
    pub enum Stream {}
    impl Stream {
        pub fn open(_: bool) -> io::Result<Self> {
            Err(io::Error::other("coroutine I/O requires Linux x86-64"))
        }
        pub fn transfer(&self, _: bool, _: &mut u8) -> io::Result<usize> {
            match *self {}
        }
    }
    pub fn wait(_: [Option<&Stream>; 2], _: &[(i32, bool)], millis: i32) -> io::Result<()> {
        std::thread::sleep(std::time::Duration::from_millis(millis as u64));
        Ok(())
    }
}

pub(in crate::vm) enum Operation {
    Network(crate::stdlib::net::Transfer),
    Sleep,
    Read,
    Write(u8),
}

struct Pending {
    id: usize,
    pos: Pos,
    op: Operation,
    until: Instant,
    probe: bool,
}

#[derive(Default)]
pub(super) struct Events {
    pending: VecDeque<Pending>,
    streams: [Option<stream::Stream>; 2],
}

impl Events {
    pub fn register(&mut self, id: usize, pos: Pos, op: Operation, millis: u32) {
        self.pending.push_back(Pending {
            id,
            pos,
            op,
            until: Instant::now() + Duration::from_millis(millis.into()),
            probe: millis == 0,
        });
    }

    // Complete in registration order. After WouldBlock, later tasks on
    // that same stream cannot take the first task's byte.
    pub fn drive(
        &mut self,
        tasks: &mut [Task<'_>],
        ready: &mut VecDeque<usize>,
        undo: &ArrayConstraintUndo,
    ) -> Result<()> {
        while let Some(first) = self.pending.front() {
            let mut until = first.until;
            let mut blocked = [false; 2];
            let mut sockets = Vec::new();
            for _ in 0..self.pending.len() {
                let event = self.pending.pop_front().unwrap();
                let result = self
                    .attempt(&event, &mut blocked, &mut sockets, undo)
                    .map_err(|e| {
                        let name = if let Operation::Network(job) = &event.op {
                            job.name()
                        } else if matches!(event.op, Operation::Read) {
                            "awaitStdinByte"
                        } else {
                            "awaitStdoutByte"
                        };
                        event.pos.error(format!("{name}: {e}"))
                    })?;
                if let Some(value) = result {
                    tasks[event.id].execution.stack.push(value);
                    ready.push_back(event.id);
                } else {
                    until = until.min(event.until);
                    self.pending.push_back(event);
                }
            }
            if !ready.is_empty() {
                break;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                continue;
            }
            let millis = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
            let streams = std::array::from_fn(|i| self.streams[i].as_ref().filter(|_| blocked[i]));
            if let Err(e) = stream::wait(streams, &sockets, millis)
                && e.kind() != io::ErrorKind::Interrupted
            {
                return Err(self.pending[0].pos.error(format!("coroutine poll: {e}")));
            }
        }
        Ok(())
    }

    fn attempt(
        &mut self,
        event: &Pending,
        blocked: &mut [bool; 2],
        sockets: &mut Vec<(i32, bool)>,
        undo: &ArrayConstraintUndo,
    ) -> io::Result<Option<Value>> {
        let expired = Instant::now() >= event.until;
        let mut byte = match event.op {
            Operation::Network(ref job) => {
                if expired && !event.probe {
                    return Ok(Some(Value::Null));
                }
                let interest = job.interest()?;
                if !sockets.contains(&interest) {
                    if let Some(value) = job.attempt(undo)? {
                        return Ok(Some(value));
                    }
                    sockets.push(interest);
                }
                return Ok(expired.then_some(Value::Null));
            }
            Operation::Sleep => return Ok(expired.then_some(Value::Bool(true))),
            Operation::Read => 0,
            Operation::Write(byte) => byte,
        };
        let output = matches!(event.op, Operation::Write(_));
        let i = usize::from(output);
        // A zero timeout requests one immediate probe. A positive timeout
        // wins over simultaneous readiness, without consuming the byte.
        if !blocked[i] && (!expired || event.probe) {
            if self.streams[i].is_none() {
                self.streams[i] = Some(stream::Stream::open(output)?);
            }
            let stream = self.streams[i].as_ref().unwrap();
            match stream.transfer(output, &mut byte) {
                Ok(0) if output => return Err(io::ErrorKind::WriteZero.into()),
                Ok(0) => return Ok(Some(Value::Int(-1))),
                Ok(_) if output => return Ok(Some(Value::Bool(true))),
                Ok(_) => return Ok(Some(Value::Int(byte.into()))),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    blocked[i] = true;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(expired.then_some(if output {
            Value::Bool(false)
        } else {
            Value::Int(-2)
        }))
    }
}
