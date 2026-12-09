//! Programs that talk over their standard streams (language servers, the debug adapter), started
//! by a robotou server: on a host (M8-4b), on the connection the workspace's files use, or on this
//! machine (M10-4).

use std::io::{self, Read, Write};
#[cfg(all(test, unix))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use robotou_lsp::process::{Process, ProcessExit, Started};
use robotou_server::proto::{Closed, Signal, CAN_KEEP_PROCESS, CHUNK};
use robotou_server::window::Taken;
use robotou_server::{Channel, ChannelEvent, KeptProcess};

use crate::HostLink;

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeptStream {
    Stdout,
    Stderr,
}

impl KeptStream {
    fn name(self) -> &'static str {
        match self {
            KeptStream::Stdout => "stdout",
            KeptStream::Stderr => "stderr",
        }
    }
}

/// Starts `argv` on the host in `root` (as SFTP names it: `/C:/p` on Windows). On a Unix host it
/// runs under the login shell, so the user's PATH (`~/.cargo/bin` and the like) finds it, as in
/// the terminal; on Windows the server finds it on its PATH, trying `<name>.cmd` too (how npm
/// installs language servers).
pub fn start_on_host(
    link: &HostLink,
    argv: &[String],
    root: &str,
    windows: bool,
) -> io::Result<Started> {
    let cwd = crate::server_files::host_root(root);
    let command = host_command(argv, windows);
    let process = spawn(link, &command, &cwd, windows, false)?;
    Ok(started(process))
}

/// Starts a process on a host so it can be reattached after this connection ends. A server from
/// before that ability starts it as an ordinary process, preserving the old behaviour.
pub fn start_kept_on_host(
    link: &Arc<HostLink>,
    argv: &[String],
    root: &str,
    windows: bool,
) -> io::Result<(Started, Option<Arc<KeptStatus>>)> {
    let cwd = crate::server_files::host_root(root);
    let command = host_command(argv, windows);
    match spawn_kept(link, &command, &cwd, windows)? {
        Spawned::Plain(process) => Ok((started(process), None)),
        Spawned::Kept(process) => {
            let (started, status) = kept_started(Arc::clone(link), process);
            Ok((started, Some(status)))
        }
    }
}

pub(crate) fn host_command(argv: &[String], windows: bool) -> Vec<String> {
    if windows {
        return argv.to_vec();
    }
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let line = crate::quote::sh_command(&words);
    ["sh", "-c", "exec \"${SHELL:-sh}\" -lc \"$1\"", "sh", &line]
        .map(String::from)
        .to_vec()
}

/// Starts `argv` on this machine in `cwd`, through its server on `link`, which gives it robotou's
/// environment: no login shell is needed to find it. It is called on the UI's thread, so it waits
/// at most [`START_LIMIT`]; a program that starts later is stopped.
pub fn start_here(
    link: &Arc<HostLink>,
    argv: &[String],
    cwd: &std::path::Path,
) -> io::Result<Started> {
    // The server is in a folder of its own.
    let cwd = std::path::absolute(cwd)?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| io::Error::other(format!("{} is not valid Unicode", cwd.display())))?
        .to_string();
    let (link, argv) = (Arc::clone(link), argv.to_vec());
    within(START_LIMIT, move || {
        spawn(&link, &argv, &cwd, cfg!(windows), true)
    })
    .map(started)
}

/// How long the start of a program on this machine may take.
const START_LIMIT: Duration = Duration::from_secs(10);

/// The program that `start` gives, when it does within `limit`; one that comes later is stopped.
fn within(
    limit: Duration,
    start: impl FnOnce() -> io::Result<robotou_server::Process> + Send + 'static,
) -> io::Result<robotou_server::Process> {
    // Nothing is held in the channel: a program is taken at once, or comes back as not sent.
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::SendError(Ok(late))) = tx.send(start()) {
            let late: robotou_server::Process = late;
            let _ = late.signal(Signal::Kill);
        }
    });
    rx.recv_timeout(limit).unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the robotou server does not answer",
        ))
    })
}

