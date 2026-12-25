//! One shell session: a PTY with a child process, and a vt100 screen that a reader thread
//! fills. A detached session has no PTY. It echoes what is written to it, which lets tests
//! see the input without starting a shell. A session on a host (M8-5) has no PTY here either:
//! it is shown through the host's robotou server, on the connection the workspace uses (see
//! [`use_host`]).

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use robotou_core::shell_integration::{
    HistoryAck, IntegrationEvent, IntegrationState, LaunchToken, LineReport, OscDecoder, OscPart,
    Privacy, ShellPhase,
};
use robotou_core::t;

use crate::history::{WorkspaceHistory, WorkspaceIdentity};

pub mod device;

/// The program name that stands for a session on the host: `[robotou:host, <session>, <cwd>]`.
pub const HOST_PROGRAM: &str = "robotou:host";

/// Makes the connection to the host's robotou server, for sessions shown there.
pub type HostDialer = Arc<dyn Fn() -> std::io::Result<robotou_server::Client> + Send + Sync>;

static HOST: Mutex<Option<HostDialer>> = Mutex::new(None);

/// The connection to use for sessions on the host while a remote workspace whose host has
/// robotou's server is open; `None` when it closes.
pub fn use_host(dialer: Option<HostDialer>) {
    *HOST.lock().unwrap_or_else(PoisonError::into_inner) = dialer;
}

/// Exit code standing for "the connection was lost", as `ssh` reports it.
const LOST: u32 = 255;

/// Scrollback lines kept by each session.
pub const SCROLLBACK: usize = 2000;
/// Size of one read from a PTY.
const READ_CHUNK: usize = 8192;
/// Input waiting for one host terminal. A write that crosses it is refused whole.
pub const HOST_INPUT_LIMIT: usize = 4 * 1024 * 1024;
/// Leaves time inside a caller's deadline to send the end request after stopping stuck input.
const HOST_END_RESERVE: Duration = Duration::from_millis(50);
/// How long a manual End waits without input making progress.
const HOST_END_STALL: Duration = Duration::from_secs(2);
/// How long a killing cleanup waits for the server to forget the session.
const HOST_NAME_REAP: Duration = Duration::from_secs(2);
/// How often a killing cleanup checks whether the session is gone.
const HOST_NAME_POLL: Duration = Duration::from_millis(20);
/// DEC synchronized-output mode delimiters.
const SYNC_START: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
/// Synchronized output is a latency optimization, not permission for unbounded buffering.
const SYNC_LIMIT: usize = 2 * 1024 * 1024;
/// A missing synchronized-output end marker must not leave the visible screen stale.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);
const REPORT_PROBE: &[u8] = b"\x1b[779~";
const PROBE_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserInputKind {
    SafeEdit,
    Enter,
    Unsafe,
    Paste,
    Programmatic,
}

fn is_d1_key(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        [0x20..=0x7e] | [0x08] | [0x7f] | [0x01] | [0x02] | [0x05] | [0x06]
    ) || matches!(
        bytes,
        b"\x1b[3~" | b"\x1b[D" | b"\x1b[C" | b"\x1b[H" | b"\x1b[F"
    )
}

struct Snapshot {
    epoch: u64,
    sequence: u64,
    revision: u64,
    cursor: usize,
    line: String,
    cwd: PathBuf,
    eligible: bool,
    store: Arc<WorkspaceHistory>,
    store_generation: u64,
    disk_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SuggestionIdentity {
    pub(crate) epoch: u64,
    pub(crate) sequence: u64,
    pub(crate) revision: u64,
    pub(crate) store_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DisplayedSuggestion {
    pub(crate) identity: SuggestionIdentity,
    pub(crate) suffix: String,
    pub(crate) shown: String,
    pub(crate) cursor: (u16, u16),
}

struct PendingHistory {
    epoch: u64,
    sequence: u64,
    line: String,
    saw_command_start: bool,
    store: Arc<WorkspaceHistory>,
    store_generation: u64,
    disk_generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProbeItem {
    generation: u64,
    epoch: u64,
    revision: u64,
    foreign_sequence: u64,
    foreign_count: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ModeScan {
    #[default]
    Ground,
    Escape {
        string_terminator: bool,
    },
    Csi {
        initial: bool,
        intermediate: bool,
    },
    Private {
        value: u32,
        digits: u8,
        parameters: u8,
        modes: u8,
    },
    String {
        osc: bool,
    },
    Charset,
}

struct ProbeState {
    decoder: OscDecoder,
    mode_scan: ModeScan,
    sync_output: bool,
    lifecycle: Option<IntegrationState>,
    expected_token: Option<LaunchToken>,
    requested: bool,
    transport_ready: bool,
    enabled: bool,
    generation: u64,
    revision: u64,
    prompt_serial: u64,
    ready_serial: Option<u64>,
    prompt_end_serial: Option<u64>,
    clean_from: u64,
    anchor_serial: Option<u64>,
    prompt_bytes: u64,
    ready_queued: bool,
    attested: bool,
    safe_since_ready: bool,
    focused: bool,
    alternate_screen: bool,
    application_cursor: bool,
    bracketed_paste: bool,
    pending_writes: usize,
    foreign_sequence: u64,
    foreign_count: u64,
    relay_written: u64,
    outstanding: Option<(u64, u64, u64, Instant)>,
    scheduled: Option<ProbeItem>,
    trailing_due: Option<Instant>,
    last_probe: Option<Instant>,
    write_failed: bool,
    snapshot: Option<Snapshot>,
    pending: Option<PendingHistory>,
    data_dir: PathBuf,
    identity: WorkspaceIdentity,
    history: Option<Arc<WorkspaceHistory>>,
    refresh_history: Option<Arc<WorkspaceHistory>>,
}

impl ProbeState {
    fn new(
        requested: bool,
        token: Option<LaunchToken>,
        data_dir: PathBuf,
        identity: WorkspaceIdentity,
    ) -> Self {
        let (enabled, _, _) = crate::history::policy_values();
        Self {
            decoder: OscDecoder::default(),
            mode_scan: ModeScan::Ground,
            sync_output: false,
            lifecycle: token.clone().map(IntegrationState::awaiting),
            expected_token: token,
            requested,
            transport_ready: true,
            enabled,
            generation: 1,
            revision: 0,
            prompt_serial: 0,
            ready_serial: None,
            prompt_end_serial: None,
            clean_from: 0,
            anchor_serial: None,
            prompt_bytes: 0,
            ready_queued: true,
            attested: false,
            safe_since_ready: false,
            focused: false,
            alternate_screen: false,
            application_cursor: false,
            bracketed_paste: false,
            pending_writes: 0,
            foreign_sequence: 0,
            foreign_count: 0,
            relay_written: 0,
            outstanding: None,
            scheduled: None,
            trailing_due: None,
            last_probe: None,
            write_failed: false,
            snapshot: None,
            pending: None,
            data_dir,
            identity,
            history: None,
            refresh_history: None,
        }
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.scheduled = None;
        self.trailing_due = None;
    }

    fn eligible_epoch(&self) -> Option<u64> {
        let (live_enabled, _, _) = crate::history::policy_values();
        if !self.requested
            || !self.transport_ready
            || !self.enabled
            || !live_enabled
            || !self.focused
            || self.alternate_screen
            || self.application_cursor
            || self.sync_output
            || self.write_failed
            || self.ready_queued
            || self.pending_writes != 0
            || !self.safe_since_ready
            || self.ready_serial != Some(self.prompt_serial)
            || self.prompt_end_serial != Some(self.prompt_serial)
            || self.prompt_serial < self.clean_from
            || self.outstanding.is_some()
        {
            return None;
        }
        match self.lifecycle.as_ref()? {
            IntegrationState::Editable(metadata, _) if metadata.ready => {
                Some(metadata.prompt_epoch)
            }
            _ => None,
        }
    }

    fn refresh_anchor(&mut self) {
        if self.eligible_epoch().is_some() && self.anchor_serial != Some(self.prompt_serial) {
            self.anchor_serial = Some(self.prompt_serial);
            self.prompt_bytes = 0;
        }
    }

    fn set_focused(&mut self, focused: bool) {
        if self.focused != focused {
            self.focused = focused;
            self.bump_generation();
            if !focused {
                self.outstanding = None;
                self.snapshot = None;
                self.safe_since_ready = false;
                self.clean_from = self.clean_from.max(self.prompt_serial.saturating_add(1));
            }
        }
        self.refresh_anchor();
    }

    fn fence_uncertain_modes(&mut self) {
        self.bump_generation();
        self.outstanding = None;
        self.snapshot = None;
        self.safe_since_ready = false;
        self.clean_from = self.clean_from.max(self.prompt_serial.saturating_add(1));
    }

    fn mode_bit(value: u32) -> u8 {
        match value {
            1 => 1,
            47 | 1047 | 1049 => 2,
            2004 => 4,
            2026 => 8,
            _ => 0,
        }
    }

    fn scan_modes(&mut self, bytes: &[u8]) {
        const DIGIT_CAP: u8 = 5;
        const PARAMETER_CAP: u8 = 16;
        for &byte in bytes {
            let state = std::mem::take(&mut self.mode_scan);
            self.mode_scan = match state {
                ModeScan::Ground => {
                    if byte == 0x1b {
                        ModeScan::Escape {
                            string_terminator: false,
                        }
                    } else {
                        ModeScan::Ground
                    }
                }
                ModeScan::Escape { string_terminator } => match byte {
                    b'\\' if string_terminator => ModeScan::Ground,
                    0x1b => ModeScan::Escape {
                        string_terminator: false,
                    },
                    0x7f => ModeScan::Escape { string_terminator },
                    0x18 | 0x1a => ModeScan::Ground,
                    0x00..=0x1f => ModeScan::Escape { string_terminator },
                    b'[' => ModeScan::Csi {
                        initial: true,
                        intermediate: false,
                    },
                    b']' => ModeScan::String { osc: true },
                    b'P' | b'X' | b'^' | b'_' => ModeScan::String { osc: false },
                    b'(' | b')' | b'*' | b'+' => ModeScan::Charset,
                    b'7' | b'8' | b'D' | b'E' | b'M' | b'H' => ModeScan::Ground,
                    b'=' | b'>' | b'c' => {
                        self.fence_uncertain_modes();
                        ModeScan::Ground
                    }
                    _ => {
                        self.fence_uncertain_modes();
                        ModeScan::Ground
                    }
                },
                ModeScan::Csi {
                    initial,
                    intermediate,
                } => match byte {
                    0x1b => ModeScan::Escape {
                        string_terminator: false,
                    },
                    0x7f => ModeScan::Csi {
                        initial,
                        intermediate,
                    },
                    0x18 | 0x1a => ModeScan::Ground,
                    0x00..=0x1f => ModeScan::Csi {
                        initial,
                        intermediate,
                    },
                    b'?' if initial => ModeScan::Private {
                        value: 0,
                        digits: 0,
                        parameters: 0,
                        modes: 0,
                    },
                    0x3c..=0x3f if initial => {
                        self.fence_uncertain_modes();
                        ModeScan::Ground
                    }
                    0x30..=0x3b if !intermediate => ModeScan::Csi {
                        initial: false,
                        intermediate: false,
                    },
                    0x20..=0x2f => {
                        if !intermediate {
                            self.fence_uncertain_modes();
                        }
                        ModeScan::Csi {
                            initial: false,
                            intermediate: true,
                        }
                    }
                    b'h' | b'l' => {
                        self.fence_uncertain_modes();
                        ModeScan::Ground
                    }
                    0x40..=0x7e => ModeScan::Ground,
                    _ => {
                        self.fence_uncertain_modes();
                        ModeScan::Ground
                    }
                },
                ModeScan::Private {
                    value,
                    digits,
                    parameters,
                    modes,
                } => match byte {
                    0x1b => ModeScan::Escape {
                        string_terminator: false,
                    },
                    0x7f => ModeScan::Private {
                        value,
                        digits,
                        parameters,
                        modes,
                    },
                    0x18 | 0x1a => ModeScan::Ground,
                    0x00..=0x1f => ModeScan::Private {
                        value,
                        digits,
                        parameters,
                        modes,
                    },
                    digit if digit.is_ascii_digit() && digits < DIGIT_CAP => ModeScan::Private {
                        value: value * 10 + u32::from(digit - b'0'),
                        digits: digits + 1,
                        parameters,
                        modes,
                    },
                    b';' if parameters < PARAMETER_CAP => ModeScan::Private {
                        value: 0,
                        digits: 0,
                        parameters: parameters + 1,
                        modes: modes | Self::mode_bit(value),
                    },
                    final_byte @ (b'h' | b'l') => {
                        let modes = modes | Self::mode_bit(value);
                        let set = final_byte == b'h';
                        if modes & 1 != 0 {
                            self.application_cursor = set;
                        }
                        if modes & 2 != 0 {
                            self.alternate_screen = set;
                        }
                        if modes & 4 != 0 {
                            self.bracketed_paste = set;
                        }
                        if modes & 8 != 0 {
                            self.sync_output = set;
                        }
                        if modes != 0 {
                            self.bump_generation();
                            if self.alternate_screen || self.application_cursor || self.sync_output
                            {
                                self.outstanding = None;
                                self.snapshot = None;
                                self.safe_since_ready = false;
                                self.clean_from =
                                    self.clean_from.max(self.prompt_serial.saturating_add(1));
                            }
                        }
                        ModeScan::Ground
                    }
                    _ => {
                        self.fence_uncertain_modes();
                        ModeScan::Ground
                    }
                },
                ModeScan::String { osc } => match byte {
                    0x18 | 0x1a => ModeScan::Ground,
                    0x07 if osc => ModeScan::Ground,
                    0x1b => ModeScan::Escape {
                        string_terminator: true,
                    },
                    _ => ModeScan::String { osc },
                },
                ModeScan::Charset => match byte {
                    0x1b => ModeScan::Escape {
                        string_terminator: false,
                    },
                    0x7f => ModeScan::Charset,
                    0x18 | 0x1a => ModeScan::Ground,
                    0x00..=0x1f => ModeScan::Charset,
                    _ => ModeScan::Ground,
                },
            };
        }
    }

    fn set_modes(
        &mut self,
        alternate_screen: bool,
        application_cursor: bool,
        bracketed_paste: bool,
    ) {
        if (
            self.alternate_screen,
            self.application_cursor,
            self.bracketed_paste,
        ) != (alternate_screen, application_cursor, bracketed_paste)
        {
            self.alternate_screen = alternate_screen;
            self.application_cursor = application_cursor;
            self.bracketed_paste = bracketed_paste;
            self.bump_generation();
            if alternate_screen || application_cursor {
                self.outstanding = None;
                self.snapshot = None;
                self.safe_since_ready = false;
                self.clean_from = self.clean_from.max(self.prompt_serial.saturating_add(1));
            }
        }
        self.refresh_anchor();
    }

    fn history_spec(&self) -> Option<(u64, PathBuf, WorkspaceIdentity)> {
        self.eligible_epoch().and_then(|epoch| {
            self.history
                .is_none()
                .then(|| (epoch, self.data_dir.clone(), self.identity.clone()))
        })
    }

    fn editor_safe_epoch(&self) -> Option<u64> {
        let (live_enabled, _, _) = crate::history::policy_values();
        if !self.requested
            || !self.transport_ready
            || !self.enabled
            || !live_enabled
            || !self.focused
            || self.alternate_screen
            || self.application_cursor
            || self.sync_output
            || self.write_failed
            || self.ready_queued
            || self.pending_writes != 0
            || !self.safe_since_ready
            || self.ready_serial != Some(self.prompt_serial)
            || self.prompt_end_serial != Some(self.prompt_serial)
            || self.prompt_serial < self.clean_from
        {
            return None;
        }
        match self.lifecycle.as_ref()? {
            IntegrationState::Editable(metadata, _) if metadata.ready => {
                Some(metadata.prompt_epoch)
            }
            _ => None,
        }
    }

    fn input(
        &mut self,
        kind: UserInputKind,
        one_safe_key: bool,
        now: Instant,
    ) -> Option<ProbeItem> {
        self.refresh_anchor();
        let eligible_before = self.editor_safe_epoch().is_some();
        let previous_snapshot = self.snapshot.take();
        self.bump_generation();
        self.revision = self.revision.wrapping_add(1);
        match kind {
            UserInputKind::SafeEdit if one_safe_key && eligible_before => {
                let epoch = self.prompt_serial;
                let item = ProbeItem {
                    generation: self.generation,
                    epoch,
                    revision: self.revision,
                    foreign_sequence: self.foreign_sequence,
                    foreign_count: self.foreign_count,
                };
                let due = self.last_probe.map_or(now, |last| last + PROBE_INTERVAL);
                if now < due || self.outstanding.is_some() {
                    self.trailing_due = Some(due.max(now));
                    None
                } else {
                    self.scheduled = Some(item);
                    Some(item)
                }
            }
            UserInputKind::Enter if eligible_before => {
                if let Some(snapshot) = previous_snapshot
                    .filter(|snapshot| snapshot.revision + 1 == self.revision && snapshot.eligible)
                {
                    self.pending = Some(PendingHistory {
                        epoch: snapshot.epoch,
                        sequence: snapshot.sequence,
                        line: snapshot.line,
                        saw_command_start: false,
                        store_generation: snapshot.store_generation,
                        disk_generation: snapshot.disk_generation,
                        store: snapshot.store,
                    });
                } else {
                    self.pending = None;
                }
                self.outstanding = None;
                self.safe_since_ready = false;
                None
            }
            _ => {
                self.pending = None;
                self.outstanding = None;
                self.safe_since_ready = false;
                None
            }
        }
    }

    fn take_due_probe(&mut self, now: Instant) -> Option<ProbeItem> {
        if let Some((_, _, _, sent)) = self.outstanding {
            if now.saturating_duration_since(sent) > Duration::from_millis(500) {
                self.outstanding = None;
                self.clean_from = self.clean_from.max(self.prompt_serial.saturating_add(1));
                self.safe_since_ready = false;
                self.bump_generation();
            }
            return None;
        }
        let due = self.trailing_due?;
        if now < due || self.eligible_epoch().is_none() {
            return None;
        }
        self.trailing_due = None;
        let item = ProbeItem {
            generation: self.generation,
            epoch: self.prompt_serial,
            revision: self.revision,
            foreign_sequence: self.foreign_sequence,
            foreign_count: self.foreign_count,
        };
        self.scheduled = Some(item);
        Some(item)
    }

    fn admit_probe(&mut self, item: ProbeItem, now: Instant) -> bool {
        if self.scheduled != Some(item)
            || self.generation != item.generation
            || self.revision != item.revision
            || self.foreign_sequence != item.foreign_sequence
            || self.foreign_count != item.foreign_count
            || self.eligible_epoch() != Some(item.epoch)
        {
            if self.scheduled == Some(item) {
                self.scheduled = None;
            }
            return false;
        }
        self.scheduled = None;
        self.outstanding = Some((item.epoch, item.revision, item.generation, now));
        self.last_probe = Some(now);
        true
    }

    fn enqueue_write(&mut self) {
        self.pending_writes = self.pending_writes.saturating_add(1);
    }

    fn begin_write(&mut self, kind: UserInputKind, bytes: &[u8]) {
        self.pending_writes = self.pending_writes.saturating_sub(1);
        self.refresh_anchor();
        let d1_at_eligible = kind == UserInputKind::SafeEdit
            && is_d1_key(bytes)
            && self.editor_safe_epoch().is_some();
        if d1_at_eligible {
            return;
        }
        let mut count = 0u64;
        let mut last = None;
        for (at, byte) in bytes.iter().copied().enumerate() {
            if matches!(byte, b'\r' | b'\n' | 0x03 | 0x04 | 0x0f | 0x18)
                || (!self.attested && (byte < 0x20 || byte == 0x7f || byte >= 0x80))
            {
                count = count.saturating_add(1);
                last = Some(at);
            }
        }
        let tail = u64::from(last.is_none_or(|at| at + 1 < bytes.len()));
        let anchor = self
            .anchor_serial
            .unwrap_or(self.prompt_serial.max(self.clean_from));
        self.clean_from = self.clean_from.max(
            anchor
                .saturating_add(self.prompt_bytes)
                .saturating_add(count)
                .saturating_add(tail),
        );
        self.prompt_bytes = self.prompt_bytes.saturating_add(count);
        self.bump_generation();
        self.outstanding = None;
        self.snapshot = None;
        self.safe_since_ready = false;
    }

    fn foreign_input(&mut self, sequence: u64, count: u64, tail: bool) {
        if sequence <= self.foreign_sequence && count <= self.foreign_count {
            return;
        }
        let difference = count.saturating_sub(self.foreign_count);
        self.foreign_sequence = self.foreign_sequence.max(sequence);
        self.foreign_count = self.foreign_count.max(count);
        let anchor = self
            .anchor_serial
            .unwrap_or(self.prompt_serial.max(self.clean_from));
        self.clean_from = self.clean_from.max(
            anchor
                .saturating_add(self.prompt_bytes)
                .saturating_add(difference)
                .saturating_add(u64::from(tail)),
        );
        self.prompt_bytes = self.prompt_bytes.saturating_add(difference);
        self.outstanding = None;
        self.snapshot = None;
        self.safe_since_ready = false;
        self.bump_generation();
    }

    fn probe_deferred(&mut self, item: ProbeItem) {
        if self
            .outstanding
            .is_some_and(|(epoch, revision, generation, _)| {
                (epoch, revision, generation) == (item.epoch, item.revision, item.generation)
            })
        {
            self.outstanding = None;
            self.trailing_due = Some(Instant::now() + Duration::from_millis(10));
        }
    }

    fn probe_rejected(&mut self, _item: ProbeItem) {
        // A daemon rejection is an authoritative failure fence even if local lifecycle progress
        // has already made this particular request stale.
        self.write_failed();
    }

    fn relay_write_succeeded(&mut self, count: usize) {
        self.relay_written = self.relay_written.saturating_add(count as u64);
    }

    fn write_failed(&mut self) {
        self.outstanding = None;
        self.write_failed = true;
        self.anchor_serial = None;
        self.safe_since_ready = false;
        self.clean_from = self.clean_from.max(self.prompt_serial.saturating_add(1));
        self.bump_generation();
    }

    fn prompt_end(&mut self) {
        self.prompt_end_serial = Some(self.prompt_serial);
        self.refresh_anchor();
    }

    fn event(&mut self, event: IntegrationEvent, now: Instant) -> Option<PendingHistory> {
        if !self.enabled || !self.requested {
            return None;
        }
        if self.lifecycle.is_none() {
            let metadata = match &event {
                IntegrationEvent::Handshake(metadata) | IntegrationEvent::Snapshot(metadata) => {
                    metadata
                }
                _ => return None,
            };
            if self
                .expected_token
                .as_ref()
                .is_some_and(|token| token != &metadata.token)
            {
                return None;
            }
            self.lifecycle = Some(IntegrationState::awaiting(metadata.token.clone()));
        }
        let lifecycle = self.lifecycle.as_mut()?;
        if !lifecycle.apply(event.clone()) {
            return None;
        }
        match event {
            IntegrationEvent::Snapshot(metadata) => {
                self.prompt_serial = metadata.prompt_epoch;
                self.clean_from = self.clean_from.max(metadata.prompt_epoch.saturating_add(1));
                self.safe_since_ready = false;
                self.snapshot = None;
                self.bump_generation();
            }
            IntegrationEvent::Phase {
                phase: ShellPhase::Prompt,
                prompt_epoch,
                ..
            } => {
                self.prompt_serial = prompt_epoch;
                self.ready_serial = None;
                self.prompt_end_serial = None;
                self.ready_queued = true;
                self.safe_since_ready = true;
                self.write_failed = false;
                self.outstanding = None;
                self.snapshot = None;
                self.bump_generation();
                self.refresh_history = self.history.clone();
            }
            IntegrationEvent::Phase {
                phase: ShellPhase::Editable,
                ..
            } => {}
            IntegrationEvent::Phase {
                phase: ShellPhase::Executing,
                ..
            } => {
                self.outstanding = None;
                self.snapshot = None;
                self.safe_since_ready = false;
                self.bump_generation();
                if let Some(pending) = &mut self.pending {
                    pending.saw_command_start = true;
                }
            }
            IntegrationEvent::Phase {
                phase: ShellPhase::Suspended,
                ..
            } => {
                self.clean_from = self.clean_from.max(self.prompt_serial.saturating_add(1));
                self.outstanding = None;
                self.snapshot = None;
                self.safe_since_ready = false;
                self.bump_generation();
            }
            IntegrationEvent::Ready {
                prompt_epoch,
                safe,
                queued,
                ..
            } => {
                self.ready_queued = queued;
                self.attested = safe;
                if safe && !queued && prompt_epoch == self.prompt_serial {
                    self.ready_serial = Some(prompt_epoch);
                    self.safe_since_ready = true;
                    self.refresh_anchor();
                } else {
                    self.clean_from = self.clean_from.max(prompt_epoch.saturating_add(1));
                    self.safe_since_ready = false;
                }
            }
            IntegrationEvent::Report(report) => {
                let (epoch, revision, generation, sent) = self.outstanding.take()?;
                if report.prompt_epoch != epoch
                    || generation != self.generation
                    || now.saturating_duration_since(sent) > Duration::from_millis(500)
                {
                    return None;
                }
                self.accept_report(report, revision);
            }
            IntegrationEvent::History { ack, .. } => return self.accept_ack(ack),
            IntegrationEvent::ForeignInput {
                sequence,
                count,
                tail,
                ..
            } => {
                self.foreign_input(sequence, count, tail);
            }
            IntegrationEvent::Handshake(_) => {}
        }
        None
    }

    fn accept_report(&mut self, report: LineReport, revision: u64) {
        if revision != self.revision
            || !crate::history::eligible(&report.line)
            || report.privacy != Privacy::Eligible
        {
            self.snapshot = None;
            return;
        }
        let Some(store) = self.history.clone() else {
            self.snapshot = None;
            return;
        };
        self.snapshot = Some(Snapshot {
            epoch: report.prompt_epoch,
            sequence: report.sequence,
            revision,
            cursor: report.cursor,
            line: report.line,
            cwd: PathBuf::from(report.cwd),
            eligible: true,
            store_generation: store.generation(),
            disk_generation: store.disk_generation(),
            store,
        });
    }

    fn suggestion(&self) -> Option<(SuggestionIdentity, &str, String)> {
        let snapshot = self.snapshot.as_ref()?;
        if self.eligible_epoch() != Some(snapshot.epoch)
            || snapshot.revision != self.revision
            || snapshot.cursor != snapshot.line.len()
            || snapshot.line.is_empty()
            || snapshot.line.contains(['\r', '\n'])
        {
            return None;
        }
        let suffix = snapshot.store.newest_extension(&snapshot.line)?;
        Some((
            SuggestionIdentity {
                epoch: snapshot.epoch,
                sequence: snapshot.sequence,
                revision: snapshot.revision,
                store_generation: snapshot.store_generation,
            },
            &snapshot.line,
            suffix,
        ))
    }

    fn accept_ack(&mut self, ack: HistoryAck) -> Option<PendingHistory> {
        let pending = self.pending.take()?;
        (ack.added
            && pending.saw_command_start
            && ack.prompt_epoch == pending.epoch
            && ack.report_sequence == pending.sequence
            && pending.store.generation() == pending.store_generation
            && pending.store.disk_generation() == pending.disk_generation
            && crate::history::eligible(&pending.line))
        .then_some(pending)
    }

    fn suspend(&mut self, taint_next: bool) {
        self.bump_generation();
        self.outstanding = None;
        self.snapshot = None;
        self.pending = None;
        self.safe_since_ready = false;
        self.clean_from = self.clean_from.max(
            self.prompt_serial
                .saturating_add(u64::from(taint_next || self.prompt_serial > 0)),
        );
    }
}

type HostNameTurns = Mutex<HashMap<(usize, String), Weak<HostNameTurn>>>;

/// Frames terminal output delimited by DEC synchronized-output markers. `scan` holds only a
/// possible marker prefix; ordinary bytes move immediately to either a visible batch or `frame`.
#[derive(Default)]
struct SyncStream {
    active: bool,
    scan: Vec<u8>,
    frame: Vec<u8>,
    started: Option<Instant>,
    queries: CursorQueryTracker,
    graphics: crate::graphics::GraphicsState,
}

/// Incrementally recognizes DSR 6 across reads and synchronized-output timeout flushes.
#[derive(Default)]
struct CursorQueryTracker {
    matched: usize,
}

impl CursorQueryTracker {
    fn push(&mut self, byte: u8) -> bool {
        if byte == CURSOR_QUERY[self.matched] {
            self.matched += 1;
        } else {
            self.matched = usize::from(byte == CURSOR_QUERY[0]);
        }
        if self.matched == CURSOR_QUERY.len() {
            self.matched = 0;
            true
        } else {
            false
        }
    }
}

impl SyncStream {
    fn push(&mut self, bytes: &[u8], now: Instant) -> Vec<Vec<u8>> {
        self.scan.extend_from_slice(bytes);
        let mut visible = Vec::new();
        loop {
            if self.active {
                if let Some((at, marker)) = first_sync_marker(&self.scan) {
                    self.frame.extend(self.scan.drain(..at));
                    self.scan.drain(..marker.len());
                    if marker == CURSOR_QUERY {
                        self.frame.extend_from_slice(CURSOR_QUERY);
                        if !self.frame.is_empty() {
                            visible.push(std::mem::take(&mut self.frame));
                        }
                        self.started = Some(now);
                    } else {
                        if !self.frame.is_empty() {
                            visible.push(std::mem::take(&mut self.frame));
                        }
                        self.active = false;
                        self.started = None;
                    }
                    self.flush_oversized(now, &mut visible);
                    continue;
                }
                let keep = partial_marker_suffix(&self.scan, &[SYNC_END, CURSOR_QUERY]);
                let ready = self.scan.len() - keep;
                self.frame.extend(self.scan.drain(..ready));
                self.flush_oversized(now, &mut visible);
                break;
            }

            if let Some(at) = find_bytes(&self.scan, SYNC_START) {
                if at > 0 {
                    visible.push(self.scan.drain(..at).collect());
                }
                self.scan.drain(..SYNC_START.len());
                self.active = true;
                self.started = Some(now);
                continue;
            }
            let keep = partial_marker_suffix(&self.scan, &[SYNC_START, CURSOR_QUERY]);
            let ready = self.scan.len() - keep;
            if ready > 0 {
                visible.push(self.scan.drain(..ready).collect());
            }
            break;
        }
        if !self.active {
            if self.scan.is_empty() {
                self.started = None;
            } else {
                self.started.get_or_insert(now);
            }
        }
        visible
    }

    fn flush_oversized(&mut self, now: Instant, visible: &mut Vec<Vec<u8>>) {
        while self.frame.len() >= SYNC_LIMIT {
            let rest = self.frame.split_off(SYNC_LIMIT);
            visible.push(std::mem::replace(&mut self.frame, rest));
            self.started = Some(now);
        }
    }

    fn flush_stale(&mut self, now: Instant) -> Option<Vec<u8>> {
        let stale = self
            .started
            .is_some_and(|started| now.saturating_duration_since(started) >= SYNC_TIMEOUT);
        stale
            .then(|| self.flush_all())
            .filter(|bytes| !bytes.is_empty())
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        let bytes = self.flush_all();
        (!bytes.is_empty()).then_some(bytes)
    }

    fn flush_all(&mut self) -> Vec<u8> {
        self.active = false;
        self.started = None;
        self.frame.append(&mut self.scan);
        std::mem::take(&mut self.frame)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn find_bytes(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes
        .windows(needle.len())
        .position(|window| window == needle)
}

fn first_sync_marker(bytes: &[u8]) -> Option<(usize, &'static [u8])> {
    [SYNC_END, CURSOR_QUERY]
        .into_iter()
        .filter_map(|marker| find_bytes(bytes, marker).map(|at| (at, marker)))
        .min_by_key(|(at, _)| *at)
}

fn partial_marker_suffix(bytes: &[u8], markers: &[&[u8]]) -> usize {
    let most = markers
        .iter()
        .map(|marker| marker.len().saturating_sub(1))
        .max()
        .unwrap_or(0)
        .min(bytes.len());
    (1..=most)
        .rev()
        .find(|&len| {
            let suffix = &bytes[bytes.len() - len..];
            markers
                .iter()
                .any(|marker| len < marker.len() && marker.starts_with(suffix))
        })
        .unwrap_or(0)
}

/// Turns for one `(connection, session name)` have two states. Enqueuing and dropping jobs only
/// change `waiting`:
/// - `Idle`: no worker owns the name; only the front job's worker changes it to `Running`.
/// - `Running(id)`: that worker owns one attach request or one whole cleanup; only its guard
///   changes it back to `Idle`. A live attachment owns no turn.
struct HostNameTurnState {
    phase: HostNameTurnPhase,
    next: u64,
    waiting: VecDeque<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostNameTurnPhase {
    Idle,
    Running(u64),
}

struct HostNameTurn {
    state: Mutex<HostNameTurnState>,
    changed: Condvar,
}

struct HostNameJob {
    turn: Arc<HostNameTurn>,
    id: Option<u64>,
}

struct HostNameGuard {
    turn: Arc<HostNameTurn>,
    id: u64,
}

/// Attachments and cleanups of one name take turns, but live attachments do not hold one.
static HOST_NAME_TURNS: OnceLock<HostNameTurns> = OnceLock::new();

/// Rows and columns of a terminal.
pub type Size = (u16, u16);

/// Raises both dimensions to at least one cell.
pub fn clamp_size((rows, cols): Size) -> Size {
    (rows.max(1), cols.max(1))
}

pub use robotou_server::default_shell;

/// A short name for a shell program, such as `bash` for `/usr/bin/bash`.
pub fn shell_name(program: &str) -> String {
    Path::new(program)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "shell".into())
}

/// The screen of a session, with what its program asked to copy.
pub type Parser = vt100::Parser<Copies>;

/// Most text one copy from a program may hold; a longer one is dropped.
const MAX_COPY: usize = 1 << 20;

/// Text the program in a session asked to put on the clipboard with OSC 52 (as Claude Code,
/// tmux and vim do), not yet taken by the pane.
#[derive(Default)]
pub struct Copies {
    clipboard: Vec<String>,
    agent: robotou_server::agent_screen::AgentScreen,
}

impl AsMut<robotou_server::agent_screen::AgentScreen> for Copies {
    fn as_mut(&mut self) -> &mut robotou_server::agent_screen::AgentScreen {
        &mut self.agent
    }
}

impl vt100::Callbacks for Copies {
    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]]) {
        self.agent.unhandled_osc(screen, params);
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        use base64::Engine as _;
        if data.len() > MAX_COPY.div_ceil(3) * 4 {
            return;
        }
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return;
        };
        if let Ok(text) = String::from_utf8(bytes) {
            if !text.is_empty() {
                self.clipboard.push(text);
            }
        }
    }
}

/// Locks a parser, recovering from a poisoned lock (the parser state is still usable).
pub fn lock(parser: &Mutex<Parser>) -> MutexGuard<'_, Parser> {
    parser.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sync_lock(sync: &Mutex<SyncStream>) -> MutexGuard<'_, SyncStream> {
    sync.lock().unwrap_or_else(PoisonError::into_inner)
}

fn probe_lock(integration: &Mutex<ProbeState>) -> MutexGuard<'_, ProbeState> {
    integration.lock().unwrap_or_else(PoisonError::into_inner)
}

