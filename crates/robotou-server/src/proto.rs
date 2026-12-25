//! The wire format between robotou and its server: length-prefixed frames of one kind each.
//!
//! A frame is a 4-byte big-endian length (of what follows), a kind byte and a body of at most
//! [`MAX_BODY`] bytes. Control frames carry JSON. Version 2 carries many streams on one
//! connection as **channels**: the server opens one for each terminal it shows (and, later, each
//! file read, process and forward), names it in its reply, and both ends then send [`Kind::Data`]
//! on it. A sender may have at most [`WINDOW`] bytes on a channel that the reader has not handed
//! back with [`Kind::Credit`], so one busy channel never holds up the others. See
//! `docs/milestones/m8-host-server.md`.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol version both ends must speak.
pub const VERSION: u32 = 2;

/// [`Welcome::can`]: `Spawn` and `JobStart` take a whole environment.
pub const CAN_ENVIRONMENT: &str = "environment";

/// [`Welcome::can`]: an answer too long for one frame comes in parts ([`Hello::parts`]).
pub const CAN_PARTS: &str = "parts";

/// [`Welcome::can`]: [`Op::FsWrite`] can write into the file itself (`in_place`).
pub const CAN_WRITE_IN_PLACE: &str = "write-in-place";

/// [`Welcome::can`]: there is [`Op::FsRemove`].
pub const CAN_REMOVE: &str = "remove";

/// [`Welcome::can`]: a process can stay in the server and be reattached after a connection ends.
pub const CAN_KEEP_PROCESS: &str = "keep-process";

/// [`Welcome::can`]: the host can install a pinned language server in its data folder.
pub const CAN_LSP_INSTALL: &str = "lsp-install";

/// Kept terminals have a separate, mutable display name and a control stream.
pub const CAN_SESSION_LABELS: &str = "session-labels-v1";

/// Live workspace discovery, creation-time ownership and instance-checked resume.
pub const CAN_SESSION_WORKSPACES: &str = "session-workspaces-v1";
/// Optional rendered scrollback in a Resume reply.
pub const CAN_SESSION_HISTORY: &str = "session-history-v1";

/// Shared by the server and the display-name editor. Empty resets the label.
pub fn valid_session_label(label: &str) -> bool {
    label.encode_utf16().nth(64).is_none() && !label.chars().any(|c| {
        c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}')
    })
}

/// [`Welcome::can`]: there is [`Op::Metrics`].
pub const CAN_METRICS: &str = "metrics";
/// Can sample the filesystem containing a workspace directory.
pub const CAN_WORKSPACE_METRICS: &str = "workspace_metrics";
/// Includes extended Linux CPU sensor discovery and the statvfs block-size fallback.
pub const CAN_WORKSPACE_METRICS_V2: &str = "workspace-metrics-v2";
pub const CAN_NETWORK_ADDRESSES: &str = "network-addresses-v1";

/// [`Welcome::can`]: confined host file operations are available for previews and transfers.
pub const CAN_SCOPED_FILES: &str = "scoped-files";
pub const CAN_SCOPED_BLOCK: &str = "scoped-block-v1";
pub const MEDIA_BLOCK: usize = 512 * 1024;
/// Size, device, inode, modification and change timestamps (seconds and nanoseconds).
pub type BlockStamp = [u64; 7];
#[derive(Debug, Serialize, Deserialize)]
pub struct BlockOpened {
    pub channel: u32,
    pub stamp: BlockStamp,
}
/// A versioned draft can outlive any of its editing clients.
pub const CAN_COLLAB: &str = "collab-v1";
/// The host can confirm an earlier edit/save without resending it.
pub const CAN_COLLAB_RECEIPTS: &str = "collab-receipts-v1";

/// Query the last accepted edit without joining or mutating a draft.
pub const CAN_COLLAB_PROGRESS: &str = "collab-progress-v1";
pub const CAN_LAYOUT_HISTORY: &str = "workspace-layout-history-v1";
pub const CAN_WORKSPACE_LAYOUT: &str = "workspace-layout-v1";

/// Optional: Attach can negotiate shell integration and a local launch environment.
pub const CAN_SHELL_INTEGRATION: &str = "shell-integration-v1";

/// Optional: integrated probes are admitted atomically only for an exclusive attachment.
pub const CAN_PROBE_ADMISSION: &str = "probe-admission";

/// The Linux executable understands the read-only USB capability probe.
/// This does not advertise permission or support for attaching a device.
pub const CAN_USB_PROBE: &str = "usb-probe-v1";

/// What is between the paths of [`Op::FsWalk`]'s joined answer. No path holds it: they are relative
/// and have no empty part.
pub const BETWEEN_PATHS: &str = "//";

/// Optional. Older servers must never receive a lifecycle request.
pub const CAN_LIFECYCLE: &str = "lifecycle";
pub const CAN_TERMINAL_KEEPER: &str = "terminal-keeper-v1";
pub const CAN_TERMINAL_MANAGER: &str = "terminal-manager-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub connections: usize,
    pub terminals: usize,
    pub processes: usize,
    pub dirty: bool,
    pub restarting: bool,
}

