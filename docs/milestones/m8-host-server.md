# M8 — One server per host

Status: design, waiting for the user to read it (2026-12-06). Follows [M7.6](m7.6-server.md).

## Why

A remote workspace today talks to its host in five different ways, each its own `ssh` process:

| What | How now |
| --- | --- |
| Files, the tree, go to file | SFTP v3 over `ssh -s host sftp` |
| Search (agent `search_text`) | `git grep` / `grep` through `ssh host -- sh -c …` |
| Git, tasks, agent shell | `ssh host -- sh -c 'cd … && …'`, quoted for `sh` (or `cmd` on Windows) |
| Language servers, gdb | `ssh host -- <server>` with stdio |
| Terminals | `ssh -tt host -- … robotou server attach NAME` (or tmux) |
| Port forwards | `ssh -N -L …` per forward |
| What the host has | a `sh` probe script (a `cmd` one on Windows) |

That means every feature has its own quoting, its own failure modes and its own reconnect,
Windows hosts get no git or language servers (nothing there speaks `sh`), and the files tree
cannot notice changes made on the host.

M8 puts all of it on **one connection to the robotou server on the host**. The server already
runs there for terminals (M7.6); it learns files, search, processes and forwards.

## Decided with the user (2026-12-06)

| Question | Decision |
| --- | --- |
| What goes through the server | Everything: files, search, processes (git, tasks, agent shell, language servers, gdb), terminals, port forwards, host information |
| A host without the server | **Required.** robotou offers to install it (the M7.6-4 flow, asked twice); without it the host does not open as a workspace. SFTP, the `sh`/`cmd` probes and remote tmux go away |
| Local workspaces | Stay in-process, as now. Only local terminals use the local server, as today |

## Shape

```mermaid
flowchart LR
    subgraph client[robotou]
      F[files / search] --> C
      P[git · tasks · agent · LSP · gdb] --> C
      T[terminals] --> C
      W[port forwards] --> C
      C[host connection<br/>one per workspace]
    end
    C -->|"ssh -T host -- robotou server stdio"| S["server stdio<br/>(relay)"]
    subgraph host[SSH host]
      S -->|local socket| D[(daemon)]
      D --> FS[files, search, watch]
      D --> PR[processes]
      D --> TS[terminal sessions]
      D --> TCP[127.0.0.1 ports]
    end
```

- **`robotou server stdio`** (new): run by `ssh -T` (no PTY, so bytes pass untouched). It starts
  the daemon if needed, does the daemon's token handshake itself, then relays frames between its
  stdin/stdout and the daemon until either side ends. Over SSH the user is already the host's user;
  the client sends no token.
- **The daemon** gains the operations below. Terminal sessions keep surviving dropped connections
  as now. Everything else a connection started (processes, forwards, watches) ends when that
  connection ends; robotou starts them again after it reconnects, as it does for language servers
  and forwards today.
- **The client** is one `HostConnection` per remote workspace in `robotou-remote`: it owns the
  `ssh` process, the connection state (the M7.1 state machine, generations, keep-alive) and the
  channels. Files, git, LSP, DAP, the agent, terminals and forwards ask it instead of starting
  `ssh` themselves. Worker threads and channels, no async runtime (ADR 0001 still holds).
- `ssh` stays the only transport: `~/.ssh/config`, `known_hosts`, agent, ProxyJump as before.

## Protocol version 2

Frames stay as in M7.6 (length, kind, body, 1 MiB at most). Version 2 adds **channels**, so one
connection carries many streams:

| Kind | Body |
| --- | --- |
| `Hello` / `Welcome` | as v1; `version: 2`; `Welcome` also carries the host information (below) |
| `Request` / `Reply` | as v1, JSON with `id` |
| `Data` (new) | 4-byte channel id, then raw bytes: terminal output and input, process stdin/stdout/stderr (a 1-byte stream tag), forwarded TCP bytes, file contents |
| `Credit` (new) | channel id and a byte count: the reader may be sent that much more |
| `Close` (new) | channel id and how it ended (exit code, signal, error) |
| `Event` | JSON: file changes from watches, a session's end |

**Flow control.** Each channel has a window (256 KiB to start); a sender stops when it has used
its credit, and the reader grants more as it consumes. A big file read or a chatty language
server therefore cannot hold up a terminal's keystrokes. A `Data` body is at most 64 KiB, so
frames of different channels interleave.

### Operations

