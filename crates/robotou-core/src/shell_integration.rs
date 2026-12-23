//! Bounded, non-evaluating shell-integration wire values and OSC framing.

use std::fmt;

use serde::{Deserialize, Serialize};

pub const OSC_PREFIX: &[u8] = b"\x1b]777;robotou;1;";
pub const MAX_LINE_BYTES: usize = 4 * 1024;
pub const MAX_FRAME_BYTES: usize = 16 * 1024;
pub const MAX_METADATA_BYTES: usize = 32 * 1024;

/// An unguessable per-child value. It prevents accidental activation, but is not authentication.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LaunchToken(String);

impl LaunchToken {
    pub fn new(value: String) -> Option<Self> {
        (!value.is_empty()
            && value.len() <= 128
            && value.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(Self(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.0.capacity()
    }

    #[doc(hidden)]
    pub fn allocation_capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl fmt::Debug for LaunchToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LaunchToken([redacted])")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellKind {
    Bash,
    Pwsh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathFlavor {
    Unix,
    Windows,
    Msys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellPhase {
    Prompt,
    Editable,
    Executing,
    Suspended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeymapClass {
    Emacs,
    Vi,
    Custom,
    Unknown,
}

impl KeymapClass {
    pub fn enhancement_safe(self) -> bool {
        self == Self::Emacs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Privacy {
    Eligible,
    Ineligible,
}

/// Metadata safe to retain for a kept session. It contains no editable line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationMetadata {
    pub token: LaunchToken,
    pub shell: ShellKind,
    pub shell_version: String,
    pub path_flavor: PathFlavor,
    pub phase: ShellPhase,
    #[serde(default)]
    pub prompt_epoch: u64,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub keymap: Option<KeymapClass>,
}

/// A complete authoritative editor report. Debug deliberately omits line and cwd.
#[derive(Clone, PartialEq, Eq)]
pub struct LineReport {
    pub token: LaunchToken,
    pub prompt_epoch: u64,
    pub sequence: u64,
    pub cursor: usize,
    pub line: String,
    pub cwd: String,
    pub privacy: Privacy,
}

impl fmt::Debug for LineReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineReport")
            .field("token", &self.token)
            .field("prompt_epoch", &self.prompt_epoch)
            .field("sequence", &self.sequence)
            .field("cursor", &self.cursor)
            .field("line_bytes", &self.line.len())
            .field("cwd", &"[redacted]")
            .field("privacy", &self.privacy)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryAck {
    pub prompt_epoch: u64,
    pub report_sequence: u64,
    pub added: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub enum IntegrationEvent {
    Handshake(IntegrationMetadata),
    Phase {
        token: LaunchToken,
        phase: ShellPhase,
        prompt_epoch: u64,
    },
    Ready {
        token: LaunchToken,
        prompt_epoch: u64,
        keymap: KeymapClass,
        safe: bool,
        queued: bool,
    },
    /// Text-free server snapshot. It restores display metadata but never grants eligibility.
    Snapshot(IntegrationMetadata),
    /// Content-free notice that another attachment changed or wrote to the server session.
    ForeignInput {
        token: LaunchToken,
        sequence: u64,
        count: u64,
        tail: bool,
    },
    Report(LineReport),
    /// Bash's text-free decision for the command submitted from an earlier prompt.
    History {
        token: LaunchToken,
        ack: HistoryAck,
    },
}

impl fmt::Debug for IntegrationEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Handshake(metadata) => f.debug_tuple("Handshake").field(metadata).finish(),
            Self::Phase {
                token,
                phase,
                prompt_epoch,
            } => f
                .debug_struct("Phase")
                .field("token", token)
                .field("phase", phase)
                .field("prompt_epoch", prompt_epoch)
                .finish(),
            Self::Ready {
                token,
                prompt_epoch,
                keymap,
                safe,
                queued,
            } => f
                .debug_struct("Ready")
                .field("token", token)
                .field("prompt_epoch", prompt_epoch)
                .field("keymap", keymap)
                .field("safe", safe)
                .field("queued", queued)
                .finish(),
            Self::Snapshot(metadata) => f.debug_tuple("Snapshot").field(metadata).finish(),
            Self::ForeignInput {
                token,
                sequence,
                count,
                tail,
            } => f
                .debug_struct("ForeignInput")
                .field("token", token)
                .field("sequence", sequence)
                .field("count", count)
                .field("tail", tail)
                .finish(),
            Self::Report(report) => f.debug_tuple("Report").field(report).finish(),
            Self::History { token, ack } => f
                .debug_struct("History")
                .field("token", token)
                .field("ack", ack)
                .finish(),
        }
    }
}

/// Pure, text-free per-attachment lifecycle. Report bodies are validated and forwarded by the
/// caller, while only a monotonic sequence watermark is retained here.
#[derive(Clone, PartialEq, Eq)]
pub enum IntegrationState {
    Unavailable,
    Awaiting(LaunchToken),
    Prompt(IntegrationMetadata, u64),
    WaitingReady(IntegrationMetadata, u64),
    Editable(IntegrationMetadata, u64),
    Executing(IntegrationMetadata, u64),
    Suspended(IntegrationMetadata, u64),
}

impl fmt::Debug for IntegrationState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("Unavailable"),
            Self::Awaiting(token) => f.debug_tuple("Awaiting").field(token).finish(),
            Self::Prompt(metadata, sequence) => f
                .debug_tuple("Prompt")
                .field(metadata)
                .field(sequence)
                .finish(),
            Self::WaitingReady(metadata, sequence) => f
                .debug_tuple("WaitingReady")
                .field(metadata)
                .field(sequence)
                .finish(),
            Self::Editable(metadata, sequence) => f
                .debug_tuple("Editable")
                .field(metadata)
                .field(sequence)
                .finish(),
            Self::Executing(metadata, sequence) => f
                .debug_tuple("Executing")
                .field(metadata)
                .field(sequence)
                .finish(),
            Self::Suspended(metadata, sequence) => f
                .debug_tuple("Suspended")
                .field(metadata)
                .field(sequence)
                .finish(),
        }
    }
}

impl IntegrationState {
    pub fn awaiting(token: LaunchToken) -> Self {
        Self::Awaiting(token)
    }

    pub fn apply(&mut self, event: IntegrationEvent) -> bool {
        let expected = match self {
            Self::Awaiting(token) => token,
            Self::Prompt(metadata, _)
            | Self::WaitingReady(metadata, _)
            | Self::Editable(metadata, _)
            | Self::Executing(metadata, _)
            | Self::Suspended(metadata, _) => &metadata.token,
            Self::Unavailable => return false,
        };
        let token = match &event {
            IntegrationEvent::Handshake(metadata) | IntegrationEvent::Snapshot(metadata) => {
                &metadata.token
            }
            IntegrationEvent::Phase { token, .. }
            | IntegrationEvent::Ready { token, .. }
            | IntegrationEvent::ForeignInput { token, .. }
            | IntegrationEvent::History { token, .. } => token,
            IntegrationEvent::Report(report) => &report.token,
        };
        if token != expected {
            return false;
        }
        match event {
            IntegrationEvent::Handshake(mut metadata) if matches!(self, Self::Awaiting(_)) => {
                metadata.phase = ShellPhase::Suspended;
                metadata.ready = false;
                metadata.prompt_epoch = 0;
                *self = Self::Suspended(metadata, 0);
                true
            }
            IntegrationEvent::Snapshot(mut metadata) if matches!(self, Self::Awaiting(_)) => {
                metadata.phase = ShellPhase::Suspended;
                metadata.ready = false;
                metadata.keymap = None;
                *self = Self::Suspended(metadata, 0);
                true
            }
            IntegrationEvent::Phase {
                phase,
                prompt_epoch,
                ..
            } => {
                let Some(mut metadata) = self.metadata().cloned() else {
                    return false;
                };
                let sequence = self.report_sequence();
                let valid = match phase {
                    ShellPhase::Prompt => prompt_epoch > metadata.prompt_epoch,
                    ShellPhase::Editable => {
                        prompt_epoch == metadata.prompt_epoch && matches!(self, Self::Prompt(_, _))
                    }
                    ShellPhase::Executing => prompt_epoch == metadata.prompt_epoch,
                    ShellPhase::Suspended => prompt_epoch == metadata.prompt_epoch,
                };
                if !valid {
                    return false;
                }
                metadata.prompt_epoch = prompt_epoch;
                metadata.phase = phase;
                metadata.ready = false;
                if matches!(
                    phase,
                    ShellPhase::Prompt | ShellPhase::Executing | ShellPhase::Suspended
                ) {
                    metadata.keymap = None;
                }
                *self = match phase {
                    ShellPhase::Prompt => Self::Prompt(metadata, sequence),
                    ShellPhase::Editable => Self::WaitingReady(metadata, sequence),
                    ShellPhase::Executing => Self::Executing(metadata, sequence),
                    ShellPhase::Suspended => Self::Suspended(metadata, sequence),
                };
                true
            }
            IntegrationEvent::Ready {
                prompt_epoch,
                keymap,
                safe,
                ..
            } => {
                let Self::WaitingReady(mut metadata, sequence) = self.clone() else {
                    return false;
                };
                if prompt_epoch != metadata.prompt_epoch {
                    return false;
                }
                metadata.ready = safe && keymap.enhancement_safe();
                *self = if metadata.ready {
                    metadata.keymap = Some(keymap);
                    metadata.phase = ShellPhase::Editable;
                    Self::Editable(metadata, sequence)
                } else {
                    metadata.keymap = None;
                    metadata.phase = ShellPhase::Suspended;
                    Self::Suspended(metadata, sequence)
                };
                true
            }
            IntegrationEvent::Report(report) => {
                let Self::Editable(metadata, sequence) = self else {
                    return false;
                };
                if report.prompt_epoch != metadata.prompt_epoch || report.sequence <= *sequence {
                    return false;
                }
                *sequence = report.sequence;
                true
            }
            IntegrationEvent::History { ack, .. } => self
                .metadata()
                .is_some_and(|metadata| ack.prompt_epoch <= metadata.prompt_epoch),
            IntegrationEvent::ForeignInput { .. } => self.metadata().is_some(),
            IntegrationEvent::Handshake(_) | IntegrationEvent::Snapshot(_) => false,
        }
    }

    /// Applies an ordinary OSC 133;C marker only after a private launch identity exists.
    /// It can only invalidate: it never creates an identity or grants readiness.
    pub fn command_started(&mut self) -> Option<IntegrationEvent> {
        let metadata = self.metadata()?.clone();
        let event = IntegrationEvent::Phase {
            token: metadata.token,
            phase: ShellPhase::Executing,
            prompt_epoch: metadata.prompt_epoch,
        };
        self.apply(event.clone()).then_some(event)
    }

    pub fn metadata(&self) -> Option<&IntegrationMetadata> {
        match self {
            Self::Prompt(metadata, _)
            | Self::WaitingReady(metadata, _)
            | Self::Editable(metadata, _)
            | Self::Executing(metadata, _)
            | Self::Suspended(metadata, _) => Some(metadata),
            Self::Unavailable | Self::Awaiting(_) => None,
        }
    }

    fn report_sequence(&self) -> u64 {
        match self {
            Self::Prompt(_, sequence)
            | Self::WaitingReady(_, sequence)
            | Self::Editable(_, sequence)
            | Self::Executing(_, sequence)
            | Self::Suspended(_, sequence) => *sequence,
            Self::Unavailable | Self::Awaiting(_) => 0,
        }
    }
}

/// Percent-encode a field using only shell-builtin-friendly ASCII.
pub fn encode_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':' | b' ') {
            out.push(char::from(byte));
        } else {
            use fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn decode_field(value: &str, limit: usize) -> Option<String> {
    if value.len() > limit.saturating_mul(3) {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = bytes.get(at + 1..at + 3)?;
            let text = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(text, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
        if out.len() > limit {
            return None;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text
        .chars()
        .any(|c| matches!(c, '\0' | '\r' | '\n') || (c.is_control() && c != '\t')))
    .then_some(text)
}

pub fn frame(event: &IntegrationEvent) -> Vec<u8> {
    let fields: Vec<String> = match event {
        IntegrationEvent::Handshake(m) => vec![
            "hello".into(),
            m.token.expose().into(),
            shell_name(m.shell).into(),
            encode_field(&m.shell_version),
            path_name(m.path_flavor).into(),
        ],
        IntegrationEvent::Phase {
            token,
            phase,
            prompt_epoch,
        } => vec![
            "phase".into(),
            token.expose().into(),
            phase_name(*phase).into(),
            prompt_epoch.to_string(),
        ],
        IntegrationEvent::Ready {
            token,
            prompt_epoch,
            keymap,
            safe,
            queued,
        } => vec![
            "ready".into(),
            token.expose().into(),
            prompt_epoch.to_string(),
            keymap_name(*keymap).into(),
            if *safe { "1" } else { "0" }.into(),
            if *queued { "1" } else { "0" }.into(),
        ],
        IntegrationEvent::ForeignInput {
            token,
            sequence,
            count,
            tail,
        } => vec![
            "foreign".into(),
            token.expose().into(),
            sequence.to_string(),
            count.to_string(),
            if *tail { "1" } else { "0" }.into(),
        ],
        IntegrationEvent::Snapshot(m) => vec![
            "snapshot".into(),
            m.token.expose().into(),
            shell_name(m.shell).into(),
            encode_field(&m.shell_version),
            path_name(m.path_flavor).into(),
            phase_name(m.phase).into(),
            m.prompt_epoch.to_string(),
        ],
        IntegrationEvent::Report(r) => vec![
            "report".into(),
            r.token.expose().into(),
            r.prompt_epoch.to_string(),
            r.sequence.to_string(),
            r.cursor.to_string(),
            privacy_name(r.privacy).into(),
            encode_field(&r.cwd),
            encode_field(&r.line),
        ],
        IntegrationEvent::History { token, ack } => vec![
            "history".into(),
            token.expose().into(),
            ack.prompt_epoch.to_string(),
            ack.report_sequence.to_string(),
            if ack.added { "added" } else { "skipped" }.into(),
        ],
    };
    let mut out = OSC_PREFIX.to_vec();
    out.extend_from_slice(fields.join(";").as_bytes());
    out.push(7);
    out
}

pub fn parse_frame(bytes: &[u8]) -> Option<IntegrationEvent> {
    if !bytes.starts_with(OSC_PREFIX) {
        return None;
    }
    let report = bytes
        .get(OSC_PREFIX.len()..)
        .is_some_and(|body| body.starts_with(b"report;"));
    let limit = if report {
        MAX_FRAME_BYTES
    } else {
        MAX_METADATA_BYTES
    };
    if bytes.len() > limit {
        return None;
    }
    let body = if bytes.ends_with(b"\x07") {
        &bytes[OSC_PREFIX.len()..bytes.len() - 1]
    } else if bytes.ends_with(b"\x1b\\") {
        &bytes[OSC_PREFIX.len()..bytes.len() - 2]
    } else {
        return None;
    };
    let text = std::str::from_utf8(body).ok()?;
    let f: Vec<&str> = text.split(';').collect();
    match *f.first()? {
        "hello" if f.len() == 5 => Some(IntegrationEvent::Handshake(IntegrationMetadata {
            token: token(f[1])?,
            shell: parse_shell(f[2])?,
            shell_version: decode_field(f[3], 128)?,
            path_flavor: parse_path(f[4])?,
            phase: ShellPhase::Suspended,
            prompt_epoch: 0,
            ready: false,
            keymap: None,
        })),
        "phase" if f.len() == 4 => Some(IntegrationEvent::Phase {
            token: token(f[1])?,
            phase: parse_phase(f[2])?,
            prompt_epoch: f[3].parse().ok()?,
        }),
        "ready" if matches!(f.len(), 5 | 6) => Some(IntegrationEvent::Ready {
            token: token(f[1])?,
            prompt_epoch: f[2].parse().ok()?,
            keymap: parse_keymap(f[3])?,
            safe: f[4] == "1",
            queued: f.get(5).is_none_or(|value| *value != "0"),
        }),
        "foreign" if f.len() == 5 => Some(IntegrationEvent::ForeignInput {
            token: token(f[1])?,
            sequence: f[2].parse().ok()?,
            count: f[3].parse().ok()?,
            tail: f[4] == "1",
        }),
        "snapshot" if f.len() == 7 => Some(IntegrationEvent::Snapshot(IntegrationMetadata {
            token: token(f[1])?,
            shell: parse_shell(f[2])?,
            shell_version: decode_field(f[3], 128)?,
            path_flavor: parse_path(f[4])?,
            phase: parse_phase(f[5])?,
            prompt_epoch: f[6].parse().ok()?,
            ready: false,
            keymap: None,
        })),
        "history" if f.len() == 5 => Some(IntegrationEvent::History {
            token: token(f[1])?,
            ack: HistoryAck {
                prompt_epoch: f[2].parse().ok()?,
                report_sequence: f[3].parse().ok()?,
                added: match f[4] {
                    "added" => true,
                    "skipped" => false,
                    _ => return None,
                },
            },
        }),
        "report" if f.len() == 8 => {
            let line = decode_field(f[7], MAX_LINE_BYTES)?;
            let cursor = f[4].parse().ok()?;
            if cursor > line.len() || !line.is_char_boundary(cursor) {
                return None;
            }
            Some(IntegrationEvent::Report(LineReport {
                token: token(f[1])?,
                prompt_epoch: f[2].parse().ok()?,
                sequence: f[3].parse().ok()?,
                cursor,
                privacy: parse_privacy(f[5])?,
                cwd: decode_field(f[6], MAX_LINE_BYTES)?,
                line,
            }))
        }
        _ => None,
    }
}

fn token(value: &str) -> Option<LaunchToken> {
    LaunchToken::new(value.to_string())
}
fn shell_name(v: ShellKind) -> &'static str {
    match v {
        ShellKind::Bash => "bash",
        ShellKind::Pwsh => "pwsh",
    }
}
fn parse_shell(v: &str) -> Option<ShellKind> {
    match v {
        "bash" => Some(ShellKind::Bash),
        "pwsh" => Some(ShellKind::Pwsh),
        _ => None,
    }
}
fn path_name(v: PathFlavor) -> &'static str {
    match v {
        PathFlavor::Unix => "unix",
        PathFlavor::Windows => "windows",
        PathFlavor::Msys => "msys",
    }
}
fn parse_path(v: &str) -> Option<PathFlavor> {
    match v {
        "unix" => Some(PathFlavor::Unix),
        "windows" => Some(PathFlavor::Windows),
        "msys" => Some(PathFlavor::Msys),
        _ => None,
    }
}
fn phase_name(v: ShellPhase) -> &'static str {
    match v {
        ShellPhase::Prompt => "prompt",
        ShellPhase::Editable => "editable",
        ShellPhase::Executing => "executing",
        ShellPhase::Suspended => "suspended",
    }
}
fn parse_phase(v: &str) -> Option<ShellPhase> {
    match v {
        "prompt" => Some(ShellPhase::Prompt),
        "editable" => Some(ShellPhase::Editable),
        "executing" => Some(ShellPhase::Executing),
        "suspended" => Some(ShellPhase::Suspended),
        _ => None,
    }
}
fn keymap_name(v: KeymapClass) -> &'static str {
    match v {
        KeymapClass::Emacs => "emacs",
        KeymapClass::Vi => "vi",
        KeymapClass::Custom => "custom",
        KeymapClass::Unknown => "unknown",
    }
}
fn parse_keymap(v: &str) -> Option<KeymapClass> {
    match v {
        "emacs" => Some(KeymapClass::Emacs),
        "vi" => Some(KeymapClass::Vi),
        "custom" => Some(KeymapClass::Custom),
        "unknown" => Some(KeymapClass::Unknown),
        _ => None,
    }
}
fn privacy_name(v: Privacy) -> &'static str {
    match v {
        Privacy::Eligible => "eligible",
        Privacy::Ineligible => "ineligible",
    }
}
fn parse_privacy(v: &str) -> Option<Privacy> {
    match v {
        "eligible" => Some(Privacy::Eligible),
        "ineligible" => Some(Privacy::Ineligible),
        _ => None,
    }
}

