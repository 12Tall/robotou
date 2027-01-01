//! A process kept in the server while its client is away. Its two output streams retain every
//! unconfirmed byte up to a bound, then stop reading the child until a client catches up.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::process::{Pipes, Proc};
use crate::proto::{Closed, Environment, Signal, CHUNK, WINDOW};

/// Unconfirmed bytes retained for each output stream. Past this, the child waits on its pipe.
pub(crate) const OUTPUT_LIMIT: usize = 1 << 20;
/// Input accepted ahead of the child. Past this, its channel waits for queue room.
const INPUT_LIMIT: usize = WINDOW as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    fn index(self) -> usize {
        match self {
            Stream::Stdout => 0,
            Stream::Stderr => 1,
        }
    }
}

struct OutputState {
    /// Position of the first byte in `bytes`.
    start: u64,
    bytes: VecDeque<u8>,
    ended: bool,
    abandoned: bool,
}

struct Output {
    state: Mutex<OutputState>,
    changed: Condvar,
}

impl Output {
    fn new() -> Output {
        Output {
            state: Mutex::new(OutputState {
                start: 0,
                bytes: VecDeque::new(),
                ended: false,
                abandoned: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, OutputState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn written(state: &OutputState) -> u64 {
        state.start.saturating_add(state.bytes.len() as u64)
    }

    fn confirm(&self, position: u64) {
        let mut state = self.state();
        let position = position.min(Self::written(&state));
        if position <= state.start {
            return;
        }
        let count = usize::try_from(position - state.start)
            .unwrap_or(usize::MAX)
            .min(state.bytes.len());
        state.bytes.drain(..count);
        state.start = state.start.saturating_add(count as u64);
        self.changed.notify_all();
    }

    fn check_from(&self, position: u64) -> io::Result<()> {
        let state = self.state();
        let written = Self::written(&state);
        if position < state.start || position > written {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the kept process position is no longer available",
            ));
        }
        Ok(())
    }

    fn append_from(&self, mut reader: impl Read) {
        loop {
            let room = {
                let mut state = self.state();
                while state.bytes.len() >= OUTPUT_LIMIT && !state.abandoned {
                    state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                if state.abandoned {
                    return;
                }
                OUTPUT_LIMIT - state.bytes.len()
            };
            let mut buf = vec![0u8; room.min(CHUNK)];
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut state = self.state();
            if state.abandoned {
                return;
            }
            state.bytes.extend(&buf[..n]);
            self.changed.notify_all();
        }
        self.state().ended = true;
        self.changed.notify_all();
    }

    fn abandon(&self) {
        let mut state = self.state();
        state.abandoned = true;
        state.bytes.clear();
        self.changed.notify_all();
    }

    fn wait_confirmed(&self, position: u64, still_active: impl Fn() -> bool) -> bool {
        let mut state = self.state();
        loop {
            if !still_active() {
                return false;
            }
            if state.start >= position {
                return true;
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn next(&self, position: u64, still_active: impl Fn() -> bool) -> OutputPart {
        let mut state = self.state();
        loop {
            if !still_active() {
                return OutputPart::Detached;
            }
            if position < state.start {
                return OutputPart::Gone;
            }
            let written = Self::written(&state);
            if position < written {
                let skip = usize::try_from(position - state.start).unwrap_or(usize::MAX);
                let bytes = state.bytes.iter().skip(skip).take(CHUNK).copied().collect();
                return OutputPart::Bytes(bytes);
            }
            if state.ended {
                return OutputPart::Ended;
            }
            let waited = self.changed.wait_timeout(state, Duration::from_millis(100));
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

pub(crate) enum OutputPart {
    Bytes(Vec<u8>),
    Ended,
    Detached,
    Gone,
}

struct State {
    active: Option<u64>,
    detached_at: Instant,
    end: Option<Closed>,
    stderr_sent: Option<u64>,
}

struct InputState {
    /// Bytes accepted from clients, including those still queued for the child.
    position: u64,
    queued: usize,
    parts: VecDeque<Vec<u8>>,
    abandoned: bool,
    failed: Option<String>,
}

struct Input {
    state: Mutex<InputState>,
    changed: Condvar,
}

impl Input {
    fn new() -> Input {
        Input {
            state: Mutex::new(InputState {
                position: 0,
                queued: 0,
                parts: VecDeque::new(),
                abandoned: false,
                failed: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, InputState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Owns the child's pipe, so no lock is held while a write can block.
    fn write_to(&self, mut writer: std::process::ChildStdin) {
        loop {
            let bytes = {
                let mut state = self.state();
                while state.parts.is_empty() && !state.abandoned && state.failed.is_none() {
                    state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                if state.abandoned || state.failed.is_some() {
                    return;
                }
                let bytes = state.parts.pop_front().expect("a queued input part");
                state.queued = state.queued.saturating_sub(bytes.len());
                self.changed.notify_all();
                bytes
            };
            if let Err(error) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                let mut state = self.state();
                state.failed = Some(error.to_string());
                state.parts.clear();
                state.queued = 0;
                self.changed.notify_all();
                return;
            }
        }
    }

    fn abandon(&self) {
        let mut state = self.state();
        state.abandoned = true;
        state.parts.clear();
        state.queued = 0;
        self.changed.notify_all();
    }
}

/// One process and the byte positions that make a new connection continue it exactly once.
pub(crate) struct KeptProcess {
    id: String,
    process: Arc<Proc>,
    input: Input,
    outputs: [Output; 2],
    state: Mutex<State>,
    /// Serializes takeover with queued input and output acknowledgements, never child I/O.
    attachment: Mutex<()>,
    changed: Condvar,
    next_attachment: AtomicU64,
}

impl KeptProcess {
    pub(crate) fn spawn(
        id: String,
        argv: &[String],
        cwd: &str,
        env: &std::collections::BTreeMap<String, String>,
        environment: Option<&Environment>,
        place_dir: Option<&std::path::Path>,
    ) -> io::Result<Arc<KeptProcess>> {
        let (process, pipes) = Proc::spawn_in_place(argv, cwd, env, environment, place_dir)?;
        let Pipes {
            stdin,
            stdout,
            stderr,
        } = pipes;
        let kept = Arc::new(KeptProcess {
            id,
            process: Arc::new(process),
            input: Input::new(),
            outputs: [Output::new(), Output::new()],
            state: Mutex::new(State {
                active: None,
                detached_at: Instant::now(),
                end: None,
                stderr_sent: None,
            }),
            attachment: Mutex::new(()),
            changed: Condvar::new(),
            next_attachment: AtomicU64::new(1),
        });
        {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || kept.input.write_to(stdin));
        }
        {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || kept.outputs[Stream::Stdout.index()].append_from(stdout));
        }
        {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || kept.outputs[Stream::Stderr.index()].append_from(stderr));
        }
        {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || {
                let (code, error) = match kept.process.wait() {
                    Ok(status) => crate::process::ending(status),
                    Err(e) => (None, Some(e.to_string())),
                };
                let mut state = kept.state();
                state.end = Some(Closed {
                    code,
                    error,
                    ..Closed::default()
                });
                kept.changed.notify_all();
                drop(state);
                kept.input.abandon();
            });
        }
        Ok(kept)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Takes this process over and confirms the output positions the client has already read.
    pub(crate) fn attach(&self, stdout: u64, stderr: u64) -> io::Result<(u64, u64)> {
        let _attachment = self.attachment.lock().unwrap_or_else(|e| e.into_inner());
        self.outputs[Stream::Stdout.index()].check_from(stdout)?;
        self.outputs[Stream::Stderr.index()].check_from(stderr)?;
        self.outputs[Stream::Stdout.index()].confirm(stdout);
        self.outputs[Stream::Stderr.index()].confirm(stderr);
        let attachment = self.next_attachment.fetch_add(1, Ordering::Relaxed);
        let input_position = self.input.state().position;
        let mut state = self.state();
        state.active = Some(attachment);
        state.stderr_sent = None;
        self.changed.notify_all();
        drop(state);
        self.input.changed.notify_all();
        for output in &self.outputs {
            output.changed.notify_all();
        }
        Ok((attachment, input_position))
    }

    pub(crate) fn active(&self, attachment: u64) -> bool {
        self.state().active == Some(attachment)
    }

    pub(crate) fn detach(&self, attachment: u64) {
        let _attachment = self.attachment.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state();
        let detached = state.active == Some(attachment);
        if detached {
            state.active = None;
            state.detached_at = Instant::now();
            self.changed.notify_all();
        }
        drop(state);
        if detached {
            self.input.changed.notify_all();
            for output in &self.outputs {
                output.changed.notify_all();
            }
        }
    }

    pub(crate) fn detached_for(&self) -> Option<Duration> {
        let state = self.state();
        state.active.is_none().then(|| state.detached_at.elapsed())
    }

    pub(crate) fn write_input(
        &self,
        attachment: u64,
        position: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        loop {
            let attachment_guard = self.attachment.lock().unwrap_or_else(|e| e.into_inner());
            let state = self.state();
            if state.active != Some(attachment) {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "detached"));
            }
            let mut input = self.input.state();
            if let Some(error) = &input.failed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, error.clone()));
            }
            if input.abandoned {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the process ended",
                ));
            }
            if position > input.position {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a gap in kept process input",
                ));
            }
            let skip = usize::try_from(input.position - position)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            let rest = &bytes[skip..];
            if rest.is_empty() {
                return Ok(());
            }
            if input.queued.saturating_add(rest.len()) <= INPUT_LIMIT {
                input.parts.push_back(rest.to_vec());
                input.queued = input.queued.saturating_add(rest.len());
                input.position = input.position.saturating_add(rest.len() as u64);
                self.input.changed.notify_all();
                return Ok(());
            }
            drop(state);
            drop(attachment_guard);
            input = self
                .input
                .changed
                .wait_timeout(input, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            drop(input);
        }
    }

    pub(crate) fn output(&self, stream: Stream, attachment: u64, position: u64) -> OutputPart {
        self.outputs[stream.index()].next(position, || self.active(attachment))
    }

    pub(crate) fn confirm_output(&self, stream: Stream, attachment: u64, position: u64) {
        let _attachment = self.attachment.lock().unwrap_or_else(|e| e.into_inner());
        let active = self.state().active == Some(attachment);
        if active {
            self.outputs[stream.index()].confirm(position);
        }
    }

    pub(crate) fn wait_output_confirmed(
        &self,
        stream: Stream,
        attachment: u64,
        position: u64,
    ) -> bool {
        self.outputs[stream.index()].wait_confirmed(position, || self.active(attachment))
    }

    pub(crate) fn mark_stderr_sent(&self, attachment: u64) {
        let mut state = self.state();
        if state.active == Some(attachment) {
            state.stderr_sent = Some(attachment);
            self.changed.notify_all();
        }
    }

    pub(crate) fn wait_stderr_sent(&self, attachment: u64) -> bool {
        let mut state = self.state();
        loop {
            if state.active != Some(attachment) {
                return false;
            }
            if state.stderr_sent == Some(attachment) {
                return true;
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub(crate) fn ending(&self, attachment: u64) -> Option<Closed> {
        let mut state = self.state();
        loop {
            if state.active != Some(attachment) {
                return None;
            }
            if let Some(end) = &state.end {
                return Some(end.clone());
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub(crate) fn ended(&self) -> bool {
        self.state().end.is_some()
    }

    pub(crate) fn signal(&self, signal: Signal) {
        self.process.signal(signal);
    }

    /// Makes the process impossible to resume and releases readers blocked by retained output.
    pub(crate) fn discard(&self) {
        let _attachment = self.attachment.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state();
        state.active = None;
        self.changed.notify_all();
        drop(state);
        self.input.abandon();
        for output in &self.outputs {
            output.abandon();
        }
    }

    pub(crate) fn terminate(&self, signal: Signal) {
        self.process.signal(signal);
        self.discard();
    }
}
