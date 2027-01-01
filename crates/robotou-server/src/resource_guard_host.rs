//! Host-level Linux guard policy persistence, service auditing, and one-step systemd drop-in
//! generation for [`crate::resource_guard`].
//!
//! - Persists per-server [`GuardPolicy`] in `<place>/resource-guard.json` (mode `0600` on Unix) so
//!   protocol clients (`Op::ResourceGuardSet`) and CLI (`robotou server guard set`) can configure
//!   memory/task caps and extra critical services (such as `cloudflared.service`,
//!   `tailscaled.service`, etc.) live without restarting the server.
//! - Generates idempotent, reversible `10-robotou-protect.conf` / `10-robotou-delegate.conf`
//!   drop-in plans for `system.slice`, `ssh.service`/`sshd.service`, `cloudflared.service`, any
//!   user-configured critical services, `user-.slice`, and `user@.service`.
//! - Host drop-in application (`apply_host_guard_setup` / `undo_host_guard_setup`) is invoked only
//!   from the local CLI (`robotou server guard setup|undo`), never over the unprivileged protocol.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::resource_guard::{
    resolve_slice_name, GuardConfig, GuardMode, MemoryLimit, TasksLimit, DEFAULT_NICE,
    DEFAULT_OOM_SCORE_ADJ, ENV_GUARD_MODE, ENV_MEMORY_MAX, ENV_RESOURCE_SLICE, ENV_TASKS_MAX,
};

/// File name inside a server's [`crate::Place`] storing the persisted guard policy.
pub const POLICY_FILE_NAME: &str = "resource-guard.json";
/// Maximum number of custom protected services allowed in a single policy.
pub const MAX_PROTECTED_SERVICES: usize = 32;

/// User-configurable resource guard policy (persisted per server `Place` and sent over protocol).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardPolicy {
    /// Guard mode: `auto`, `strict`, or `off`. `None` falls back to environment / default (`auto`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Memory cap: e.g. `75%`, `8G`, `512M`, or `none`. `None` falls back to environment / default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<String>,
    /// Task/PID cap: e.g. `2048` or `none`. `None` falls back to environment / default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks_max: Option<String>,
    /// Custom systemd slice name under `robotou.slice` (e.g. `robotou-dev.slice`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice: Option<String>,
    /// Additional critical Linux systemd services to protect alongside `ssh.service` and
    /// `cloudflared.service` (e.g. `["tailscaled.service", "frpc.service"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_services: Vec<String>,
}

/// Live protection status of a critical host systemd service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedServiceStatus {
    pub unit: String,
    /// `"ssh"`, `"tunnel"`, or `"custom"`.
    pub role: String,
    pub installed: bool,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oom_score_adj: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_min: Option<String>,
    pub protected: bool,
    pub note: String,
}

/// Read-only audit of the host's Linux cgroup v2, user systemd, and critical services.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGuardAudit {
    pub linux: bool,
    pub cgroup_v2: bool,
    pub user_systemd: bool,
    pub memory_delegated: bool,
    pub pids_delegated: bool,
    pub mem_total_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_oom_score_adj: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_slice_memory_min: Option<String>,
    #[serde(default)]
    pub services: Vec<ProtectedServiceStatus>,
}

/// One systemd drop-in file to create or update on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDropInFile {
    pub path: String,
    pub description: String,
    pub content: String,
}

/// Deterministic, reversible host systemd hardening plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGuardPlan {
    #[serde(default)]
    pub files: Vec<HostDropInFile>,
    #[serde(default)]
    pub apply_script: String,
    #[serde(default)]
    pub undo_script: String,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// Full resource guard status returned by `Op::ResourceGuardGet` / `Op::ResourceGuardSet`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceGuardStatus {
    pub policy: GuardPolicy,
    pub effective: GuardConfig,
    /// `"file"`, `"env"`, or `"default"`.
    pub source: String,
    pub host: HostGuardAudit,
    pub plan: HostGuardPlan,
}

/// Path to the persisted policy file for `place_dir`.
pub fn policy_path(place_dir: &Path) -> PathBuf {
    place_dir.join(POLICY_FILE_NAME)
}

/// Normalizes and strictly validates extra systemd `.service` unit names.
pub fn normalize_protected_services(raw: &[String]) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let unit = if trimmed.ends_with(".service") {
            trimmed.to_string()
        } else {
            format!("{trimmed}.service")
        };
        validate_service_unit(&unit)?;
        if !out.contains(&unit) {
            out.push(unit);
        }
        if out.len() > MAX_PROTECTED_SERVICES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("at most {MAX_PROTECTED_SERVICES} protected services are allowed"),
            ));
        }
    }
    Ok(out)
}