| Group | Operations | Replaces |
| --- | --- | --- |
| Host | `info` → OS, arch, home, shell, robotou version, which of `git`, `gdb`, language servers are on the PATH | the `sh` / `cmd` probes |
| Files | `stat`, `list` (one folder), `walk` (all files, `.gitignore` honoured on the host with the `ignore` crate, capped), `read` (into a channel), `write` (from a channel, to a temporary name, then renamed), `mkdir`, `rename`, `remove`, `realpath` | SFTP |
| Conflict-checked save | `write` with `base: { size, mtime, hash }`: the host compares and renames in one step, so the check and the write cannot be split by another writer | stat-then-upload |
| Search | `search { root, pattern, regex, case, globs, limit }`: the same engine as the local search, run on the host | `git grep` / `grep` over `sh` |
| Watch | `watch { root }` → `Event { changed: [paths] }` (debounced; `notify` crate) | nothing: the tree refreshes when the host changes |
| Processes | `spawn { argv, cwd, env, pty: none\|{rows, cols} }` → a channel with stdin, stdout, stderr; `signal`, `resize` | `ssh host -- sh -c …` |
| Terminals | `attach`, `list`, `kill`, as v1 but on a channel | `ssh -tt … server attach` |
| Forwards | `connect { port }` → a channel joined to `127.0.0.1:port` on the host | `ssh -N -L` |

Processes take an **argument vector, never a shell line**, so there is no quoting for `sh` or
`cmd` any more; a task that is a shell line is given to the host's shell explicitly
(`["sh", "-c", line]` or `["cmd", "/c", line]`, from `info`).

Paths are the host's own (POSIX, or `C:\…` on Windows). The client keeps confining what it asks
for to the workspace root, as today; the server runs as the user and does not add a sandbox.

## Versions and installing

- `info` reports the server's robotou version. A server that speaks another protocol version
  does not open the workspace: robotou says so and offers `remote server install`, which now also
  **upgrades** (same checks as M7.6-4: chosen asset, SHA-256 here and on the host, a second ask).
  An upgrade with running terminal sessions says how many will end, and asks again.
- A host with no server gets the same offer when it is first opened. Declining leaves the host
  listed but not opened.
- Hosts the release does not cover (not Linux x86_64/arm64 or Windows x86_64): the user builds
  robotou there and puts it on the PATH or in `~/.robotou/bin`; the message says so.
- A v1 daemon already running on a host (from M7.6) is replaced when it has no sessions; with
  sessions, robotou lists them and offers to end them (`server stop`) first.

## What stays the same

- Editing goes through the local cache (ADR 0001, revised): open fetches, save stores in the
  background, the offline queue and the conflict view work as in M7.2/M7.5.
- The language-server URI mapping, debugger mapping and terminal pane are unchanged; only how
  their bytes travel changes.
- Local workspaces, local terminals (server or tmux fallback) are untouched.

## Gains

- Windows hosts become full workspaces: git, tasks and language servers run there through
  `spawn`, with no `sh`.
- One `ssh` process per host instead of one per file session, git call, server and forward: fewer
  logins, one reconnect, one status.
- The files tree follows changes made on the host (builds, `git checkout` in a terminal).
- Search runs on the host with the same rules as the local one.
- No quoting layer to get wrong.

## Costs and risks

- Hosts where installing a binary in the home folder is not allowed can no longer be opened.
- The server grows from terminals to a file and process service: more code on the host side and
  a larger security surface (still no network port, still the user's own rights).
- One connection means one place for head-of-line problems; the credit windows are there for
  that, and need a test with a busy stream next to a terminal.

## Plan

| Step | Done when |
| --- | --- |
| M8-1 | this design, read by the user |
| M8-2 | protocol v2: channels, credit, `server stdio`, `info`; v1 daemon replaced as above; local terminals on v2. Tests over an in-process pipe on Linux and Windows CI |
| M8-3 | files, conflict-checked save, `walk`, `search`, `watch` over the server; the files tree, go to file, editor cache and agent file tools use them |
| M8-4 | processes: git, tasks, agent shell, language servers and gdb through `spawn`; git and language servers on Windows hosts |
| M8-5 | terminals and port forwards on the same connection; one connection state per host in the status bar |
| M8-6 | the server required: open offers install or upgrade; SFTP, the `sh`/`cmd` probes, remote tmux and the remote quoting code removed; docs and the sshd-container CI test on the new path |

Each step is its own PR and keeps remote workspaces working: until M8-6 a host without the server
still uses the M7 paths.

## Open points (proposals, not yet decided)

1. Processes end with their connection (proposed), rather than outliving it like terminals.
2. The client accepts a server of the **same protocol version** (proposed), not only the exact
   same robotou version; any mismatch offers the upgrade.
3. Watching is per workspace root and can be turned off in settings for very large trees.
