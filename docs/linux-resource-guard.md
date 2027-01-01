# Linux resource isolation and SSH OOM protection

Heavy builds, language servers, test suites, or AI coding agents running on a Linux host can starve
`sshd` and other critical system services of memory, CPU, I/O, or PIDs long before the kernel OOM
killer fires. This guide covers both `robotou server`'s built-in Linux resource guard and the
host-level systemd/OpenSSH hardening that keeps SSH reachable under runaway workloads.

## 1. Built-in `robotou server` Linux resource guard

On Linux, `robotou server` automatically guards client-spawned programs (`Proc::spawn`, used by
remote commands, kept processes, and background jobs) and interactive terminal sessions
(`Session::spawn`).

### What it enforces

1. **OOM kill priority (`oom_score_adj`)**
   - Programs started via `Proc::spawn` have `/proc/self/oom_score_adj` raised to at least `+500`
     before `exec` (using async-signal-safe syscalls only; never lowered if already higher).
   - Interactive PTY shells started via `Session::spawn` have `/proc/<pid>/oom_score_adj` raised to
     at least `+300` (best-effort, never lowered).
   - Because `robotou server` itself remains at `0` and the `sshd` listener runs at `-1000`, the
     kernel OOM killer targets runaway child workloads first while preserving the server and SSH.
2. **CPU and I/O scheduling priority**
   - Programs started via `Proc::spawn` run at `nice +10` and best-effort lowest I/O priority
     (`IOPRIO_CLASS_BE`, level `7`) so interactive SSH sessions stay responsive under compilation or
     disk-heavy workloads.
3. **cgroup v2 isolation via `systemd-run --user --scope`**
   - When a user systemd instance with a delegated `memory` controller and user bus environment
     (`XDG_RUNTIME_DIR` or `DBUS_SESSION_BUS_ADDRESS`) is available, `Proc::spawn` launches the
     child inside a transient `.scope` under a per-server child slice
     (`robotou-w<hash>.slice` beneath `robotou.slice`).
   - Both the slice and the scope apply:
     - `MemoryAccounting=yes`
     - `CPUWeight=50`
     - `IOWeight=30`
     - `TasksMax` (default `2048`) to prevent fork bombs from exhausting system PIDs
     - `MemoryMax` (default `75%` of host RAM), `MemoryHigh` (`85%` of `MemoryMax` for smooth
       reclaim before OOM), and a bounded `MemorySwapMax` (`min(MemoryMax / 4, 2 GiB)`) to stop
       swap thrashing
   - On `Signal::Kill`, `robotou server` signals the process group and best-effort writes `1` to the
     scope's `cgroup.kill` so even `setsid()` grandchildren cannot escape cleanup.
   - When `ROBOTOU_MEMORY_MAX=none` is set, the slice's runtime `MemoryHigh`, `MemoryMax`, and
     `MemorySwapMax` properties are explicitly reset to `infinity` so earlier caps do not linger.

### Environment configuration

| Variable | Default | Values / Notes |
| --- | --- | --- |
| `ROBOTOU_RESOURCE_GUARD` | `auto` | `auto` (use cgroup v2 when available, always apply `oom_score_adj` / `nice` / `ionice`), `strict` (fail closed if cgroup v2 user scope with delegated `memory` controller or `oom_score_adj >= 500` cannot be enforced), `off` (disable guard). |
| `ROBOTOU_MEMORY_MAX` | `75%` | Percentage (`10%`–`95%`), byte size with suffix (`256M`, `8G`, minimum `64M`), or `none` (uncapped). |
| `ROBOTOU_TASKS_MAX` | `2048` | Integer (`32`–`65536`) or `none` (`infinity`). |
| `ROBOTOU_RESOURCE_SLICE` | auto (`robotou-w<hash>.slice`) | Optional custom systemd slice name under `robotou.slice` (e.g. `robotou-dev.slice`). |

Malformed values for `ROBOTOU_RESOURCE_GUARD`, `ROBOTOU_MEMORY_MAX`, `ROBOTOU_TASKS_MAX`, or
`ROBOTOU_RESOURCE_SLICE` return `InvalidInput` instead of silently disabling protection.

### Protocol API & one-step CLI (`robotou server guard`)

`robotou server` also advertises the `resource-guard-v1` capability (`CAN_RESOURCE_GUARD`) so
clients and local automation can inspect and update guard settings live without restarting the
server:

- **`Op::ResourceGuardGet`** (`Client::resource_guard`): returns the active policy, effective
  resolved limits, live read-only Linux host audit (`cgroup_v2`, user systemd delegation,
  `ssh.service`/`sshd.service`, `cloudflared.service`, and any extra configured services), and a
  deterministic, reversible systemd drop-in plan.
- **`Op::ResourceGuardSet`** (`Client::set_resource_guard`): strictly validates and atomically
  persists `<place>/resource-guard.json` (`0600`), updating runtime limits (`mode`, `memory_max`,
  `tasks_max`, `slice`) and `protected_services` (e.g. `["cloudflared.service", "tailscaled.service"]`)
  immediately for subsequent workloads.

Host `/etc/systemd/system` drop-ins are never applied silently over the unprivileged protocol; use
the dedicated local CLI entry when you want one-step host hardening:

```sh
# Inspect current guard policy, host audit, and detected critical services
robotou server guard

# Update server guard policy & custom critical services (uses v2 protocol when server is running)
robotou server guard set --mode auto --memory 75% --protect cloudflared.service --protect tailscaled.service

# Preview or apply one-step systemd drop-ins (system.slice, ssh, cloudflared, extra services, user-.slice)
robotou server guard setup --dry-run
robotou server guard setup [--no-restart] [--protect frpc.service]

# Revert only robotou-managed 10-robotou-protect.conf / 10-robotou-delegate.conf drop-ins
robotou server guard undo
```

## 2. Host-level OpenSSH, `cloudflared`, and systemd hardening

Process-level guards inside `robotou server` protect against workloads started by `robotou`, while
host-level systemd configuration protects `sshd` and remote-access tunnels such as `cloudflared`
against *any* user process on the machine.

### Watch out for the OpenSSH `OOMScoreAdjust` inheritance trap

OpenSSH compiled with `LINUX_OOM_ADJUST` (standard on Debian, Ubuntu, Fedora, RHEL, Arch) saves its
startup `oom_score_adj`, sets the listening daemon to `-1000`, and restores the saved value for
every user login session.

- **Do NOT** set `OOMScoreAdjust=-1000` (or a strongly negative value such as `-900`) in
  `ssh.service` / `sshd.service`. Doing so makes OpenSSH save that negative value as the baseline
  and restore it onto every interactive SSH shell and child workload (`-1000` exempts them from
  OOM completely, and `-900` strongly biases OOM away from them), while `pam_systemd` does **not**
  reset `oom_score_adj`.
- **Do** keep `OOMScoreAdjust=0` on `ssh.service` / `sshd.service` so the listener stays at `-1000`
  and user sessions start at `0`.

### Protect `cloudflared.service` (Cloudflare Tunnel) alongside `sshd`

If SSH or remote access goes through Cloudflare Tunnel (`cloudflared`), protecting `sshd` alone is
not enough: if the kernel OOM killer kills `cloudflared` or heavy builds starve it of CPU/memory,
remote access drops even while `sshd` is still running.

- **Always run `cloudflared` as a system service (`system.slice/cloudflared.service`)**, not inside
  an interactive shell, `tmux`, or `systemd --user`. A `cloudflared` process inside `user-.slice`
  is subject to user memory caps and can be terminated by `systemd-oomd` alongside runaway builds.
- **Unlike `ssh.service`, setting `OOMScoreAdjust=-900` on `cloudflared.service` IS safe and
  recommended**: `cloudflared` is a tunnel proxy daemon and does not spawn interactive user login
  shells or user workloads. Using `-900` (rather than `-1000`) strongly shields the tunnel from OOM
  while still leaving the kernel a last-resort escape valve if the proxy itself ever leaked RAM.

### Reserve memory and CPU/IO for `system.slice`, `ssh.service`, and `cloudflared.service`

In cgroup v2, `MemoryMin` and `MemoryLow` only take effect when every ancestor slice also reserves
at least as much memory. Size `system.slice` to cover `ssh.service`, `cloudflared.service` (when
used), and base system services:

```ini
# /etc/systemd/system/system.slice.d/10-protect-core.conf
[Slice]
MemoryMin=384M
MemoryLow=640M
CPUWeight=200
IOWeight=200
```

```ini
# /etc/systemd/system/ssh.service.d/10-protect.conf
# (use sshd.service.d on RHEL/Fedora/Arch)
[Service]
OOMScoreAdjust=0
MemoryMin=64M
MemoryLow=128M
CPUWeight=500
IOWeight=500
```