fn validate_service_unit(unit: &str) -> io::Result<()> {
    let stem = unit.strip_suffix(".service").unwrap_or("");
    let valid_first = stem
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    let valid_chars = unit
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'-'));
    if stem.is_empty() || !valid_first || unit.len() > 128 || unit.contains("..") || !valid_chars {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid systemd service name '{unit}'"),
        ));
    }
    Ok(())
}

/// Validates and normalizes a [`GuardPolicy`], returning an error if any field is malformed.
pub fn validate_policy(policy: &GuardPolicy) -> io::Result<GuardPolicy> {
    let mode = match policy
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(v) => {
            let parsed = GuardMode::parse(Some(v))?;
            Some(match parsed {
                GuardMode::Auto => "auto".to_string(),
                GuardMode::Strict => "strict".to_string(),
                GuardMode::Off => "off".to_string(),
            })
        }
        None => None,
    };
    let memory_max = match policy
        .memory_max
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(v) => {
            let _ = MemoryLimit::parse(Some(v))?;
            Some(v.to_string())
        }
        None => None,
    };
    let tasks_max = match policy
        .tasks_max
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(v) => {
            let _ = TasksLimit::parse(Some(v))?;
            Some(v.to_string())
        }
        None => None,
    };
    let slice = match policy
        .slice
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(v) => Some(resolve_slice_name(Some(v), None, None, None)?),
        None => None,
    };
    let protected_services = normalize_protected_services(&policy.protected_services)?;
    Ok(GuardPolicy {
        mode,
        memory_max,
        tasks_max,
        slice,
        protected_services,
    })
}

/// Reads `<place>/resource-guard.json` if it exists.
pub fn load_policy(place_dir: &Path) -> io::Result<Option<GuardPolicy>> {
    let path = policy_path(place_dir);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let policy: GuardPolicy = serde_json::from_str(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {}: {e}", path.display()),
        )
    })?;
    validate_policy(&policy).map(Some)
}

