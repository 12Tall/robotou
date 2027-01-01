//! Linux resource isolation for child programs and interactive sessions.
//!
//! Protects `sshd` and the host control plane from runaway builds, language servers, and agents:
//! - Raises child `oom_score_adj` (`+500` for [`crate::process::Proc`], `+300` for PTY shells)
//!   using async-signal-safe syscalls in `pre_exec` (never lowering an already higher score).
//! - Applies `nice +10` and best-effort lowest I/O priority (`IOPRIO_CLASS_BE`, level 7).
//! - On hosts with user systemd and delegated cgroup v2 `memory`, runs [`crate::process::Proc`]
//!   inside a transient `.scope` under a per-server child slice (`robotou-w<hash>.slice`) with
//!   `MemoryAccounting=yes`, `MemoryHigh`, `MemoryMax`, bounded `MemorySwapMax`, `TasksMax`,
//!   `CPUWeight`, and `IOWeight`, and kills escaped descendants via `cgroup.kill` on `SIGKILL`.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Environment variable selecting the guard mode: `auto` (default), `strict`, or `off`.
pub const ENV_GUARD_MODE: &str = "ROBOTOU_RESOURCE_GUARD";
/// Environment variable setting the memory cap (e.g. `75%`, `8G`, `512M`, or `none`).
pub const ENV_MEMORY_MAX: &str = "ROBOTOU_MEMORY_MAX";
/// Environment variable setting the task/PID cap (e.g. `2048` or `none`).
pub const ENV_TASKS_MAX: &str = "ROBOTOU_TASKS_MAX";
/// Optional custom systemd slice name under `robotou.slice` (e.g. `robotou-dev.slice`).
pub const ENV_RESOURCE_SLICE: &str = "ROBOTOU_RESOURCE_SLICE";

/// Default `oom_score_adj` for client-spawned programs (`Proc::spawn`).
pub const DEFAULT_OOM_SCORE_ADJ: i32 = 500;
/// Minimum `oom_score_adj` applied best-effort to interactive PTY shells (`Session::spawn`).
pub const SESSION_OOM_SCORE_ADJ: i32 = 300;
/// Default CPU nice value for client-spawned programs.
pub const DEFAULT_NICE: i32 = 10;
/// Default memory cap percentage of host RAM.
pub const DEFAULT_MEMORY_PERCENT: u8 = 75;
/// Minimum allowed percentage memory cap.
pub const MIN_MEMORY_PERCENT: u8 = 10;
/// Maximum allowed percentage memory cap.
pub const MAX_MEMORY_PERCENT: u8 = 95;
/// Minimum allowed fixed-byte memory cap (64 MiB).
pub const MIN_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound on `MemorySwapMax` (2 GiB) to avoid swap thrashing.
pub const MAX_SWAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Fallback `MemorySwapMax` (1 GiB) when host total RAM cannot be read.
pub const FALLBACK_SWAP_BYTES: u64 = 1024 * 1024 * 1024;
/// Default task/PID limit for guarded scopes and slices.
pub const DEFAULT_TASKS_MAX: u32 = 2048;
/// Minimum allowed task/PID limit.
pub const MIN_TASKS_MAX: u32 = 32;
/// Maximum allowed task/PID limit.
pub const MAX_TASKS_MAX: u32 = 65_536;
/// Default cgroup v2 `CPUWeight` (below the default 100 so SSH stays responsive).
pub const DEFAULT_CPU_WEIGHT: u32 = 50;
/// Default cgroup v2 `IOWeight` (below the default 100 so SSH stays responsive).
pub const DEFAULT_IO_WEIGHT: u32 = 30;

/// How the Linux resource guard enforces isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuardMode {
    /// Use cgroup v2 user scopes when available; always apply `oom_score_adj`, `nice`, and `ionice`.
    Auto,
    /// Require both a cgroup v2 user scope (with effective limits enforced) and
    /// `oom_score_adj >= 500`; fail closed otherwise.
    Strict,
    /// Disable the resource guard completely.
    Off,
}

impl GuardMode {
    /// Parses `ROBOTOU_RESOURCE_GUARD`.
    pub fn parse(raw: Option<&str>) -> io::Result<Self> {
        let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(Self::Auto);
        };
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "strict" => Ok(Self::Strict),
            "off" => Ok(Self::Off),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {ENV_GUARD_MODE} value '{value}' (expected auto, strict, or off)"),
            )),
        }
    }
}

/// Memory cap for guarded child workloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryLimit {
    /// Percentage of host RAM (`10..=95`).
    Percent(u8),
    /// Fixed byte cap (`>= 64 MiB`).
    Bytes(u64),
    /// Explicitly uncapped (`infinity` in systemd).
    None,
}

/// Resolved systemd memory properties for a slice or scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryProperties {
    pub high: String,
    pub max: String,
    pub swap_max: String,
}