/// What this server can do.
pub const CAN: &[&str] = &[
    CAN_ENVIRONMENT,
    CAN_PARTS,
    CAN_WRITE_IN_PLACE,
    CAN_REMOVE,
    CAN_KEEP_PROCESS,
    CAN_LSP_INSTALL,
    CAN_METRICS,
    CAN_WORKSPACE_METRICS,
    CAN_WORKSPACE_METRICS_V2,
    #[cfg(unix)]
    CAN_NETWORK_ADDRESSES,
    CAN_SESSION_LABELS,
    #[cfg(unix)]
    CAN_SCOPED_BLOCK,
    CAN_SESSION_WORKSPACES,
    CAN_SESSION_HISTORY,
    CAN_SCOPED_FILES,
    crate::pixels::CAP,
    crate::pixels::PAN_CAP,
    crate::pixels::SCALED_PAN_CAP,
    CAN_COLLAB,
    CAN_COLLAB_RECEIPTS,
    CAN_COLLAB_PROGRESS,
    CAN_WORKSPACE_LAYOUT,
    CAN_LAYOUT_HISTORY,
    CAN_LIFECYCLE,
];

/// A whole environment, for a program to run as if the client had started it. It can hold keys:
/// it is never written to disk, and `Debug` shows only how many variables it has.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Environment(pub BTreeMap<String, String>);

impl Environment {
    /// This process's. Variables that are not valid Unicode are left out: they cannot be sent.
    pub fn here() -> Environment {
        Environment(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
        )
    }
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Environment({} variables)", self.0.len())
    }
}

/// The error a terminal channel closes with when another client took the session for itself
/// ([`Op::Detach`]): not a lost connection, so not to be shown again on its own.
pub const DETACHED: &str = "detached";

/// The largest body a frame may carry. A bigger one ends the connection.
pub const MAX_BODY: usize = 1 << 20;

/// The longest answer sent in parts.
pub const MAX_REPLY: usize = 64 << 20;

/// The most bytes one [`Kind::Data`] frame carries, so frames of different channels interleave.
pub const CHUNK: usize = 64 * 1024;

/// The bytes a sender may have on a channel that the reader has not handed back yet.
pub const WINDOW: u64 = 256 * 1024;

/// One batch of changes on an `FsWatch` channel: the paths relative to the root with `/`, or
/// `all` when there were too many to name or the system lost track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchBatch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// What a frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Client → server, first: [`Hello`].
    Hello = 1,
    /// Server → client, answering `Hello`: [`Welcome`].
    Welcome = 2,
    /// Client → server: [`Request`].
    Request = 3,
    /// Server → client: [`Reply`].
    Reply = 4,
    /// Server → client: a part of a [`Reply`] too long for one frame (see [`Frame::part`]).
    Part = 5,
    /// Either way: bytes on a channel (see [`Frame::data`]).
    Data = 8,
    /// Either way: the reader of a channel takes this many more bytes (see [`Frame::credit`]).
    Credit = 9,
    /// Either way: a channel ended (see [`Frame::close`]).
    Close = 10,
}

impl Kind {
    fn from_byte(byte: u8) -> Option<Kind> {
        Some(match byte {
            1 => Kind::Hello,
            2 => Kind::Welcome,
            3 => Kind::Request,
            4 => Kind::Reply,
            5 => Kind::Part,
            8 => Kind::Data,
            9 => Kind::Credit,
            10 => Kind::Close,
            _ => return None,
        })
    }
}

/// One frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub body: Vec<u8>,
}

impl Frame {
    pub fn new(kind: Kind, body: impl Into<Vec<u8>>) -> Frame {
        Frame {
            kind,
            body: body.into(),
        }
    }

    /// A frame of `kind` with `value` as its JSON body.
    pub fn json(kind: Kind, value: &impl Serialize) -> Frame {
        Frame::new(
            kind,
            serde_json::to_vec(value).expect("protocol values serialize"),
        )
    }

    /// The body read as JSON of type `T`.
    pub fn parse<T: for<'de> Deserialize<'de>>(&self) -> io::Result<T> {
        serde_json::from_slice(&self.body).map_err(|e| invalid(format!("bad {:?}: {e}", self.kind)))
    }

    /// `bytes` on `channel`: its 4-byte id, then the bytes.
    pub fn data(channel: u32, bytes: &[u8]) -> Frame {
        let mut body = Vec::with_capacity(4 + bytes.len());
        body.extend_from_slice(&channel.to_be_bytes());
        body.extend_from_slice(bytes);
        Frame::new(Kind::Data, body)
    }

    /// A part of the answer to request `id`: the 8-byte id, 1 when it is the last part, the bytes.
    pub fn part(id: u64, last: bool, bytes: &[u8]) -> Frame {
        let mut body = Vec::with_capacity(9 + bytes.len());
        body.extend_from_slice(&id.to_be_bytes());
        body.push(u8::from(last));
        body.extend_from_slice(bytes);
        Frame::new(Kind::Part, body)
    }

    /// A `Part` frame's request, whether it is the last, and its bytes.
    pub fn parse_part(&self) -> io::Result<(u64, bool, &[u8])> {
        match self.body.split_first_chunk::<8>() {
            Some((id, [last, rest @ ..])) => Ok((u64::from_be_bytes(*id), *last != 0, rest)),
            _ => Err(invalid("a bad part".into())),
        }
    }

    /// The reader of `channel` takes `bytes` more: the id, then a 4-byte count.
    pub fn credit(channel: u32, bytes: u32) -> Frame {
        let mut body = channel.to_be_bytes().to_vec();
        body.extend_from_slice(&bytes.to_be_bytes());
        Frame::new(Kind::Credit, body)
    }