/// Validates and atomically writes `<place>/resource-guard.json` (mode `0600` on Unix).
pub fn save_policy(place_dir: &Path, policy: &GuardPolicy) -> io::Result<GuardPolicy> {
    let normalized = validate_policy(policy)?;
    std::fs::create_dir_all(place_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(place_dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = policy_path(place_dir);
    let temp = place_dir.join(format!("{POLICY_FILE_NAME}.{}.tmp", std::process::id()));
    let body = serde_json::to_vec_pretty(&normalized).map_err(io::Error::other)?;
    {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(&temp)?.write_all(&body)?;
    }
    std::fs::rename(&temp, &path)?;
    Ok(normalized)
}

/// Resolves the effective [`GuardConfig`] for `place_dir`, merging persisted `<place>/resource-guard.json`
/// overrides over environment variables and built-in defaults.
pub fn resolve_config_and_source(
    place_dir: Option<&Path>,
) -> io::Result<(GuardPolicy, GuardConfig, String)> {
    let saved = match place_dir {
        Some(dir) => load_policy(dir)?,
        None => None,
    };
    let has_saved_runtime = saved.as_ref().is_some_and(|p| {
        p.mode.is_some() || p.memory_max.is_some() || p.tasks_max.is_some() || p.slice.is_some()
    });
    let has_env = [
        ENV_GUARD_MODE,
        ENV_MEMORY_MAX,
        ENV_TASKS_MAX,
        ENV_RESOURCE_SLICE,
    ]
    .iter()
    .any(|key| {
        std::env::var(key)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    });

    let policy = saved.unwrap_or_default();
    let default_dir = crate::place::default_dir().map(|p| p.to_string_lossy().into_owned());
    let place_str = place_dir.map(|p| p.to_string_lossy().into_owned());

    let mode_raw = policy
        .mode
        .clone()
        .or_else(|| std::env::var(ENV_GUARD_MODE).ok());
    let mem_raw = policy
        .memory_max
        .clone()
        .or_else(|| std::env::var(ENV_MEMORY_MAX).ok());
    let tasks_raw = policy
        .tasks_max
        .clone()
        .or_else(|| std::env::var(ENV_TASKS_MAX).ok());
    let slice_raw = policy
        .slice
        .clone()
        .or_else(|| std::env::var(ENV_RESOURCE_SLICE).ok());

    let effective = GuardConfig {
        mode: GuardMode::parse(mode_raw.as_deref())?,
        memory: MemoryLimit::parse(mem_raw.as_deref())?,
        tasks: TasksLimit::parse(tasks_raw.as_deref())?,
        slice: resolve_slice_name(
            slice_raw.as_deref(),
            place_str.as_deref(),
            std::env::var("ROBOTOU_SERVER_DIR").ok().as_deref(),
            default_dir.as_deref(),
        )?,
        oom_score_adj: DEFAULT_OOM_SCORE_ADJ,
        nice: DEFAULT_NICE,
    };
    let source = if has_saved_runtime {
        "file"
    } else if has_env {
        "env"
    } else {
        "default"
    };
    Ok((policy, effective, source.to_string()))
}

/// Builds a deterministic, reversible systemd drop-in plan from an audit and optional extra
/// protected services.
pub fn build_host_guard_plan(
    audit: &HostGuardAudit,
    extra_services: &[String],
    no_restart: bool,
) -> io::Result<HostGuardPlan> {
    let mut custom_units = normalize_protected_services(extra_services)?;
    let ssh_unit = audit
        .services
        .iter()
        .find(|s| s.role == "ssh" && s.installed)
        .map(|s| s.unit.clone());
    let has_cf = audit
        .services
        .iter()
        .any(|s| s.unit == "cloudflared.service" && (s.installed || s.active))
        || custom_units.iter().any(|u| u == "cloudflared.service");

    // Remove built-in units from custom_units so each service gets its exact role policy.
    custom_units
        .retain(|u| u != "ssh.service" && u != "sshd.service" && u != "cloudflared.service");
    // Also include any custom services already surfaced in the audit.
    for svc in &audit.services {
        if svc.role == "custom"
            && svc.unit != "ssh.service"
            && svc.unit != "sshd.service"
            && svc.unit != "cloudflared.service"
            && !custom_units.contains(&svc.unit)
        {
            custom_units.push(svc.unit.clone());
        }
    }

    let svc_count = usize::from(ssh_unit.is_some()) + usize::from(has_cf) + custom_units.len();
    let small_host = audit.mem_total_mb > 0 && audit.mem_total_mb < 4096;
    let svc_min_mb: u64 = if small_host { 32 } else { 64 };
    let svc_low_mb: u64 = if small_host { 64 } else { 128 };
    let base_min_mb: u64 = if small_host { 96 } else { 192 };
    let sys_min_mb = base_min_mb + (svc_count as u64) * svc_min_mb;
    let sys_low_mb = sys_min_mb + if small_host { 128 } else { 256 };
    let sys_min = format!("{sys_min_mb}M");
    let sys_low = format!("{sys_low_mb}M");
    let svc_min = format!("{svc_min_mb}M");
    let svc_low = format!("{svc_low_mb}M");
    let user_swap = if small_host { "1G" } else { "2G" };

    let mut files = Vec::new();
    let mut restart_units = Vec::new();

    files.push(HostDropInFile {
        path: "/etc/systemd/system/system.slice.d/10-robotou-protect.conf".into(),
        description: format!(
            "Reserve base memory ({sys_min}) and higher CPU/IO weight for system.slice"
        ),
        content: format!(
            "# Managed by robotou server guard setup / undo\n\
             [Slice]\n\
             MemoryMin={sys_min}\n\
             MemoryLow={sys_low}\n\
             CPUWeight=200\n\
             IOWeight=200\n"
        ),
    });

    if let Some(ssh) = &ssh_unit {
        files.push(HostDropInFile {
            path: format!("/etc/systemd/system/{ssh}.d/10-robotou-protect.conf"),
            description: format!(
                "Keep {ssh} at OOMScoreAdjust=0 (prevent session inheritance trap) with MemoryMin={svc_min}"
            ),
            content: format!(
                "# Managed by robotou server guard setup / undo\n\
                 [Service]\n\
                 OOMScoreAdjust=0\n\
                 MemoryMin={svc_min}\n\
                 MemoryLow={svc_low}\n\
                 CPUWeight=500\n\
                 IOWeight=500\n"
            ),
        });
    }

    if has_cf {
        files.push(HostDropInFile {
            path: "/etc/systemd/system/cloudflared.service.d/10-robotou-protect.conf".into(),
            description: format!(
                "Protect cloudflared.service from OOM (OOMScoreAdjust=-900, MemoryMin={svc_min}, 2s auto-restart)"
            ),
            content: format!(
                "# Managed by robotou server guard setup / undo\n\
                 [Unit]\n\
                 StartLimitIntervalSec=0\n\
                 \n\
                 [Service]\n\
                 OOMScoreAdjust=-900\n\
                 MemoryMin={svc_min}\n\
                 MemoryLow={svc_low}\n\
                 CPUWeight=500\n\
                 IOWeight=500\n\
                 Restart=always\n\
                 RestartSec=2s\n"
            ),
        });
        restart_units.push("cloudflared.service".to_string());
    }

    for unit in &custom_units {
        files.push(HostDropInFile {
            path: format!("/etc/systemd/system/{unit}.d/10-robotou-protect.conf"),
            description: format!(
                "Protect {unit} from OOM (OOMScoreAdjust=-900, MemoryMin={svc_min}, CPU/IO priority)"
            ),
            content: format!(
                "# Managed by robotou server guard setup / undo\n\
                 [Service]\n\
                 OOMScoreAdjust=-900\n\
                 MemoryMin={svc_min}\n\
                 MemoryLow={svc_low}\n\
                 CPUWeight=500\n\
                 IOWeight=500\n"
            ),
        });
        restart_units.push(unit.clone());
    }

    files.push(HostDropInFile {
        path: "/etc/systemd/system/user-.slice.d/10-robotou-protect.conf".into(),
        description:
            "Cap per-UID interactive workloads (MemoryHigh=80%, MemoryMax=90%, TasksMax=4096)"
                .into(),
        content: format!(
            "# Managed by robotou server guard setup / undo\n\
             [Slice]\n\
             MemoryAccounting=yes\n\
             MemoryHigh=80%\n\
             MemoryMax=90%\n\
             MemorySwapMax={user_swap}\n\
             TasksMax=4096\n\
             CPUWeight=50\n\
             IOWeight=50\n"
        ),
    });

    if !audit.memory_delegated || !audit.pids_delegated {
        files.push(HostDropInFile {
            path: "/etc/systemd/system/user@.service.d/10-robotou-delegate.conf".into(),
            description: "Delegate cgroup v2 cpu/memory/pids controllers to user@.service".into(),
            content: "# Managed by robotou server guard setup / undo\n\
                      [Service]\n\
                      Delegate=cpu cpuset io memory pids\n"
                .into(),
        });
    }

    let mut apply_script = String::from("#!/bin/bash\nset -eu\n");
    for file in &files {
        let dir = Path::new(&file.path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("/etc/systemd/system");
        apply_script.push_str(&format!("install -d -m 0755 '{dir}'\n"));
        apply_script.push_str(&format!(
            "cat <<'ROBOTOU_GUARD_EOF' > '{}'\n{}ROBOTOU_GUARD_EOF\n",
            file.path, file.content
        ));
        apply_script.push_str(&format!("chmod 0644 '{}'\n", file.path));
    }
    apply_script.push_str("systemctl daemon-reload\n");
    if !no_restart {
        for unit in &restart_units {
            apply_script.push_str(&format!(
                "if systemctl is-active --quiet '{unit}'; then\n\
                 \x20 p=$(systemctl show '{unit}' -p MainPID --value 2>/dev/null || echo 0)\n\
                 \x20 o=$(cat \"/proc/${{p}}/oom_score_adj\" 2>/dev/null || echo 0)\n\
                 \x20 if [ \"${{o:-0}}\" -ge 0 ] 2>/dev/null; then\n\
                 \x20   systemctl restart '{unit}'\n\
                 \x20 fi\n\
                 fi\n"
            ));
        }
    }

    let undo_script = build_host_undo_script();
    let mut notes = Vec::new();
    if !restart_units.is_empty() {
        if no_restart {
            notes.push(
                "Restart skipped (--no-restart); restart protected services when convenient so OOMScoreAdjust=-900 takes effect."
                    .into(),
            );
        } else {
            notes.push(format!(
                "Active unprotected services ({}) will be restarted so OOMScoreAdjust=-900 takes effect immediately (pass --no-restart to defer).",
                restart_units.join(", ")
            ));
        }
    }
    if audit.self_oom_score_adj.is_some_and(|oom| oom < 0) {
        notes.push(
            "Current session has a negative oom_score_adj; keep ssh.service at OOMScoreAdjust=0 and restart ssh.service during a safe window."
                .into(),
        );
    }

    Ok(HostGuardPlan {
        files,
        apply_script,
        undo_script,
        notes,
    })
}

/// Generates the reversible cleanup script that removes only `robotou`-managed drop-in files.
pub fn build_host_undo_script() -> String {
    "#!/bin/bash\n\
     set -eu\n\
     for f in /etc/systemd/system/*.d/10-robotou-protect.conf /etc/systemd/system/*.d/10-robotou-delegate.conf; do\n\
     \x20 [ -e \"$f\" ] || continue\n\
     \x20 d=$(dirname \"$f\")\n\
     \x20 rm -f \"$f\"\n\
     \x20 rmdir \"$d\" 2>/dev/null || true\n\
     done\n\
     systemctl daemon-reload\n"
        .into()
}

/// Collects the complete [`ResourceGuardStatus`] for `place_dir`.
pub fn inspect_status(
    place_dir: &Path,
    extra_services: &[String],
    no_restart: bool,
) -> io::Result<ResourceGuardStatus> {
    let (policy, effective, source) = resolve_config_and_source(Some(place_dir))?;
    let mut merged_extras = policy.protected_services.clone();
    for unit in normalize_protected_services(extra_services)? {
        if !merged_extras.contains(&unit) {
            merged_extras.push(unit);
        }
    }
    let host = probe_host_audit(&merged_extras);
    let plan = build_host_guard_plan(&host, &merged_extras, no_restart)?;
    Ok(ResourceGuardStatus {
        policy,
        effective,
        source,
        host,
        plan,
    })
}

/// Formats a concise human-readable report for `robotou server guard`.
pub fn format_status_report(status: &ResourceGuardStatus) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "robotou Linux resource guard (source: {})\n",
        status.source
    ));
    out.push_str(&format!(
        "  mode:   {:?}\n  memory: {:?}\n  tasks:  {:?}\n  slice:  {}\n",
        status.effective.mode,
        status.effective.memory,
        status.effective.tasks,
        status.effective.slice
    ));
    if !status.policy.protected_services.is_empty() {
        out.push_str(&format!(
            "  extra protected services: {}\n",
            status.policy.protected_services.join(", ")
        ));
    }
    if !status.host.linux {
        out.push_str("  host:   non-Linux (Linux resource guard is inactive on this OS)\n");
        return out;
    }
    out.push_str(&format!(
        "  host:   cgroup_v2={} user_systemd={} memory_delegated={} pids_delegated={} ram={}MiB\n",
        status.host.cgroup_v2,
        status.host.user_systemd,
        status.host.memory_delegated,
        status.host.pids_delegated,
        status.host.mem_total_mb
    ));
    if let Some(oom) = status.host.self_oom_score_adj {
        out.push_str(&format!("  self oom_score_adj: {oom}\n"));
    }
    if let Some(min) = &status.host.system_slice_memory_min {
        out.push_str(&format!("  system.slice memory.min: {min}\n"));
    }
    if !status.host.services.is_empty() {
        out.push_str("  critical services:\n");
        for svc in &status.host.services {
            let mark = if svc.protected { "ok" } else { "warn" };
            let oom = svc
                .oom_score_adj
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into());
            let min = svc.memory_min.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "    [{mark}] {} ({}) installed={} active={} oom={} min={} — {}\n",
                svc.unit, svc.role, svc.installed, svc.active, oom, min, svc.note
            ));
        }
    }
    out.push_str(
        "  one-step host setup: robotou server guard setup [--dry-run] [--no-restart] [--protect <svc>]\n",
    );
    out.push_str("  undo host drop-ins:  robotou server guard undo [--dry-run]\n");
    out
}

