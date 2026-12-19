//! Scripted IMAP and SMTP servers on loopback, for tests here and in the mail tab's.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::message;
use crate::net::{Security, Server};

/// A manually released synchronization point for deterministic race tests.
/// Tests should prefer this to timing-based sleeps and call [`TestBarrier::cancel`] on teardown.
#[derive(Clone, Default)]
pub struct TestBarrier {
    inner: Arc<(Mutex<BarrierState>, Condvar)>,
}

#[derive(Default)]
struct BarrierState {
    released: bool,
    cancelled: bool,
}

impl TestBarrier {
    pub fn release(&self) {
        let (state, ready) = &*self.inner;
        state.lock().unwrap_or_else(|e| e.into_inner()).released = true;
        ready.notify_all();
    }

    pub fn cancel(&self) {
        let (state, ready) = &*self.inner;
        state.lock().unwrap_or_else(|e| e.into_inner()).cancelled = true;
        ready.notify_all();
    }

    #[cfg(test)]
    fn reset(&self) {
        let (state, _) = &*self.inner;
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        state.released = false;
        state.cancelled = false;
    }

    /// Waits until released, returning `false` on cancellation or timeout.
    pub fn wait(&self, timeout: Duration) -> bool {
        let (state, ready) = &*self.inner;
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = ready
            .wait_timeout_while(guard, timeout, |s| !s.released && !s.cancelled)
            .unwrap_or_else(|e| e.into_inner());
        guard.released && !guard.cancelled
    }
}

/// Monotonic manual clock with millisecond precision for deterministic test scheduling.
#[derive(Clone, Default)]
pub struct ManualClock(Arc<AtomicU64>);

impl ManualClock {
    pub fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }

    pub fn advance(&self, duration: Duration) -> Duration {
        let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let value = self
            .0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_add(millis))
            })
            .unwrap_or_else(|current| current)
            .saturating_add(millis);
        Duration::from_millis(value)
    }
}

impl robotou_otp::keyring::KeyringClock for ManualClock {
    fn now(&self) -> Duration {
        ManualClock::now(self)
    }
}

/// Cooperative stop signal for fixture callbacks that may wait for test-controlled work.
#[derive(Clone)]
pub struct TestCancellation {
    stop: Arc<AtomicBool>,
    read_poll_observed: TestBarrier,
}

impl TestCancellation {
    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn note_read_poll(&self) {
        self.read_poll_observed.release();
    }
}

#[derive(Default)]
struct RuntimeState {
    stopping: bool,
    active: Vec<(u64, TcpStream)>,
}

struct ServerRuntime {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<RuntimeState>>,
    #[cfg(test)]
    stop_started: TestBarrier,
    #[cfg(test)]
    read_poll_observed: TestBarrier,
    thread: Option<JoinHandle<()>>,
}

struct ActiveConnection {
    id: u64,
    state: Arc<Mutex<RuntimeState>>,
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .retain(|(id, _)| *id != self.id);
    }
}

fn request_runtime_stop(stop: &AtomicBool, state: &Mutex<RuntimeState>) {
    stop.store(true, Ordering::SeqCst);
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    state.stopping = true;
    for (_, stream) in state.active.drain(..) {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

impl ServerRuntime {
    fn spawn(
        listener: TcpListener,
        serve: impl Fn(TcpStream, TestCancellation) + Send + Sync + 'static,
    ) -> Self {
        Self::spawn_with_admission_hook(listener, serve, None)
    }

    fn spawn_with_admission_hook(
        listener: TcpListener,
        serve: impl Fn(TcpStream, TestCancellation) + Send + Sync + 'static,
        admission_hook: Option<(TestBarrier, TestBarrier)>,
    ) -> Self {
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(RuntimeState::default()));
        #[cfg(test)]
        let stop_started = TestBarrier::default();
        let read_poll_observed = TestBarrier::default();
        let thread_stop = Arc::clone(&stop);
        let thread_state = Arc::clone(&state);
        let thread_read_poll_observed = read_poll_observed.clone();
        let serve = Arc::new(serve);
        let thread = thread::spawn(move || {
            let cancellation = TestCancellation {
                stop: Arc::clone(&thread_stop),
                read_poll_observed: thread_read_poll_observed,
            };
            let mut connections: Vec<JoinHandle<()>> = Vec::new();
            let run_result = panic::catch_unwind(AssertUnwindSafe(|| {
                let mut next_connection_id = 0u64;
                loop {
                    let mut at = 0;
                    while at < connections.len() {
                        if connections[at].is_finished() {
                            if let Err(payload) = connections.swap_remove(at).join() {
                                panic::resume_unwind(payload);
                            }
                        } else {
                            at += 1;
                        }
                    }
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // Windows accepted sockets inherit a nonblocking listener's mode.
                            // Restore blocking operation before applying cancellation poll timeouts.
                            if stream.set_nonblocking(false).is_err() {
                                let _ = stream.shutdown(Shutdown::Both);
                                continue;
                            }
                            if stream
                                .set_read_timeout(Some(Duration::from_millis(250)))
                                .is_err()
                            {
                                let _ = stream.shutdown(Shutdown::Both);
                                continue;
                            }
                            if let Some((entered, proceed)) = &admission_hook {
                                entered.release();
                                if !proceed.wait(Duration::from_secs(30)) {
                                    let _ = stream.shutdown(Shutdown::Both);
                                    continue;
                                }
                            }
                            let tracked = match stream.try_clone() {
                                Ok(tracked) => tracked,
                                Err(_) => {
                                    let _ = stream.shutdown(Shutdown::Both);
                                    continue;
                                }
                            };
                            let connection_id = next_connection_id;
                            next_connection_id = next_connection_id.wrapping_add(1);
                            {
                                let mut state =
                                    thread_state.lock().unwrap_or_else(|e| e.into_inner());
                                if state.stopping {
                                    let _ = stream.shutdown(Shutdown::Both);
                                    continue;
                                }
                                state.active.push((connection_id, tracked));
                            }
                            let serve = Arc::clone(&serve);
                            let state = Arc::clone(&thread_state);
                            let cancellation = cancellation.clone();
                            connections.push(thread::spawn(move || {
                                let _active = ActiveConnection {
                                    id: connection_id,
                                    state,
                                };
                                serve(stream, cancellation);
                            }));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(10));
                        }
                        Err(error) => panic!("mail fixture accept failed: {error}"),
                    }
                }
            }));

            // Cancellation is cooperative: fixture callbacks must observe TestCancellation and
            // return. Socket reads are also interrupted here. Join every admitted worker before
            // propagating the first panic so no fixture work outlives its owner.
            request_runtime_stop(&thread_stop, &thread_state);
            let mut first_panic = run_result.err();
            for connection in connections {
                if let Err(payload) = connection.join() {
                    if first_panic.is_none() {
                        first_panic = Some(payload);
                    }
                }
            }
            if let Some(payload) = first_panic {
                panic::resume_unwind(payload);
            }
        });
        Self {
            stop,
            state,
            #[cfg(test)]
            stop_started,
            #[cfg(test)]
            read_poll_observed,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) {
        let first_stop = !self.stop.swap(true, Ordering::SeqCst);
        if first_stop {
            request_runtime_stop(&self.stop, &self.state);
            #[cfg(test)]
            self.stop_started.release();
        }
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
        if let Some(thread) = self.thread.take() {
            if let Err(panic) = thread.join() {
                if !std::thread::panicking() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }
}

impl Drop for ServerRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A joinable scripted IMAP fixture. Dropping it closes sockets and joins all server threads.
pub struct FakeImapServer {
    server: Server,
    log: Arc<Mutex<Vec<String>>>,
    runtime: ServerRuntime,
}

impl FakeImapServer {
    pub fn server(&self) -> Server {
        self.server.clone()
    }

    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.log)
    }

    pub fn stop(mut self) {
        self.runtime.stop();
    }
}

/// A scripted IMAP server on loopback: each command line it is sent is passed to `answer`, which gives
/// the untagged lines; then the tagged OK (or the NO/BAD `answer` put first, as `!NO ...`).
pub fn fake_imap_server(
    answer: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
) -> FakeImapServer {
    fake_imap_server_cancellable(move |command, _| answer(command))
}

/// A scripted IMAP fixture whose answer callback receives the runtime's cooperative stop signal.
pub fn fake_imap_server_cancellable(
    answer: impl Fn(&str, &TestCancellation) -> Vec<String> + Send + Sync + 'static,
) -> FakeImapServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let answer = Arc::new(answer);
    let seen = Arc::clone(&log);
    let runtime = ServerRuntime::spawn(listener, move |stream, cancellation| {
        serve_imap(stream, &*answer, &seen, &cancellation);
    });
    FakeImapServer {
        server: Server::new("127.0.0.1", port, Security::Plain),
        log,
        runtime,
    }
}

