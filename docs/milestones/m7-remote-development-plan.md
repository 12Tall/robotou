# Robotou Remote Development — Implementation Plan

- **Repository:** https://github.com/12Tall/robotou
- **Proposed milestone:** M7 — Remote Development
- **Status:** Implemented. This is the specification as it was proposed, and its boxes are not kept up to date; what was built is in [m7-remote-development.md](m7-remote-development.md), then [M8](m8-host-server.md).
- **Target stack:** Existing Rust/Ratatui architecture, OpenSSH, SFTP, tmux
- **Primary reference:** [VS Code Remote SSH](https://code.visualstudio.com/docs/remote/ssh)
- **Strategy:** Lightweight first; optional native remote server later.

## 1. Product goal

Extend Robotou into a first-class remote development IDE, not merely an SSH terminal or host manager. Users run the TUI locally, connect to a remote Linux host, open a remote project, and edit, search, build, test, run, and inspect it as if it were local. The AI Agent must operate on the same remote workspace.

The system must tolerate intermittent network loss, VPN interruptions, high latency, and client IP changes. A broken transport must not automatically terminate persistent remote tasks or discard local edits.

### User journey

1. Start Robotou and select **Open Remote Workspace**.
2. Select a saved SSH host or import an existing SSH configuration.
3. Authenticate, verify the host identity, and browse remote directories.
4. Open a remote project; Files, Editor, Git, Terminal, Tasks, and Agent use that workspace.
5. Edit and save source files; build and run tests on the remote machine.
6. Lose connectivity while a persistent build is running; continue editing cached files locally.
7. Reconnect automatically, reattach the original terminal, reconcile task status, and safely synchronize edits.
8. Close and reopen Robotou; recover the workspace and surviving remote sessions.

### Non-goals for the initial MVP

- Reimplement SSH or the terminal emulator.
- Require a dedicated remote server, Docker, Node.js, or Python runtime.
- Implement a new Mosh/QUIC protocol, complete debugger, or container/WSL backend.
- Guarantee process survival after remote reboot, explicit termination, OOM, or server-side cleanup.
- Guarantee exact replay of arbitrary commands or complete terminal history after a disconnect.

## 2. Architecture

```mermaid
flowchart TD
    UI[Robotou local TUI] --> WS[Workspace Manager]
    UI --> ED[Editor / terminal renderer / Agent]
    ED --> API[Workspace Backend interfaces]
    WS --> API
    API --> LB[Local Backend]
    API --> RB[SSH Remote Backend]
    RB --> CM[Connection and recovery manager]
    RB --> FC[Local file cache and sync queue]
    CM --> SSH[SSH transport]
    SSH --> FS[Remote SFTP filesystem]
    SSH --> PTY[Remote tmux / PTY]
    SSH --> EX[Remote Git / commands / build tasks]
    SSH --> LS[Remote LSP / port forwarding]
    SSH -. optional later .-> RS[Robotou Server / RPC]
```

### 2.1 Workspace identity and isolation

Every workspace has a stable identity and explicit execution context:

- `WorkspaceId`, target type (`Local` or `Ssh`), `HostId`, root path, backend capabilities.
- Independent editor tabs, terminal sessions, Git state, Agent context, and cached documents.
- Request IDs and connection generations; late results must not affect another workspace or a newer connection.
- Cache namespaces based on host identity, workspace and remote path, not just filenames or IP addresses.

Avoid a global remote-mode boolean or a global mutable SSH connection. Never silently fall back to local execution when a remote backend is unavailable.

### 2.2 Backend interfaces

Define narrow interfaces in the existing shared/core layer; adapt exact names to the repository after the audit.

| Interface | Responsibilities |
|---|---|
| `FileSystemBackend` | List, read, stat, create, write, rename, remove |
| `ProcessBackend` | Execute commands, stream output, query/cancel processes |
| `TerminalBackend` | Create, attach, detach, resize, write, terminate |
| `SearchBackend` | Remote/local file and text search |
| `GitBackend` | Status, diff, log, stage, commit, fetch, pull, push |
| `TaskBackend` | Persistent task IDs, logs, exit status, recovery |
| `LspBackend` | Start, communicate with and recover language servers |
| `PortForwardBackend` | Establish, inspect and restore approved forwards |
| `DebugBackend` | Future remote debug adapter integration |

Implement `LocalBackend` first and migrate features incrementally to prevent regressions. All network and filesystem requests that may block must run outside the TUI event loop. Use the project's existing worker/event architecture where practical; introduce an async runtime only if justified.

### 2.3 Two remote modes

| Capability | Lightweight mode (MVP) | Full remote mode (later) |
|---|---|---|
| Transport | System OpenSSH, structured SFTP, SSH exec | SSH + versioned RPC |
| Terminal persistence | tmux, if available | tmux or persistent remote supervisor |
| Files / Git / build / Agent | Remote backend | Remote backend with RPC services |
| LSP | Optional remote stdio process | Managed remote LSP |
| File watching | On-demand refresh / bounded polling | Remote event notifications |
| Task recovery | tmux plus task metadata and logs | Persistent task service |
| Dedicated server | Not required | Optional Rust binary |

Use a capability probe after authentication. OpenWrt/Dropbear may not provide SFTP or tmux by default. Report missing features, offer user-approved setup where appropriate, and degrade gracefully. Do not claim support for untested CPU architectures.

### 2.4 Proposed module boundaries

```text
robotou/
├── Cargo.toml
├── crates/
│   ├── robotou-core/          # Workspace identity and backend contracts
│   ├── robotou-remote/        # Proposed new crate
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── config.rs
│   │       ├── host.rs
│   │       ├── transport.rs
│   │       ├── connection.rs
│   │       ├── reconnect.rs
│   │       ├── capabilities.rs
│   │       ├── filesystem.rs
│   │       ├── sftp.rs
│   │       ├── session.rs
│   │       ├── tmux.rs
│   │       ├── process.rs
│   │       ├── task.rs
│   │       ├── cache.rs
│   │       ├── sync.rs
│   │       ├── monitor.rs
│   │       └── events.rs
│   ├── robotou-protocol/      # Optional, future
│   └── robotou-server/        # Optional, future
└── docs/
    ├── architecture/
    ├── milestones/m7-remote-development.md
    └── remote-development.md
```

Existing editor, terminal, Git, Agent, and UI crates are intentionally omitted from this sketch; reuse them. Confirm actual crate names, dependency directions, and extension points before creating new files. Core contracts must not depend on remote implementation crates.

## 3. TUI and interaction design

Preserve Robotou's existing workspace navigation, dock/pane layout, command system, shortcuts, and themes. Remote development is a workspace context, not a separate disconnected SSH utility.

```text
┌─ robotou ── [Local: robotou] ── [SSH: debian-dev / project] ── [+] ─────┐
│ FILES [REMOTE]    │ EDITOR  main.rs [SSH]            │ AI AGENT       │
│ ▾ project         │  1  use std::net::TcpListener;   │ Host: debian   │
│   ▾ src           │  2                              │ ✓ Read files   │
│     main.rs       │  3  fn main() {                 │ ✓ Edit code    │
│     network.rs    │  4      // ...                  │ › Run tests    │
│   Cargo.toml      │  5  }                           │                │
│   README.md       │                                 │ > Ask Agent... │
├─ GIT [REMOTE] ────┼─ Terminal | Build | Problems | Ports | Debug ──────┤
│ branch: main      │ deb@debian-dev:~/project$ cargo test              │
│ M src/main.rs     │ Compiling project...                             │
│ A src/network.rs  │ Session: robotou-a1b2                            │
├───────────────────┴──────────────────────────────────────────────────┤
│ SSH: Connected │ RTT: 92ms │ tmux: Attached │ LSP: Ready │ Sync: OK    │
└──────────────────────────────────────────────────────────────────────┘
```

*Illustrative design; all displayed values are examples.*

### Required screens and panels

| Screen / panel | Key interactions |
|---|---|
| New workspace | Local folder, SSH host, saved/recent projects |
| SSH host manager | Add, edit, import config, test, connect, disconnect |
| Remote directory picker | Browse, select, create directory, optional clone |
| Files / Editor | Remote badges, cached files, dirty and conflict indicators |
| Terminal / Sessions | New, attach, detach, close tab, explicitly terminate |
| Build / Tasks | Start, logs, status, exit code, cancel |
| Connection dock | Transport state, retry countdown, capabilities, last error |
| Sync queue | Pending writes, retry, compare, merge, resolve later |
| Ports | Local forwarding, port conflict, reconnect status |
| Agent | Explicit host and root, tool approval, logs, execution status |

Support mouse and keyboard navigation, configurable shortcuts, Unicode/CJK display widths, and compact layout at 80×24. Preserve current shortcuts rather than inventing conflicting bindings. Remote status must remain visible regardless of which pane is focused.

### Suggested commands

Integrate with the existing command registry and naming conventions:

```text
/remote open
/ssh hosts
/ssh connect <host>
/ssh disconnect
/ssh reconnect
/ssh status
/ssh logs
/session list
/session attach <id>
/session detach
/session new
/session kill <id>
/sync status
/ports list
```

Confirm destructive operations. Closing a tab, detaching a session, disconnecting SSH, and terminating a remote task must be separate actions.

## 4. Reliability design

### 4.1 Transport state machine

```mermaid
stateDiagram-v2
    [*] --> Disconnected
    Disconnected --> Connecting
    Connecting --> Connected: authenticated
    Connecting --> AuthRequired: user action required
    Connecting --> Failed: non-retryable error
    Connecting --> Reconnecting: transient error
    Connected --> Degraded: poor network
    Degraded --> Connected: recovered
    Connected --> Reconnecting: transport lost
    Degraded --> Reconnecting: transport lost
    Reconnecting --> Reconnecting: transient failure / backoff
    Reconnecting --> AuthRequired: authentication failure
    Reconnecting --> Failed: non-retryable error
    Reconnecting --> Restoring: new transport authenticated
    Restoring --> Connected: capability and service checks complete
    Restoring --> Reconnecting: transport lost again
    AuthRequired --> Connecting: user authorizes
    Failed --> Connecting: user retries
    Connected --> Disconnected: user disconnects
    Reconnecting --> Disconnected: user cancels
    Restoring --> Disconnected: user cancels
```

Transport, terminal, task, LSP, forwarding, and file synchronization states must be independent. Connected does not imply all services recovered; show per-service failures. Use a monotonic connection generation, cancellation tokens, and at most one reconnect worker per logical connection. Retry transient errors with capped exponential backoff and jitter; stop automatic retries on host key/security failures or when interactive authentication is required.

### 4.2 Persistent terminal sessions

- Reuse existing PTY and terminal rendering; first backend can launch system OpenSSH in a local PTY and attach to remote tmux.
- On explicit session creation, use a stable validated Robotou session ID and remote working directory.
- On reconnection, check that the specific remote session exists before attaching. Never silently create a replacement during recovery.
- Preserve the last rendered screen and bounded scrollback locally; synchronize dimensions and redraw from the remote terminal upon attach. Historical output beyond retained scrollback is not guaranteed.
- Freeze remote input during loss of transport; never automatically replay unacknowledged keystrokes or commands.
- Closing the client normally detaches; remote process lifetime remains subject to tmux, OS, and host policy.
- Report missing tmux sessions as `SessionLost`, not a successful restoration.

### 4.3 Persistent tasks and recovery

Use a detached task runner or dedicated tmux session with a remote task record, unique task ID, output log, and durable completion/exit-code record. A bare SSH exec channel is insufficient for persistence.

On recovery, reconcile task IDs and exit records; a PID alone is not authoritative because PIDs can be reused. Never automatically resubmit a task with an uncertain outcome. Log progress only when obtained from real output.

### 4.4 Recovery order

1. Authenticate and verify a new SSH transport.
2. Probe capabilities and confirm remote host/workspace identity.
3. Reestablish filesystem access.
4. Reattach surviving terminal sessions and query persistent tasks.
5. Refresh Git and restart lost LSP connections; recreate authorized forwards.
6. Reconcile pending file writes against remote versions.
7. Resume safe Agent operations; request confirmation when side effects remain uncertain.

Keep the editor usable while disconnected. Display `Unknown` for remote state that cannot be verified. Restoration may be partial; expose specific failures and retry controls.

### 4.5 Offline editing and safe synchronization

Store cached document content, a base revision/content hash, and pending edits in a durable per-workspace local journal. Protect cached source with restricted permissions and retention controls. Preserve unsaved buffers after a client crash.

When connectivity returns, fetch current remote revisions and compare base, local and remote versions. If remote content changed, retain both versions and offer three-way merge, save-as-copy, or explicit resolution. Write via a temporary file and supported atomic rename; preserve permissions and handle symlinks deliberately. Standard SFTP does not provide a general atomic compare-and-swap against unrelated concurrent writers: document the remaining race and offer stronger server-side coordination later.

## 5. Configuration proposal

Adapt keys to the actual config schema. Validate ranges and preserve older configuration/session formats.

```toml
[remote.defaults]
transport = "openssh"
mode = "lightweight"
connect_timeout_seconds = 10
keepalive_interval_seconds = 15
keepalive_count_max = 3
auto_reconnect = true
reconnect_initial_delay_seconds = 1
reconnect_max_delay_seconds = 30
reconnect_multiplier = 2.0
reconnect_jitter = true
reconnect_max_attempts = 0 # unlimited until cancelled

[remote.sessions]
backend = "tmux"
persistent = true
restore_on_startup = true
preserve_on_exit = true
history_limit = 10000

[remote.cache]
enabled = true
offline_editing = true
max_cache_mb = 256
detect_conflicts = true

[remote.network]
monitor_enabled = true
poll_interval_seconds = 5
degraded_rtt_ms = 250
reduced_polling_on_degraded = true

[remote.server]
auto_install = false
auto_update = false

[[remote.hosts]]
id = "debian-dev"
name = "Debian Development Server"
address = "10.200.202.1" # example
port = 22
username = "deb"
root = "/home/deb/project"
authentication = "ssh-agent"
mode = "lightweight"
```

Do not treat KeepAlive as a guarantee of TCP session survival. For OpenSSH, the suggested 15-second interval and three missed replies give an approximate 45-second failure-detection window for an unresponsive server. Shorter outages may recover without reconnecting.

## 6. Implementation roadmap and acceptance gates

### Phase 0 — Repository audit and architecture decision (P0)

- [ ] Read README, Cargo workspace manifests, usage, roadmap, architecture docs and relevant source code.
- [ ] Identify filesystem, process, PTY, LSP, Git and Agent call sites; inspect workspace identity, pane events and session serialization.
- [ ] Establish baseline build, lint and test results; record pre-existing failures.
- [ ] Evaluate the actual SSH/SFTP implementation options (system OpenSSH plus a structured SFTP client, or a compatible Rust SSH library). Verify SSH config, host key and authentication behavior; do not parse human-readable SFTP output as the primary filesystem API.
- [ ] Write an architecture decision record and migration plan, including cross-platform support and dependency direction.

**Gate:** Baseline recorded; interfaces and first vertical slice agreed with actual repository structure.

### M7.1 — Workspace foundation and SSH (P0)

- [ ] Introduce workspace identity, capabilities and LocalBackend adapters without changing existing behavior.
- [ ] Migrate filesystem and process access incrementally; add request routing and workspace isolation tests.
- [ ] Implement host profiles, SSH configuration import, SSH Agent/key/password authentication, ProxyJump and host identity verification.
- [ ] Implement connection timeout, cancellation, KeepAlive, reconnect state machine and connection events.
- [ ] Add remote workspace creation, host selector, root directory selection and global connection status.

**Gate:** Local development passes regression tests; a real SSH host can authenticate and disconnect; wrong-host and stale-event tests pass.

### M7.2 — Remote filesystem and editing (P0)

- [ ] Implement structured remote directory listing, read, stat, write, create, rename and delete.
- [ ] Support remote POSIX path semantics independent of client OS; handle symbolic links, permissions, encoding and large files.
- [ ] Reuse existing file explorer and editor; implement on-demand loading and remote search.
- [ ] Add basic local cache, unsaved-buffer journal and conflict-aware online save.
- [ ] Keep open files visible and edits intact during network outages.

**Gate:** Open a real remote project without downloading the full repository, edit and save a file, and verify the change on the server. No data loss on failed saves.

### M7.3 — Persistent terminal and weak-network recovery (P0)

- [ ] Add remote terminal backend using existing PTY/rendering components.
- [ ] Add stable tmux session IDs, create/attach/detach/terminate actions and persisted session metadata.
- [ ] Integrate connection generations, automatic reattachment, terminal resize, offline input suspension and explicit session-lost state.
- [ ] Implement connection dock, network events, retry countdown, cancellation and recovery logs.
- [ ] Test short/long interruptions, VPN changes and reopening the IDE.

**Gate:** A real persistent remote command continues during disconnect, and the original session is reattached after recovery. No duplicate commands or reconnect workers.

### M7.4 — Remote Git, tasks and AI Agent (P0)

- [ ] Route Git status, diff, log, stage, commit, branch, fetch, pull and push to the remote repo.
- [ ] Implement build/run/test/custom tasks with remote IDs, logs and exit records.
- [ ] Route Agent file, search, edit, Git and execution tools through explicit workspace context.
- [ ] Preserve Agent approvals and persist task/conversation state; handle ambiguous tool results safely.
- [ ] Add a complete remote development integration test and user guide.

**Gate (MVP release):** Connect → open project → edit → save → Git diff → build/test → Agent edit/test → disconnect/reconnect. All operations are verified on the selected remote host and local workflows still pass.

### M7.5 — Enhanced remote development (P1)

- [ ] Implement durable offline edit queue, revision reconciliation and conflict-resolution UI.
- [ ] Add resumable file transfer with source/destination validation and integrity checks.
- [ ] Start supported language servers on the remote host through SSH stdio; map URIs and reinitialize after disconnect.
- [ ] Add local port forwarding with loopback defaults, conflict detection and automatic restoration of approved rules.
- [ ] Add remote search and network monitoring improvements; reduce background requests on weak links.

**Gate:** Offline modifications survive client restart, conflicts are exposed instead of silently overwritten, remote LSP and forwards recover where supported.

### M7.6 — Optional Robotou Server (P2)

- [ ] Design versioned RPC with request IDs, framing, size limits, cancellation, timeout, backpressure and structured errors.
- [ ] Build a minimal Rust server; deploy only with user approval and without root by default.
- [ ] Detect OS/architecture/libc; verify binary integrity against trusted release metadata; negotiate protocol version.
- [ ] Expose filesystem, file watching, search, tasks, processes, terminals and LSP services.
- [ ] Keep persistent remote workers independent of SSH stdio bridge lifetime; provide explicit cleanup and uninstall.
- [ ] Add idempotency records for operations designed to support retry.

**Gate:** Verified deployment and real RPC operations on supported Linux targets; persistent services survive transport loss; lightweight mode still works independently.

### M7.7 — Advanced development and final QA (P2)

- [ ] Integrate remote DAP/GDB/LLDB for supported targets.
- [ ] Implement breakpoints, stack, variables, stepping and remote source mapping.
- [ ] Investigate optional Mosh terminal transport separately from SSH file/forwarding channels.
- [ ] Assess container/WSL backends and additional remote architectures; do not expand until core behavior is stable.
- [ ] Perform performance, security, cross-platform and long-duration regression testing.

**Gate:** Supported debug workflows verified, known limitations documented, no regressions in local or lightweight remote development.

## 7. Indicative schedule

Planning estimate only, assuming sufficient engineering capacity; re-estimate after Phase 0. No dates are committed.

| Milestone | Target weeks | Release scope |
|---|---|---|
| Phase 0 | 1 | Audit and baseline |
| M7.1 | 1–3 | Workspace + SSH foundation |
| M7.2 | 3–4 | Remote editing |
| M7.3 | 4–5 | Persistent terminal and reconnect |
| M7.4 | 5–7 | Remote Git, tasks and Agent; MVP |
| M7.5 | 8–10 | Offline sync, LSP, ports |
| M7.6 | 11–14 | Optional native server |
| M7.7 | 14–16 | Debugger, hardening and release QA |

Treat milestone acceptance gates, not calendar dates, as the release criteria. Advanced work may extend beyond M7 if the audit reveals architectural constraints.

## 8. Security and performance requirements

- Preserve known_hosts verification; never use `StrictHostKeyChecking=no` as a workaround. Stop on unexpected host key changes.
- Never store passwords, private-key passphrases or model tokens in plaintext or logs. Prefer SSH Agent or OS credential storage; disable agent forwarding by default.
- Use structured argument handling and safe remote command quoting. Remote shell execution is not equivalent to local argv execution.
- Keep Agent tool permissions and approval checks bound to host/workspace identity; disclose remote source sent to external LLMs and respect exclusion policies.
- Bind port forwarding to loopback unless the user explicitly approves broader exposure.
- Bound caches, logs, output buffers and worker queues; do not evict unsynchronized user edits. Use cancellation and backpressure.
- Batch file metadata requests and avoid recursive indexing or frequent polling over weak links. Prioritize interactive terminal traffic.
- Report unavailable network metrics as N/A. Distinguish ICMP RTT/loss from SSH/application response latency.
- Target a responsive TUI even at 500 ms RTT or 20% packet loss. Instrument UI input/render latency; provisional p95 target below 100 ms on a declared reference client, excluding actual remote response time.
- Prioritize verified Linux x86_64 initially; test low-memory i686 Debian and ARM/musl OpenWrt as lightweight targets when available. Full server support is a separate compatibility matrix.

## 9. Test plan

| Area | Required test cases | Expected result |
|---|---|---|
| Local regression | Existing editor, terminal, Git, Agent, workspace persistence | No regressions |
| Authentication | SSH key, Agent, password, jump host, wrong credentials, changed host key | Secure success or explicit failure |
| Network | 100/250/500 ms RTT; 1/5/10/20% loss | Responsive UI, bounded retry/polling |
| Outage | 5/30/60/300 seconds; VPN interruption; IP change | Automatic recovery when possible |
| Session persistence | Compile in tmux, disconnect, reopen IDE, reattach | Same remote session; task survives ordinary transport loss |
| Host reboot | Restart server during task | Session/task loss or unknown outcome accurately reported |
| Task ambiguity | Drop connection around submission/completion | No blind resubmission; reconcile task record |
| Files | Offline edit, crash/restart, conflict, interrupted save, large file | No lost edits; explicit conflict/error |
| Workspace isolation | Two remote hosts + local, switch while request in flight | No wrong-host writes or execution |
| Agent | Remote read/edit/build/test, interrupted write, approval | Correct target and safe recovery |
| LSP/ports | Restart remote LSP; occupied local port; reconnect | Independent status and controlled recovery |
| UI | 80×24 through 200×60, resize, CJK, keyboard, mouse | Readable layout and usable controls |
| Long-run | Repeated reconnect cycles; high output | No unbounded queues, worker leaks or stale events |

Use an isolated SSH test host, VM/container or network namespace for integration tests and network fault simulation (e.g. `tc netem`). Do not disrupt the developer's active network or production systems. Unit tests must run without real credentials or external hosts; integration tests should be opt-in when required.

### Build and quality checks

Verify the repository's actual supported commands and CI matrix first. Typical Rust checks:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

If feature combinations are mutually exclusive, use the repository's supported matrix instead. Record actual results, environment, failures and skipped tests. Never claim a test passed if it was not run.

## 10. Risks and mitigations

| Risk | Mitigation |
|---|---|
| Local regression from broad backend refactor | Migrate feature by feature; retain baseline tests |
| SSH client/SFTP integration mismatch | Prototype transport and authentication early; record ADR |
| Missing remote dependencies | Capability detection; optional setup; clear degraded mode |
| Lost or duplicated remote commands | Stable IDs, explicit unknown state, no blind replay |
| File conflict or concurrent overwrite | Base hash, three-way merge, safe writes; document SFTP race |
| Multiple reconnect workers or stale events | Single-owner manager, cancellation, connection generations |
| Remote resource pressure | Lightweight mode, bounded caches, opt-in LSP/indexing |
| Scope creep from server/debugging | Freeze MVP at M7.4; enforce acceptance gates |

## 11. Definition of done

For every milestone:

- [ ] Real implementation; no mock data presented as production functionality.
- [ ] Existing local functionality remains operational.
- [ ] Errors, cancellation, timeouts and resource lifecycle are handled.
- [ ] Automated tests and applicable real integration tests are executed.
- [ ] Configuration, migration and user documentation are updated.
- [ ] Security review, limitations and outstanding issues are recorded.
- [ ] Changes are small, reviewable and traceable to milestone tasks.

## 12. Instructions for the coding agent

Use this Markdown file as the master implementation specification. Begin with **Phase 0 and M7.1 only**. Inspect the actual repository, record the baseline, write the architecture decision record, and implement the smallest working vertical slice. Do not start the optional remote server or replace the existing TUI framework prematurely.

Maintain a milestone tracking document under `docs/milestones/` (choose a non-conflicting filename after inspecting the repository). After each milestone report:

1. Completed and outstanding checklist items.
2. Modified and newly created files.
3. Architectural and configuration decisions, including deviations from this plan.
4. Exact build, lint, unit and integration test results.
5. Security, compatibility, performance and known limitations.
6. Blockers and the next smallest implementation step.

Do not claim completion based on interface mockups alone. Do not silently broaden scope or overwrite user changes. Prioritize correct workspace routing, real remote editing, persistent sessions, and safe recovery over advanced features.

## 13. Product vision

**Develop anywhere. Keep your sessions alive. Never lose your work.**

Robotou should combine VS Code-style remote workspaces, tmux-style persistence, Mosh-inspired resilience, terminal-native interaction, and workspace-aware AI coding.

---

**Planning note:** This is a proposed English implementation plan derived from the prior design discussion. The milestone IDs, module names, configuration keys and schedule are proposals. No repository modifications, builds or integration tests have been performed as part of creating this document; verify the current repository in Phase 0.