    /// `channel` ended, as `how` says: the id, then [`Closed`] as JSON.
    pub fn close(channel: u32, how: &Closed) -> Frame {
        let mut body = channel.to_be_bytes().to_vec();
        body.extend(serde_json::to_vec(how).expect("protocol values serialize"));
        Frame::new(Kind::Close, body)
    }

    /// The channel of a `Data`, `Credit` or `Close` frame, and the rest of its body.
    pub fn channel(&self) -> io::Result<(u32, &[u8])> {
        match self.body.split_first_chunk::<4>() {
            Some((id, rest)) => Ok((u32::from_be_bytes(*id), rest)),
            None => Err(invalid(format!("a {:?} without a channel", self.kind))),
        }
    }

    /// A `Credit` frame's channel and count.
    pub fn parse_credit(&self) -> io::Result<(u32, u32)> {
        let (channel, rest) = self.channel()?;
        let count = <[u8; 4]>::try_from(rest).map_err(|_| invalid("a bad credit".into()))?;
        Ok((channel, u32::from_be_bytes(count)))
    }

    /// A `Close` frame's channel and how it ended.
    pub fn parse_close(&self) -> io::Result<(u32, Closed)> {
        let (channel, rest) = self.channel()?;
        let how = if rest.is_empty() {
            Closed::default()
        } else {
            serde_json::from_slice(rest).map_err(|e| invalid(format!("bad Close: {e}")))?
        };
        Ok((channel, how))
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Writes `frame` whole. Bodies over [`MAX_BODY`] are refused.
pub fn write_frame(out: &mut impl Write, frame: &Frame) -> io::Result<()> {
    if frame.body.len() > MAX_BODY {
        return Err(invalid(format!("a frame of {} bytes", frame.body.len())));
    }
    let len = u32::try_from(frame.body.len() + 1).expect("bounded by MAX_BODY");
    let mut bytes = Vec::with_capacity(5 + frame.body.len());
    bytes.extend_from_slice(&len.to_be_bytes());
    bytes.push(frame.kind as u8);
    bytes.extend_from_slice(&frame.body);
    out.write_all(&bytes)?;
    out.flush()
}

/// Reads one frame. `Ok(None)` at a clean end of the stream (between frames).
pub fn read_frame(input: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len - 1 > MAX_BODY {
        return Err(invalid(format!("a frame of {len} bytes")));
    }
    let mut bytes = vec![0u8; len];
    input.read_exact(&mut bytes)?;
    let kind = Kind::from_byte(bytes[0]).ok_or_else(|| invalid(format!("kind {}", bytes[0])))?;
    bytes.remove(0);
    Ok(Some(Frame { kind, body: bytes }))
}

/// The first frame of a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    /// The hex token from the server's token file. Empty from a client behind
    /// `robotou server stdio`, which puts the token in on its way to the server.
    #[serde(default)]
    pub token: String,
    /// The client takes an answer in parts ([`Kind::Part`]); an older one would end the connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parts: bool,
}

/// The server's answer to [`Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// What the server can do beyond the first servers of this version ([`CAN`]): a field an older
    /// one does not know is ignored, not refused, so robotou looks here before it relies on one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub can: Vec<String>,
    pub version: u32,
    /// The robotou version of the server.
    #[serde(default)]
    pub server: String,
    /// The commit the server was built from, when a release workflow built it (`ROBOTOU_COMMIT`):
    /// robotou compares it with the latest stable release to keep the host's server up to date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Set when the server refuses the client; the connection then ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The machine the server runs on (version 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<HostInfo>,
}

/// The machine a server runs on, as [`Op::Info`] and [`Welcome`] report it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    /// `linux` or `windows` (Rust's names).
    pub os: String,
    /// `x86_64`, `aarch64`, … (Rust's names).
    pub arch: String,
    /// The user's home folder.
    pub home: String,
    /// The shell a new terminal gets.
    pub shell: String,
    /// The robotou version of the server.
    pub version: String,
    /// The programs found on the server's `PATH` among those robotou uses (`git`, `gdb`), by
    /// name, with where they are.
    #[serde(default)]
    pub tools: BTreeMap<String, String>,
    /// The host's clock, in seconds since the epoch; 0 from a server that does not say.
    #[serde(default)]
    pub now: u64,
    /// Robotou's data folder on this machine.
    #[serde(default)]
    pub data_dir: String,
    /// None: legacy daemon. Empty: invalid profile; never fall back to another root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp_root: Option<String>,
}

/// Capacity of the workspace filesystem. Reserved space may be free but unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpace {
    pub total: u64,
    pub used: u64,
    pub available: u64,
}

