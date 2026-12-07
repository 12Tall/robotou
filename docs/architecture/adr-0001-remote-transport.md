# ADR 0001: Remote workspaces over system OpenSSH

- **Status:** Accepted 2026-11-30 (Phase 0 of [M7](../milestones/m7-remote-development.md)).
- **Date:** 2026-11-30
- **Spec:** [M7 Remote Development plan](../milestones/m7-remote-development-plan.md)

## Context

Findings from the Phase 0 audit of `main` at `80c1fc4`:

1. **No workspace root or target exists.** `robotou_core::Workspace` holds tabs, layout and dock
   sizes only. Each subsystem works out the project root on its own: the files pane, git, terminal
   and agent fall back to `std::env::current_dir()`, and `App::files_root` reads the files pane's
   saved state. Paths are local `PathBuf`s everywhere.
2. **Local I/O is concentrated in a few places.** Outside tests:
   - files tree: `robotou-files/src/tree.rs` (`read_dir`, `ignore::WalkBuilder`);
   - editor buffers: `robotou-editor/src/buffer.rs` (`metadata`, `read`, `write`);
   - git: every command goes through one builder in `robotou-git/src/repo.rs` (`Command::new("git")` + `current_dir`);
   - terminal: one `portable_pty::CommandBuilder` in `robotou-term/src/session.rs`;
   - LSP: one `Command::new` in `robotou-lsp/src/client.rs`, stdio framed;
   - agent tools: `robotou/src/agent_tools.rs` (file read/write/search, git, shell via `Command::new(shell)`).
3. **Some I/O runs on the UI thread.** Editor open/save (`robotou-editor/src/lib.rs`, `Buffer::open`,
   `buf.save()` from key handlers) and the files tree listing are synchronous. Git, LSP, agent,
   browser and terminal already use worker threads with channels and polling; there is no async
   runtime, and the roadmap records that as a deliberate choice.
4. **Platforms.** Release builds target Linux, Windows and macOS; CI tests Linux and Windows and runs
   PTY acceptance on all three.
5. **Baseline.** `cargo fmt --all --check` and `cargo clippy --workspace --all-targets --all-features
   -- -D warnings` pass; `cargo test --workspace --all-features` passes 706 tests, 0 failures, 3
   ignored (the opt-in acceptance tests), on Linux x86_64, rustc 1.100.0.

## Options considered

| Option | Config/known_hosts/agent/ProxyJump | Runtime | Platforms | Notes |
| --- | --- | --- | --- | --- |
| **A. System OpenSSH processes + in-house SFTP v3 client over `ssh -s … sftp` stdio** | All honoured by `ssh` itself | Worker threads, like LSP | Linux, macOS, Windows 10+ (built-in OpenSSH) | Small, well-specified protocol; reuses robotou-lsp's process/framing pattern |
| B. `russh` (pure Rust SSH) | Re-implement config parsing, known_hosts, agent, ProxyJump | Requires tokio | All | Most control, most security-sensitive code to own |
| C. `ssh2` (libssh2 bindings) | No ssh_config or ProxyJump; known_hosts by hand | Blocking | All, C library (OpenSSL on some targets) | Behaviour differs from the user's `ssh` |
| D. `openssh` / `openssh-sftp-client` crates | Honoured (wrap `ssh`) | Requires tokio | Unix only (ControlMaster) | Rules out Windows clients |

## Decision

**Option A.** robotou starts the user's own `ssh` and never re-implements SSH:

- **Identity and trust** come from `ssh`: `~/.ssh/config`, `known_hosts`, ssh-agent, keys, ProxyJump.
  robotou never passes `StrictHostKeyChecking=no`; a changed or unknown host key stops the connection
  and is shown to the user.
- **Probe / exec:** `ssh -o BatchMode=yes <host> -- <command>` with a fixed, quoted command line for
  capability probes (uname, tmux, git, sftp-server) and remote git/tasks. Remote commands are built
  with POSIX shell quoting in one module; arguments are never interpolated unquoted.
- **Files:** a synchronous SFTP v3 client (open/read/write/stat/readdir/rename/remove/realpath) speaking
  over the stdin/stdout of `ssh -s <host> sftp`, on a worker thread. Human-readable `sftp` output is
  never parsed.
- **Terminal:** the existing PTY renderer runs `ssh -tt <host> -- tmux new-session -A -s robotou-<id>`
  (or a plain shell when tmux is missing), so M7.3 needs no new terminal code for the first slice.
- **LSP (M7.5):** the existing stdio client spawns `ssh <host> -- <server>`; URIs are mapped between
  remote POSIX paths and editor paths.