/// One ordered result from [`OscDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscPart {
    Bytes(Vec<u8>),
    /// An ordinary OSC 133;B marker, retained as bytes and identified for cursor anchoring.
    PromptEnd(Vec<u8>),
    /// An ordinary OSC 133;C marker, retained as bytes and identified for fail-closed invalidation.
    CommandStart(Vec<u8>),
    Event(IntegrationEvent),
}

/// Incrementally separates private robotou OSC frames while preserving every other byte.
#[derive(Default)]
pub struct OscDecoder {
    pending: Vec<u8>,
    discarding_private: bool,
}

impl fmt::Debug for OscDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OscDecoder")
            .field("pending_bytes", &self.pending.len())
            .field("discarding_private", &self.discarding_private)
            .finish()
    }
}

impl OscDecoder {
    pub fn push_parts(&mut self, bytes: &[u8], parts: &mut Vec<OscPart>) {
        self.pending.extend_from_slice(bytes);
        loop {
            if self.discarding_private {
                let boundary = self
                    .pending
                    .iter()
                    .position(|b| matches!(*b, 7 | 0x18 | 0x1a));
                let escape = self.pending.iter().position(|b| *b == 0x1b);
                match (boundary, escape) {
                    (Some(end), Some(esc)) if esc < end => {
                        if self.pending.get(esc + 1).is_none() {
                            self.pending.drain(..esc);
                            return;
                        }
                        if self.pending.get(esc + 1) == Some(&b'\\') {
                            self.pending.drain(..esc + 2);
                        } else {
                            self.pending.drain(..esc);
                        }
                        self.discarding_private = false;
                    }
                    (Some(end), _) => {
                        self.pending.drain(..=end);
                        self.discarding_private = false;
                    }
                    (None, Some(esc)) => {
                        if self.pending.get(esc + 1).is_none() {
                            self.pending.drain(..esc);
                            return;
                        }
                        if self.pending.get(esc + 1) == Some(&b'\\') {
                            self.pending.drain(..esc + 2);
                        } else {
                            self.pending.drain(..esc);
                        }
                        self.discarding_private = false;
                    }
                    (None, None) => {
                        self.pending.clear();
                        return;
                    }
                }
                continue;
            }
            let Some(start) = find(&self.pending, b"\x1b]") else {
                let keep = usize::from(self.pending.last() == Some(&0x1b));
                let take = self.pending.len().saturating_sub(keep);
                push_bytes(parts, self.pending.drain(..take).collect());
                return;
            };
            push_bytes(parts, self.pending.drain(..start).collect());

            const PROMPT_END: &[u8] = b"\x1b]133;B";
            const COMMAND_START: &[u8] = b"\x1b]133;C";
            let private_prefix = prefix_matches(&self.pending, OSC_PREFIX);
            let prompt_prefix = prefix_matches(&self.pending, PROMPT_END);
            let command_prefix = prefix_matches(&self.pending, COMMAND_START);
            if !private_prefix && !prompt_prefix && !command_prefix {
                push_bytes(parts, vec![self.pending.remove(0)]);
                continue;
            }
            if prompt_prefix && self.pending.len() >= PROMPT_END.len() {
                match exact_marker_end(&self.pending, PROMPT_END.len()) {
                    MarkerEnd::Complete(end) => {
                        parts.push(OscPart::PromptEnd(self.pending.drain(..end).collect()));
                        continue;
                    }
                    MarkerEnd::Waiting => return,
                    MarkerEnd::Mismatch => {
                        push_bytes(parts, self.pending.drain(..PROMPT_END.len()).collect());
                        continue;
                    }
                }
            }
            if command_prefix && self.pending.len() >= COMMAND_START.len() {
                match exact_marker_end(&self.pending, COMMAND_START.len()) {
                    MarkerEnd::Complete(end) => {
                        parts.push(OscPart::CommandStart(self.pending.drain(..end).collect()));
                        continue;
                    }
                    MarkerEnd::Waiting => return,
                    MarkerEnd::Mismatch => {
                        push_bytes(parts, self.pending.drain(..COMMAND_START.len()).collect());
                        continue;
                    }
                }
            }
            if self.pending.len() < OSC_PREFIX.len() {
                return;
            }

            let boundary = self.pending[OSC_PREFIX.len()..]
                .iter()
                .position(|byte| matches!(*byte, 7 | 0x18 | 0x1a | 0x1b))
                .map(|at| at + OSC_PREFIX.len());
            if let Some(at) = boundary {
                match self.pending[at] {
                    7 => {
                        let frame: Vec<u8> = self.pending.drain(..=at).collect();
                        if let Some(event) = parse_frame(&frame) {
                            parts.push(OscPart::Event(event));
                        }
                    }
                    0x18 | 0x1a => {
                        self.pending.drain(..=at);
                    }
                    0x1b if self.pending.get(at + 1) == Some(&b'\\') => {
                        let frame: Vec<u8> = self.pending.drain(..at + 2).collect();
                        if let Some(event) = parse_frame(&frame) {
                            parts.push(OscPart::Event(event));
                        }
                    }
                    0x1b if self.pending.len() == at + 1 => return,
                    0x1b => {
                        self.pending.drain(..at);
                    }
                    _ => unreachable!(),
                }
                continue;
            }
            let limit = private_limit(&self.pending);
            if self.pending.len() > limit {
                self.pending.clear();
                self.discarding_private = true;
                return;
            }
            return;
        }
    }