/// Live resource telemetry of the machine a server runs on, as [`Op::Metrics`] reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostMetrics {
    /// Interface addresses reported by the workspace host. Never a list of dial targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_addresses: Option<Vec<(String, std::net::IpAddr)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_disk: Option<DiskSpace>,
    /// Hottest CPU package reading, in degrees Celsius.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_temp_c: Option<f32>,
    /// Overall CPU utilization in percent (`0.0..=100.0`), from the delta since the previous
    /// sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    /// Logical CPU core count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    /// Used memory in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_used_bytes: Option<u64>,
    /// Total physical memory in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    /// Aggregate disk read throughput in bytes/sec across block devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_read_bps: Option<u64>,
    /// Aggregate disk write throughput in bytes/sec across block devices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_write_bps: Option<u64>,
    /// Aggregate network receive throughput in bytes/sec across non-loopback interfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_rx_bps: Option<u64>,
    /// Aggregate network transmit throughput in bytes/sec across non-loopback interfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_tx_bps: Option<u64>,
    /// Battery charge percentage (`0..=100`); `None` when the machine has no battery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_percent: Option<u8>,
    /// Whether the battery is charging (or full on AC); `None` when unknown or no battery exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_charging: Option<bool>,
    /// 1-, 5-, and 15-minute load averages (Linux); `None` where unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_avg: Option<[f32; 3]>,
    /// Hostname of the machine, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// System uptime in seconds, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
}