fn attach_history_if_unchanged(
    integration: &Mutex<ProbeState>,
    spec: (u64, PathBuf, WorkspaceIdentity),
    now: Instant,
) {
    let (epoch, data_dir, identity) = spec;
    let history = WorkspaceHistory::open(&data_dir, identity.clone());
    let mut state = probe_lock(integration);
    if state.history.is_none()
        && state.eligible_epoch() == Some(epoch)
        && state.prompt_serial == epoch
        && state.data_dir == data_dir
        && state.identity == identity
    {
        state.history = Some(history);
        state.trailing_due = Some(now);
    }
}

/// Returns whether visible parser state was updated and any cursor-query answers to send back.
fn process_output(
    parser: &Mutex<Parser>,
    sync: &Mutex<SyncStream>,
    bytes: &[u8],
    now: Instant,
) -> (bool, Vec<u8>) {
    if robotou_core::graphics::cell_size().is_none() || !sync_lock(sync).graphics.needs_scan(bytes)
    {
        return process_text_output(parser, sync, bytes, now);
    }
    let parts = sync_lock(sync).graphics.scan(bytes);
    let mut changed = false;
    let mut answers = Vec::new();
    for part in parts {
        match part {
            crate::graphics::StreamPart::Bytes(bytes) => {
                let (part_changed, part_answers) = process_text_output(parser, sync, &bytes, now);
                changed |= part_changed;
                answers.extend(part_answers);
            }
            crate::graphics::StreamPart::Command(command) => {
                let mut sync = sync_lock(sync);
                let parser = lock(parser);
                answers.extend(sync.graphics.command(&parser, &command));
                changed = true;
            }
        }
    }
    (changed, answers)
}

fn process_text_output(
    parser: &Mutex<Parser>,
    sync: &Mutex<SyncStream>,
    bytes: &[u8],
    now: Instant,
) -> (bool, Vec<u8>) {
    let mut sync = sync_lock(sync);
    sync.graphics.observe(bytes);
    let batches = sync.push(bytes, now);
    process_visible_locked(&mut lock(parser), &mut sync.queries, batches)
}

fn process_shell_output(
    parser: &Mutex<Parser>,
    sync: &Mutex<SyncStream>,
    integration: &Mutex<ProbeState>,
    bytes: &[u8],
    now: Instant,
) -> (bool, Vec<u8>) {
    if robotou_core::graphics::cell_size().is_none() || !sync_lock(sync).graphics.needs_scan(bytes)
    {
        let result = process_shell_text(parser, sync, integration, bytes, now);
        update_probe_modes(parser, integration);
        return result;
    }
    let stream = sync_lock(sync).graphics.scan(bytes);
    let mut changed = false;
    let mut answers = Vec::new();
    for item in stream {
        match item {
            crate::graphics::StreamPart::Bytes(bytes) => {
                let (part_changed, part_answers) =
                    process_shell_text(parser, sync, integration, &bytes, now);
                changed |= part_changed;
                answers.extend(part_answers);
            }
            crate::graphics::StreamPart::Command(command) => {
                let mut sync = sync_lock(sync);
                let parser = lock(parser);
                answers.extend(sync.graphics.command(&parser, &command));
                changed = true;
            }
        }
    }
    update_probe_modes(parser, integration);
    (changed, answers)
}

fn process_shell_text(
    parser: &Mutex<Parser>,
    sync: &Mutex<SyncStream>,
    integration: &Mutex<ProbeState>,
    bytes: &[u8],
    now: Instant,
) -> (bool, Vec<u8>) {
    let mut parts = Vec::new();
    {
        let mut state = probe_lock(integration);
        state.scan_modes(bytes);
        state.decoder.push_parts(bytes, &mut parts);
    }
    let mut changed = false;
    let mut answers = Vec::new();
    for part in parts {
        match part {
            OscPart::Bytes(bytes) => {
                let (part_changed, part_answers) = process_text_output(parser, sync, &bytes, now);
                changed |= part_changed;
                answers.extend(part_answers);
            }
            OscPart::PromptEnd(bytes) => {
                let (part_changed, part_answers) = process_text_output(parser, sync, &bytes, now);
                changed |= part_changed;
                answers.extend(part_answers);
                let spec = {
                    let mut state = probe_lock(integration);
                    state.prompt_end();
                    state.history_spec()
                };
                if let Some(spec) = spec {
                    attach_history_if_unchanged(integration, spec, now);
                }
            }
            OscPart::CommandStart(bytes) => {
                {
                    let mut state = probe_lock(integration);
                    if let Some(lifecycle) = &mut state.lifecycle {
                        let _ = lifecycle.command_started();
                    }
                    state.bump_generation();
                    state.outstanding = None;
                    state.snapshot = None;
                    state.safe_since_ready = false;
                    state.clean_from = state.clean_from.max(state.prompt_serial.saturating_add(1));
                    if let Some(pending) = &mut state.pending {
                        pending.saw_command_start = true;
                    }
                }
                let (part_changed, part_answers) = process_text_output(parser, sync, &bytes, now);
                changed |= part_changed;
                answers.extend(part_answers);
            }
            OscPart::Event(event) => {
                let (commit, refresh, history_spec) = {
                    let mut state = probe_lock(integration);
                    let commit = state.event(event, now);
                    (commit, state.refresh_history.take(), state.history_spec())
                };
                if let Some(history) = refresh {
                    history.refresh();
                }
                if let Some(spec) = history_spec {
                    attach_history_if_unchanged(integration, spec, now);
                }
                if let Some(pending) = commit {
                    pending.store.commit(
                        pending.line,
                        pending.store_generation,
                        pending.disk_generation,
                    );
                }
            }
        }
    }
    (changed, answers)
}

fn previous_screen_cell(
    screen: &vt100::Screen,
    row: &mut u16,
    col: &mut u16,
) -> Option<(u16, u16)> {
    if *col > 0 {
        *col -= 1;
        return Some((*row, *col));
    }
    if *row == 0 || !screen.row_wrapped(*row - 1) {
        return None;
    }
    *row -= 1;
    *col = screen.size().1.get();
    *col -= 1;
    Some((*row, *col))
}