impl MemoryLimit {
    /// Parses `ROBOTOU_MEMORY_MAX`.
    pub fn parse(raw: Option<&str>) -> io::Result<Self> {
        let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(Self::Percent(DEFAULT_MEMORY_PERCENT));
        };
        let lower = value.to_ascii_lowercase();
        if matches!(lower.as_str(), "none" | "infinity") {
            return Ok(Self::None);
        }
        if let Some(num) = lower.strip_suffix('%') {
            let pct: u8 = num.parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid {ENV_MEMORY_MAX} percentage '{value}'"),
                )
            })?;
            if !(MIN_MEMORY_PERCENT..=MAX_MEMORY_PERCENT).contains(&pct) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{ENV_MEMORY_MAX} percentage '{value}' must be between {MIN_MEMORY_PERCENT}% and {MAX_MEMORY_PERCENT}%"
                    ),
                ));
            }
            return Ok(Self::Percent(pct));
        }

        let (digits, mult): (&str, u64) = if let Some(s) = lower.strip_suffix("tib") {
            (s, 1024u64.pow(4))
        } else if let Some(s) = lower.strip_suffix("gib") {
            (s, 1024u64.pow(3))
        } else if let Some(s) = lower.strip_suffix("mib") {
            (s, 1024u64.pow(2))
        } else if let Some(s) = lower.strip_suffix("kib") {
            (s, 1024)
        } else if let Some(s) = lower.strip_suffix('t') {
            (s, 1024u64.pow(4))
        } else if let Some(s) = lower.strip_suffix('g') {
            (s, 1024u64.pow(3))
        } else if let Some(s) = lower.strip_suffix('m') {
            (s, 1024u64.pow(2))
        } else if let Some(s) = lower.strip_suffix('k') {
            (s, 1024)
        } else {
            (lower.as_str(), 1)
        };

        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {ENV_MEMORY_MAX} value '{value}'"),
            ));
        }
        let count: u64 = digits.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {ENV_MEMORY_MAX} value '{value}'"),
            )
        })?;
        let bytes = count.checked_mul(mult).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{ENV_MEMORY_MAX} value '{value}' overflows"),
            )
        })?;
        if bytes < MIN_MEMORY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{ENV_MEMORY_MAX} value '{value}' must be at least 64M"),
            ));
        }
        Ok(Self::Bytes(bytes))
    }

    /// Computes `MemoryHigh`, `MemoryMax`, and `MemorySwapMax` systemd property values.
    ///
    /// When uncapped (`MemoryLimit::None`), all three return `"infinity"` so previously applied
    /// runtime slice limits are explicitly cleared.
    pub fn systemd_properties(self, total_ram_bytes: Option<u64>) -> MemoryProperties {
        match self {
            Self::None => MemoryProperties {
                high: "infinity".into(),
                max: "infinity".into(),
                swap_max: "infinity".into(),
            },
            Self::Percent(pct) => {
                let high_pct = ((u32::from(pct) * 85) / 100)
                    .max(1)
                    .min(u32::from(pct.saturating_sub(1)));
                let swap_bytes = match total_ram_bytes {
                    Some(total) => {
                        let cap = total.saturating_mul(u64::from(pct)) / 100;
                        (cap / 4).min(MAX_SWAP_BYTES)
                    }
                    None => FALLBACK_SWAP_BYTES,
                };
                MemoryProperties {
                    high: format!("{high_pct}%"),
                    max: format!("{pct}%"),
                    swap_max: swap_bytes.to_string(),
                }
            }
            Self::Bytes(bytes) => {
                let high_bytes = (bytes.saturating_mul(85) / 100).min(bytes.saturating_sub(1));
                let swap_bytes = (bytes / 4).min(MAX_SWAP_BYTES);
                MemoryProperties {
                    high: high_bytes.to_string(),
                    max: bytes.to_string(),
                    swap_max: swap_bytes.to_string(),
                }
            }
        }
    }
}

/// Task/PID cap for guarded scopes and slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TasksLimit {
    Max(u32),
    Infinity,
}

impl TasksLimit {
    /// Parses `ROBOTOU_TASKS_MAX`.
    pub fn parse(raw: Option<&str>) -> io::Result<Self> {
        let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(Self::Max(DEFAULT_TASKS_MAX));
        };
        let lower = value.to_ascii_lowercase();
        if matches!(lower.as_str(), "none" | "infinity") {
            return Ok(Self::Infinity);
        }
        let n: u32 = value.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {ENV_TASKS_MAX} value '{value}'"),
            )
        })?;
        if !(MIN_TASKS_MAX..=MAX_TASKS_MAX).contains(&n) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{ENV_TASKS_MAX} value '{value}' must be between {MIN_TASKS_MAX} and {MAX_TASKS_MAX}"
                ),
            ));
        }
        Ok(Self::Max(n))
    }

    /// Formats the systemd `TasksMax=` property value.
    pub fn as_systemd_value(self) -> String {
        match self {
            Self::Max(n) => n.to_string(),
            Self::Infinity => "infinity".into(),
        }
    }
}

/// Resolved Linux resource guard configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardConfig {
    pub mode: GuardMode,
    pub memory: MemoryLimit,
    pub tasks: TasksLimit,
    pub slice: String,
    pub oom_score_adj: i32,
    pub nice: i32,
}

impl GuardConfig {
    /// Loads configuration for `place_dir`, merging persisted `<place>/resource-guard.json`
    /// overrides over process environment variables and built-in defaults.
    pub fn from_env_for_place(place_dir: Option<&Path>) -> io::Result<Self> {
        crate::resource_guard_host::resolve_config_and_source(place_dir).map(|(_, cfg, _)| cfg)
    }