impl HostMetrics {
    /// A per-client change token. Only computed during inventory refreshes.
    pub fn address_version(&self) -> u64 {
        use sha2::{Digest, Sha256};
        let Some(rows) = &self.network_addresses else {
            return 0;
        };
        let digest = Sha256::digest(serde_json::to_vec(rows).expect("IP tuples serialize"));
        u64::from_be_bytes(digest[..8].try_into().unwrap()).max(1)
    }
}

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// The machine the server runs on: [`HostInfo`].
    Info,
    /// Local clients derive the private address from their own authenticated
    /// manager directory. Never pass a path or a bearer token over the wire.
    TerminalEndpoint {
        name: String,
        create: bool,
    },
    /// Read state, optionally requesting a graceful exit once all work and clients are gone.
    Lifecycle {
        restart_when_idle: bool,
    },
    /// Live host telemetry: [`HostMetrics`].
    Metrics,
    /// Like Metrics, with capacity for the specified host directory.
    WorkspaceMetrics {
        root: String,
        /// Omit to skip interface enumeration. Zero requests a full inventory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known_addresses: Option<u64>,
    },
    /// Exchange one versioned draft with the host; never implies a disk write unless requested.
    Collaborate {
        request: crate::collab::Request,
    },
    /// Look up the last edit for one project and collaboration.
    CollabProgress {
        root: String,
        session: String,
    },
    WorkspaceLayoutHistory {
        root: String,
    },
    WorkspaceLayout {
        root: String,
        save: Option<crate::workspace_layout::Snapshot>,
        #[serde(default)]
        expected: Option<[u8; 32]>,
    },
    CollaborateTracked {
        request: crate::collab::Request,
        tracking: crate::collab::Tracking,
    },
    /// Where each of `names` is on the server's `PATH`: an object of the ones found.
    Which {
        names: Vec<String>,
    },
    /// The sessions running.
    List,
    /// Only workspaces with live sessions, plus explicitly unassigned sessions.
    Workspaces,
    /// Attach only to this instance, at its existing geometry. Never creates a shell.
    Resume {
        name: String,
        instance: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history: Option<HistoryLimit>,
    },
    /// Set a live terminal's display name. Empty clears it. Never changes the attach key.
    SetSessionLabel {
        name: String,
        label: String,
    },
    /// Each Data frame is a JSON string: initial display name, then changes (empty on reset).
    WatchSessionLabel {
        name: String,
    },
    /// Show the session `name` on a new channel, making it (running `shell` in `cwd`) when it is
    /// not there. The reply is [`Opened`]; the channel's first data is the current screen. Data
    /// sent on the channel is typed into the session; closing it stops showing it.
    Attach {
        name: String,
        cwd: String,
        /// Absolute host workspace root. Only consulted when creating a session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_root: Option<String>,
        /// The program to start; empty for the default shell.
        #[serde(default)]
        shell: String,
        rows: u16,
        cols: u16,
        /// New-shell adapter policy. It never retrofits an existing session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integration: Option<ShellIntegrationRequest>,
        /// Whole environment for a newly created local kept shell only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<Environment>,
        /// Receive private integration frames and a metadata snapshot.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        subscribe_integration: bool,
        /// The receiving robotou pane understands an inline agent checkpoint.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        agent_checkpoint: bool,
        /// Stable identity chosen by a local terminal for its relay attachment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<u64>,
    },
    /// Subscribes a separate local client to content-free notices for an attachment.
    ProbeWatch {
        name: String,
        attachment: u64,
    },
    /// A new size for the session shown on `channel`.
    Resize {
        channel: u32,
        rows: u16,
        cols: u16,
    },
    /// Enqueues an integration probe for admission by the session's single writer.
    Probe {
        name: String,
        attachment: u64,
        written_bytes: u64,
        foreign_sequence: u64,
        foreign_count: u64,
        bytes: Vec<u8>,
    },
    /// End the session `name`.
    Kill {
        name: String,
    },
    /// Types Ctrl+C into the session `name`, as a key pressed in it would.
    Interrupt {
        name: String,
    },
    /// Stops showing the session `name` to every other connection: their channels close with
    /// the error `detached` (see [`DETACHED`]). The reply is `{detached}`, how many.
    Detach {
        name: String,
    },
    /// End every session and the server.
    Stop,
    /// Explicitly discard unsaved host drafts on shutdown; never sent by automatic upgrades.
    StopDiscardDrafts,
    /// This client is done: the server ends the connection.
    Bye,
    /// The entries of the folder `dir` (relative to `root`, `""` for the root) as the workspace
    /// lists them: `.git` and ignored entries left out, unless `all` (then only `.git`).
    /// [`FileEntry`]s.
    FsList {
        root: String,
        dir: String,
        #[serde(default)]
        all: bool,
    },
    /// Every file under `root` with the same rules, relative and with `/`, after at most `cap`
    /// entries visited.
    FsWalk {
        root: String,
        cap: usize,
        /// The files as one string, joined with [`BETWEEN_PATHS`], which is much quicker to pack
        /// and read than a list. An older server does not know this and gives the list.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        joined: bool,
    },
    /// Follows changes under `root` (M8-3b) on a new channel (the reply is [`Opened`]): each
    /// `Data` is one batch, the JSON of [`WatchBatch`]. The client closing the channel stops it;
    /// it ends with the connection, or with an error when the folder goes away.
    FsWatch {
        root: String,
    },
    /// What `path` is ([`FileStat`]), not following a link; `null` when nothing is there.
    FsStat {
        path: String,
    },
    /// Whether `path` (relative to `root`) stays in `root` where links lead and, with `writing`,
    /// outside `.git`: a `denied` error when not. Asked before the agent or a plugin uses it.
    FsInside {
        root: String,
        path: String,
        writing: bool,
    },
    /// The regular file `path` on a new channel, refused past `limit` bytes. The reply is
    /// [`Opened`] with the file's `size` and `mtime`; the data follows, then a `Close`.
    FsRead {
        path: String,
        limit: u64,
    },
    /// Replaces `path` with what the client sends on a new channel, if the file is still
    /// `base`: the bytes go to a temporary file beside it, which is renamed over it once the
    /// client closes the channel. The server's `Close` says how it went: `result` is the new
    /// [`FileVersion`], or `{ "conflict": "why" }` with nothing changed.
    ///
    /// With `in_place` ([`CAN_WRITE_IN_PLACE`]) the bytes are written into the file itself, where
    /// links lead, so that it keeps its links, owner and permissions, and one that may not be
    /// written is refused. They are held in memory until the client closes the channel.
    FsWrite {
        path: String,
        base: WriteBase,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        in_place: bool,
    },
    /// Makes the folder `path`, whose parent exists; an `exists` error when something is there.
    FsMkdir {
        path: String,
    },
    /// Moves `from` to `to`, never over something: an `exists` error then.
    FsRename {
        from: String,
        to: String,
    },
    /// Deletes `path` (relative) under `root` for good, a folder with everything in it; a link, not
    /// what it leads to. An older server answers `unsupported`.
    FsRemove {
        root: String,
        path: String,
    },
    /// Starts the program `argv[0]` (found on the server's `PATH`) with the rest as its
    /// arguments, in `cwd`, with `env` added to the server's environment, or to `environment`
    /// when given ([`CAN_ENVIRONMENT`]). The reply is
    /// [`Opened`] with a second channel, `stderr`. Data the client sends on `channel` is the
    /// program's input, and closing it ends the input; the program's output comes on `channel`
    /// and its errors on `stderr`. When the program has ended and both are read out, `channel`
    /// closes with its exit code (`stderr` closes first). It ends with the connection.
    Spawn {
        argv: Vec<String>,
        cwd: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<Environment>,
    },
    /// Starts a process that stays in this server when the connection ends. The reply opens its
    /// input/output channel and its stderr channel, and gives an unguessable `process` id plus
    /// the running input and output positions.
    KeepSpawn {
        argv: Vec<String>,
        cwd: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<Environment>,
    },
    /// Shows a kept process again. `stdout` and `stderr` are the first bytes the client still
    /// needs; the reply says how much input reached the process, so the rest can be sent again.
    KeepAttach {
        process: String,
        stdout: u64,
        stderr: u64,
    },
    /// Stops a kept process. With `forget`, it cannot be attached again (used for an explicit
    /// debug stop, workspace close or quit).
    KeepSignal {
        process: String,
        signal: Signal,
        #[serde(default)]
        forget: bool,
    },
    /// Forgets a kept process after its end was read.
    KeepForget {
        process: String,
    },
    /// Connects from the server's machine to `host:port` (TCP) and carries the connection on
    /// the channel of the reply ([`Opened`]): data both ways with credit. Closing the channel
    /// from the client ends what it sends (half close); the channel closes when the other side
    /// has ended too. Port forwards use it.
    Connect {
        host: String,
        port: u16,
    },
    /// Starts a kept job (see [`crate::jobs`]): `{id}`. `environment` is as for `Spawn`, and not
    /// part of what is kept about the job. (The other job ops name it `job`: `id`
    /// is the request's own.)
    JobStart {
        argv: Vec<String>,
        cwd: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<Environment>,
        name: String,
        workspace: String,
    },
    /// The kept jobs (of `workspace`, or all): a list of [`crate::jobs::JobInfo`].
    JobList {
        #[serde(default)]
        workspace: Option<String>,
    },
    /// A job's output from `from` on a channel ([`Opened`] with `from`, the position it starts
    /// at), then, with `follow`, as it comes; the channel closes with the job's end, its
    /// `result` the job.
    JobAttach {
        job: String,
        from: u64,
        follow: bool,
    },
    /// Stops a job.
    JobSignal {
        job: String,
        signal: Signal,
    },
    /// Forgets an ended job and its output.
    JobForget {
        job: String,
    },
    /// Gives a job another name (what people see).
    JobRename {
        job: String,
        name: String,
    },
    /// Stops the program on `channel` (opened by `Spawn`).
    Signal {
        channel: u32,
        signal: Signal,
    },
    /// Installs a pinned language server in robotou's data folder. `source` is a release asset
    /// already copied to the host after a download failed there.
    LspInstall {
        language: String,
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Cancels the language-server installation named by `token`.
    LspCancel {
        token: String,
    },
    /// The server resolves both the directory and the pinned version itself.
    LspUninstall {
        language: String,
    },
    /// Only this host can validate ownership of the managed executable.
    LspLookup {
        language: String,
    },
    /// Lines matching the regular expression `pattern` in the files of `dir` (under `root`), as
    /// the agent's `search_text` shows them: a string.
    FsSearch {
        root: String,
        dir: String,
        pattern: String,
        max: usize,
    },
    /// Unfiltered entries of `dir` below an explicit root, without following links. `.git` is
    /// reported as excluded. At most `cap` directory entries are examined; a partial answer has
    /// `complete: false` and must not be used as a complete inventory.
    ScopedList {
        root: String,
        dir: String,
        cap: usize,
    },
    /// Metadata for a root-relative path, without following its final component or any parent
    /// link. Missing paths answer `null`.
    ScopedStat {
        root: String,
        path: String,
    },
    /// A confined regular file on a channel, refused past `limit`. The opening reply includes the
    /// [`FileVersion`] computed from exactly the bytes sent.
    ScopedRead {
        root: String,
        path: String,
        limit: u64,
    },
    /// Fixed-size block or shorter final block. Only sent to a capable host.
    ScopedBlock {
        root: String,
        path: String,
        offset: u64,
    },
    /// One bounded set of visible image tiles, using the same scope as ScopedRead.
    ScopedImage {
        root: String,
        path: String,
        view: crate::pixels::View,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<crate::pixels::Base>,
    },
    /// Makes one confined directory. Existing directories are successful and distinguished from
    /// newly created ones; an existing non-directory is an error.
    ScopedMkdir {
        root: String,
        path: String,
    },
    /// Stages bytes beside a confined destination and commits them only if it is still `base`.
    ScopedWrite {
        root: String,
        path: String,
        base: WriteBase,
    },
}