#[cfg(target_os = "linux")]
fn probe_host_audit(extra_services: &[String]) -> HostGuardAudit {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use crate::resource_guard::{parse_cgroup_v2_path, parse_meminfo_total_bytes};

    const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

    fn run_capture(program: &str, args: &[&str]) -> Option<(bool, String)> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let start = Instant::now();
        let mut pause = Duration::from_millis(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    let out = child.wait_with_output().ok()?;
                    return Some((
                        out.status.success(),
                        String::from_utf8_lossy(&out.stdout).trim().to_string(),
                    ));
                }
                Ok(None) => {
                    if start.elapsed() >= PROBE_TIMEOUT {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(20));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }

    fn systemctl_path() -> Option<&'static str> {
        ["/usr/bin/systemctl", "/bin/systemctl"]
            .into_iter()
            .find(|p| Path::new(p).exists())
    }

    fn unit_installed(systemctl: &str, unit: &str) -> bool {
        run_capture(systemctl, &["list-unit-files", unit]).is_some_and(|(_, out)| {
            out.lines()
                .any(|l| l.split_whitespace().next() == Some(unit))
        })
    }

    fn unit_active(systemctl: &str, unit: &str) -> bool {
        run_capture(systemctl, &["is-active", unit]).is_some_and(|(ok, out)| ok && out == "active")
    }

    fn unit_prop(systemctl: &str, unit: &str, prop: &str) -> Option<String> {
        run_capture(systemctl, &["show", unit, "-p", prop, "--value"])
            .filter(|(ok, _)| *ok)
            .map(|(_, v)| v)
    }

    fn inspect_service(systemctl: Option<&str>, unit: &str, role: &str) -> ProtectedServiceStatus {
        let installed = systemctl.is_some_and(|sc| unit_installed(sc, unit));
        let active = systemctl.is_some_and(|sc| unit_active(sc, unit));
        let pid = systemctl
            .and_then(|sc| unit_prop(sc, unit, "MainPID"))
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&p| p > 0);
        let cfg_oom = systemctl
            .and_then(|sc| unit_prop(sc, unit, "OOMScoreAdjust"))
            .and_then(|v| v.parse::<i32>().ok());
        let live_oom = pid.and_then(|p| {
            std::fs::read_to_string(format!("/proc/{p}/oom_score_adj"))
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
        });
        let oom_score_adj = live_oom.or(cfg_oom);
        let cgroup = pid.and_then(|p| {
            std::fs::read_to_string(format!("/proc/{p}/cgroup"))
                .ok()
                .and_then(|s| parse_cgroup_v2_path(&s).map(str::to_string))
        });
        let live_min = cgroup.as_deref().and_then(|rel| {
            std::fs::read_to_string(format!("/sys/fs/cgroup{rel}/memory.min"))
                .ok()
                .map(|s| s.trim().to_string())
        });
        let cfg_min = systemctl.and_then(|sc| unit_prop(sc, unit, "MemoryMin"));
        let memory_min = live_min.or(cfg_min);
        let in_user_slice = cgroup
            .as_deref()
            .is_some_and(|cg| cg.contains("/user.slice/"));
        let has_min = memory_min
            .as_deref()
            .is_some_and(|v| !v.is_empty() && v != "0" && v != "[not set]" && v != "infinity");

        let (protected, note) = if role == "ssh" {
            if cfg_oom.is_some_and(|v| v < 0) {
                (
                    false,
                    "ssh.service OOMScoreAdjust is negative (user sessions inherit OOM immunity); set OOMScoreAdjust=0".into(),
                )
            } else if !has_min {
                (
                    true,
                    "OOMScoreAdjust=0 (OpenSSH listener self-protects at -1000); add MemoryMin=64M for stronger protection".into(),
                )
            } else {
                (
                    true,
                    "protected (OOMScoreAdjust=0 + MemoryMin active)".into(),
                )
            }
        } else if !installed && !active {
            (false, "systemd unit not installed on this host".into())
        } else if in_user_slice {
            (
                false,
                "running inside user.slice; run as a system service under system.slice".into(),
            )
        } else if oom_score_adj.is_none_or(|v| v >= 0) {
            (
                false,
                "unprotected (oom_score_adj >= 0); set OOMScoreAdjust=-900 and MemoryMin=64M"
                    .into(),
            )
        } else if !has_min {
            (
                true,
                "OOM protected (negative oom_score_adj); add MemoryMin=64M to shield working set"
                    .into(),
            )
        } else {
            (
                true,
                "protected in system.slice with negative oom_score_adj and MemoryMin".into(),
            )
        };

        ProtectedServiceStatus {
            unit: unit.to_string(),
            role: role.to_string(),
            installed,
            active,
            pid,
            oom_score_adj,
            cgroup,
            memory_min,
            protected,
            note,
        }
    }

    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let cgroup_v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    let user_base = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service");
    let controllers =
        std::fs::read_to_string(format!("{user_base}/cgroup.controllers")).unwrap_or_default();
    let memory_delegated = controllers.split_whitespace().any(|c| c == "memory");
    let pids_delegated = controllers.split_whitespace().any(|c| c == "pids");

    let sc = systemctl_path();
    let user_systemd = sc.is_some_and(|s| {
        run_capture(s, &["--user", "show", "robotou.slice", "-p", "Id"]).is_some_and(|(ok, _)| ok)
    });

    let mem_total_mb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_meminfo_total_bytes(&s))
        .map(|b| b / (1024 * 1024))
        .unwrap_or(0);
    let self_oom_score_adj = std::fs::read_to_string("/proc/self/oom_score_adj")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok());
    let system_slice_memory_min = std::fs::read_to_string("/sys/fs/cgroup/system.slice/memory.min")
        .ok()
        .map(|s| s.trim().to_string());

    let mut services = Vec::new();
    if let Some(s) = sc {
        for ssh in ["ssh.service", "sshd.service"] {
            if unit_installed(s, ssh) {
                services.push(inspect_service(sc, ssh, "ssh"));
                break;
            }
        }
        let cf_installed = unit_installed(s, "cloudflared.service");
        let cf_requested = extra_services.iter().any(|u| u == "cloudflared.service");
        if cf_installed || cf_requested {
            services.push(inspect_service(sc, "cloudflared.service", "tunnel"));
        }
    }
    for unit in extra_services {
        if services.iter().any(|s| s.unit == *unit) {
            continue;
        }
        let role = if unit == "ssh.service" || unit == "sshd.service" {
            "ssh"
        } else if unit == "cloudflared.service" {
            "tunnel"
        } else {
            "custom"
        };
        services.push(inspect_service(sc, unit, role));
    }

    HostGuardAudit {
        linux: true,
        cgroup_v2,
        user_systemd,
        memory_delegated,
        pids_delegated,
        mem_total_mb,
        self_oom_score_adj,
        system_slice_memory_min,
        services,
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_host_audit(_extra_services: &[String]) -> HostGuardAudit {
    HostGuardAudit::default()
}

/// Applies host systemd drop-ins via local CLI (`robotou server guard setup`).
#[cfg(target_os = "linux")]
pub fn apply_host_guard_setup(
    place_dir: &Path,
    extra_services: &[String],
    dry_run: bool,
    no_restart: bool,
) -> io::Result<(ResourceGuardStatus, String)> {
    let status = inspect_status(place_dir, extra_services, no_restart)?;
    if dry_run {
        let mut preview = String::from("Dry run — files that would be written:\n");
        for f in &status.plan.files {
            preview.push_str(&format!(
                "\n--- {} ({}) ---\n{}",
                f.path, f.description, f.content
            ));
        }
        for note in &status.plan.notes {
            preview.push_str(&format!("\nNote: {note}\n"));
        }
        return Ok((status, preview));
    }
    run_privileged_linux_script(&status.plan.apply_script)?;
    let after = inspect_status(place_dir, extra_services, no_restart)?;
    let mut summary = String::from("Applied host systemd protection drop-ins.\n\n");
    summary.push_str(&format_status_report(&after));
    Ok((after, summary))
}

#[cfg(not(target_os = "linux"))]
pub fn apply_host_guard_setup(
    _place_dir: &Path,
    _extra_services: &[String],
    _dry_run: bool,
    _no_restart: bool,
) -> io::Result<(ResourceGuardStatus, String)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "host systemd guard setup is only supported on Linux",
    ))
}