    pub fn push(
        &mut self,
        bytes: &[u8],
        ordinary: &mut Vec<u8>,
        events: &mut Vec<IntegrationEvent>,
    ) {
        let mut parts = Vec::new();
        self.push_parts(bytes, &mut parts);
        for part in parts {
            match part {
                OscPart::Bytes(bytes)
                | OscPart::PromptEnd(bytes)
                | OscPart::CommandStart(bytes) => ordinary.extend(bytes),
                OscPart::Event(event) => events.push(event),
            }
        }
    }

    pub fn finish(mut self, ordinary: &mut Vec<u8>) {
        if self.discarding_private {
            return;
        }
        if self.pending.len() < OSC_PREFIX.len() || self.pending[..OSC_PREFIX.len()] != *OSC_PREFIX
        {
            ordinary.append(&mut self.pending);
        }
    }
}

fn prefix_matches(bytes: &[u8], prefix: &[u8]) -> bool {
    let len = bytes.len().min(prefix.len());
    bytes[..len] == prefix[..len]
}

enum MarkerEnd {
    Complete(usize),
    Waiting,
    Mismatch,
}

// Recognition retains at most the eight-byte marker body plus one ESC that may start ST.
// Every other following byte rejects the marker immediately and returns the prefix to output.
fn exact_marker_end(bytes: &[u8], body_end: usize) -> MarkerEnd {
    match bytes.get(body_end) {
        Some(7) => MarkerEnd::Complete(body_end + 1),
        Some(0x1b) if bytes.get(body_end + 1) == Some(&b'\\') => MarkerEnd::Complete(body_end + 2),
        Some(0x1b) if bytes.get(body_end + 1).is_none() => MarkerEnd::Waiting,
        Some(_) => MarkerEnd::Mismatch,
        None => MarkerEnd::Waiting,
    }
}

