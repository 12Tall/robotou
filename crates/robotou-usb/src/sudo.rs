#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use crate::{
    Clock, Endpoint, HelperProcess, HelperRole, HelperSpawner, OpId, UsbError, UsbErrorKind,
    HELPER_PROTOCOL, MAX_CONTROL_FRAME, MAX_DATA_FRAME, MAX_LEASES_PER_SESSION,
};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

pub const SUDO_PROMPT_MARKER: &[u8] = b"[robotou-usb-sudo-v1]";
pub const MAX_SUDO_SECRET: usize = 1024;
pub const CHALLENGE_LIFETIME: Duration = Duration::from_secs(120);
pub const STARTUP_LIFETIME: Duration = Duration::from_secs(10);
pub const MAX_SUDO_STDERR: usize = 16 * 1024;
const SETTLE_LIFETIME: Duration = Duration::from_secs(2);

#[cfg(test)]
static SETTLEMENT_POLL_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static SETTLEMENT_POLL_ENTERED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static SETTLEMENT_POLL_TARGET: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(test)]
mod allocation_oracle {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static TRACK: Cell<bool> = const { Cell::new(false) };
        static COUNT: Cell<usize> = const { Cell::new(0) };
    }

    pub struct CountingAllocator;

    // SAFETY: allocation and deallocation are delegated unchanged to the system allocator.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            TRACK.with(|track| {
                if track.get() {
                    COUNT.with(|count| count.set(count.get().saturating_add(1)));
                }
            });
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            unsafe { System.dealloc(pointer, layout) }
        }
    }

    pub fn count(function: impl FnOnce()) -> usize {
        COUNT.with(|count| count.set(0));
        TRACK.with(|track| track.set(true));
        function();
        TRACK.with(|track| track.set(false));
        COUNT.with(Cell::get)
    }
}

#[cfg(test)]
#[global_allocator]
static AUTH_TEST_ALLOCATOR: allocation_oracle::CountingAllocator =
    allocation_oracle::CountingAllocator;

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum CredentialScope {
    Local {
        effective_user: String,
    },
    Remote {
        profile: String,
        destination: String,
        host_user: String,
    },
}

impl CredentialScope {
    pub fn endpoint(&self) -> Endpoint {
        match self {
            Self::Local { .. } => Endpoint::Local,
            Self::Remote { destination, .. } => Endpoint::Remote {
                destination: destination.clone(),
            },
        }
    }
}

impl fmt::Debug for CredentialScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { effective_user } => f
                .debug_struct("Local")
                .field("effective_user", effective_user)
                .finish(),
            Self::Remote {
                profile,
                destination,
                host_user,
            } => f
                .debug_struct("Remote")
                .field("profile", profile)
                .field("destination", destination)
                .field("host_user", host_user)
                .finish(),
        }
    }
}

pub struct SudoSecret(Zeroizing<Vec<u8>>);

impl SudoSecret {
    pub fn new(mut bytes: Vec<u8>) -> Result<Self, UsbError> {
        if bytes.is_empty()
            || bytes.len() > MAX_SUDO_SECRET
            || bytes.iter().any(|byte| matches!(byte, 0 | b'\r' | b'\n'))
        {
            bytes.zeroize();
            return Err(UsbError::new(
                UsbErrorKind::SudoRejected,
                "sudo answer must be one line of at most 1024 bytes",
            ));
        }
        Ok(Self(Zeroizing::new(bytes)))
    }

    fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Clone for SudoSecret {
    fn clone(&self) -> Self {
        Self(Zeroizing::new(self.0.to_vec()))
    }
}

impl fmt::Debug for SudoSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SudoSecret(<redacted>)")
    }
}

#[derive(Clone)]
pub struct AttemptTicket {
    endpoint: Endpoint,
    op: OpId,
    generation: u64,
    broker_id: u64,
    ticket_counter: u64,
    expires_at: Duration,
    authority: Arc<AtomicU64>,
}

impl AttemptTicket {
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn op(&self) -> &OpId {
        &self.op
    }

    pub(crate) fn id(&self) -> u64 {
        self.ticket_counter
    }

    pub(crate) fn broker_id(&self) -> u64 {
        self.broker_id
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    fn live(&self) -> bool {
        self.authority.load(Ordering::Acquire) == self.generation
    }
}

impl fmt::Debug for AttemptTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttemptTicket")
            .field("endpoint", &self.endpoint)
            .field("op", &self.op)
            .field("generation", &self.generation)
            .field("broker_id", &self.broker_id)
            .field("ticket_counter", &self.ticket_counter)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl PartialEq for AttemptTicket {
    fn eq(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.op == other.op
            && self.generation == other.generation
            && self.broker_id == other.broker_id
            && self.ticket_counter == other.ticket_counter
            && self.expires_at == other.expires_at
    }
}
impl Eq for AttemptTicket {}

pub struct SudoAnswer {
    ticket: AttemptTicket,
    secret: SudoSecret,
}

impl SudoAnswer {
    pub fn ticket(&self) -> &AttemptTicket {
        &self.ticket
    }
}

impl fmt::Debug for SudoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SudoAnswer")
            .field("ticket", &self.ticket)
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SudoChallenge {
    pub id: u64,
    pub scope: CredentialScope,
    pub endpoint: Endpoint,
    pub op: OpId,
    pub expires_at: Duration,
    ticket: AttemptTicket,
}

impl SudoChallenge {
    pub fn ticket(&self) -> &AttemptTicket {
        &self.ticket
    }
}

impl fmt::Debug for SudoChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SudoChallenge")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("endpoint", &self.endpoint)
            .field("op", &self.op)
            .field("expires_at", &self.expires_at)
            .field("ticket", &self.ticket)
            .finish()
    }
}

#[allow(clippy::large_enum_variant)]
pub enum SudoAnswerSource {
    Fresh(SudoAnswer),
    Cached,
    None,
}

impl fmt::Debug for SudoAnswerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fresh(answer) => f.debug_tuple("Fresh").field(answer).finish(),
            Self::Cached => f.write_str("Cached"),
            Self::None => f.write_str("None"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SudoAttemptState {
    WaitingForPromptOrHello,
    PasswordSent,
    Granted,
    Closed,
    Cancelled,
    TimedOut,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SudoLaunchOutcome {
    Granted,
    SudoRequired,
    WrongPassword,
    Policy,
    RequireTty,
    MissingSudo,
    MalformedHello,
    Eof,
    Cancelled,
    ChallengeExpired,
    StartupTimedOut,
    UnknownDiagnostic,
    PromptRepeated,
    StderrOverflow,
    Io,
    Unsupported,
    TooManyUnsettled,
    Unsettled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementStatus {
    Settled,
    Failed(UsbErrorKind),
    Unsettled,
}

pub struct GrantedSudoSession {
    process: Option<Box<dyn HelperProcess>>,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for GrantedSudoSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrantedSudoSession")
            .field("process", &"<sudo-helper>")
            .field("stderr_drain", &"<owned>")
            .finish()
    }
}

impl GrantedSudoSession {
    pub fn process(&mut self) -> &mut dyn HelperProcess {
        self.process.as_deref_mut().expect("granted process exists")
    }

    pub fn close(mut self) -> Result<(), UsbError> {
        self.settle()
    }

    fn settle(&mut self) -> Result<(), UsbError> {
        let Some(mut process) = self.process.take() else {
            return Ok(());
        };
        let settlement = settle_process(&mut *process, None, None, &*self.clock);
        match settlement {
            SettlementStatus::Settled => Ok(()),
            SettlementStatus::Failed(kind) => {
                Err(UsbError::new(kind, "sudo helper settlement failed"))
            }
            SettlementStatus::Unsettled => Err(UsbError::new(
                UsbErrorKind::Unsettled,
                "sudo helper did not settle before the deadline",
            )),
        }
    }
}

impl Drop for GrantedSudoSession {
    fn drop(&mut self) {
        let _ = self.settle();
    }
}

pub struct SudoRunResult {
    pub outcome: SudoLaunchOutcome,
    pub settlement: SettlementStatus,
    pub session: Option<GrantedSudoSession>,
}

impl fmt::Debug for SudoRunResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SudoRunResult")
            .field("outcome", &self.outcome)
            .field("settlement", &self.settlement)
            .field("session", &self.session.as_ref().map(|_| "<granted>"))
            .finish()
    }
}

#[allow(dead_code)]
enum SudoEvent {
    Stdout(Zeroizing<Vec<u8>>),
    Stderr(Zeroizing<Vec<u8>>),
    Tick(Duration),
    Cancel,
    IoError,
}

impl fmt::Debug for SudoEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdout(_) => f.write_str("Stdout(<redacted>)"),
            Self::Stderr(_) => f.write_str("Stderr(<redacted>)"),
            Self::Tick(now) => f.debug_tuple("Tick").field(now).finish(),
            Self::Cancel => f.write_str("Cancel"),
            Self::IoError => f.write_str("IoError"),
        }
    }
}

enum AttemptAction {
    None,
    WritePassword,
    Finished(SudoLaunchOutcome),
}

impl fmt::Debug for AttemptAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::WritePassword => f.write_str("WritePassword(<internal>)"),
            Self::Finished(outcome) => f.debug_tuple("Finished").field(outcome).finish(),
        }
    }
}

struct SensitiveCapture {
    bytes: Zeroizing<Vec<u8>>,
    len: usize,
}

impl SensitiveCapture {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: Zeroizing::new(vec![0; capacity]),
            len: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<(), ()> {
        if chunk.len() > self.bytes.len().saturating_sub(self.len) {
            return Err(());
        }
        self.bytes[self.len..self.len + chunk.len()].copy_from_slice(chunk);
        self.len += chunk.len();
        Ok(())
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    fn clear(&mut self) {
        self.bytes.zeroize();
        self.len = 0;
    }
}

pub struct SudoAttempt {
    ticket: AttemptTicket,
    state: SudoAttemptState,
    secret: Option<SudoSecret>,
    stderr: SensitiveCapture,
    stdout: SensitiveCapture,
    marker_count: usize,
    wrote: bool,
    write_authorized: bool,
    deadline: Duration,
}

impl fmt::Debug for SudoAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SudoAttempt")
            .field("ticket", &self.ticket)
            .field("state", &self.state)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("stderr", &"<redacted>")
            .field("stdout", &"<redacted>")
            .field("marker_count", &self.marker_count)
            .field("wrote", &self.wrote)
            .field("write_authorized", &self.write_authorized)
            .field("deadline", &self.deadline)
            .finish()
    }
}

impl SudoAttempt {
    fn new(ticket: AttemptTicket, secret: Option<SudoSecret>, now: Duration) -> Self {
        Self {
            ticket,
            state: SudoAttemptState::WaitingForPromptOrHello,
            secret,
            stderr: SensitiveCapture::new(MAX_SUDO_STDERR),
            stdout: SensitiveCapture::new(MAX_CONTROL_FRAME + 5),
            marker_count: 0,
            wrote: false,
            write_authorized: false,
            deadline: now.saturating_add(STARTUP_LIFETIME),
        }
    }

    fn running(&self) -> bool {
        matches!(
            self.state,
            SudoAttemptState::WaitingForPromptOrHello | SudoAttemptState::PasswordSent
        )
    }

    pub fn state(&self) -> SudoAttemptState {
        self.state
    }

    fn reduce(&mut self, event: SudoEvent) -> AttemptAction {
        if !self.running() {
            return AttemptAction::None;
        }
        if !self.ticket.live() {
            return self.finish(SudoLaunchOutcome::Cancelled);
        }
        match event {
            SudoEvent::Cancel => self.finish(SudoLaunchOutcome::Cancelled),
            SudoEvent::IoError => self.finish(SudoLaunchOutcome::Io),
            SudoEvent::Tick(now) if now >= self.deadline => {
                self.finish(SudoLaunchOutcome::StartupTimedOut)
            }
            SudoEvent::Tick(_) => AttemptAction::None,
            SudoEvent::Stdout(bytes) => {
                if self.stdout.push(&bytes).is_err() {
                    return self.finish(SudoLaunchOutcome::MalformedHello);
                }
                match decode_auth_hello(self.stdout.as_slice()) {
                    AuthDecode::Partial => AttemptAction::None,
                    AuthDecode::Invalid(error) => {
                        let _ = error;
                        self.finish(SudoLaunchOutcome::MalformedHello)
                    }
                    AuthDecode::Hello => {
                        self.state = SudoAttemptState::Granted;
                        if !self.wrote {
                            self.secret.take();
                        }
                        self.clear_capture();
                        AttemptAction::Finished(SudoLaunchOutcome::Granted)
                    }
                }
            }
            SudoEvent::Stderr(bytes) => {
                if self.stderr.push(&bytes).is_err() {
                    return self.finish(SudoLaunchOutcome::StderrOverflow);
                }
                match classify_sudo_diagnostic(self.stderr.as_slice()) {
                    SudoDiagnostic::AuthenticationRejected => {
                        return self.finish(SudoLaunchOutcome::WrongPassword)
                    }
                    SudoDiagnostic::RequireTty => {
                        return self.finish(SudoLaunchOutcome::RequireTty)
                    }
                    SudoDiagnostic::Policy => return self.finish(SudoLaunchOutcome::Policy),
                    SudoDiagnostic::Missing => return self.finish(SudoLaunchOutcome::MissingSudo),
                    SudoDiagnostic::PasswordRequired | SudoDiagnostic::Unknown => {}
                }
                let count = count_marker(self.stderr.as_slice());
                if count > self.marker_count {
                    self.marker_count = count;
                    if count >= 2 || self.wrote || self.write_authorized {
                        return self.finish(SudoLaunchOutcome::PromptRepeated);
                    }
                    if self.secret.is_some() {
                        self.write_authorized = true;
                        return AttemptAction::WritePassword;
                    }
                }
                AttemptAction::None
            }
        }
    }