- **Threads, not async:** connection, SFTP and exec work run on workers that report through channels,
  matching git/LSP/agent. No tokio unless a later measured need justifies it.

### Workspace identity (M7.1)

Add to `robotou-core`, with no dependency on remote code:

- `WorkspaceTarget::{Local { root: PathBuf }, Ssh { host: HostId, root: String /* POSIX */ }}`
  stored on `Workspace` and in sessions (older sessions load as `Local` at the current directory, so
  the format stays compatible).
- A narrow `FileSystemBackend`-style contract (list, stat, read, write, rename, remove) with a
  `LocalBackend` that wraps today's code, introduced feature by feature. The files tree and
  go-to-file listings move behind it **and** off the UI thread before any remote backend is used.
- **The editor keeps local paths and synchronous file I/O** (revised 2026-11-30, see below).
  Remote files are edited through a local cache: the remote layer fetches a file into the cache before
  it is opened, and uploads saved cache files in the background after checking that the remote copy
  has not changed since it was fetched (plan §4.5, M7.2). Navigation, agent writes and editing work
  unchanged, and editing keeps working while the connection is down.
- A new `robotou-remote` crate (depends on `robotou-core` only) owns host profiles, the `ssh`
  process wrapper, the connection state machine with generations, capability probes and the SFTP client.

## Consequences

- Behaviour matches what users already get from `ssh` on the command line, including Tailscale/VPN
  hosts and jump hosts, and robotou holds no credentials.
- **Requires an `ssh` binary on PATH** (Windows 10+ has OpenSSH; robotou reports it when missing).
- **Authentication must be non-interactive for background channels** (ssh-agent or unencrypted /
  agent-loaded keys). Password and passphrase prompts need a PTY-driven login step; M7.1 offers that
  only for the interactive terminal and reports `AuthRequired` elsewhere.
  *Revised 2026-12-07:* passwords are asked for in a popup and given to `ssh` through
  `SSH_ASKPASS`, with robotou as the helper (`robotou-remote/src/askpass.rs`), so every channel can
  use them, on Windows too. They are held in memory only. Passphrases of keys are
  asked for and held the same way. A one-time code is given to the run of `ssh` that waits for it and
  not held; only runs the user is waiting for may ask for one (`askpass::may_ask`).
  Connecting to a host with robotou's server is one run of `ssh` (`robotou-remote/src/login.rs`):
  the probe prints its report and then becomes `server stdio` on the same standard input and
  output, so a host that takes each code once is asked once. Windows hosts, whose `cmd` cannot hand
  its input and output over so, and later reconnects, still log in again.
  The same helper answers for a new host's key, with the fingerprint the user was shown and trusted.
- **Multiplexing differs by platform.** On Linux/macOS robotou can use an `ssh` ControlMaster socket it
  owns, so the SFTP, exec and terminal channels share one authenticated connection. Windows OpenSSH
  does not support ControlMaster, so each channel is its own `ssh` process and authenticates separately.
- **Remote commands do not see the user's login PATH.** On the first real host, non-interactive
  `ssh host cmd` had `PATH=/usr/local/bin:/usr/bin:/bin:/usr/games` while cargo/rustc/rust-analyzer
  lived in `~/.cargo/bin`. Probes report tool locations explicitly, and tasks/LSP run through the
  user's login shell (`$SHELL -lc '…'`) or a configured per-host PATH, never assuming the local PATH.
- We own an SFTP v3 client (~1–2k lines with tests). It is tested against the disposable sshd
  container in CI; the user's host is only for approved gate runs.
- Standard SFTP offers no compare-and-swap; save conflicts are detected by stat/hash before rename,
  and the remaining race is documented (M7.2).

## Agreed scope

Agreed by the user on 2026-11-30:

1. Option A, including the in-house SFTP client and no async runtime.
2. `WorkspaceTarget` on `Workspace`, plus the backend contract, in `robotou-core`.
3. The first M7.1 vertical slice: *host profile → connect/probe (BatchMode) → status bar shows
   connection and capabilities → disconnect*, with LocalBackend migration of the files tree and
   go-to-file (off the UI thread) as its prerequisite.

### Revision 2026-11-30: editor I/O stays local

Point 3 first also moved editor open/save behind the backend and off the UI thread. The caller audit
showed why that was a poor fit:
- the app uses a file right after asking the editor to open it (focus, LSP jumps);
- the agent's write tool expects a synchronous result;
- the editor opens absolute paths outside the workspace root, which `RelPath` cannot express.

The user agreed to the local-cache design above instead.