/// Starts `argv` in `cwd`, on Windows trying `<name>.cmd` too.
fn spawn(
    link: &HostLink,
    argv: &[String],
    cwd: &str,
    windows: bool,
    wait_for_link: bool,
) -> io::Result<robotou_server::Process> {
    let start = |argv: &[String]| {
        if wait_for_link {
            link.with_once(|c| c.spawn(argv, cwd, &Default::default()))
        } else {
            link.try_with_once(|c| c.spawn(argv, cwd, &Default::default()))
        }
    };
    match start(argv) {
        Err(e) if windows && e.kind() == io::ErrorKind::NotFound && !argv.is_empty() => {
            let mut again = argv.to_vec();
            again[0] = format!("{}.cmd", argv[0]);
            start(&again).map_err(|_| e)
        }
        other => other,
    }
}

enum Spawned {
    Plain(robotou_server::Process),
    Kept(KeptProcess),
}

fn spawn_kept(link: &HostLink, argv: &[String], cwd: &str, windows: bool) -> io::Result<Spawned> {
    let start = |argv: &[String]| {
        link.try_with_once(|client| {
            if client.can(CAN_KEEP_PROCESS) {
                client
                    .keep_spawn(argv, cwd, &Default::default())
                    .map(Spawned::Kept)
            } else {
                client
                    .spawn(argv, cwd, &Default::default())
                    .map(Spawned::Plain)
            }
        })
    };
    match start(argv) {
        Err(e) if windows && e.kind() == io::ErrorKind::NotFound && !argv.is_empty() => {
            let mut again = argv.to_vec();
            again[0] = format!("{}.cmd", argv[0]);
            start(&again).map_err(|_| e)
        }
        other => other,
    }
}

/// The streams and handle of `process`.
pub fn started(process: robotou_server::Process) -> Started {
    let exit = Arc::new(Mutex::new(None));
    Started {
        stdout: Box::new(ChannelReader::new(
            process.channel.clone(),
            Some(Arc::clone(&exit)),
        )),
        stdin: Box::new(ChannelWriter(process.channel.clone())),
        stderr: Some(Box::new(ChannelReader::new(process.stderr.clone(), None))),
        process: Box::new(OnHost { process, exit }),
    }
}

/// Whether a kept process is waiting for its host connection, and why it can no longer resume.
pub struct KeptStatus {
    shared: Arc<KeptShared>,
}

impl KeptStatus {
    pub fn waiting(&self) -> bool {
        let state = self.shared.state();
        !state.stopped
            && !state.ended
            && state.failure.is_none()
            && state.attachment.as_ref().is_none_or(|attached| {
                attached.process.channel.client().is_closed()
                    || attached.generation != self.shared.link.generation()
            })
    }

    pub fn failure(&self) -> Option<String> {
        self.shared.state().failure.clone()
    }
}

#[derive(Clone)]
struct KeptAttachment {
    number: u64,
    generation: u64,
    process: KeptProcess,
}

impl KeptAttachment {
    fn position(&self, stream: KeptStream) -> u64 {
        match stream {
            KeptStream::Stdout => self.process.stdout,
            KeptStream::Stderr => self.process.errors,
        }
    }
}

struct KeptState {
    attachment: Option<KeptAttachment>,
    next_attachment: u64,
    opening: bool,
    input: u64,
    stdout: u64,
    stderr: u64,
    stopped: bool,
    ended: bool,
    failure: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputAcceptance {
    Accepted { skip: usize },
    Stale,
    Gap,
}

struct KeptShared {
    link: Arc<HostLink>,
    id: String,
    state: Mutex<KeptState>,
    changed: Condvar,
}

impl KeptShared {
    fn state(&self) -> MutexGuard<'_, KeptState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn current(&self, attachment: u64) -> bool {
        self.state()
            .attachment
            .as_ref()
            .is_some_and(|attached| attached.number == attachment)
    }

    fn invalidate(&self, attachment: u64) {
        let mut state = self.state();
        if state
            .attachment
            .as_ref()
            .is_some_and(|attached| attached.number == attachment)
        {
            state.attachment = None;
            self.changed.notify_all();
        }
    }

    fn fail(state: &mut KeptState, why: impl Into<String>) {
        state.failure = Some(why.into());
        state.attachment = None;
    }