/// Legacy compatibility helper that intentionally detaches and leaks its fixture runtime.
/// New and deterministic tests must retain [`FakeImapServer`] from [`fake_imap_server`].
pub fn fake_imap(
    answer: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    let fixture = fake_imap_server(answer);
    let result = (fixture.server(), fixture.log());
    std::mem::forget(fixture);
    result
}

fn is_read_poll(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

/// Reads one line, keeping every byte across cancellation polls: a poll can fall inside a
/// multi-byte character, so the line is decoded only once it is complete (`read_line` would
/// drop an unfinished character's bytes at the poll and then fail on the rest).
fn read_line_cancellable(
    reader: &mut impl BufRead,
    line: &mut String,
    cancellation: &TestCancellation,
) -> Option<()> {
    let mut bytes = Vec::new();
    loop {
        // `read_until` keeps what it consumed in `bytes` when it returns an error.
        // Counts only this call's bytes: at end of input after a poll, `bytes` may still hold a
        // final line without a line ending, delivered just as it would be without the poll.
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) if bytes.is_empty() => return None,
            Ok(_) => {
                line.push_str(std::str::from_utf8(&bytes).ok()?);
                return Some(());
            }
            Err(error) if is_read_poll(&error) => {
                cancellation.note_read_poll();
                if cancellation.is_cancelled() {
                    return None;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

fn read_exact_cancellable(
    reader: &mut impl Read,
    bytes: &mut [u8],
    cancellation: &TestCancellation,
) -> Option<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        match reader.read(&mut bytes[offset..]) {
            Ok(0) => return None,
            Ok(read) => offset += read,
            Err(error) if is_read_poll(&error) => {
                cancellation.note_read_poll();
                if cancellation.is_cancelled() {
                    return None;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(())
}

fn read_imap_command(
    r: &mut BufReader<std::net::TcpStream>,
    w: &mut std::net::TcpStream,
    cancellation: &TestCancellation,
) -> Option<(String, String, Option<Vec<u8>>)> {
    let mut line = String::new();
    read_line_cancellable(r, &mut line, cancellation)?;
    let line = line.trim_end_matches(['\r', '\n']).to_string();
    let (tag, first_cmd) = line.split_once(' ').unwrap_or((&line, ""));
    let tag = tag.to_string();
    let mut command = first_cmd.to_string();
    let mut append_body = None;

    loop {
        if let Some(n) = command
            .strip_suffix("+}")
            .and_then(|c| c.rsplit_once('{'))
            .and_then(|(_, n)| n.parse::<usize>().ok())
        {
            // Non-synchronizing literal ({n+}): client sends bytes immediately without waiting
            // for `+ `. Replace the `{n+}` marker with a quoted string for easy command parsing.
            let mut lit = vec![0; n];
            read_exact_cancellable(r, &mut lit, cancellation)?;
            let text = String::from_utf8_lossy(&lit);
            let escaped = format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
            let cut = command.rfind('{').unwrap_or(command.len());
            command.truncate(cut);
            command.push_str(&escaped);
            let mut rest = String::new();
            if read_line_cancellable(r, &mut rest, cancellation).is_none() {
                break;
            }
            command.push_str(rest.trim_end_matches(['\r', '\n']));
            continue;
        }
        if let Some(n) = command
            .strip_suffix('}')
            .and_then(|c| c.rsplit_once('{'))
            .and_then(|(_, n)| n.parse::<usize>().ok())
        {
            // Synchronizing literal ({n}), e.g. APPEND body.
            w.write_all(b"+ go ahead\r\n").ok()?;
            let mut body = vec![0; n];
            read_exact_cancellable(r, &mut body, cancellation)?;
            let mut rest = String::new();
            read_line_cancellable(r, &mut rest, cancellation)?;
            append_body = Some(body);
        }
        break;
    }
    Some((tag, command, append_body))
}

fn serve_imap(
    s: std::net::TcpStream,
    answer: &(impl Fn(&str, &TestCancellation) -> Vec<String> + ?Sized),
    seen: &Mutex<Vec<String>>,
    cancellation: &TestCancellation,
) {
    let Ok(mut w) = s.try_clone() else { return };
    let mut r = BufReader::new(s);
    if w.write_all(b"* OK fake IMAP ready\r\n").is_err() {
        return;
    }
    while !cancellation.is_cancelled() {
        let Some((tag, command, _append_body)) = read_imap_command(&mut r, &mut w, cancellation)
        else {
            return;
        };
        seen.lock().unwrap().push(command.clone());
        let mut status = "OK done".to_string();
        for out in answer(&command, cancellation) {
            if cancellation.is_cancelled() {
                return;
            }
            if out.starts_with('+') {
                // A continuation: the client's next line is logged as an answer.
                if w.write_all(format!("{out}\r\n").as_bytes()).is_err() {
                    return;
                }
                let mut more = String::new();
                if read_line_cancellable(&mut r, &mut more, cancellation).is_none() {
                    return;
                }
                seen.lock().unwrap().push(more.trim_end().to_string());
            } else if let Some(s) = out.strip_prefix('!') {
                status = s.to_string();
            } else if w.write_all(out.as_bytes()).is_err() || w.write_all(b"\r\n").is_err() {
                return;
            }
        }
        if w.write_all(format!("{tag} {status}\r\n").as_bytes())
            .is_err()
        {
            return;
        }
        if command.starts_with("LOGOUT") {
            return;
        }
    }
}

/// One stored message inside [`MockFolder`].
#[derive(Debug, Clone)]
pub struct MockMessage {
    pub uid: u32,
    pub flags: Vec<String>,
    pub raw: Vec<u8>,
    pub internal_date: i64,
}

/// One mailbox inside [`MockImapState`].
#[derive(Debug, Clone)]
pub struct MockFolder {
    pub permanent_flags: Option<String>,
    pub reject_keywords: bool,
    pub name: String,
    pub attributes: Vec<String>,
    pub uid_validity: u32,
    pub next_uid: u32,
    pub messages: Vec<MockMessage>,
}

impl MockFolder {
    pub fn new(name: impl Into<String>, attributes: &[&str], uid_validity: u32) -> Self {
        Self {
            name: name.into(),
            permanent_flags: None,
            reject_keywords: false,
            attributes: attributes.iter().map(|s| (*s).to_string()).collect(),
            uid_validity,
            next_uid: 1,
            messages: Vec::new(),
        }
    }

    pub fn push(&mut self, flags: &[&str], raw: impl Into<Vec<u8>>) -> u32 {
        self.push_with_internal_date(flags, raw, 1_700_000_000 + i64::from(self.next_uid))
    }

    pub fn push_with_internal_date(
        &mut self,
        flags: &[&str],
        raw: impl Into<Vec<u8>>,
        internal_date: i64,
    ) -> u32 {
        let uid = self.next_uid;
        self.push_with_uid(uid, flags, raw, internal_date);
        uid
    }

    /// Inserts an explicit UID, useful for sparse-UID and reset fixtures.
    pub fn push_with_uid(
        &mut self,
        uid: u32,
        flags: &[&str],
        raw: impl Into<Vec<u8>>,
        internal_date: i64,
    ) {
        assert!(uid > 0, "IMAP UIDs are positive");
        assert!(
            self.messages.iter().all(|message| message.uid != uid),
            "duplicate fixture UID {uid}"
        );
        self.next_uid = self.next_uid.max(uid.saturating_add(1));
        self.messages.push(MockMessage {
            uid,
            flags: flags.iter().map(|s| (*s).to_string()).collect(),
            raw: raw.into(),
            internal_date,
        });
    }
}

/// Deterministic MIME message used by paging and UID fixtures.
pub fn fixture_message(uid: u32) -> Vec<u8> {
    format!(
        "From: Sender {uid} <sender{uid}@example.test>\r\n\
         To: receiver@example.test\r\n\
         Subject: Fixture message {uid}\r\n\
         Date: Tue, 14 Nov 2023 22:13:{:02} +0000\r\n\
         Message-ID: <fixture-{uid}@example.test>\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n\
         Body {uid}\r\n",
        uid % 60
    )
    .into_bytes()
}

/// Mailbox fixture larger than both historical 100- and 200-message page limits.
pub fn more_than_200_messages() -> MockImapState {
    let mut state = MockImapState::default();
    let inbox = state.folder_mut("INBOX").unwrap();
    for uid in 1..=251 {
        let flags: &[&str] = if uid % 3 == 0 { &["\\Seen"] } else { &[] };
        inbox.push(flags, fixture_message(uid));
    }
    state
}

/// Sparse UID fixture that must never be interpreted as contiguous sequence numbers.
pub fn sparse_uids() -> MockImapState {
    let mut state = MockImapState::default();
    let inbox = state.folder_mut("INBOX").unwrap();
    for uid in [1, 7, 42, 1_000] {
        inbox.push_with_uid(
            uid,
            &[],
            fixture_message(uid),
            1_700_000_000 + i64::from(uid),
        );
    }
    state
}

/// Before/after states for a mailbox recreated with a new UIDVALIDITY and reused UIDs.
pub fn uidvalidity_reset() -> (MockImapState, MockImapState) {
    let mut before = sparse_uids();
    before.folder_mut("INBOX").unwrap().uid_validity = 41;
    let mut after = MockImapState::default();
    let inbox = after.folder_mut("INBOX").unwrap();
    inbox.uid_validity = 42;
    inbox.push_with_uid(1, &[], fixture_message(9_001), 1_800_000_001);
    inbox.push_with_uid(2, &[], fixture_message(9_002), 1_800_000_002);
    (before, after)
}

/// Multipart fixture with an inline CID image and a named attachment.
pub fn message_with_attachments() -> Vec<u8> {
    b"From: Alice <alice@example.test>\r\n\
To: receiver@example.test\r\n\
Subject: Attachment fixture\r\n\
Message-ID: <attachments@example.test>\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
--outer\r\n\
Content-Type: multipart/related; boundary=related\r\n\r\n\
--related\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Fixture</p><img src=\"cid:pixel@example.test\">\r\n\
--related\r\n\
Content-Type: image/png\r\n\
Content-ID: <pixel@example.test>\r\n\
Content-Disposition: inline; filename=\"pixel.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
UE5H\r\n\
--related--\r\n\
--outer\r\n\
Content-Type: application/octet-stream; name=\"report.bin\"\r\n\
Content-Disposition: attachment; filename=\"report.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AAECAwQ=\r\n\
--outer--\r\n"
        .to_vec()
}

/// Mutable state backing [`stateful_imap`].
#[derive(Debug, Clone)]
pub struct MockImapState {
    pub folders: Vec<MockFolder>,
    pub return_appenduid: bool,
    pub capabilities: String,
}

impl Default for MockImapState {
    fn default() -> Self {
        Self {
            folders: vec![
                MockFolder::new("INBOX", &["\\HasNoChildren"], 1),
                MockFolder::new("Drafts", &["\\HasNoChildren", "\\Drafts"], 2),
                MockFolder::new("Sent", &["\\HasNoChildren", "\\Sent"], 3),
                MockFolder::new("Trash", &["\\HasNoChildren", "\\Trash"], 4),
            ],
            return_appenduid: true,
            capabilities: "IMAP4rev1 UIDPLUS MOVE LITERAL+".to_string(),
        }
    }
}

impl MockImapState {
    pub fn folder(&self, name: &str) -> Option<&MockFolder> {
        self.folders.iter().find(|f| f.name == name)
    }

    pub fn folder_mut(&mut self, name: &str) -> Option<&mut MockFolder> {
        self.folders.iter_mut().find(|f| f.name == name)
    }
}

/// Passphrase used for [`LEGACY_V1_VAULT`]. This is test data, not a real credential.
pub const LEGACY_V1_PASSPHRASE: &str = "fixture passphrase";

/// Frozen bytes written once by the v1 writer. Never regenerate this with the current serializer:
/// it exists to detect accidental removal of legacy-envelope or legacy-payload support.
pub const LEGACY_V1_VAULT: &str = r#"{
  "version": 1,
  "kdfParams": {
    "memLimit": 8192,
    "opsLimit": 1,
    "salt": "vgr6RXOULsRI/lzN0b989Q=="
  },
  "encryptedData": "CRHc3jrv2is2XLWw8yn4LYUeTvQNPzrrG+6LuM4/KxbEmXtJo1QGcrMH7IduRtzdN6V+MCPqiVFVUerCiw3gmNUIW23E5mOvMczWG5pxPYFxOWYWUWEvg6CnCrErmke+Uz1U5PI0WYSoGfOqbBWCZ0XehnbbkoFAGA5v4HuQ14Y+o8VKiEOTdFj7UAKWI8RYlT3uH3hJumzkiJJc+orVBcgulvxuEiEzrYmPflZ5FXPBbQDR4s91QJGYGajTx0FJpY9EFfCOIdTUMaJfpsgYAIlLHEGYBGG2jdp/zB09kGSHtuWp11WyNQL/M0nkIpHohJ2qJfMuRAl9l0HD9vjs4RdhMKYnzrpcnUnyvqfqucHzqJEM01vvZoL7i9bwFuXdBhaoxq8HtkpcCRFJe8fsdwVi4/AHxEzEo7KRfdsRb4Y6CQ==",
  "encryptionNonce": "1kDycx+4bRX6QAHQdJPsacqL36iTIv7n"
}"#;

/// Writes and opens the frozen unversioned-payload/v1-envelope account vault.
pub fn legacy_vault(
    path: &std::path::Path,
    passphrase: &str,
) -> Result<crate::Vault, crate::VaultError> {
    assert_eq!(
        passphrase, LEGACY_V1_PASSPHRASE,
        "frozen fixture passphrase"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| crate::VaultError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    std::fs::write(path, LEGACY_V1_VAULT).map_err(|source| crate::VaultError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    crate::Vault::open(path, passphrase)
}

/// A joinable stateful IMAP fixture with inspectable mailbox state and command log.
pub struct StatefulImapServer {
    server: Server,
    state: Arc<Mutex<MockImapState>>,
    log: Arc<Mutex<Vec<String>>>,
    runtime: ServerRuntime,
}

impl StatefulImapServer {
    pub fn server(&self) -> Server {
        self.server.clone()
    }

    pub fn state(&self) -> Arc<Mutex<MockImapState>> {
        Arc::clone(&self.state)
    }

    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.log)
    }

    pub fn stop(mut self) {
        self.runtime.stop();
    }
}

/// Compatibility tuple returned by the original stateful helper.
pub type StatefulImapHandle = (Server, Arc<Mutex<MockImapState>>, Arc<Mutex<Vec<String>>>);

/// A stateful in-memory IMAP server on loopback supporting `LIST`, `SELECT`, `FETCH`,
/// `UID FETCH`, `UID SEARCH`, `APPEND` (with optional `APPENDUID`), `STORE`/`UID STORE`,
/// `EXPUNGE`/`UID EXPUNGE`, `UID COPY`, `UID MOVE`, `CREATE`, `RENAME`, and `DELETE`.
pub fn stateful_imap_server(initial: MockImapState) -> StatefulImapServer {
    stateful_imap_server_losing_responses(initial, &[])
}

/// A [`stateful_imap_server`] fixture that applies a matching command, then closes the connection
/// before sending its response. Each prefix is consumed once across all connections.
pub fn stateful_imap_server_losing_responses(
    initial: MockImapState,
    command_prefixes: &[&str],
) -> StatefulImapServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(initial));
    let log = Arc::new(Mutex::new(Vec::new()));
    let lost = Arc::new(Mutex::new(
        command_prefixes
            .iter()
            .map(|prefix| prefix.to_ascii_uppercase())
            .collect::<Vec<_>>(),
    ));
    let state_all = Arc::clone(&state);
    let log_all = Arc::clone(&log);
    let runtime = ServerRuntime::spawn(listener, move |stream, cancellation| {
        serve_stateful_imap(stream, &state_all, &log_all, &lost, &cancellation);
    });
    StatefulImapServer {
        server: Server::new("127.0.0.1", port, Security::Plain),
        state,
        log,
        runtime,
    }
}

/// Legacy compatibility helper that intentionally detaches and leaks its fixture runtime.
/// New and deterministic tests must retain [`StatefulImapServer`].
pub fn stateful_imap(initial: MockImapState) -> StatefulImapHandle {
    let fixture = stateful_imap_server(initial);
    let result = (fixture.server(), fixture.state(), fixture.log());
    std::mem::forget(fixture);
    result
}

/// Legacy compatibility helper that intentionally detaches and leaks its fixture runtime.
/// New and deterministic tests must retain [`StatefulImapServer`].
pub fn stateful_imap_losing_responses(
    initial: MockImapState,
    command_prefixes: &[&str],
) -> StatefulImapHandle {
    let fixture = stateful_imap_server_losing_responses(initial, command_prefixes);
    let result = (fixture.server(), fixture.state(), fixture.log());
    std::mem::forget(fixture);
    result
}

fn serve_stateful_imap(
    s: std::net::TcpStream,
    state: &Mutex<MockImapState>,
    seen: &Mutex<Vec<String>>,
    lost_responses: &Mutex<Vec<String>>,
    cancellation: &TestCancellation,
) {
    let Ok(mut w) = s.try_clone() else { return };
    let mut r = BufReader::new(s);
    let _ = w.write_all(b"* OK mock IMAP ready\r\n");
    let mut selected: Option<String> = None;

    while !cancellation.is_cancelled() {
        let Some((tag, command, append_body)) = read_imap_command(&mut r, &mut w, cancellation)
        else {
            return;
        };
        seen.lock().unwrap().push(command.clone());
        let mut st = state.lock().unwrap();
        let (untagged, status, quit) =
            dispatch_stateful(&mut st, &mut selected, &command, append_body);
        drop(st);
        let upper = command.to_ascii_uppercase();
        let lose_response = {
            let mut prefixes = lost_responses.lock().unwrap();
            prefixes
                .iter()
                .position(|prefix| upper.starts_with(prefix.as_str()))
                .map(|at| prefixes.remove(at))
                .is_some()
        };
        if lose_response {
            return;
        }
        for line in untagged {
            if w.write_all(&line).is_err() || w.write_all(b"\r\n").is_err() {
                return;
            }
        }
        if w.write_all(format!("{tag} {status}\r\n").as_bytes())
            .is_err()
        {
            return;
        }
        if quit {
            return;
        }
    }
}

fn dispatch_stateful(
    state: &mut MockImapState,
    selected: &mut Option<String>,
    command: &str,
    append_body: Option<Vec<u8>>,
) -> (Vec<Vec<u8>>, String, bool) {
    let upper = command.to_ascii_uppercase();
    if upper.starts_with("LOGOUT") {
        return (vec![b"* BYE bye".to_vec()], "OK logged out".into(), true);
    }
    if upper.starts_with("LOGIN") || upper.starts_with("NOOP") || upper.starts_with("CLOSE") {
        if upper.starts_with("CLOSE") {
            *selected = None;
        }
        return (vec![], "OK done".into(), false);
    }
    if upper.starts_with("CAPABILITY") {
        return (
            vec![format!("* CAPABILITY {}", state.capabilities).into_bytes()],
            "OK done".into(),
            false,
        );
    }
    if upper.starts_with("STATUS ") {
        let (name, _) = parse_imap_atom_or_quoted(command[7..].trim());
        let Some(folder) = state.folder(&name) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let unread = folder
            .messages
            .iter()
            .filter(|m| !m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen")))
            .count();
        return (
            vec![format!(
                "* STATUS \"{}\" (MESSAGES {} UIDVALIDITY {} UNSEEN {unread})",
                escape_imap(&folder.name),
                folder.messages.len(),
                folder.uid_validity
            )
            .into_bytes()],
            "OK STATUS completed".into(),
            false,
        );
    }
    if upper.starts_with("LIST ") {
        let lines = state
            .folders
            .iter()
            .map(|f| {
                format!(
                    "* LIST ({}) \"/\" \"{}\"",
                    f.attributes.join(" "),
                    escape_imap(&f.name)
                )
                .into_bytes()
            })
            .collect();
        return (lines, "OK LIST completed".into(), false);
    }
    if upper.starts_with("SELECT ") || upper.starts_with("EXAMINE ") {
        let rest = command.split_once(' ').map(|(_, r)| r).unwrap_or("");
        let (name, _) = parse_imap_atom_or_quoted(rest.trim());
        let Some(folder) = state.folder(&name) else {
            return (vec![], format!("NO no such mailbox {name}"), false);
        };
        *selected = Some(folder.name.clone());
        let mut lines = vec![
            format!("* {} EXISTS", folder.messages.len()).into_bytes(),
            format!("* OK [UIDVALIDITY {}] ok", folder.uid_validity).into_bytes(),
        ];
        if let Some(flags) = &folder.permanent_flags {
            lines.push(format!("* OK [PERMANENTFLAGS ({flags})] ok").into_bytes());
        }
        return (lines, "OK [READ-WRITE] SELECT completed".into(), false);
    }
    if upper.starts_with("CREATE ") {
        let rest = command[7..].trim();
        let (name, _) = parse_imap_atom_or_quoted(rest);
        if name.is_empty() || state.folder(&name).is_some() {
            return (vec![], format!("NO cannot create {name}"), false);
        }
        let next_validity = state
            .folders
            .iter()
            .map(|f| f.uid_validity)
            .max()
            .unwrap_or(0)
            + 1;
        state
            .folders
            .push(MockFolder::new(name, &["\\HasNoChildren"], next_validity));
        return (vec![], "OK CREATE completed".into(), false);
    }
    if upper.starts_with("RENAME ") {
        let rest = command[7..].trim();
        let (from, after_from) = parse_imap_atom_or_quoted(rest);
        let (to, _) = parse_imap_atom_or_quoted(after_from.trim());
        if state.folder(&from).is_none() || state.folder(&to).is_some() || to.is_empty() {
            return (vec![], "NO cannot rename".into(), false);
        }
        if let Some(f) = state.folder_mut(&from) {
            f.name = to.clone();
        }
        if selected.as_deref() == Some(from.as_str()) {
            *selected = Some(to);
        }
        return (vec![], "OK RENAME completed".into(), false);
    }
    if upper.starts_with("DELETE ") {
        let rest = command[7..].trim();
        let (name, _) = parse_imap_atom_or_quoted(rest);
        if name.eq_ignore_ascii_case("INBOX") {
            return (vec![], "NO cannot delete INBOX".into(), false);
        }
        let before = state.folders.len();
        state.folders.retain(|f| f.name != name);
        if state.folders.len() == before {
            return (vec![], format!("NO no such mailbox {name}"), false);
        }
        if selected.as_deref() == Some(name.as_str()) {
            *selected = None;
        }
        return (vec![], "OK DELETE completed".into(), false);
    }
    if upper.starts_with("APPEND ") {
        let rest = command[7..].trim();
        let (folder_name, after_folder) = parse_imap_atom_or_quoted(rest);
        let after_folder = after_folder.trim();
        let flags: Vec<String> = if let Some(inner) = after_folder.strip_prefix('(') {
            inner
                .split_once(')')
                .map(|(f, _)| f.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let Some(folder) = state.folder_mut(&folder_name) else {
            return (vec![], format!("NO no such mailbox {folder_name}"), false);
        };
        let uid = folder.next_uid;
        folder.next_uid += 1;
        let validity = folder.uid_validity;
        folder.messages.push(MockMessage {
            uid,
            flags,
            raw: append_body.unwrap_or_default(),
            internal_date: 1_700_000_000 + i64::from(uid),
        });
        let status = if state.return_appenduid {
            format!("OK [APPENDUID {validity} {uid}] APPEND completed")
        } else {
            "OK APPEND completed".into()
        };
        return (vec![], status, false);
    }
    if upper.starts_with("UID SORT ") {
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let Some((sort, rest)) = command[9..].trim().split_once(") ") else {
            return (vec![], "BAD malformed SORT".into(), false);
        };
        let criteria = rest
            .split_once(' ')
            .map(|(_, value)| value)
            .unwrap_or("ALL");
        let tokens = tokenize_search(criteria);
        let mut pos = 0;
        let mut exprs = Vec::new();
        while pos < tokens.len() {
            match parse_search_key(&tokens, &mut pos) {
                Ok(expr) => exprs.push(expr),
                Err(msg) => return (vec![], format!("BAD {msg}"), false),
            }
        }
        let mut matched: Vec<(i64, u32)> = folder
            .messages
            .iter()
            .filter(|m| exprs.iter().all(|e| eval_search_key(e, m)))
            .map(|m| {
                let header = split_header(&m.raw);
                let summary = message::summary_with_date_fallback(
                    m.uid,
                    header,
                    &[],
                    m.raw.len() as u32,
                    m.internal_date,
                );
                (summary.date, m.uid)
            })
            .collect();
        // Stable sorting keeps mailbox sequence order for equal dates, even in reverse.
        if sort.to_ascii_uppercase().contains("REVERSE DATE") {
            matched.sort_by_key(|&(date, _)| std::cmp::Reverse(date));
        } else {
            matched.sort_by_key(|&(date, _)| date);
        }
        let ids: Vec<String> = matched
            .into_iter()
            .map(|(_, uid)| uid.to_string())
            .collect();
        let line = if ids.is_empty() {
            b"* SORT".to_vec()
        } else {
            format!("* SORT {}", ids.join(" ")).into_bytes()
        };
        return (vec![line], "OK SORT completed".into(), false);
    }
    if upper.starts_with("UID SEARCH ") {
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let criteria = command[11..].trim();
        let tokens = tokenize_search(criteria);
        let mut pos = 0;
        if tokens
            .get(pos)
            .is_some_and(|t| t.eq_ignore_ascii_case("CHARSET"))
        {
            pos += 2; // skip CHARSET <name>
        }
        let mut exprs = Vec::new();
        while pos < tokens.len() {
            match parse_search_key(&tokens, &mut pos) {
                Ok(expr) => exprs.push(expr),
                Err(msg) => return (vec![], format!("BAD {msg}"), false),
            }
        }
        let matched: Vec<String> = folder
            .messages
            .iter()
            .filter(|m| exprs.iter().all(|e| eval_search_key(e, m)))
            .map(|m| m.uid.to_string())
            .collect();
        let line = if matched.is_empty() {
            b"* SEARCH".to_vec()
        } else {
            format!("* SEARCH {}", matched.join(" ")).into_bytes()
        };
        return (vec![line], "OK SEARCH completed".into(), false);
    }
    if upper.starts_with("UID FETCH ") || upper.starts_with("FETCH ") {
        let by_uid = upper.starts_with("UID FETCH ");
        let rest = if by_uid {
            &command[10..]
        } else {
            &command[6..]
        };
        let (set_str, items) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let max_id = if by_uid {
            folder.messages.iter().map(|m| m.uid).max().unwrap_or(0)
        } else {
            folder.messages.len() as u32
        };
        let items_upper = items.to_ascii_uppercase();
        let want_header = items_upper.contains("HEADER");
        let want_internal_date = items_upper.contains("INTERNALDATE");
        let want_body = items_upper.contains("BODY.PEEK[]") || items_upper.contains("BODY[]");
        let partial = items_upper
            .split_once("BODY.PEEK[]<0.")
            .or_else(|| items_upper.split_once("BODY[]<0."))
            .and_then(|(_, rest)| rest.split_once('>'))
            .and_then(|(count, _)| count.parse::<usize>().ok());
        let mut lines = Vec::new();
        for (idx, msg) in folder.messages.iter().enumerate() {
            let seq = (idx + 1) as u32;
            let key = if by_uid { msg.uid } else { seq };
            if !in_id_set(key, set_str, max_id) {
                continue;
            }
            let mut resp = format!(
                "* {seq} FETCH (UID {} FLAGS ({}) RFC822.SIZE {}",
                msg.uid,
                msg.flags.join(" "),
                msg.raw.len()
            )
            .into_bytes();
            if want_internal_date {
                use chrono::{DateTime, Utc};
                if let Some(date) = DateTime::<Utc>::from_timestamp(msg.internal_date, 0) {
                    resp.extend_from_slice(
                        format!(" INTERNALDATE \"{}\"", date.format("%d-%b-%Y %H:%M:%S %z"))
                            .as_bytes(),
                    );
                }
            }
            if want_header {
                let header = split_header(&msg.raw);
                resp.extend_from_slice(
                    format!(" BODY[HEADER] {{{}}}\r\n", header.len()).as_bytes(),
                );
                resp.extend_from_slice(header);
            } else if want_body {
                let count = partial.unwrap_or(msg.raw.len()).min(msg.raw.len());
                if partial.is_some() {
                    resp.extend_from_slice(format!(" BODY[]<0> {{{count}}}\r\n").as_bytes());
                } else {
                    resp.extend_from_slice(format!(" BODY[] {{{count}}}\r\n").as_bytes());
                }
                resp.extend_from_slice(&msg.raw[..count]);
            }
            resp.push(b')');
            lines.push(resp);
        }
        return (lines, "OK FETCH completed".into(), false);
    }
    if upper.starts_with("UID STORE ") || upper.starts_with("STORE ") {
        let by_uid = upper.starts_with("UID STORE ");
        let rest = if by_uid {
            &command[10..]
        } else {
            &command[6..]
        };
        let (set_str, action) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder_mut(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let max_id = if by_uid {
            folder.messages.iter().map(|m| m.uid).max().unwrap_or(0)
        } else {
            folder.messages.len() as u32
        };
        if folder.reject_keywords && action.contains('$') {
            return (vec![], "NO keywords disabled".into(), false);
        }
        let action_trim = action.trim();
        let mode = if action_trim.starts_with('+') {
            '+'
        } else if action_trim.starts_with('-') {
            '-'
        } else {
            '='
        };
        let flags: Vec<String> = action_trim
            .split_once('(')
            .and_then(|(_, r)| r.rsplit_once(')'))
            .map(|(inner, _)| inner.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        for (idx, msg) in folder.messages.iter_mut().enumerate() {
            let key = if by_uid { msg.uid } else { (idx + 1) as u32 };
            if !in_id_set(key, set_str, max_id) {
                continue;
            }
            match mode {
                '+' => {
                    for f in &flags {
                        if !msg.flags.iter().any(|x| x.eq_ignore_ascii_case(f)) {
                            msg.flags.push(f.clone());
                        }
                    }
                }
                '-' => {
                    msg.flags
                        .retain(|x| !flags.iter().any(|f| x.eq_ignore_ascii_case(f)));
                }
                _ => {
                    msg.flags = flags.clone();
                }
            }
        }
        return (vec![], "OK STORE completed".into(), false);
    }
    if upper.starts_with("UID EXPUNGE ") || upper == "EXPUNGE" {
        let uid_filter = upper
            .starts_with("UID EXPUNGE ")
            .then(|| command[12..].trim().to_string());
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder_mut(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let max_uid = folder.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        let mut lines = Vec::new();
        let mut kept = Vec::new();
        let mut seq = 1u32;
        for msg in folder.messages.drain(..) {
            let deleted = msg
                .flags
                .iter()
                .any(|f| f.eq_ignore_ascii_case("\\Deleted"));
            let in_scope = uid_filter
                .as_deref()
                .is_none_or(|set| in_id_set(msg.uid, set, max_uid));
            if deleted && in_scope {
                lines.push(format!("* {seq} EXPUNGE").into_bytes());
            } else {
                kept.push(msg);
                seq += 1;
            }
        }
        folder.messages = kept;
        return (lines, "OK EXPUNGE completed".into(), false);
    }
    if upper.starts_with("UID COPY ") || upper.starts_with("UID MOVE ") {
        let is_move = upper.starts_with("UID MOVE ");
        let rest = command[9..].trim();
        let (set_str, target_raw) = rest.split_once(' ').unwrap_or((rest, ""));
        let (target_name, _) = parse_imap_atom_or_quoted(target_raw.trim());
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        if state.folder(&target_name).is_none() {
            return (vec![], format!("NO no such mailbox {target_name}"), false);
        }
        let copied: Vec<MockMessage> = {
            let Some(src) = state.folder_mut(sel) else {
                return (vec![], "NO no such mailbox".into(), false);
            };
            let max_uid = src.messages.iter().map(|m| m.uid).max().unwrap_or(0);
            let mut out = Vec::new();
            let mut remaining = Vec::new();
            for msg in src.messages.drain(..) {
                if in_id_set(msg.uid, set_str, max_uid) {
                    out.push(msg.clone());
                    if !is_move {
                        remaining.push(msg);
                    }
                } else {
                    remaining.push(msg);
                }
            }
            src.messages = remaining;
            out
        };
        if let Some(dst) = state.folder_mut(&target_name) {
            for mut m in copied {
                m.uid = dst.next_uid;
                dst.next_uid += 1;
                dst.messages.push(m);
            }
        }
        return (vec![], "OK done".into(), false);
    }

    (vec![], "OK done".into(), false)
}

fn escape_imap(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_imap_atom_or_quoted(input: &str) -> (String, &str) {
    let input = input.trim_start();
    if let Some(rest) = input.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                }
                '"' => return (out, &rest[i + 1..]),
                _ => out.push(c),
            }
        }
        (out, "")
    } else {
        match input.find(char::is_whitespace) {
            Some(i) => (input[..i].to_string(), &input[i..]),
            None => (input.to_string(), ""),
        }
    }
}

fn split_header(raw: &[u8]) -> &[u8] {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        &raw[..pos + 4]
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        &raw[..pos + 2]
    } else {
        raw
    }
}

fn in_id_set(id: u32, set: &str, max_id: u32) -> bool {
    for part in set.split(',') {
        let part = part.trim();
        if let Some((start, end)) = part.split_once(':') {
            let lo = parse_seq_num(start, max_id);
            let hi = parse_seq_num(end, max_id);
            let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
            if id >= lo && id <= hi {
                return true;
            }
        } else if parse_seq_num(part, max_id) == id {
            return true;
        }
    }
    false
}

fn parse_seq_num(s: &str, max_id: u32) -> u32 {
    if s == "*" {
        max_id
    } else {
        s.parse::<u32>().unwrap_or(0)
    }
}

enum SearchExpr {
    All,
    Flag(String, bool),
    From(String),
    To(String),
    Subject(String),
    Text(String),
    Body(String),
    Or(Box<SearchExpr>, Box<SearchExpr>),
    Not(Box<SearchExpr>),
    And(Vec<SearchExpr>),
}

fn tokenize_search(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        if rest.starts_with('(') {
            tokens.push("(".into());
            rest = rest[1..].trim_start();
        } else if rest.starts_with(')') {
            tokens.push(")".into());
            rest = rest[1..].trim_start();
        } else if rest.starts_with('"') {
            let (val, after) = parse_imap_atom_or_quoted(rest);
            tokens.push(val);
            rest = after.trim_start();
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '(' || c == ')')
                .unwrap_or(rest.len());
            tokens.push(rest[..end].to_string());
            rest = rest[end..].trim_start();
        }
    }
    tokens
}

fn parse_search_key(tokens: &[String], pos: &mut usize) -> Result<SearchExpr, String> {
    let tok = tokens
        .get(*pos)
        .ok_or_else(|| "unexpected end of search criteria".to_string())?;
    *pos += 1;
    if tok == "(" {
        let mut inner = Vec::new();
        while tokens.get(*pos).map(String::as_str) != Some(")") {
            if *pos >= tokens.len() {
                return Err("unclosed '('".into());
            }
            inner.push(parse_search_key(tokens, pos)?);
        }
        *pos += 1; // consume ')'
        return Ok(SearchExpr::And(inner));
    }
    match tok.to_ascii_uppercase().as_str() {
        "ALL" => Ok(SearchExpr::All),
        "UNSEEN" => Ok(SearchExpr::Flag("\\Seen".into(), false)),
        "SEEN" => Ok(SearchExpr::Flag("\\Seen".into(), true)),
        "FLAGGED" => Ok(SearchExpr::Flag("\\Flagged".into(), true)),
        "UNFLAGGED" => Ok(SearchExpr::Flag("\\Flagged".into(), false)),
        "DELETED" => Ok(SearchExpr::Flag("\\Deleted".into(), true)),
        "DRAFT" => Ok(SearchExpr::Flag("\\Draft".into(), true)),
        "FROM" => Ok(SearchExpr::From(next_search_arg(tokens, pos)?)),
        "TO" => Ok(SearchExpr::To(next_search_arg(tokens, pos)?)),
        "SUBJECT" => Ok(SearchExpr::Subject(next_search_arg(tokens, pos)?)),
        "TEXT" => Ok(SearchExpr::Text(next_search_arg(tokens, pos)?)),
        "BODY" => Ok(SearchExpr::Body(next_search_arg(tokens, pos)?)),
        "OR" => {
            let a = parse_search_key(tokens, pos)?;
            let b = parse_search_key(tokens, pos)?;
            Ok(SearchExpr::Or(Box::new(a), Box::new(b)))
        }
        "NOT" => Ok(SearchExpr::Not(Box::new(parse_search_key(tokens, pos)?))),
        other => Err(format!("unsupported search key {other}")),
    }
}

fn next_search_arg(tokens: &[String], pos: &mut usize) -> Result<String, String> {
    let arg = tokens
        .get(*pos)
        .ok_or_else(|| "missing search argument".to_string())?
        .clone();
    *pos += 1;
    Ok(arg)
}

fn eval_search_key(expr: &SearchExpr, msg: &MockMessage) -> bool {
    let parsed = message::parse(&msg.raw);
    let raw_lower = String::from_utf8_lossy(&msg.raw).to_lowercase();
    match expr {
        SearchExpr::All => true,
        SearchExpr::Flag(flag, want) => {
            msg.flags.iter().any(|f| f.eq_ignore_ascii_case(flag)) == *want
        }
        SearchExpr::From(q) => {
            let q = q.to_lowercase();
            parsed
                .from
                .iter()
                .any(|m| m.shown().to_lowercase().contains(&q))
        }
        SearchExpr::To(q) => {
            let q = q.to_lowercase();
            parsed
                .to
                .iter()
                .any(|m| m.shown().to_lowercase().contains(&q))
        }
        SearchExpr::Subject(q) => parsed.subject.to_lowercase().contains(&q.to_lowercase()),
        SearchExpr::Body(q) => parsed.text.to_lowercase().contains(&q.to_lowercase()),
        SearchExpr::Text(q) => {
            let q = q.to_lowercase();
            parsed.subject.to_lowercase().contains(&q)
                || parsed.text.to_lowercase().contains(&q)
                || parsed
                    .from
                    .iter()
                    .any(|m| m.shown().to_lowercase().contains(&q))
                || parsed
                    .to
                    .iter()
                    .any(|m| m.shown().to_lowercase().contains(&q))
                || raw_lower.contains(&q)
        }
        SearchExpr::Or(a, b) => eval_search_key(a, msg) || eval_search_key(b, msg),
        SearchExpr::Not(a) => !eval_search_key(a, msg),
        SearchExpr::And(list) => list.iter().all(|e| eval_search_key(e, msg)),
    }
}

/// A joinable SMTP fixture. Dropping it closes sockets and joins all server threads.
pub struct FakeSmtpServer {
    server: Server,
    log: Arc<Mutex<Vec<String>>>,
    runtime: ServerRuntime,
}

impl FakeSmtpServer {
    pub fn server(&self) -> Server {
        self.server.clone()
    }

    pub fn log(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.log)
    }

    pub fn stop(mut self) {
        self.runtime.stop();
    }
}

/// A scripted SMTP server on loopback offering `auth` (e.g. `PLAIN LOGIN`); logs what it is sent.
pub fn fake_smtp_server(auth: &'static str, accept: bool) -> FakeSmtpServer {
    fake_smtp_server_with_data_ack(auth, accept, true)
}

/// A [`fake_smtp_server`] that can accept DATA and close before acknowledging the message.
pub fn fake_smtp_server_with_data_ack(
    auth: &'static str,
    accept: bool,
    acknowledge_data: bool,
) -> FakeSmtpServer {
    let behavior = if acknowledge_data {
        SmtpBehavior::Accept
    } else {
        SmtpBehavior::DropAfterData
    };
    scripted_smtp(auth, accept, behavior)
}

#[derive(Clone, Copy)]
pub(crate) enum SmtpBehavior {
    Accept,
    #[cfg(test)]
    DropOnRecipient,
    DropAfterData,
}

pub(crate) fn scripted_smtp(
    auth: &'static str,
    accept: bool,
    behavior: SmtpBehavior,
) -> FakeSmtpServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let runtime = ServerRuntime::spawn(listener, move |stream, cancellation| {
        serve_fake_smtp_connection(stream, &seen, auth, accept, behavior, &cancellation);
    });
    FakeSmtpServer {
        server: Server::new("127.0.0.1", port, Security::Plain),
        log,
        runtime,
    }
}

/// Legacy compatibility helper that intentionally detaches and leaks its fixture runtime.
/// New and deterministic tests must retain [`FakeSmtpServer`].
pub fn fake_smtp(auth: &'static str, accept: bool) -> (Server, Arc<Mutex<Vec<String>>>) {
    let fixture = fake_smtp_server(auth, accept);
    let result = (fixture.server(), fixture.log());
    std::mem::forget(fixture);
    result
}

/// Legacy compatibility helper that intentionally detaches and leaks its fixture runtime.
/// New and deterministic tests must retain [`FakeSmtpServer`].
pub fn fake_smtp_with_data_ack(
    auth: &'static str,
    accept: bool,
    acknowledge_data: bool,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    let fixture = fake_smtp_server_with_data_ack(auth, accept, acknowledge_data);
    let result = (fixture.server(), fixture.log());
    std::mem::forget(fixture);
    result
}

fn serve_fake_smtp_connection(
    s: std::net::TcpStream,
    seen: &Mutex<Vec<String>>,
    auth: &str,
    accept: bool,
    behavior: SmtpBehavior,
    cancellation: &TestCancellation,
) {
    let Ok(mut w) = s.try_clone() else { return };
    let mut r = BufReader::new(s);
    let mut say = |text: &str| w.write_all(format!("{text}\r\n").as_bytes()).is_ok();
    if !say("220 fake ESMTP") {
        return;
    }
    let mut in_data = false;
    let mut login_step = 0;
    while !cancellation.is_cancelled() {
        let mut line = String::new();
        if read_line_cancellable(&mut r, &mut line, cancellation).is_none() {
            return;
        }
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        seen.lock().unwrap().push(line.clone());
        if in_data {
            if line == "." {
                if matches!(behavior, SmtpBehavior::DropAfterData) {
                    return;
                }
                in_data = false;
                if !say("250 queued") {
                    return;
                }
            }
            continue;
        }
        if login_step > 0 {
            login_step += 1;
            if !say(if login_step == 2 {
                "334 UGFzc3dvcmQ6"
            } else {
                "235 ok"
            }) {
                return;
            }
            if login_step == 3 {
                login_step = 0;
            }
            continue;
        }
        let upper = line.to_ascii_uppercase();
        #[cfg(test)]
        if upper.starts_with("RCPT TO:") && matches!(behavior, SmtpBehavior::DropOnRecipient) {
            return;
        }
        if upper.starts_with("EHLO") {
            if !say("250-fake") || !say("250-SIZE 1000000") || !say(&format!("250 AUTH {auth}")) {
                return;
            }
        } else if upper.starts_with("AUTH LOGIN") {
            login_step = 1;
            if !say("334 VXNlcm5hbWU6") {
                return;
            }
        } else if upper.starts_with("AUTH") {
            if !say(if accept {
                "235 ok"
            } else {
                "535 5.7.8 bad credentials"
            }) {
                return;
            }
        } else if upper.starts_with("DATA") {
            in_data = true;
            if !say("354 go") {
                return;
            }
        } else if upper.starts_with("QUIT") {
            let _ = say("221 bye");
            return;
        } else if !say("250 ok") {
            return;
        }
    }
}

/// A token endpoint on loopback that answers every request with `body` (JSON); its URL.
pub fn fake_token_server(body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { return };
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut sent = vec![0; length];
            let _ = reader.read_exact(&mut sent);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands out scripted chunks and poll errors, so a split lands exactly where a test wants it.
    struct ScriptedReader(std::collections::VecDeque<Result<&'static [u8], std::io::ErrorKind>>);

    impl Read for ScriptedReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(Err(kind)) => Err(kind.into()),
                Some(Ok(chunk)) => {
                    assert!(
                        chunk.len() <= out.len(),
                        "scripted chunk larger than the buffer"
                    );
                    out[..chunk.len()].copy_from_slice(chunk);
                    Ok(chunk.len())
                }
            }
        }
    }

    fn scripted(steps: Vec<Result<&'static [u8], std::io::ErrorKind>>) -> impl BufRead {
        std::io::BufReader::new(ScriptedReader(steps.into()))
    }

    fn live_cancellation() -> TestCancellation {
        TestCancellation {
            stop: Arc::new(AtomicBool::new(false)),
            read_poll_observed: TestBarrier::default(),
        }
    }

    #[test]
    fn a_poll_inside_a_multibyte_character_keeps_the_whole_line() {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        for poll in [TimedOut, WouldBlock] {
            let mut reader = scripted(vec![
                Ok(b"A1 SELECT caf\xC3"),
                Err(poll),
                Ok(b"\xA9\r\n"),
                Ok(b"A2 NOOP\r\n"),
            ]);
            let cancellation = live_cancellation();
            let mut line = String::new();
            assert_eq!(
                read_line_cancellable(&mut reader, &mut line, &cancellation),
                Some(())
            );
            assert_eq!(line, "A1 SELECT caf\u{e9}\r\n", "{poll:?}");
            line.clear();
            assert_eq!(
                read_line_cancellable(&mut reader, &mut line, &cancellation),
                Some(())
            );
            assert_eq!(line, "A2 NOOP\r\n");
        }
    }

    #[test]
    fn a_poll_inside_an_ascii_line_keeps_its_prefix_and_cancellation_still_stops() {
        let mut reader = scripted(vec![
            Ok(b"A1 NO"),
            Err(std::io::ErrorKind::WouldBlock),
            Ok(b"OP\r\n"),
        ]);
        let cancellation = live_cancellation();
        let mut line = String::new();
        assert_eq!(
            read_line_cancellable(&mut reader, &mut line, &cancellation),
            Some(())
        );
        assert_eq!(line, "A1 NOOP\r\n");

        let mut reader = scripted(vec![Ok(b"partial"), Err(std::io::ErrorKind::TimedOut)]);
        let cancelled = live_cancellation();
        cancelled.stop.store(true, Ordering::SeqCst);
        let mut line = String::new();
        assert_eq!(
            read_line_cancellable(&mut reader, &mut line, &cancelled),
            None
        );
        assert!(line.is_empty(), "an unfinished line is never handed on");
    }

    #[test]
    fn a_final_line_at_end_of_input_is_delivered_with_or_without_a_poll() {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        let read = |steps| {
            let mut reader = scripted(steps);
            let mut line = String::new();
            let got = read_line_cancellable(&mut reader, &mut line, &live_cancellation());
            (got, line)
        };
        let plain = read(vec![Ok(b"A1 NOOP")]);
        assert_eq!(plain, (Some(()), "A1 NOOP".to_string()));
        for poll in [TimedOut, WouldBlock] {
            assert_eq!(read(vec![Ok(b"A1 NOOP"), Err(poll)]), plain, "{poll:?}");
            // An unfinished or invalid character at the end is never handed on.
            assert_eq!(read(vec![Ok(b"caf\xC3"), Err(poll)]), (None, String::new()));
        }
        assert_eq!(read(vec![]), (None, String::new()));
        assert_eq!(read(vec![Ok(b"\xFF\r\n")]), (None, String::new()));
    }

    #[test]
    fn a_poll_after_partial_literal_bytes_keeps_the_offset() {
        let mut reader = scripted(vec![
            Ok(b"he"),
            Err(std::io::ErrorKind::TimedOut),
            Ok(b"llo"),
        ]);
        let cancellation = live_cancellation();
        let mut literal = [0u8; 5];
        assert_eq!(
            read_exact_cancellable(&mut reader, &mut literal, &cancellation),
            Some(())
        );
        assert_eq!(&literal, b"hello");
    }

    #[test]
    fn barrier_and_clock_are_deterministic() {
        let barrier = TestBarrier::default();
        let waiter = barrier.clone();
        let joined = thread::spawn(move || waiter.wait(Duration::from_secs(1)));
        barrier.release();
        assert!(joined.join().unwrap());

        let clock = ManualClock::default();
        assert_eq!(clock.now(), Duration::ZERO);
        assert_eq!(
            clock.advance(Duration::from_millis(125)),
            Duration::from_millis(125)
        );
        assert_eq!(clock.now(), Duration::from_millis(125));
        assert_eq!(
            clock.advance(Duration::MAX),
            Duration::from_millis(u64::MAX)
        );
        assert_eq!(clock.now(), Duration::from_millis(u64::MAX));
        assert_eq!(clock.advance(Duration::from_millis(1)), clock.now());
        assert_eq!(clock.now(), Duration::from_millis(u64::MAX));
    }

    #[test]
    fn fixture_shapes_cover_paging_resets_sparse_uids_and_attachments() {
        let large = more_than_200_messages();
        assert_eq!(large.folder("INBOX").unwrap().messages.len(), 251);

        let sparse = sparse_uids();
        assert_eq!(
            sparse
                .folder("INBOX")
                .unwrap()
                .messages
                .iter()
                .map(|message| message.uid)
                .collect::<Vec<_>>(),
            vec![1, 7, 42, 1_000]
        );

        let (before, after) = uidvalidity_reset();
        assert_ne!(
            before.folder("INBOX").unwrap().uid_validity,
            after.folder("INBOX").unwrap().uid_validity
        );
        assert_eq!(after.folder("INBOX").unwrap().messages[0].uid, 1);

        let parsed = message::parse(&message_with_attachments());
        assert_eq!(parsed.attachments.len(), 2);
        assert!(parsed.text.contains("Fixture"));
    }

    #[test]
    fn legacy_vault_fixture_is_encrypted_and_readable() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_path_buf();
        drop(legacy_vault(&path, LEGACY_V1_PASSPHRASE).unwrap());
        let disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(disk, LEGACY_V1_VAULT);
        let envelope: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(envelope["version"], 1);
        assert_eq!(envelope["kdfParams"]["memLimit"], 8192);
        assert_eq!(envelope["kdfParams"]["opsLimit"], 1);
        assert!(!disk.contains("legacy@example.test"));

        let opened = crate::Vault::open(&path, LEGACY_V1_PASSPHRASE).unwrap();
        assert_eq!(opened.accounts.len(), 1);
        let account = &opened.accounts[0];
        assert_eq!(account.address, "legacy@example.test");
        assert_eq!(account.display_name, "Legacy User");
        assert_eq!(account.login, "legacy-login@example.test");
        assert_eq!(account.imap.host, "imap.example.test");
        assert_eq!(account.imap.port, 993);
        assert!(matches!(account.imap.security, Security::Tls));
        assert_eq!(account.smtp.host, "smtp.example.test");
        assert_eq!(account.smtp.port, 465);
        assert!(matches!(account.smtp.security, Security::Tls));
        match &account.auth {
            crate::Auth::Password { password } => {
                assert_eq!(password.as_str(), "legacy fixture password")
            }
            other => panic!("unexpected legacy auth: {other:?}"),
        }
        drop(opened);
        file.close().unwrap();
    }

    fn assert_closed(stream: &mut TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buffered = [0; 256];
        loop {
            match stream.read(&mut buffered) {
                Ok(0) => return,
                Ok(_) => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::NotConnected
                            | std::io::ErrorKind::BrokenPipe
                    ) =>
                {
                    return
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    panic!("fixture socket remained open until the failure deadline: {error}")
                }
                result => panic!("unexpected fixture closure result: {result:?}"),
            }
        }
    }

    fn read_line(stream: &TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    }

    #[test]
    fn stop_serializes_admission_and_never_serves_a_late_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let entered = TestBarrier::default();
        let proceed = TestBarrier::default();
        let served = Arc::new(AtomicU64::new(0));
        let served_in_thread = Arc::clone(&served);
        let runtime = ServerRuntime::spawn_with_admission_hook(
            listener,
            move |_, _| {
                served_in_thread.fetch_add(1, Ordering::SeqCst);
            },
            Some((entered.clone(), proceed.clone())),
        );
        let stop_started = runtime.stop_started.clone();
        let mut client = TcpStream::connect(addr).unwrap();
        assert!(entered.wait(Duration::from_secs(5)));
        let stopper = thread::spawn(move || {
            let mut runtime = runtime;
            runtime.stop();
        });
        assert!(
            stop_started.wait(Duration::from_secs(5)),
            "the real first stop transition did not begin"
        );
        proceed.release();
        stopper.join().unwrap();
        assert_eq!(served.load(Ordering::SeqCst), 0);
        assert_closed(&mut client);
    }

    #[test]
    fn idle_connection_survives_a_cancellation_poll_and_is_served_afterward() {
        let server = fake_imap_server(|command| {
            assert_eq!(command, "NOOP");
            Vec::new()
        });
        let poll_observed = server.runtime.read_poll_observed.clone();
        let mut client = TcpStream::connect(("127.0.0.1", server.server.port)).unwrap();
        assert_eq!(read_line(&client), "* OK fake IMAP ready\r\n");
        assert!(
            poll_observed.wait(Duration::from_secs(5)),
            "idle connection never crossed the cancellation poll interval"
        );
        client.write_all(b"A1 NOOP\r\n").unwrap();
        assert_eq!(read_line(&client), "A1 OK done\r\n");
        server.stop();
    }

    #[test]
    fn partial_literal_survives_a_cancellation_poll() {
        let server = stateful_imap_server(MockImapState::default());
        let poll_observed = server.runtime.read_poll_observed.clone();
        let mut client = TcpStream::connect(("127.0.0.1", server.server.port)).unwrap();
        assert_eq!(read_line(&client), "* OK mock IMAP ready\r\n");
        client.write_all(b"A1 APPEND INBOX {5}\r\n").unwrap();
        assert_eq!(read_line(&client), "+ go ahead\r\n");
        poll_observed.reset();
        client.write_all(b"he").unwrap();
        assert!(
            poll_observed.wait(Duration::from_secs(5)),
            "partial literal never crossed the cancellation poll interval"
        );
        client.write_all(b"llo\r\n").unwrap();
        assert_eq!(
            read_line(&client),
            "A1 OK [APPENDUID 1 1] APPEND completed\r\n"
        );
        assert_eq!(
            server
                .state
                .lock()
                .unwrap()
                .folder("INBOX")
                .unwrap()
                .messages[0]
                .raw,
            b"hello"
        );
        server.stop();
    }

    #[test]
    fn server_stop_closes_idle_partial_stateful_smtp_and_multiple_connections() {
        let imap = fake_imap_server(|_| Vec::new());
        let mut idle = TcpStream::connect(("127.0.0.1", imap.server.port)).unwrap();
        let mut partial = TcpStream::connect(("127.0.0.1", imap.server.port)).unwrap();
        assert_eq!(read_line(&idle), "* OK fake IMAP ready\r\n");
        assert_eq!(read_line(&partial), "* OK fake IMAP ready\r\n");
        partial
            .write_all(b"A1 APPEND INBOX {100}\r\nshort")
            .unwrap();
        imap.stop();
        assert_closed(&mut idle);
        assert_closed(&mut partial);

        let stateful = stateful_imap_server(MockImapState::default());
        let mut selected = TcpStream::connect(("127.0.0.1", stateful.server.port)).unwrap();
        assert_eq!(read_line(&selected), "* OK mock IMAP ready\r\n");
        selected.write_all(b"A1 SELECT INBOX\r\n").unwrap();
        let mut reader = BufReader::new(selected.try_clone().unwrap());
        let mut response = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !response.contains("A1 OK") {
            assert!(
                std::time::Instant::now() < deadline,
                "stateful SELECT did not complete before the failure deadline: {response:?}"
            );
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => panic!("stateful fixture closed before SELECT completed: {response:?}"),
                Ok(_) => response.push_str(&line),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => panic!("stateful SELECT failed: {error}"),
            }
        }
        stateful.stop();
        assert_closed(&mut selected);

        let smtp = fake_smtp_server("PLAIN", true);
        let mut smtp_client = TcpStream::connect(("127.0.0.1", smtp.server.port)).unwrap();
        assert_eq!(read_line(&smtp_client), "220 fake ESMTP\r\n");
        smtp_client.write_all(b"DATA\r\n").unwrap();
        assert_eq!(read_line(&smtp_client), "354 go\r\n");
        smtp_client
            .write_all(b"Subject: active\r\n\r\npartial")
            .unwrap();
        smtp.stop();
        assert_closed(&mut smtp_client);
    }

    fn panic_text(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
        payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
    }

    #[test]
    fn worker_panic_cancels_and_joins_a_pending_peer_before_propagating() {
        let pending_entered = TestBarrier::default();
        let pending_exited = TestBarrier::default();
        let entered_in_callback = pending_entered.clone();
        let exited_in_callback = pending_exited.clone();
        let server = fake_imap_server_cancellable(move |command, cancellation| match command {
            "WAIT" => {
                entered_in_callback.release();
                while !cancellation.is_cancelled() {
                    thread::park_timeout(Duration::from_millis(10));
                }
                exited_in_callback.release();
                Vec::new()
            }
            "PANIC" => panic!("fixture callback panic"),
            other => panic!("unexpected fixture command: {other}"),
        });
        let mut pending = TcpStream::connect(("127.0.0.1", server.server.port)).unwrap();
        assert_eq!(read_line(&pending), "* OK fake IMAP ready\r\n");
        pending.write_all(b"A1 WAIT\r\n").unwrap();
        assert!(pending_entered.wait(Duration::from_secs(5)));

        let mut panicking = TcpStream::connect(("127.0.0.1", server.server.port)).unwrap();
        assert_eq!(read_line(&panicking), "* OK fake IMAP ready\r\n");
        panicking.write_all(b"A2 PANIC\r\n").unwrap();
        assert!(
            pending_exited.wait(Duration::from_secs(5)),
            "worker panic did not cancel and join its pending peer"
        );
        let result = panic::catch_unwind(AssertUnwindSafe(|| server.stop()));
        let payload = result.expect_err("connection panic must reach the owning test");
        assert_eq!(panic_text(&*payload), Some("fixture callback panic"));
    }

    #[test]
    fn pending_callback_observes_cancellation_and_drop_during_unwind_is_bounded() {
        // Fixture contract: callbacks that can block on test-controlled work must cooperatively
        // observe TestCancellation. The runtime can close socket I/O, but cannot preempt arbitrary
        // callback code.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let (panic_tx, panic_rx) = std::sync::mpsc::channel::<()>();
        let (complete_tx, complete_rx) = std::sync::mpsc::channel();
        let supervisor = thread::spawn(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                let entered = TestBarrier::default();
                let callback_entered = entered.clone();
                let server = fake_imap_server_cancellable(move |_, cancellation| {
                    callback_entered.release();
                    while !cancellation.is_cancelled() {
                        thread::park_timeout(Duration::from_millis(10));
                    }
                    Vec::new()
                });
                let setup = (|| -> Result<TcpStream, String> {
                    let mut client = TcpStream::connect(("127.0.0.1", server.server.port))
                        .map_err(|error| format!("failed to connect to unwind fixture: {error}"))?;
                    let greeting = read_line(&client);
                    if greeting != "* OK fake IMAP ready\r\n" {
                        return Err(format!("unexpected unwind fixture greeting: {greeting:?}"));
                    }
                    client
                        .write_all(b"A1 NOOP\r\n")
                        .map_err(|error| format!("failed to start pending callback: {error}"))?;
                    if !entered.wait(Duration::from_secs(5)) {
                        return Err("pending callback did not become ready".into());
                    }
                    Ok(client)
                })();
                let client = match setup {
                    Ok(client) => {
                        ready_tx.send(Ok(())).unwrap();
                        client
                    }
                    Err(error) => {
                        ready_tx.send(Err(error)).unwrap();
                        return;
                    }
                };
                panic_rx.recv().expect("unwind trigger remains connected");
                let _keep_client_alive = client;
                panic!("intentional fixture unwind");
            }));
            complete_tx.send(result).unwrap();
        });

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => panic!("unwind fixture setup failed: {error}"),
            Err(error) => panic!("unwind fixture readiness failed: {error}"),
        }
        panic_tx.send(()).unwrap();
        let result = complete_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fixture teardown did not complete before the independent deadline");
        let payload = result.expect_err("the intended unwind panic was swallowed");
        assert_eq!(panic_text(&*payload), Some("intentional fixture unwind"));
        supervisor.join().unwrap();
    }
}
