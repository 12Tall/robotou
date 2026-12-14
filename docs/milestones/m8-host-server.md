# M8 — One server per host

Status: built (2026-12-06): every step of the plan below is merged (#155–#170). Design accepted by the user the same day, with kept jobs and session management. Follows [M7.6](m7.6-server.md).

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
| Local workspaces | Stay in-process, as now. Only local terminals use the local server, as today. (Replaced on 2026-12-07 by [M10](m10-local-server.md)) |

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
  as now, and so do **kept jobs** (tasks, the agent's commands, git; see [Kept jobs](#kept-jobs)).
  What only makes sense with robotou attached (language servers, gdb, forwards, watches) ends with
  the connection; robotou starts it again after it reconnects, as it does today.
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
| `Data` (new, 8) | 4-byte channel id, then raw bytes: terminal output and input; later process stdin/stdout/stderr (a 1-byte stream tag), forwarded TCP bytes, file contents |
| `Credit` (new, 9) | channel id and a 4-byte count: the reader takes that much more |
| `Close` (new, 10) | channel id, then JSON `{ code?, error? }`: how it ended |
| `Event` | JSON: file changes from watches (M8-3); a terminal's end is now its channel's `Close` |

As built in M8-3: the file operations are `fs_list`, `fs_walk`, `fs_stat`, `fs_read`,
`fs_write`, `fs_mkdir`, `fs_rename` and `fs_search` (paths are the host's own, `C:/p` on Windows).
`fs_read` opens a channel that carries the file, its reply giving `size` and `mtime`; `fs_write`
opens one the client sends the file on and closes, and the server's `Close` carries the result
(`result`: the new version, or `{ "conflict": why }`). Listings, walks and searches run on a thread
each, so a slow one holds up nothing else. A save sent again after its answer was lost finds its
own bytes there and is not a conflict. robotou opens a host's files through the server when its
probe found one that answers `server stdio`, and over SFTP otherwise.

As built in M8-2: the server opens every channel and names it in its reply (`{ "channel": N }`),
and the client registers a channel when it reads that reply, so the data right behind it has
somewhere to go. `Input`/`Output` of version 1 are gone; `resize` names its channel; `bye` ends a
connection (a client's reading thread would otherwise keep it open). A terminal whose client
takes nothing back for 30 seconds is closed with `too far behind`.

Deadline-aware unary client requests use a separate optional lane. It is lazy (one sender worker
and one deadline worker per shared connection), admits only explicitly classified non-opening
operations, and is bounded to 32 queued jobs, 64 live tickets, and 64 KiB per multipart reply.
Expiry removes the waiter and partial body without closing the connection; late replies cannot
open channels. Existing requests, including every operation that opens a channel, retain their
unbounded wait and register-channels-before-delivery ordering. A deadline bounds delivery and
memory, not a generic `Write` already blocked in the kernel; such transport backpressure may still
delay ordinary traffic until the write returns.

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
| Processes | `spawn { argv, cwd, env, pty: none\|{rows, cols}, keep, workspace, name }` → a channel with stdin, stdout, stderr; `signal`, `resize` | `ssh host -- sh -c …` |
| Jobs | `jobs.list { workspace? }`, `jobs.attach { id, from }`, `jobs.rename`, `jobs.forget`, `jobs.stats` | nothing |
| Terminals | `attach`, `list`, `kill`, as v1 but on a channel | `ssh -tt … server attach` |
| Forwards | `connect { port }` → a channel joined to `127.0.0.1:port` on the host | `ssh -N -L` |

Processes take an **argument vector, never a shell line**, so there is no quoting for `sh` or
`cmd` any more; a task that is a shell line is given to the host's shell explicitly
(`["sh", "-c", line]` or `["cmd", "/c", line]`, from `info`).

Paths are the host's own (POSIX, or `C:\…` on Windows). The client keeps confining what it asks
for to the workspace root, as today; the server runs as the user and does not add a sandbox.

## Kept jobs

Decided with the user (2026-12-06): work started on the host keeps running when the connection
breaks, as terminals already do.

**What keeps running.** Each `spawn` says `keep`. Kept: tasks (build, test, run), the agent's
shell commands, git. Ended with the connection: language servers, gdb, forwards and watches,
whose state belongs to the attached robotou; they are started again after a reconnect.

**Who owns a job: a small keeper per job.** `spawn` with `keep` makes the daemon start
`robotou server keep <id>`, which starts the program, writes its output and its end, and lives
until the program ends. The daemon only keeps the list and serves clients. So a job survives the
connection, robotou quitting **and the server being restarted or upgraded**. (Terminals can move
to keepers later, with the same gain.)

- Unix: the keeper calls `setsid`, so SSH hanging up does not reach the job; it runs the program
  in its own process group, so ending the job ends its children. Windows: a job object (not
  killed when its handle closes) does the same.
- The keeper writes to `<run>/jobs/<id>/`: `job.json` (argv, folder, workspace, name, started,
  state, exit code, ended) and `out`, the output with each byte at a running position. `out` is
  kept to 16 MiB; past that the oldest part is dropped and the position of the first kept byte
  is recorded, so a reader knows something is missing.
- Input reaches a job only while a client is attached; nothing is queued.

**Coming back.** robotou keeps its jobs' ids and how far it has read each in the workspace's
session (so it also works after robotou restarts). After connecting it calls `jobs.list`, then
`jobs.attach { id, from }` for each: the missed output is sent, then the live output; a gap from
trimming is shown as `… output trimmed …`. While disconnected the tasks pane shows the job as
`running on the host · disconnected`.

- An agent command cut off by the connection returns `the connection broke; job <id> keeps
  running` to the agent, which can read it later with a new `job_output` tool.
- Git runs one command at a time per workspace; a git job left from before waits to finish
  before the next starts (no `index.lock` races).

**Ending.** A finished job is kept until robotou has read its end and the user forgets it, or for
7 days. The daemon does not stop on its idle timer while jobs run or have unread ends; keepers do
not need it to be running.

**Limits.** Jobs do not survive a reboot of the host; robotou shows them as `ended: host
restarted` with the output that was written. Caps (settings): 32 running jobs per user, 16 MiB of
output each, 512 MiB of job output in all, 7 days.

## Session management

Decided with the user (2026-12-06): full session management for each workspace.

The **Sessions** tab becomes the place for everything robotou keeps for the workspace, here and
on its host. The server tags every terminal session and job with the workspace it belongs to (the
key the terminals already use: profile, folder and a hash of the root), so it can list them per
workspace.

**Rows**, in three groups:

| Group | What | Columns |
| --- | --- | --- |
| Terminals | kept shells | where shown (`here`, `elsewhere`, `detached`), name, program in front, folder, idle |
| Jobs | tasks, agent commands, git | state (`running`, `exited 0`, `failed 2`, `killed`, `ended: host restarted`), name, command, folder, started, duration, output size |
| Attached | language servers, gdb, port forwards (end with the connection) | state, what, since |

Each row also shows CPU and memory (from `jobs.stats`, every 3 seconds while the tab is open).
Rows can be filtered by typing, sorted by any column, and a switch shows the sessions and jobs
of **other workspaces on the same host**, and those whose workspace is gone, so nothing is
left running unseen.

**Actions** (keys, right-click menu, toolbar and `sessions …` commands):

| Action | Terminals | Jobs | Attached |
| --- | --- | --- | --- |
| Show | in the terminal panel | its output, live, in an output view (search, copy, save to a file) | its log |
| Rename | ✓ | ✓ | |
| Interrupt (Ctrl+C) | ✓ | ✓ (SIGINT / Ctrl+Break) | |
| End (asked) | ✓ | SIGTERM, then SIGKILL after 5 s (the job object on Windows) | restarts it |
| Run again | | same command, folder and environment | |
| Copy command | | ✓ | ✓ |
| Detach others | ✓ (other robotous or terminals showing it) | ✓ | |
| Forget | | a finished job (`forget finished` for all) | |

**Telling you.** A job that ends while you are elsewhere (another tab, another workspace,
disconnected) is a status message and a mark on the Sessions tab; after a reconnect: `2 jobs
ended while away (1 failed)`.

**On the host without robotou.** `robotou server jobs` and `robotou server logs <id> [--follow]`
list and print jobs from a plain SSH login.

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
| M8-3 | files, conflict-checked save, `walk`, `search` over the server; the files tree, go to file, editor cache and agent file tools use them |
| M8-3b | `watch`: the files tree follows changes on the host (and, the same way, local trees) |
| M8-4a | `spawn` / `signal`; git (the panel and the agent's `git_*`) and the agent's `run_command` through it; git on Windows hosts |
| M8-4b | language servers and gdb through `spawn`; language servers on Windows hosts. (`/run` types into the remote terminal, so it moves with terminals in M8-5) |
| M8-5 | terminals on the same connection |
| M8-5f | port forwards on the same connection. (One connection state per host in the status bar comes with M8-6, when the probe connection goes) |
| M8-5b | kept jobs: keepers, output files, reattach from a position; the agent's commands as jobs, `job_output`; tested by dropping the connection and restarting the server mid-job. (Remembering jobs in the session and showing them in a pane come with the Sessions tab, M8-5c; `/run` is already kept by the terminal; git stays a plain command, see below) |
| M8-5c | session management: the Sessions tab with terminals, jobs and attached programs; the job actions (show, interrupt, end, run again, copy, forget), other workspaces, notices. (`server jobs` / `logs` came with M8-5b; CPU and memory, filter and sort, rename and detach others follow in M8-5d) |
| M8-5d | the rest of the Sessions tab: CPU and memory of jobs, filtering and sorting, renaming a job, detach others, interrupting a terminal, restarting a language server, a mark on the tab. (Renaming a terminal is left out: its name is what reattaches it) |
| M8-6 | the server required: open offers install or upgrade; SFTP, the `sh`/`cmd` probes, remote tmux and the remote quoting code removed; docs and the sshd-container CI test on the new path. In three PRs: M8-6a connects through the server and offers install or upgrade; M8-6b removes the M7 paths; M8-6c moves the docs and the sshd-container CI test over |

Each step is its own PR and keeps remote workspaces working: until M8-6 a host without the server
still uses the M7 paths.

## Further decisions (accepted by the user, 2026-12-06)

1. Local tasks and agent commands also run as kept jobs through the local server, so
   the Sessions tab works the same here and on hosts; files, git and language servers stay
   in-process locally as decided.
2. The client accepts a server of the **same protocol version**, not only the exact
   same robotou version; any mismatch offers the upgrade.
3. Watching is per workspace root and can be turned off in settings for very large trees.

### As built in M8-4a

`spawn{argv, cwd, env}` starts a program with pipes (in a process group of its own on Unix,
without a console window on Windows) and opens two channels: input and output on the first,
errors on the second. Closing the first channel from the client ends the program's input; the
errors channel closes when they are read out, and the first closes last with `{code}` or, for a
signal, `{error}`. `signal{channel, interrupt|terminate|kill}` reaches the whole group, so a
timed-out `sh -c 'a & b'` leaves nothing behind. Programs end with their connection; kept jobs
come in M8-5b. `Client::run` runs one to its end with a timeout. Git runs as `git …` with
`GIT_TERMINAL_PROMPT=0`, `GIT_OPTIONAL_LOCKS=0` and no pager in the host directory; the
agent's `run_command` runs as `sh -c 'exec "${SHELL:-sh}" -lc "$1"'` in the root. On Windows
hosts `run_command` is still refused: `cmd` does not take an argument list the way the server
passes it, which needs its own design.

### As built in M8-4b

Language servers and the debug adapter are started with `spawn` on the files' connection: on a
Unix host under the login shell (`sh -c 'exec "${SHELL:-sh}" -lc "$1"'`, so `~/.cargo/bin` and
the like are found), on Windows directly, retried as `<name>.cmd`. The LSP and DAP clients take
any started program (`robotou_lsp::process::{Process, Started}`): a local child, or the
server's channels read and written as streams. Stopping one sends `signal kill` to it and what
it started. `UriMap` sends a Windows root as `C:/p` and takes back `file:///c%3A/p`, `c:`,
`C:\p` and the like. Real-host CI checks the stdio round trip on Linux and Windows hosts
over `ssh`; `real_tools` (CI acceptance job) runs real rust-analyzer (Linux, Windows) and gdb's
DAP adapter (Linux) through an in-process server.

### As built in M8-5 (terminals)

A remote terminal of a workspace whose files go through the server is a session of the terminal
pane with no local PTY: `[robotou:host, <session>, <folder>]`. It `attach`es on the files'
connection (through a dialer the app sets while the workspace is open), types and resizes on
that channel, and stops showing it (`close` on the channel; the host keeps it) when the sub-tab
closes or robotou detaches. When the connection ends it ends with code 255, as `ssh` did. The
terminal keeps its existing quick reattach limit (1 s doubling, 3 tries, then `(ended)`), but it
never opens another host login: the shared connection alone retries after that, about once a
minute. When the connection is ready it revives a terminal that ended only for want of it and
reattaches once; a shell that exited stays ended. A session tmux keeps on the host already stays
with tmux (asked with `tmux has-session` through the server) and is shown over `ssh` as before.
`/run` types into this terminal, so it goes the same way.

### As built in M8-5f

`connect{host, port}` makes the TCP connection on the host (10 s per address) and carries it on
a channel with credit both ways; closing the channel from the client shuts down the host side's
writing (half close), and the channel closes when the host side has ended too. A data stall
longer than `STUCK_CLIENT` drops it. A forward of a workspace whose files go through the server
binds `127.0.0.1:<local>` here and opens one such channel per accepted connection, through the
`HostLink` (so a dropped connection is made again by the next one). It is `up` from the start; a
connection the host could not make is shown by `remote forwards` as the last connection's
error. Forwards with no such workspace still run `ssh -N -L`.

### As built in M8-5b

`job_start` writes `<place>/jobs/<id>/job.json` and starts the keeper apart from the server
(`robotou server keep <id>`, a session of its own on Unix, detached on Windows); without a known
executable (tests) the keeper is a thread of the server. The keeper runs the program in its own
process group or job object with no input, copies its output and errors into `out`, looks for
a `stop` file (written by `job_signal`) every 50 ms, and writes the end. `out` is cut to the
newest 12 MiB when it passes 16 MiB, `trimmed` moving with it. `job_list` marks a running job
whose keeper is gone as `lost` ("the host restarted or its keeper was stopped") and removes
ended jobs older than 7 days; at most 32 run at once. `job_attach{job, from, follow}` sends the
output from a position on a channel and closes it with the job (`result`). The job ops name the
job `job`: `id` is the request's own field, which an op flattened beside it must not repeat (a
test guards it). `robotou server jobs` and `logs` read the files, so they work without a server
running.

Git stays a plain command through `spawn`: its runs are short, one at a time per workspace, and
a git run cut by the connection is simply run again; a kept git job would need the lock rule
above for little gain.

### As built in M8-5c

The Sessions tab lists, under the terminal sessions, the workspace's kept jobs (`job_list` with
its root; `o` lists all of the host's, marked `another workspace`) and what is attached while
connected (language servers with their state, the debugger, port forwards with theirs). On a job
Enter reads its whole output into `<data>/remote/jobs/<id>.log` (private to the user) and opens
it in an editor tab, with a first line saying how it stands; `x` asks and then sends SIGTERM and,
5 s later, SIGKILL (Ctrl+Break and the job object on Windows); `i` interrupts; `a` starts the
same argv, folder, environment, name and workspace again; `c` copies the command; `f` forgets
one finished job and `F` the workspace's finished ones (never another workspace's at once).
The server is what remembers jobs: a robotou started again lists the same ones. Which jobs it
has seen running, robotou keeps in memory only: when one of those has ended and the tab is not
in front, the status line says so (`job ended: <name> (<state>)`, or a count with the failed
ones); ends while robotou was closed are not told. With the tab closed robotou looks every 10 s while such a job runs. The rest of
the design above (CPU and memory, filter and sort, rename, detach others, interrupting a
terminal, restarting an attached program, a mark on the tab) is M8-5d.

### As built in M8-5d

- **CPU and memory.** A keeper writes what its job uses to `usage` every 2 s (Linux: the
  processes of the job's group, from `/proc`; Windows: the job object's processor time and the
  working sets of its processes; nothing elsewhere), and `job_list` adds it to running jobs.
  robotou shows memory as it is and the processor share from the processor time used between
  two listings. Rows of terminals show no use: they are the user's shells, and what runs in them
  is better seen there.
- **Rename.** `job_rename{job, name}` changes the name people see. It is kept in a `name` file
  of its own, read over `job.json`'s, so a keeper writing the job at the same moment cannot undo
  it (it did, once, on a CI runner). A terminal is not renamed: its name is what reattaches it.
- **Interrupt.** `interrupt{name}` types Ctrl+C into a terminal session (and `robotou server
  interrupt <name>`); tmux sessions get `send-keys C-c`.
- **Detach others.** `detach{name}` stops showing a session on every connection but the
  asking one; their channels close with the error `detached`, which robotou's terminal takes as
  "taken elsewhere", not a lost connection: it notes so and does not reconnect. Terminals on the
  host and the Sessions tab share the server link, so a session shown here stays. Local kept
  shells are each shown by a process of their own, so there (and on a tmux host) a session
  shown here is refused rather than detached here too.
- **Restart** of a language server from its row (`R`); the debugger and forwards keep their own
  commands.
- **Filter and sort.** `/` filters every group by text; `s` orders the jobs.
- **A mark on the tab.** The tab's title counts jobs of the workspace that ended while it was
  not in front, until it is.
- **Requests a server does not know** (a newer robotou's) are answered with the error
  `unsupported`, naming the server's version, and the connection goes on; before, the server
  ended the connection. Servers built before this step still do, until upgraded (M8-6).

### As built in M8-6a

- **The connection reaches the server.** After the probe has found robotou's server, the
  connection starts `server stdio` over ssh and is `connected` only once the server answered.
  A host without one is `NoServer`, one speaking another protocol `OldServer`; both are logged
  in (no retries) and say `remote server install` in the status line. A robotou from before
  M8 has no `server stdio` and hangs up without a greeting: it counts as protocol 1. The tools the server
  reports (`git`) and its shell replace the probe's.
- **A workspace opens only through the server**, on the connection's own link; the SFTP
  opener is gone. Asking to open one on a host without the right server says why and is not
  retried.
- **`remote server install` also upgrades.** On a host with a server it says so, ends with
  `server stop` run by the new binary (the old server stops; its terminals end, kept jobs go
  on), and the next connection starts the new one. A host without a published build is told
  to build robotou there and put it on the `PATH` or in `~/.robotou/bin`.
- **Upgrading on Windows**, where a running `.exe` (the server, or a kept job's keeper) can be
  renamed but not replaced, moves the old one aside as `.robotou.old-*.exe`; the next install
  and `server uninstall` remove those once nothing runs them. The Windows CI test installs a
  second time while the server keeps a terminal.
- Still on the M7 paths until M8-6b: the probe itself, SFTP for the upload and for folder
  completion, the tmux fallbacks, and the ssh lines the Sessions tab uses on hosts.

### As built in M8-6b1

- **Only through the server:** the files (the SFTP backend is gone), folder completion in
  `remote open` (a probe and a link of its own, then `fs_list`), git (`HostGit`), language
  servers, gdb, the agent's `search_text` and `run_command`, port forwards (the connection's
  own link when no workspace is open; no more `ssh -N -L`) and the ports popup (`ss` / `netstat`
  / `lsof` run by `sh` as an argument vector). Without a link each says
  `no connection to the host's robotou server`.
- **Kept for the bootstrap, by necessity:** before a host has the server, robotou still needs
  the probe (OS, arch, home, where the server is), the SFTP upload of `remote server install`,
  and the one `server stdio` line. These are the only ssh command lines left after M8-6b2.
- Tests: the container tests of the SFTP backend, `ssh -L` and ssh git are gone; git through
  the server joined the `server_ssh` container test. App tests give the workspace or the
  connection a link that is never dialled where they only need one to exist.

### As built in M8-6b2

- **Host terminals only through the server.** `remote terminal` (and `term new`, `term run`,
  resuming) always shows the server's session on the workspace's link; the ssh `-tt` line
  with tmux, `server attach` or a plain login shell is gone, and so is tmux in the probe and
  the status line. Sessions an older robotou left in tmux are not shown any more (the user
  attaches to them by hand).
- **The Sessions tab** lists, ends, interrupts and detaches host sessions through the link
  (`list`, `kill`, `interrupt`, `detach_others`); the host's clock for idle times comes from
  `info`, which now reports `now` (0 from an older v2 server: this machine's clock is used).
  An old-named session is shown through the server, not restarted.
- **`quit`** ends the workspace's host terminals with `kill` on the link.
- What stays on ssh lines is only the bootstrap of M8-6b1 (probe, install upload,
  `server stdio`) and `remote server remove` / the stop after an upgrade, which run the
  installed binary. The quoting module stays for those lines.
- Tests: the app's terminal tests run against an in-process server (Unix): the sessions are
  made there, the sub-tabs attach to them, and quit, detach and end are checked by asking the
  server what still runs.

### As built in M8-6c

- The container tests (`sshd`) connect as the app does, through the ssh linker; their hosts
  have no robotou server, so they check `NoServer` with the probe's facts. `server_ssh`
  installs this build's server on one, connects to it the same way and works through it, then
  sees `NoServer` after removing it. tmux is gone from the test image.
- README: how to run both container tests, and that SFTP remains only for the install upload.

### As built in M8-3b

- **One watcher for both sides.** `robotou_core::watch::watch_dir` gathers the system's notices
  (`notify`) into batches: out after 150 ms without a change, or 1 s after the first while
  changes keep coming; more than 1000 paths, or a notice that the system lost track, is "all".
  Reading a file is not a change. `FileSystemBackend::watch` gives the batches as paths in the
  workspace; the local backend uses the watcher directly.
- **`fs_watch { root }` opens a channel**, not the `Event` frame the table above planned: each
  `Data` is one batch, `{"changed": [relative paths]}` or `{"all": true}`, so it gets flow
  control, and its end (the client closing it, the connection ending, the folder going) for
  free. A close from the client is answered with one, so the client's reader stops. An older v2
  server answers `unsupported`: the tree is then refreshed by hand, as before.
- **The tree re-reads only the folders it has read** that a batch touches (the path's folder,
  and the path when it is a folder); "all" reads them all again. A watch that ends or cannot
  start is tried again after 10 s, doubling while it keeps failing (up to 5 minutes: a tree past
  the system's limit on watches fails every time), and the tree is read again when it starts,
  for what was missed.
- **`[files] watch`** (on unless set false; also in the settings form) decides it for the trees
  made after start, local and remote, per workspace root.

### Acceptance on a real host (2026-12-06)

The M8 gate in `tests/pty_ssh.rs` passed twice on the loopback host (the development machine
over its VPN address, approved by the user): `remote server install` from the UI put the nightly
(e4f2a48) in `~/.robotou/bin`, and through it the files tree followed a file made on the host, a
save, a conflicting save, a failed save and `remote push` behaved as before, the git panel showed
the host's commit, a loop in the remote terminal kept counting while its connection was killed
and the terminal came back to the same session (one connection, one session, one loop),
`term run` ran in the root and the Sessions tab ended the terminal; `remote server remove` left
nothing on the host. The M7 real-host tests in that file (tmux, SFTP, `ssh -tt`) were replaced by
it.