/// Removes only `robotou`-managed drop-in files via local CLI (`robotou server guard undo`).
#[cfg(target_os = "linux")]
pub fn undo_host_guard_setup(dry_run: bool) -> io::Result<String> {
    let script = build_host_undo_script();
    if dry_run {
        return Ok(format!("Dry run — undo script:\n\n{script}"));
    }
    run_privileged_linux_script(&script)?;
    Ok("Removed robotou-managed systemd protection drop-ins and reloaded systemd.".into())
}

#[cfg(not(target_os = "linux"))]
pub fn undo_host_guard_setup(_dry_run: bool) -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "host systemd guard undo is only supported on Linux",
    ))
}

#[cfg(target_os = "linux")]
fn run_privileged_linux_script(script: &str) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::process::Command;

    if !Path::new("/run/systemd/system").is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "systemd is not running on this host (/run/systemd/system missing)",
        ));
    }

    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let mut rand = [0u8; 8];
    getrandom::getrandom(&mut rand).map_err(|e| io::Error::other(e.to_string()))?;
    let hex: String = rand.iter().map(|b| format!("{b:02x}")).collect();
    let path = std::env::temp_dir().join(format!("robotou-guard-{}-{hex}.sh", std::process::id()));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(script.as_bytes())?;
    }
    let _cleanup = TempGuard(path.clone());

    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let status = if euid == 0 {
        Command::new("/bin/bash").arg(&path).status()?
    } else if Path::new("/usr/bin/sudo").exists() {
        Command::new("/usr/bin/sudo")
            .args(["/bin/bash"])
            .arg(&path)
            .status()?
    } else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "root privileges or /usr/bin/sudo required to write /etc/systemd/system",
        ));
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "host guard script failed with {status}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_services_validate_and_deduplicate() {
        let norm = normalize_protected_services(&[
            "tailscaled".into(),
            "cloudflared.service".into(),
            "tailscaled.service".into(),
            "my-app@1".into(),
        ])
        .unwrap();
        assert_eq!(
            norm,
            vec![
                "tailscaled.service",
                "cloudflared.service",
                "my-app@1.service"
            ]
        );
        for bad in [
            "../evil.service",
            "a/b.service",
            "-bad.service",
            "a;rm -rf /.service",
            ".service",
        ] {
            assert_eq!(
                normalize_protected_services(&[bad.into()])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {bad}"
            );
        }
    }

    #[test]
    fn policy_saves_loads_and_overrides_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let saved = save_policy(
            dir.path(),
            &GuardPolicy {
                mode: Some("STRICT".into()),
                memory_max: Some("4G".into()),
                tasks_max: Some("512".into()),
                slice: Some("robotou-custom.slice".into()),
                protected_services: vec!["tailscaled".into(), "frpc.service".into()],
            },
        )
        .unwrap();
        assert_eq!(saved.mode.as_deref(), Some("strict"));
        assert_eq!(
            saved.protected_services,
            vec!["tailscaled.service", "frpc.service"]
        );

        let loaded = load_policy(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, saved);

        let (_, effective, source) = resolve_config_and_source(Some(dir.path())).unwrap();
        assert_eq!(source, "file");
        assert_eq!(effective.mode, GuardMode::Strict);
        assert_eq!(effective.memory, MemoryLimit::Bytes(4 * 1024 * 1024 * 1024));
        assert_eq!(effective.tasks, TasksLimit::Max(512));
        assert_eq!(effective.slice, "robotou-custom.slice");
    }

    #[test]
    fn host_plan_protects_ssh_cloudflared_and_custom_services_safely() {
        let audit = HostGuardAudit {
            linux: true,
            cgroup_v2: true,
            user_systemd: true,
            memory_delegated: false,
            pids_delegated: true,
            mem_total_mb: 16_384,
            self_oom_score_adj: Some(0),
            system_slice_memory_min: Some("0".into()),
            services: vec![
                ProtectedServiceStatus {
                    unit: "ssh.service".into(),
                    role: "ssh".into(),
                    installed: true,
                    active: true,
                    pid: Some(100),
                    oom_score_adj: Some(-1000),
                    cgroup: Some("/system.slice/ssh.service".into()),
                    memory_min: Some("0".into()),
                    protected: true,
                    note: String::new(),
                },
                ProtectedServiceStatus {
                    unit: "cloudflared.service".into(),
                    role: "tunnel".into(),
                    installed: true,
                    active: true,
                    pid: Some(200),
                    oom_score_adj: Some(0),
                    cgroup: Some("/system.slice/cloudflared.service".into()),
                    memory_min: Some("0".into()),
                    protected: false,
                    note: String::new(),
                },
            ],
        };
        let plan = build_host_guard_plan(&audit, &["tailscaled".into()], false).unwrap();
        // system.slice + ssh.service + cloudflared.service + tailscaled.service + user-.slice + user@.service
        assert_eq!(plan.files.len(), 6);
        let ssh_file = plan
            .files
            .iter()
            .find(|f| f.path.contains("ssh.service.d"))
            .unwrap();
        assert!(ssh_file.content.contains("OOMScoreAdjust=0"));
        assert!(!ssh_file.content.contains("OOMScoreAdjust=-900"));

        let cf_file = plan
            .files
            .iter()
            .find(|f| f.path.contains("cloudflared.service.d"))
            .unwrap();
        assert!(cf_file.content.contains("OOMScoreAdjust=-900"));
        assert!(cf_file.content.contains("StartLimitIntervalSec=0"));

        let ts_file = plan
            .files
            .iter()
            .find(|f| f.path.contains("tailscaled.service.d"))
            .unwrap();
        assert!(ts_file.content.contains("OOMScoreAdjust=-900"));

        // 192M base + 3 * 64M = 384M
        let sys_file = plan
            .files
            .iter()
            .find(|f| f.path.contains("system.slice.d"))
            .unwrap();
        assert!(sys_file.content.contains("MemoryMin=384M"));
        assert!(plan
            .apply_script
            .contains("systemctl restart 'cloudflared.service'"));
        assert!(plan
            .apply_script
            .contains("systemctl restart 'tailscaled.service'"));
        assert!(plan.undo_script.contains("10-robotou-protect.conf"));
    }
}