    /// Loads configuration using an arbitrary key lookup (used by tests without mutating env).
    pub fn from_lookup<F>(
        lookup: F,
        place_dir: Option<&str>,
        default_dir: Option<&str>,
    ) -> io::Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mode = GuardMode::parse(lookup(ENV_GUARD_MODE).as_deref())?;
        let memory = MemoryLimit::parse(lookup(ENV_MEMORY_MAX).as_deref())?;
        let tasks = TasksLimit::parse(lookup(ENV_TASKS_MAX).as_deref())?;
        let slice = resolve_slice_name(
            lookup(ENV_RESOURCE_SLICE).as_deref(),
            place_dir,
            lookup("ROBOTOU_SERVER_DIR").as_deref(),
            default_dir,
        )?;
        Ok(Self {
            mode,
            memory,
            tasks,
            slice,
            oom_score_adj: DEFAULT_OOM_SCORE_ADJ,
            nice: DEFAULT_NICE,
        })
    }
}

/// Validates an explicit `ROBOTOU_RESOURCE_SLICE` or derives a per-server slice under
/// `robotou.slice` from `place_dir`, `ROBOTOU_SERVER_DIR`, or the user's default server dir.
pub fn resolve_slice_name(
    explicit: Option<&str>,
    place_dir: Option<&str>,
    server_dir: Option<&str>,
    default_dir: Option<&str>,
) -> io::Result<String> {
    if let Some(raw) = explicit.map(str::trim).filter(|v| !v.is_empty()) {
        let valid_chars = raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !raw.starts_with("robotou-")
            || !raw.ends_with(".slice")
            || raw.len() > 64
            || raw.contains("..")
            || !valid_chars
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "invalid {ENV_RESOURCE_SLICE} value '{raw}' (expected robotou-<name>.slice)"
                ),
            ));
        }
        return Ok(raw.to_string());
    }
    let key = place_dir
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| server_dir.map(str::trim).filter(|v| !v.is_empty()))
        .or_else(|| default_dir.map(str::trim).filter(|v| !v.is_empty()))
        .unwrap_or("default");
    Ok(format!("robotou-w{:08x}.slice", fnv1a(key)))
}

/// Stable 32-bit FNV-1a hash matching `Place`.
fn fnv1a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Parses `MemTotal:` in bytes from `/proc/meminfo` text.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_meminfo_total_bytes(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
        return kib.checked_mul(1024);
    }
    None
}

/// Parses a signed ASCII integer (with optional leading/trailing whitespace) without allocating.
#[cfg(any(target_os = "linux", test))]
fn parse_i32_ascii(bytes: &[u8]) -> Option<i32> {
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let negative = if bytes[i] == b'-' {
        i += 1;
        true
    } else if bytes[i] == b'+' {
        i += 1;
        false
    } else {
        false
    };
    let start = i;
    let mut acc: i32 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let digit = i32::from(bytes[i] - b'0');
        acc = acc.checked_mul(10)?;
        acc = if negative {
            acc.checked_sub(digit)?
        } else {
            acc.checked_add(digit)?
        };
        i += 1;
    }
    if i == start {
        return None;
    }
    Some(acc)
}

/// Formats an `i32` into a stack ASCII buffer (no heap allocation).
#[cfg(any(target_os = "linux", test))]
fn format_i32_stack(mut value: i32) -> ([u8; 16], usize) {
    let mut rev = [0u8; 16];
    let mut rev_len = 0;
    let negative = value < 0;
    if value == 0 {
        rev[0] = b'0';
        rev_len = 1;
    } else {
        while value != 0 {
            let rem = (value % 10).unsigned_abs() as u8;
            rev[rev_len] = b'0' + rem;
            rev_len += 1;
            value /= 10;
        }
    }
    let mut out = [0u8; 16];
    let mut len = 0;
    if negative {
        out[0] = b'-';
        len = 1;
    }
    for idx in (0..rev_len).rev() {
        out[len] = rev[idx];
        len += 1;
    }
    (out, len)
}