    fn fail_attachment(&self, attachment: u64, why: impl Into<String>) {
        let mut state = self.state();
        if state
            .attachment
            .as_ref()
            .is_some_and(|attached| attached.number == attachment)
        {
            Self::fail(&mut state, why);
            self.changed.notify_all();
        }
    }

    fn accept_output(
        &self,
        attachment: u64,
        stream: KeptStream,
        position: u64,
        count: usize,
    ) -> OutputAcceptance {
        let mut state = self.state();
        if !state
            .attachment
            .as_ref()
            .is_some_and(|attached| attached.number == attachment)
        {
            return OutputAcceptance::Stale;
        }
        let expected = match stream {
            KeptStream::Stdout => &mut state.stdout,
            KeptStream::Stderr => &mut state.stderr,
        };
        if position > *expected {
            Self::fail(
                &mut state,
                format!("a gap in kept process {}", stream.name()),
            );
            self.changed.notify_all();
            return OutputAcceptance::Gap;
        }
        let skip = usize::try_from(expected.saturating_sub(position))
            .unwrap_or(usize::MAX)
            .min(count);
        let end = position.saturating_add(count as u64);
        if end > *expected {
            *expected = end;
        }
        OutputAcceptance::Accepted { skip }
    }

    fn input_position(&self, attachment: u64) -> Option<u64> {
        let state = self.state();
        state
            .attachment
            .as_ref()
            .filter(|attached| attached.number == attachment)
            .map(|_| state.input)
    }

    fn confirm_input(&self, attachment: u64, from: u64, to: u64) -> bool {
        let mut state = self.state();
        let current = state
            .attachment
            .as_ref()
            .is_some_and(|attached| attached.number == attachment);
        if !current {
            return false;
        }
        if state.input != from {
            Self::fail(&mut state, "a gap in kept process input");
            self.changed.notify_all();
            return false;
        }
        state.input = to;
        if let Some(attached) = state.attachment.as_mut() {
            attached.process.input = to;
        }
        true
    }

    fn attachment(self: &Arc<Self>) -> io::Result<KeptAttachment> {
        loop {
            let (stdout, stderr) = {
                let mut state = self.state();
                if state.stopped || state.ended {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the process ended",
                    ));
                }
                if let Some(why) = &state.failure {
                    return Err(io::Error::new(io::ErrorKind::NotFound, why.clone()));
                }
                if let Some(attached) = &state.attachment {
                    if !attached.process.channel.client().is_closed()
                        && attached.generation == self.link.generation()
                    {
                        return Ok(attached.clone());
                    }
                    state.attachment = None;
                }
                if state.opening || self.link.connected().is_none() {
                    // The app brings the connection back, with its limits: a login from here
                    // would be tried again and again.
                    state = self
                        .changed
                        .wait_timeout(state, Duration::from_millis(100))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                    drop(state);
                    continue;
                }
                state.opening = true;
                (state.stdout, state.stderr)
            };