fn presentation_agrees(screen: &vt100::Screen, line: &str, cursor: (u16, u16)) -> bool {
    let (mut row, mut col) = cursor;
    for cluster in crate::view::clusters(line).into_iter().rev() {
        match robotou_core::cells::width(cluster) {
            1 => {
                let Some(at) = previous_screen_cell(screen, &mut row, &mut col) else {
                    return false;
                };
                let Some(cell) = screen.cell(at.0, at.1) else {
                    return false;
                };
                if cell.is_wide_continuation() || cell.contents() != cluster {
                    return false;
                }
            }
            2 => {
                let Some(tail) = previous_screen_cell(screen, &mut row, &mut col) else {
                    return false;
                };
                if !screen
                    .cell(tail.0, tail.1)
                    .is_some_and(|cell| cell.is_wide_continuation())
                {
                    return false;
                }
                let Some(lead) = previous_screen_cell(screen, &mut row, &mut col) else {
                    return false;
                };
                let Some(cell) = screen.cell(lead.0, lead.1) else {
                    return false;
                };
                if !cell.is_wide() || cell.contents() != cluster {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn safe_ghost_prefix(
    screen: &vt100::Screen,
    suffix: &str,
    cursor: (u16, u16),
    width: u16,
) -> String {
    if cursor.1 >= width {
        return String::new();
    }
    let mut shown = String::new();
    let mut col = cursor.1;
    for cluster in crate::view::clusters(suffix) {
        let cluster_width = robotou_core::cells::width(cluster) as u16;
        if cluster_width == 0 || col.saturating_add(cluster_width) > width {
            break;
        }
        let safe = (col..col + cluster_width).all(|at| {
            screen.cell(cursor.0, at).is_some_and(|cell| {
                !cell.has_contents() && !cell.is_wide() && !cell.is_wide_continuation()
            })
        });
        if !safe {
            break;
        }
        shown.push_str(cluster);
        col += cluster_width;
    }
    shown
}

fn displayed_suggestion(
    state: &ProbeState,
    screen: &vt100::Screen,
    size: Size,
) -> Option<DisplayedSuggestion> {
    if screen.hide_cursor() || screen.scrollback() != 0 {
        return None;
    }
    let cursor = screen.cursor_position();
    if cursor.0 >= size.0 || cursor.1 >= size.1 {
        return None;
    }
    let (identity, line, suffix) = state.suggestion()?;
    if !presentation_agrees(screen, line, cursor) {
        return None;
    }
    let shown = safe_ghost_prefix(screen, &suffix, cursor, size.1);
    if shown.is_empty() {
        return None;
    }
    Some(DisplayedSuggestion {
        identity,
        suffix,
        shown,
        cursor,
    })
}

fn update_probe_modes(parser: &Mutex<Parser>, integration: &Mutex<ProbeState>) {
    let modes = {
        let parser = lock(parser);
        let screen = parser.screen();
        (
            screen.alternate_screen(),
            screen.application_cursor(),
            screen.bracketed_paste(),
        )
    };
    probe_lock(integration).set_modes(modes.0, modes.1, modes.2);
}

fn finish_output(parser: &Mutex<Parser>, sync: &Mutex<SyncStream>) -> (bool, Vec<u8>) {
    let mut sync = sync_lock(sync);
    let batches = sync.finish().into_iter().collect();
    process_visible_locked(&mut lock(parser), &mut sync.queries, batches)
}

fn flush_stale_output(
    parser: &Mutex<Parser>,
    sync: &Mutex<SyncStream>,
    now: Instant,
) -> (bool, Vec<u8>) {
    let mut sync = sync_lock(sync);
    let batches = sync.flush_stale(now).into_iter().collect();
    process_visible_locked(&mut lock(parser), &mut sync.queries, batches)
}

fn process_visible_locked(
    parser: &mut Parser,
    queries: &mut CursorQueryTracker,
    batches: Vec<Vec<u8>>,
) -> (bool, Vec<u8>) {
    if batches.is_empty() {
        return (false, Vec::new());
    }
    let mut answers = Vec::new();
    for bytes in batches {
        answers.extend(feed_with_queries(parser, queries, &bytes));
    }
    (true, answers)
}

fn feed_with_queries(
    parser: &mut Parser,
    queries: &mut CursorQueryTracker,
    bytes: &[u8],
) -> Vec<u8> {
    let mut answers = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if queries.push(*byte) {
            robotou_server::agent_screen::process(parser, &bytes[start..=index]);
            start = index + 1;
            let (row, col) = parser.screen().cursor_position();
            answers.extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
        }
    }
    robotou_server::agent_screen::process(parser, &bytes[start..]);
    answers
}

fn finish_output_locked(sync: &mut SyncStream, parser: &mut Parser) -> (bool, Vec<u8>) {
    let batches = sync.finish().into_iter().collect();
    process_visible_locked(parser, &mut sync.queries, batches)
}

fn parser_size(parser: &Parser) -> Size {
    let (rows, cols) = parser.screen().size();
    (rows.get(), cols.get())
}

fn set_parser_size(parser: &mut Parser, size: Size) -> bool {
    if parser_size(parser) == size {
        return false;
    }
    parser.set_size(nonzero(size.0), nonzero(size.1));
    true
}

pub(crate) fn new_parser(size: Size) -> Parser {
    vt100::Parser::new_with_callbacks(
        nonzero(size.0),
        nonzero(size.1),
        SCROLLBACK,
        Copies::default(),
    )
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

fn pty_size((rows, cols): Size) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

type KeptProbeSender = std::sync::mpsc::Sender<(ProbeItem, u64)>;
type SharedKeptProbeSender = Arc<Mutex<Option<KeptProbeSender>>>;

const fn kept_integration_requested(requested: bool) -> bool {
    requested && !cfg!(windows)
}

pub(crate) struct KeptSpawn {
    pub(crate) session: String,
    pub(crate) attachment: Option<u64>,
    pub(crate) integration_requested: bool,
}

fn kept_probe_configuration(
    requested: bool,
    session: String,
    attachment: Option<u64>,
) -> (bool, Option<(String, Option<u64>)>) {
    let requested = kept_integration_requested(requested);
    let probe = requested.then_some((session, attachment));
    (requested, probe)
}

struct KeptProbe {
    tx: SharedKeptProbeSender,
    watch: Arc<Mutex<Option<robotou_server::client::Channel>>>,
    client: Arc<Mutex<Option<robotou_server::client::Client>>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for KeptProbe {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(client) = self
            .client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            client.shutdown();
        }
        self.watch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

fn spawn_kept_probe(
    session: String,
    attachment: Option<u64>,
    integration: Arc<Mutex<ProbeState>>,
) -> KeptProbe {
    let tx = Arc::new(Mutex::new(None));
    let watch = Arc::new(Mutex::new(None));
    let client_slot = Arc::new(Mutex::new(None));
    let cancelled = Arc::new(AtomicBool::new(false));
    let Some(attachment) = attachment else {
        return KeptProbe {
            tx,
            watch,
            client: client_slot,
            cancelled,
        };
    };
    let worker_tx = Arc::clone(&tx);
    let worker_watch = Arc::clone(&watch);
    let worker_client_slot = Arc::clone(&client_slot);
    let worker_cancelled = Arc::clone(&cancelled);
    let worker_integration = Arc::clone(&integration);
    let _ = std::thread::Builder::new()
        .name("robotou-kept-probe-connect".into())
        .spawn(move || {
            let mut delay = Duration::from_millis(10);
            let connected = (0..100).find_map(|_| {
                if worker_cancelled.load(Ordering::Acquire) {
                    return None;
                }
                let result = crate::kept::probe_client().and_then(|client| {
                    client
                        .probe_watch(&session, attachment)
                        .ok()
                        .map(|opened| (client, opened))
                });
                if result.is_none() {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_millis(250));
                }
                result
            });
            let Some((client, (channel, sequence, count))) = connected else {
                return;
            };
            *worker_client_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(client.clone());
            if worker_cancelled.load(Ordering::Acquire) {
                client.shutdown();
                return;
            }
            probe_lock(&worker_integration).foreign_input(sequence, count, true);
            *worker_watch.lock().unwrap_or_else(PoisonError::into_inner) = Some(channel.clone());

            let (probe_tx, probe_rx) = std::sync::mpsc::channel::<(ProbeItem, u64)>();
            *worker_tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(probe_tx);
            {
                let mut state = probe_lock(&worker_integration);
                state.transport_ready = true;
                state.bump_generation();
                state.refresh_anchor();
            }

            let probe_session = session.clone();
            let probe_integration = Arc::clone(&worker_integration);
            let probe_cancelled = Arc::clone(&worker_cancelled);
            let probe_client = client.clone();
            let probe_thread = std::thread::Builder::new()
                .name("robotou-kept-probes".into())
                .spawn(move || {
                    while !probe_cancelled.load(Ordering::Acquire) {
                        let Ok((item, written_bytes)) = probe_rx.recv() else {
                            break;
                        };
                        let verdict = probe_client.probe(
                            &probe_session,
                            attachment,
                            written_bytes,
                            item.foreign_sequence,
                            item.foreign_count,
                            REPORT_PROBE,
                        );
                        let mut state = probe_lock(&probe_integration);
                        match verdict {
                            Ok(robotou_server::proto::ProbeVerdict::Written) => {}
                            Ok(robotou_server::proto::ProbeVerdict::Deferred) => {
                                state.probe_deferred(item);
                            }
                            Ok(robotou_server::proto::ProbeVerdict::Rejected) | Err(_) => {
                                state.probe_rejected(item);
                            }
                        }
                    }
                });

            let mut decoder = OscDecoder::default();
            loop {
                if worker_cancelled.load(Ordering::Acquire) {
                    break;
                }
                match channel.recv() {
                    Ok(Some(robotou_server::client::ChannelEvent::Data(bytes))) => {
                        let mut parts = Vec::new();
                        decoder.push_parts(&bytes, &mut parts);
                        for part in parts {
                            if let OscPart::Event(IntegrationEvent::ForeignInput {
                                sequence,
                                count,
                                tail,
                                ..
                            }) = part
                            {
                                probe_lock(&worker_integration)
                                    .foreign_input(sequence, count, tail);
                            }
                        }
                    }
                    Ok(Some(robotou_server::client::ChannelEvent::Closed(_)) | None) | Err(_) => {
                        if !worker_cancelled.load(Ordering::Acquire) {
                            probe_lock(&worker_integration).write_failed();
                        }
                        break;
                    }
                }
            }
            worker_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            drop(probe_thread);
            worker_client_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        });
    KeptProbe {
        tx,
        watch,
        client: client_slot,
        cancelled,
    }
}

enum ProbeTransport {
    Direct,
    Kept(KeptProbe),
}

enum LocalWrite {
    User {
        bytes: Vec<u8>,
        kind: UserInputKind,
    },
    Reply(Vec<u8>),
    Probe(ProbeItem),
    #[cfg(test)]
    Barrier(std::sync::mpsc::Sender<()>),
}

fn spawn_local_writer(
    mut writer: Box<dyn Write + Send>,
    integration: Arc<Mutex<ProbeState>>,
    transport: ProbeTransport,
) -> std::sync::mpsc::Sender<LocalWrite> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("robotou-terminal-writer".into())
        .spawn(move || {
            while let Ok(item) = rx.recv() {
                match item {
                    LocalWrite::User { bytes, kind } => {
                        {
                            let mut state = probe_lock(&integration);
                            state.begin_write(kind, &bytes);
                        }
                        if let Err(error) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                            tracing::debug!("terminal write failed: {error}");
                            probe_lock(&integration).write_failed();
                        } else if matches!(transport, ProbeTransport::Kept(_)) {
                            probe_lock(&integration).relay_write_succeeded(bytes.len());
                        }
                    }
                    LocalWrite::Reply(bytes) => {
                        {
                            let mut state = probe_lock(&integration);
                            state.begin_write(UserInputKind::Programmatic, &bytes);
                        }
                        if let Err(error) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                            tracing::debug!("terminal reply write failed: {error}");
                            probe_lock(&integration).write_failed();
                        } else if matches!(transport, ProbeTransport::Kept(_)) {
                            probe_lock(&integration).relay_write_succeeded(bytes.len());
                        }
                    }
                    #[cfg(test)]
                    LocalWrite::Barrier(done) => {
                        let _ = done.send(());
                    }
                    LocalWrite::Probe(item) => match &transport {
                        ProbeTransport::Direct => {
                            let mut state = probe_lock(&integration);
                            if !state.admit_probe(item, Instant::now()) {
                                continue;
                            }
                            if let Err(error) =
                                writer.write_all(REPORT_PROBE).and_then(|()| writer.flush())
                            {
                                tracing::debug!("terminal probe write failed: {error}");
                                state.write_failed();
                            }
                        }
                        ProbeTransport::Kept(probe) => {
                            let sender = probe
                                .tx
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .clone();
                            let Some(sender) = sender else {
                                continue;
                            };
                            let mut state = probe_lock(&integration);
                            if !state.admit_probe(item, Instant::now()) {
                                continue;
                            }
                            let written = state.relay_written;
                            drop(state);
                            if sender.send((item, written)).is_err() {
                                probe_lock(&integration).probe_rejected(item);
                            }
                        }
                    },
                }
            }
        })
        .expect("terminal writer thread");
    tx
}

/// The live part of a session: the PTY master, its writer and the child process.
struct Pty {
    master: Box<dyn MasterPty + Send>,
    input: std::sync::mpsc::Sender<LocalWrite>,
    child: Box<dyn Child + Send + Sync>,
}

/// Work that changes one attachment. The worker takes these in order.
enum HostOperation {
    Input {
        target: HostTarget,
        bytes: Vec<u8>,
        kind: UserInputKind,
    },
    Resize {
        target: HostTarget,
        size: Size,
    },
    Close(HostCleanup),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostTarget {
    /// Input kept until the first attachment succeeds.
    First,
    /// A resize made while an attachment is being opened.
    Pending,
    Attachment(u64),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HostClose {
    /// A closed tab detaches an attachment, but ends a session a late attachment just made.
    Normal,
    /// Leaving robotou deliberately keeps even a session made by a late attachment.
    Preserve,
    /// Quit and an explicit end stop the session on the host.
    Kill,
}

struct HostCleanup {
    mode: HostClose,
    turn: Option<HostNameJob>,
}

struct HostAttach {
    id: u64,
    client: robotou_server::Client,
    size: Size,
    turn: HostNameJob,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostPhase {
    Waiting,
    Connecting { id: u64 },
    Attached(u64),
    Closed,
}

pub(crate) enum HostEvent {
    Attached,
    AttachFailed { connection: bool, error: String },
}

struct HostState {
    phase: HostPhase,
    attach: Option<HostAttach>,
    operations: VecDeque<HostOperation>,
    input_bytes: usize,
    current_size: Size,
    next_attachment: u64,
    ever_attached: bool,
    snapshot_pending: bool,
    deferred_resize: bool,
    legacy_snapshot_since: Option<Instant>,
    closing: Option<HostClose>,
    close_deadline: Option<Instant>,
    close_stall: Option<Duration>,
    last_progress: Instant,
    name_turn: Option<Arc<HostNameTurn>>,
    worker: Option<u64>,
    done: bool,
    events: VecDeque<HostEvent>,
}

struct HostShared {
    session: String,
    // A borrowed shell is never created, killed or reconnected by name alone.
    instance: Option<String>,
    workspace_root: Option<String>,
    dir: String,
    state: Mutex<HostState>,
    changed: Condvar,
    parser: Arc<Mutex<Parser>>,
    sync: Arc<Mutex<SyncStream>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    ended: Arc<Mutex<Option<u32>>>,
    integration: Arc<Mutex<ProbeState>>,
    /// Another robotou took the session for itself: not to be shown again on its own.
    detached: Arc<AtomicBool>,
}

/// The live part of a session on the host. Its worker owns every blocking write.
struct OnHost {
    shared: Arc<HostShared>,
    dialer: HostDialer,
}

/// A shell (or a detached stand-in) with its screen and state.
pub struct TermSession {
    pub(crate) tab_id: u64,
    /// Name shown on the sub-tab.
    pub name: String,
    pub(crate) scroll_content: robotou_core::scrollbar::ScrollContent,
    /// Directory the session was started in.
    pub cwd: PathBuf,
    pty: Option<Pty>,
    device: Option<device::Link>,
    #[cfg(test)]
    test_input: Option<std::sync::mpsc::Sender<LocalWrite>>,
    host: Option<OnHost>,
    parser: Arc<Mutex<Parser>>,
    sync: Arc<Mutex<SyncStream>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    size: Size,
    /// Output arrived while the session was not shown; cleared when it is shown.
    pub(crate) unread: bool,
    /// Bytes written to a detached session, kept for tests.
    unsent: Vec<u8>,
    /// How the child ended, once it has been reaped.
    status: Option<portable_pty::ExitStatus>,
    integration: Arc<Mutex<ProbeState>>,
    /// Set for a session that is started again after a lost connection (a remote terminal).
    pub relaunch: Option<crate::relaunch::Relaunch>,
    /// The local session its shell is kept in (see [`crate::kept`]).
    pub kept: Option<String>,
}

static NEXT_TAB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl TermSession {
    /// Starts `program` in a new PTY of `size`, in `cwd`.
    pub fn spawn(name: &str, cwd: &Path, size: Size, program: &str) -> Result<TermSession> {
        Self::spawn_configured(name, cwd, cwd, size, program, true, &[])
    }

    pub fn spawn_configured(
        name: &str,
        cwd: &Path,
        history_root: &Path,
        size: Size,
        program: &str,
        suggestions: bool,
        history_exclude: &[String],
    ) -> Result<TermSession> {
        let data_dir = robotou_core::config::data_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("robotou"));
        let plan = robotou_server::shell_launch::ShellLaunch::plan(
            robotou_server::shell_launch::ShellLaunchOptions {
                shell: program,
                data_dir: &data_dir,
                integration: suggestions,
                load_bash_completion: true,
                history_exclude,
            },
        );
        let token = plan
            .integration
            .as_ref()
            .ok()
            .map(|integration| integration.token.clone());
        TermSession::spawn_argv_with_host_env_integration(
            name,
            cwd,
            history_root,
            size,
            &plan.program,
            &plan.args,
            None,
            &plan.env,
            token,
            plan.integration.is_ok(),
            None,
        )
    }

    /// Starts `program` with `args` in a new PTY of `size`, in `cwd`.
    pub fn spawn_argv(
        name: &str,
        cwd: &Path,
        size: Size,
        program: &str,
        args: &[String],
    ) -> Result<TermSession> {
        TermSession::spawn_argv_with_host(name, cwd, size, program, args, None)
    }

    pub(crate) fn spawn_argv_with_host(
        name: &str,
        cwd: &Path,
        size: Size,
        program: &str,
        args: &[String],
        host: Option<&HostDialer>,
    ) -> Result<TermSession> {
        let requested = args.iter().any(|arg| arg == "--robotou-shell-integration");
        TermSession::spawn_argv_with_host_env_integration(
            name,
            cwd,
            cwd,
            size,
            program,
            args,
            host,
            &std::collections::BTreeMap::new(),
            None,
            requested,
            None,
        )
    }

    pub(crate) fn spawn_kept_argv(
        name: &str,
        cwd: &Path,
        size: Size,
        program: &str,
        args: &[String],
        kept: KeptSpawn,
    ) -> Result<TermSession> {
        let (integration_requested, kept_probe) =
            kept_probe_configuration(kept.integration_requested, kept.session, kept.attachment);
        TermSession::spawn_argv_with_host_env_integration(
            name,
            cwd,
            cwd,
            size,
            program,
            args,
            None,
            &std::collections::BTreeMap::new(),
            None,
            integration_requested,
            kept_probe,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_argv_with_host_env_integration(
        name: &str,
        cwd: &Path,
        history_root: &Path,
        size: Size,
        program: &str,
        args: &[String],
        host: Option<&HostDialer>,
        env: &std::collections::BTreeMap<String, String>,
        token: Option<LaunchToken>,
        integration_requested: bool,
        kept_probe: Option<(String, Option<u64>)>,
    ) -> Result<TermSession> {
        if program == HOST_PROGRAM {
            return TermSession::on_host(name, cwd, size, args, host.cloned(), None);
        }
        let size = clamp_size(size);
        let pair = native_pty_system()
            .openpty(pty_size(size))
            .with_context(|| t!("cannot open a pseudo terminal"))?;
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        if cwd.is_dir() {
            cmd.cwd(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        for (key, value) in env {
            cmd.env(key, value);
        }
        // robotou may itself run inside tmux, but what runs in this terminal does not.
        cmd.env_remove("TMUX");
        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| t!("cannot start {program}", program))?;
        // The parent must not keep the slave open, or the reader never sees the end of output.
        drop(pair.slave);
        let reader = pair
            .master
            .try_clone_reader()
            .with_context(|| t!("cannot read from the terminal"))?;
        let writer = pair
            .master
            .take_writer()
            .with_context(|| t!("cannot write to the terminal"))?;

        let parser = Arc::new(Mutex::new(new_parser(size)));
        let sync = Arc::new(Mutex::new(SyncStream::default()));
        let dirty = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));
        let data_dir = robotou_core::config::data_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("robotou"));
        let kept_transport = kept_probe.is_some();
        let mut probe_state = ProbeState::new(
            integration_requested,
            token,
            data_dir,
            WorkspaceIdentity::local(history_root, "bash"),
        );
        if kept_transport {
            probe_state.transport_ready = false;
        }
        let integration = Arc::new(Mutex::new(probe_state));
        let transport = kept_probe.map_or(ProbeTransport::Direct, |(session, attachment)| {
            ProbeTransport::Kept(spawn_kept_probe(
                session,
                attachment,
                Arc::clone(&integration),
            ))
        });
        let input = spawn_local_writer(writer, Arc::clone(&integration), transport);
        spawn_reader(
            reader,
            input.clone(),
            Arc::clone(&parser),
            Arc::clone(&sync),
            Arc::clone(&dirty),
            Arc::clone(&exited),
            Arc::clone(&integration),
        );
        Ok(TermSession {
            tab_id: NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            cwd: cwd.to_path_buf(),
            device: None,
            pty: Some(Pty {
                master: pair.master,
                input,
                child,
            }),
            #[cfg(test)]
            test_input: None,
            host: None,
            parser,
            sync,
            dirty,
            exited,
            size,
            unread: false,
            unsent: Vec::new(),
            status: None,
            integration,
            relaunch: None,
            kept: None,
        })
    }

    /// The session `args[0]` on the host, made in `args[1]` when it is not there, shown through
    /// the host's server (see [`use_host`]). The attachment itself runs on its worker.
    pub(crate) fn on_host(
        name: &str,
        cwd: &Path,
        size: Size,
        args: &[String],
        host: Option<HostDialer>,
        instance: Option<String>,
    ) -> Result<TermSession> {
        let [session, dir, rest @ ..] = args else {
            anyhow::bail!("{HOST_PROGRAM} needs a session name and a folder");
        };
        let location = rest.first().map_or("remote", String::as_str);
        let dialer = match host {
            Some(dialer) => dialer,
            None => HOST
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or_else(|| anyhow::anyhow!(t!("no connection to the host's robotou server")))?,
        };
        let size = clamp_size(size);
        let parser = Arc::new(Mutex::new(new_parser(size)));
        let sync = Arc::new(Mutex::new(SyncStream::default()));
        let dirty = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(Mutex::new(None));
        let detached = Arc::new(AtomicBool::new(false));
        let data_dir = robotou_core::config::data_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("robotou"));
        let integration = Arc::new(Mutex::new(ProbeState::new(
            false,
            None,
            data_dir,
            WorkspaceIdentity {
                location: format!("remote:{location}"),
                native_root: dir.clone(),
                shell_family: "bash".into(),
            },
        )));
        let shared = Arc::new(HostShared {
            session: session.clone(),
            instance,
            // Only workspace launches carry an identity. Legacy relays may use ".".
            workspace_root: rest.first().map(|_| dir.clone()),
            dir: dir.clone(),
            state: Mutex::new(HostState {
                phase: HostPhase::Waiting,
                attach: None,
                operations: VecDeque::new(),
                input_bytes: 0,
                current_size: size,
                next_attachment: 0,
                ever_attached: false,
                snapshot_pending: false,
                deferred_resize: false,
                legacy_snapshot_since: None,
                closing: None,
                close_deadline: None,
                close_stall: None,
                last_progress: Instant::now(),
                name_turn: None,
                worker: None,
                done: false,
                events: VecDeque::new(),
            }),
            changed: Condvar::new(),
            parser: Arc::clone(&parser),
            sync: Arc::clone(&sync),
            dirty: Arc::clone(&dirty),
            exited: Arc::clone(&exited),
            ended,
            integration: Arc::clone(&integration),
            detached,
        });
        let mut term = TermSession {
            tab_id: NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            cwd: cwd.to_path_buf(),
            device: None,
            pty: None,
            #[cfg(test)]
            test_input: None,
            host: Some(OnHost { shared, dialer }),
            parser,
            sync,
            dirty,
            exited,
            size,
            unread: false,
            unsent: Vec::new(),
            status: None,
            integration,
            relaunch: None,
            kept: None,
        };
        let _ = term.begin_host_attachment();
        Ok(term)
    }

    /// A session with no PTY. Writes are kept in [`TermSession::unsent`] and echoed on screen.
    pub fn detached(name: &str, cwd: &Path, size: Size) -> TermSession {
        let size = clamp_size(size);
        let data_dir = robotou_core::config::data_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("robotou"));
        TermSession {
            tab_id: NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            scroll_content: robotou_core::scrollbar::ScrollContent::new(),
            cwd: cwd.to_path_buf(),
            device: None,
            pty: None,
            #[cfg(test)]
            test_input: None,
            host: None,
            parser: Arc::new(Mutex::new(new_parser(size))),
            sync: Arc::new(Mutex::new(SyncStream::default())),
            dirty: Arc::new(AtomicBool::new(false)),
            exited: Arc::new(AtomicBool::new(false)),
            size,
            unread: false,
            unsent: Vec::new(),
            status: None,
            integration: Arc::new(Mutex::new(ProbeState::new(
                false,
                None,
                data_dir,
                WorkspaceIdentity::local(cwd, "bash"),
            ))),
            relaunch: None,
            kept: None,
        }
    }

    /// Starts this host session's next attachment. The dialer is nonblocking; attachment waits
    /// only on the worker.
    pub(crate) fn begin_host_attachment(&mut self) -> bool {
        let Some(host) = &self.host else {
            return false;
        };
        if !host.shared.can_start_attachment() {
            return false;
        }
        match (host.dialer)() {
            Ok(client) => host.shared.start_attachment(client),
            Err(error) => host.shared.attachment_not_started(error),
        }
    }

    pub(crate) fn take_host_events(&mut self) -> Vec<HostEvent> {
        let Some(host) = &self.host else {
            return Vec::new();
        };
        host.shared.take_events()
    }

    pub(crate) fn is_on_host(&self) -> bool {
        self.host.is_some()
    }

    pub(crate) fn host_was_shown(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.ever_attached())
    }

    pub(crate) fn host_session_name(&self) -> Option<&str> {
        self.host.as_ref().map(|host| host.shared.session.as_str())
    }

    pub(crate) fn imported_instance(&self) -> Option<&str> {
        self.host.as_ref()?.shared.instance.as_deref()
    }

    pub(crate) fn host_is_shown(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.is_attached())
    }

    pub(crate) fn host_is_closing(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.is_closing())
    }

    pub(crate) fn host_attachment_succeeded(&mut self) {
        self.status = None;
    }

    /// Ends a host session after input already queued for its live attachment, no later than the
    /// caller's shutdown deadline. True when its worker owns the kill.
    pub(crate) fn end_host(&self, deadline: Instant) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.close(HostClose::Kill, Some(deadline), None))
    }

    /// Ends a host session by hand, after accepted input while it keeps making progress.
    pub(crate) fn end_host_when_stalled(&self) -> bool {
        self.host.as_ref().is_some_and(|host| {
            host.shared
                .close(HostClose::Kill, None, Some(HOST_END_STALL))
        })
    }

    /// Leaves host sessions running while robotou exits or switches workspaces.
    pub(crate) fn detach_host_for_exit(&self, deadline: Instant) {
        if let Some(host) = &self.host {
            host.shared.close(HostClose::Preserve, Some(deadline), None);
        }
    }

    pub(crate) fn wait_host_closed(&self, deadline: Instant) {
        if let Some(host) = &self.host {
            host.shared.wait_closed(deadline);
        }
    }

    /// The last `max` lines of the screen and the scrollback, oldest first, with trailing blank
    /// rows of the live screen dropped. The view is put back where it was.
    pub fn recent_lines(&self, max: usize) -> Vec<String> {
        let mut parser = lock(&self.parser);
        let saved = parser.screen().scrollback();
        let screen = parser.screen_mut();
        let cols = screen.size().1.get();
        let rows = usize::from(screen.size().0.get());
        let history = screen.scrollback_len();
        // Pages go bottom up. The page starting at absolute line `start` (scrollback lines come
        // first, then the live rows) is read with the view scrolled back `history - start` rows.
        let mut lines: Vec<String> = Vec::new();
        let mut end = history + rows;
        while end > 0 && lines.len() < max {
            let start = end.saturating_sub(rows);
            screen.set_scrollback(history - start);
            let page: Vec<String> = screen.rows(0, cols).collect();
            lines.extend(page.iter().take(end - start).rev().cloned());
            end = start;
        }
        screen.set_scrollback(saved);
        lines.reverse();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        let keep = lines.len().saturating_sub(max);
        lines.split_off(keep)
    }

    /// Text the program asked to copy since the last call, oldest first.
    pub fn take_copies(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.parser).callbacks_mut().clipboard)
    }

    /// Runs `f` with the current screen (scrollback offset applied).
    pub fn screen_with<R>(&self, f: impl FnOnce(&vt100::Screen) -> R) -> R {
        let parser = lock(&self.parser);
        f(parser.screen())
    }

    /// A cheap render snapshot of this session's Kitty image placements.
    pub(crate) fn graphics_snapshot(&self) -> crate::graphics::GraphicsSnapshot {
        sync_lock(&self.sync).graphics.snapshot()
    }

    /// True when the child process has closed its output.
    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    /// A session on the host that another robotou took for itself (it still runs there).
    pub fn taken_elsewhere(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.shared.detached.load(Ordering::Relaxed))
    }

    /// Flushes a synchronized-output frame whose program omitted the end marker.
    pub fn flush_stale_sync(&self, now: Instant) -> bool {
        if let Some(host) = &self.host {
            return host.shared.flush_stale_sync(now);
        }
        let (changed, answers) = flush_stale_output(&self.parser, &self.sync, now);
        update_probe_modes(&self.parser, &self.integration);
        self.send_answers(answers);
        if changed {
            self.dirty.store(true, Ordering::Relaxed);
        }
        changed
    }

    fn send_answers(&self, answers: Vec<u8>) {
        if answers.is_empty() {
            return;
        }
        if let Some(host) = &self.host {
            host.shared.answer_current(answers);
        } else if let Some(pty) = &self.pty {
            probe_lock(&self.integration).enqueue_write();
            let _ = pty.input.send(LocalWrite::Reply(answers));
        }
    }

    /// Returns the dirty flag and clears it.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }

    /// Rows retained before the live screen.
    pub fn scrollback_len(&self) -> usize {
        lock(&self.parser).screen().scrollback_len()
    }

    /// Rows of scrollback currently shown; 0 is the live screen.
    pub fn scrollback(&self) -> usize {
        lock(&self.parser).screen().scrollback()
    }

    /// Moves the view into the scrollback; the parser clamps the value.
    pub fn set_scrollback(&self, rows: usize) {
        lock(&self.parser).screen_mut().set_scrollback(rows);
    }

    /// Bytes written to a detached session so far.
    pub fn unsent(&self) -> &[u8] {
        &self.unsent
    }

    /// Changes the size of the PTY and the parser when it differs from the current one.
    pub fn resize(&mut self, size: Size) {
        let size = clamp_size(size);
        if size == self.size {
            return;
        }
        self.suspend_assistance();
        self.size = size;
        if let Some(link) = &self.device {
            link.resize(size);
        }
        if let Some(host) = &self.host {
            host.shared.resize(size);
            return;
        }
        let answers = {
            let mut sync = sync_lock(&self.sync);
            let mut parser = lock(&self.parser);
            let (_, answers) = finish_output_locked(&mut sync, &mut parser);
            parser.set_size(nonzero(size.0), nonzero(size.1));
            answers
        };
        update_probe_modes(&self.parser, &self.integration);
        if let Some(pty) = &self.pty {
            if !self.exited.load(Ordering::Relaxed) && !answers.is_empty() {
                probe_lock(&self.integration).enqueue_write();
                let _ = pty.input.send(LocalWrite::Reply(answers));
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
        if let Some(pty) = &self.pty {
            if let Err(err) = pty.master.resize(pty_size(size)) {
                tracing::debug!("terminal resize failed: {err}");
            }
        }
    }

    fn local_input(&self) -> Option<&std::sync::mpsc::Sender<LocalWrite>> {
        if let Some(pty) = &self.pty {
            return Some(&pty.input);
        }
        #[cfg(test)]
        {
            self.test_input.as_ref()
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    /// Queues user bytes and a separately cancellable private probe in strict order.
    pub fn write_user(
        &mut self,
        bytes: &[u8],
        kind: UserInputKind,
        focused_normal_screen: bool,
    ) -> Result<(), String> {
        if let Some(link) = &self.device {
            if kind == UserInputKind::Programmatic {
                return Err(t!("Shell commands cannot run in a device session."));
            }
            return link.send(bytes);
        }
        let probe = {
            let mut state = probe_lock(&self.integration);
            state.set_focused(focused_normal_screen);
            let probe = state.input(kind, is_d1_key(bytes), Instant::now());
            state.enqueue_write();
            probe
        };
        if let Some(host) = &self.host {
            host.shared
                .write(bytes, kind)
                .map_err(|()| t!("terminal input queue is full (4 MiB); nothing was sent"))?;
            return Ok(());
        }
        if let Some(input) = self.local_input() {
            input
                .send(LocalWrite::User {
                    bytes: bytes.to_vec(),
                    kind,
                })
                .map_err(|_| t!("terminal write failed: writer stopped"))?;
            if let Some(item) = probe {
                let _ = input.send(LocalWrite::Probe(item));
            }
            return Ok(());
        }
        {
            let mut state = probe_lock(&self.integration);
            state.begin_write(kind, bytes);
        }
        self.unsent.extend_from_slice(bytes);
        if let Some(item) = probe {
            let mut state = probe_lock(&self.integration);
            if state.admit_probe(item, Instant::now()) {
                self.unsent.extend_from_slice(REPORT_PROBE);
            }
        }
        let echo: Vec<u8> = bytes
            .iter()
            .flat_map(|&byte| {
                if byte == b'\r' {
                    vec![b'\r', b'\n']
                } else {
                    vec![byte]
                }
            })
            .collect();
        lock(&self.parser).process(&echo);
        self.dirty.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn assistance_ready(&self) -> bool {
        probe_lock(&self.integration).eligible_epoch().is_some()
    }

    pub(crate) fn assistance_history_contains(&self, line: &str) -> bool {
        probe_lock(&self.integration)
            .history
            .as_ref()
            .is_some_and(|history| history.entries().iter().any(|entry| entry == line))
    }

    pub(crate) fn assistance_report_matches(&self, line: &str) -> bool {
        let state = probe_lock(&self.integration);
        state
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.revision == state.revision && snapshot.line == line)
    }

    #[cfg(test)]
    pub(crate) fn current_suggestion(&self) -> Option<String> {
        probe_lock(&self.integration)
            .suggestion()
            .map(|(_, _, suffix)| suffix)
    }

    #[cfg(test)]
    pub(crate) fn admit_completion_for_test(
        &mut self,
        line: &str,
        cwd: &Path,
        history: Arc<WorkspaceHistory>,
    ) {
        use robotou_core::shell_integration::{
            IntegrationMetadata, KeymapClass, PathFlavor, ShellKind,
        };

        let token = LaunchToken::new("abc123".into()).unwrap();
        let mut state = ProbeState::new(
            true,
            Some(token.clone()),
            cwd.to_path_buf(),
            WorkspaceIdentity::local(cwd, "bash-test"),
        );
        let now = Instant::now();
        for event in [
            IntegrationEvent::Handshake(IntegrationMetadata {
                token: token.clone(),
                shell: ShellKind::Bash,
                shell_version: "test".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Suspended,
                prompt_epoch: 0,
                ready: false,
                keymap: None,
            }),
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 1,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 1,
            },
            IntegrationEvent::Ready {
                token: token.clone(),
                prompt_epoch: 1,
                keymap: KeymapClass::Emacs,
                safe: true,
                queued: false,
            },
        ] {
            let _ = state.event(event, now);
        }
        state.set_focused(true);
        state.prompt_end();
        state.history = Some(Arc::clone(&history));
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        let _ = state.event(
            IntegrationEvent::Report(LineReport {
                token,
                prompt_epoch: 1,
                sequence: 1,
                cursor: line.len(),
                line: line.into(),
                cwd: cwd.to_string_lossy().into_owned(),
                privacy: Privacy::Eligible,
            }),
            now,
        );
        lock(&self.parser).process(line.as_bytes());
        self.integration = Arc::new(Mutex::new(state));
    }

    /// Runs `f` while the parser and suggestion state are one coherent capture.
    pub(crate) fn screen_with_suggestion<R>(
        &self,
        size: Size,
        f: impl FnOnce(&vt100::Screen, Option<DisplayedSuggestion>) -> R,
    ) -> R {
        let parser = lock(&self.parser);
        let state = probe_lock(&self.integration);
        let suggestion = displayed_suggestion(&state, parser.screen(), size);
        f(parser.screen(), suggestion)
    }

    /// A popup request from the same accepted, displayed presentation used by history suggestions.
    pub(crate) fn completion_context(&self) -> Option<crate::completion::Context> {
        if self.host.is_some() || cfg!(windows) {
            return None;
        }
        let parser = lock(&self.parser);
        let state = probe_lock(&self.integration);
        let snapshot = state.snapshot.as_ref()?;
        if state.eligible_epoch() != Some(snapshot.epoch)
            || snapshot.revision != state.revision
            || snapshot.cursor != snapshot.line.len()
            || snapshot.line.contains(['\r', '\n'])
        {
            return None;
        }
        let cursor = parser.screen().cursor_position();
        if parser.screen().hide_cursor()
            || parser.screen().scrollback() != 0
            || cursor.0 >= self.size.0
            || cursor.1 >= self.size.1
            || !presentation_agrees(parser.screen(), &snapshot.line, cursor)
        {
            return None;
        }
        Some(crate::completion::Context {
            identity: SuggestionIdentity {
                epoch: snapshot.epoch,
                sequence: snapshot.sequence,
                revision: snapshot.revision,
                store_generation: snapshot.store_generation,
            },
            line: snapshot.line.clone(),
            cwd: snapshot.cwd.clone(),
            cursor,
            history: Arc::clone(&snapshot.store),
        })
    }

    pub(crate) fn completion_context_matches(&self, context: &crate::completion::Context) -> bool {
        self.screen_with_completion(context, |_| ()).is_some()
    }

    /// Runs `f` over the screen only while the popup context and presentation agree in this one
    /// parser/state capture.
    pub(crate) fn screen_with_completion<R>(
        &self,
        context: &crate::completion::Context,
        f: impl FnOnce(&vt100::Screen) -> R,
    ) -> Option<R> {
        let parser = lock(&self.parser);
        let state = probe_lock(&self.integration);
        let snapshot = state.snapshot.as_ref()?;
        let cursor = parser.screen().cursor_position();
        if state.eligible_epoch() != Some(snapshot.epoch)
            || snapshot.revision != state.revision
            || snapshot.cursor != snapshot.line.len()
            || context.identity
                != (SuggestionIdentity {
                    epoch: snapshot.epoch,
                    sequence: snapshot.sequence,
                    revision: snapshot.revision,
                    store_generation: snapshot.store_generation,
                })
            || context.line != snapshot.line
            || context.cwd != snapshot.cwd
            || context.cursor != cursor
            || parser.screen().hide_cursor()
            || parser.screen().scrollback() != 0
            || cursor.0 >= self.size.0
            || cursor.1 >= self.size.1
            || !presentation_agrees(parser.screen(), &snapshot.line, cursor)
        {
            return None;
        }
        Some(f(parser.screen()))
    }

    /// Revalidates the exact displayed popup item and transitions the arbiter atomically.
    pub(crate) fn accept_completion(
        &mut self,
        context: &crate::completion::Context,
        displayed: &crate::completion::DisplayedCompletion,
    ) -> Result<bool, String> {
        let insertion = &displayed.item.insertion;
        if insertion.is_empty()
            || insertion.bytes().any(|byte| byte.is_ascii_control())
            || displayed.identity != context.identity
            || !displayed.item.live_under_policy()
        {
            return Ok(false);
        }
        {
            let parser = lock(&self.parser);
            let mut state = probe_lock(&self.integration);
            let Some(snapshot) = state.snapshot.as_ref() else {
                return Ok(false);
            };
            let cursor = parser.screen().cursor_position();
            let identity = SuggestionIdentity {
                epoch: snapshot.epoch,
                sequence: snapshot.sequence,
                revision: snapshot.revision,
                store_generation: snapshot.store_generation,
            };
            if state.eligible_epoch() != Some(snapshot.epoch)
                || snapshot.revision != state.revision
                || snapshot.cursor != snapshot.line.len()
                || identity != context.identity
                || snapshot.line != context.line
                || snapshot.cwd != context.cwd
                || cursor != context.cursor
                || parser.screen().hide_cursor()
                || parser.screen().scrollback() != 0
                || !presentation_agrees(parser.screen(), &snapshot.line, cursor)
                || !displayed.item.live_under_policy()
            {
                return Ok(false);
            }
            let _ = state.input(UserInputKind::Unsafe, false, Instant::now());
            state.enqueue_write();
        }
        let bytes = insertion.as_bytes();
        if let Some(input) = self.local_input() {
            if input
                .send(LocalWrite::User {
                    bytes: bytes.to_vec(),
                    kind: UserInputKind::Unsafe,
                })
                .is_err()
            {
                probe_lock(&self.integration).write_failed();
                return Err(t!("terminal write failed: writer stopped"));
            }
            return Ok(true);
        }
        if self.host.is_some() {
            return Ok(false);
        }
        probe_lock(&self.integration).begin_write(UserInputKind::Unsafe, bytes);
        self.unsent.extend_from_slice(bytes);
        lock(&self.parser).process(bytes);
        self.dirty.store(true, Ordering::Relaxed);
        Ok(true)
    }

    /// Revalidates the exact last-drawn suffix and queues it through the ordinary input path.
    pub(crate) fn accept_suggestion(
        &mut self,
        displayed: &DisplayedSuggestion,
    ) -> Result<bool, String> {
        if displayed.suffix.is_empty() {
            return Ok(false);
        }
        {
            let parser = lock(&self.parser);
            let mut state = probe_lock(&self.integration);
            let Some(current) = displayed_suggestion(&state, parser.screen(), self.size) else {
                return Ok(false);
            };
            if current != *displayed {
                return Ok(false);
            }
            let _ = state.input(UserInputKind::Unsafe, false, Instant::now());
            state.enqueue_write();
        }
        let bytes = displayed.suffix.as_bytes();
        if let Some(input) = self.local_input() {
            if input
                .send(LocalWrite::User {
                    bytes: bytes.to_vec(),
                    kind: UserInputKind::Unsafe,
                })
                .is_err()
            {
                probe_lock(&self.integration).write_failed();
                return Err(t!("terminal write failed: writer stopped"));
            }
            return Ok(true);
        }
        if self.host.is_some() {
            // Remote sessions cannot have suggestions in Pass 2.
            return Ok(false);
        }
        probe_lock(&self.integration).begin_write(UserInputKind::Unsafe, bytes);
        self.unsent.extend_from_slice(bytes);
        lock(&self.parser).process(bytes);
        self.dirty.store(true, Ordering::Relaxed);
        Ok(true)
    }

    pub fn tick_probe(&self, now: Instant) {
        let item = probe_lock(&self.integration).take_due_probe(now);
        let Some(item) = item else { return };
        if self.host.is_none() {
            if let Some(pty) = &self.pty {
                let _ = pty.input.send(LocalWrite::Probe(item));
            }
        }
    }

    pub fn set_assistance_focus(&self, focused: bool) {
        probe_lock(&self.integration).set_focused(focused);
    }

    pub fn suspend_assistance(&self) {
        let mut state = probe_lock(&self.integration);
        state.set_focused(false);
        state.suspend(false);
    }

    pub fn configure_suggestions(&self, enabled: bool) {
        let mut integration = probe_lock(&self.integration);
        integration.enabled = enabled;
        integration.bump_generation();
        integration.snapshot = None;
        integration.pending = None;
        integration.outstanding = None;
        if !enabled {
            integration.safe_since_ready = false;
            integration.history = None;
        } else {
            integration.clean_from = integration
                .clean_from
                .max(integration.prompt_serial.saturating_add(1));
        }
    }

    pub fn clear_history_state(&self) {
        let mut state = probe_lock(&self.integration);
        state.bump_generation();
        state.outstanding = None;
        state.scheduled = None;
        state.pending = None;
        state.snapshot = None;
    }

    pub fn clear_history(&self) {
        let (history, data_dir, identity) = {
            let mut state = probe_lock(&self.integration);
            state.bump_generation();
            state.pending = None;
            state.snapshot = None;
            (
                state.history.clone(),
                state.data_dir.clone(),
                state.identity.clone(),
            )
        };
        if let Some(history) = history {
            history.clear();
        } else {
            crate::history::clear_identity(&data_dir, identity);
        }
    }

    pub fn set_history_identity(&self, identity: WorkspaceIdentity) {
        let mut state = probe_lock(&self.integration);
        state.identity = identity;
        state.history = None;
        state.pending = None;
        state.snapshot = None;
        state.bump_generation();
    }

    /// Sends bytes to the shell. Writes to an exited session are dropped.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.exited.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.write_user(bytes, UserInputKind::Programmatic, false)
    }

    /// The directory the shell is in now. On Linux this reads the child's `/proc` entry; the
    /// starting directory is used when that is not available.
    pub fn current_cwd(&self) -> PathBuf {
        self.pty
            .as_ref()
            .and_then(|pty| pty.child.process_id())
            .and_then(process_cwd)
            .unwrap_or_else(|| self.cwd.clone())
    }

    /// How the child ended, once its output has ended and it has been reaped; `None` while it
    /// runs (or for a detached session).
    pub fn exit_status(&mut self) -> Option<portable_pty::ExitStatus> {
        if !self.exited() {
            self.status = None;
            return None;
        }
        if self.status.is_none() {
            if let Some(pty) = &mut self.pty {
                self.status = pty.child.try_wait().ok().flatten();
            }
            if let Some(host) = &self.host {
                let code = *host
                    .shared
                    .ended
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.status = code.map(portable_pty::ExitStatus::with_exit_code);
            }
        }
        self.status.clone()
    }

    /// Clears the screen and the scrollback, then asks the program to draw itself again
    /// (Ctrl+L: a shell shows its prompt at the top).
    pub fn clear(&mut self) -> Result<(), String> {
        let mut sync = sync_lock(&self.sync);
        let mut parser = lock(&self.parser);
        sync.reset();
        *parser = new_parser(self.size);
        drop(parser);
        drop(sync);
        self.dirty.store(true, Ordering::Relaxed);
        self.write_user(b"\x0c", UserInputKind::Unsafe, false)
    }

    /// Shows `text` on the screen as if the program had printed it (a note from robotou).
    pub fn note(&self, text: &str) {
        lock(&self.parser).process(text.as_bytes());
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Stops the child process (for a session on the host: stops showing it, and the host keeps
    /// it). Calling it again does nothing harmful.
    pub fn kill(&mut self) {
        self.device.take();
        if let Some(host) = self.host.take() {
            host.shared.close(HostClose::Normal, None, None);
        }
        if let Some(pty) = &mut self.pty {
            if let Err(err) = pty.child.kill() {
                tracing::debug!("terminal kill failed: {err}");
            }
            // Reap the child so it does not linger as a zombie process.
            let _ = pty.child.try_wait();
        }
    }
}

impl Drop for TermSession {
    fn drop(&mut self) {
        self.kill();
    }
}

impl HostShared {
    fn state(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn can_start_attachment(&self) -> bool {
        let state = self.state();
        state.closing.is_none()
            && !state.done
            && state.worker.is_none()
            && state.phase == HostPhase::Waiting
    }

    fn start_attachment(self: &Arc<Self>, client: robotou_server::Client) -> bool {
        let id = {
            let mut state = self.state();
            if state.closing.is_some()
                || state.done
                || state.worker.is_some()
                || state.phase != HostPhase::Waiting
            {
                return false;
            }
            state.next_attachment = state.next_attachment.wrapping_add(1);
            let id = state.next_attachment;
            let size = state.current_size;
            let name_turn = host_name_turn(&client, &self.session);
            let turn = name_turn.enqueue();
            state.phase = HostPhase::Connecting { id };
            state.attach = Some(HostAttach {
                id,
                client,
                size,
                turn,
            });
            state.name_turn = Some(name_turn);
            state.worker = Some(id);
            self.dirty.store(true, Ordering::Relaxed);
            self.changed.notify_all();
            id
        };
        spawn_host_worker(Arc::clone(self), id);
        true
    }

    fn attachment_not_started(&self, error: std::io::Error) -> bool {
        let mut state = self.state();
        if state.closing.is_some()
            || state.done
            || state.worker.is_some()
            || state.phase != HostPhase::Waiting
        {
            return false;
        }
        state.events.push_back(HostEvent::AttachFailed {
            connection: host_connection_error(&error),
            error: error.to_string(),
        });
        self.dirty.store(true, Ordering::Relaxed);
        true
    }

    fn take_events(&self) -> Vec<HostEvent> {
        self.state().events.drain(..).collect()
    }

    fn ever_attached(&self) -> bool {
        self.state().ever_attached
    }

    fn is_attached(&self) -> bool {
        matches!(self.state().phase, HostPhase::Attached(_))
    }

    fn is_closing(&self) -> bool {
        self.state().closing.is_some()
    }

    fn write(&self, bytes: &[u8], kind: UserInputKind) -> Result<(), ()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.state();
        let target = match state.phase {
            HostPhase::Attached(id) if state.closing.is_none() => HostTarget::Attachment(id),
            HostPhase::Waiting | HostPhase::Connecting { .. }
                if !state.ever_attached && state.closing.is_none() =>
            {
                HostTarget::First
            }
            _ => return Ok(()),
        };
        let Some(total) = state.input_bytes.checked_add(bytes.len()) else {
            return Err(());
        };
        if total > HOST_INPUT_LIMIT {
            return Err(());
        }
        state.input_bytes = total;
        state.operations.push_back(HostOperation::Input {
            target,
            bytes: bytes.to_vec(),
            kind,
        });
        self.changed.notify_all();
        Ok(())
    }

    fn answer(&self, attachment: u64, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state();
        if state.phase != HostPhase::Attached(attachment) || state.closing.is_some() {
            return;
        }
        let Some(total) = state.input_bytes.checked_add(bytes.len()) else {
            tracing::debug!("terminal answer did not fit in the host input queue");
            return;
        };
        if total > HOST_INPUT_LIMIT {
            tracing::debug!("terminal answer did not fit in the host input queue");
            return;
        }
        state.input_bytes = total;
        probe_lock(&self.integration).enqueue_write();
        state.operations.push_back(HostOperation::Input {
            target: HostTarget::Attachment(attachment),
            bytes,
            kind: UserInputKind::Programmatic,
        });
        self.changed.notify_all();
    }

    fn answer_current(&self, bytes: Vec<u8>) {
        let attachment = match self.state().phase {
            HostPhase::Attached(id) => id,
            _ => return,
        };
        self.answer(attachment, bytes);
    }

    fn flush_stale_sync(&self, now: Instant) -> bool {
        let mut sync = sync_lock(&self.sync);
        let mut parser = lock(&self.parser);
        let mut state = self.state();
        let batches = sync.flush_stale(now).into_iter().collect();
        let (mut changed, mut answers) =
            process_visible_locked(&mut parser, &mut sync.queries, batches);
        let mut resized = false;
        let legacy_stale = state.snapshot_pending
            && state
                .legacy_snapshot_since
                .is_some_and(|since| now.saturating_duration_since(since) >= SYNC_TIMEOUT);
        if legacy_stale {
            state.snapshot_pending = false;
            state.legacy_snapshot_since = None;
            let send_resize = std::mem::take(&mut state.deferred_resize);
            let target = state.current_size;
            let (finished, more_answers) = finish_output_locked(&mut sync, &mut parser);
            changed |= finished;
            answers.extend(more_answers);
            resized = set_parser_size(&mut parser, target);
            if send_resize {
                let HostPhase::Attached(attachment) = state.phase else {
                    unreachable!("a pending snapshot has a live attachment")
                };
                state.operations.retain(|operation| {
                    !matches!(
                        operation,
                        HostOperation::Resize {
                            target: HostTarget::Attachment(queued),
                            ..
                        } if *queued == attachment
                    )
                });
                state.operations.push_back(HostOperation::Resize {
                    target: HostTarget::Attachment(attachment),
                    size: target,
                });
                self.changed.notify_all();
            }
        }
        let attachment = match state.phase {
            HostPhase::Attached(id) => Some(id),
            _ => None,
        };
        drop(state);
        drop(parser);
        drop(sync);
        update_probe_modes(&self.parser, &self.integration);
        if let Some(attachment) = attachment {
            self.answer(attachment, answers);
        }
        if changed || resized {
            self.dirty.store(true, Ordering::Relaxed);
        }
        changed || resized
    }

    /// Updates the parser immediately when no attachment owns output ordering; otherwise queues a
    /// resize for the attachment worker. Locks always follow sync → parser → state.
    fn resize(&self, size: Size) {
        let _sync = sync_lock(&self.sync);
        let mut parser = lock(&self.parser);
        let mut state = self.state();
        state.current_size = size;
        if state.closing.is_some() || state.done {
            if set_parser_size(&mut parser, size) {
                self.dirty.store(true, Ordering::Relaxed);
            }
            return;
        }
        if let Some(attach) = &mut state.attach {
            attach.size = size;
            if set_parser_size(&mut parser, size) {
                self.dirty.store(true, Ordering::Relaxed);
            }
            return;
        }
        let target = match state.phase {
            HostPhase::Connecting { .. } => HostTarget::Pending,
            HostPhase::Attached(id) => HostTarget::Attachment(id),
            HostPhase::Waiting | HostPhase::Closed => {
                if set_parser_size(&mut parser, size) {
                    self.dirty.store(true, Ordering::Relaxed);
                }
                return;
            }
        };
        state.operations.retain(|operation| {
            !matches!(operation, HostOperation::Resize { target: queued, .. } if *queued == target)
        });
        state
            .operations
            .push_back(HostOperation::Resize { target, size });
        self.changed.notify_all();
    }

    fn close(&self, mode: HostClose, deadline: Option<Instant>, stall: Option<Duration>) -> bool {
        let deadline = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            let reserve = (left / 2).min(HOST_END_RESERVE);
            deadline.checked_sub(reserve).unwrap_or(deadline)
        });
        let mut state = self.state();
        let worker_owns_kill = mode == HostClose::Kill
            && state.worker.is_some()
            && matches!(
                state.phase,
                HostPhase::Connecting { .. } | HostPhase::Attached(_)
            );
        state.closing = Some(state.closing.map_or(mode, |old| old.max(mode)));
        if let Some(deadline) = deadline {
            state.close_deadline = Some(
                state
                    .close_deadline
                    .map_or(deadline, |old| old.min(deadline)),
            );
        }
        if let Some(stall) = stall {
            state.close_stall = Some(state.close_stall.map_or(stall, |old| old.min(stall)));
            state.last_progress = Instant::now();
        }
        let mode = state.closing.unwrap_or(mode);
        match state.phase {
            HostPhase::Connecting { .. } | HostPhase::Attached(_) => {
                let index = state
                    .operations
                    .iter()
                    .position(|operation| matches!(operation, HostOperation::Close(_)));
                let index = match index {
                    Some(index) => {
                        let HostOperation::Close(cleanup) = &mut state.operations[index] else {
                            unreachable!()
                        };
                        cleanup.mode = cleanup.mode.max(mode);
                        index
                    }
                    None => {
                        state
                            .operations
                            .push_back(HostOperation::Close(HostCleanup { mode, turn: None }));
                        state.operations.len() - 1
                    }
                };
                let reserve =
                    matches!(state.phase, HostPhase::Connecting { .. }) || mode == HostClose::Kill;
                let needs_turn = reserve
                    && matches!(
                        &state.operations[index],
                        HostOperation::Close(HostCleanup { turn: None, .. })
                    );
                if needs_turn {
                    let turn = state.name_turn.as_ref().expect("host name turn").enqueue();
                    let HostOperation::Close(cleanup) = &mut state.operations[index] else {
                        unreachable!()
                    };
                    cleanup.turn = Some(turn);
                }
            }
            HostPhase::Waiting => {
                discard_operations(&mut state, |_| true);
                state.phase = HostPhase::Closed;
                state.deferred_resize = false;
                state.name_turn = None;
                state.done = state.worker.is_none();
            }
            HostPhase::Closed => {
                state.deferred_resize = false;
                state.done = state.worker.is_none();
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.changed.notify_all();
        worker_owns_kill
    }

    fn wait_closed(&self, deadline: Instant) {
        let mut state = self.state();
        while !state.done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn take_attachment(&self, worker: u64) -> Option<HostAttach> {
        let mut state = self.state();
        if state.worker != Some(worker) {
            return None;
        }
        state.attach.take()
    }

    fn close_before_attachment(&self, id: u64) -> Option<HostCleanup> {
        let mut state = self.state();
        if state.closing.is_none()
            || !matches!(state.phase, HostPhase::Connecting { id: current } if current == id)
        {
            return None;
        }
        let cleanup = take_host_cleanup(&mut state)?;
        discard_operations(&mut state, |_| true);
        Some(cleanup)
    }

    fn worker_finished(&self, worker: u64) {
        let mut state = self.state();
        if state.worker != Some(worker) {
            return;
        }
        state.worker = None;
        if state.closing.is_some() {
            discard_operations(&mut state, |_| true);
            state.phase = HostPhase::Closed;
            state.deferred_resize = false;
            state.name_turn = None;
            state.done = true;
        } else if state.phase == HostPhase::Waiting {
            state.name_turn = None;
        }
        self.changed.notify_all();
    }

    fn attachment_failed(&self, id: u64, error: std::io::Error) -> Option<HostCleanup> {
        let mut state = self.state();
        if !matches!(state.phase, HostPhase::Connecting { id: current } if current == id) {
            return None;
        }
        discard_operations(&mut state, |operation| {
            matches!(
                operation,
                HostOperation::Resize {
                    target: HostTarget::Pending,
                    ..
                }
            )
        });
        state.deferred_resize = false;
        let cleanup = if state.closing.is_some() {
            let cleanup = take_host_cleanup(&mut state);
            discard_operations(&mut state, |_| true);
            cleanup
        } else {
            state.phase = HostPhase::Waiting;
            state.events.push_back(HostEvent::AttachFailed {
                connection: host_connection_error(&error),
                error: error.to_string(),
            });
            None
        };
        self.dirty.store(true, Ordering::Relaxed);
        self.changed.notify_all();
        cleanup
    }

    fn prepare_attachment(
        &self,
        id: u64,
        attach_size: Size,
        legacy_snapshot: bool,
    ) -> PreparedAttachment {
        let mut state = self.state();
        if !matches!(state.phase, HostPhase::Connecting { id: current } if current == id) {
            return PreparedAttachment::Stale;
        }
        if state.closing.is_some() {
            return take_host_cleanup(&mut state)
                .map_or(PreparedAttachment::Stale, PreparedAttachment::Close);
        }
        state.ever_attached = true;
        state.snapshot_pending = true;
        state.deferred_resize = false;
        state.legacy_snapshot_since = legacy_snapshot.then(Instant::now);
        state.phase = HostPhase::Attached(id);
        for operation in &mut state.operations {
            match operation {
                HostOperation::Input { target, .. } | HostOperation::Resize { target, .. }
                    if matches!(*target, HostTarget::First | HostTarget::Pending) =>
                {
                    *target = HostTarget::Attachment(id);
                }
                _ => {}
            }
        }
        let current_size = state.current_size;
        if current_size != attach_size {
            if let Some(HostOperation::Resize { size, .. }) =
                state.operations.iter_mut().find(|operation| {
                    matches!(
                        operation,
                        HostOperation::Resize {
                            target: HostTarget::Attachment(current),
                            ..
                        } if *current == id
                    )
                })
            {
                *size = current_size;
            } else {
                state.operations.push_back(HostOperation::Resize {
                    target: HostTarget::Attachment(id),
                    size: current_size,
                });
            }
        }
        PreparedAttachment::Use(attach_size)
    }

    fn announce_attachment(&self) {
        let mut state = self.state();
        state.events.push_back(HostEvent::Attached);
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn next_operation(&self, attachment: u64) -> Option<HostOperation> {
        let mut state = self.state();
        loop {
            if state.phase != HostPhase::Attached(attachment) {
                return None;
            }
            let Some(mut operation) = state.operations.pop_front() else {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let current = match &operation {
                HostOperation::Input { target, .. } | HostOperation::Resize { target, .. } => {
                    *target == HostTarget::Attachment(attachment)
                }
                HostOperation::Close(_) => true,
            };
            if current {
                if let HostOperation::Close(cleanup) = &mut operation {
                    if cleanup.turn.is_none() {
                        cleanup.turn = state.name_turn.as_ref().map(|turn| turn.enqueue());
                    }
                }
                return Some(operation);
            }
            if let HostOperation::Input { bytes, .. } = operation {
                state.input_bytes = state.input_bytes.saturating_sub(bytes.len());
            }
        }
    }

    fn release_input(&self, count: usize) {
        let mut state = self.state();
        state.input_bytes = state.input_bytes.saturating_sub(count);
    }

    fn sent_input(&self, attachment: u64) {
        let mut state = self.state();
        if state.phase == HostPhase::Attached(attachment) {
            state.last_progress = Instant::now();
        }
    }

    fn keep_sending(&self, attachment: u64) -> bool {
        let state = self.state();
        let now = Instant::now();
        state.phase == HostPhase::Attached(attachment)
            && state.close_deadline.is_none_or(|deadline| now < deadline)
            && state
                .close_stall
                .is_none_or(|stall| now.duration_since(state.last_progress) < stall)
    }

    fn attachment_ended(&self, attachment: u64, code: u32, was_detached: bool) {
        {
            let mut integration = probe_lock(&self.integration);
            integration.suspend(false);
        }
        let changed = {
            let mut state = self.state();
            if state.phase != HostPhase::Attached(attachment) {
                false
            } else {
                if state.closing.is_none() {
                    state.phase = HostPhase::Waiting;
                    state.deferred_resize = false;
                    discard_operations(&mut state, |operation| match operation {
                        HostOperation::Input { target, .. }
                        | HostOperation::Resize { target, .. } => {
                            *target == HostTarget::Attachment(attachment)
                        }
                        HostOperation::Close(_) => true,
                    });
                }
                self.changed.notify_all();
                true
            }
        };
        if !changed {
            return;
        }
        if was_detached {
            self.detached.store(true, Ordering::Relaxed);
        }
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
        self.exited.store(true, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn finish_closed(&self) {
        let mut state = self.state();
        discard_operations(&mut state, |_| true);
        state.phase = HostPhase::Closed;
        state.deferred_resize = false;
        state.name_turn = None;
        state.worker = None;
        state.done = true;
        self.changed.notify_all();
    }

    fn is_current(&self, attachment: u64) -> bool {
        self.state().phase == HostPhase::Attached(attachment)
    }

    fn note_legacy_snapshot_chunk(&self, attachment: u64, now: Instant) -> bool {
        let mut state = self.state();
        if state.phase != HostPhase::Attached(attachment) || !state.snapshot_pending {
            return false;
        }
        state.legacy_snapshot_since = Some(now);
        true
    }
}

enum PreparedAttachment {
    Use(Size),
    Close(HostCleanup),
    Stale,
}

fn take_host_cleanup(state: &mut HostState) -> Option<HostCleanup> {
    let index = state
        .operations
        .iter()
        .position(|operation| matches!(operation, HostOperation::Close(_)))?;
    let HostOperation::Close(mut cleanup) = state.operations.remove(index)? else {
        unreachable!()
    };
    if cleanup.turn.is_none() {
        cleanup.turn = state.name_turn.as_ref().map(|turn| turn.enqueue());
    }
    Some(cleanup)
}

fn discard_operations(state: &mut HostState, mut discard: impl FnMut(&HostOperation) -> bool) {
    let mut kept = VecDeque::with_capacity(state.operations.len());
    while let Some(operation) = state.operations.pop_front() {
        if discard(&operation) {
            if let HostOperation::Input { bytes, .. } = operation {
                state.input_bytes = state.input_bytes.saturating_sub(bytes.len());
            }
        } else {
            kept.push_back(operation);
        }
    }
    state.operations = kept;
}

fn host_connection_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::NotConnected
            | ErrorKind::TimedOut
            | ErrorKind::UnexpectedEof
            | ErrorKind::WouldBlock
    ) {
        return true;
    }
    let message = error.to_string().to_ascii_lowercase();
    message.contains("the server went")
        || message.contains("connection ended")
        || message.contains("broken pipe")
        || message.contains("connection reset")
}

impl HostNameTurn {
    fn enqueue(self: &Arc<Self>) -> HostNameJob {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.next = state.next.wrapping_add(1);
        let id = state.next;
        state.waiting.push_back(id);
        self.changed.notify_all();
        HostNameJob {
            turn: Arc::clone(self),
            id: Some(id),
        }
    }
}

impl HostNameJob {
    fn acquire(mut self) -> HostNameGuard {
        let id = self.id.take().expect("host name job");
        let mut state = self
            .turn
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            let first = state.waiting.front().copied() == Some(id);
            if state.phase == HostNameTurnPhase::Idle && first {
                state.waiting.pop_front();
                state.phase = HostNameTurnPhase::Running(id);
                return HostNameGuard {
                    turn: Arc::clone(&self.turn),
                    id,
                };
            }
            state = self
                .turn
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for HostNameJob {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let mut state = self
            .turn
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = state.waiting.iter().position(|waiting| *waiting == id) {
            state.waiting.remove(index);
            self.turn.changed.notify_all();
        }
    }
}

impl Drop for HostNameGuard {
    fn drop(&mut self) {
        let mut state = self
            .turn
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.phase == HostNameTurnPhase::Running(self.id) {
            state.phase = HostNameTurnPhase::Idle;
            self.turn.changed.notify_all();
        }
    }
}

fn host_name_turn(client: &robotou_server::Client, session: &str) -> Arc<HostNameTurn> {
    let turns = HOST_NAME_TURNS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut turns = turns.lock().unwrap_or_else(PoisonError::into_inner);
    turns.retain(|_, turn| turn.strong_count() > 0);
    let key = (client.connection_id(), session.to_string());
    if let Some(turn) = turns.get(&key).and_then(Weak::upgrade) {
        return turn;
    }
    let turn = Arc::new(HostNameTurn {
        state: Mutex::new(HostNameTurnState {
            phase: HostNameTurnPhase::Idle,
            next: 0,
            waiting: VecDeque::new(),
        }),
        changed: Condvar::new(),
    });
    turns.insert(key, Arc::downgrade(&turn));
    turn
}

fn spawn_host_worker(shared: Arc<HostShared>, worker: u64) {
    std::thread::spawn(move || host_worker(shared, worker));
}

fn host_worker(shared: Arc<HostShared>, worker: u64) {
    let Some(attach) = shared.take_attachment(worker) else {
        shared.worker_finished(worker);
        return;
    };
    let HostAttach {
        id,
        client,
        size,
        turn,
    } = attach;
    let attach_turn = turn.acquire();
    if let Some(cleanup) = shared.close_before_attachment(id) {
        drop(attach_turn);
        close_host_attachment(&shared, &client, None, cleanup, false);
        shared.finish_closed();
        return;
    }
    let opening = if let Some(instance) = &shared.instance {
        let history = client
            .can(robotou_server::proto::CAN_SESSION_HISTORY)
            .then_some(robotou_server::proto::HistoryLimit {
                max_lines: SCROLLBACK as u32,
                max_bytes: 256 * 1024,
            });
        client
            .resume(&shared.session, instance, history)
            .and_then(|(attached, info)| {
                // Match the daemon's pty_size bounds before allocating the parser.
                if !(2..=1000).contains(&info.rows) || !(10..=1000).contains(&info.cols) {
                    attached.detach();
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                Ok((attached, Some(info)))
            })
    } else {
        client
            .attach_with_options(
                &shared.session,
                &shared.dir,
                "",
                size.0,
                size.1,
                robotou_server::client::AttachOptions {
                    workspace_root: shared.workspace_root.clone(),
                    agent_checkpoint: true,
                    ..Default::default()
                },
            )
            .map(|attached| (attached, None))
    };
    let (attached, resume) = match opening {
        Ok(pair) if !client.is_closed() => pair,
        Ok((attached, _)) => {
            let cleanup = shared.attachment_failed(
                id,
                std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "the connection ended",
                ),
            );
            drop(attach_turn);
            if let Some(cleanup) = cleanup {
                close_host_attachment(&shared, &client, Some(&attached), cleanup, true);
                shared.finish_closed();
            } else {
                attached.detach();
                shared.worker_finished(worker);
            }
            return;
        }
        Err(error) => {
            let cleanup = shared.attachment_failed(id, error);
            drop(attach_turn);
            if let Some(cleanup) = cleanup {
                close_host_attachment(&shared, &client, None, cleanup, false);
                shared.finish_closed();
            } else {
                shared.worker_finished(worker);
            }
            return;
        }
    };
    {
        let mut integration = probe_lock(&shared.integration);
        integration.requested = false;
        integration.lifecycle = None;
    }
    let legacy_snapshot = attached.snapshot_bytes().is_none();
    let size = resume.as_ref().map_or(size, |info| (info.rows, info.cols));
    match shared.prepare_attachment(id, size, legacy_snapshot) {
        PreparedAttachment::Close(cleanup) => {
            drop(attach_turn);
            close_host_attachment(&shared, &client, Some(&attached), cleanup, true);
            shared.finish_closed();
            return;
        }
        PreparedAttachment::Stale => {
            let cleanup = HostCleanup {
                mode: HostClose::Normal,
                turn: Some(host_name_turn(&client, &shared.session).enqueue()),
            };
            drop(attach_turn);
            close_host_attachment(&shared, &client, Some(&attached), cleanup, true);
            shared.worker_finished(worker);
            return;
        }
        PreparedAttachment::Use(size) => {
            {
                let mut sync = sync_lock(&shared.sync);
                let mut parser = lock(&shared.parser);
                sync.reset();
                *parser = new_parser(size);
                if let Some(info) = resume {
                    seed_host_history(&mut parser, info);
                }
            }
            *shared.ended.lock().unwrap_or_else(PoisonError::into_inner) = None;
            shared.detached.store(false, Ordering::Relaxed);
            shared.exited.store(false, Ordering::Relaxed);
            shared.announce_attachment();
            drop(attach_turn);
        }
    }
    let reader = spawn_host_reader(Arc::clone(&shared), id, attached.clone());
    loop {
        let Some(operation) = shared.next_operation(id) else {
            let _ = reader.join();
            shared.worker_finished(worker);
            return;
        };
        match operation {
            HostOperation::Input { bytes, kind, .. } => {
                {
                    let mut integration = probe_lock(&shared.integration);
                    integration.begin_write(kind, &bytes);
                }
                if let Err(error) = attached.input_interruptibly(
                    &bytes,
                    || shared.keep_sending(id),
                    |_| shared.sent_input(id),
                ) {
                    tracing::debug!("terminal write failed: {error}");
                    probe_lock(&shared.integration).write_failed();
                }
                shared.release_input(bytes.len());
            }
            HostOperation::Resize { size, .. } => {
                resize_host_attachment(&shared, id, &attached, size);
            }
            HostOperation::Close(cleanup) => {
                close_host_attachment(&shared, &client, Some(&attached), cleanup, false);
                let _ = reader.join();
                shared.finish_closed();
                return;
            }
        }
    }
}

/// Populate only the in-memory scrollback before the screen snapshot. Never interpret
/// control characters from history as terminal commands, even from a faulty server.
fn seed_host_history(parser: &mut Parser, info: robotou_server::proto::ResumeInfo) {
    if info.alternate_screen {
        parser.process(b"\x1b[?1049h");
        return;
    }
    let Some(history) = info.history.filter(|h| !h.lines.is_empty()) else {
        return;
    };
    let mut budget = 256 * 1024;
    for mut line in history.lines.into_iter().take(SCROLLBACK) {
        if line.len() + 1 > budget {
            break;
        }
        budget -= line.len() + 1;
        line.retain(|c| !c.is_control());
        parser.process(line.as_bytes());
        parser.process(b"\r\n");
    }
    for _ in 1..info.rows {
        parser.process(b"\r\n");
    }
}

fn close_host_attachment(
    shared: &HostShared,
    client: &robotou_server::Client,
    attached: Option<&robotou_server::Attached>,
    cleanup: HostCleanup,
    late: bool,
) {
    let HostCleanup { mode, turn } = cleanup;
    let turn = turn.unwrap_or_else(|| host_name_turn(client, &shared.session).enqueue());
    let _turn = turn.acquire();
    let kill = shared.instance.is_none()
        && (mode == HostClose::Kill
            || (late
                && mode == HostClose::Normal
                && attached.is_some_and(robotou_server::Attached::created)));
    let wait_for_end = if kill {
        match client.kill(&shared.session) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::debug!("ending terminal on the host failed: {error}");
                false
            }
        }
    } else {
        false
    };
    if let Some(attached) = attached {
        attached.detach();
    }
    if wait_for_end {
        wait_for_host_session_end(client, &shared.session);
    }
}

fn wait_for_host_session_end(client: &robotou_server::Client, session: &str) {
    let deadline = Instant::now() + HOST_NAME_REAP;
    loop {
        if client.is_closed() {
            return;
        }
        match client.list() {
            Ok(sessions) if sessions.iter().all(|running| running.name != session) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(HOST_NAME_POLL));
    }
}

fn process_host_output(shared: &HostShared, attachment: u64, bytes: &[u8]) {
    if !shared.is_current(attachment) {
        return;
    }
    let (changed, answers) = process_shell_output(
        &shared.parser,
        &shared.sync,
        &shared.integration,
        bytes,
        Instant::now(),
    );
    if !answers.is_empty() {
        shared.answer(attachment, answers);
    }
    if changed {
        shared.dirty.store(true, Ordering::Relaxed);
    }
}

fn complete_host_snapshot(shared: &HostShared, attachment: u64) {
    let mut sync = sync_lock(&shared.sync);
    let mut parser = lock(&shared.parser);
    let mut state = shared.state();
    if state.phase != HostPhase::Attached(attachment) || !state.snapshot_pending {
        return;
    }
    state.snapshot_pending = false;
    state.legacy_snapshot_since = None;
    let send_resize = std::mem::take(&mut state.deferred_resize);
    let target = state.current_size;
    let (changed, answers) = finish_output_locked(&mut sync, &mut parser);
    let resized = set_parser_size(&mut parser, target);
    if send_resize {
        state.operations.retain(|operation| {
            !matches!(
                operation,
                HostOperation::Resize {
                    target: HostTarget::Attachment(queued),
                    ..
                } if *queued == attachment
            )
        });
        state.operations.push_back(HostOperation::Resize {
            target: HostTarget::Attachment(attachment),
            size: target,
        });
        shared.changed.notify_all();
    }
    drop(state);
    drop(parser);
    drop(sync);
    shared.answer(attachment, answers);
    if changed || resized {
        shared.dirty.store(true, Ordering::Relaxed);
    }
}

fn flush_host_output(shared: &HostShared, attachment: u64) {
    if !shared.is_current(attachment) {
        return;
    }
    let (changed, answers) = finish_output(&shared.parser, &shared.sync);
    if !answers.is_empty() {
        shared.answer(attachment, answers);
    }
    if changed {
        shared.dirty.store(true, Ordering::Relaxed);
    }
}

fn resize_host_attachment(
    shared: &HostShared,
    attachment: u64,
    attached: &robotou_server::Attached,
    _size: Size,
) {
    let mut sync = sync_lock(&shared.sync);
    let mut parser = lock(&shared.parser);
    let mut state = shared.state();
    if state.phase != HostPhase::Attached(attachment) {
        return;
    }
    if state.snapshot_pending {
        state.deferred_resize = true;
        drop(state);
        drop(parser);
        drop(sync);
        return;
    }
    let target = state.current_size;
    let (changed, answers) = finish_output_locked(&mut sync, &mut parser);
    let resized = set_parser_size(&mut parser, target);
    drop(state);
    drop(parser);
    drop(sync);
    shared.answer(attachment, answers);
    if changed || resized {
        shared.dirty.store(true, Ordering::Relaxed);
    }

    // A remote write may block indefinitely; never hold UI or state locks across it.
    if let Err(error) = attached.resize(target.0, target.1) {
        tracing::debug!("terminal resize failed: {error}");
    }
}

fn spawn_host_reader(
    shared: Arc<HostShared>,
    attachment: u64,
    attached: robotou_server::Attached,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut snapshot_remaining = attached.snapshot_bytes();
        if snapshot_remaining == Some(0) {
            complete_host_snapshot(&shared, attachment);
        }
        let (code, was_detached) = loop {
            match attached.next() {
                Ok(Some(robotou_server::Incoming::Output(bytes))) => {
                    if !shared.is_current(attachment) {
                        return;
                    }
                    match snapshot_remaining {
                        Some(0) => process_host_output(&shared, attachment, &bytes),
                        Some(remaining) => {
                            let count = bytes.len() as u64;
                            if count <= remaining {
                                process_host_output(&shared, attachment, &bytes);
                                let left = remaining - count;
                                snapshot_remaining = Some(left);
                                if left == 0 {
                                    complete_host_snapshot(&shared, attachment);
                                }
                            } else {
                                let boundary = remaining as usize;
                                process_host_output(&shared, attachment, &bytes[..boundary]);
                                complete_host_snapshot(&shared, attachment);
                                snapshot_remaining = Some(0);
                                process_host_output(&shared, attachment, &bytes[boundary..]);
                            }
                        }
                        None => {
                            if !shared.note_legacy_snapshot_chunk(attachment, Instant::now()) {
                                snapshot_remaining = Some(0);
                            }
                            process_host_output(&shared, attachment, &bytes);
                            if bytes.len() < robotou_server::proto::CHUNK {
                                complete_host_snapshot(&shared, attachment);
                                snapshot_remaining = Some(0);
                            }
                        }
                    }
                }
                Ok(Some(robotou_server::Incoming::Exited(code))) => break (code, false),
                Ok(Some(robotou_server::Incoming::Detached)) => break (LOST, true),
                Ok(None) | Err(_) => break (LOST, false),
            }
        };
        flush_host_output(&shared, attachment);
        shared.attachment_ended(attachment, code, was_detached);
    })
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(target_os = "linux"))]
fn process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

/// Copies PTY output into the parser until the output ends, then marks the session exited.
fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    input: std::sync::mpsc::Sender<LocalWrite>,
    parser: Arc<Mutex<Parser>>,
    sync: Arc<Mutex<SyncStream>>,
    dirty: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    integration: Arc<Mutex<ProbeState>>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; READ_CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // This pane is the program's terminal: it answers the cursor position
                    // query (the Windows console host sends one at start and waits for it).
                    let (changed, answers) = process_shell_output(
                        &parser,
                        &sync,
                        &integration,
                        &buf[..n],
                        Instant::now(),
                    );
                    if !answers.is_empty() {
                        probe_lock(&integration).enqueue_write();
                        let _ = input.send(LocalWrite::Reply(answers));
                    }
                    if changed {
                        dirty.store(true, Ordering::Relaxed);
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let (changed, answers) = finish_output(&parser, &sync);
        if !answers.is_empty() {
            probe_lock(&integration).enqueue_write();
            let _ = input.send(LocalWrite::Reply(answers));
        }
        if changed {
            dirty.store(true, Ordering::Relaxed);
        }
        {
            let mut state = probe_lock(&integration);
            state.suspend(false);
        }
        exited.store(true, Ordering::Relaxed);
        dirty.store(true, Ordering::Relaxed);
    });
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    #[test]
    fn synchronized_output_markers_may_cross_chunks() {
        let now = Instant::now();
        let mut stream = SyncStream::default();
        assert_eq!(stream.push(b"plain\x1b[?20", now), [b"plain".to_vec()]);
        assert!(stream.push(b"26hhidden\x1b[?202", now).is_empty());
        assert_eq!(
            stream.push(b"6lafter", now),
            [b"hidden".to_vec(), b"after".to_vec()]
        );
    }

    #[test]
    fn cursor_query_flushes_the_frame_without_ending_sync() {
        let now = Instant::now();
        let mut stream = SyncStream::default();
        assert_eq!(
            stream.push(b"\x1b[?2026hab\x1b[6ncd", now),
            [b"ab\x1b[6n".to_vec()]
        );
        assert_eq!(stream.push(SYNC_END, now), [b"cd".to_vec()]);
    }

    #[test]
    fn cursor_queries_may_cross_every_chunk_boundary() {
        let now = Instant::now();
        for split in 1..CURSOR_QUERY.len() {
            let parser = Mutex::new(new_parser((4, 20)));
            let sync = Mutex::new(SyncStream::default());
            assert_eq!(
                process_output(&parser, &sync, &CURSOR_QUERY[..split], now),
                (false, Vec::new()),
                "outside sync at {split}"
            );
            assert_eq!(
                process_output(&parser, &sync, &CURSOR_QUERY[split..], now),
                (true, b"\x1b[1;1R".to_vec()),
                "outside sync at {split}"
            );

            let parser = Mutex::new(new_parser((4, 20)));
            let sync = Mutex::new(SyncStream::default());
            assert_eq!(
                process_output(&parser, &sync, b"\x1b[?2026hab", now),
                (false, Vec::new())
            );
            assert_eq!(
                process_output(&parser, &sync, &CURSOR_QUERY[..split], now),
                (false, Vec::new()),
                "inside sync at {split}"
            );
            assert_eq!(
                process_output(&parser, &sync, &CURSOR_QUERY[split..], now),
                (true, b"\x1b[1;3R".to_vec()),
                "inside sync at {split}"
            );
        }

        let parser = Mutex::new(new_parser((4, 20)));
        let sync = Mutex::new(SyncStream::default());
        let mut answers = Vec::new();
        for byte in CURSOR_QUERY {
            answers.extend(process_output(&parser, &sync, &[*byte], now).1);
        }
        assert_eq!(answers, b"\x1b[1;1R");
    }

    #[test]
    fn cursor_query_survives_a_timeout_between_its_prefix_and_last_byte() {
        let now = Instant::now();
        let parser = Mutex::new(new_parser((4, 20)));
        let sync = Mutex::new(SyncStream::default());
        assert_eq!(
            process_output(&parser, &sync, b"ab\x1b[6", now),
            (true, Vec::new())
        );
        assert_eq!(
            flush_stale_output(&parser, &sync, now + SYNC_TIMEOUT),
            (true, Vec::new())
        );
        assert_eq!(
            process_output(&parser, &sync, b"n", now + SYNC_TIMEOUT),
            (true, b"\x1b[1;3R".to_vec())
        );
    }

    #[test]
    fn synchronized_output_is_invisible_until_its_end_is_consumed() {
        let now = Instant::now();
        let parser = Mutex::new(new_parser((4, 30)));
        let sync = Mutex::new(SyncStream::default());
        assert!(process_output(&parser, &sync, b"stable", now).0);
        assert!(!process_output(&parser, &sync, b"\x1b[?2026h\x1b[2Jpartial", now).0);
        assert!(lock(&parser).screen().contents().contains("stable"));
        assert!(!process_output(&parser, &sync, b" complete", now).0);
        assert!(lock(&parser).screen().contents().contains("stable"));
        assert!(process_output(&parser, &sync, SYNC_END, now).0);
        let contents = lock(&parser).screen().contents();
        assert!(contents.contains("partial complete"), "{contents:?}");
        assert!(!contents.contains("stable"), "{contents:?}");
    }

    #[test]
    fn stale_synchronized_output_and_incomplete_escapes_are_released() {
        let now = Instant::now();
        let mut stream = SyncStream::default();
        assert!(stream.push(b"\x1b[?2026hframe", now).is_empty());
        assert_eq!(
            stream.flush_stale(now + SYNC_TIMEOUT),
            Some(b"frame".to_vec())
        );
        assert_eq!(stream.push(b"next", now), [b"next".to_vec()]);

        let mut stream = SyncStream::default();
        assert!(stream
            .push(b"plain\x1b", now)
            .iter()
            .any(|bytes| bytes == b"plain"));
        assert_eq!(stream.flush_stale(now + SYNC_TIMEOUT), Some(vec![0x1b]));
    }

    #[test]
    fn clear_discards_buffered_synchronized_output() {
        let now = Instant::now();
        let mut session = TermSession::detached("test", Path::new("."), (4, 30));
        assert!(!process_output(&session.parser, &session.sync, b"\x1b[?2026hpre-clear", now).0);
        session.clear().unwrap();
        process_output(&session.parser, &session.sync, SYNC_END, now);
        assert!(!session.flush_stale_sync(now + SYNC_TIMEOUT));
        assert!(!session
            .screen_with(|screen| screen.contents())
            .contains("pre-clear"));
    }

    #[test]
    fn local_resize_flushes_synchronized_output_at_the_old_width() {
        let now = Instant::now();
        let mut session = TermSession::detached("test", Path::new("."), (4, 80));
        let mut output = SYNC_START.to_vec();
        output.extend(std::iter::repeat_n(b'a', 80));
        output.push(b'B');
        assert!(!process_output(&session.parser, &session.sync, &output, now).0);

        session.resize((4, 92));
        process_output(&session.parser, &session.sync, SYNC_END, now);

        session.screen_with(|screen| {
            assert_eq!(screen.size().1.get(), 92);
            assert_eq!(screen.cell(1, 0).unwrap().contents(), "B");
        });
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    use robotou_core::shell_integration::{
        frame, IntegrationMetadata, KeymapClass, PathFlavor, ShellKind,
    };

    /// The state's data directory. History writes run on a background service, so the
    /// directory waits for it before it is removed; otherwise a late write recreates it.
    struct DataDir(tempfile::TempDir);

    impl DataDir {
        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    impl Drop for DataDir {
        fn drop(&mut self) {
            let _ = crate::history::settle_service();
        }
    }

    fn ready_state() -> (DataDir, ProbeState, LaunchToken) {
        let dir = DataDir(tempfile::tempdir().unwrap());
        let token = LaunchToken::new("abc123".into()).unwrap();
        let mut state = ProbeState::new(
            true,
            Some(token.clone()),
            dir.path().to_path_buf(),
            WorkspaceIdentity::local(Path::new("/workspace"), "bash-test"),
        );
        let now = Instant::now();
        for event in [
            IntegrationEvent::Handshake(IntegrationMetadata {
                token: token.clone(),
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Suspended,
                prompt_epoch: 0,
                ready: false,
                keymap: None,
            }),
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 1,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 1,
            },
            IntegrationEvent::Ready {
                token: token.clone(),
                prompt_epoch: 1,
                keymap: KeymapClass::Emacs,
                safe: true,
                queued: false,
            },
        ] {
            assert!(state.event(event, now).is_none());
        }
        state.set_focused(true);
        state.prompt_end();
        state.history = Some(WorkspaceHistory::open(
            &state.data_dir,
            state.identity.clone(),
        ));
        assert_eq!(state.eligible_epoch(), Some(1));
        (dir, state, token)
    }

    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for CaptureWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn unavailable_kept_transport() -> KeptProbe {
        KeptProbe {
            tx: Arc::new(Mutex::new(None)),
            watch: Arc::new(Mutex::new(None)),
            client: Arc::new(Mutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn kept_transport_never_falls_back_to_raw_probe_after_connection_failure() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        let item = state
            .input(UserInputKind::SafeEdit, true, Instant::now())
            .unwrap();
        let state = Arc::new(Mutex::new(state));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let tx = spawn_local_writer(
            Box::new(CaptureWriter(Arc::clone(&bytes))),
            Arc::clone(&state),
            ProbeTransport::Kept(unavailable_kept_transport()),
        );
        tx.send(LocalWrite::Probe(item)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(bytes.lock().unwrap().is_empty());
        assert!(probe_lock(&state).outstanding.is_none());
    }

    #[test]
    fn host_policy_state_has_no_probe_and_opens_no_history_store() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let state = ProbeState::new(
            false,
            None,
            dir.path().to_path_buf(),
            WorkspaceIdentity {
                location: "remote:test".into(),
                native_root: "/workspace".into(),
                shell_family: "bash".into(),
            },
        );
        assert!(!state.requested);
        assert!(state.history.is_none());
        assert!(state.history_spec().is_none());
    }

    #[test]
    fn ready_after_prompt_end_attaches_history_and_accepts_the_next_report() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, token) = ready_state();
        let now = Instant::now();
        for event in [
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 2,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 2,
            },
        ] {
            assert!(state.event(event, now).is_none());
        }
        state.history = None;
        let parser = Mutex::new(new_parser((24, 80)));
        let sync = Mutex::new(SyncStream::default());
        let integration = Mutex::new(state);

        let _ = process_shell_output(&parser, &sync, &integration, b"\x1b]133;B\x07", now);
        assert!(probe_lock(&integration).history.is_none());
        let ready = frame(&IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 2,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        });
        let _ = process_shell_output(&parser, &sync, &integration, &ready, now);

        {
            let mut state = probe_lock(&integration);
            assert!(state.history.is_some());
            assert_eq!(state.trailing_due, Some(now));
            let item = state
                .take_due_probe(now)
                .expect("an immediate probe is due");
            assert!(state.admit_probe(item, now));
        }
        let line = "echo late-ready";
        let report = frame(&IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 2,
            sequence: 9,
            cursor: line.len(),
            line: line.into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        let _ = process_shell_output(&parser, &sync, &integration, &report, now);
        assert_eq!(
            probe_lock(&integration)
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.line.as_str()),
            Some(line)
        );
    }

    #[test]
    fn history_attachment_rejects_changed_epoch_lost_eligibility_and_existing_store() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        // A spec captured for prompt 1 must not attach once prompt 2 has become eligible.
        let (_dir, mut state, token) = ready_state();
        state.history = None;
        let spec = state.history_spec().unwrap();
        let now = Instant::now();
        for event in [
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 2,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 2,
            },
            IntegrationEvent::Ready {
                token,
                prompt_epoch: 2,
                keymap: KeymapClass::Emacs,
                safe: true,
                queued: false,
            },
        ] {
            let _ = state.event(event, now);
        }
        state.prompt_end();
        assert_eq!(state.eligible_epoch(), Some(2));
        state.trailing_due = None;
        let integration = Mutex::new(state);
        attach_history_if_unchanged(&integration, spec, Instant::now());
        assert!(probe_lock(&integration).history.is_none());
        assert!(probe_lock(&integration).trailing_due.is_none());

        let (_dir, mut state, _) = ready_state();
        state.history = None;
        let spec = state.history_spec().unwrap();
        state.set_focused(false);
        let integration = Mutex::new(state);
        attach_history_if_unchanged(&integration, spec, Instant::now());
        assert!(probe_lock(&integration).history.is_none());

        let (_dir, mut state, _) = ready_state();
        state.history = None;
        let spec = state.history_spec().unwrap();
        let existing = WorkspaceHistory::open(&state.data_dir, state.identity.clone());
        state.history = Some(Arc::clone(&existing));
        state.trailing_due = None;
        let integration = Mutex::new(state);
        attach_history_if_unchanged(&integration, spec, Instant::now());
        assert!(Arc::ptr_eq(
            probe_lock(&integration).history.as_ref().unwrap(),
            &existing
        ));
        // Opening the same identity returns the same interned store, so the pointer alone cannot
        // tell rejection from reattachment; a rejected attachment also schedules no probe.
        assert!(probe_lock(&integration).trailing_due.is_none());
    }

    #[test]
    fn attachment_id_failure_leaves_kept_terminal_probe_disabled() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        state.transport_ready = false;
        assert!(state
            .input(UserInputKind::SafeEdit, true, Instant::now())
            .is_none());
        assert!(state.eligible_epoch().is_none());
    }

    #[test]
    fn established_kept_transport_enables_typed_probes_without_raw_bytes() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        let item = state
            .input(UserInputKind::SafeEdit, true, Instant::now())
            .unwrap();
        let state = Arc::new(Mutex::new(state));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let probe = KeptProbe {
            tx: Arc::new(Mutex::new(Some(probe_tx))),
            watch: Arc::new(Mutex::new(None)),
            client: Arc::new(Mutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let tx = spawn_local_writer(
            Box::new(CaptureWriter(Arc::clone(&bytes))),
            Arc::clone(&state),
            ProbeTransport::Kept(probe),
        );
        tx.send(LocalWrite::Probe(item)).unwrap();
        assert_eq!(
            probe_rx.recv_timeout(Duration::from_secs(1)).unwrap().0,
            item
        );
        assert!(bytes.lock().unwrap().is_empty());
    }

    #[test]
    fn blocked_user_write_survives_while_queued_probe_is_rejected() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        struct BlockingWriter {
            bytes: Arc<Mutex<Vec<u8>>>,
            gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        }
        impl Write for BlockingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.lock().unwrap().extend_from_slice(bytes);
                let (lock, changed) = &*self.gate;
                let mut state = lock.lock().unwrap();
                state.0 = true;
                changed.notify_all();
                while !state.1 {
                    state = changed.wait(state).unwrap();
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (_dir, mut state, _) = ready_state();
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        state.enqueue_write();
        let integration = Arc::new(Mutex::new(state));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let tx = spawn_local_writer(
            Box::new(BlockingWriter {
                bytes: Arc::clone(&bytes),
                gate: Arc::clone(&gate),
            }),
            Arc::clone(&integration),
            ProbeTransport::Direct,
        );
        tx.send(LocalWrite::User {
            bytes: b"x".to_vec(),
            kind: UserInputKind::SafeEdit,
        })
        .unwrap();
        tx.send(LocalWrite::Probe(item)).unwrap();
        let (lock, changed) = &*gate;
        let mut waiting = lock.lock().unwrap();
        while !waiting.0 {
            waiting = changed.wait(waiting).unwrap();
        }
        probe_lock(&integration).suspend(false);
        waiting.1 = true;
        changed.notify_all();
        drop(waiting);
        for _ in 0..100 {
            if bytes.lock().unwrap().as_slice() == b"x" {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                break;
            }
        }
        assert_eq!(bytes.lock().unwrap().as_slice(), b"x");
    }

    #[test]
    fn arbiter_cancels_unsent_probe_but_keeps_user_bytes() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, state, _token) = ready_state();
        let mut session = TermSession::detached("test", Path::new("/workspace"), (4, 40));
        session.integration = Arc::new(Mutex::new(state));
        let item = {
            let mut state = probe_lock(&session.integration);
            state
                .input(UserInputKind::SafeEdit, true, Instant::now())
                .unwrap()
        };
        probe_lock(&session.integration).suspend(false);
        session.unsent.extend_from_slice(b"x");
        assert!(!probe_lock(&session.integration).admit_probe(item, Instant::now()));
        assert_eq!(session.unsent(), b"x");
    }

    #[test]
    fn trailing_probe_and_timeout_are_enforced() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _token) = ready_state();
        let now = Instant::now();
        let first = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(first, now));
        assert!(state
            .input(
                UserInputKind::SafeEdit,
                true,
                now + Duration::from_millis(10)
            )
            .is_none());
        assert!(state.outstanding.is_some());
        state.outstanding = None;
        assert!(state
            .take_due_probe(now + Duration::from_millis(60))
            .is_some());
        state.scheduled = None;
        state.outstanding = Some((1, state.revision, state.generation, now));
        assert!(state
            .take_due_probe(now + Duration::from_millis(501))
            .is_none());
        assert!(state.outstanding.is_none());
        assert!(state.eligible_epoch().is_none());
    }

    #[test]
    fn delayed_prompt_does_not_clear_typeahead_taint() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, token) = ready_state();
        let now = Instant::now();
        assert!(state.input(UserInputKind::Enter, false, now).is_none());
        state.enqueue_write();
        state.begin_write(UserInputKind::Enter, b"\r");
        assert!(state
            .input(
                UserInputKind::SafeEdit,
                true,
                now + Duration::from_millis(1)
            )
            .is_none());
        state.enqueue_write();
        state.begin_write(UserInputKind::SafeEdit, b"x");
        for event in [
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 2,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 2,
            },
            IntegrationEvent::Ready {
                token,
                prompt_epoch: 2,
                keymap: KeymapClass::Emacs,
                safe: true,
                queued: false,
            },
        ] {
            state.event(event, now + Duration::from_millis(2));
        }
        state.prompt_end();
        state.set_focused(true);
        assert!(
            state.eligible_epoch().is_none(),
            "the whole next prompt is tainted"
        );
    }

    #[test]
    fn newer_live_prompt_does_not_restore_lost_application_focus() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, token) = ready_state();
        state.set_focused(false);
        let now = Instant::now();
        for event in [
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Prompt,
                prompt_epoch: 2,
            },
            IntegrationEvent::Phase {
                token: token.clone(),
                phase: ShellPhase::Editable,
                prompt_epoch: 2,
            },
            IntegrationEvent::Ready {
                token,
                prompt_epoch: 2,
                keymap: KeymapClass::Emacs,
                safe: true,
                queued: false,
            },
        ] {
            assert!(state.event(event, now).is_none());
        }
        state.prompt_end();
        assert!(!state.focused);
        assert!(state.eligible_epoch().is_none());
    }

    #[test]
    fn clear_all_invalidation_drops_outstanding_reports_snapshots_and_candidates() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, state, _) = ready_state();
        let mut session = TermSession::detached("clear-all", Path::new("/workspace"), (4, 40));
        session.integration = Arc::new(Mutex::new(state));
        {
            let mut state = probe_lock(&session.integration);
            let item = state
                .input(UserInputKind::SafeEdit, true, Instant::now())
                .unwrap();
            assert!(state.admit_probe(item, Instant::now()));
            state.scheduled = Some(item);
        }
        session.clear_history_state();
        let state = probe_lock(&session.integration);
        assert!(state.outstanding.is_none());
        assert!(state.scheduled.is_none());
        assert!(state.snapshot.is_none());
        assert!(state.pending.is_none());
    }

    #[test]
    fn rejecting_stale_probe_does_not_clear_newer_schedule() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        let now = Instant::now();
        let old = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        let newer = ProbeItem {
            generation: old.generation.wrapping_add(1),
            revision: old.revision.wrapping_add(1),
            ..old
        };
        state.scheduled = Some(newer);
        assert!(!state.admit_probe(old, now));
        assert_eq!(state.scheduled, Some(newer));
    }

    #[test]
    fn queued_probe_is_rejected_after_ingested_mode_change() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, state, _) = ready_state();
        let now = Instant::now();
        let integration = Mutex::new(state);
        let item = probe_lock(&integration)
            .input(UserInputKind::SafeEdit, true, now)
            .unwrap();
        let parser = Mutex::new(new_parser((24, 80)));
        let sync = Mutex::new(SyncStream::default());
        let _ = process_shell_output(&parser, &sync, &integration, b"\x1b[?2026h\x1b[?1049h", now);
        assert!(!probe_lock(&integration).admit_probe(item, now));
        assert!(probe_lock(&integration).sync_output);
    }

    #[test]
    fn mode_scanner_consumes_large_reads_from_the_first_byte() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        let mut bytes = b"prefix\x1b[?2026h\x1b[?1049h".to_vec();
        bytes.resize(8192, b'x');
        state.scan_modes(&bytes);
        assert!(state.sync_output);
        assert!(state.alternate_screen);
        assert_eq!(state.mode_scan, ModeScan::Ground);
    }

    #[test]
    fn mode_scanner_keeps_only_an_escape_sequence_split_across_reads() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        state.scan_modes(b"ordinary\x1b[?10");
        assert!(matches!(state.mode_scan, ModeScan::Private { .. }));
        state.scan_modes(b"49hrest");
        assert!(state.alternate_screen);
        assert_eq!(state.mode_scan, ModeScan::Ground);
    }

    #[test]
    fn long_private_mode_sequence_fences_contiguous_and_at_every_split() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sequence = b"\x1b[?25;1000;1002;1006;1049;2004h";
        for split in 0..=sequence.len() {
            let (_dir, mut state, _) = ready_state();
            let now = Instant::now();
            let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
            state.scan_modes(&sequence[..split]);
            state.scan_modes(&sequence[split..]);
            assert!(state.alternate_screen, "split {split}");
            assert!(state.bracketed_paste, "split {split}");
            assert!(!state.admit_probe(item, now), "split {split}");
        }
    }

    #[test]
    fn raw_mode_scanner_agrees_with_vt100_for_controls_inside_private_modes() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let controls = [
            ("DEL", 0x7f),
            ("BEL", 0x07),
            ("BS", 0x08),
            ("CR", 0x0d),
            ("LF", 0x0a),
            ("NUL", 0x00),
        ];
        for mode in [1, 1049] {
            for set in [true, false] {
                for (control_name, control) in controls {
                    let digits = mode.to_string();
                    let mut sequence = b"\x1b[?".to_vec();
                    sequence.push(digits.as_bytes()[0]);
                    sequence.push(control);
                    sequence.extend_from_slice(&digits.as_bytes()[1..]);
                    sequence.push(if set { b'h' } else { b'l' });
                    for split in 0..=sequence.len() {
                        let (_dir, mut state, _) = ready_state();
                        let now = Instant::now();
                        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
                        if !set {
                            if mode == 1 {
                                state.application_cursor = true;
                            } else {
                                state.alternate_screen = true;
                            }
                        }
                        state.scan_modes(&sequence[..split]);
                        state.scan_modes(&sequence[split..]);
                        assert!(
                            !state.admit_probe(item, now),
                            "mode {mode}, set {set}, control {control_name}, split {split}"
                        );

                        let mut parser = new_parser((24, 80));
                        if !set {
                            parser.process(format!("\x1b[?{mode}h").as_bytes());
                        }
                        parser.process(&sequence[..split]);
                        parser.process(&sequence[split..]);
                        let parser_mode = if mode == 1 {
                            parser.screen().application_cursor()
                        } else {
                            parser.screen().alternate_screen()
                        };
                        let scanner_mode = if mode == 1 {
                            state.application_cursor
                        } else {
                            state.alternate_screen
                        };
                        assert_eq!(
                            scanner_mode, parser_mode,
                            "mode {mode}, set {set}, control {control_name}, split {split}"
                        );
                        assert_eq!(parser_mode, set);
                    }
                }
            }
        }
    }

    #[test]
    fn can_and_sub_cancel_private_modes_in_scanner_and_vt100() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for mode in [1, 1049] {
            for (control_name, control) in [("CAN", 0x18), ("SUB", 0x1a)] {
                let mut sequence = b"\x1b[?".to_vec();
                sequence.push(control);
                sequence.extend_from_slice(mode.to_string().as_bytes());
                sequence.push(b'h');
                for split in 0..=sequence.len() {
                    let (_dir, mut state, _) = ready_state();
                    let now = Instant::now();
                    let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
                    state.scan_modes(&sequence[..split]);
                    state.scan_modes(&sequence[split..]);
                    assert!(
                        state.admit_probe(item, now),
                        "mode {mode}, control {control_name}, split {split}"
                    );

                    let mut parser = new_parser((24, 80));
                    parser.process(&sequence[..split]);
                    parser.process(&sequence[split..]);
                    let parser_mode = if mode == 1 {
                        parser.screen().application_cursor()
                    } else {
                        parser.screen().alternate_screen()
                    };
                    let scanner_mode = if mode == 1 {
                        state.application_cursor
                    } else {
                        state.alternate_screen
                    };
                    assert!(!parser_mode);
                    assert_eq!(scanner_mode, parser_mode);
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn kept_construction_on_windows_has_no_probe_transport() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (requested, transport) = kept_probe_configuration(true, "kept".into(), Some(42));
        assert!(!requested);
        assert!(transport.is_none());
    }

    #[test]
    fn framed_report_reaches_acceptance_contiguously_and_at_every_split() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let report_line = "echo accepted";
        let wire = frame(&IntegrationEvent::Report(LineReport {
            token: LaunchToken::new("abc123".into()).unwrap(),
            prompt_epoch: 1,
            sequence: 7,
            cursor: report_line.len(),
            line: report_line.into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        for split in 0..=wire.len() {
            let (_dir, mut state, _) = ready_state();
            let now = Instant::now();
            let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
            assert!(state.admit_probe(item, now));
            let parser = Mutex::new(new_parser((24, 80)));
            let sync = Mutex::new(SyncStream::default());
            let integration = Mutex::new(state);
            let _ = process_shell_output(&parser, &sync, &integration, &wire[..split], now);
            let _ = process_shell_output(&parser, &sync, &integration, &wire[split..], now);
            let state = probe_lock(&integration);
            assert_eq!(
                state
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.line.as_str()),
                Some(report_line),
                "valid report was not accepted at split {split}"
            );
            assert!(state.outstanding.is_none(), "split {split}");
        }
    }

    fn reported_line_session(line: &str, redisplay: bool) -> (DataDir, TermSession) {
        let (dir, mut state, token) = ready_state();
        let store = state.history.clone().unwrap();
        store.seed_for_test(&["echo hello"]);
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        let mut session = TermSession::detached("reported", Path::new("/workspace"), (4, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"$ ");
        let wire = frame(&IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 1,
            sequence: 17,
            cursor: line.len(),
            line: line.into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        let _ = process_shell_output(
            &session.parser,
            &session.sync,
            &session.integration,
            &wire,
            now,
        );
        if redisplay {
            let redraw = format!("\r\x1b[2K$ {line}");
            let _ = process_shell_output(
                &session.parser,
                &session.sync,
                &session.integration,
                redraw.as_bytes(),
                now,
            );
        }
        (dir, session)
    }

    fn reported_suggestion_session(redisplay: bool) -> (DataDir, TermSession) {
        reported_line_session("echo h", redisplay)
    }

    #[test]
    #[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
    fn conservative_completion_words_fail_closed_through_report_ingress() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane as _};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for line in ["cat a''b", "cat ~/f", "cat !x"] {
            let (_dir, session) = reported_line_session(line, true);
            assert!(
                session.completion_context().is_some(),
                "report ingress: {line}"
            );
            let mut pane = crate::TerminalPane::new_detached();
            pane.size = (4, 20);
            pane.sessions.push(session);
            pane.active = 0;
            pane.assistance_focused = true;
            assert_eq!(
                pane.handle_key(
                    KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
                    &mut Ctx::new(),
                ),
                robotou_core::Handled::Yes
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                pane.tick();
                if pane
                    .completion_popup
                    .as_ref()
                    .is_some_and(|popup| matches!(popup.status, crate::completion::Status::Error))
                {
                    break;
                }
                assert!(Instant::now() < deadline, "worker did not reject {line}");
                std::thread::yield_now();
            }
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
    fn popup_enter_and_mouse_accept_append_only_bytes_without_cr() {
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use robotou_core::{Ctx, Pane as _};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for mouse in [false, true] {
            let (_dir, session) = reported_suggestion_session(true);
            let context = session.completion_context().unwrap();
            let mut pane = crate::TerminalPane::new_detached();
            pane.sessions.push(session);
            pane.active = 0;
            pane.size = (4, 20);
            pane.assistance_focused = true;
            pane.completion_popup = Some(crate::completion::Popup {
                context: context.clone(),
                generation: 1,
                deadline: Instant::now() + crate::completion::PROVIDER_DEADLINE,
                status: crate::completion::Status::Ready(vec![crate::completion::Item {
                    value: "echo hello".into(),
                    insertion: "ello".into(),
                    kind: crate::completion::Kind::Command,
                    history_line: None,
                }]),
                selected: 0,
                first: 0,
                area: Some(ratatui::layout::Rect::new(0, 1, 20, 1)),
                hit_area: Some(ratatui::layout::Rect::new(0, 1, 20, 1)),
                displayed: None,
                visible_indices: Vec::new(),
                viewport_rows: 0,
            });
            let area = ratatui::layout::Rect::new(0, 0, 20, 5);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            pane.render(area, &mut buffer, true, &mut Vec::new());
            assert!(pane
                .completion_popup
                .as_ref()
                .and_then(crate::completion::Popup::displayed_selection)
                .is_some());
            let mut ctx = Ctx::new();
            if mouse {
                let hit = pane.completion_popup.as_ref().unwrap().hit_area.unwrap();
                pane.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: hit.x,
                        row: hit.y,
                        modifiers: KeyModifiers::NONE,
                    },
                    &mut ctx,
                );
            } else {
                pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut ctx);
            }
            assert_eq!(pane.sessions[0].unsent(), b"ello");
            assert!(!pane.sessions[0].unsent().contains(&b'\r'));
            assert!(pane.completion_popup.is_none());
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
    fn popup_never_accepts_before_draw_or_after_atomic_invalidation() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane as _};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let popup = |context: crate::completion::Context| crate::completion::Popup {
            context,
            generation: 1,
            deadline: Instant::now() + crate::completion::PROVIDER_DEADLINE,
            status: crate::completion::Status::Ready(vec![crate::completion::Item {
                value: "echo hello".into(),
                insertion: "ello".into(),
                kind: crate::completion::Kind::Command,
                history_line: None,
            }]),
            selected: 0,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        };

        let (_dir, session) = reported_suggestion_session(true);
        let context = session.completion_context().unwrap();
        let mut pane = crate::TerminalPane::new_detached();
        pane.size = (4, 20);
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;
        pane.completion_popup = Some(popup(context));
        pane.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert_eq!(pane.sessions[0].unsent(), b"\r");

        let (_dir, session) = reported_suggestion_session(true);
        let context = session.completion_context().unwrap();
        let mut pane = crate::TerminalPane::new_detached();
        pane.size = (4, 20);
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;
        pane.completion_popup = Some(popup(context));
        let area = ratatui::layout::Rect::new(0, 0, 20, 5);
        pane.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        process_shell_output(
            &pane.sessions[0].parser,
            &pane.sessions[0].sync,
            &pane.sessions[0].integration,
            b"notice",
            Instant::now(),
        );
        pane.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert_eq!(pane.sessions[0].unsent(), b"\r");
    }

    #[test]
    fn report_waits_for_redisplay_before_the_ghost_is_presented() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, session) = reported_suggestion_session(false);
        assert!(session
            .screen_with_suggestion((4, 20), |_, suggestion| suggestion)
            .is_none());
        let _ = process_shell_output(
            &session.parser,
            &session.sync,
            &session.integration,
            b"\r\x1b[2K$ echo h",
            Instant::now(),
        );
        let ghost = session
            .screen_with_suggestion((4, 20), |_, suggestion| suggestion)
            .unwrap();
        assert_eq!(ghost.cursor, (0, 8));
        assert_eq!(ghost.shown, "ello");
    }

    #[test]
    fn output_cannot_land_between_suggestion_capture_and_composition() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, session) = reported_suggestion_session(true);
        let parser = Arc::clone(&session.parser);
        let sync = Arc::clone(&session.sync);
        let integration = Arc::clone(&session.integration);
        let mut worker = None;
        let captured = session.screen_with_suggestion((4, 20), |_, suggestion| {
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            worker = Some(std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                process_shell_output(&parser, &sync, &integration, b"notice", Instant::now());
            }));
            started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            suggestion
        });
        assert_eq!(captured.unwrap().shown, "ello");
        worker.unwrap().join().unwrap();
        assert!(session
            .screen_with_suggestion((4, 20), |_, suggestion| suggestion)
            .is_none());
    }

    #[test]
    fn presentation_changes_hide_without_destroying_a_restorable_snapshot() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for output in [
            b"notice".as_slice(),
            b"\r\x1b[2Knotice".as_slice(),
            b"\x1b[3D".as_slice(),
        ] {
            let (_dir, mut session) = reported_suggestion_session(true);
            let displayed = session
                .screen_with_suggestion((4, 20), |_, suggestion| suggestion)
                .unwrap();
            let _ = process_shell_output(
                &session.parser,
                &session.sync,
                &session.integration,
                output,
                Instant::now(),
            );
            assert!(!session.accept_suggestion(&displayed).unwrap());
            assert!(session.unsent().is_empty());
            let _ = process_shell_output(
                &session.parser,
                &session.sync,
                &session.integration,
                b"\r\x1b[2K$ echo h",
                Instant::now(),
            );
            assert_eq!(
                session
                    .screen_with_suggestion((4, 20), |_, suggestion| suggestion)
                    .unwrap()
                    .shown,
                "ello"
            );
        }
    }

    #[test]
    fn presentation_changes_forward_right_and_end_natively() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for output in [
            b"notice".as_slice(),
            b"\r\x1b[2Knotice".as_slice(),
            b"\x1b[3D".as_slice(),
        ] {
            for code in [KeyCode::Right, KeyCode::End] {
                let (_dir, session) = reported_suggestion_session(true);
                let mut pane = crate::TerminalPane::new_detached();
                pane.sessions.push(session);
                pane.active = 0;
                let area = Rect::new(0, 0, 20, 5);
                pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
                assert!(pane.displayed_suggestion.is_some());
                let session = &pane.sessions[0];
                let _ = process_shell_output(
                    &session.parser,
                    &session.sync,
                    &session.integration,
                    output,
                    Instant::now(),
                );
                pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut Ctx::new());
                let native = if code == KeyCode::Right {
                    b"\x1b[C".as_slice()
                } else {
                    b"\x1b[F".as_slice()
                };
                assert!(pane.pending_writes().starts_with(native));
                assert!(!pane
                    .pending_writes()
                    .windows(4)
                    .any(|bytes| bytes == b"ello"));
            }
        }
    }

    #[test]
    fn wrapped_reported_lines_require_real_wrap_boundaries_and_visible_start() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let (_dir, state) = state_with_suggestion("abcdefgh", 8, &["abcdefghij"]);
        let mut wrapped = TermSession::detached("wrapped", Path::new("/workspace"), (3, 6));
        wrapped.integration = Arc::new(Mutex::new(state));
        lock(&wrapped.parser).process(b"abcdefgh");
        let ghost = wrapped
            .screen_with_suggestion((3, 6), |_, suggestion| suggestion)
            .unwrap();
        assert_eq!(ghost.cursor, (1, 2));
        assert_eq!(ghost.shown, "ij");

        let (_dir, state) = state_with_suggestion("abcdef gh", "abcdef gh".len(), &["abcdef ghij"]);
        let mut nonwrapped = TermSession::detached("nonwrapped", Path::new("/workspace"), (3, 6));
        nonwrapped.integration = Arc::new(Mutex::new(state));
        lock(&nonwrapped.parser).process(b"abcdef\r\n gh");
        assert!(nonwrapped
            .screen_with_suggestion((3, 6), |_, suggestion| suggestion)
            .is_none());

        let (_dir, state) =
            state_with_suggestion("abcdefghijklm", "abcdefghijklm".len(), &["abcdefghijklmn"]);
        let mut above = TermSession::detached("above", Path::new("/workspace"), (2, 6));
        above.integration = Arc::new(Mutex::new(state));
        lock(&above.parser).process(b"abcdefghijklm");
        assert!(above
            .screen_with_suggestion((2, 6), |_, suggestion| suggestion)
            .is_none());
    }

    #[test]
    fn agreement_handles_combining_wrap_prompt_repetition_and_transformed_text() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let combining = "printf e\u{301}";
        let (_dir, state) =
            state_with_suggestion(combining, combining.len(), &["printf e\u{301}x"]);
        let mut session = TermSession::detached("combining", Path::new("/workspace"), (2, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(combining.as_bytes());
        assert_eq!(
            session
                .screen_with_suggestion((2, 20), |_, suggestion| suggestion)
                .unwrap()
                .shown,
            "x"
        );

        let (_dir, state) = state_with_suggestion("abcdefg", 7, &["abcdefgh"]);
        let mut session = TermSession::detached("column-zero", Path::new("/workspace"), (2, 6));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"abcdefg");
        let ghost = session
            .screen_with_suggestion((2, 6), |_, suggestion| suggestion)
            .unwrap();
        assert_eq!(ghost.cursor, (1, 1));
        assert_eq!(ghost.shown, "h");

        let (_dir, state) = state_with_suggestion("echo hi", 7, &["echo hi there"]);
        let mut session = TermSession::detached("repeated-tail", Path::new("/workspace"), (2, 30));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"echo hi echo hi");
        assert_eq!(
            session
                .screen_with_suggestion((2, 30), |_, suggestion| suggestion)
                .unwrap()
                .shown,
            " there"
        );

        let (_dir, mut state, token) = ready_state();
        state
            .history
            .as_ref()
            .unwrap()
            .seed_for_test(&["echo \tthere"]);
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        let parser = Mutex::new(new_parser((2, 30)));
        lock(&parser).process(b"echo     ");
        let integration = Mutex::new(state);
        let report = frame(&IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 1,
            sequence: 41,
            cursor: "echo \t".len(),
            line: "echo \t".into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        let sync = Mutex::new(SyncStream::default());
        let _ = process_shell_output(&parser, &sync, &integration, &report, now);
        assert!(probe_lock(&integration).snapshot.is_none());
        let state = probe_lock(&integration);
        let parser = lock(&parser);
        assert!(displayed_suggestion(&state, parser.screen(), (2, 30)).is_none());
    }

    #[test]
    fn ghost_composition_uses_only_blank_complete_screen_cells() {
        use ratatui::buffer::{Buffer, CellDiffOption};
        use ratatui::layout::Rect;

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let (_dir, state) = state_with_suggestion("a中", "a中".len(), &["a中x"]);
        let mut wide_before = TermSession::detached("wide", Path::new("/workspace"), (1, 8));
        wide_before.integration = Arc::new(Mutex::new(state));
        lock(&wide_before.parser).process("a中".as_bytes());
        let area = Rect::new(0, 0, 8, 1);
        let mut base = Buffer::empty(area);
        let mut overlay = Buffer::empty(area);
        wide_before.screen_with_suggestion((1, 8), |screen, suggestion| {
            crate::view::draw_screen(area, &mut base, screen, true, None);
            crate::view::draw_screen(area, &mut overlay, screen, true, None);
            let ghost = suggestion.unwrap();
            crate::view::draw_ghost(area, &mut overlay, ghost.cursor, &ghost.shown);
        });
        assert_eq!(overlay[(1, 0)].symbol(), "中");
        assert_eq!(overlay[(2, 0)].diff_option, CellDiffOption::Skip);
        assert_eq!(overlay[(3, 0)].symbol(), "x");
        assert!(base
            .diff(&overlay)
            .iter()
            .all(|(x, _, _)| *x != 1 && *x != 2));

        let (_dir, state) = state_with_suggestion("a", 1, &["ax"]);
        let mut continuation =
            TermSession::detached("continuation", Path::new("/workspace"), (1, 8));
        continuation.integration = Arc::new(Mutex::new(state));
        lock(&continuation.parser).process("a中\x1b[3G".as_bytes());
        let mut continuation_base = Buffer::empty(area);
        let mut continuation_overlay = Buffer::empty(area);
        continuation.screen_with_suggestion((1, 8), |screen, suggestion| {
            crate::view::draw_screen(area, &mut continuation_base, screen, true, None);
            crate::view::draw_screen(area, &mut continuation_overlay, screen, true, None);
            assert!(suggestion.is_none());
        });
        assert!(continuation_base.diff(&continuation_overlay).is_empty());
        assert_eq!(continuation_overlay[(1, 0)].symbol(), "中");
        assert_eq!(
            continuation_overlay[(2, 0)].diff_option,
            CellDiffOption::Skip
        );

        let (_dir, state) = state_with_suggestion("echo h", 6, &["echo hello"]);
        let mut occupied = TermSession::detached("occupied", Path::new("/workspace"), (1, 12));
        occupied.integration = Arc::new(Mutex::new(state));
        lock(&occupied.parser).process(b"echo h\x1b[9GZ\x1b[7G");
        assert_eq!(
            occupied
                .screen_with_suggestion((1, 12), |_, suggestion| suggestion)
                .unwrap()
                .shown,
            "el"
        );

        let (_dir, state) = state_with_suggestion("echo h", 6, &["echo hello"]);
        let mut last = TermSession::detached("last", Path::new("/workspace"), (1, 6));
        last.integration = Arc::new(Mutex::new(state));
        lock(&last.parser).process(b"echo h");
        assert!(last
            .screen_with_suggestion((1, 6), |_, suggestion| suggestion)
            .is_none());
    }

    #[test]
    fn separately_delivered_prompt_end_after_ready_keeps_the_prompt_clean() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        state.prompt_end_serial = None;
        state.anchor_serial = None;
        assert!(state.eligible_epoch().is_none());
        let clean_from = state.clean_from;
        let parser = Mutex::new(new_parser((24, 80)));
        let sync = Mutex::new(SyncStream::default());
        let integration = Mutex::new(state);
        let _ = process_shell_output(
            &parser,
            &sync,
            &integration,
            b"\x1b]133;B\x07",
            Instant::now(),
        );
        let state = probe_lock(&integration);
        assert_eq!(state.clean_from, clean_from);
        assert_eq!(state.eligible_epoch(), Some(1));
    }

    #[test]
    fn report_associated_redraw_does_not_fence_the_accepted_snapshot() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, token) = ready_state();
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        let wire = frame(&IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 1,
            sequence: 8,
            cursor: 7,
            line: "echo ok".into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        let parser = Mutex::new(new_parser((24, 80)));
        let sync = Mutex::new(SyncStream::default());
        let integration = Mutex::new(state);
        let _ = process_shell_output(&parser, &sync, &integration, &wire, now);
        let _ = process_shell_output(
            &parser,
            &sync,
            &integration,
            b"\x1b[32m\x1b[2C\x1b[K\x1b[r\r",
            now,
        );
        let state = probe_lock(&integration);
        assert_eq!(
            state
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.line.as_str()),
            Some("echo ok")
        );
        assert!(state.safe_since_ready);
    }

    #[test]
    fn string_sequences_and_cancellation_agree_with_vt100() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cases = [
            ("OSC BEL", b"\x1b]0;?1049h\x07".as_slice()),
            ("OSC ST", b"\x1b]0;?1049h\x1b\\".as_slice()),
            ("DCS ST", b"\x1bP?1049h\x1b\\".as_slice()),
            ("OSC CAN", b"\x1b]0;?1049h\x18".as_slice()),
        ];
        for (name, sequence) in cases {
            for split in 0..=sequence.len() {
                let (_dir, mut state, _) = ready_state();
                let now = Instant::now();
                let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
                state.scan_modes(&sequence[..split]);
                state.scan_modes(&sequence[split..]);

                let mut parser = new_parser((24, 80));
                parser.process(&sequence[..split]);
                parser.process(&sequence[split..]);
                assert_eq!(
                    state.application_cursor,
                    parser.screen().application_cursor(),
                    "{name}, split {split}"
                );
                assert_eq!(
                    state.alternate_screen,
                    parser.screen().alternate_screen(),
                    "{name}, split {split}"
                );
                assert_eq!(state.mode_scan, ModeScan::Ground, "{name}, split {split}");
                assert!(state.admit_probe(item, now), "{name}, split {split}");
            }
        }
    }

    #[test]
    fn interrupted_strings_expose_following_mode_controls_at_every_split() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let strings = [
            ("OSC", b"\x1b]0;interrupted".as_slice()),
            ("DCS", b"\x1bPinterrupted".as_slice()),
            ("APC", b"\x1b_interrupted".as_slice()),
        ];
        for (string_name, string) in strings {
            for mode in [1, 1049] {
                let mut sequence = string.to_vec();
                sequence.extend_from_slice(format!("\x1b[?{mode}h").as_bytes());
                for split in 0..=sequence.len() {
                    let (_dir, mut state, _) = ready_state();
                    let now = Instant::now();
                    let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
                    state.scan_modes(&sequence[..split]);
                    state.scan_modes(&sequence[split..]);
                    assert!(
                        !state.admit_probe(item, now),
                        "{string_name}, mode {mode}, split {split}"
                    );

                    let mut parser = new_parser((24, 80));
                    parser.process(&sequence[..split]);
                    parser.process(&sequence[split..]);
                    let parser_mode = if mode == 1 {
                        parser.screen().application_cursor()
                    } else {
                        parser.screen().alternate_screen()
                    };
                    let scanner_mode = if mode == 1 {
                        state.application_cursor
                    } else {
                        state.alternate_screen
                    };
                    assert!(parser_mode, "{string_name}, mode {mode}, split {split}");
                    assert_eq!(
                        scanner_mode, parser_mode,
                        "{string_name}, mode {mode}, split {split}"
                    );
                }
            }
        }
    }

    #[test]
    fn decstr_after_application_cursor_mode_fences_at_every_split() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sequence = b"\x1b[!p";
        for split in 0..=sequence.len() {
            let (_dir, mut state, _) = ready_state();
            let now = Instant::now();
            let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
            state.application_cursor = true;
            let before = state.generation;
            state.scan_modes(&sequence[..split]);
            state.scan_modes(&sequence[split..]);
            // The scan itself must fence: the mode set above already makes admission fail.
            assert_ne!(state.generation, before, "split {split}");
            assert!(state.scheduled.is_none(), "split {split}");
            assert!(!state.admit_probe(item, now), "split {split}");

            let mut parser = new_parser((24, 80));
            parser.process(b"\x1b[?1h");
            assert!(parser.screen().application_cursor());
            parser.process(&sequence[..split]);
            parser.process(&sequence[split..]);
            // The pinned vt100 keeps application cursor mode across DECSTR; the scanner fences
            // regardless, so this only records the parser's behaviour.
            assert!(parser.screen().application_cursor(), "split {split}");
        }
    }

    #[test]
    fn private_marker_and_intermediate_csis_fence_at_every_split() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for sequence in [
            b"\x1b[>4;1m".as_slice(),
            b"\x1b[=1c",
            b"\x1b[!p",
            b"\x1b[ q",
        ] {
            for split in 0..=sequence.len() {
                let (_dir, mut state, _) = ready_state();
                let now = Instant::now();
                let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
                state.scan_modes(&sequence[..split]);
                state.scan_modes(&sequence[split..]);
                assert!(!state.admit_probe(item, now), "{sequence:?}, split {split}");
            }
        }
    }

    #[test]
    fn ordinary_two_byte_and_charset_escapes_do_not_fence() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for sequence in [
            b"\x1b7".as_slice(),
            b"\x1b8",
            b"\x1bD",
            b"\x1bE",
            b"\x1bM",
            b"\x1bH",
            b"\x1b(B",
            b"\x1b)0",
            b"\x1b*B",
            b"\x1b+B",
        ] {
            for split in 0..=sequence.len() {
                let (_dir, mut state, _) = ready_state();
                let now = Instant::now();
                let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
                state.scan_modes(&sequence[..split]);
                state.scan_modes(&sequence[split..]);
                assert_eq!(
                    state.mode_scan,
                    ModeScan::Ground,
                    "{sequence:?}, split {split}"
                );
                assert!(state.admit_probe(item, now), "{sequence:?}, split {split}");
            }
        }
    }

    #[test]
    fn unknown_escape_and_unsafe_ansi_modes_fence_assistance() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for sequence in [
            b"\x1bZ".as_slice(),
            b"\x1b=",
            b"\x1b>",
            b"\x1bc",
            b"\x1b[4h",
            b"\x1b[4l",
            b"\x1b[?1:",
        ] {
            let (_dir, mut state, _) = ready_state();
            let now = Instant::now();
            let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
            state.scheduled = Some(item);
            state.scan_modes(sequence);
            assert!(state.scheduled.is_none(), "{sequence:?}");
            assert!(!state.admit_probe(item, now), "{sequence:?}");
        }
    }

    #[test]
    fn overflowing_private_mode_parameter_fences_assistance() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        state.scheduled = Some(item);
        state.scan_modes(b"\x1b[?123456h");
        assert!(state.scheduled.is_none());
        assert!(!state.admit_probe(item, now));
        assert!(!state.safe_since_ready);
    }

    #[test]
    fn current_and_late_daemon_rejections_both_suspend() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut current, _) = ready_state();
        let item = current
            .input(UserInputKind::SafeEdit, true, Instant::now())
            .unwrap();
        assert!(current.admit_probe(item, Instant::now()));
        current.probe_rejected(item);
        assert!(current.write_failed && current.outstanding.is_none());

        let (_dir, mut late, token) = ready_state();
        let item = late
            .input(UserInputKind::SafeEdit, true, Instant::now())
            .unwrap();
        assert!(late.admit_probe(item, Instant::now()));
        late.outstanding = None;
        late.event(
            IntegrationEvent::Phase {
                token,
                phase: ShellPhase::Prompt,
                prompt_epoch: item.epoch + 1,
            },
            Instant::now(),
        );
        late.probe_rejected(item);
        assert!(late.write_failed && late.outstanding.is_none());
    }

    #[test]
    fn unsafe_write_count_fences_multicommand_typeahead_and_multiline_paste() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, token) = ready_state();
        let now = Instant::now();
        assert!(state.input(UserInputKind::Enter, false, now).is_none());
        state.enqueue_write();
        state.begin_write(UserInputKind::Enter, b"\r");
        state.enqueue_write();
        state.begin_write(UserInputKind::Programmatic, b"ls\r");
        assert_eq!(state.clean_from, 3);
        for epoch in 2..=3 {
            for event in [
                IntegrationEvent::Phase {
                    token: token.clone(),
                    phase: ShellPhase::Prompt,
                    prompt_epoch: epoch,
                },
                IntegrationEvent::Phase {
                    token: token.clone(),
                    phase: ShellPhase::Editable,
                    prompt_epoch: epoch,
                },
                IntegrationEvent::Ready {
                    token: token.clone(),
                    prompt_epoch: epoch,
                    keymap: robotou_core::shell_integration::KeymapClass::Emacs,
                    safe: true,
                    queued: false,
                },
            ] {
                let _ = state.event(event, now);
            }
            state.prompt_end();
        }
        assert_eq!(state.eligible_epoch(), Some(3));

        state.enqueue_write();
        state.begin_write(UserInputKind::Paste, b"a\nb\nc");
        assert_eq!(state.clean_from, 6);
    }

    #[test]
    fn cumulative_foreign_notices_do_not_lose_out_of_order_counts() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        state.foreign_input(2, 5, true);
        let clean_from = state.clean_from;
        state.foreign_input(1, 3, false);
        assert_eq!(state.foreign_count, 5);
        assert_eq!(state.foreign_sequence, 2);
        assert_eq!(state.clean_from, clean_from);
    }

    #[test]
    fn attested_and_fallback_counters_select_the_conservative_bytes() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, _) = ready_state();
        state.enqueue_write();
        state.begin_write(UserInputKind::Programmatic, &[0x07, 0x18]);
        assert_eq!(
            state.prompt_bytes, 1,
            "attested counts Ctrl-X but not Ctrl-G"
        );

        let (_dir, mut state, _) = ready_state();
        state.attested = false;
        state.enqueue_write();
        state.begin_write(UserInputKind::Programmatic, &[0x07, 0x18]);
        assert_eq!(state.prompt_bytes, 2, "fallback counts every control byte");
    }

    #[test]
    fn stale_report_is_dropped_and_history_needs_enter_start_and_ack() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut state, token) = ready_state();
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        state.revision += 1;
        state.event(
            IntegrationEvent::Report(LineReport {
                token: token.clone(),
                prompt_epoch: 1,
                sequence: 1,
                cursor: 8,
                line: "echo one".into(),
                cwd: "/workspace".into(),
                privacy: Privacy::Eligible,
            }),
            now,
        );
        assert!(state.snapshot.is_none());

        state.revision = item.revision;
        state.generation = item.generation;
        state.outstanding = Some((1, item.revision, item.generation, now));
        state.event(
            IntegrationEvent::Report(LineReport {
                token: token.clone(),
                prompt_epoch: 1,
                sequence: 2,
                cursor: 8,
                line: "echo two".into(),
                cwd: "/workspace".into(),
                privacy: Privacy::Eligible,
            }),
            now,
        );
        assert!(state.snapshot.is_some());
        assert!(state.input(UserInputKind::Enter, false, now).is_none());
        assert!(state.pending.is_some());
        let store = state.history.clone().unwrap();
        assert!(state
            .event(
                IntegrationEvent::History {
                    token: token.clone(),
                    ack: HistoryAck {
                        prompt_epoch: 1,
                        report_sequence: 2,
                        added: true
                    },
                },
                now,
            )
            .is_none());
        state.pending = Some(PendingHistory {
            epoch: 1,
            sequence: 2,
            line: "echo two".into(),
            saw_command_start: true,
            store_generation: store.generation(),
            disk_generation: store.disk_generation(),
            store,
        });
        let pending = state
            .event(
                IntegrationEvent::History {
                    token,
                    ack: HistoryAck {
                        prompt_epoch: 1,
                        report_sequence: 2,
                        added: true,
                    },
                },
                now,
            )
            .unwrap();
        assert_eq!(pending.line, "echo two");
        assert!(pending.store.commit(
            pending.line,
            pending.store_generation,
            pending.disk_generation
        ));
    }

    #[test]
    fn only_one_d1_keystroke_can_schedule_a_probe() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for bytes in [
            b"x".as_slice(),
            b"\x7f",
            b"\x08",
            b"\x1b[3~",
            b"\x1b[C",
            b"\x01",
        ] {
            assert!(is_d1_key(bytes), "{bytes:?}");
        }
        for bytes in ["é".as_bytes(), b"xy", b"\t", b"\x1bOC", b"\x03"] {
            assert!(!is_d1_key(bytes), "{bytes:?}");
        }
        let (_dir, state, _token) = ready_state();
        let mut session = TermSession::detached("test", Path::new("/workspace"), (4, 40));
        session.integration = Arc::new(Mutex::new(state));
        session
            .write_user(b"x", UserInputKind::SafeEdit, true)
            .unwrap();
        assert_eq!(session.unsent(), b"x\x1b[779~");
        session
            .write_user(b"xy", UserInputKind::SafeEdit, true)
            .unwrap();
        assert_eq!(session.unsent(), b"x\x1b[779~xy");
    }

    #[test]
    fn snapshot_never_restores_eligibility() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (dir, _state, token) = ready_state();
        let mut state = ProbeState::new(
            true,
            None,
            dir.path().to_path_buf(),
            WorkspaceIdentity::local(Path::new("/workspace"), "bash"),
        );
        state.event(
            IntegrationEvent::Snapshot(IntegrationMetadata {
                token,
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Editable,
                prompt_epoch: 9,
                ready: true,
                keymap: Some(KeymapClass::Emacs),
            }),
            Instant::now(),
        );
        state.set_focused(true);
        state.prompt_end();
        assert!(state.eligible_epoch().is_none());
    }

    fn state_with_suggestion(
        prefix: &str,
        cursor: usize,
        entries: &[&str],
    ) -> (DataDir, ProbeState) {
        let (dir, mut state, _) = ready_state();
        let store = state.history.clone().unwrap();
        store.seed_for_test(entries);
        state.snapshot = Some(Snapshot {
            epoch: 1,
            sequence: 9,
            revision: state.revision,
            cursor,
            line: prefix.to_string(),
            cwd: PathBuf::from("/workspace"),
            eligible: true,
            store_generation: store.generation(),
            disk_generation: store.disk_generation(),
            store,
        });
        (dir, state)
    }

    #[test]
    fn suggestion_is_the_newest_exact_extension_of_a_current_eol_report() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, state) = state_with_suggestion(
            "echo h",
            "echo h".len(),
            &["echo hello", "echo hi", "Echo hello"],
        );
        assert_eq!(
            state.suggestion().map(|(_, _, suffix)| suffix),
            Some("ello".into())
        );

        let (_dir, midline) = state_with_suggestion("echo h", 4, &["echo hello"]);
        assert!(midline.suggestion().is_none());
        let (_dir, missing) = state_with_suggestion("echo z", "echo z".len(), &["echo hello"]);
        assert!(missing.suggestion().is_none());
    }

    #[test]
    fn live_exclusions_skip_stale_ring_entries_for_draw_and_acceptance() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        crate::history::configure_policy(true, Vec::new()).unwrap();
        crate::history::wait_service();
        let (dir, mut state, token) = ready_state();
        let store = state.history.clone().unwrap();
        assert!(store.commit(
            "echo disk-marker".into(),
            store.generation(),
            store.disk_generation()
        ));
        crate::history::wait_service();
        store.seed_for_test(&["echo hidden", "echo hello"]);

        let lock_path = store.path().with_extension("lock");
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .unwrap();
        lock_file.lock().unwrap();
        crate::history::configure_policy(true, vec!["echo hidden".into()]).unwrap();

        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        let mut session = TermSession::detached("live-policy", Path::new("/workspace"), (3, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"\r\x1b[2K$ echo h");
        let report = frame(&IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 1,
            sequence: 31,
            cursor: "echo h".len(),
            line: "echo h".into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        let _ = process_shell_output(
            &session.parser,
            &session.sync,
            &session.integration,
            &report,
            now,
        );
        let mut pane = crate::TerminalPane::new_detached();
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;
        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        assert_eq!(buf[(8, 1)].symbol(), "e");
        assert_eq!(pane.displayed_suggestion.as_ref().unwrap().1.suffix, "ello");

        pane.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert_eq!(pane.pending_writes(), b"ello");

        lock_file.unlock().unwrap();
        crate::history::configure_policy(true, Vec::new()).unwrap();
        crate::history::wait_service();
        drop(dir);
    }

    #[test]
    #[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
    fn popup_history_commands_use_live_policy_while_scrub_is_held() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane as _};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        crate::history::configure_policy(true, Vec::new()).unwrap();
        crate::history::wait_service();
        let (_dir, session) = reported_suggestion_session(true);
        let context = session.completion_context().unwrap();
        let lock_path = context.history.path().with_extension("lock");
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .unwrap();
        lock_file.lock().unwrap();
        crate::history::configure_policy(true, vec!["echo hidden".into()]).unwrap();

        let mut pane = crate::TerminalPane::new_detached();
        pane.size = (4, 20);
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;
        pane.completion_popup = Some(crate::completion::Popup {
            context,
            generation: 1,
            deadline: Instant::now() + crate::completion::PROVIDER_DEADLINE,
            status: crate::completion::Status::Ready(vec![
                crate::completion::Item {
                    value: "echo hidden".into(),
                    insertion: "idden".into(),
                    kind: crate::completion::Kind::Command,
                    history_line: Some("echo hidden".into()),
                },
                crate::completion::Item {
                    value: "echo hello".into(),
                    insertion: "ello".into(),
                    kind: crate::completion::Kind::Command,
                    history_line: Some("echo hello".into()),
                },
            ]),
            selected: 0,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        });
        let area = ratatui::layout::Rect::new(0, 0, 20, 5);
        pane.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        assert_eq!(
            pane.completion_popup
                .as_ref()
                .and_then(crate::completion::Popup::displayed_selection)
                .unwrap()
                .item
                .value,
            "echo hello"
        );
        pane.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert_eq!(pane.pending_writes(), b"ello");

        lock_file.unlock().unwrap();
        crate::history::configure_policy(true, Vec::new()).unwrap();
        crate::history::wait_service();
    }

    #[test]
    fn stale_suspended_and_disabled_snapshots_have_no_suggestion() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut stale) = state_with_suggestion("echo h", "echo h".len(), &["echo hello"]);
        let _ = stale.input(UserInputKind::SafeEdit, true, Instant::now());
        assert!(stale.suggestion().is_none());

        let (_dir, mut suspended) =
            state_with_suggestion("echo h", "echo h".len(), &["echo hello"]);
        suspended.suspend(false);
        assert!(suspended.suggestion().is_none());

        let (_dir, mut disabled) = state_with_suggestion("echo h", "echo h".len(), &["echo hello"]);
        disabled.enabled = false;
        assert!(disabled.suggestion().is_none());
    }

    fn suggestion_pane() -> (DataDir, crate::TerminalPane) {
        let (dir, state) = state_with_suggestion("echo h", "echo h".len(), &["echo hello"]);
        let mut session = TermSession::detached("test", Path::new("/workspace"), (3, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"\x1b[31m$ \x1b[0mecho h");
        let mut pane = crate::TerminalPane::new_detached();
        pane.size = (3, 20);
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;
        (dir, pane)
    }

    #[test]
    fn right_and_end_accept_only_the_suffix_as_ordinary_input() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use ratatui::style::{Color, Modifier};
        use robotou_core::{Ctx, Handled, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for code in [KeyCode::Right, KeyCode::End] {
            let (_dir, mut pane) = suggestion_pane();
            let area = Rect::new(0, 0, 20, 4);
            let mut buf = Buffer::empty(area);
            pane.render(area, &mut buf, true, &mut Vec::new());
            assert_eq!(buf[(8, 1)].symbol(), "e", "grey suffix was not drawn");
            assert_eq!(buf[(8, 1)].fg, Color::DarkGray);
            assert!(
                !buf[(8, 1)].modifier.contains(Modifier::DIM),
                "the cursor cell"
            );
            assert!(buf[(8, 1)].modifier.contains(Modifier::REVERSED));
            assert!(buf[(9, 1)].modifier.contains(Modifier::DIM));

            let mut ctx = Ctx::new();
            assert_eq!(
                pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ctx),
                Handled::Yes
            );
            assert_eq!(pane.pending_writes(), b"ello");
            assert!(!pane.pending_writes().contains(&b'\r'));
            assert!(pane.sessions[0].current_suggestion().is_none());
            assert!(ctx.is_empty());
        }
    }

    #[test]
    fn composed_suggestion_keeps_the_terminal_caret_at_the_cursor_cell() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::{Position, Rect};
        use robotou_core::Pane;

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut pane) = suggestion_pane();
        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        assert_eq!(
            robotou_core::caret::take(&mut buf, area),
            Some(Position::new(8, 1))
        );
        assert_eq!(buf[(8, 1)].symbol(), "e");
    }

    #[test]
    fn a_suggestion_starting_with_the_caret_bar_glyph_stays_visible_after_caret_extraction() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::{Position, Rect};
        use robotou_core::{Ctx, Handled, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (dir, state) = state_with_suggestion("echo ", "echo ".len(), &["echo \u{258f}x"]);
        let mut session = TermSession::detached("test", Path::new("/workspace"), (3, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"$ echo ");
        let mut pane = crate::TerminalPane::new_detached();
        pane.size = (3, 20);
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;

        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        assert_eq!(
            robotou_core::caret::take(&mut buf, area),
            Some(Position::new(7, 1))
        );
        assert_eq!(
            buf[(7, 1)].symbol(),
            "\u{258f}",
            "the suffix's first character was erased"
        );
        assert_eq!(buf[(8, 1)].symbol(), "x");

        let mut ctx = Ctx::new();
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &mut ctx),
            Handled::Yes
        );
        assert_eq!(pane.pending_writes(), "\u{258f}x".as_bytes());
        drop(dir);
    }

    #[test]
    fn accepted_robotou_text_is_unsafe_and_does_not_schedule_a_followup_probe() {
        use robotou_core::Pane;

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut pane) = suggestion_pane();
        let area = ratatui::layout::Rect::new(0, 0, 20, 4);
        pane.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        let displayed = pane.displayed_suggestion.as_ref().unwrap().1.clone();
        assert!(pane.sessions[0].accept_suggestion(&displayed).unwrap());
        let state = probe_lock(&pane.sessions[0].integration);
        assert!(state.snapshot.is_none());
        assert!(state.scheduled.is_none());
        assert!(state.outstanding.is_none());
        assert!(state.eligible_epoch().is_none());
    }

    #[test]
    fn report_after_last_draw_is_not_accepted_before_it_is_displayed() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (dir, mut state, token) = ready_state();
        state
            .history
            .as_ref()
            .unwrap()
            .seed_for_test(&["echo hello"]);
        let now = Instant::now();
        let item = state.input(UserInputKind::SafeEdit, true, now).unwrap();
        assert!(state.admit_probe(item, now));
        let mut session = TermSession::detached("reported", Path::new("/workspace"), (3, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"\r\x1b[2K$ echo h");
        let mut pane = crate::TerminalPane::new_detached();
        pane.sessions.push(session);
        pane.active = 0;
        pane.assistance_focused = true;
        let area = Rect::new(0, 0, 20, 4);
        pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        assert!(pane.displayed_suggestion.is_none());

        let report = frame(&IntegrationEvent::Report(LineReport {
            token,
            prompt_epoch: 1,
            sequence: 23,
            cursor: "echo h".len(),
            line: "echo h".into(),
            cwd: "/workspace".into(),
            privacy: Privacy::Eligible,
        }));
        let session = &pane.sessions[0];
        let _ = process_shell_output(
            &session.parser,
            &session.sync,
            &session.integration,
            &report,
            now,
        );
        pane.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert!(pane.pending_writes().starts_with(b"\x1b[F"));
        assert!(!pane
            .pending_writes()
            .windows(4)
            .any(|bytes| bytes == b"ello"));
        drop(dir);
    }

    #[test]
    fn ring_replacement_after_draw_forwards_the_original_key() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut pane) = suggestion_pane();
        let area = Rect::new(0, 0, 20, 4);
        pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        let store = probe_lock(&pane.sessions[0].integration)
            .snapshot
            .as_ref()
            .unwrap()
            .store
            .clone();
        store.seed_for_test(&["echo howdy"]);

        pane.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert!(pane.pending_writes().starts_with(b"\x1b[F"));
        assert!(!pane
            .pending_writes()
            .windows(4)
            .any(|bytes| bytes == b"ello"));
        assert!(!pane
            .pending_writes()
            .windows(4)
            .any(|bytes| bytes == b"owdy"));
    }

    #[test]
    fn unicode_suggestion_acceptance_keeps_the_exact_utf8_suffix() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, state) = state_with_suggestion("echo ", "echo ".len(), &["echo 中e\u{0301}😀"]);
        let mut session = TermSession::detached("unicode", Path::new("/workspace"), (3, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"echo ");
        let displayed = session
            .screen_with_suggestion((3, 20), |_, suggestion| suggestion)
            .unwrap();
        assert_eq!(displayed.suffix, "中e\u{0301}😀");
        assert!(session.accept_suggestion(&displayed).unwrap());
        assert_eq!(session.unsent(), displayed.suffix.as_bytes());
    }

    #[test]
    fn absent_suggestions_forward_right_and_end_natively() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for code in [KeyCode::Right, KeyCode::End] {
            let (_dir, mut pane) = suggestion_pane();
            probe_lock(&pane.sessions[0].integration).snapshot = None;
            let mut ctx = Ctx::new();
            pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ctx);
            let native = if code == KeyCode::Right {
                b"\x1b[C".as_slice()
            } else {
                b"\x1b[F"
            };
            let mut expected = native.to_vec();
            expected.extend_from_slice(REPORT_PROBE);
            assert_eq!(pane.pending_writes(), expected);
        }
    }

    #[test]
    fn every_ineligible_snapshot_draws_nothing_and_forwards_both_keys() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use ratatui::style::Color;
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for condition in ["midline", "missing", "stale", "suspended", "off"] {
            for code in [KeyCode::Right, KeyCode::End] {
                let (_dir, mut pane) = suggestion_pane();
                {
                    let mut state = probe_lock(&pane.sessions[0].integration);
                    match condition {
                        "midline" => state.snapshot.as_mut().unwrap().cursor = 2,
                        "missing" => state.snapshot.as_mut().unwrap().line = "echo z".into(),
                        "stale" => {
                            let _ = state.input(UserInputKind::SafeEdit, true, Instant::now());
                        }
                        "suspended" => state.suspend(false),
                        "off" => state.enabled = false,
                        _ => unreachable!(),
                    }
                }
                let area = Rect::new(0, 0, 20, 4);
                let mut buf = Buffer::empty(area);
                pane.render(area, &mut buf, true, &mut Vec::new());
                assert_ne!(buf[(8, 1)].fg, Color::DarkGray, "{condition}");

                let mut ctx = Ctx::new();
                pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ctx);
                let native = if code == KeyCode::Right {
                    b"\x1b[C".as_slice()
                } else {
                    b"\x1b[F"
                };
                assert!(
                    pane.pending_writes().starts_with(native),
                    "{condition}: {code:?}"
                );
                assert!(!pane
                    .pending_writes()
                    .windows(b"ello".len())
                    .any(|bytes| bytes == b"ello"));
            }
        }
    }

    #[test]
    fn selection_scrollback_hidden_cursor_and_application_mode_hide_the_ghost() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let area = ratatui::layout::Rect::new(0, 0, 20, 4);
        let (_dir, mut selected) = suggestion_pane();
        selected.selection = Some(crate::selection::Selection::at((0, 0)));
        selected.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        assert!(selected.displayed_suggestion.is_none());

        let (_dir, mut scrolled) = suggestion_pane();
        {
            let mut parser = lock(&scrolled.sessions[0].parser);
            parser.process(b"\r\n1\r\n2\r\n3\r\n4");
            parser.screen_mut().set_scrollback(1);
        }
        scrolled.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        assert!(scrolled.displayed_suggestion.is_none());

        let (_dir, mut hidden) = suggestion_pane();
        lock(&hidden.sessions[0].parser).process(b"\x1b[?25l");
        hidden.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        assert!(hidden.displayed_suggestion.is_none());

        for code in [KeyCode::Right, KeyCode::End] {
            let (_dir, mut application) = suggestion_pane();
            {
                let mut state = probe_lock(&application.sessions[0].integration);
                state.application_cursor = true;
                state.snapshot = None;
            }
            lock(&application.sessions[0].parser).process(b"\x1b[?1h");
            let mut ctx = Ctx::new();
            application.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ctx);
            assert_eq!(
                application.pending_writes(),
                if code == KeyCode::Right {
                    b"\x1bOC".as_slice()
                } else {
                    b"\x1bOF"
                }
            );
        }
    }

    #[test]
    fn tab_is_never_intercepted_when_a_suggestion_is_visible() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut pane) = suggestion_pane();
        let area = Rect::new(0, 0, 20, 4);
        pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        assert!(pane.displayed_suggestion.is_some());
        let mut ctx = Ctx::new();
        pane.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &mut ctx);
        assert_eq!(pane.pending_writes(), b"\t");
        assert!(!pane
            .pending_writes()
            .windows(b"ello".len())
            .any(|bytes| bytes == b"ello"));
    }

    struct ReportingWriter(std::sync::mpsc::Sender<Vec<u8>>);

    impl Write for ReportingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.send(bytes.to_vec()).unwrap();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn kept_transport_accepts_the_displayed_suffix_through_its_relay_writer() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut pane) = suggestion_pane();
        let (written_tx, written_rx) = std::sync::mpsc::channel();
        let input = spawn_local_writer(
            Box::new(ReportingWriter(written_tx)),
            Arc::clone(&pane.sessions[0].integration),
            ProbeTransport::Kept(unavailable_kept_transport()),
        );
        pane.sessions[0].test_input = Some(input);
        pane.sessions[0].kept = Some("kept-fixture".into());
        let area = ratatui::layout::Rect::new(0, 0, 20, 4);
        pane.render(
            area,
            &mut ratatui::buffer::Buffer::empty(area),
            true,
            &mut Vec::new(),
        );
        pane.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert_eq!(
            written_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            b"ello"
        );
    }

    #[test]
    #[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
    fn kept_transport_accepts_popup_suffix_through_its_relay_writer() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use robotou_core::{Ctx, Pane};

        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut pane) = suggestion_pane();
        let context = pane.sessions[0].completion_context().unwrap();
        let (written_tx, written_rx) = std::sync::mpsc::channel();
        let input = spawn_local_writer(
            Box::new(ReportingWriter(written_tx)),
            Arc::clone(&pane.sessions[0].integration),
            ProbeTransport::Kept(unavailable_kept_transport()),
        );
        pane.sessions[0].test_input = Some(input);
        pane.sessions[0].kept = Some("kept-popup-fixture".into());
        pane.size = (3, 20);
        pane.completion_popup = Some(crate::completion::Popup {
            context: context.clone(),
            generation: 1,
            deadline: Instant::now() + crate::completion::PROVIDER_DEADLINE,
            status: crate::completion::Status::Ready(vec![crate::completion::Item {
                value: "echo hello".into(),
                insertion: "ello".into(),
                kind: crate::completion::Kind::Command,
                history_line: None,
            }]),
            selected: 0,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        });
        let area = ratatui::layout::Rect::new(0, 0, 20, 4);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        pane.render(area, &mut buffer, true, &mut Vec::new());
        pane.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        assert_eq!(
            written_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            b"ello"
        );
    }

    struct FailFirstWriter {
        first: bool,
        delivered: Arc<Mutex<Vec<u8>>>,
        completed: std::sync::mpsc::Sender<bool>,
    }

    impl Write for FailFirstWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.first {
                self.first = false;
                self.completed.send(false).unwrap();
                return Err(std::io::Error::other("fixture failure"));
            }
            self.delivered.lock().unwrap().extend_from_slice(bytes);
            self.completed.send(true).unwrap();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
    fn accept_completion_failure_suspends_and_preserves_later_user_bytes() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, mut session) = reported_suggestion_session(true);
        let context = session.completion_context().unwrap();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        session.test_input = Some(spawn_local_writer(
            Box::new(FailFirstWriter {
                first: true,
                delivered: Arc::clone(&delivered),
                completed: completed_tx,
            }),
            Arc::clone(&session.integration),
            ProbeTransport::Direct,
        ));
        let displayed = crate::completion::DisplayedCompletion {
            identity: context.identity,
            index: 0,
            item: crate::completion::Item {
                value: "echo hello".into(),
                insertion: "ello".into(),
                kind: crate::completion::Kind::Command,
                history_line: None,
            },
        };
        assert!(session.accept_completion(&context, &displayed).unwrap());
        session
            .write_user(b"x", UserInputKind::Unsafe, false)
            .unwrap();
        assert!(!completed_rx.recv_timeout(Duration::from_secs(10)).unwrap());
        assert!(completed_rx.recv_timeout(Duration::from_secs(10)).unwrap());
        assert_eq!(&*delivered.lock().unwrap(), b"x");
        assert!(probe_lock(&session.integration).write_failed);
    }

    #[test]
    fn accept_suggestion_failure_suspends_and_preserves_later_user_bytes() {
        let _policy = crate::history::TEST_POLICY_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_dir, state) = state_with_suggestion("echo h", "echo h".len(), &["echo hello"]);
        let mut session = TermSession::detached("failure", Path::new("/workspace"), (3, 20));
        session.integration = Arc::new(Mutex::new(state));
        lock(&session.parser).process(b"echo h");
        let displayed = session
            .screen_with_suggestion((3, 20), |_, suggestion| suggestion)
            .unwrap();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        session.test_input = Some(spawn_local_writer(
            Box::new(FailFirstWriter {
                first: true,
                delivered: Arc::clone(&delivered),
                completed: completed_tx,
            }),
            Arc::clone(&session.integration),
            ProbeTransport::Direct,
        ));

        assert!(session.accept_suggestion(&displayed).unwrap());
        assert!(!completed_rx.recv_timeout(Duration::from_secs(10)).unwrap());
        let (barrier_tx, barrier_rx) = std::sync::mpsc::channel();
        session
            .test_input
            .as_ref()
            .unwrap()
            .send(LocalWrite::Barrier(barrier_tx))
            .unwrap();
        barrier_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(probe_lock(&session.integration).write_failed);
        session
            .write_user(b"later", UserInputKind::Unsafe, false)
            .unwrap();
        assert!(completed_rx.recv_timeout(Duration::from_secs(10)).unwrap());
        let (barrier_tx, barrier_rx) = std::sync::mpsc::channel();
        session
            .test_input
            .as_ref()
            .unwrap()
            .send(LocalWrite::Barrier(barrier_tx))
            .unwrap();
        barrier_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(&*delivered.lock().unwrap(), b"later");
    }
}