/// Extracts the cgroup v2 unified hierarchy path from `/proc/<pid>/cgroup` content.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_v2_path(content: &str) -> Option<&str> {
    for line in content.lines() {
        if let Some(path) = line.strip_prefix("0::") {
            let trimmed = path.trim();
            if trimmed.starts_with('/') {
                return Some(trimmed);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, HashMap};
    use std::ffi::{CString, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use crate::proto::Environment;

    use super::{
        format_i32_stack, parse_cgroup_v2_path, parse_i32_ascii, parse_meminfo_total_bytes,
        GuardConfig, GuardMode, MemoryLimit, MemoryProperties, TasksLimit, DEFAULT_CPU_WEIGHT,
        DEFAULT_IO_WEIGHT, SESSION_OOM_SCORE_ADJ,
    };

    const SYSTEMD_CALL_TIMEOUT: Duration = Duration::from_secs(2);
    const SLICE_CACHE_TTL: Duration = Duration::from_secs(5);
    const STRICT_VERIFY_TIMEOUT: Duration = Duration::from_millis(250);
    const IOPRIO_WHO_PROCESS: libc::c_int = 1;
    const IOPRIO_CLASS_BE: libc::c_int = 2;
    const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
    const IOPRIO_BEST_EFFORT_LOWEST: libc::c_int = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7;

    static SCOPE_SEQ: AtomicU64 = AtomicU64::new(1);
    static SUPPORTS_EXPAND_ENV_NO: OnceLock<bool> = OnceLock::new();

    type BusKey = (Option<String>, Option<String>);

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct AppliedSlice {
        memory: MemoryProperties,
        tasks: String,
        applied_at: Instant,
    }

    static APPLIED_SLICES: OnceLock<Mutex<HashMap<(BusKey, String), AppliedSlice>>> =
        OnceLock::new();

    /// Prepared command along with its transient systemd scope unit and expected `cgroup.kill` path.
    pub struct PreparedCommand {
        pub command: Command,
        pub scope_unit: Option<String>,
        pub scope_kill_path: Option<PathBuf>,
    }

    /// Builds a [`Command`] configured with the Linux resource guard.
    pub fn prepare_command(
        program: &str,
        args: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
        config: &GuardConfig,
    ) -> io::Result<PreparedCommand> {
        if config.mode == GuardMode::Off {
            return Ok(PreparedCommand {
                command: build_direct_command(program, args, cwd, env, environment),
                scope_unit: None,
                scope_kill_path: None,
            });
        }

        let bus_env = effective_bus_env(env, environment);
        let cgroup_plan = plan_cgroup_scope(config, &bus_env);

        let (mut command, scope_unit, scope_kill_path) = match cgroup_plan {
            Ok(plan) => {
                // Resolve cwd and executable up front into an absolute path so missing binaries
                // return NotFound/PermissionDenied directly and relative PATH entries resolve
                // against `cwd` rather than the daemon's cwd.
                let resolved_program = resolve_executable(program, cwd, env, environment)?;
                let mut cmd = Command::new(&plan.systemd_run);
                if let Some(whole) = environment {
                    cmd.env_clear().envs(&whole.0);
                }
                cmd.envs(env)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .args([
                        "--user",
                        "--quiet",
                        "--scope",
                        &format!("--unit={}", plan.scope_unit),
                        &format!("--slice={}", config.slice),
                        "-p",
                        "MemoryAccounting=yes",
                        "-p",
                        &format!("CPUWeight={DEFAULT_CPU_WEIGHT}"),
                        "-p",
                        &format!("IOWeight={DEFAULT_IO_WEIGHT}"),
                        "-p",
                        &format!("TasksMax={}", plan.tasks_val),
                        "-p",
                        &format!("MemoryHigh={}", plan.memory.high),
                        "-p",
                        &format!("MemoryMax={}", plan.memory.max),
                        "-p",
                        &format!("MemorySwapMax={}", plan.memory.swap_max),
                    ]);
                // systemd >= 258 expands `$VAR` / `$$` in `--scope` arguments by default unless
                // `--expand-environment=no` is passed.
                if systemd_run_supports_expand_env_no(&plan.systemd_run) {
                    cmd.arg("--expand-environment=no");
                }
                cmd.arg("--").arg(&resolved_program).args(args);
                if !cwd.is_empty() {
                    cmd.current_dir(cwd);
                }
                cmd.process_group(0);
                (cmd, Some(plan.scope_unit), Some(plan.scope_kill_path))
            }
            Err(reason) => {
                if config.mode == GuardMode::Strict {
                    return Err(io::Error::other(format!(
                        "robotou Linux resource guard (strict) cannot enforce cgroup v2 scope: {reason}"
                    )));
                }
                (
                    build_direct_command(program, args, cwd, env, environment),
                    None,
                    None,
                )
            }
        };

        let target_oom = config.oom_score_adj.clamp(-1000, 1000);
        let (oom_buf, oom_len) = format_i32_stack(target_oom);
        let target_nice = config.nice.clamp(-20, 19);
        let strict = config.mode == GuardMode::Strict;
        // SAFETY: `apply_child_guard_pre_exec` performs only async-signal-safe raw syscalls
        // (`open`, `read`, `write`, `close`, `setpriority`, `syscall(SYS_ioprio_set)`) with
        // stack buffers and zero heap allocation or locking.
        unsafe {
            command.pre_exec(move || {
                apply_child_guard_pre_exec(target_oom, &oom_buf[..oom_len], target_nice, strict)
            });
        }

        Ok(PreparedCommand {
            command,
            scope_unit,
            scope_kill_path,
        })
    }

    /// In `strict` mode, verifies that the spawned child actually entered `scope_unit` and that
    /// systemd applied the requested kernel cgroup v2 limits (`memory.max`, `pids.max`,
    /// `oom_score_adj`). If limits were ignored or not enforced, terminates the child and fails
    /// closed.
    pub fn verify_strict_enforcement(
        child: &mut Child,
        config: &GuardConfig,
        scope_unit: &str,
        retained_kill_path: &mut Option<PathBuf>,
    ) -> io::Result<()> {
        if config.mode != GuardMode::Strict {
            return Ok(());
        }
        let pid = child.id();
        let expected_suffix = format!("/{scope_unit}");
        let start = Instant::now();
        let mut pause = Duration::from_millis(2);
        loop {
            if let Ok(content) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) {
                if let Some(rel) = parse_cgroup_v2_path(&content) {
                    if rel.ends_with(&expected_suffix) {
                        let cg_dir = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
                        *retained_kill_path = Some(cg_dir.join("cgroup.kill"));
                        if let Err(err) = check_effective_limits(pid, &cg_dir, config) {
                            kill_strict_failure(child, pid, Some(&cg_dir.join("cgroup.kill")));
                            return Err(err);
                        }
                        return Ok(());
                    }
                }
            }
            if let Ok(Some(_)) = child.try_wait() {
                // Short-lived command already finished; pre-spawn subtree_control, slice property,
                // and pre_exec oom_score_adj checks already succeeded.
                return Ok(());
            }
            if start.elapsed() >= STRICT_VERIFY_TIMEOUT {
                kill_strict_failure(child, pid, retained_kill_path.as_deref());
                return Err(io::Error::other(format!(
                    "robotou Linux resource guard (strict): child {pid} did not enter scope {scope_unit}"
                )));
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }

    fn check_effective_limits(pid: u32, cg_dir: &Path, config: &GuardConfig) -> io::Result<()> {
        if let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj")) {
            if let Ok(actual) = raw.trim().parse::<i32>() {
                let expected = config.oom_score_adj.clamp(-1000, 1000);
                if actual < expected {
                    return Err(io::Error::other(format!(
                        "robotou Linux resource guard (strict): oom_score_adj={actual} < {expected}"
                    )));
                }
            }
        }
        if config.memory != MemoryLimit::None {
            let mem_max = std::fs::read_to_string(cg_dir.join("memory.max")).map_err(|e| {
                io::Error::other(format!(
                    "robotou Linux resource guard (strict): cannot read memory.max: {e}"
                ))
            })?;
            if mem_max.trim() == "max" {
                return Err(io::Error::other(
                    "robotou Linux resource guard (strict): scope memory.max remained uncapped ('max')",
                ));
            }
        }
        if config.tasks != TasksLimit::Infinity {
            let pids_max = std::fs::read_to_string(cg_dir.join("pids.max")).map_err(|e| {
                io::Error::other(format!(
                    "robotou Linux resource guard (strict): cannot read pids.max: {e}"
                ))
            })?;
            if pids_max.trim() == "max" {
                return Err(io::Error::other(
                    "robotou Linux resource guard (strict): scope pids.max remained uncapped ('max')",
                ));
            }
        }
        Ok(())
    }

    fn kill_strict_failure(child: &mut Child, pid: u32, kill_path: Option<&Path>) {
        if let Ok(group) = libc::pid_t::try_from(pid) {
            if group > 0 {
                // SAFETY: plain POSIX signal to child's process group.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
        }
        if let Some(path) = kill_path {
            kill_scope_path(path);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn build_direct_command(
        program: &str,
        args: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
    ) -> Command {
        let mut command = Command::new(program);
        if let Some(whole) = environment {
            command.env_clear().envs(&whole.0);
        }
        command
            .args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !cwd.is_empty() {
            command.current_dir(cwd);
        }
        command.process_group(0);
        command
    }

    struct BusEnv {
        xdg_runtime_dir: Option<String>,
        dbus_address: Option<String>,
    }

    impl BusEnv {
        fn has_any(&self) -> bool {
            self.xdg_runtime_dir.is_some() || self.dbus_address.is_some()
        }

        fn key(&self) -> BusKey {
            (self.xdg_runtime_dir.clone(), self.dbus_address.clone())
        }

        fn apply_to(&self, cmd: &mut Command) {
            match &self.xdg_runtime_dir {
                Some(v) => {
                    cmd.env("XDG_RUNTIME_DIR", v);
                }
                None => {
                    cmd.env_remove("XDG_RUNTIME_DIR");
                }
            }
            match &self.dbus_address {
                Some(v) => {
                    cmd.env("DBUS_SESSION_BUS_ADDRESS", v);
                }
                None => {
                    cmd.env_remove("DBUS_SESSION_BUS_ADDRESS");
                }
            }
        }
    }

    /// Returns `Some(val)` when `key` is set in the child's effective environment (even if empty),
    /// or `None` when unset.
    fn effective_var_raw(
        key: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
    ) -> Option<String> {
        if let Some(v) = env.get(key) {
            return Some(v.clone());
        }
        if let Some(whole) = environment {
            return whole.0.get(key).cloned();
        }
        std::env::var(key).ok()
    }

    fn effective_var_nonempty(
        key: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
    ) -> Option<String> {
        effective_var_raw(key, env, environment).filter(|v| !v.is_empty())
    }

    fn effective_bus_env(
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
    ) -> BusEnv {
        BusEnv {
            xdg_runtime_dir: effective_var_nonempty("XDG_RUNTIME_DIR", env, environment),
            dbus_address: effective_var_nonempty("DBUS_SESSION_BUS_ADDRESS", env, environment),
        }
    }

    struct CgroupScopePlan {
        systemd_run: PathBuf,
        scope_unit: String,
        scope_kill_path: PathBuf,
        memory: MemoryProperties,
        tasks_val: String,
    }

    fn plan_cgroup_scope(
        config: &GuardConfig,
        bus_env: &BusEnv,
    ) -> Result<CgroupScopePlan, String> {
        if !bus_env.has_any() {
            return Err("user systemd bus environment (XDG_RUNTIME_DIR / DBUS_SESSION_BUS_ADDRESS) is not present".into());
        }
        let systemd_run = find_system_binary("systemd-run")
            .ok_or_else(|| "systemd-run binary not found".to_string())?;
        let systemctl = find_system_binary("systemctl")
            .ok_or_else(|| "systemctl binary not found".to_string())?;

        if config.memory != MemoryLimit::None && !user_controller_enabled("memory") {
            return Err("cgroup v2 memory controller is not enabled on user@.service".into());
        }
        if config.tasks != TasksLimit::Infinity && !user_controller_enabled("pids") {
            return Err("cgroup v2 pids controller is not enabled on user@.service".into());
        }

        let total_ram = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_meminfo_total_bytes(&s));
        let memory = config.memory.systemd_properties(total_ram);
        let tasks_val = config.tasks.as_systemd_value();

        ensure_slice_properties(&systemctl, &config.slice, &memory, &tasks_val, bus_env)?;

        let seq = SCOPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let scope_unit = format!("robotou-p{}-{seq}.scope", std::process::id());
        let uid = current_euid();
        let scope_kill_path = PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/robotou.slice/{}/{scope_unit}/cgroup.kill",
            config.slice
        ));
        Ok(CgroupScopePlan {
            systemd_run,
            scope_unit,
            scope_kill_path,
            memory,
            tasks_val,
        })
    }

    fn systemd_run_supports_expand_env_no(systemd_run: &Path) -> bool {
        *SUPPORTS_EXPAND_ENV_NO.get_or_init(|| {
            let mut cmd = Command::new(systemd_run);
            cmd.arg("--help")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            run_with_timeout(cmd, SYSTEMD_CALL_TIMEOUT)
                .map(|out| String::from_utf8_lossy(&out.stdout).contains("--expand-environment"))
                .unwrap_or(false)
        })
    }

    fn ensure_slice_properties(
        systemctl: &Path,
        slice: &str,
        memory: &MemoryProperties,
        tasks_val: &str,
        bus_env: &BusEnv,
    ) -> Result<(), String> {
        let key = (bus_env.key(), slice.to_string());
        let cache = APPLIED_SLICES.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.get(&key) {
                if prev.memory == *memory
                    && prev.tasks == tasks_val
                    && prev.applied_at.elapsed() < SLICE_CACHE_TTL
                {
                    return Ok(());
                }
            }
        }

        let mut cmd = Command::new(systemctl);
        bus_env.apply_to(&mut cmd);
        cmd.args([
            "--user",
            "set-property",
            "--runtime",
            slice,
            "MemoryAccounting=yes",
            &format!("CPUWeight={DEFAULT_CPU_WEIGHT}"),
            &format!("IOWeight={DEFAULT_IO_WEIGHT}"),
            &format!("TasksMax={tasks_val}"),
            &format!("MemoryHigh={}", memory.high),
            &format!("MemoryMax={}", memory.max),
            &format!("MemorySwapMax={}", memory.swap_max),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

        let output = run_with_timeout(cmd, SYSTEMD_CALL_TIMEOUT)?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            let msg = err.trim();
            return Err(if msg.is_empty() {
                format!(
                    "systemctl --user set-property exited with {}",
                    output.status
                )
            } else {
                format!("systemctl --user set-property failed: {msg}")
            });
        }

        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            key,
            AppliedSlice {
                memory: memory.clone(),
                tasks: tasks_val.to_string(),
                applied_at: Instant::now(),
            },
        );
        Ok(())
    }

    fn run_with_timeout(
        mut cmd: Command,
        timeout: Duration,
    ) -> Result<std::process::Output, String> {
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to start helper: {e}"))?;
        let start = Instant::now();
        let mut pause = Duration::from_millis(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    return child
                        .wait_with_output()
                        .map_err(|e| format!("failed to collect helper output: {e}"));
                }
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("timed out talking to user systemd".into());
                    }
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("failed waiting on helper: {e}"));
                }
            }
        }
    }

    fn current_euid() -> libc::uid_t {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    fn find_system_binary(name: &str) -> Option<PathBuf> {
        for dir in ["/usr/bin", "/bin"] {
            let candidate = Path::new(dir).join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn user_controller_enabled(controller: &str) -> bool {
        let uid = current_euid();
        let base = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service");
        let subtree_ok = std::fs::read_to_string(format!("{base}/cgroup.subtree_control"))
            .map(|s| s.split_whitespace().any(|c| c == controller))
            .unwrap_or(false);
        if subtree_ok {
            return true;
        }
        // Before the first child slice starts, `cgroup.subtree_control` may still be empty even
        // though `cgroup.controllers` delegates the controller to user systemd.
        std::fs::read_to_string(format!("{base}/cgroup.controllers"))
            .map(|s| s.split_whitespace().any(|c| c == controller))
            .unwrap_or(false)
    }

    fn is_executable_file(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if meta.is_dir() {
            return false;
        }
        let Ok(cstr) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `cstr` is NUL-terminated.
        unsafe { libc::access(cstr.as_ptr(), libc::X_OK) == 0 }
    }

    /// Validates `cwd` and resolves `program` to an absolute executable path before invoking
    /// `systemd-run`.
    ///
    /// This preserves `Command::spawn`'s immediate `NotFound` / `PermissionDenied` errors and
    /// avoids systemd resolving relative `PATH` entries against the daemon's cwd instead of `cwd`.
    fn resolve_executable(
        program: &str,
        cwd: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
    ) -> io::Result<PathBuf> {
        let base_dir = if !cwd.is_empty() {
            let meta = std::fs::metadata(cwd)?;
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("not a directory: {cwd}"),
                ));
            }
            let p = Path::new(cwd);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                std::env::current_dir()?.join(p)
            }
        } else {
            std::env::current_dir()?
        };

        if program.contains('/') {
            let path = if Path::new(program).is_absolute() {
                PathBuf::from(program)
            } else {
                base_dir.join(program)
            };
            let meta = std::fs::metadata(&path)?;
            if meta.is_dir() || !is_executable_file(&path) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("not executable: {program}"),
                ));
            }
            return Ok(path);
        }

        // Distinguish unset PATH (POSIX default search path) from explicitly empty PATH ("").
        let path_val: OsString = match effective_var_raw("PATH", env, environment) {
            Some(v) => OsString::from(v),
            None => OsString::from("/usr/bin:/bin"),
        };
        let mut saw_permission_denied = false;
        for dir in std::env::split_paths(&path_val) {
            let search_dir = if dir.as_os_str().is_empty() {
                base_dir.clone()
            } else if dir.is_absolute() {
                dir
            } else {
                base_dir.join(dir)
            };
            let candidate = search_dir.join(program);
            if let Ok(meta) = std::fs::metadata(&candidate) {
                if !meta.is_dir() && is_executable_file(&candidate) {
                    return Ok(candidate);
                }
                saw_permission_denied = true;
            }
        }
        if saw_permission_denied {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("not executable: {program}"),
            ))
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("program not found: {program}"),
            ))
        }
    }

    /// Async-signal-safe `pre_exec` hook raising `oom_score_adj`, `nice`, and `ionice`.
    ///
    /// Performs ONLY raw syscalls with stack buffers (no heap allocations, no mutexes).
    fn apply_child_guard_pre_exec(
        target_oom: i32,
        oom_ascii: &[u8],
        target_nice: i32,
        strict: bool,
    ) -> io::Result<()> {
        let oom_path = c"/proc/self/oom_score_adj".as_ptr();
        let current_oom = read_oom_score_adj_raw(oom_path);
        let needs_raise = current_oom.is_none_or(|cur| cur < target_oom);
        if needs_raise {
            if let Err(err) = write_all_raw(oom_path, oom_ascii) {
                if strict {
                    return Err(err);
                }
            }
        }
        // Best-effort CPU nice and lowest best-effort I/O priority (ignore errors if already
        // higher nice or restricted by seccomp).
        // SAFETY: plain POSIX/Linux syscalls with integer arguments.
        unsafe {
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, target_nice);
            let _ = libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0 as libc::c_int,
                IOPRIO_BEST_EFFORT_LOWEST,
            );
        }
        Ok(())
    }

    fn read_oom_score_adj_raw(path: *const libc::c_char) -> Option<i32> {
        // SAFETY: `path` is a valid NUL-terminated static C string.
        let fd = unsafe { libc::open(path, libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let mut buf = [0u8; 24];
        let mut len = 0;
        loop {
            // SAFETY: writing into valid stack buffer slice.
            let n = unsafe {
                libc::read(
                    fd,
                    buf[len..].as_mut_ptr().cast(),
                    buf.len().saturating_sub(len),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                // SAFETY: closing open fd.
                unsafe { libc::close(fd) };
                return None;
            }
            if n == 0 {
                break;
            }
            len += n as usize;
            if len >= buf.len() {
                break;
            }
        }
        // SAFETY: closing open fd.
        unsafe { libc::close(fd) };
        parse_i32_ascii(&buf[..len])
    }

    fn write_all_raw(path: *const libc::c_char, data: &[u8]) -> io::Result<()> {
        // SAFETY: `path` is a valid NUL-terminated static C string.
        let fd = unsafe { libc::open(path, libc::O_WRONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut written = 0;
        while written < data.len() {
            // SAFETY: reading from valid slice.
            let n =
                unsafe { libc::write(fd, data[written..].as_ptr().cast(), data.len() - written) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                // SAFETY: closing open fd.
                unsafe { libc::close(fd) };
                return Err(err);
            }
            if n == 0 {
                // SAFETY: closing open fd.
                unsafe { libc::close(fd) };
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            written += n as usize;
        }
        // SAFETY: closing open fd.
        unsafe { libc::close(fd) };
        Ok(())
    }

    /// Resolves the cgroup v2 `cgroup.kill` path for `pid` when it belongs to `scope_unit`.
    pub fn scope_kill_path(pid: u32, scope_unit: &str) -> Option<PathBuf> {
        let content = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let rel = parse_cgroup_v2_path(&content)?;
        let expected_suffix = format!("/{scope_unit}");
        if !rel.ends_with(&expected_suffix) {
            return None;
        }
        Some(PathBuf::from(format!("/sys/fs/cgroup{rel}/cgroup.kill")))
    }

    /// Best-effort cgroup v2 `cgroup.kill` so `setsid()` grandchildren cannot escape `SIGKILL`.
    pub fn kill_scope_path(path: &Path) {
        let _ = std::fs::write(path, b"1");
    }

    /// Best-effort safeguard for interactive PTY shells spawned via `portable-pty`:
    /// raises `/proc/<pid>/oom_score_adj` to at least `+300` (never lowering) unless the guard is
    /// disabled (`ROBOTOU_RESOURCE_GUARD=off` or `<place>/resource-guard.json`).
    pub fn protect_session_child(pid: u32, place_dir: Option<&Path>) {
        let Ok(config) = GuardConfig::from_env_for_place(place_dir) else {
            return;
        };
        if config.mode == GuardMode::Off {
            return;
        }
        let path = format!("/proc/{pid}/oom_score_adj");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(current) = raw.trim().parse::<i32>() else {
            return;
        };
        if current < SESSION_OOM_SCORE_ADJ {
            let _ = std::fs::write(&path, SESSION_OOM_SCORE_ADJ.to_string());
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{
    kill_scope_path, prepare_command, protect_session_child, scope_kill_path,
    verify_strict_enforcement, PreparedCommand,
};

pub use crate::resource_guard_host::{
    apply_host_guard_setup, build_host_guard_plan, build_host_undo_script, format_status_report,
    inspect_status, load_policy, normalize_protected_services, policy_path, save_policy,
    undo_host_guard_setup, validate_policy, GuardPolicy, HostDropInFile, HostGuardAudit,
    HostGuardPlan, ProtectedServiceStatus, ResourceGuardStatus,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_mode_parses_defaults_and_rejects_garbage() {
        assert_eq!(GuardMode::parse(None).unwrap(), GuardMode::Auto);
        assert_eq!(GuardMode::parse(Some("")).unwrap(), GuardMode::Auto);
        assert_eq!(GuardMode::parse(Some(" AUTO ")).unwrap(), GuardMode::Auto);
        assert_eq!(GuardMode::parse(Some("strict")).unwrap(), GuardMode::Strict);
        assert_eq!(GuardMode::parse(Some("off")).unwrap(), GuardMode::Off);
        assert_eq!(
            GuardMode::parse(Some("bogus")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn memory_limit_parses_percent_bytes_none_and_computes_high_lt_max() {
        assert_eq!(MemoryLimit::parse(None).unwrap(), MemoryLimit::Percent(75));
        assert_eq!(
            MemoryLimit::parse(Some("60%")).unwrap(),
            MemoryLimit::Percent(60)
        );
        assert_eq!(
            MemoryLimit::parse(Some("256M")).unwrap(),
            MemoryLimit::Bytes(256 * 1024 * 1024)
        );
        assert_eq!(
            MemoryLimit::parse(Some("4GiB")).unwrap(),
            MemoryLimit::Bytes(4 * 1024 * 1024 * 1024)
        );
        assert_eq!(MemoryLimit::parse(Some("none")).unwrap(), MemoryLimit::None);
        assert_eq!(
            MemoryLimit::parse(Some("infinity")).unwrap(),
            MemoryLimit::None
        );

        for bad in ["5%", "99%", "16M", "0", "-10%", "abc", "10G%"] {
            assert_eq!(
                MemoryLimit::parse(Some(bad)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {bad}"
            );
        }

        let props_pct = MemoryLimit::Percent(75).systemd_properties(Some(16 * 1024 * 1024 * 1024));
        assert_eq!(props_pct.high, "63%");
        assert_eq!(props_pct.max, "75%");
        // 75% of 16 GiB = 12 GiB; 12 GiB / 4 = 3 GiB, capped at 2 GiB.
        assert_eq!(props_pct.swap_max, MAX_SWAP_BYTES.to_string());

        let props_small = MemoryLimit::Bytes(512 * 1024 * 1024).systemd_properties(None);
        assert_eq!(props_small.max, (512 * 1024 * 1024u64).to_string());
        assert!(props_small.high.parse::<u64>().unwrap() < 512 * 1024 * 1024);
        assert_eq!(props_small.swap_max, (128 * 1024 * 1024u64).to_string());

        let props_none = MemoryLimit::None.systemd_properties(None);
        assert_eq!(props_none.high, "infinity");
        assert_eq!(props_none.max, "infinity");
        assert_eq!(props_none.swap_max, "infinity");
    }

    #[test]
    fn tasks_limit_and_slice_name_validate_strictly() {
        assert_eq!(
            TasksLimit::parse(None).unwrap(),
            TasksLimit::Max(DEFAULT_TASKS_MAX)
        );
        assert_eq!(
            TasksLimit::parse(Some("512")).unwrap(),
            TasksLimit::Max(512)
        );
        assert_eq!(
            TasksLimit::parse(Some("none")).unwrap(),
            TasksLimit::Infinity
        );
        assert_eq!(TasksLimit::Infinity.as_systemd_value(), "infinity");
        for bad in ["0", "10", "999999", "many"] {
            assert_eq!(
                TasksLimit::parse(Some(bad)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }

        // Same server place shares one slice regardless of working directory; different places get
        // distinct slices.
        let s1 = resolve_slice_name(None, Some("/run/a"), None, None).unwrap();
        let s2 = resolve_slice_name(None, Some("/run/b"), None, None).unwrap();
        let s1_again = resolve_slice_name(None, Some("/run/a"), Some("/ignored"), None).unwrap();
        assert!(s1.starts_with("robotou-w") && s1.ends_with(".slice"));
        assert_ne!(s1, s2);
        assert_eq!(s1, s1_again);
        assert_eq!(
            resolve_slice_name(Some("robotou-ci.slice"), Some("/run/a"), None, None).unwrap(),
            "robotou-ci.slice"
        );
        for bad in [
            "system.slice",
            "robotou-a..b.slice",
            "robotou-bad/x.slice",
            "robotou-x",
        ] {
            assert_eq!(
                resolve_slice_name(Some(bad), None, None, None)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {bad}"
            );
        }
    }

    #[test]
    fn meminfo_cgroup_and_stack_int_helpers_work() {
        let meminfo = "MemTotal:       16384000 kB\nMemFree:         1024000 kB\n";
        assert_eq!(parse_meminfo_total_bytes(meminfo), Some(16_384_000 * 1024));
        assert_eq!(parse_meminfo_total_bytes("nothing"), None);

        let cg =
            "0::/user.slice/user-1000.slice/user@1000.service/robotou.slice/robotou-p1-1.scope\n";
        assert_eq!(
            parse_cgroup_v2_path(cg),
            Some("/user.slice/user-1000.slice/user@1000.service/robotou.slice/robotou-p1-1.scope")
        );
        assert_eq!(parse_cgroup_v2_path("1:name=systemd:/foo\n"), None);

        assert_eq!(parse_i32_ascii(b"0\n"), Some(0));
        assert_eq!(parse_i32_ascii(b"-1000\n"), Some(-1000));
        assert_eq!(parse_i32_ascii(b"  +500 \n"), Some(500));
        assert_eq!(parse_i32_ascii(b"abc"), None);

        for n in [0, 500, -1000, 1000, -1, 42] {
            let (buf, len) = format_i32_stack(n);
            assert_eq!(std::str::from_utf8(&buf[..len]).unwrap(), n.to_string());
        }
    }
}