            let opened = match self.link.connected() {
                Some(client) => client.keep_attach(&self.id, stdout, stderr),
                None => Err(io::ErrorKind::NotConnected.into()),
            };
            let mut state = self.state();
            state.opening = false;
            match opened {
                Ok(process) => {
                    let gap = if process.stdout > state.stdout {
                        Some("a gap in kept process stdout")
                    } else if process.errors > state.stderr {
                        Some("a gap in kept process stderr")
                    } else if process.input < state.input {
                        Some("a gap in kept process input")
                    } else {
                        None
                    };
                    if let Some(why) = gap {
                        Self::fail(&mut state, why);
                    } else {
                        state.input = process.input;
                        let number = state.next_attachment;
                        state.next_attachment = state.next_attachment.saturating_add(1);
                        state.attachment = Some(KeptAttachment {
                            number,
                            generation: self.link.generation(),
                            process,
                        });
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::Unsupported
                    ) =>
                {
                    state.failure = Some("host server restarted or kept process ended".into());
                }
                Err(_) => {}
            }
            self.changed.notify_all();
            let terminal = state.failure.is_some();
            drop(state);
            if terminal {
                continue;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn mark_ended(self: &Arc<Self>, how: &robotou_server::proto::Closed) {
        {
            let mut state = self.state();
            state.ended = true;
            state.attachment = None;
            if let Some(why) = &how.error {
                state.failure = Some(why.clone());
            }
            self.changed.notify_all();
        }
        let link = Arc::clone(&self.link);
        let id = self.id.clone();
        std::thread::spawn(move || {
            if let Some(client) = link.connected() {
                let _ = client.keep_forget(&id);
            }
        });
    }

    fn stop(self: &Arc<Self>) {
        {
            let mut state = self.state();
            if state.stopped || state.ended {
                return;
            }
            state.stopped = true;
            state.attachment = None;
            self.changed.notify_all();
        }
        if self.kill_on_host() {
            return;
        }
        // Once the connection is back; by then the server may have ended it itself.
        let shared = Arc::clone(self);
        std::thread::spawn(move || {
            let since = std::time::Instant::now();
            while since.elapsed() < robotou_server::daemon::KEPT_PROCESS_IDLE {
                std::thread::sleep(Duration::from_millis(100));
                if shared.kill_on_host() {
                    return;
                }
            }
        });
    }

    /// Ends the process if there is a connection; false when it may still run.
    fn kill_on_host(&self) -> bool {
        let Some(client) = self.link.connected() else {
            return false;
        };
        match client.keep_signal(&self.id, Signal::Kill, true) {
            Ok(()) => true,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    }
}

fn kept_started(link: Arc<HostLink>, process: KeptProcess) -> (Started, Arc<KeptStatus>) {
    let id = process.process.clone();
    let input = process.input;
    let stdout = process.stdout;
    let stderr = process.errors;
    let generation = link.generation();
    let shared = Arc::new(KeptShared {
        link,
        id,
        state: Mutex::new(KeptState {
            attachment: Some(KeptAttachment {
                number: 1,
                generation,
                process,
            }),
            next_attachment: 2,
            opening: false,
            input,
            stdout,
            stderr,
            stopped: false,
            ended: false,
            failure: None,
        }),
        changed: Condvar::new(),
    });
    let status = Arc::new(KeptStatus {
        shared: Arc::clone(&shared),
    });
    let started = Started {
        stdout: Box::new(KeptReader::new(
            Arc::clone(&shared),
            KeptStream::Stdout,
            1,
            stdout,
        )),
        stdin: Box::new(KeptWriter {
            shared: Arc::clone(&shared),
            position: input,
        }),
        stderr: Some(Box::new(KeptReader::new(
            Arc::clone(&shared),
            KeptStream::Stderr,
            1,
            stderr,
        ))),
        process: Box::new(OnKept { shared }),
    };
    (started, status)
}

struct KeptReader {
    shared: Arc<KeptShared>,
    stream: KeptStream,
    wire_attachment: Option<u64>,
    wire_position: u64,
    held: Vec<u8>,
    held_channel: Option<Channel>,
    at: usize,
    done: bool,
}

impl KeptReader {
    fn new(
        shared: Arc<KeptShared>,
        stream: KeptStream,
        attachment: u64,
        position: u64,
    ) -> KeptReader {
        KeptReader {
            shared,
            stream,
            wire_attachment: Some(attachment),
            wire_position: position,
            held: Vec::new(),
            held_channel: None,
            at: 0,
            done: false,
        }
    }

    /// Accepts one frame only while its attachment still owns the resume position. A repeated
    /// prefix is already in the stream and is credited without delivering it again.
    fn accept_data(&mut self, attached: &KeptAttachment, channel: &Channel, data: Vec<u8>) -> bool {
        if self.wire_attachment != Some(attached.number) {
            self.wire_attachment = Some(attached.number);
            self.wire_position = attached.position(self.stream);
        }
        let position = self.wire_position;
        self.wire_position = self.wire_position.saturating_add(data.len() as u64);
        match self
            .shared
            .accept_output(attached.number, self.stream, position, data.len())
        {
            OutputAcceptance::Accepted { skip } => {
                if skip > 0 {
                    let _ = channel.confirm(skip);
                }
                if skip == data.len() {
                    return false;
                }
                self.held = data[skip..].to_vec();
                self.held_channel = Some(channel.clone());
                self.at = 0;
                true
            }
            OutputAcceptance::Stale => false,
            OutputAcceptance::Gap => {
                self.done = true;
                false
            }
        }
    }
}

impl Read for KeptReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.at >= self.held.len() {
            if self.done {
                return Ok(0);
            }
            let attached = match self.shared.attachment() {
                Ok(attached) => attached,
                Err(_) => {
                    self.done = true;
                    return Ok(0);
                }
            };
            let channel = match self.stream {
                KeptStream::Stdout => &attached.process.channel,
                KeptStream::Stderr => &attached.process.stderr,
            };
            match channel.recv_timeout_uncredited(Duration::from_millis(100)) {
                Ok(Some(ChannelEvent::Data(data))) => {
                    self.accept_data(&attached, channel, data);
                }
                Ok(Some(ChannelEvent::Closed(_))) if self.stream == KeptStream::Stderr => {
                    if self.shared.current(attached.number) {
                        self.done = true;
                        return Ok(0);
                    }
                }
                Ok(Some(ChannelEvent::Closed(how))) => {
                    if self.shared.current(attached.number) {
                        self.shared.mark_ended(&how);
                        self.done = true;
                        return Ok(0);
                    }
                }
                Ok(None) => self.shared.invalidate(attached.number),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    if attached.process.channel.client().is_closed()
                        || attached.generation != self.shared.link.generation()
                    {
                        self.shared.invalidate(attached.number);
                    }
                }
                Err(_) => self.shared.invalidate(attached.number),
            }
        }
        let n = buf.len().min(self.held.len() - self.at);
        buf[..n].copy_from_slice(&self.held[self.at..self.at + n]);
        self.at += n;
        if let Some(channel) = &self.held_channel {
            let _ = channel.confirm(n);
        }
        if self.at == self.held.len() {
            self.held_channel = None;
        }
        Ok(n)
    }
}