```ini
# /etc/systemd/system/cloudflared.service.d/10-protect.conf
[Unit]
StartLimitIntervalSec=0

[Service]
OOMScoreAdjust=-900
MemoryMin=64M
MemoryLow=128M
CPUWeight=500
IOWeight=500
Restart=always
RestartSec=2s
```

Optional for `cloudflared`: if you want Go's garbage collector to stay bounded proactively under
memory pressure, you can also add `Environment=GOMEMLIMIT=256MiB` (or `512MiB`) under `[Service]`.

Cap interactive user workloads per UID via `user-.slice` (and optionally set a combined cap on
`user.slice` on multi-user hosts):

```ini
# /etc/systemd/system/user-.slice.d/10-workload-guard.conf
[Slice]
MemoryAccounting=yes
MemoryHigh=80%
MemoryMax=90%
MemorySwapMax=2G
TasksMax=4096
CPUWeight=50
IOWeight=50
```

Reload systemd after creating drop-ins (and restart `cloudflared.service` so its new
`OOMScoreAdjust=-900` takes effect):

```sh
sudo systemctl daemon-reload
sudo systemctl restart cloudflared.service  # if cloudflared is installed
```

### Ensure user cgroup v2 delegation (for `robotou server` `strict` mode)

Verify that `user@.service` delegates `cpu`, `memory`, and `pids`:

```ini
# /etc/systemd/system/user@.service.d/10-delegate.conf
[Service]
Delegate=cpu cpuset io memory pids
```

### Prevent swap thrashing before OOM

- Enable `systemd-oomd` (or `earlyoom` with `--prefer` for build/node/python/cargo and
  `--avoid '^(sshd|systemd|cloudflared)$'`) so stuck user slices are terminated on sustained
  memory pressure before the machine becomes unresponsive.
- Prefer bounded `zram` swap over huge disk swap, and keep a modest kernel emergency reserve in
  `/etc/sysctl.d/99-ssh-oom-reserve.conf` scaled to host RAM (roughly 1%–2% of RAM, capped around
  64–128 MiB on hosts with >= 4 GiB RAM; keep smaller on 1–2 GiB VMs):

```ini
# Example for hosts with >= 8 GiB RAM (128 MiB):
vm.min_free_kbytes = 131072
vm.vfs_cache_pressure = 100
```

## 3. Verification and safe OOM drill

### Check `sshd` listener, `cloudflared`, and your login session

```sh
# Listener PID should be -1000
sshd_pid=$(systemctl show -p MainPID --value ssh.service 2>/dev/null || systemctl show -p MainPID --value sshd.service)
echo "sshd listener ($sshd_pid): oom_score_adj=$(cat /proc/$sshd_pid/oom_score_adj)"

# If cloudflared.service is installed: should be in system.slice with oom_score_adj=-900
cf_pid=$(systemctl show -p MainPID --value cloudflared.service 2>/dev/null || echo 0)
if [ "${cf_pid:-0}" -gt 0 ]; then
  echo "cloudflared ($cf_pid): oom_score_adj=$(cat /proc/$cf_pid/oom_score_adj) cg=$(cat /proc/$cf_pid/cgroup)"
fi

# Your own login shell should be >= 0 (NOT -1000)
echo "current shell ($$): oom_score_adj=$(cat /proc/self/oom_score_adj)"

# Delegated user controllers should include memory and pids
cat /sys/fs/cgroup/user.slice/user-$(id -u).slice/user@$(id -u).service/cgroup.controllers
```

### Safe fail-closed OOM drill (no root required)

Verify that a runaway allocation inside a bounded transient scope is killed cleanly without
affecting SSH or your shell:

```sh
systemd-run --user --quiet --scope \
  -p MemoryAccounting=yes -p MemoryMax=64M -p MemorySwapMax=0 \
  -- python3 -c 'a = bytearray(256 * 1024 * 1024)'
echo "exit=$?"
```

The command should exit with `137` (`SIGKILL` from cgroup OOM) while your SSH session remains
completely responsive.

## 4. Anti-patterns to avoid

- **`OOMScoreAdjust=-1000` on `ssh.service`**: breaks OpenSSH's `oom_adjust_restore()` and shields
  user workloads from OOM.
- **`RLIMIT_AS` (`ulimit -v`) as a RAM cap**: limits virtual address space rather than RSS, which
  breaks Rust, Node/V8, JVM, Go, and WebKit/Chromium even when physical RAM usage is small.
- **`vm.overcommit_memory=2` on general dev hosts**: causes sudden `ENOMEM` on `fork()`/LSPs/tools
  that reserve sparse virtual memory.