    fn password_line(&mut self) -> Result<Zeroizing<Vec<u8>>, UsbError> {
        if !self.write_authorized
            || self.wrote
            || self.state != SudoAttemptState::WaitingForPromptOrHello
        {
            return Err(UsbError::new(
                UsbErrorKind::InvalidTransition,
                "sudo password write authorization was already consumed",
            ));
        }
        self.write_authorized = false;
        let secret = self.secret.as_ref().ok_or_else(|| {
            UsbError::new(
                UsbErrorKind::InvalidTransition,
                "sudo attempt has no answer",
            )
        })?;
        let mut line = Zeroizing::new(Vec::with_capacity(secret.bytes().len() + 1));
        line.extend_from_slice(secret.bytes());
        line.push(b'\n');
        Ok(line)
    }

    fn password_written(&mut self, clock: &dyn Clock) {
        self.wrote = true;
        self.state = SudoAttemptState::PasswordSent;
        self.deadline = clock.now().saturating_add(STARTUP_LIFETIME);
    }

    fn revoke_write_authority(&mut self) {
        self.secret.take();
        self.write_authorized = false;
    }

    fn finish(&mut self, outcome: SudoLaunchOutcome) -> AttemptAction {
        self.state = match outcome {
            SudoLaunchOutcome::Cancelled => SudoAttemptState::Cancelled,
            SudoLaunchOutcome::StartupTimedOut | SudoLaunchOutcome::ChallengeExpired => {
                SudoAttemptState::TimedOut
            }
            _ => SudoAttemptState::Failed,
        };
        self.revoke_write_authority();
        AttemptAction::Finished(outcome)
    }

    fn clear_capture(&mut self) {
        self.stderr.clear();
        self.stdout.clear();
    }
}

impl Drop for SudoAttempt {
    fn drop(&mut self) {
        self.secret.take();
        self.clear_capture();
    }
}

#[derive(Clone)]
pub struct AttemptCanceller {
    #[cfg(target_os = "linux")]
    writer: Arc<Mutex<std::os::unix::net::UnixStream>>,
}