struct KeptWriter {
    shared: Arc<KeptShared>,
    position: u64,
}

impl Write for KeptWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let start = self.position;
        let end = start.saturating_add(buf.len() as u64);
        while self.position < end {
            let attached = self.shared.attachment()?;
            let Some(input) = self.shared.input_position(attached.number) else {
                continue;
            };
            if input > end {
                self.shared
                    .fail_attachment(attached.number, "a gap in kept process input");
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a gap in kept process input",
                ));
            }
            if input > self.position {
                self.position = input;
                continue;
            }
            if input < self.position {
                self.shared
                    .fail_attachment(attached.number, "a gap in kept process input");
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a gap in kept process input",
                ));
            }
            let offset = usize::try_from(self.position - start).unwrap_or(buf.len());
            let count = (buf.len() - offset).min(CHUNK.saturating_sub(8));
            let bytes = &buf[offset..offset + count];
            let wanted = match attached
                .process
                .channel
                .send_positioned(self.position, bytes)
            {
                Ok(wanted) => wanted,
                Err(_) => {
                    self.shared.invalidate(attached.number);
                    continue;
                }
            };
            loop {
                match attached
                    .process
                    .channel
                    .wait_credited(wanted, Duration::from_millis(100))
                {
                    Taken::Yes => {
                        let next = self.position.saturating_add(count as u64);
                        if self
                            .shared
                            .confirm_input(attached.number, self.position, next)
                        {
                            self.position = next;
                        }
                        break;
                    }
                    Taken::TimedOut
                        if self.shared.current(attached.number)
                            && !attached.process.channel.client().is_closed() => {}
                    Taken::TimedOut | Taken::Closed => {
                        self.shared.invalidate(attached.number);
                        break;
                    }
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct OnKept {
    shared: Arc<KeptShared>,
}

impl Process for OnKept {
    fn ended(&mut self) -> io::Result<bool> {
        let state = self.shared.state();
        Ok(state.ended || state.stopped)
    }

    fn kill(&mut self) {
        self.shared.stop();
    }
}

impl Drop for OnKept {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

/// What a channel carries, read as a stream; it ends when the channel closes or the connection
/// ends, and keeps the program's exit status when the server sent one.
struct ChannelReader {
    channel: Channel,
    exit: Option<Arc<Mutex<Option<Closed>>>>,
    held: Vec<u8>,
    at: usize,
    done: bool,
}

impl ChannelReader {
    fn new(channel: Channel, exit: Option<Arc<Mutex<Option<Closed>>>>) -> ChannelReader {
        ChannelReader {
            channel,
            exit,
            held: Vec::new(),
            at: 0,
            done: false,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at >= self.held.len() {
            if self.done {
                return Ok(0);
            }
            match self.channel.recv() {
                Ok(Some(ChannelEvent::Data(data))) => {
                    self.held = data;
                    self.at = 0;
                }
                Ok(Some(ChannelEvent::Closed(how))) => {
                    self.done = true;
                    if let Some(exit) = &self.exit {
                        *exit.lock().unwrap_or_else(|e| e.into_inner()) = Some(how);
                    }
                }
                Ok(None) | Err(_) => self.done = true,
            }
        }
        let n = buf.len().min(self.held.len() - self.at);
        buf[..n].copy_from_slice(&self.held[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// The program's input; dropping it ends the input.
struct ChannelWriter(Channel);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.send(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = self.0.close();
    }
}

/// A program on the host, as a [`Process`].
struct OnHost {
    process: robotou_server::Process,
    exit: Arc<Mutex<Option<Closed>>>,
}

impl Process for OnHost {
    fn ended(&mut self) -> io::Result<bool> {
        Ok(self
            .exit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
            || self.process.channel.client().is_closed())
    }

    fn exit(&mut self) -> io::Result<Option<ProcessExit>> {
        if let Some(how) = self.exit.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(Some(ProcessExit {
                code: how.code,
                error: how.error,
            }));
        }
        if self.process.channel.client().is_closed() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the process connection ended",
            ));
        }
        Ok(None)
    }

    fn kill(&mut self) {
        if !self.ended().unwrap_or(true) {
            let _ = self.process.signal(Signal::Kill);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_older_server_uses_the_non_resumable_spawn_operation() {
        use std::os::unix::net::UnixStream;

        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let answer = server_stream.try_clone().unwrap();
        let (operation, seen) = std::sync::mpsc::channel();
        let fake = std::thread::spawn(move || {
            use robotou_server::proto::{
                read_frame, write_frame, Frame, Hello, Kind, Op, Reply, Request, Welcome, VERSION,
            };

            let hello = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(hello.kind, Kind::Hello);
            hello.parse::<Hello>().unwrap();
            write_frame(
                &mut &answer,
                &Frame::json(
                    Kind::Welcome,
                    &Welcome {
                        commit: None,
                        version: VERSION,
                        server: "old".into(),
                        error: None,
                        info: None,
                        can: Vec::new(),
                    },
                ),
            )
            .unwrap();
            let frame = read_frame(&mut server_stream).unwrap().unwrap();
            let request = frame.parse::<Request>().unwrap();
            operation
                .send(matches!(request.op, Op::Spawn { .. }))
                .unwrap();
            write_frame(
                &mut &answer,
                &Frame::json(
                    Kind::Reply,
                    &Reply::error(request.id, "test", "plain spawn was selected"),
                ),
            )
            .unwrap();
        });
        let reader = client_stream.try_clone().unwrap();
        let client = robotou_server::Client::over(reader, client_stream).unwrap();
        let link = Arc::new(HostLink::new(move || {
            Ok(crate::server_files::Link::client(client.clone()))
        }));
        link.client().unwrap();
        let error = start_kept_on_host(
            &link,
            &["old-adapter".into()],
            &std::env::temp_dir().to_string_lossy(),
            false,
        )
        .err()
        .expect("the fake refuses its plain spawn");
        assert!(error.to_string().contains("plain spawn was selected"));
        assert!(seen.recv_timeout(Duration::from_secs(5)).unwrap());
        fake.join().unwrap();
    }

    #[test]
    fn a_frame_arriving_during_reattach_is_not_duplicated() {
        use std::collections::VecDeque;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc::channel;

        struct FailWrites {
            stream: UnixStream,
            fail: Arc<AtomicBool>,
        }

        impl Write for FailWrites {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.fail.load(Ordering::SeqCst) {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
                self.stream.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.stream.flush()
            }
        }

        fn hello(stream: &mut UnixStream) {
            use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Welcome, VERSION};

            assert_eq!(read_frame(stream).unwrap().unwrap().kind, Kind::Hello);
            write_frame(
                stream,
                &Frame::json(
                    Kind::Welcome,
                    &Welcome {
                        commit: None,
                        version: VERSION,
                        server: "test".into(),
                        error: None,
                        info: None,
                        can: vec![CAN_KEEP_PROCESS.into()],
                    },
                ),
            )
            .unwrap();
        }

        fn kept_reply(stream: &mut UnixStream, id: u64, stdout: u64) {
            use robotou_server::proto::{write_frame, Frame, Kind, Reply};

            let opened = serde_json::json!({
                "process": "secret",
                "channel": 1,
                "stderr": 2,
                "input": 0,
                "stdout": stdout,
                "errors": 0,
            });
            write_frame(stream, &Frame::json(Kind::Reply, &Reply::ok(id, opened))).unwrap();
        }

        let fail = Arc::new(AtomicBool::new(false));
        let (first, mut host1) = UnixStream::pair().unwrap();
        let (hold1, finish1) = channel::<()>();
        let first_server = std::thread::spawn(move || {
            use robotou_server::proto::{read_frame, Op, Request};

            hello(&mut host1);
            let request: Request = read_frame(&mut host1).unwrap().unwrap().parse().unwrap();
            assert!(matches!(request.op, Op::KeepSpawn { .. }));
            kept_reply(&mut host1, request.id, 0);
            let _ = finish1.recv();
        });
        let old = robotou_server::Client::over(
            first.try_clone().unwrap(),
            FailWrites {
                stream: first,
                fail: Arc::clone(&fail),
            },
        )
        .unwrap();

        let (second, mut host2) = UnixStream::pair().unwrap();
        let (position, attached_at) = channel();
        let (hold2, finish2) = channel::<()>();
        let second_server = std::thread::spawn(move || {
            use robotou_server::proto::{read_frame, Op, Request};

            hello(&mut host2);
            let request: Request = read_frame(&mut host2).unwrap().unwrap().parse().unwrap();
            let Op::KeepAttach { stdout, .. } = request.op else {
                panic!("expected keep_attach");
            };
            position.send(stdout).unwrap();
            // A late reply may start before progress made while it was on its way.
            kept_reply(&mut host2, request.id, 0);
            let _ = finish2.recv();
        });
        let next = robotou_server::Client::over(second.try_clone().unwrap(), second).unwrap();
        let clients = Arc::new(Mutex::new(VecDeque::from([old.clone(), next])));
        let link = Arc::new(HostLink::new(move || {
            let client = clients.lock().unwrap().pop_front().unwrap();
            Ok(crate::server_files::Link::client(client))
        }));
        link.client().unwrap();

        let process = old
            .keep_spawn(&["fake".into()], "", &Default::default())
            .unwrap();
        let shared = Arc::new(KeptShared {
            link: Arc::clone(&link),
            id: process.process.clone(),
            state: Mutex::new(KeptState {
                attachment: Some(KeptAttachment {
                    number: 1,
                    generation: link.generation(),
                    process,
                }),
                next_attachment: 2,
                opening: false,
                input: 0,
                stdout: 0,
                stderr: 0,
                stopped: false,
                ended: false,
                failure: None,
            }),
            changed: Condvar::new(),
        });
        let old_attachment = shared.attachment().unwrap();
        let mut reader = KeptReader::new(Arc::clone(&shared), KeptStream::Stdout, 1, 0);
        assert!(reader.accept_data(
            &old_attachment,
            &old_attachment.process.channel,
            b"abcde".to_vec(),
        ));
        let mut first_five = [0; 5];
        reader.read_exact(&mut first_five).unwrap();
        assert_eq!(&first_five, b"abcde");

        fail.store(true, Ordering::SeqCst);
        assert!(old.notify(robotou_server::proto::Op::Info).is_err());
        shared.invalidate(old_attachment.number);
        link.client().unwrap();
        let opening = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.attachment().unwrap())
        };
        assert_eq!(attached_at.recv_timeout(Duration::from_secs(5)).unwrap(), 5);
        let new_attachment = opening.join().unwrap();

        assert!(!reader.accept_data(
            &old_attachment,
            &old_attachment.process.channel,
            b"stale".to_vec(),
        ));
        assert!(reader.accept_data(
            &new_attachment,
            &new_attachment.process.channel,
            b"abcdeFGHIJ".to_vec(),
        ));
        let mut next_five = [0; 5];
        reader.read_exact(&mut next_five).unwrap();
        assert_eq!(&next_five, b"FGHIJ");
        assert_eq!(
            shared.accept_output(new_attachment.number, KeptStream::Stdout, 11, 1),
            OutputAcceptance::Gap
        );

        shared.state().stopped = true;
        drop((hold1, hold2));
        first_server.join().unwrap();
        second_server.join().unwrap();
    }

    #[test]
    fn a_kept_stream_waits_for_the_link_and_continues_at_its_byte_positions() {
        use std::sync::atomic::AtomicUsize;

        let run = tempfile::tempdir().unwrap();
        let place = robotou_server::Place::at(run.path().join("run"));
        let (ready, started) = std::sync::mpsc::channel();
        let serve_at = place.clone();
        let server = std::thread::spawn(move || {
            robotou_server::daemon::serve(&serve_at, Duration::from_secs(600), || {
                ready.send(()).unwrap();
            })
        });
        started.recv_timeout(Duration::from_secs(10)).unwrap();

        let offline = Arc::new(AtomicBool::new(false));
        let opens = Arc::new(AtomicUsize::new(0));
        let link = Arc::new(HostLink::new({
            let place = place.clone();
            let offline = Arc::clone(&offline);
            let opens = Arc::clone(&opens);
            move || {
                opens.fetch_add(1, Ordering::SeqCst);
                if offline.load(Ordering::SeqCst) {
                    return Err(io::Error::new(io::ErrorKind::NotConnected, "cut"));
                }
                robotou_server::Client::connect(&place).map(crate::server_files::Link::client)
            }
        }));
        let (old, _) = link.client().unwrap();
        let argv = [
            "sh",
            "-c",
            "printf abcdefghij; sleep 0.2; printf 'during\\n'; printf 'error-during\\n' >&2; IFS= read -r x; printf 'got-%s\\n' \"$x\"; sleep 30",
        ]
        .map(String::from);
        let root = run.path().to_string_lossy().into_owned();
        let (mut process, status) = start_kept_on_host(&link, &argv, &root, false).unwrap();
        let status = status.expect("this server keeps processes");
        let mut errors = process.stderr.take().unwrap();
        let error_reader = std::thread::spawn(move || {
            let mut all = Vec::new();
            errors.read_to_end(&mut all).unwrap();
            all
        });
        let mut first = [0u8; 1];
        process.stdout.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"a");

        offline.store(true, Ordering::SeqCst);
        old.notify(robotou_server::proto::Op::Bye).unwrap();
        let since = std::time::Instant::now();
        while !status.waiting() {
            assert!(since.elapsed() < Duration::from_secs(10), "never waited");
            std::thread::sleep(Duration::from_millis(10));
        }
        // The other stream notices the cut while stdout still holds most of a received frame.
        // Those local bytes remain first, and reattachment starts after them rather than replaying.
        let mut rest = [0u8; 9];
        process.stdout.read_exact(&mut rest).unwrap();
        assert_eq!(&rest, b"bcdefghij");
        // It only waits: bringing the connection back is not its job.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(opens.load(Ordering::SeqCst), 1, "it tried to connect");
        offline.store(false, Ordering::SeqCst);
        link.client().unwrap();
        let mut during = [0u8; 7];
        process.stdout.read_exact(&mut during).unwrap();
        assert_eq!(&during, b"during\n");
        process.stdin.write_all(b"mine\n").unwrap();
        let mut answer = [0u8; 9];
        process.stdout.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"got-mine\n");
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        process.process.kill();
        assert_eq!(error_reader.join().unwrap(), b"error-during\n");
        robotou_server::Client::connect(&place)
            .unwrap()
            .stop()
            .unwrap();
        server.join().unwrap().unwrap();
    }
}