fn private_limit(bytes: &[u8]) -> usize {
    if bytes
        .get(OSC_PREFIX.len()..)
        .is_some_and(|body| body.starts_with(b"report;") || b"report;".starts_with(body))
    {
        MAX_FRAME_BYTES
    } else {
        MAX_METADATA_BYTES
    }
}

fn push_bytes(parts: &mut Vec<OscPart>, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    if let Some(OscPart::Bytes(previous)) = parts.last_mut() {
        previous.extend(bytes);
    } else {
        parts.push(OscPart::Bytes(bytes));
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> IntegrationEvent {
        IntegrationEvent::Report(LineReport {
            token: LaunchToken::new("abc123".into()).unwrap(),
            prompt_epoch: 4,
            sequence: 9,
            cursor: 3,
            line: "hé".into(),
            cwd: "/tmp/a;b".into(),
            privacy: Privacy::Eligible,
        })
    }

    #[test]
    fn report_round_trip_and_debug_are_redacted() {
        let event = report();
        assert_eq!(parse_frame(&frame(&event)), Some(event.clone()));
        let debug = format!("{event:?}");
        assert!(!debug.contains("hé") && !debug.contains("/tmp"), "{debug}");
    }

    #[test]
    fn decoder_identifies_standard_prompt_markers_without_consuming_them() {
        let bytes = b"a\x1b]133;B\x07b\x1b]133;C\x1b\\c";
        for split in 0..=bytes.len() {
            let mut decoder = OscDecoder::default();
            let mut parts = Vec::new();
            decoder.push_parts(&bytes[..split], &mut parts);
            decoder.push_parts(&bytes[split..], &mut parts);
            assert_eq!(
                parts,
                [
                    OscPart::Bytes(b"a".to_vec()),
                    OscPart::PromptEnd(b"\x1b]133;B\x07".to_vec()),
                    OscPart::Bytes(b"b".to_vec()),
                    OscPart::CommandStart(b"\x1b]133;C\x1b\\".to_vec()),
                    OscPart::Bytes(b"c".to_vec()),
                ],
                "split {split}"
            );
        }
    }

    #[test]
    fn decoder_releases_nonexact_standard_markers_before_eof() {
        let mut oversized = b"\x1b]133;C".to_vec();
        oversized.extend(std::iter::repeat_n(b'x', 256));
        oversized.extend_from_slice(b"\x1b\\tail");
        let cases = [
            b"\x1b]133;C;extra\x07tail".to_vec(),
            b"\x1b]133;C;extra\x1b\\tail".to_vec(),
            b"\x1b]133;B;params=1\x07tail".to_vec(),
            b"\x1b]133;B;params=1\x1b\\tail".to_vec(),
            b"\x1b]133;C\x18tail".to_vec(),
            b"\x1b]133;B\x1atail".to_vec(),
            oversized,
        ];
        for bytes in cases {
            for split in 0..=bytes.len() {
                let mut decoder = OscDecoder::default();
                let (mut ordinary, mut events) = (Vec::new(), Vec::new());
                decoder.push(&bytes[..split], &mut ordinary, &mut events);
                decoder.push(&bytes[split..], &mut ordinary, &mut events);
                assert_eq!(ordinary, bytes, "split {split}");
                assert!(events.is_empty(), "split {split}: {events:?}");
            }
        }
    }

    #[test]
    fn decoder_resynchronizes_after_a_rejected_standard_marker() {
        let bytes = b"\x1b]133;C\x1b]133;B\x07tail";
        for split in 0..=bytes.len() {
            let mut decoder = OscDecoder::default();
            let mut parts = Vec::new();
            decoder.push_parts(&bytes[..split], &mut parts);
            decoder.push_parts(&bytes[split..], &mut parts);
            assert_eq!(
                parts,
                [
                    OscPart::Bytes(b"\x1b]133;C".to_vec()),
                    OscPart::PromptEnd(b"\x1b]133;B\x07".to_vec()),
                    OscPart::Bytes(b"tail".to_vec()),
                ],
                "split {split}"
            );
        }
    }

    #[test]
    fn decoder_handles_every_split_and_preserves_unknown_osc() {
        let private = frame(&report());
        let mut all = b"a\x1b]52;c;xyz\x07b".to_vec();
        all.extend_from_slice(&private);
        all.push(b'c');
        for split in 0..=all.len() {
            let mut decoder = OscDecoder::default();
            let (mut ordinary, mut events) = (Vec::new(), Vec::new());
            decoder.push(&all[..split], &mut ordinary, &mut events);
            decoder.push(&all[split..], &mut ordinary, &mut events);
            decoder.finish(&mut ordinary);
            assert_eq!(ordinary, b"a\x1b]52;c;xyz\x07bc", "split {split}");
            assert_eq!(events, [report()], "split {split}");
        }
    }

    #[test]
    fn state_rejects_wrong_tokens_unsafe_keymaps_and_stale_reports() {
        let token = LaunchToken::new("abc123".into()).unwrap();
        let mut state = IntegrationState::awaiting(token.clone());
        let metadata = IntegrationMetadata {
            token: token.clone(),
            shell: ShellKind::Bash,
            shell_version: "5.2".into(),
            path_flavor: PathFlavor::Unix,
            phase: ShellPhase::Suspended,
            prompt_epoch: 0,
            ready: false,
            keymap: None,
        };
        assert!(state.apply(IntegrationEvent::Handshake(metadata)));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Prompt,
            prompt_epoch: 1
        }));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Editable,
            prompt_epoch: 1,
        }));
        assert!(state.apply(IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 1,
            keymap: KeymapClass::Vi,
            safe: true,
            queued: false,
        }));
        assert!(matches!(state, IntegrationState::Suspended(_, _)));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Prompt,
            prompt_epoch: 2
        }));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Editable,
            prompt_epoch: 2,
        }));
        assert!(state.apply(IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 2,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        }));
        let mut first = report();
        if let IntegrationEvent::Report(value) = &mut first {
            value.prompt_epoch = 2;
        }
        assert!(state.apply(first.clone()));
        assert!(!state.apply(first), "a duplicate report is stale");
        assert!(!format!("{state:?}").contains("hé"));
    }

    #[test]
    fn pre_handshake_replacements_phase_resets_and_replays_are_rejected() {
        let token = LaunchToken::new("abc123".into()).unwrap();
        let other = LaunchToken::new("other123".into()).unwrap();
        let mut state = IntegrationState::awaiting(token.clone());
        assert!(!state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Prompt,
            prompt_epoch: 1,
        }));
        let metadata = IntegrationMetadata {
            token: token.clone(),
            shell: ShellKind::Bash,
            shell_version: "5.2".into(),
            path_flavor: PathFlavor::Unix,
            phase: ShellPhase::Suspended,
            prompt_epoch: 0,
            ready: false,
            keymap: None,
        };
        assert!(state.apply(IntegrationEvent::Handshake(metadata.clone())));
        assert!(!state.apply(IntegrationEvent::Handshake(metadata)));
        assert!(
            !state.apply(IntegrationEvent::Handshake(IntegrationMetadata {
                token: other,
                shell: ShellKind::Bash,
                shell_version: "5.2".into(),
                path_flavor: PathFlavor::Unix,
                phase: ShellPhase::Suspended,
                prompt_epoch: 0,
                ready: false,
                keymap: None,
            }))
        );
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Prompt,
            prompt_epoch: 1,
        }));
        assert!(!state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Prompt,
            prompt_epoch: 1,
        }));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Editable,
            prompt_epoch: 1,
        }));
        assert!(state.apply(IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 1,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        }));
        assert!(!state.apply(IntegrationEvent::Ready {
            token,
            prompt_epoch: 1,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        }));
    }

    #[test]
    fn suspension_requires_a_new_prompt_and_keeps_report_watermarks() {
        let token = LaunchToken::new("abc123".into()).unwrap();
        let metadata = IntegrationMetadata {
            token: token.clone(),
            shell: ShellKind::Bash,
            shell_version: "5.2".into(),
            path_flavor: PathFlavor::Unix,
            phase: ShellPhase::Suspended,
            prompt_epoch: 0,
            ready: false,
            keymap: None,
        };
        let mut state = IntegrationState::awaiting(token.clone());
        assert!(state.apply(IntegrationEvent::Handshake(metadata)));
        for event in [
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
            assert!(state.apply(event));
        }
        let mut first = report();
        if let IntegrationEvent::Report(report) = &mut first {
            report.prompt_epoch = 1;
        }
        assert!(state.apply(first.clone()));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Suspended,
            prompt_epoch: 1,
        }));
        assert!(!state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Editable,
            prompt_epoch: 1,
        }));
        assert!(!state.apply(IntegrationEvent::Ready {
            token: token.clone(),
            prompt_epoch: 1,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        }));
        assert!(!state.apply(first));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Prompt,
            prompt_epoch: 2,
        }));
        assert!(state.apply(IntegrationEvent::Phase {
            token: token.clone(),
            phase: ShellPhase::Editable,
            prompt_epoch: 2,
        }));
        assert!(state.apply(IntegrationEvent::Ready {
            token,
            prompt_epoch: 2,
            keymap: KeymapClass::Emacs,
            safe: true,
            queued: false,
        }));
        let mut replay = report();
        if let IntegrationEvent::Report(report) = &mut replay {
            report.prompt_epoch = 2;
        }
        assert!(!state.apply(replay), "sequence watermark survives prompts");
    }

    #[test]
    fn unavailable_state_rejects_output_forged_identity() {
        let mut state = IntegrationState::Unavailable;
        let event = IntegrationEvent::Handshake(IntegrationMetadata {
            token: LaunchToken::new("forged123".into()).unwrap(),
            shell: ShellKind::Bash,
            shell_version: "5.2".into(),
            path_flavor: PathFlavor::Unix,
            phase: ShellPhase::Suspended,
            prompt_epoch: 0,
            ready: false,
            keymap: None,
        });
        assert!(!state.apply(event));
        assert_eq!(state.metadata(), None);
    }

    #[test]
    fn decoder_resynchronizes_cancellation_escape_and_eof() {
        for cancel in [0x18, 0x1a] {
            let mut decoder = OscDecoder::default();
            let mut parts = Vec::new();
            let bytes = [OSC_PREFIX, b"report;bad".as_slice(), &[cancel], b"visible"].concat();
            decoder.push_parts(&bytes, &mut parts);
            assert_eq!(parts, [OscPart::Bytes(b"visible".to_vec())]);
        }
        let mut decoder = OscDecoder::default();
        let mut parts = Vec::new();
        decoder.push_parts(
            &[OSC_PREFIX, b"report;bad\x1b[31mvisible"].concat(),
            &mut parts,
        );
        assert_eq!(parts, [OscPart::Bytes(b"\x1b[31mvisible".to_vec())]);

        let mut decoder = OscDecoder::default();
        let mut ordinary = Vec::new();
        decoder.push(b"before\x1b]52;unfinished", &mut ordinary, &mut Vec::new());
        decoder.finish(&mut ordinary);
        assert_eq!(ordinary, b"before\x1b]52;unfinished");
        for prefix in [
            b"\x1b".as_slice(),
            b"\x1b]".as_slice(),
            b"\x1b]777;robo".as_slice(),
        ] {
            let mut decoder = OscDecoder::default();
            let mut ordinary = Vec::new();
            decoder.push(prefix, &mut ordinary, &mut Vec::new());
            decoder.finish(&mut ordinary);
            assert_eq!(ordinary, prefix);
        }
        let mut decoder = OscDecoder::default();
        let mut ordinary = Vec::new();
        decoder.push(OSC_PREFIX, &mut ordinary, &mut Vec::new());
        decoder.finish(&mut ordinary);
        assert!(ordinary.is_empty());
    }

    #[test]
    fn malformed_oversize_and_bad_cursor_fail_closed() {
        assert!(parse_frame(b"\x1b]777;robotou;1;report;x\x07").is_none());
        let mut bytes = frame(&report());
        let at = bytes.windows(3).position(|w| w == b";3;").unwrap();
        bytes[at + 1] = b'4';
        assert!(parse_frame(&bytes).is_none());
        let mut decoder = OscDecoder::default();
        let huge = [
            OSC_PREFIX,
            b"report;".as_slice(),
            vec![b'x'; MAX_FRAME_BYTES + 1].as_slice(),
        ]
        .concat();
        let (mut ordinary, mut events) = (Vec::new(), Vec::new());
        decoder.push(&huge, &mut ordinary, &mut events);
        decoder.push(b"still-private\x07visible", &mut ordinary, &mut events);
        decoder.finish(&mut ordinary);
        assert!(events.is_empty());
        assert_eq!(ordinary, b"visible");

        let tail = b"still-private\x1b\\visible";
        for split in 0..=tail.len() {
            let mut decoder = OscDecoder::default();
            let (mut ordinary, mut events) = (Vec::new(), Vec::new());
            decoder.push(&huge, &mut ordinary, &mut events);
            decoder.push(&tail[..split], &mut ordinary, &mut events);
            decoder.push(&tail[split..], &mut ordinary, &mut events);
            decoder.finish(&mut ordinary);
            assert!(events.is_empty());
            assert_eq!(ordinary, b"visible", "ST split {split}");
        }

        let malformed = b"\x1b]777;robotou;1;report;not-valid\x07";
        let mut decoder = OscDecoder::default();
        let (mut ordinary, mut events) = (Vec::new(), Vec::new());
        decoder.push(malformed, &mut ordinary, &mut events);
        assert!(ordinary.is_empty() && events.is_empty());
    }

    #[test]
    fn decoder_debug_does_not_disclose_partial_payloads() {
        let mut decoder = OscDecoder::default();
        decoder.push(
            b"\x1b]777;robotou;1;report;secret-token;1;2;0;eligible;/tmp;secret-line",
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let debug = format!("{decoder:?}");
        assert!(
            !debug.contains("secret-token") && !debug.contains("secret-line"),
            "{debug}"
        );
    }
}
