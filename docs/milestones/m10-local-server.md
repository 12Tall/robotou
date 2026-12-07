# M10 — One architecture: local workspaces through the server

Status: every step of the plan below is built (2026-12-07, #197–#209); measured on Linux and Windows (see [Speed](#speed)). Follows [M8](m8-host-server.md), whose decision "local workspaces stay in-process" it replaces.

## Why

robotou has two ways of doing the same work. In a remote workspace the terminal UI asks the host's
server for files, search, git, language servers, the debugger and the agent's commands. In a local
one it does them itself, with other code. Each feature is built, tested and fixed twice, and the
two differ: a local agent command ends with robotou, a remote one is a kept job; a remote save is
checked against what is on disk, a local one overwrites.

## Decided with the user (2026-12-07)

| Question | Decision |
| --- | --- |
| Local and remote | Both are the terminal UI and a robotou server |
| The server for local work | **Required** in the end: the in-process paths are removed, not kept as a fallback |

## Shape

```mermaid
flowchart LR
    UI["robotou (terminal UI)<br/>editor · panes · agent chat · plugins"] --> L[HostLink]
    L -->|local socket| A[(server on this machine)]
    L -->|"ssh -T host -- robotou server stdio"| B[(server on the host)]
```

A workspace is a root and a `HostLink`. What differs is how the link is made, and that a local
workspace needs no cache: the server and the UI see the same files under the same paths.

| | Through the server | Stays in the UI |
| --- | --- | --- |
| Both modes | tree, search, watch, open and save, git, language servers, debugger, agent commands, terminals | editor text, agent chat and its providers, plugins and MCP servers, SQL, mail, the browser |
| Not workspace data | | robotou's own config, keys, sessions, logs and updates |

## The local server

**Starting.** robotou starts it from its own program when none answers, as kept terminals do now.
There is nothing to install and nothing to confirm. It goes by itself when idle.

**When it cannot run apart** (no writable data folder, a sandbox that ends background programs),
robotou runs the same server on a thread, on a private socket. The code and the protocol are the
same, so this is not a second path; what is lost is that terminals and jobs outlive robotou, and
robotou says so. Tests use it too.

**Upgrading.** A newer robotou can find an older server that keeps terminals. Ending them, or
refusing to open a local project, are both wrong. So:

- New requests are added without a new protocol version where possible. The welcome lists what
  the server can do, so robotou knows before it asks.
- An older server that lacks something is never stopped for it. It goes on serving the terminals,
  new ones too, and the new server starts **beside** it, in a place of its own, and takes everything
  else. Both know the same kept jobs. The old one goes by itself once its last terminal ends, and the
  next robotou starts a new one in its place. So terminals are always in one server, and none
  is ended by an upgrade.

**A server that ends.** `HostLink` connects again on the next request and starts the server if it
is gone. Language servers and watches are started again, as after a lost SSH connection. Kept jobs
have their own keepers and go on. Terminals of a server that crashed are lost, as today. Unsaved text
is in the UI, so it is not affected.

**Waiting.** Nothing on the UI's thread waits for the server without a limit. Opening and saving
have one, and say what happened when it passes.

## The environment

A local program must run as if robotou had started it: with the `PATH`, virtual environment and SSH
agent of the terminal robotou is in. The server has the environment of whichever robotou started it,
perhaps days ago. So for local work:

- `spawn` and `job_start` can carry a **whole** environment that replaces the server's, instead of
  additions to it. The UI sends its own.
- That environment can hold keys. It goes over the private socket to the program and is **never
  written to disk or logged**. A job's record, which is on disk, keeps only the additions, as now.
  "Run again" uses the environment of the robotou that asks.
- On hosts nothing changes: the host's login shell sets the environment, and nothing of this
  machine's is sent.

## Files

- Open and save use the server's `fs_read` and `fs_write`. Saves get the conflict check remote ones
  have: a file changed on disk since it was opened is not overwritten unasked.
- Permissions, links and line endings must come out as they do today; each has a test before the
  switch.
- Files outside the workspace (`robotou ~/.bashrc`) go the same way, by their full path.
- The agent's rule about paths leaving the workspace is already one function (`check_inside`) and
  stays.

## Speed

Measured before and after each step, on Linux and Windows, and written in the step's PR:

| What | May cost at most |
| --- | --- |
| Start to the first screen, server running | 20 ms more |
| Start to the first screen, server to be started | 150 ms more; the screen does not wait for it |
| Opening a 1 MB file | 10 ms more |
| `git status` of this repository | 10 ms more |
| Listing every file of a tree of 50,000 | 20 % more |

A step that misses its limit is not merged until it meets it, or the user accepts the cost.

Measured on one Linux machine (medians):

| What | Before | Through the server |
| --- | --- | --- |
| Start to the first screen, server running | 6.5 ms | 6.6 ms |
| Start to the first screen, server to be started | 6.4 ms | 6.7 ms |
| Opening a 1 MB file | 0.13 ms | 0.5–0.6 ms |
| Saving a 1 MB file | 1.5 ms | 2.4–2.5 ms |
| `git status` of a tiny repository (debug build) | 1.4–1.8 ms | 2.6–2.7 ms |
| Listing every file of a tree of 50,000 | 47 ms | 43 ms |

Measured on GitHub's machines after the last step (medians, release builds, [run](https://github.com/12Tall/robotou/actions/runs/47749677961)).
The starts compare the version before M10 with this one; the other rows compare this version's own
code called directly and through the server:

| What | Windows, without | Windows, with | Linux, without | Linux, with |
| --- | --- | --- | --- | --- |
| Start to the first screen, server running | 35.1 ms | 34.2 ms | 6.8 ms | 6.9 ms |
| Start to the first screen, server to be started | 37.0 ms | 33.8 ms | 6.9 ms | 7.4 ms |
| Reading a 1 MB file | 0.33 ms | 2.9 ms | 0.05 ms | 0.61 ms |
| `git status` of this repository | 32.0 ms | 41.5 ms | 3.4 ms | 4.1 ms |
| Listing every file of a tree of 50,000 | 173 ms | 184 ms | 36 ms | 45 ms |

Windows is within every limit, `git status` only just (9.5 ms more of 10). On Linux the listing costs
25 % more than the same code called directly, over the 20 %; against the version before M10, which the
limit is about, it was faster on the machine above (47 ms before). That version's listing was not
measured on GitHub's machines.

## Plan

Each step is a PR (or a few), keeps local workspaces working, and removes the local code it
replaces once CI is green on both systems. No step leaves a setting to go back.

| Step | Done when |
| --- | --- |
| M10-1 | this design |
| M10-2 | the local link: started, on a thread when it must be, reconnected; what a server can do in its welcome; a new server beside an old one that keeps terminals; the whole environment for `spawn` and `job_start`, with a test that it reaches no file |
| M10-3 | git (panel, change marks, the agent's `git_*`) and the agent's commands, as kept jobs shown in the Sessions tab; `LocalGit` and the local command runner removed |
| M10-4 | language servers and the debugger; the local process code removed |
| M10-5 | the tree, go to file, search and watch |
| M10-6 | open and save, with the conflict check; the agent's and plugins' file tools |
| M10-7 | one workspace type: the branches on "is it remote" that are left are about the cache and SSH only; local tmux removed; docs and acceptance |

## What still differs

`App::project_git`, `App::project_files` and `App::command_place` say where a workspace's git, files
and commands are; the tools above them do not ask. The code still asks whether a workspace is remote:

- for the **cache**: a host's file is fetched before it is opened, saved back after, and has a path
  here and another there (the editor, `@file`, databases, the agent's file tools, the debugger);
- for **SSH**: connecting, reconnecting, port forwards, terminals on the host, asking git less often;
- to **name the place**: the menu, the status line, what plugins are told.

## Known gaps

- A file whose name is not valid Unicode cannot be opened.

## Risks

- **A fault in the server now reaches local work.** The order of the steps is for this: git and
  commands first, the user's files last, once the link has been in use for a while.
- **Two robotous on one server.** Already so for terminals. Watches, language servers and spawned
  programs belong to a connection, so one does not see the other's.
- **Security.** The server gains no rights: it is the user's own, behind a socket and a token only
  they can read. What is new is that environments pass through it; see above.