/// How [`Op::Signal`] stops a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    /// Ctrl+C: SIGINT to its process group on Unix; on Windows the same as `Kill`.
    Interrupt,
    /// SIGTERM to its process group on Unix; on Windows the same as `Kill`.
    Terminate,
    /// SIGKILL to its process group on Unix; the process ends on Windows.
    Kill,
}

/// An entry of a folder, as [`Op::FsList`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
}

/// What is at a path, as [`Op::FsStat`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub is_file: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// Seconds since the epoch.
    pub mtime: Option<u32>,
}

/// The kind of a confined filesystem entry. Links are never followed by scoped operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopedFileKind {
    File,
    Directory,
    Link,
    Other,
}

/// Metadata returned by confined inventory and stat operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedMetadata {
    pub kind: ScopedFileKind,
    pub size: u64,
    /// Seconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<u32>,
    /// Leaf spelling stored by the filesystem for stat results; absent in listings and answers
    /// from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_name: Option<String>,
}

/// A stable category for an entry that could not be inventoried or is intentionally excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopedIssueCode {
    InvalidName,
    PermissionDenied,
    Io,
    Excluded,
    LimitExceeded,
}

/// One result in a confined directory listing. Entry failures do not discard successful peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ScopedListItem {
    Entry {
        name: String,
        metadata: ScopedMetadata,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        code: ScopedIssueCode,
        message: String,
    },
}

/// A bounded confined listing. `complete == false` is never a successful complete inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedListReply {
    pub items: Vec<ScopedListItem>,
    pub complete: bool,
}

/// Result of confined mkdir. `created == false` means a directory already existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedMkdirReply {
    pub created: bool,
}

/// Opening reply for a confined file read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedReadOpened {
    pub channel: u32,
    pub version: FileVersion,
}

/// Which version of a file a copy was made from (robotou-remote's `Version`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersion {
    pub size: u64,
    /// Seconds since the epoch, when known.
    pub mtime: Option<u32>,
    /// [`fnv1a`] of the contents.
    pub hash: u64,
}

/// What a write expects to replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteBase {
    /// Nothing may be there yet.
    New,
    /// The file must still be this version.
    Version(FileVersion),
    /// Whatever is there is replaced.
    Any,
}

/// FNV-1a of `data`: the hash of a [`FileVersion`].
pub fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Adapter policy for a shell made by Attach.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellIntegrationRequest {
    #[serde(default)]
    pub load_bash_completion: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history_exclude: Vec<String>,
}

/// Admission result for a kept-session probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeVerdict {
    Written,
    Deferred,
    Rejected,
}

/// The reply to an operation that opens a channel. A client knows a reply opens one by its
/// `channel` field, before the channel's first data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opened {
    pub channel: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<u64>,
    #[serde(default)]
    pub foreign_sequence: u64,
    #[serde(default)]
    pub foreign_count: u64,
    /// Attach: whether the session was made now.
    #[serde(default)]
    pub created: bool,
    /// Attach: bytes in the initial screen snapshot before live output begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_bytes: Option<u64>,
    /// Current text-free shell metadata, only for an opted-in attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<robotou_core::shell_integration::IntegrationMetadata>,
}