impl AttemptCanceller {
    pub fn cancel(&self) -> Result<(), UsbError> {
        #[cfg(target_os = "linux")]
        {
            use std::io::Write as _;
            let mut writer = self
                .writer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                match writer.write(&[1]) {
                    Ok(_) => return Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                    Err(error) => {
                        return Err(UsbError::new(
                            UsbErrorKind::Command,
                            format!("cannot cancel sudo attempt: {error}"),
                        ))
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        Err(UsbError::unsupported())
    }
}

pub struct SudoBroker<C: Clock + 'static> {
    clock: Arc<C>,
    next_id: u64,
    broker_id: u64,
    generation: u64,
    authority: Arc<AtomicU64>,
    active: HashMap<u64, SudoChallenge>,
    cached: HashMap<CredentialScope, SudoSecret>,
    endpoint: Option<CredentialScope>,
    #[cfg(target_os = "linux")]
    cancel_reader: std::os::unix::net::UnixStream,
    #[cfg(target_os = "linux")]
    cancel_writer: Arc<Mutex<std::os::unix::net::UnixStream>>,
}

impl<C: Clock + 'static> fmt::Debug for SudoBroker<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SudoBroker")
            .field("next_id", &self.next_id)
            .field("generation", &self.generation)
            .field("active", &self.active)
            .field("cached_scopes", &self.cached.keys().collect::<Vec<_>>())
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

impl Default for SudoBroker<crate::RealClock> {
    fn default() -> Self {
        Self::new(crate::RealClock::default())
    }
}

impl<C: Clock + 'static> SudoBroker<C> {
    pub fn new(clock: C) -> Self {
        static NEXT_BROKER_ID: AtomicU64 = AtomicU64::new(1);
        #[cfg(target_os = "linux")]
        let (cancel_reader, cancel_writer) = {
            let (reader, writer) = std::os::unix::net::UnixStream::pair()
                .expect("create sudo cancellation socket pair");
            reader
                .set_nonblocking(true)
                .expect("nonblocking cancellation reader");
            writer
                .set_nonblocking(true)
                .expect("nonblocking cancellation writer");
            (reader, Arc::new(Mutex::new(writer)))
        };
        Self {
            clock: Arc::new(clock),
            next_id: 1,
            broker_id: NEXT_BROKER_ID.fetch_add(1, Ordering::Relaxed),
            generation: 1,
            authority: Arc::new(AtomicU64::new(1)),
            active: HashMap::new(),
            cached: HashMap::new(),
            endpoint: None,
            #[cfg(target_os = "linux")]
            cancel_reader,
            #[cfg(target_os = "linux")]
            cancel_writer,
        }
    }

    pub fn canceller(&self) -> AttemptCanceller {
        AttemptCanceller {
            #[cfg(target_os = "linux")]
            writer: self.cancel_writer.clone(),
        }
    }

    pub fn challenge(&mut self, scope: CredentialScope, op: OpId) -> SudoChallenge {
        if self
            .endpoint
            .as_ref()
            .is_some_and(|active| active != &scope)
        {
            self.invalidate();
        }
        self.endpoint = Some(scope.clone());
        let endpoint = scope.endpoint();
        let expires_at = self.clock.now().saturating_add(CHALLENGE_LIFETIME);
        let ticket = AttemptTicket {
            endpoint: endpoint.clone(),
            op: op.clone(),
            generation: self.generation,
            broker_id: self.broker_id,
            ticket_counter: self.next_id,
            expires_at,
            authority: self.authority.clone(),
        };
        let challenge = SudoChallenge {
            id: self.next_id,
            scope,
            endpoint,
            op,
            expires_at,
            ticket,
        };
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("sudo ticket counter exhausted");
        self.active.insert(challenge.id, challenge.clone());
        challenge
    }

    pub fn answer(
        &mut self,
        challenge: &SudoChallenge,
        op: &OpId,
        scope: &CredentialScope,
        bytes: Vec<u8>,
    ) -> Result<Option<SudoAnswer>, UsbError> {
        let mut secret = SudoSecret::new(bytes)?;
        let valid = self.active.remove(&challenge.id).is_some_and(|active| {
            active == *challenge
                && &active.op == op
                && &active.scope == scope
                && self.valid_ticket(&active.ticket)
                && self.clock.now() < active.expires_at
        });
        if !valid {
            secret.0.zeroize();
            return Ok(None);
        }
        Ok(Some(SudoAnswer {
            ticket: challenge.ticket.clone(),
            secret,
        }))
    }

    pub fn run_attempt(
        &mut self,
        ticket: &AttemptTicket,
        answer_source: SudoAnswerSource,
        spawner: &dyn HelperSpawner,
    ) -> SudoRunResult {
        if !self.valid_ticket(ticket) {
            return run_result(SudoLaunchOutcome::Cancelled);
        }
        if self.clock.now() >= ticket.expires_at {
            return run_result(SudoLaunchOutcome::ChallengeExpired);
        }
        let scope = match self.endpoint.as_ref() {
            Some(scope) if scope.endpoint() == ticket.endpoint => scope.clone(),
            _ => return run_result(SudoLaunchOutcome::Cancelled),
        };
        let (secret, fresh) = match answer_source {
            SudoAnswerSource::Fresh(answer) if answer.ticket == *ticket => {
                (Some(answer.secret), true)
            }
            SudoAnswerSource::Fresh(_) => return run_result(SudoLaunchOutcome::Cancelled),
            SudoAnswerSource::Cached => match self.cached.get(&scope) {
                Some(secret) => (Some(secret.clone()), false),
                None => return run_result(SudoLaunchOutcome::SudoRequired),
            },
            SudoAnswerSource::None => (None, false),
        };
        let mut attempt = SudoAttempt::new(ticket.clone(), secret, self.clock.now());
        let mut process = match spawner.spawn(ticket, HelperRole::Export) {
            Ok(process) => process,
            Err(error) => {
                let outcome = match error.kind {
                    UsbErrorKind::Unsupported => SudoLaunchOutcome::Unsupported,
                    UsbErrorKind::TooManyUnsettled => SudoLaunchOutcome::TooManyUnsettled,
                    _ => SudoLaunchOutcome::Io,
                };
                return SudoRunResult {
                    outcome,
                    settlement: if error.kind == UsbErrorKind::Unsettled {
                        SettlementStatus::Unsettled
                    } else {
                        SettlementStatus::Settled
                    },
                    session: None,
                };
            }
        };
        if !process.binding().matches(ticket) {
            let settlement = settle_process(&mut *process, None, None, &*self.clock);
            return SudoRunResult {
                outcome: SudoLaunchOutcome::Cancelled,
                settlement,
                session: None,
            };
        }
        #[cfg(target_os = "linux")]
        let result = {
            let clock: Arc<dyn Clock> = self.clock.clone();
            let cancel_reader = &self.cancel_reader;
            let cached = &mut self.cached;
            let generation = &mut self.generation;
            let authority = &self.authority;
            let active = &mut self.active;
            let endpoint = &mut self.endpoint;
            let mut revoke = || {
                cached.remove(&scope);
                *generation = generation.saturating_add(1);
                authority.store(*generation, Ordering::Release);
                active.clear();
                cached.clear();
                *endpoint = None;
            };
            supervise_attempt(&mut attempt, process, clock, cancel_reader, &mut revoke)
        };
        #[cfg(not(target_os = "linux"))]
        let result = {
            let _ = process;
            run_result(SudoLaunchOutcome::Unsupported)
        };
        if result.outcome == SudoLaunchOutcome::Granted && attempt.wrote && fresh {
            if let Some(secret) = attempt.secret.take() {
                self.cached.insert(scope.clone(), secret);
            }
        }
        result
    }

    pub fn expire_challenge(&mut self, challenge: &SudoChallenge) -> Option<SudoLaunchOutcome> {
        if self.clock.now() >= challenge.expires_at
            && self.active.remove(&challenge.id).as_ref() == Some(challenge)
        {
            self.invalidate();
            Some(SudoLaunchOutcome::ChallengeExpired)
        } else {
            None
        }
    }

    pub fn reject(&mut self, scope: &CredentialScope) {
        self.cached.remove(scope);
        self.invalidate();
    }

    pub fn stop_operation(&mut self, op: &OpId) {
        self.active.retain(|_, challenge| &challenge.op != op);
        self.invalidate();
    }

    pub fn endpoint_switched(&mut self, scope: CredentialScope) {
        if self.endpoint.as_ref() != Some(&scope) {
            self.invalidate();
            self.endpoint = Some(scope);
        }
    }

    pub fn disconnect(&mut self) {
        self.invalidate();
    }

    pub fn quit(&mut self) {
        self.invalidate();
    }

    fn valid_ticket(&self, ticket: &AttemptTicket) -> bool {
        ticket.broker_id == self.broker_id
            && ticket.live()
            && ticket.generation == self.generation
            && self
                .endpoint
                .as_ref()
                .is_some_and(|scope| scope.endpoint() == ticket.endpoint)
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.authority.store(self.generation, Ordering::Release);
        self.active.clear();
        self.cached.clear();
        self.endpoint = None;
    }
}

#[cfg(target_os = "linux")]
fn authentication_write_allowed(exit_observed: bool, terminal: &Option<SudoLaunchOutcome>) -> bool {
    !exit_observed && terminal.is_none()
}

#[cfg(target_os = "linux")]
fn cancellation_ready(revents: i16) -> bool {
    revents & libc::POLLIN != 0
}

#[cfg(target_os = "linux")]
fn establish_terminal(
    attempt: &mut SudoAttempt,
    pending_password: &mut Option<(Zeroizing<Vec<u8>>, usize)>,
    terminal: &mut Option<SudoLaunchOutcome>,
    outcome: SudoLaunchOutcome,
) -> bool {
    if terminal.is_some() {
        return false;
    }
    pending_password.take();
    attempt.revoke_write_authority();
    *terminal = Some(outcome);
    true
}

#[cfg(target_os = "linux")]
fn supervise_attempt(
    attempt: &mut SudoAttempt,
    mut process: Box<dyn HelperProcess>,
    clock: Arc<dyn Clock>,
    cancel_reader: &std::os::unix::net::UnixStream,
    revoke_rejection: &mut dyn FnMut(),
) -> SudoRunResult {
    use std::os::fd::AsRawFd as _;
    let mut pending_password: Option<(Zeroizing<Vec<u8>>, usize)> = None;
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut terminal: Option<SudoLaunchOutcome> = None;
    let mut exit_observed = false;
    #[cfg(test)]
    let mut post_exit_input_handled = false;
    let mut drain_bytes = 0_usize;
    let mut exit_drain_deadline = None;

    loop {
        if !attempt.ticket.live() {
            establish_terminal(
                attempt,
                &mut pending_password,
                &mut terminal,
                SudoLaunchOutcome::Cancelled,
            );
        }
        if clock.now() >= attempt.deadline {
            establish_terminal(
                attempt,
                &mut pending_password,
                &mut terminal,
                SudoLaunchOutcome::StartupTimedOut,
            );
        }
        if terminal.is_some() && !exit_observed {
            let outcome = terminal.clone().expect("terminal reason");
            let settlement =
                settle_process(&mut *process, Some(stdout_eof), Some(stderr_eof), &*clock);
            attempt.clear_capture();
            return SudoRunResult {
                outcome,
                settlement,
                session: None,
            };
        }
        if exit_observed
            && (stdout_eof && stderr_eof
                || exit_drain_deadline.is_some_and(|deadline| clock.now() >= deadline)
                || drain_bytes >= MAX_SUDO_STDERR + MAX_CONTROL_FRAME + 5)
        {
            let outcome = terminal_or_exit(
                terminal.take(),
                attempt.stdout.as_slice(),
                attempt.stderr.as_slice(),
            );
            let settlement =
                settle_process(&mut *process, Some(stdout_eof), Some(stderr_eof), &*clock);
            attempt.clear_capture();
            return SudoRunResult {
                outcome,
                settlement,
                session: None,
            };
        }

        let handles = process.poll_fds();
        let mut fds = Vec::with_capacity(6);
        fds.push(libc::pollfd {
            fd: cancel_reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if !exit_observed {
            fds.push(libc::pollfd {
                fd: handles.pidfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(fd) = clock.poll_fd() {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if !stdout_eof {
            if let Some(fd) = handles.stdout {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                });
            } else {
                stdout_eof = true;
            }
        }
        if !stderr_eof {
            if let Some(fd) = handles.stderr {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                });
            } else {
                stderr_eof = true;
            }
        }
        if pending_password.is_some() {
            if let Some(fd) = handles.stdin {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                });
            } else {
                establish_terminal(
                    attempt,
                    &mut pending_password,
                    &mut terminal,
                    SudoLaunchOutcome::Io,
                );
                continue;
            }
        }
        let timeout = if exit_observed {
            exit_drain_deadline
                .expect("observed exit has one drain deadline")
                .saturating_sub(clock.now())
                .as_millis()
                .min(i32::MAX as u128) as i32
        } else if clock.poll_fd().is_some() {
            5_000
        } else {
            attempt
                .deadline
                .saturating_sub(clock.now())
                .as_millis()
                .min(i32::MAX as u128) as i32
        };
        if crate::linux::process::poll_retry(&mut fds, timeout).is_err() {
            establish_terminal(
                attempt,
                &mut pending_password,
                &mut terminal,
                SudoLaunchOutcome::Io,
            );
            continue;
        }
        let ready = |fd: i32, events: i16| {
            fds.iter()
                .any(|poll| poll.fd == fd && poll.revents & events != 0)
        };

        if let Some(fd) = clock.poll_fd() {
            if ready(fd, libc::POLLIN) {
                clock.consume_poll_wake();
            }
        }
        // A wake can make authority expire concurrently with readable Hello or writable stdin.
        // Deadline and generation always win before any authentication effect.
        if !attempt.ticket.live() {
            establish_terminal(
                attempt,
                &mut pending_password,
                &mut terminal,
                SudoLaunchOutcome::Cancelled,
            );
        }
        if clock.now() >= attempt.deadline {
            establish_terminal(
                attempt,
                &mut pending_password,
                &mut terminal,
                SudoLaunchOutcome::StartupTimedOut,
            );
        }
        if terminal.is_some() && !exit_observed {
            continue;
        }

        // Cancellation and exit always consume write authority before any pipe event is reduced.
        if fds
            .iter()
            .find(|poll| poll.fd == cancel_reader.as_raw_fd())
            .is_some_and(|poll| cancellation_ready(poll.revents))
        {
            drain_fd(cancel_reader.as_raw_fd());
            establish_terminal(
                attempt,
                &mut pending_password,
                &mut terminal,
                SudoLaunchOutcome::Cancelled,
            );
            continue;
        }
        if !exit_observed && ready(handles.pidfd, libc::POLLIN | libc::POLLHUP | libc::POLLERR) {
            exit_observed = true;
            pending_password.take();
            attempt.revoke_write_authority();
            exit_drain_deadline = Some(clock.now().saturating_add(SETTLE_LIFETIME));
        }

        if let Some(fd) = handles.stdout {
            if !stdout_eof && ready(fd, libc::POLLIN | libc::POLLHUP | libc::POLLERR) {
                let wanted = auth_stdout_wanted(attempt.stdout.as_slice());
                match read_nonblocking(fd, wanted.clamp(1, 4096)) {
                    Ok(ReadResult::Bytes(bytes)) => {
                        drain_bytes = drain_bytes.saturating_add(bytes.len());
                        if exit_observed {
                            #[cfg(test)]
                            {
                                post_exit_input_handled = true;
                            }
                            if attempt.stdout.push(&bytes).is_err() {
                                establish_terminal(
                                    attempt,
                                    &mut pending_password,
                                    &mut terminal,
                                    SudoLaunchOutcome::MalformedHello,
                                );
                            }
                        } else {
                            match attempt.reduce(SudoEvent::Stdout(bytes)) {
                                AttemptAction::Finished(SudoLaunchOutcome::Granted) => {
                                    attempt.clear_capture();
                                    return SudoRunResult {
                                        outcome: SudoLaunchOutcome::Granted,
                                        settlement: SettlementStatus::Settled,
                                        session: Some(GrantedSudoSession {
                                            process: Some(process),
                                            clock: clock.clone(),
                                        }),
                                    };
                                }
                                AttemptAction::Finished(outcome) => {
                                    if matches!(
                                        outcome,
                                        SudoLaunchOutcome::WrongPassword
                                            | SudoLaunchOutcome::PromptRepeated
                                    ) {
                                        revoke_rejection();
                                    }
                                    establish_terminal(
                                        attempt,
                                        &mut pending_password,
                                        &mut terminal,
                                        outcome,
                                    );
                                }
                                AttemptAction::None => {}
                                AttemptAction::WritePassword => unreachable!(),
                            }
                        }
                    }
                    Ok(ReadResult::Eof) => stdout_eof = true,
                    Ok(ReadResult::WouldBlock) => {}
                    Err(_) => {
                        establish_terminal(
                            attempt,
                            &mut pending_password,
                            &mut terminal,
                            SudoLaunchOutcome::Io,
                        );
                    }
                }
            }
        }
        if let Some(fd) = handles.stderr {
            if !stderr_eof && ready(fd, libc::POLLIN | libc::POLLHUP | libc::POLLERR) {
                match read_nonblocking(fd, 4096) {
                    Ok(ReadResult::Bytes(bytes)) => {
                        drain_bytes = drain_bytes.saturating_add(bytes.len());
                        if exit_observed {
                            #[cfg(test)]
                            {
                                post_exit_input_handled = true;
                            }
                            if attempt.stderr.push(&bytes).is_err() {
                                establish_terminal(
                                    attempt,
                                    &mut pending_password,
                                    &mut terminal,
                                    SudoLaunchOutcome::StderrOverflow,
                                );
                            } else if terminal.is_none() {
                                let classified =
                                    match classify_sudo_diagnostic(attempt.stderr.as_slice()) {
                                        SudoDiagnostic::AuthenticationRejected => {
                                            Some(SudoLaunchOutcome::WrongPassword)
                                        }
                                        SudoDiagnostic::RequireTty => {
                                            Some(SudoLaunchOutcome::RequireTty)
                                        }
                                        SudoDiagnostic::Policy => Some(SudoLaunchOutcome::Policy),
                                        SudoDiagnostic::Missing => {
                                            Some(SudoLaunchOutcome::MissingSudo)
                                        }
                                        _ => None,
                                    };
                                if let Some(outcome) = classified {
                                    if outcome == SudoLaunchOutcome::WrongPassword {
                                        revoke_rejection();
                                    }
                                    establish_terminal(
                                        attempt,
                                        &mut pending_password,
                                        &mut terminal,
                                        outcome,
                                    );
                                }
                            }
                        } else {
                            match attempt.reduce(SudoEvent::Stderr(bytes)) {
                                AttemptAction::WritePassword => match attempt.password_line() {
                                    Ok(line) => pending_password = Some((line, 0)),
                                    Err(_) => {
                                        establish_terminal(
                                            attempt,
                                            &mut pending_password,
                                            &mut terminal,
                                            SudoLaunchOutcome::Io,
                                        );
                                    }
                                },
                                AttemptAction::Finished(outcome) => {
                                    if matches!(
                                        outcome,
                                        SudoLaunchOutcome::WrongPassword
                                            | SudoLaunchOutcome::PromptRepeated
                                    ) {
                                        revoke_rejection();
                                    }
                                    establish_terminal(
                                        attempt,
                                        &mut pending_password,
                                        &mut terminal,
                                        outcome,
                                    );
                                }
                                AttemptAction::None => {}
                            }
                        }
                    }
                    Ok(ReadResult::Eof) => stderr_eof = true,
                    Ok(ReadResult::WouldBlock) => {}
                    Err(_) => {
                        establish_terminal(
                            attempt,
                            &mut pending_password,
                            &mut terminal,
                            SudoLaunchOutcome::Io,
                        );
                    }
                }
            }
        }

        #[cfg(test)]
        if exit_observed && post_exit_input_handled {
            process.test_exit_input_handled();
        }

        if authentication_write_allowed(exit_observed, &terminal) {
            if let Some((line, offset)) = pending_password.as_mut() {
                if let Some(fd) = handles.stdin {
                    if ready(fd, libc::POLLOUT) {
                        match process.write_stdin(&line[*offset..]) {
                            Ok(0) => {
                                establish_terminal(
                                    attempt,
                                    &mut pending_password,
                                    &mut terminal,
                                    SudoLaunchOutcome::Io,
                                );
                            }
                            Ok(written) => {
                                *offset += written;
                                if *offset == line.len() {
                                    pending_password.take();
                                    attempt.password_written(&*clock);
                                }
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                            Err(_) => {
                                establish_terminal(
                                    attempt,
                                    &mut pending_password,
                                    &mut terminal,
                                    SudoLaunchOutcome::Io,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

fn auth_stdout_wanted(bytes: &[u8]) -> usize {
    if bytes.len() < 5 {
        return 5 - bytes.len();
    }
    let length = u32::from_be_bytes(bytes[..4].try_into().expect("frame header")) as usize;
    5_usize.saturating_add(length).saturating_sub(bytes.len())
}

#[cfg(target_os = "linux")]
enum ReadResult {
    Bytes(Zeroizing<Vec<u8>>),
    Eof,
    WouldBlock,
}

#[cfg(target_os = "linux")]
fn read_nonblocking(fd: i32, limit: usize) -> Result<ReadResult, UsbError> {
    let mut scratch = Zeroizing::new(vec![0_u8; limit]);
    loop {
        let result = unsafe { libc::read(fd, scratch.as_mut_ptr().cast(), scratch.len()) };
        if result > 0 {
            scratch.truncate(result as usize);
            return Ok(ReadResult::Bytes(scratch));
        }
        if result == 0 {
            return Ok(ReadResult::Eof);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(ReadResult::WouldBlock);
        }
        return Err(UsbError::new(
            UsbErrorKind::Command,
            format!("cannot read sudo helper pipe: {error}"),
        ));
    }
}

#[cfg(target_os = "linux")]
fn drain_fd(fd: i32) {
    let mut bytes = [0_u8; 64];
    loop {
        let result = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if result > 0 {
            continue;
        }
        if result == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        }
        return;
    }
}

#[cfg(target_os = "linux")]
fn settle_process(
    process: &mut dyn HelperProcess,
    stdout_already_eof: Option<bool>,
    stderr_already_eof: Option<bool>,
    clock: &dyn Clock,
) -> SettlementStatus {
    let mut stdout_eof = stdout_already_eof.unwrap_or(false);
    let mut stderr_eof = stderr_already_eof.unwrap_or(false);
    process.close_stdin();
    let signal_error = process.signal_group(libc::SIGKILL).is_err();
    let deadline = clock.now().saturating_add(SETTLE_LIFETIME);
    let mut exit_observed = false;
    loop {
        let handles = process.poll_fds();
        let mut fds = Vec::with_capacity(4);
        if !exit_observed {
            fds.push(libc::pollfd {
                fd: handles.pidfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if !stdout_eof {
            if let Some(fd) = handles.stdout {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                });
            } else {
                stdout_eof = true;
            }
        }
        if !stderr_eof {
            if let Some(fd) = handles.stderr {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                });
            } else {
                stderr_eof = true;
            }
        }
        if let Some(fd) = clock.poll_fd() {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if exit_observed && stdout_eof && stderr_eof {
            match process.reap_nonblocking() {
                Ok(Some(_)) if signal_error => {
                    return SettlementStatus::Failed(UsbErrorKind::Command)
                }
                Ok(Some(_)) => return SettlementStatus::Settled,
                Ok(None) => {}
                Err(_) => {
                    let _ = process.handoff_unreaped();
                    return SettlementStatus::Unsettled;
                }
            }
        }
        if clock.now() >= deadline {
            if process.reap_nonblocking().ok().flatten().is_none() {
                let _ = process.handoff_unreaped();
            }
            return SettlementStatus::Unsettled;
        }
        let mut timeout = deadline
            .saturating_sub(clock.now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        #[cfg(test)]
        if exit_observed
            && SETTLEMENT_POLL_ARMED.load(Ordering::Acquire)
            && SETTLEMENT_POLL_TARGET.load(Ordering::Acquire) == handles.pidfd
        {
            timeout = timeout.max(120_000);
        }
        #[cfg(not(test))]
        let _ = &mut timeout;
        #[cfg(test)]
        if exit_observed
            && SETTLEMENT_POLL_ARMED.load(Ordering::Acquire)
            && SETTLEMENT_POLL_TARGET.load(Ordering::Acquire) == handles.pidfd
        {
            SETTLEMENT_POLL_ENTERED.store(true, Ordering::Release);
        }
        if crate::linux::process::poll_retry(&mut fds, timeout).is_err() {
            let _ = process.handoff_unreaped();
            return SettlementStatus::Unsettled;
        }
        if clock.poll_fd().is_some() {
            clock.consume_poll_wake();
        }
        if !exit_observed
            && fds.iter().any(|fd| {
                fd.fd == handles.pidfd
                    && fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            })
        {
            exit_observed = true;
        }
        if let Some(fd) = handles.stdout {
            if !stdout_eof {
                match read_nonblocking(fd, 4096) {
                    Ok(ReadResult::Eof) => stdout_eof = true,
                    Ok(ReadResult::Bytes(_)) | Ok(ReadResult::WouldBlock) => {}
                    Err(_) => {
                        let _ = process.handoff_unreaped();
                        return SettlementStatus::Unsettled;
                    }
                }
            }
        }
        if let Some(fd) = handles.stderr {
            if !stderr_eof {
                match read_nonblocking(fd, 4096) {
                    Ok(ReadResult::Eof) => stderr_eof = true,
                    Ok(ReadResult::Bytes(_)) | Ok(ReadResult::WouldBlock) => {}
                    Err(_) => {
                        let _ = process.handoff_unreaped();
                        return SettlementStatus::Unsettled;
                    }
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn settle_process(
    _process: &mut dyn HelperProcess,
    _stdout_already_eof: Option<bool>,
    _stderr_already_eof: Option<bool>,
    _clock: &dyn Clock,
) -> SettlementStatus {
    SettlementStatus::Unsettled
}

fn run_result(outcome: SudoLaunchOutcome) -> SudoRunResult {
    SudoRunResult {
        outcome,
        settlement: SettlementStatus::Settled,
        session: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthParseError {
    FrameKind,
    Length,
    Syntax,
    Escape,
    UnknownKey,
    DuplicateKey,
    MissingKey,
    Value,
    Trailing,
}

enum AuthDecode {
    Partial,
    Invalid(AuthParseError),
    Hello,
}

fn decode_auth_hello(bytes: &[u8]) -> AuthDecode {
    if bytes.len() < 5 {
        return AuthDecode::Partial;
    }
    let length = u32::from_be_bytes(bytes[..4].try_into().expect("frame header")) as usize;
    if bytes[4] != 1 {
        return AuthDecode::Invalid(AuthParseError::FrameKind);
    }
    if length > MAX_CONTROL_FRAME {
        return AuthDecode::Invalid(AuthParseError::Length);
    }
    if bytes.len() < 5 + length {
        return AuthDecode::Partial;
    }
    if bytes.len() != 5 + length {
        return AuthDecode::Invalid(AuthParseError::Trailing);
    }
    match HelloParser::new(&bytes[5..]).parse() {
        Ok(()) => AuthDecode::Hello,
        Err(error) => AuthDecode::Invalid(error),
    }
}

struct HelloParser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> HelloParser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn parse(mut self) -> Result<(), AuthParseError> {
        self.byte(b'{')?;
        let mut seen = 0_u8;
        loop {
            let key = self.string()?;
            self.byte(b':')?;
            match key {
                b"type" => {
                    mark(&mut seen, 1)?;
                    if self.string()? != b"hello" {
                        return Err(AuthParseError::Value);
                    }
                }
                b"message" => {
                    mark(&mut seen, 2)?;
                    self.hello()?;
                }
                _ => return Err(AuthParseError::UnknownKey),
            }
            if self.consume(b'}') {
                break;
            }
            self.byte(b',')?;
        }
        if seen != 3 {
            return Err(AuthParseError::MissingKey);
        }
        if self.at != self.bytes.len() {
            return Err(AuthParseError::Trailing);
        }
        Ok(())
    }

    fn hello(&mut self) -> Result<(), AuthParseError> {
        self.byte(b'{')?;
        let mut seen = 0_u8;
        loop {
            let key = self.string()?;
            self.byte(b':')?;
            match key {
                b"protocol" => {
                    mark(&mut seen, 1)?;
                    if self.number()? != u64::from(HELPER_PROTOCOL) {
                        return Err(AuthParseError::Value);
                    }
                }
                b"role" => {
                    mark(&mut seen, 2)?;
                    if self.string()? != b"export" {
                        return Err(AuthParseError::Value);
                    }
                }
                b"session_id" => {
                    mark(&mut seen, 4)?;
                    let value = self.string()?;
                    if value.len() != 32
                        || !value
                            .iter()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
                    {
                        return Err(AuthParseError::Value);
                    }
                }
                b"capabilities" => {
                    mark(&mut seen, 8)?;
                    self.capabilities()?;
                }
                _ => return Err(AuthParseError::UnknownKey),
            }
            if self.consume(b'}') {
                break;
            }
            self.byte(b',')?;
        }
        (seen == 15).then_some(()).ok_or(AuthParseError::MissingKey)
    }

    fn capabilities(&mut self) -> Result<(), AuthParseError> {
        self.byte(b'{')?;
        let mut seen = 0_u16;
        loop {
            let key = self.string()?;
            self.byte(b':')?;
            match key {
                b"protocol" => {
                    mark16(&mut seen, 1)?;
                    if self.number()? != u64::from(HELPER_PROTOCOL) {
                        return Err(AuthParseError::Value);
                    }
                }
                b"os" => {
                    mark16(&mut seen, 2)?;
                    if self.string()? != b"linux" {
                        return Err(AuthParseError::Value);
                    }
                }
                b"roles" => {
                    mark16(&mut seen, 4)?;
                    self.roles()?;
                }
                b"sudo_available" => {
                    mark16(&mut seen, 8)?;
                    self.boolean()?;
                }
                b"usbip_available" => {
                    mark16(&mut seen, 16)?;
                    self.boolean()?;
                }
                b"modprobe_available" => {
                    mark16(&mut seen, 32)?;
                    self.boolean()?;
                }
                b"max_leases" => {
                    mark16(&mut seen, 64)?;
                    if self.number()? != MAX_LEASES_PER_SESSION as u64 {
                        return Err(AuthParseError::Value);
                    }
                }
                b"max_control_frame" => {
                    mark16(&mut seen, 128)?;
                    if self.number()? != MAX_CONTROL_FRAME as u64 {
                        return Err(AuthParseError::Value);
                    }
                }
                b"max_data_frame" => {
                    mark16(&mut seen, 256)?;
                    if self.number()? != MAX_DATA_FRAME as u64 {
                        return Err(AuthParseError::Value);
                    }
                }
                _ => return Err(AuthParseError::UnknownKey),
            }
            if self.consume(b'}') {
                break;
            }
            self.byte(b',')?;
        }
        (seen == 511)
            .then_some(())
            .ok_or(AuthParseError::MissingKey)
    }

    fn roles(&mut self) -> Result<(), AuthParseError> {
        self.byte(b'[')?;
        let mut count = 0_usize;
        let mut export = false;
        if self.consume(b']') {
            return Err(AuthParseError::Value);
        }
        loop {
            count += 1;
            if count > 3 {
                return Err(AuthParseError::Value);
            }
            match self.string()? {
                b"export" => export = true,
                b"import" | b"recover" => {}
                _ => return Err(AuthParseError::Value),
            }
            if self.consume(b']') {
                break;
            }
            self.byte(b',')?;
        }
        export.then_some(()).ok_or(AuthParseError::Value)
    }

    fn string(&mut self) -> Result<&'a [u8], AuthParseError> {
        self.ws();
        if self.bytes.get(self.at) != Some(&b'"') {
            return Err(AuthParseError::Syntax);
        }
        self.at += 1;
        let start = self.at;
        while let Some(byte) = self.bytes.get(self.at).copied() {
            match byte {
                b'"' => {
                    let value = &self.bytes[start..self.at];
                    self.at += 1;
                    return Ok(value);
                }
                b'\\' => return Err(AuthParseError::Escape),
                0..=0x1f => return Err(AuthParseError::Value),
                _ => self.at += 1,
            }
        }
        Err(AuthParseError::Syntax)
    }

    fn number(&mut self) -> Result<u64, AuthParseError> {
        self.ws();
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        if start == self.at || (self.at - start > 1 && self.bytes[start] == b'0') {
            return Err(AuthParseError::Value);
        }
        let mut value = 0_u64;
        for byte in &self.bytes[start..self.at] {
            value = value
                .checked_mul(10)
                .and_then(|value| value.checked_add(u64::from(byte - b'0')))
                .ok_or(AuthParseError::Value)?;
        }
        Ok(value)
    }

    fn boolean(&mut self) -> Result<(), AuthParseError> {
        self.ws();
        for value in [b"true".as_slice(), b"false".as_slice()] {
            if self.bytes[self.at..].starts_with(value) {
                self.at += value.len();
                return Ok(());
            }
        }
        Err(AuthParseError::Value)
    }

    fn byte(&mut self, expected: u8) -> Result<(), AuthParseError> {
        self.ws();
        if self.bytes.get(self.at) == Some(&expected) {
            self.at += 1;
            Ok(())
        } else {
            Err(AuthParseError::Syntax)
        }
    }

    fn consume(&mut self, expected: u8) -> bool {
        self.ws();
        if self.bytes.get(self.at) == Some(&expected) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn ws(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
        {
            self.at += 1;
        }
    }
}

fn mark(seen: &mut u8, bit: u8) -> Result<(), AuthParseError> {
    if *seen & bit != 0 {
        return Err(AuthParseError::DuplicateKey);
    }
    *seen |= bit;
    Ok(())
}

fn mark16(seen: &mut u16, bit: u16) -> Result<(), AuthParseError> {
    if *seen & bit != 0 {
        return Err(AuthParseError::DuplicateKey);
    }
    *seen |= bit;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SudoDiagnostic {
    PasswordRequired,
    RequireTty,
    Policy,
    AuthenticationRejected,
    Missing,
    Unknown,
}

fn classify_sudo_diagnostic(stderr: &[u8]) -> SudoDiagnostic {
    if contains(stderr, b"a password is required") {
        SudoDiagnostic::PasswordRequired
    } else if contains(stderr, b"no tty present")
        || contains(stderr, b"a terminal is required")
        || contains(stderr, b"sorry, you must have a tty to run sudo")
    {
        SudoDiagnostic::RequireTty
    } else if [
        b"is not in the sudoers file".as_slice(),
        b"not allowed to execute",
        b"may not run sudo",
        b"PAM",
        b"conversation",
    ]
    .iter()
    .any(|needle| contains(stderr, needle))
    {
        SudoDiagnostic::Policy
    } else if contains(stderr, b"Sorry, try again.")
        || contains(stderr, b"incorrect password attempt")
    {
        SudoDiagnostic::AuthenticationRejected
    } else if contains(stderr, b"command not found")
        || contains(stderr, b"No such file or directory")
    {
        SudoDiagnostic::Missing
    } else {
        SudoDiagnostic::Unknown
    }
}

fn terminal_or_exit(
    terminal: Option<SudoLaunchOutcome>,
    stdout: &[u8],
    stderr: &[u8],
) -> SudoLaunchOutcome {
    terminal.unwrap_or_else(|| classify_exit(stdout, stderr))
}

fn classify_exit(stdout: &[u8], stderr: &[u8]) -> SudoLaunchOutcome {
    match classify_sudo_diagnostic(stderr) {
        SudoDiagnostic::PasswordRequired => SudoLaunchOutcome::SudoRequired,
        SudoDiagnostic::RequireTty => SudoLaunchOutcome::RequireTty,
        SudoDiagnostic::Policy => SudoLaunchOutcome::Policy,
        SudoDiagnostic::AuthenticationRejected => SudoLaunchOutcome::WrongPassword,
        SudoDiagnostic::Missing => SudoLaunchOutcome::MissingSudo,
        SudoDiagnostic::Unknown if !stdout.is_empty() => SudoLaunchOutcome::MalformedHello,
        SudoDiagnostic::Unknown if !stderr.is_empty() => SudoLaunchOutcome::UnknownDiagnostic,
        SudoDiagnostic::Unknown => SudoLaunchOutcome::Eof,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn count_marker(bytes: &[u8]) -> usize {
    bytes
        .windows(SUDO_PROMPT_MARKER.len())
        .filter(|window| *window == SUDO_PROMPT_MARKER)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BootIdentityValue, BusId, DescriptorEvidence, DeviceIncarnation, FrameEncoder,
        HelperCapabilities, HelperFrame, KernelObjectIdentity, LeaseKey, OperationId, SessionId,
        UsbId, VirtualClock,
    };

    fn op(instance: &str, sequence: u64) -> OpId {
        OpId {
            owner: LeaseKey {
                instance: instance.into(),
                destination: "host".into(),
                generation: 1,
                operation: OperationId(1),
                incarnation: DeviceIncarnation {
                    boot: BootIdentityValue::Known("boot".into()),
                    topology_path: "1-2".into(),
                    busid: BusId::parse("1-2").unwrap(),
                    busnum: 1,
                    devnum: 2,
                    id: UsbId::parse("1234:5678").unwrap(),
                    serial: Some(b"s".to_vec()),
                    serial_truncated: false,
                    descriptors: DescriptorEvidence {
                        bcd_device: 1,
                        device_class: 0,
                        configuration_count: 1,
                    },
                    kernel_object: KernelObjectIdentity {
                        device: 1,
                        inode: 2,
                    },
                },
            },
            sequence,
        }
    }

    fn scope(name: &str) -> CredentialScope {
        CredentialScope::Local {
            effective_user: name.into(),
        }
    }

    fn frame() -> Vec<u8> {
        let mut capabilities = HelperCapabilities::current(vec![HelperRole::Export]);
        capabilities.os = "linux".into();
        let hello = crate::Hello {
            protocol: HELPER_PROTOCOL,
            role: HelperRole::Export,
            session_id: SessionId::parse("0123456789abcdef0123456789abcdef").unwrap(),
            capabilities,
        };
        FrameEncoder::encode(&HelperFrame::Control(Box::new(crate::ControlFrame::Hello(
            hello,
        ))))
        .unwrap()
    }

    fn issued_answer(
        clock: &VirtualClock,
    ) -> (SudoBroker<VirtualClock>, CredentialScope, OpId, SudoAnswer) {
        let mut broker = SudoBroker::new(clock.clone());
        let scope = scope("local");
        let operation = op("a", 1);
        let challenge = broker.challenge(scope.clone(), operation.clone());
        let answer = broker
            .answer(&challenge, &operation, &scope, b"secret".to_vec())
            .unwrap()
            .unwrap();
        (broker, scope, operation, answer)
    }

    #[test]
    fn secret_validation_and_debug_are_exactly_redacted() {
        assert!(SudoSecret::new(Vec::new()).is_err());
        assert!(SudoSecret::new(vec![b'x'; MAX_SUDO_SECRET + 1]).is_err());
        for invalid in [b"a\0b".as_slice(), b"a\rb", b"a\nb"] {
            assert!(SudoSecret::new(invalid.to_vec()).is_err());
        }
        let secret = SudoSecret::new(b"sentinel".to_vec()).unwrap();
        assert_eq!(format!("{secret:?}"), "SudoSecret(<redacted>)");
        let clock = VirtualClock::default();
        let (_, _, _, answer) = issued_answer(&clock);
        assert_eq!(
            format!("{answer:?}"),
            format!(
                "SudoAnswer {{ ticket: {:?}, secret: \"<redacted>\" }}",
                answer.ticket()
            )
        );
    }

    #[test]
    fn parser_is_allocation_free_and_rejects_partial_trailing_and_four_roles() {
        let good = frame();
        assert_eq!(
            allocation_oracle::count(|| assert!(matches!(
                decode_auth_hello(&good),
                AuthDecode::Hello
            ))),
            0
        );
        assert!(matches!(decode_auth_hello(&good[..4]), AuthDecode::Partial));
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(matches!(
            decode_auth_hello(&trailing),
            AuthDecode::Invalid(AuthParseError::Trailing)
        ));
        let json = String::from_utf8(good[5..].to_vec()).unwrap().replace(
            "\"roles\":[\"export\"]",
            "\"roles\":[\"export\",\"import\",\"recover\",\"export\"]",
        );
        let mut changed = Vec::new();
        changed.extend_from_slice(&(json.len() as u32).to_be_bytes());
        changed.push(1);
        changed.extend_from_slice(json.as_bytes());
        assert!(matches!(
            decode_auth_hello(&changed),
            AuthDecode::Invalid(AuthParseError::Value)
        ));
    }

    #[test]
    fn terminal_states_absorb_and_deadlines_cover_startup_and_floods() {
        let clock = VirtualClock::default();
        let (_, _, _, answer) = issued_answer(&clock);
        let mut attempt =
            SudoAttempt::new(answer.ticket.clone(), Some(answer.secret), Duration::ZERO);
        assert!(matches!(
            attempt.reduce(SudoEvent::Cancel),
            AttemptAction::Finished(SudoLaunchOutcome::Cancelled)
        ));
        assert!(matches!(
            attempt.reduce(SudoEvent::Stdout(Zeroizing::new(frame()))),
            AttemptAction::None
        ));

        let (_, _, _, answer) = issued_answer(&clock);
        let mut attempt =
            SudoAttempt::new(answer.ticket.clone(), Some(answer.secret), Duration::ZERO);
        for _ in 0..8 {
            assert!(matches!(
                attempt.reduce(SudoEvent::Stderr(Zeroizing::new(b"x".to_vec()))),
                AttemptAction::None
            ));
        }
        assert!(matches!(
            attempt.reduce(SudoEvent::Tick(STARTUP_LIFETIME)),
            AttemptAction::Finished(SudoLaunchOutcome::StartupTimedOut)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_transition_revokes_pending_write_and_cannot_be_overwritten() {
        let clock = VirtualClock::default();
        let (_, _, _, answer) = issued_answer(&clock);
        let mut attempt =
            SudoAttempt::new(answer.ticket.clone(), Some(answer.secret), Duration::ZERO);
        attempt.write_authorized = true;
        let mut pending = Some((Zeroizing::new(b"secret\n".to_vec()), 0));
        let mut terminal = None;
        assert!(establish_terminal(
            &mut attempt,
            &mut pending,
            &mut terminal,
            SudoLaunchOutcome::WrongPassword,
        ));
        assert!(pending.is_none());
        assert!(!attempt.write_authorized);
        assert!(!authentication_write_allowed(false, &terminal));
        assert!(!establish_terminal(
            &mut attempt,
            &mut pending,
            &mut terminal,
            SudoLaunchOutcome::Cancelled,
        ));
        assert_eq!(terminal, Some(SudoLaunchOutcome::WrongPassword));
    }

    #[test]
    fn late_answer_and_late_ticket_are_refused() {
        let clock = VirtualClock::default();
        let mut broker = SudoBroker::new(clock.clone());
        let scope = scope("late");
        let operation = op("late", 1);
        let challenge = broker.challenge(scope.clone(), operation.clone());
        broker.stop_operation(&operation);
        assert!(broker
            .answer(&challenge, &operation, &scope, b"secret".to_vec())
            .unwrap()
            .is_none());
    }

    #[test]
    fn rejection_diagnostic_wins_and_invalidates_cache_even_if_later_input_arrives() {
        let clock = VirtualClock::default();
        let (mut broker, scope, _, answer) = issued_answer(&clock);
        broker
            .cached
            .insert(scope.clone(), SudoSecret::new(b"old".to_vec()).unwrap());
        let mut attempt = SudoAttempt::new(answer.ticket, Some(answer.secret), Duration::ZERO);
        assert!(matches!(
            attempt.reduce(SudoEvent::Stderr(Zeroizing::new(
                b"Sorry, try again.\n".to_vec()
            ))),
            AttemptAction::Finished(SudoLaunchOutcome::WrongPassword)
        ));
        assert!(matches!(
            attempt.reduce(SudoEvent::Stderr(Zeroizing::new(Vec::new()))),
            AttemptAction::None
        ));
        broker.reject(&scope);
        assert!(broker.cached.is_empty());
    }

    #[cfg(target_os = "linux")]
    mod process_tests {
        use super::*;
        use crate::backend::helper_sealed;
        use crate::linux::process::ProcessFixture;
        use crate::linux::{LinuxHelperSpawner, SudoMode};
        use std::fs;
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;
        use std::process::Command;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
        use std::sync::mpsc;

        fn executable(path: &Path, body: &str) {
            fs::write(path, body).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn rust_fixture(fixture: &ProcessFixture, path: &Path, source: &str) {
            let source_path = path.with_extension("rs");
            fs::write(&source_path, source).unwrap();
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            assert!(fixture
                .command_status(Command::new(rustc).arg(source_path).arg("-o").arg(path))
                .unwrap()
                .success());
        }

        fn byte_array(bytes: &[u8]) -> String {
            format!("&{:?}", bytes)
        }

        fn password_fixture(
            fixture: &ProcessFixture,
            path: &Path,
            capture: &Path,
            acknowledged: &Path,
            hello: &[u8],
            prompt: bool,
        ) {
            let staging = capture.with_extension("tmp");
            rust_fixture(
                fixture,
                path,
                &format!(
                    r#"
use std::io::{{Read, Write}};
fn main() {{
    let mut all = Vec::new();
    if {prompt} {{ eprint!("[robotou-usb-sudo-v1]"); }} else {{ std::io::stdout().write_all({hello}).unwrap(); std::io::stdout().flush().unwrap(); }}
    let mut one = [0u8; 1];
    if {prompt} {{
        loop {{ let n = std::io::stdin().read(&mut one).unwrap(); if n == 0 {{ break; }} all.push(one[0]); if one[0] == b'\n' {{ break; }} }}
        std::io::stdout().write_all({hello}).unwrap(); std::io::stdout().flush().unwrap();
    }}
    std::io::stdin().read_to_end(&mut all).unwrap();
    std::fs::write({staging:?}, &all).unwrap();
    std::fs::rename({staging:?}, {capture:?}).unwrap();
    std::fs::write({acknowledged:?}, b"done").unwrap();
    println!("capture-complete");
}}
"#,
                    hello = byte_array(hello),
                    capture = capture,
                    staging = staging,
                    acknowledged = acknowledged,
                ),
            );
        }

        fn raw_recorder_fixture(
            fixture: &ProcessFixture,
            path: &Path,
            capture: &Path,
            acknowledged: &Path,
            ready: &Path,
        ) {
            let staging = capture.with_extension("tmp");
            let recorder_pid = capture.with_extension("pid");
            let registration = fixture.fake_process_rust(recorder_pid.clone());
            rust_fixture(
                fixture,
                path,
                &format!(
                    r#"
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; }}
fn main() {{
    if std::env::args().nth(1).as_deref() == Some("record") {{
        {registration}
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes).unwrap();
        std::fs::write({staging:?}, bytes).unwrap();
        std::fs::rename({staging:?}, {capture:?}).unwrap();
        std::fs::write({acknowledged:?}, b"done").unwrap();
        return;
    }}
    let mut recorder = Command::new(std::env::current_exe().unwrap());
    recorder.arg("record").stdin(Stdio::inherit()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {{ recorder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    recorder.spawn().unwrap();
    std::fs::write({ready:?}, b"done").unwrap();
}}
"#
                ),
            );
        }

        fn finish_granted(fixture: &ProcessFixture, mut result: SudoRunResult) -> Vec<u8> {
            assert_eq!(result.outcome, SudoLaunchOutcome::Granted);
            let mut session = result.session.take().unwrap();
            session.process().close_stdin();
            let mut stdout = session.process().take_stdout().unwrap();
            let mut rest = Vec::new();
            let mut eof = false;
            fixture.wait_until("fixture stdout timed out", || {
                let mut bytes = [0_u8; 256];
                match stdout.read(&mut bytes) {
                    Ok(0) => {
                        eof = true;
                        true
                    }
                    Ok(read) => {
                        rest.extend_from_slice(&bytes[..read]);
                        false
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                    Err(error) => panic!("cannot read fixture stdout: {error}"),
                }
            });
            assert!(eof);
            drop(stdout);
            session.close().unwrap();
            rest
        }

        #[test]
        fn password_is_captured_byte_exactly_and_nopasswd_fresh_answer_is_not_cached() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            let sudo = root.as_path().join("sudo");
            let capture = root.as_path().join("capture");
            let acknowledged = root.as_path().join("capture.ack");
            password_fixture(&fixture, &sudo, &capture, &acknowledged, &frame(), true);
            let nopass_sudo = root.as_path().join("sudo-nopass");
            let nopass_capture = root.as_path().join("nopass-capture");
            let nopass_acknowledged = root.as_path().join("nopass-capture.ack");
            password_fixture(
                &fixture,
                &nopass_sudo,
                &nopass_capture,
                &nopass_acknowledged,
                &frame(),
                false,
            );
            let clock = VirtualClock::default();
            let (mut broker, scope, _, answer) = issued_answer(&clock);
            let ticket = answer.ticket().clone();
            let result = broker.run_attempt(
                &ticket,
                SudoAnswerSource::Fresh(answer),
                &LinuxHelperSpawner::for_test(
                    sudo,
                    helper.clone(),
                    SudoMode::PasswordStdin,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
            );
            assert!(finish_granted(&fixture, result).ends_with(b"capture-complete\n"));
            fixture.wait_until("password recorder did not acknowledge", || {
                acknowledged.exists()
            });
            assert_eq!(fs::read(capture).unwrap(), b"secret\n");
            assert!(broker.cached.contains_key(&scope));

            let challenge = broker.challenge(scope.clone(), op("fresh-nopass", 2));
            let answer = broker
                .answer(&challenge, &challenge.op, &scope, b"new-secret".to_vec())
                .unwrap()
                .unwrap();
            let result = broker.run_attempt(
                challenge.ticket(),
                SudoAnswerSource::Fresh(answer),
                &LinuxHelperSpawner::for_test(
                    nopass_sudo,
                    helper,
                    SudoMode::PasswordStdin,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
            );
            finish_granted(&fixture, result);
            fixture.wait_until("nopass recorder did not acknowledge", || {
                nopass_acknowledged.exists()
            });
            assert_eq!(fs::read(nopass_capture).unwrap(), b"");
            assert_eq!(broker.cached.get(&scope).unwrap().bytes(), b"secret");
        }

        #[test]
        fn rejection_and_repeated_prompt_revoke_a_queued_password_before_writable_stdin() {
            for (name, diagnostic, expected) in [
                (
                    "rejection",
                    b"Sorry, try again.\n".as_slice(),
                    SudoLaunchOutcome::WrongPassword,
                ),
                (
                    "repeat",
                    b"[robotou-usb-sudo-v1]".as_slice(),
                    SudoLaunchOutcome::PromptRepeated,
                ),
            ] {
                let fixture = ProcessFixture::new();
                let root = fixture.tempdir();
                let capture = root.as_path().join("capture");
                let staging = root.as_path().join("capture.tmp");
                let acknowledged = root.as_path().join("capture.ack");
                let recorder_pid = root.as_path().join("recorder.pid");
                let registration = fixture.fake_process_rust(recorder_pid.clone());
                let release_marker = root.as_path().join("release");
                let hold = root.as_path().join("hold");
                let hold_c = std::ffi::CString::new(hold.as_os_str().as_encoded_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(hold_c.as_ptr(), 0o600) }, 0);
                let sudo = root.as_path().join("sudo");
                let helper = root.as_path().join("helper");
                executable(&helper, "#!/bin/sh\nexit 0\n");
                rust_fixture(
                    &fixture,
                    &sudo,
                    &format!(
                        r#"use std::io::{{Read, Write}};
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; }}
fn main() {{
    let mut args = std::env::args(); let _ = args.next();
    if args.next().as_deref() == Some("record") {{
        {registration}
        let mut bytes = Vec::new(); std::io::stdin().read_to_end(&mut bytes).unwrap();
        std::fs::write({staging:?}, bytes).unwrap();
        std::fs::rename({staging:?}, {capture:?}).unwrap();
        std::fs::write({acknowledged:?}, b"done").unwrap(); return;
    }}
    let mut recorder = Command::new(std::env::current_exe().unwrap());
    recorder.arg("record").stdin(Stdio::inherit()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {{ recorder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    recorder.spawn().unwrap();
    std::io::stderr().write_all(b"[robotou-usb-sudo-v1]").unwrap();
    std::io::stderr().flush().unwrap();
    while !std::path::Path::new({release_marker:?}).exists() {{ std::hint::spin_loop(); }}
    std::io::stderr().write_all(&{diagnostic:?}).unwrap();
    std::io::stderr().flush().unwrap();
    let mut hold = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
    let mut byte = [0u8; 1];
    let _ = hold.read(&mut byte);
}}"#
                    ),
                );
                let clock = VirtualClock::default();
                let mut broker = SudoBroker::new(clock.clone());
                let scope = scope(name);
                let challenge = broker.challenge(scope.clone(), op(name, 1));
                let answer = broker
                    .answer(&challenge, &challenge.op, &scope, b"secret".to_vec())
                    .unwrap()
                    .unwrap();
                let result = broker.run_attempt(
                    challenge.ticket(),
                    SudoAnswerSource::Fresh(answer),
                    &GateSpawner {
                        inner: LinuxHelperSpawner::for_test(
                            sudo,
                            helper,
                            SudoMode::PasswordStdin,
                            &fixture,
                            Arc::new(clock.clone()),
                        ),
                        release: release_marker,
                        release_on_poll: 2,
                        clock: None,
                        hide_stdin_until_release: true,
                        wait_stdout: false,
                        wait_after_release: Some(false),
                    },
                );
                assert_eq!(result.outcome, expected);
                fixture.wait_until(
                    "raw terminal recorder did not acknowledge completion",
                    || acknowledged.exists(),
                );
                assert_eq!(fs::read(capture).unwrap(), b"");
            }
        }

        #[test]
        fn deadline_wake_with_writable_stdin_records_zero_password_bytes() {
            let fixture = ProcessFixture::with_deadline(Duration::from_secs(60));
            let root = fixture.tempdir();
            let capture = root.as_path().join("deadline-capture");
            let staging = root.as_path().join("deadline-capture.tmp");
            let acknowledged = root.as_path().join("deadline-capture.ack");
            let recorder_pid = root.as_path().join("deadline-recorder.pid");
            let registration = fixture.fake_process_rust(recorder_pid.clone());
            let release_marker = root.as_path().join("deadline-release");
            let hold = root.as_path().join("deadline-hold");
            let hold_c = std::ffi::CString::new(hold.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(hold_c.as_ptr(), 0o600) }, 0);
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    r#"use std::io::{{Read, Write}};
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; }}
fn main() {{
    let mut args = std::env::args(); let _ = args.next();
    if args.next().as_deref() == Some("record") {{
        {registration}
        let mut bytes = Vec::new(); std::io::stdin().read_to_end(&mut bytes).unwrap();
        std::fs::write({staging:?}, bytes).unwrap();
        std::fs::rename({staging:?}, {capture:?}).unwrap();
        std::fs::write({acknowledged:?}, b"done").unwrap(); return;
    }}
    let mut recorder = Command::new(std::env::current_exe().unwrap());
    recorder.arg("record").stdin(Stdio::inherit()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {{ recorder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    recorder.spawn().unwrap();
    std::io::stderr().write_all(b"[robotou-usb-sudo-v1]").unwrap();
    std::io::stderr().flush().unwrap();
    let mut hold = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
    let mut byte = [0u8; 1];
    let _ = hold.read(&mut byte);
}}"#
                ),
            );
            let clock = EdgeClock::new();
            let mut broker = SudoBroker::new(clock.clone());
            let scope = scope("deadline-stdin");
            let challenge = broker.challenge(scope.clone(), op("deadline-stdin", 1));
            let answer = broker
                .answer(&challenge, &challenge.op, &scope, b"secret".to_vec())
                .unwrap()
                .unwrap();
            let context = fixture.context_with_clock(Arc::new(clock.clone()));
            let oracle = context.oracle.clone();
            let result = broker.run_attempt(
                challenge.ticket(),
                SudoAnswerSource::Fresh(answer),
                &GateSpawner {
                    inner: LinuxHelperSpawner::for_test_with_context(
                        sudo,
                        helper,
                        SudoMode::PasswordStdin,
                        context,
                    ),
                    release: release_marker,
                    release_on_poll: 2,
                    clock: Some(clock),
                    hide_stdin_until_release: true,
                    wait_stdout: false,
                    wait_after_release: None,
                },
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::StartupTimedOut);
            assert_eq!(result.settlement, SettlementStatus::Settled);
            let trace = oracle.lock().unwrap().clone();
            assert!(matches!(
                trace.as_slice(),
                [
                    crate::linux::process::LifecycleEvent::Signal(_),
                    crate::linux::process::LifecycleEvent::Reap(_)
                ]
            ));
            fixture.wait_until(
                "raw deadline recorder did not acknowledge completion",
                || acknowledged.exists(),
            );
            assert_eq!(fs::read(capture).unwrap(), b"");
        }

        #[test]
        fn deadline_wake_wins_over_a_complete_hello_ready_in_the_same_poll() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            let hello = frame();
            let release_marker = root.as_path().join("hello-release");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    "use std::io::{{Read, Write}}; fn main() {{ let hello={hello:?}; std::io::stdout().write_all(&hello[..6]).unwrap(); std::io::stdout().flush().unwrap(); while !std::path::Path::new({release:?}).exists() {{ std::hint::spin_loop(); }} std::io::stdout().write_all(&hello[6..]).unwrap(); std::io::stdout().flush().unwrap(); let mut b=Vec::new(); std::io::stdin().read_to_end(&mut b).unwrap(); }}",
                    hello = hello,
                    release = release_marker,
                ),
            );
            let clock = EdgeClock::new();
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("deadline-hello"), op("deadline-hello", 1));
            let result = broker.run_attempt(
                challenge.ticket(),
                SudoAnswerSource::None,
                &GateSpawner {
                    inner: LinuxHelperSpawner::for_test_with_clock(
                        sudo,
                        helper,
                        SudoMode::NonInteractive,
                        &fixture,
                        Arc::new(clock.clone()),
                    ),
                    release: release_marker,
                    release_on_poll: 3,
                    clock: Some(clock),
                    hide_stdin_until_release: false,
                    wait_stdout: true,
                    wait_after_release: Some(true),
                },
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::StartupTimedOut);
            assert!(result.session.is_none());
        }

        #[test]
        fn stdout_handover_preserves_the_second_frame_exactly() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            let two = [frame(), frame()].concat();
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    "use std::io::Write; fn main() {{ std::io::stdout().write_all(&{:?}).unwrap(); std::io::stdout().flush().unwrap(); std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap(); }}",
                    two
                ),
            );
            let clock = VirtualClock::default();
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("two"), op("two", 1));
            let mut result = broker.run_attempt(
                challenge.ticket(),
                SudoAnswerSource::None,
                &LinuxHelperSpawner::for_test(
                    sudo,
                    helper,
                    SudoMode::NonInteractive,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::Granted);
            let mut session = result.session.take().unwrap();
            let mut stdout = session.process().take_stdout().unwrap();
            let expected = frame();
            let mut second = vec![0_u8; expected.len()];
            let mut offset = 0;
            fixture.wait_until("second frame did not arrive", || {
                if offset == second.len() {
                    return true;
                }
                match stdout.read(&mut second[offset..]) {
                    Ok(0) => true,
                    Ok(read) => {
                        offset += read;
                        offset == second.len()
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                    Err(error) => panic!("cannot read second frame: {error}"),
                }
            });
            assert_eq!(second, expected);
            drop(stdout);
            session.close().unwrap();
        }

        #[test]
        fn raw_recorder_distinguishes_nul_and_partial_first_line() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let recorder = root.as_path().join("recorder");
            let capture = root.as_path().join("raw");
            rust_fixture(
                &fixture,
                &recorder,
                &format!(
                    r#"use std::io::Read; fn main() {{ let mut b=Vec::new(); std::io::stdin().read_to_end(&mut b).unwrap(); std::fs::write({capture:?}, b).unwrap(); }}"#
                ),
            );
            let mut child = fixture
                .spawn_command(Command::new(&recorder).stdin(std::process::Stdio::piped()))
                .unwrap();
            child.stdin.as_mut().unwrap().write_all(b"a\0b").unwrap();
            drop(child.stdin.take());
            assert!(fixture.wait_child(&mut child).unwrap().success());
            assert_eq!(fs::read(&capture).unwrap(), b"a\0b");
            let mut child = fixture
                .spawn_command(Command::new(&recorder).stdin(std::process::Stdio::piped()))
                .unwrap();
            child.stdin.as_mut().unwrap().write_all(b"partial").unwrap();
            drop(child.stdin.take());
            assert!(fixture.wait_child(&mut child).unwrap().success());
            assert_eq!(fs::read(capture).unwrap(), b"partial");
        }

        #[derive(Clone)]
        struct EdgeClock {
            armed: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
            read: Arc<std::os::fd::OwnedFd>,
            write: Arc<std::os::fd::OwnedFd>,
        }

        impl EdgeClock {
            fn new() -> Self {
                use std::os::fd::FromRawFd as _;
                let mut fds = [0; 2];
                assert_eq!(
                    unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
                    0
                );
                Self {
                    armed: Arc::new(AtomicBool::new(false)),
                    calls: Arc::new(AtomicUsize::new(0)),
                    read: Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) }),
                    write: Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) }),
                }
            }

            fn arm(&self) {
                self.calls.store(1, AtomicOrdering::Release);
                self.armed.store(true, AtomicOrdering::Release);
                let byte = [1_u8];
                assert_eq!(
                    unsafe { libc::write(self.write.as_raw_fd(), byte.as_ptr().cast(), 1) },
                    1
                );
            }
        }

        impl Clock for EdgeClock {
            fn now(&self) -> Duration {
                if !self.armed.load(AtomicOrdering::Acquire) {
                    return Duration::ZERO;
                }
                if self.calls.fetch_add(1, AtomicOrdering::AcqRel) == 0 {
                    Duration::ZERO
                } else {
                    STARTUP_LIFETIME
                }
            }

            fn poll_fd(&self) -> Option<i32> {
                Some(self.read.as_raw_fd())
            }

            fn consume_poll_wake(&self) {
                drain_fd(self.read.as_raw_fd());
            }
        }

        struct GateSpawner {
            inner: LinuxHelperSpawner,
            release: std::path::PathBuf,
            release_on_poll: usize,
            clock: Option<EdgeClock>,
            hide_stdin_until_release: bool,
            wait_stdout: bool,
            wait_after_release: Option<bool>,
        }

        impl helper_sealed::Spawner for GateSpawner {}
        impl HelperSpawner for GateSpawner {
            fn spawn(
                &self,
                ticket: &AttemptTicket,
                role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                let process = self.inner.spawn(ticket, role)?;
                let handles = process.poll_fds();
                let fd = if self.wait_stdout {
                    handles.stdout.expect("fixture stdout")
                } else {
                    handles.stderr.expect("fixture stderr")
                };
                let mut poll = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                crate::linux::process::poll_retry(std::slice::from_mut(&mut poll), -1).unwrap();
                assert_ne!(poll.revents, 0);
                Ok(Box::new(GatedProcess {
                    inner: process,
                    release: self.release.clone(),
                    release_on_poll: self.release_on_poll,
                    clock: self.clock.clone(),
                    hide_stdin_until_release: self.hide_stdin_until_release,
                    wait_after_release: self.wait_after_release,
                    polls: AtomicUsize::new(0),
                }))
            }
        }

        struct GatedProcess {
            inner: Box<dyn HelperProcess>,
            release: std::path::PathBuf,
            release_on_poll: usize,
            clock: Option<EdgeClock>,
            hide_stdin_until_release: bool,
            wait_after_release: Option<bool>,
            polls: AtomicUsize,
        }

        impl helper_sealed::Process for GatedProcess {}
        impl HelperProcess for GatedProcess {
            fn binding(&self) -> &crate::SpawnBinding {
                self.inner.binding()
            }

            fn poll_fds(&self) -> crate::HelperPollFds {
                let poll = self.polls.fetch_add(1, AtomicOrdering::AcqRel) + 1;
                let mut handles = self.inner.poll_fds();
                if poll == self.release_on_poll {
                    fs::write(&self.release, b"go").unwrap();
                    if let Some(stdout) = self.wait_after_release {
                        let fd = if stdout {
                            handles.stdout.expect("gated stdout")
                        } else {
                            handles.stderr.expect("gated stderr")
                        };
                        let mut ready = libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        crate::linux::process::poll_retry(std::slice::from_mut(&mut ready), -1)
                            .unwrap();
                        assert_ne!(ready.revents, 0);
                    }
                    if let Some(clock) = &self.clock {
                        clock.arm();
                    }
                }
                if self.hide_stdin_until_release && poll < self.release_on_poll {
                    handles.stdin = None;
                }
                handles
            }

            fn write_stdin(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.inner.write_stdin(bytes)
            }

            fn close_stdin(&mut self) {
                self.inner.close_stdin();
            }

            fn take_stdout(&mut self) -> Result<Box<dyn Read + Send>, UsbError> {
                self.inner.take_stdout()
            }

            fn restore_stdout(&mut self, stdout: Box<dyn Read + Send>) -> Result<(), UsbError> {
                self.inner.restore_stdout(stdout)
            }

            fn signal_leader(&mut self, signal: i32) -> Result<(), UsbError> {
                self.inner.signal_leader(signal)
            }

            fn signal_group(&mut self, signal: i32) -> Result<(), UsbError> {
                self.inner.signal_group(signal)
            }

            fn reap_nonblocking(&mut self) -> Result<Option<i32>, UsbError> {
                self.inner.reap_nonblocking()
            }

            fn handoff_unreaped(&mut self) -> Result<(), UsbError> {
                self.inner.handoff_unreaped()
            }
        }

        struct BarrierSpawner {
            inner: LinuxHelperSpawner,
            ready: Mutex<Option<mpsc::SyncSender<()>>>,
        }
        impl helper_sealed::Spawner for BarrierSpawner {}
        impl HelperSpawner for BarrierSpawner {
            fn spawn(
                &self,
                ticket: &AttemptTicket,
                role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                let process = self.inner.spawn(ticket, role)?;
                if let Some(sender) = self.ready.lock().unwrap().take() {
                    sender.send(()).unwrap();
                }
                Ok(process)
            }
        }

        struct ExitObservationSpawner {
            inner: LinuxHelperSpawner,
            observed: Arc<AtomicBool>,
        }
        impl helper_sealed::Spawner for ExitObservationSpawner {}
        impl HelperSpawner for ExitObservationSpawner {
            fn spawn(
                &self,
                ticket: &AttemptTicket,
                role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                Ok(Box::new(ExitObservationProcess {
                    inner: self.inner.spawn(ticket, role)?,
                    observed: self.observed.clone(),
                }))
            }
        }
        struct ExitObservationProcess {
            inner: Box<dyn HelperProcess>,
            observed: Arc<AtomicBool>,
        }
        impl helper_sealed::Process for ExitObservationProcess {}
        impl HelperProcess for ExitObservationProcess {
            fn binding(&self) -> &crate::SpawnBinding {
                self.inner.binding()
            }
            fn poll_fds(&self) -> crate::HelperPollFds {
                self.inner.poll_fds()
            }
            fn write_stdin(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.inner.write_stdin(bytes)
            }
            fn close_stdin(&mut self) {
                self.inner.close_stdin();
            }
            fn take_stdout(&mut self) -> Result<Box<dyn Read + Send>, UsbError> {
                self.inner.take_stdout()
            }
            fn restore_stdout(&mut self, stdout: Box<dyn Read + Send>) -> Result<(), UsbError> {
                self.inner.restore_stdout(stdout)
            }
            fn signal_leader(&mut self, signal: i32) -> Result<(), UsbError> {
                self.inner.signal_leader(signal)
            }
            fn signal_group(&mut self, signal: i32) -> Result<(), UsbError> {
                self.inner.signal_group(signal)
            }
            fn reap_nonblocking(&mut self) -> Result<Option<i32>, UsbError> {
                self.inner.reap_nonblocking()
            }
            fn handoff_unreaped(&mut self) -> Result<(), UsbError> {
                self.inner.handoff_unreaped()
            }
            fn test_exit_input_handled(&self) {
                self.observed.store(true, AtomicOrdering::Release);
            }
        }

        struct SignalBarrierSpawner {
            inner: LinuxHelperSpawner,
            signalled: Arc<AtomicBool>,
        }
        impl helper_sealed::Spawner for SignalBarrierSpawner {}
        impl HelperSpawner for SignalBarrierSpawner {
            fn spawn(
                &self,
                ticket: &AttemptTicket,
                role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                let process = self.inner.spawn(ticket, role)?;
                SETTLEMENT_POLL_TARGET.store(process.poll_fds().pidfd, AtomicOrdering::Release);
                Ok(Box::new(SignalBarrierProcess {
                    inner: process,
                    signalled: self.signalled.clone(),
                }))
            }
        }

        struct SignalBarrierProcess {
            inner: Box<dyn HelperProcess>,
            signalled: Arc<AtomicBool>,
        }
        impl helper_sealed::Process for SignalBarrierProcess {}
        impl HelperProcess for SignalBarrierProcess {
            fn binding(&self) -> &crate::SpawnBinding {
                self.inner.binding()
            }
            fn poll_fds(&self) -> crate::HelperPollFds {
                self.inner.poll_fds()
            }
            fn write_stdin(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.inner.write_stdin(bytes)
            }
            fn close_stdin(&mut self) {
                self.inner.close_stdin();
            }
            fn take_stdout(&mut self) -> Result<Box<dyn Read + Send>, UsbError> {
                self.inner.take_stdout()
            }
            fn restore_stdout(&mut self, stdout: Box<dyn Read + Send>) -> Result<(), UsbError> {
                self.inner.restore_stdout(stdout)
            }
            fn signal_leader(&mut self, signal: i32) -> Result<(), UsbError> {
                self.inner.signal_leader(signal)
            }
            fn signal_group(&mut self, signal: i32) -> Result<(), UsbError> {
                self.signalled.store(true, AtomicOrdering::Release);
                self.inner.signal_group(signal)
            }
            fn reap_nonblocking(&mut self) -> Result<Option<i32>, UsbError> {
                self.inner.reap_nonblocking()
            }
            fn handoff_unreaped(&mut self) -> Result<(), UsbError> {
                self.inner.handoff_unreaped()
            }
        }

        struct PanicSpawner;
        impl helper_sealed::Spawner for PanicSpawner {}
        impl HelperSpawner for PanicSpawner {
            fn spawn(
                &self,
                _ticket: &AttemptTicket,
                _role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                panic!("late ticket reached the process launcher")
            }
        }

        struct RecorderReadySpawner {
            inner: LinuxHelperSpawner,
            fixture: ProcessFixture,
            ready: std::path::PathBuf,
        }
        impl helper_sealed::Spawner for RecorderReadySpawner {}
        impl HelperSpawner for RecorderReadySpawner {
            fn spawn(
                &self,
                ticket: &AttemptTicket,
                role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                let process = self.inner.spawn(ticket, role)?;
                self.fixture
                    .wait_until("raw recorder did not become ready", || self.ready.exists());
                Ok(process)
            }
        }

        struct RelabelSpawner {
            inner: RecorderReadySpawner,
            wrong: AttemptTicket,
        }
        impl helper_sealed::Spawner for RelabelSpawner {}
        impl HelperSpawner for RelabelSpawner {
            fn spawn(
                &self,
                _ticket: &AttemptTicket,
                role: HelperRole,
            ) -> Result<Box<dyn HelperProcess>, UsbError> {
                self.inner.spawn(&self.wrong, role)
            }
        }

        #[test]
        fn late_ticket_passed_to_run_attempt_is_refused_before_spawn() {
            let clock = VirtualClock::default();
            let mut broker = SudoBroker::new(clock.clone());
            let operation = op("late-run", 1);
            let challenge = broker.challenge(scope("late-run"), operation.clone());
            let ticket = challenge.ticket().clone();
            broker.stop_operation(&operation);
            let result = broker.run_attempt(&ticket, SudoAnswerSource::None, &PanicSpawner);
            assert_eq!(result.outcome, SudoLaunchOutcome::Cancelled);
        }

        #[test]
        fn relabelled_process_is_refused_with_zero_captured_bytes() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let capture = root.as_path().join("capture");
            let acknowledged = root.as_path().join("capture.ack");
            let ready = root.as_path().join("capture.ready");
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            raw_recorder_fixture(&fixture, &sudo, &capture, &acknowledged, &ready);
            let clock = VirtualClock::default();
            let (mut broker, _, _, answer) = issued_answer(&clock);
            let ticket = answer.ticket().clone();
            let mut other = SudoBroker::new(clock.clone());
            let wrong = other
                .challenge(scope("wrong"), op("wrong", 2))
                .ticket()
                .clone();
            let result = broker.run_attempt(
                &ticket,
                SudoAnswerSource::Fresh(answer),
                &RelabelSpawner {
                    inner: RecorderReadySpawner {
                        inner: LinuxHelperSpawner::for_test(
                            sudo,
                            helper,
                            SudoMode::PasswordStdin,
                            &fixture,
                            Arc::new(clock.clone()),
                        ),
                        fixture: fixture.clone(),
                        ready,
                    },
                    wrong,
                },
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::Cancelled);
            fixture.wait_until("relabel recorder did not acknowledge completion", || {
                acknowledged.exists()
            });
            assert!(
                acknowledged.exists(),
                "relabel recorder was not acknowledged"
            );
            assert_eq!(fs::read(capture).unwrap(), b"");
        }

        #[test]
        fn same_broker_same_sequence_different_owner_process_is_refused_without_writes() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let capture = root.as_path().join("capture");
            let acknowledged = root.as_path().join("capture.ack");
            let ready = root.as_path().join("capture.ready");
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            raw_recorder_fixture(&fixture, &sudo, &capture, &acknowledged, &ready);
            let clock = VirtualClock::default();
            let (mut broker, same_scope, _, answer) = issued_answer(&clock);
            let ticket_a = answer.ticket().clone();
            let ticket_b = broker
                .challenge(same_scope, op("different-owner", ticket_a.op().sequence))
                .ticket()
                .clone();
            assert_ne!(ticket_a.id(), ticket_b.id());
            let result = broker.run_attempt(
                &ticket_a,
                SudoAnswerSource::Fresh(answer),
                &RelabelSpawner {
                    inner: RecorderReadySpawner {
                        inner: LinuxHelperSpawner::for_test(
                            sudo,
                            helper,
                            SudoMode::PasswordStdin,
                            &fixture,
                            Arc::new(clock.clone()),
                        ),
                        fixture: fixture.clone(),
                        ready,
                    },
                    wrong: ticket_b,
                },
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::Cancelled);
            fixture.wait_until(
                "cross-owner recorder did not acknowledge completion",
                || acknowledged.exists(),
            );
            assert_eq!(fs::read(capture).unwrap(), b"");
        }

        #[test]
        fn observed_exit_consumes_password_write_authority() {
            let fixture = ProcessFixture::new();
            assert!(!authentication_write_allowed(true, &None));
            let root = fixture.tempdir();
            let capture = root.as_path().join("capture");
            let staging = root.as_path().join("capture.tmp");
            let acknowledged = root.as_path().join("capture.ack");
            let recorder_pid = root.as_path().join("recorder.pid");
            let registration = fixture.fake_process_rust(recorder_pid.clone());
            let leader_done = root.as_path().join("leader.done");
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    r#"use std::io::{{Read, Write}};
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; fn getppid() -> i32; }}
fn main() {{
    let mut args = std::env::args();
    let _ = args.next();
    if args.next().as_deref() == Some("record") {{
        {registration}
        let leader: i32 = args.next().unwrap().parse().unwrap();
        while unsafe {{ getppid() }} == leader {{ std::hint::spin_loop(); }}
        std::io::stderr().write_all(b"[robotou-usb-sudo-v1]").unwrap();
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes).unwrap();
        std::fs::write({staging:?}, bytes).unwrap();
        std::fs::rename({staging:?}, {capture:?}).unwrap();
        std::fs::write({acknowledged:?}, b"done").unwrap();
        return;
    }}
    let mut recorder = Command::new(std::env::current_exe().unwrap());
    recorder.arg("record").arg(std::process::id().to_string()).stdin(Stdio::inherit()).stdout(Stdio::null()).stderr(Stdio::inherit());
    unsafe {{ recorder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    recorder.spawn().unwrap();
    std::fs::write({leader_done:?}, b"done").unwrap();
}}"#
                ),
            );
            let clock = VirtualClock::default();
            let (mut broker, _, _, answer) = issued_answer(&clock);
            let ticket = answer.ticket().clone();
            let context = fixture.context_with_clock(Arc::new(clock.clone()));
            let oracle = context.oracle.clone();
            let exit_observed = Arc::new(AtomicBool::new(false));
            let worker_observed = exit_observed.clone();
            let worker_clock = clock.clone();
            fixture.spawn_worker("observed-exit-clock", move |cancel| {
                if cancel.wait_for(|| worker_observed.load(AtomicOrdering::Acquire)) {
                    worker_clock.advance(SETTLE_LIFETIME);
                }
            });
            let result = broker.run_attempt(
                &ticket,
                SudoAnswerSource::Fresh(answer),
                &ExitObservationSpawner {
                    inner: LinuxHelperSpawner::for_test_with_context(
                        sudo,
                        helper,
                        SudoMode::PasswordStdin,
                        context,
                    ),
                    observed: exit_observed,
                },
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::UnknownDiagnostic);
            assert_eq!(result.settlement, SettlementStatus::Settled);
            let trace = oracle.lock().unwrap();
            assert!(trace
                .iter()
                .any(|event| matches!(event, crate::linux::process::LifecycleEvent::Reap(_))));
            fixture.wait_until("raw stdin recorder did not acknowledge completion", || {
                acknowledged.exists()
            });
            assert_eq!(fs::read(capture).unwrap(), b"");
        }

        #[test]
        fn rejection_remains_terminal_when_cleanup_is_unsettled_and_revokes_cache() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let hold = root.as_path().join("hold");
            let hold_c = std::ffi::CString::new(hold.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(hold_c.as_ptr(), 0o600) }, 0);
            fixture.release_fifo_on_drop(hold.clone());
            let holder_pid = root.as_path().join("holder.pid");
            let registration = fixture.fake_process_rust(holder_pid.clone());
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    r#"
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; fn getppid() -> i32; }}
fn main() {{
    let mut args = std::env::args(); let _ = args.next();
    if args.next().as_deref() == Some("holder") {{
        let leader: i32 = args.next().unwrap().parse().unwrap();
        {registration}
        while unsafe {{ getppid() }} == leader {{ std::hint::spin_loop(); }}
        eprintln!("Sorry, try again.");
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
        let mut byte = [0u8; 1];
        let _ = file.read(&mut byte);
        return;
    }}
    let mut holder = Command::new(std::env::current_exe().unwrap());
    holder.arg("holder").arg(std::process::id().to_string()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit());
    unsafe {{ holder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    holder.spawn().unwrap();
}}
"#
                ),
            );
            let clock = VirtualClock::default();
            let (mut broker, cached_scope, _, answer) = issued_answer(&clock);
            broker.cached.insert(
                cached_scope.clone(),
                SudoSecret::new(b"old".to_vec()).unwrap(),
            );
            let ticket = answer.ticket().clone();
            let observed = ticket.clone();
            let canceller = broker.canceller();
            let transition_observed = Arc::new(AtomicBool::new(false));
            let worker_transition = transition_observed.clone();
            let completed = Arc::new(AtomicBool::new(false));
            let worker_completed = completed.clone();
            let worker_clock = clock.clone();
            fixture.spawn_worker("rejection-transition", move |cancel| {
                if !cancel.wait_for(|| !observed.live()) {
                    return;
                }
                worker_clock.advance(SETTLE_LIFETIME);
                worker_transition.store(true, AtomicOrdering::Release);
                canceller.cancel().unwrap();
                let _ = cancel.wait_for(|| {
                    worker_clock.advance(Duration::from_millis(10));
                    worker_completed.load(AtomicOrdering::Acquire)
                });
            });
            let context = fixture.context_with_clock(Arc::new(clock.clone()));
            let spawner = LinuxHelperSpawner::for_test_with_context(
                sudo,
                helper,
                SudoMode::PasswordStdin,
                context,
            );
            let result = broker.run_attempt(&ticket, SudoAnswerSource::Fresh(answer), &spawner);
            completed.store(true, AtomicOrdering::Release);
            assert!(transition_observed.load(AtomicOrdering::Acquire));
            assert_eq!(result.outcome, SudoLaunchOutcome::WrongPassword);
            assert_eq!(result.settlement, SettlementStatus::Unsettled);
            assert!(broker.cached.is_empty());
            assert!(!ticket.live());
            fixture.release_fifo(&hold);
        }

        #[test]
        fn launcher_fcntl_failure_with_escaped_output_holder_is_broker_unsettled() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let hold = root.join("fcntl-hold");
            let hold_c = std::ffi::CString::new(hold.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(hold_c.as_ptr(), 0o600) }, 0);
            fixture.release_fifo_on_drop(hold.clone());
            let ready = root.join("fcntl-ready");
            let holder_pid = root.join("fcntl-holder.pid");
            let registration = fixture.fake_process_rust(holder_pid.clone());
            let sudo = root.join("sudo");
            let helper = root.join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    r#"use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; }}
fn main() {{
    let mut holder = Command::new(std::env::current_exe().unwrap());
    if std::env::args().nth(1).as_deref() == Some("holder") {{
        {registration}
        std::fs::write({ready:?}, b"ready").unwrap();
        let mut fifo = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
        let mut byte = [0u8; 1]; let _ = fifo.read(&mut byte); return;
    }}
    holder.arg("holder").stdin(Stdio::null()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    unsafe {{ holder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    holder.spawn().unwrap();
}}"#
                ),
            );
            crate::linux::process::fail_next_fcntl_after(ready, &fixture);
            let clock = VirtualClock::default();
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("fcntl-setup"), op("fcntl-setup", 1));
            let result = broker.run_attempt(
                challenge.ticket(),
                SudoAnswerSource::None,
                &LinuxHelperSpawner::for_test(
                    sudo,
                    helper,
                    SudoMode::NonInteractive,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::Io);
            assert_eq!(result.settlement, SettlementStatus::Unsettled);
            fixture.release_fifo(&hold);
        }

        #[test]
        fn pidfd_open_failure_after_reap_with_escaped_output_holder_is_broker_unsettled() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let hold = root.join("pidfd-hold");
            let hold_c = std::ffi::CString::new(hold.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(hold_c.as_ptr(), 0o600) }, 0);
            fixture.release_fifo_on_drop(hold.clone());
            let ready = root.join("pidfd-ready");
            let holder_pid = root.join("pidfd-holder.pid");
            let registration = fixture.fake_process_rust(holder_pid.clone());
            let sudo = root.join("sudo");
            let helper = root.join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    r#"use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; fn getppid() -> i32; }}
fn main() {{
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).map(String::as_str) == Some("holder") {{
        let leader: i32 = args[2].parse().unwrap();
        {registration}
        while unsafe {{ getppid() }} == leader {{ std::hint::spin_loop(); }}
        std::fs::write({ready:?}, b"ready").unwrap();
        let mut fifo = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
        let mut byte = [0u8; 1]; let _ = fifo.read(&mut byte); return;
    }}
    let mut holder = Command::new(std::env::current_exe().unwrap());
    holder.arg("holder").arg(std::process::id().to_string()).stdin(Stdio::null()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    unsafe {{ holder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    holder.spawn().unwrap();
}}"#
                ),
            );
            let clock = Arc::new(VirtualClock::default());
            let context = fixture.failing_pidfd_open_reap_context(ready, clock.clone());
            let spawner = LinuxHelperSpawner::for_test_with_context(
                sudo,
                helper,
                SudoMode::NonInteractive,
                context,
            );
            let mut broker = SudoBroker::new((*clock).clone());
            let challenge = broker.challenge(scope("pidfd-reaped"), op("pidfd-reaped", 1));
            let result = broker.run_attempt(challenge.ticket(), SudoAnswerSource::None, &spawner);
            assert_eq!(result.outcome, SudoLaunchOutcome::Io);
            assert_eq!(result.settlement, SettlementStatus::Unsettled);
            fixture.release_fifo(&hold);
        }

        #[test]
        fn pidfd_open_failure_with_unreapable_leader_is_reported_unsettled() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            executable(&sudo, "#!/bin/sh\nwhile :; do :; done\n");
            let clock = VirtualClock::default();
            let context = fixture.failing_pidfd_open_context_with_clock(Arc::new(clock.clone()));
            let spawner = LinuxHelperSpawner::for_test_with_context(
                sudo,
                helper,
                SudoMode::NonInteractive,
                context.clone(),
            );
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("pidfd-failure"), op("pidfd-failure", 1));
            let result = broker.run_attempt(challenge.ticket(), SudoAnswerSource::None, &spawner);
            assert_eq!(result.outcome, SudoLaunchOutcome::Io);
            assert_eq!(result.settlement, SettlementStatus::Unsettled);
            context.settle_real_children();
        }

        #[test]
        fn stderr_overflow_is_typed_and_never_silently_dropped() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(&fixture, &sudo, "use std::io::Write; fn main(){ std::io::stderr().write_all(&vec![b'x'; 100_000]).unwrap(); }");
            let clock = VirtualClock::default();
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("overflow"), op("overflow", 1));
            let result = broker.run_attempt(
                challenge.ticket(),
                SudoAnswerSource::None,
                &LinuxHelperSpawner::for_test(
                    sudo,
                    helper,
                    SudoMode::NonInteractive,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
            );
            assert_eq!(result.outcome, SudoLaunchOutcome::StderrOverflow);
        }

        #[test]
        fn canceller_stops_running_attempt_without_clock_advance() {
            let fixture = ProcessFixture::new();
            assert!(cancellation_ready(libc::POLLIN));
            let root = fixture.tempdir();
            let sudo = root.as_path().join("sudo-block");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            executable(&sudo, "#!/bin/sh\ncat >/dev/null\n");
            let clock = VirtualClock::default();
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("cancel"), op("cancel", 1));
            let canceller = broker.canceller();
            let (tx, rx) = mpsc::sync_channel(0);
            let spawner = BarrierSpawner {
                inner: LinuxHelperSpawner::for_test(
                    sudo,
                    helper,
                    SudoMode::PasswordStdin,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
                ready: Mutex::new(Some(tx)),
            };
            fixture.spawn_worker("attempt-canceller", move |cancel| {
                let mut disconnected = false;
                if cancel.wait_for(|| match rx.try_recv() {
                    Ok(()) => true,
                    Err(mpsc::TryRecvError::Empty) => false,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        true
                    }
                }) && !disconnected
                {
                    canceller.cancel().unwrap();
                }
            });
            let result = broker.run_attempt(challenge.ticket(), SudoAnswerSource::None, &spawner);
            assert_eq!(result.outcome, SudoLaunchOutcome::Cancelled);
            assert_eq!(result.settlement, SettlementStatus::Settled);
        }

        #[test]
        fn cancelled_attempt_is_not_reported_settled_while_a_pipe_holder_survives() {
            let fixture = ProcessFixture::new();
            let root = fixture.tempdir();
            let hold = root.as_path().join("hold");
            let ready = root.as_path().join("ready");
            let hold_c = std::ffi::CString::new(hold.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(hold_c.as_ptr(), 0o600) }, 0);
            fixture.release_fifo_on_drop(hold.clone());
            let holder_pid = root.as_path().join("holder.pid");
            let registration = fixture.fake_process_rust(holder_pid.clone());
            let sudo = root.as_path().join("sudo");
            let helper = root.as_path().join("helper");
            executable(&helper, "#!/bin/sh\nexit 0\n");
            rust_fixture(
                &fixture,
                &sudo,
                &format!(
                    r#"
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{{Command, Stdio}};
unsafe extern "C" {{ fn setsid() -> i32; }}
fn main() {{
    if std::env::args().nth(1).as_deref() == Some("holder") {{
        {registration}
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
        let mut byte = [0u8; 1];
        let _ = file.read(&mut byte);
        return;
    }}
    let mut holder = Command::new(std::env::current_exe().unwrap());
    holder.arg("holder").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit());
    unsafe {{ holder.pre_exec(|| if setsid() == -1 {{ Err(std::io::Error::last_os_error()) }} else {{ Ok(()) }}); }}
    holder.spawn().unwrap();
    std::fs::write({ready:?}, b"x").unwrap();
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
}}
"#
                ),
            );
            let clock = VirtualClock::default();
            let mut broker = SudoBroker::new(clock.clone());
            let challenge = broker.challenge(scope("cancel-unsettled"), op("cancel-unsettled", 1));
            let canceller = broker.canceller();
            let worker_clock = clock.clone();
            let worker_ready = ready.clone();
            let signalled = Arc::new(AtomicBool::new(false));
            let worker_signalled = signalled.clone();
            SETTLEMENT_POLL_ENTERED.store(false, AtomicOrdering::Release);
            SETTLEMENT_POLL_ARMED.store(true, AtomicOrdering::Release);
            let completed = Arc::new(AtomicBool::new(false));
            let worker_completed = completed.clone();
            fixture.spawn_worker("pipe-holder-canceller", move |cancel| {
                if !cancel.wait_for(|| worker_ready.exists()) {
                    return;
                }
                canceller.cancel().unwrap();
                if !cancel.wait_for(|| worker_signalled.load(AtomicOrdering::Acquire)) {
                    return;
                }
                if !cancel.wait_for(|| SETTLEMENT_POLL_ENTERED.load(AtomicOrdering::Acquire)) {
                    return;
                }
                let _ = cancel.wait_for(|| {
                    worker_clock.advance(Duration::from_millis(10));
                    worker_completed.load(AtomicOrdering::Acquire)
                });
            });
            let spawner = SignalBarrierSpawner {
                inner: LinuxHelperSpawner::for_test(
                    sudo,
                    helper,
                    SudoMode::PasswordStdin,
                    &fixture,
                    Arc::new(clock.clone()),
                ),
                signalled,
            };
            let result = broker.run_attempt(challenge.ticket(), SudoAnswerSource::None, &spawner);
            completed.store(true, AtomicOrdering::Release);
            SETTLEMENT_POLL_ARMED.store(false, AtomicOrdering::Release);
            SETTLEMENT_POLL_TARGET.store(-1, AtomicOrdering::Release);
            assert_eq!(result.outcome, SudoLaunchOutcome::Cancelled);
            assert_eq!(result.settlement, SettlementStatus::Unsettled);
            fixture.release_fifo(&hold);
        }

        #[test]
        fn terminal_diagnostics_are_not_overwritten_by_cleanup_eof() {
            for expected in [
                SudoLaunchOutcome::WrongPassword,
                SudoLaunchOutcome::RequireTty,
                SudoLaunchOutcome::Policy,
                SudoLaunchOutcome::Io,
            ] {
                assert_eq!(terminal_or_exit(Some(expected.clone()), b"", b""), expected);
            }
            for (text, expected) in [
                ("Sorry, try again.\n", SudoLaunchOutcome::WrongPassword),
                (
                    "sudo: sorry, you must have a tty to run sudo\n",
                    SudoLaunchOutcome::RequireTty,
                ),
                (
                    "user is not in the sudoers file\n",
                    SudoLaunchOutcome::Policy,
                ),
            ] {
                let fixture = ProcessFixture::new();
                let root = fixture.tempdir();
                let sudo = root.as_path().join("sudo");
                let helper = root.as_path().join("helper");
                executable(&helper, "#!/bin/sh\nexit 0\n");
                executable(
                    &sudo,
                    &format!(
                        "#!/bin/sh\nprintf '{}' >&2\ncat >/dev/null\nexit 1\n",
                        text.replace('\n', "\\n")
                    ),
                );
                let clock = VirtualClock::default();
                let mut broker = SudoBroker::new(clock.clone());
                let challenge = broker.challenge(scope("exit"), op("exit", 1));
                let result = broker.run_attempt(
                    challenge.ticket(),
                    SudoAnswerSource::None,
                    &LinuxHelperSpawner::for_test(
                        sudo,
                        helper,
                        SudoMode::NonInteractive,
                        &fixture,
                        Arc::new(clock.clone()),
                    ),
                );
                assert_eq!(result.outcome, expected);
            }
        }
    }
}