/// How a channel ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Closed {
    /// The exit code of the program behind it, when it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<u32>,
    /// Why it was cut off, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What came of it, for a channel whose end has a result (a write).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// A request: an operation and the id its reply carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyError {
    pub code: String,
    pub message: String,
}

/// The answer to the request `id`: `ok` or `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ReplyError>,
}

impl Reply {
    pub fn ok(id: u64, value: impl Serialize) -> Reply {
        Reply {
            id,
            ok: Some(serde_json::to_value(value).expect("protocol values serialize")),
            error: None,
        }
    }

    pub fn error(id: u64, code: &str, message: impl Into<String>) -> Reply {
        Reply {
            id,
            ok: None,
            error: Some(ReplyError {
                code: code.to_string(),
                message: message.into(),
            }),
        }
    }

    /// The channels this reply opens: its `channel`, and a program's `stderr`.
    pub fn opened(&self) -> Vec<u32> {
        let Some(ok) = self.ok.as_ref() else {
            return Vec::new();
        };
        ["channel", "stderr"]
            .iter()
            .filter_map(|key| ok.get(key)?.as_u64())
            .filter_map(|id| u32::try_from(id).ok())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSession {
    #[serde(flatten)]
    pub session: SessionInfo,
    /// Absent only on fallback to legacy List.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveWorkspace {
    pub id: String,
    pub root: String,
    pub sessions: Vec<LiveSession>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceList {
    pub workspaces: Vec<LiveWorkspace>,
    pub unassigned: Vec<LiveSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryLimit {
    pub max_lines: u32,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scrollback {
    /// Oldest first. Each rendered row costs its UTF-8 length plus one LF.
    pub lines: Vec<String>,
    pub bytes: usize,
    pub truncated: bool,
    pub at_capacity: bool,
}

/// Geometry, optional plain text history and the channel snapshot share one cut.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeInfo {
    pub rows: u16,
    pub cols: u16,
    pub alternate_screen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Scrollback>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TerminalOpened {
    #[serde(flatten)]
    pub opened: Opened,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumeInfo>,
}

/// One session, as [`Op::List`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub name: String,
    /// For display only. Control operations continue to use `name`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    /// Connections showing it now.
    pub clients: u32,
    /// When it last printed something, in seconds since the epoch.
    pub activity: u64,
    /// The program in front, where the system tells (Linux); else the shell.
    pub command: String,
    /// The folder its shell is in, where the system tells (Linux); else where it started.
    pub dir: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Request` flattens its op beside its own `id`: an op with a field of that name would not
    /// parse back (the server would drop the connection).
    #[test]
    fn job_ops_survive_the_request_they_ride_in() {
        for op in [
            Op::JobAttach {
                job: "j".into(),
                from: 3,
                follow: true,
            },
            Op::JobSignal {
                job: "j".into(),
                signal: Signal::Interrupt,
            },
            Op::JobForget { job: "j".into() },
            Op::JobList { workspace: None },
            Op::JobRename {
                job: "j".into(),
                name: "n".into(),
            },
            Op::Interrupt { name: "s".into() },
            Op::Detach { name: "s".into() },
        ] {
            let request = Request { id: 7, op };
            let text = serde_json::to_string(&request).unwrap();
            let back: Request = serde_json::from_str(&text).unwrap();
            assert_eq!(back.id, 7, "{text}");
            assert_eq!(
                serde_json::to_string(&back.op).unwrap(),
                serde_json::to_string(&request.op).unwrap()
            );
        }
    }

    #[test]
    fn frames_go_through_whole_and_end_cleanly() {
        let mut wire = Vec::new();
        let hello = Frame::json(
            Kind::Hello,
            &Hello {
                version: VERSION,
                token: "ab".into(),
                parts: false,
            },
        );
        write_frame(&mut wire, &hello).unwrap();
        write_frame(&mut wire, &Frame::data(3, b"ls\r")).unwrap();
        let mut input = wire.as_slice();
        let first = read_frame(&mut input).unwrap().unwrap();
        assert_eq!(first.kind, Kind::Hello);
        assert_eq!(first.parse::<Hello>().unwrap().token, "ab");
        let data = read_frame(&mut input).unwrap().unwrap();
        assert_eq!(data.channel().unwrap(), (3, &b"ls\r"[..]));
        assert_eq!(read_frame(&mut input).unwrap(), None, "a clean end");
    }

    #[test]
    fn oversized_unknown_and_cut_frames_are_errors() {
        let big = Frame::new(Kind::Data, vec![0; MAX_BODY + 1]);
        assert!(write_frame(&mut Vec::new(), &big).is_err());
        let mut wire = ((MAX_BODY + 2) as u32).to_be_bytes().to_vec();
        wire.push(8);
        assert!(read_frame(&mut wire.as_slice()).is_err(), "too long");
        let wire = [0, 0, 0, 1, 99];
        assert!(read_frame(&mut wire.as_slice()).is_err(), "unknown kind");
        let wire = [0, 0, 0, 5, 8, b'a'];
        assert!(read_frame(&mut wire.as_slice()).is_err(), "cut short");
    }

    #[test]
    fn requests_carry_their_operation_inline() {
        let request = Request {
            id: 7,
            op: Op::Attach {
                name: "robotou-x-1".into(),
                cwd: "/p".into(),
                workspace_root: None,
                shell: String::new(),
                rows: 24,
                cols: 80,
                integration: None,
                environment: None,
                subscribe_integration: false,
                agent_checkpoint: false,
                attachment: None,
            },
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["op"], "attach");
        assert_eq!(json["id"], 7);
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
        let stop: Request = serde_json::from_str(r#"{"id":1,"op":"stop"}"#).unwrap();
        assert_eq!(stop.op, Op::Stop);
    }

    #[test]
    fn channel_frames_carry_their_channel() {
        assert_eq!(Frame::credit(7, 4096).parse_credit().unwrap(), (7, 4096));
        let how = Closed {
            code: Some(3),
            ..Closed::default()
        };
        assert_eq!(Frame::close(9, &how).parse_close().unwrap(), (9, how));
        assert!(Frame::new(Kind::Data, vec![1, 2]).channel().is_err());
        assert!(Frame::new(Kind::Credit, vec![0, 0, 0, 1])
            .parse_credit()
            .is_err());
        let reply = Reply::ok(
            1,
            Opened {
                channel: 5,
                attachment: None,
                foreign_sequence: 0,
                foreign_count: 0,
                created: true,
                snapshot_bytes: None,
                integration: None,
            },
        );
        assert_eq!(reply.opened(), [5]);
        let old: Opened = serde_json::from_str(r#"{"channel":5,"created":true}"#).unwrap();
        assert_eq!(old.snapshot_bytes, None);
        assert_eq!(old.integration, None);
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("snapshot_bytes")
            .is_none());
        let with_snapshot = Opened {
            snapshot_bytes: Some(17),
            ..old
        };
        assert_eq!(
            serde_json::to_value(with_snapshot).unwrap()["snapshot_bytes"],
            17
        );
        assert_eq!(Reply::ok(2, ()).opened(), Vec::<u32>::new());
        let spawned = Reply::ok(3, serde_json::json!({ "channel": 6, "stderr": 7 }));
        assert_eq!(spawned.opened(), [6, 7]);
    }

    #[test]
    fn scoped_file_wire_shapes_are_typed_and_round_trip() {
        assert!(CAN.contains(&CAN_SCOPED_FILES));
        let operations = [
            Op::ScopedList {
                root: "/workspace".into(),
                dir: "docs".into(),
                cap: 17,
            },
            Op::ScopedStat {
                root: "/workspace".into(),
                path: "docs/a.md".into(),
            },
            Op::ScopedRead {
                root: "/workspace".into(),
                path: "docs/a.md".into(),
                limit: 1024,
            },
            Op::ScopedMkdir {
                root: "/workspace".into(),
                path: "new".into(),
            },
            Op::ScopedWrite {
                root: "/workspace".into(),
                path: "docs/a.md".into(),
                base: WriteBase::Version(FileVersion {
                    size: 3,
                    mtime: Some(4),
                    hash: 5,
                }),
            },
        ];
        for op in operations {
            let request = Request { id: 41, op };
            let value = serde_json::to_value(&request).unwrap();
            assert!(value["op"].as_str().unwrap().starts_with("scoped_"));
            assert_eq!(serde_json::from_value::<Request>(value).unwrap(), request);
        }

        let reply = ScopedListReply {
            complete: false,
            items: vec![
                ScopedListItem::Entry {
                    name: ".hidden".into(),
                    metadata: ScopedMetadata {
                        kind: ScopedFileKind::File,
                        size: 9,
                        mtime: None,
                        actual_name: None,
                    },
                },
                ScopedListItem::Error {
                    name: Some(".git".into()),
                    code: ScopedIssueCode::Excluded,
                    message: "excluded".into(),
                },
                ScopedListItem::Error {
                    name: None,
                    code: ScopedIssueCode::LimitExceeded,
                    message: "bounded".into(),
                },
            ],
        };
        let value = serde_json::to_value(&reply).unwrap();
        assert_eq!(value["complete"], false);
        assert_eq!(value["items"][1]["code"], "excluded");
        assert_eq!(
            serde_json::from_value::<ScopedListReply>(value).unwrap(),
            reply
        );

        let opened = ScopedReadOpened {
            channel: 7,
            version: FileVersion {
                size: 2,
                mtime: None,
                hash: fnv1a(b"hi"),
            },
        };
        let value = serde_json::to_value(opened).unwrap();
        assert_eq!(value["version"]["hash"], fnv1a(b"hi"));
        assert_eq!(
            serde_json::from_value::<ScopedReadOpened>(value).unwrap(),
            opened
        );
    }

    #[test]
    fn metrics_op_and_host_metrics_round_trip_and_tolerate_partial_json() {
        assert!(CAN.contains(&CAN_METRICS));
        let request = Request {
            id: 9,
            op: Op::Metrics,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json, serde_json::json!({ "id": 9, "op": "metrics" }));
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);

        // Forward compatibility: empty JSON and unknown future fields deserialize cleanly.
        let empty: HostMetrics = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, HostMetrics::default());
        let future: HostMetrics =
            serde_json::from_str(r#"{"cpu_percent":12.5,"future_field":true}"#).unwrap();
        assert_eq!(future.cpu_percent, Some(12.5));
        assert_eq!(future.battery_percent, None);
    }
}
