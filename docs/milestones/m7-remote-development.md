# Milestone 7: Remote Development

> Since M8 (2026-12-06) remote workspaces go through robotou's server on the host: the tmux,
> SFTP and `ssh -tt` paths below are gone, and the real-host gates named here were replaced by
> the M8 gate in `tests/pty_ssh.rs` (see [M8](m8-host-server.md) and
> [acceptance](../acceptance.md#remote-workspaces-on-a-real-host)). This page is the record of M7.

Status: **done**, and carried on by M8. The open boxes were checked against the code on 2026-12-07:
each is ticked, with what covers it when that came later, or says what is missing. Still missing:
a test on a real network fault. The master specification is
[m7-remote-development-plan.md](m7-remote-development-plan.md); the architecture decision is
[ADR 0001](../architecture/adr-0001-remote-transport.md) (accepted 2026-11-30).

Confirmed decisions so far:

- M7 is added beside the existing roadmap and goes ahead of its open items.
- Start with Phase 0 and M7.1 only; the optional Robotou Server (M7.6) is not started.
- Acceptance gates, not dates, are the release criteria; the MVP is frozen at M7.4.
- Real-host gates use a loopback host, only in runs the user approves: the development machine itself,
  reached over SSH through its VPN address. Gates therefore always use a separate remote
  root, `~/robotou-remote-test`, never the local checkout. Automated and CI integration tests,
  wrong-host/isolation gates and network fault simulation use a disposable sshd container.
- tmux 3.5a is installed on the host (checked 2026-11-30).

## Phase 0 — Repository audit and architecture decision

- [x] Read README, Cargo manifests, usage, roadmap and relevant source.
- [x] Identify filesystem, process, PTY, LSP, Git and Agent call sites; inspect workspace identity,
      pane events and session serialization (findings in ADR 0001, "Context").
- [x] Baseline on `main` `80c1fc4`, Linux x86_64, rustc 1.100.0: fmt and clippy pass;
      `cargo test --workspace --all-features` 706 passed, 0 failed, 3 ignored (opt-in acceptance).
      No pre-existing failures.
- [x] Evaluate SSH/SFTP options and verify SSH config, host key and authentication behaviour on the
      real host. Options are compared in ADR 0001. With system OpenSSH 10.0p2 on 2026-11-30:
      - an unknown host key stopped `BatchMode` login;
      - after the ED25519 key was trusted, a key missing from `authorized_keys` was refused with a
        clear error;
      - once the key was added, key login and SFTP worked.
      Host capabilities: Linux x86_64, LMDE 7, bash, git 2.47.3, sftp-server present; **tmux
      missing**; Rust tools in `~/.cargo/bin` but not on the non-interactive PATH.
      **Caveat:** the host is the development machine itself (same hostname and machine-id), reached
      through its VPN address, so local and "remote" files are the same.
- [x] Write the ADR and migration plan: ADR 0001, accepted by the user on 2026-11-30.

**Gate: met.** The baseline is recorded, and the interfaces and first vertical slice are agreed
(ADR 0001).

## M7.1 — Workspace foundation and SSH

**Gate: met** (2026-11-30). The first slice is listed in ADR 0001, "Agreed scope", point 3.

- Local development passes regression tests: `cargo test --workspace`, 749 passed, 0 failed, plus
  the LSP and PTY acceptance tests on Linux, Windows and macOS.
- A real SSH host can authenticate and disconnect: the opt-in `tests/pty_ssh.rs` on the loopback
  host (below).
- Wrong-host and stale-event tests pass: `tests/sshd.rs`, 6 of 6, against the sshd containers in
  CI run 46354223314 (PR #22).

Carried over, each into the milestone that brings what it needs: remote workspace creation and
root selection, and routing the files tree through a remote backend (M7.2, remote files); per-service
connection states and detecting a dropped connection (M7.3, the long-lived terminal channel).

- [x] Workspace identity, capabilities and LocalBackend adapters without changing existing behaviour.
      (Capabilities arrive with the connection probe below.)
  - [x] `robotou_core::workspace_fs`: `RelPath`, a validated workspace-relative POSIX path that can't
        leave the root; `DirEntry`; the `FileSystemBackend` contract, with `list_dir` only so far;
        and `LocalBackend`, with the same gitignore-aware listing as before.
  - [x] The files tree reads directories through the backend on a worker thread and applies the
        results on the pane's tick. Expanding, refreshing and restoring a session behave as before,
        and rendering is unchanged (no snapshot changed). A test with a gated backend shows the
        caller is never blocked.
  - [x] ~~Editor open, stat and save through the backend~~: dropped by agreement. The editor keeps
        local paths, and remote files go through a local cache (ADR 0001, revision 2026-11-30; M7.2).
  - [x] Go-to-file lists files through the backend (`FileSystemBackend::list_files`, same walk
        rules and 20,000-entry cap) on a worker thread. The popup opens at once, shows "loading…"
        in its title, accepts typing meanwhile, and drops a late listing when it is closed. File
        names that are not valid UTF-8 are no longer listed, since workspace paths are text.
  - [x] `WorkspaceTarget` (`Local`, or `Ssh { host, root }`) on `Workspace` and in sessions.
        Sessions without a target load as local, and a local target is not written, so session files
        stay readable by older builds (format version unchanged).
        **Deviation from ADR 0001:** `Local` carries no root. The files tree root stays the single
        owner of the local root, rather than adding a second copy that could disagree.
        Nothing opens an SSH workspace yet, so a session saved with one is refused, never shown as
        local: at startup robotou opens an empty local workspace and leaves the session file as it
        was; `/load` reports an error; `/save` without a new name refuses while saving is off. A PTY
        test checks that the file is byte-for-byte unchanged after such a run.
- [x] Migrate filesystem and process access incrementally; request routing and isolation tests.
      Finished by M8 (hosts) and M10 (this machine): both go through a robotou server.
- [x] Host profiles, SSH config import, authentication, ProxyJump, host identity verification.
  - [x] New crate `robotou-remote`, which runs the system `ssh` and nothing else:
    - every run uses `BatchMode=yes`, a connect timeout and keep-alive, with agent and X11
      forwarding off and host key checking never relaxed;
    - the destination must not look like an option;
    - runs have a deadline and can be cancelled, which kills `ssh`;
    - failures are sorted into host key unknown or changed, authentication needed, unreachable,
      timed out, and other.

    Because `ssh` does the login, ProxyJump, the SSH config, keys and the agent all apply
    unchanged.
  - [x] POSIX shell quoting in one module (`quote`). A test runs the quoted words back through a
        real `sh`.
  - [x] Capability probe under `sh -c`, so it works whatever the login shell is: OS, CPU, home,
        shell, tmux, git and the `sftp-server` path. Its report is bracketed by markers, so a login
        banner is ignored. On the loopback host it reported `Linux x86_64 · tmux 3.5a · git · sftp`.
  - [x] Host profiles in `config.toml`, as `[[remote.hosts]]` with `id`, `destination`, `root` and
        an optional `name`. They're validated (unique id, safe destination, absolute root,
        unknown keys refused) when settings are saved, and documented in `docs/usage.md`.
        **Deviation from the plan's §5 example:** no address, port, user or authentication keys.
        `~/.ssh/config` owns those (ADR 0001), so robotou never keeps a second copy.
  - [x] SSH config import: the concrete `Host` aliases from `~/.ssh/config` and from the files it
        names with `Include` (2026-12-07). Patterns are left out, and `Match` is not interpreted.
- [x] Connection timeout, cancellation, KeepAlive, reconnect state machine, connection events.
  - [x] `Connection`: connect (log in and probe), cancel, disconnect. Each attempt is numbered,
        so a result from a cancelled or replaced attempt is dropped; there is one worker per
        connection; states are Disconnected, Connecting, Connected, AuthRequired, Unreachable and
        Failed.
  - [x] Reconnecting: an unreachable or timed-out host is tried again after 1 s, 2 s and 4 s,
        then (as extended after M8) about once a minute for as long as it is only unreachable,
        always with ±20% jitter and resetting after a success. The slow tries cannot ask the user;
        host key and login failures stop with action needed. A disconnect, closing the workspace,
        or turning auto-reconnect off stops a pending or running automatic try, and there is still
        only one attempt at a time. The retry time is checked in `poll` (no sleeping threads), and
        `retry_in` gives the UI its countdown.
  - [x] Per-service states (terminal, tasks, files) arrived with those services (M7.2–M7.4).
        Detecting a dropped connection while connected needs a long-lived channel: since M8 the one
        to the host's server.
- [x] Remote workspace creation, host selector, root directory selection, global connection status.
  - [x] Host picker (`/remote open`, or `/ssh connect` without a host): profiles first, then the
        `~/.ssh/config` aliases that no profile uses. Type to filter; arrows, Enter or a click
        connect; Esc closes. With no hosts it explains how to add one.
  - [x] `/ssh connect <host>`, `/ssh disconnect` and `/ssh status`.
  - [x] The connection is shown on the status line whatever has focus: its state, what the host
        offers, and the retry countdown. It redraws only when that text changes.
  - [x] Opt-in PTY gate test, `tests/pty_ssh.rs` (`ROBOTOU_TEST_SSH_HOST`): connect and disconnect
        a real host through the UI. On the loopback host, 2026-11-30, the status line read
        `SSH …: connected · Linux x86_64 · tmux 3.5a · git · sftp`, then the test disconnected and
        quit cleanly.
  - [x] Remote workspace creation and root directory selection: `remote open <host> <folder>`, after
        M7.2 brought remote files.
- [x] Wrong-host and stale-event tests against real SSH servers: `ci/sshd/` starts two throwaway
      sshd containers, `alpha` and `beta`, and CI's "SSH servers" job runs `tests/sshd.rs` against
      them. The script makes every key itself and writes each server's public host key straight
      into the test `known_hosts`, so nothing is trusted on first use and `StrictHostKeyChecking`
      stays `yes`. The tests check that:
  - each host answers as itself, with both connecting at once; the probe now reports the host
    name (`uname -n`) so a test can tell which machine answered;
  - alpha's address with beta's expected key is refused as a changed host key, and isn't retried;
  - an unknown host key and a wrong user are refused, and aren't retried;
  - a closed port is unreachable and is retried; a disconnect drops the retry;
  - a real successful login whose answer arrives after a disconnect is dropped (the transport
    ignores the cancel flag, so the stale answer really arrives), and the next attempt applies.

  In the app, a unit test switches from a host whose login hangs to another: the first login is
  cancelled, and its late answer never reaches the status line. `SshOptions::config_file`
  (`ssh -F`) was added so the tests use their own SSH config; the app still uses the user's.

## M7.2 — Remote filesystem and editing

**Gate: met** (2026-11-30) by the opt-in PTY test `edit_and_save_a_remote_file_from_the_ui` on the
loopback host (root `~/robotou-remote-test/m7-2-gate`, made and removed by the test). It opened
the project as a remote workspace without downloading it and opened a file from go-to-file over
SFTP. It edited and saved, and the host had the new text. A change made on the host stopped the
next save, and the host's text was kept. `/remote revert` took the host's text. A save into a
directory made read-only failed, the host's file stayed unchanged and the text was kept
(`1 not on host`). `/remote push` then sent it once the directory was writable.

Outstanding, carried to later milestones: remote content search; keeping edits during outages is
covered by the local copy and journal, but reconnecting the file session after a long outage is
retried only on the next request (M7.3 brings the long-lived connection). Gate: open a real remote project without downloading the full repository, edit and
save a file, and verify the change on the server; no data loss on failed saves. Remote files are
edited through a local cache (ADR 0001, revision 2026-11-30).

Carried from M7.1: remote workspace creation and root selection, and the files tree and
go-to-file through a remote backend.

- [x] Delete, in local workspaces too: Delete twice in the files tree (2026-12-07).
- [x] Structured remote directory listing, read, stat, write, create and rename.
  - [x] `robotou_remote::sftp`, an SFTP v3 client written for robotou, as ADR 0001 chose. It speaks
        over the stdin/stdout of `ssh -s <host> sftp`, with the same non-interactive options as
        every other run. Operations: realpath, stat, lstat, read_dir, read_file (with a size limit),
        write_file (optionally exclusive), rename, remove, mkdir and rmdir. Rename uses OpenSSH's
        `posix-rename` extension, which replaces the target in one step, when the server offers it.
        A refusal keeps its status code (`is_not_found`); a broken channel or protocol error is
        fatal to the session (`is_fatal`); a login that fails before the handshake is reported as
        the same `SshError` as other runs. Requests are one at a time, in 32 KiB chunks; replies
        larger than 1 MiB are refused.
  - [x] Tests: 9 unit tests against scripted replies (framing, ids, refusals, cut-off and
        oversized packets, attributes, listings, chunked writes); 7 against OpenSSH's real
        `sftp-server` over pipes (`tests/sftp.rs`): text and a 1 MB binary file round-trip, the size
        limit, symlinks listed as symlinks, replacing rename, exclusive create, directories,
        not-found errors; and 2 over `ssh` to the containers: a file written on alpha is read back
        and is not on beta, and SFTP to a host with the wrong key is refused.
  - [x] `RemoteBackend`, the `FileSystemBackend` for a root on a host, over one kept SFTP session
        (`RemoteBackend::over_ssh`). It lists like `LocalBackend`: `.git` hidden, dotfiles shown,
        root and nested `.gitignore` files applied (a deeper `!pattern` re-includes), symlinks not
        followed, and the same visit cap for `list_files`. A broken session is replaced and the
        request tried once more; a session that fails to open is reported, not retried.
        **Deviation from the local walk:** git's global excludes and `.git/info/exclude` are not
        read, and a parent's `.gitignore` is re-read only when that directory is listed.
  - [x] Tests: `tests/remote_backend.rs` lists one tree (nested rules, a re-include, `.git`,
        dotfiles, a symlink) through the real `sftp-server` and through `LocalBackend`, and checks
        that both give the same directories and files, a deep directory first included. It also
        checks that a missing directory is NotFound, and that a server that dies is replaced by
        exactly one new session. In `tests/sshd.rs`, a project made on alpha is listed over
        `ssh`.
- [x] Reuse the file explorer and editor; on-demand loading (search: below).
  - [x] Remote workspace in the app. `/remote open [profile or alias]` connects and, once the probe
        succeeds, shows the profile's root (an alias's home directory) in the files tree and
        go-to-file through `RemoteBackend`, folders loading as they are expanded. `/remote close`
        restores the local tree, which was put aside, not rebuilt; the connection stays.
        `/ssh disconnect`, or connecting to another host, closes the workspace.
  - [x] Opening a file fetches it on a worker into `<data>/remote/<profile>/<root>/…` (written
        next to its name, then renamed into place; 16 MiB limit) and opens the copy
        **read-only** (`editor.open_read_only`), until saving arrived (below, PR #26: now editable).
        Read-only buffers are left out of sessions and, as before, are not sent to language
        servers. The status line counts files being opened.
  - [x] While a remote workspace is open, the session saves the local files tree (so the next
        start opens the local project); the terminal and new panes start in the local root;
        agent tools are refused with a reason. **Deviation from the stated plan:** the terminal
        and git panel aren't switched off. They already work on the local project, not the cache,
        so they show local state; remote versions come in M7.3/M7.4.
  - [x] Tests: 6 app tests with an in-memory fake host (tree and close, fetch and read-only
        open, go-to-file, agent refusal, disconnect, cache paths that can't leave the base). In
        test builds the remote defaults refuse to open hosts and cache under the temp directory.
        The opt-in PTY test `open_a_remote_workspace_and_a_file_from_the_ui` on the loopback host
        (2026-11-30, root `~/robotou-remote-test/m7-2-open`) opened the workspace, showed its tree,
        opened a file from go-to-file over SFTP as `[RO]`, refused typing, left the host's file
        unchanged, and closed back to the local project.
- [x] Remote POSIX paths independent of the client OS; symlinks, permissions, encoding, large files.
      Limits: the editor takes UTF-8 up to 1 MiB and says so for anything else; a file is fetched up to
      16 MiB.
- [x] Remote search. Go-to-file lists the host's files, and the agent and plugins search their text
      through the server (`search_text`). In the UI, `project find <text>` does, in local workspaces too
      (2026-12-07).
- [x] Local cache, unsaved-buffer journal and conflict-aware save.
  - [x] `RemoteFiles::store(path, data, base)`: `base` is the version the copy was fetched from
        (size, mtime and an FNV-1a hash of the contents), `New` or `Any`. The host's file is
        checked against it (same size and time are not enough: the contents are compared too),
        the data is written to a temporary file in the same directory with the original's mode,
        checked once more, and renamed over the file with `posix-rename`. A server without
        `posix-rename` is refused rather than risk losing the file. Symlinks and non-regular files
        are refused. A retry that finds its own text already there succeeds, so a save whose answer
        was lost is not a conflict. On any failure the temporary file is removed and the host's
        file is as it was.
  - [x] In the app: remote copies open editable (`editor.open_remote_copy`: not reopened from
        sessions, not sent to local language servers). The editor reports saves
        (`Request::FileSaved`), and the app uploads on a worker, a second save during an upload
        following it. Each copy is on host, unsent or in conflict, kept in a journal next to the
        cache (`<root>.robotou-journal.json`, written atomically) so it survives closing and
        quitting; a kept copy is never fetched over, nor is a copy open in the editor.
        `/remote push`, `/remote overwrite` and `/remote revert` (`editor.reload_path`, refused
        with unsaved changes) resolve them.
  - [x] Status line: remote file states come first (`1 not on host · saving 1…`), then the
        message, then the connection. The real-host gate run showed the old order cut
        `saved to the host` off on a 100-column terminal.
  - Known limits, documented in usage: the check-then-rename race (milliseconds, no
    compare-and-swap in SFTP v3); a replaced file gets the saving user as owner; hard links to it
    are broken; saving through symlinks is refused.
  - [x] Tests: 4 `store` tests against the real `sftp-server` (replace and keep mode; conflict by
        contents in the same second, by deletion, `Any`, idempotent retry; new files; symlink and
        missing directory refused, no temporary files left); 1 over ssh to the alpha container;
        4 app tests with a fake host (save reaches the host, second save, no re-fetch of an open
        copy; conflict keeps both, saving again does not overwrite, revert; overwrite; a failed
        save is unsent, survives a restart through the journal, is not fetched over, and push sends
        it); an editor test for remote copies, save reports and reload.
- [x] Open files stay visible and edits intact during network outages: M7.5's offline edit queue
      (`offline_the_cached_copy_opens_and_its_save_goes_out_when_the_host_is_back`).

## M7.3 — Persistent terminal and weak-network recovery

**Gate: met** (2026-11-30) by the opt-in PTY test
`a_remote_command_survives_a_lost_connection_and_the_terminal_reattaches` on the loopback host
(root `~/robotou-remote-test/m7-3-gate`, tmux session `robotou-m73gate`, both made and removed by
the test). A counting loop started in the remote terminal kept counting while the local `ssh`
client was killed (4 → 9 in 1.5 s). The sub-tab said `connection lost` and reattached by itself to
the same session, still counting at one loop's rate (14 → 20 in 1.5 s). There was one `ssh`
client before and exactly one new one after, one tmux session with one pane, and no client left
after quitting. Closing the workspace left the tmux session on the host.

- [x] Remote terminal backend on the existing PTY and renderer. `/remote terminal` runs
      `ssh -tt <host> -- tmux new-session -A -s robotou-<profile> -c <root>` in a terminal
      sub-tab `<profile> (remote)`. It uses the same non-interactive options as other runs,
      with no agent forwarding. Without tmux it runs a login shell in the root that isn't
      relaunched, with a notice.
- [x] Stable tmux session ids (`robotou-<profile>`); create or attach in one step (`-A`), so
      reopening the terminal, even after a restart, reattaches. Detach on `/remote close`,
      `/ssh disconnect` or another host (tmux keeps running); terminate with `exit`.
      **Deviation:** no session metadata is persisted; the id derives from the profile, which
      is what makes the reattach work after a restart.
- [x] Automatic reattachment: a relaunchable session (`robotou_term::relaunch`) runs its command
      again only after its process has ended, so there is never a second client or reconnect.
      It does so only when the connection was lost (`ssh` exit 255 or a signal), after 1 s
      doubling to 30 s, with the wait reset once a run lasts 5 s. Any other exit ends it for
      good. The sub-tab shows `(reconnecting in Ns)` or `(ended)`, and the screen gets a note.
      Since the shared M8 connection became the one owner of login retries, an ended host terminal
      waits for that connection and reattaches once when it comes back; a shell that really ended
      stays ended. Input typed while it is down is dropped (offline input suspension). Resizing
      goes to the current client; tmux redraws on attach. Relaunchable sessions aren't saved in
      sessions.
- [x] Connection state where it is seen: the status line shows it with the retry countdown, and each
      terminal its own. ~~Connection dock and recovery logs~~: not built; nothing has needed them.
- [ ] (plan: NET-FAULT) Tests of long interruptions, VPN changes and reopening the IDE on a real network fault
      (the gate simulates a lost connection by killing the client). Since then M7.5 and M7.7 cut the
      link for real `ssh` runs, 150 times in a row, and
      `resuming_reattaches_the_terminals_left_on_the_host` covers reopening. Not tested: a VPN that
      changes the address, and an outage of hours.
- [x] Found in the gate run: tmux runs on the alternate screen, so Esc went to tmux and the hint
      line's `Esc menu` was wrong. The hint line now says `Esc goes to the program · … Alt+F12
      terminal panel` while a full-screen program has the terminal.
- [x] Tests: `relaunch` unit tests (growing and capped wait, signal counts as lost, a real exit
      and run-once sessions not relaunched); pane tests with real processes (a command that exits
      255 twice is started again one at a time, three starts in total, then stays up; not saved;
      opening it again switches to it; a session that exits 0 isn't restarted). App tests cover
      the tmux command line (quoting of a root with a space), the shell without tmux, opening
      and closing with the workspace, and the full-screen hint. `ssh` gets `terminal_args`
      (`-tt`, BatchMode, no agent forwarding).

## M7.4 — Remote Git, tasks and AI Agent (MVP)

**Gate: met** (2026-11-30), with one stated limit: the agent's *model* was not part of the run.
No model provider is set up on the development machine (no Ollama, no API keys), so the agent's
tool calls were made directly, as a model asks for them. Everything they do was real. Checking
a real provider end to end is the backlog item "verify configured Agent providers".

The opt-in test `remote_tests::mvp_gate_on_a_real_host` ran in the app with the real `ssh`,
SFTP, git, tmux and cargo on the loopback host. The project was a fresh `cargo new --lib` in a
git repository at `~/robotou-remote-test/m7-4-mvp`, made and removed by the test. In order:
1. Connect and open the project.
2. Edit `src/lib.rs` in the editor and save: the host's file had the edit.
3. `git_diff` and `git_status` came from the host (`+// edited in robotou`, ` M src/lib.rs`
   on `master`).
4. `/run cargo test` in the remote terminal (tmux): exit 0, `test result: ok`.
5. The agent edited `src/lib.rs`: the answer said `saved on the host`. The agent's
   `run_command cargo test` gave exit 0 and `test result: ok`, and `search_text` found the
   edit on the host.
6. `/ssh disconnect` closed the workspace. `/remote open` reopened it with the agent's change,
   and a further save reached the host.
7. `/remote close`: editing and saving a local file worked, and nothing local went to the host.

The five real-host PTY tests passed in the same run (M7.1–M7.3 gates, remote git, `/run`), and
the workspace suite and the terminal smoke tests passed locally.

Carried here: detecting a dropped connection while connected, for file access and the control
connection (the terminal already notices through its own process).

- [x] Remote Git through the existing git panel.
  - [x] `robotou_git::GitHost`: where git runs. `LocalGit` behaves as before, and `GitRepo`,
        the worker and `GitPane::with_host` take a host. Untracked files are diffed against the
        host's null device, with no local file check, so it works when the file only exists on
        the host.
  - [x] `robotou_remote::git::SshGit`: one `ssh <host> -- cd <dir> && env GIT_TERMINAL_PROMPT=0
        GIT_OPTIONAL_LOCKS=0 git …` per run, arguments quoted, 120 s limit. Paths map between the
        cache root and the host root, and a repository top level above the root maps to the
        matching directory above the cache root. So git's paths name the files the tree shows,
        which gives status colours, opening a changed file (fetched as usual) and diffs.
  - [x] A remote workspace swaps in a remote git panel next to the remote files tree;
        `/remote close` gives back the local one, and sessions save the local panes.
  - [x] Gutter change marks for remote copies, from git on the host (`robotou_git::use_marks_host`).
  - [x] Tests: path mapping and quoting (a commit message with quotes and `;`); the top level
        mapped back; git on the alpha container (status of a tracked change and an untracked file
        with a space, diffs of both, stage, commit with quotes, log); the app swaps and restores
        the git panel and the session keeps the local one. The opt-in PTY test
        `the_git_panel_shows_the_hosts_repository` on the loopback host showed the host's commit
        `[HEAD]` and `1 changes`.
- [x] Tasks (build and test) on the host through the login shell. robotou has no task runner
      besides `/run`, which types into a terminal; in a remote workspace `/run <command>` goes to
      the remote terminal (opened when needed: tmux in the root, login shell, so the user's PATH
      applies). It never falls back to a local shell; without a connection it is refused.
      Tests: an app test (routed to the remote session; refused without a connection, nothing
      typed locally); the opt-in PTY test `run_builds_and_tests_on_the_host` ran
      `cargo test` on the loopback host in a fresh cargo project (`test result: ok`, exit 0,
      `cargo` found through the login shell) with nothing run in the local project.
- [x] Agent tools on the remote workspace (`agent_remote.rs`), replacing the refusal:
      `read_file` fetches into the cache and records the copy; `write_file` and `edit_file` write
      the copy through the editor (marked as a remote copy) and save it with the conflict check,
      and the agent's answer waits for the host's (`saved on the host`, or `NOT saved …` with the
      reason). A file the host does not have is created with `Base::New`, never over one.
      `list_dir` over SFTP; `search_text` with `git grep --untracked` (honours `.gitignore`) or
      `grep -r`, extended regexes, one ssh run; `git_status`/`git_diff` through `SshGit`
      (`GitRepo::branch` added); `run_command` with `ssh … cd <root> && exec "$SHELL" -lc …` and
      the tool's timeout. `get_diagnostics` reports that remote files are not checked yet. The
      web tools are unchanged. **Limits:** an edit's preview cannot show the host's text when
      the agent did not read the file first (the preview says so); a timed-out command may keep
      running on the host; the search uses ERE, not Rust regex syntax.
      Tests: app tests with a fake host (read is the host's, not the local file; an edit of an
      unread file is fetched, applied and saved; a change on the host blocks the agent's next
      edit and the host keeps its text; a new file is created; listing; diagnostics; a path out
      of the project refused; the preview note before and after reading); grep output format.
- [x] MVP gate run (above).

## M7.5 — Enhanced remote development

**Gate met** (2026-12-01). Gate: offline modifications survive client restart, conflicts are
exposed instead of silently overwritten, remote LSP and forwards recover where supported.

Carried here: detecting a dropped connection while connected, for file access and the control
connection.

- [x] Durable offline edit queue, revision reconciliation and conflict-resolution UI.
  - [x] (M7.2) The journal keeps saved changes the host does not have across close and restart;
        a conflict is never overwritten.
  - [x] Offline opening: a fetch that fails for any reason but a missing file, with a copy in
        the cache, opens the copy with an `offline: …` notice. Fetch errors keep their kind, so
        "the host has no such file" is no longer guessed from the error text.
  - [x] A file operation failing because the connection is gone (connection aborted, reset,
        refused, broken pipe, timed out) makes the connection probe again, so the status line
        turns `unreachable` and retries with backoff. This closes "detect a dropped connection
        while connected" for file access. Saves failing that way say the text is kept and will
        be sent.
  - [x] Queued saves are sent by themselves once the connection is back after being down, and
        when a workspace opens. To avoid a loop, they go only after a real outage (the probe
        failed at least once); a save that fails while the host answers waits for `/remote push`.
  - [x] `/remote diff`: the host's current text against the copy, in a read-only tab; neither
        side changes.
  - [x] Tests: the cached copy opens offline and says so; an offline save is queued; the
        connection is found down; when the host returns, the queued save reaches it by itself.
        `/remote diff` shows both texts and changes neither. The fake host's offline switch now
        fails like a lost connection.
- [x] Remote LSP over SSH stdio.
  - [x] `robotou_lsp::UriMap` rewrites every `file:` URI and plain root path in a message,
        object keys included (a `WorkspaceEdit` is keyed by URI). Cache paths become host paths
        going out, and host paths become cache paths coming back. A sibling whose name only
        starts the same is left alone. `Client::spawn_mapped` / `from_io_mapped` apply it in the
        write and read loops.
  - [x] `LspManager::set_remote(cache_root, spawner)`: files under the cache root form one project
        with that root (the cache has no root markers, since files come on demand), and their
        servers start through the remote spawner. `clear_remote` stops them and forgets their
        documents; `restart_remote` starts them again. A failed start is remembered per server
        (language and root) instead of per language, so a missing server on the host does not
        block the local one.
  - [x] App: opening a workspace sets the remote spawner (`ssh <host> -- cd <root> && exec
        "$SHELL" -lc '<server>'`, non-interactive options, no terminal); closing clears it. After
        an outage (the connection was down and is back) the remote servers are restarted. Remote
        copies are now synced to language servers. A jump (definition, references) into a file
        not fetched yet fetches it, then opens it at the position (`Purpose::OpenAt`). A
        workspace edit touching files not fetched is refused as a whole.
  - [x] Tests: the URI map both ways, with spaces, keys, siblings and prose. Manager: the remote
        file gets its own server, which sees host paths in `initialize` and `didOpen`, and its
        diagnostics name the cached copy; a local file still gets a local server; `clear_remote`
        stops the remote one. App: a jump into an unfetched file fetches it and lands at the
        position, kept out of sessions; a rename touching an unfetched file is not applied at all.
        Real host: the opt-in `remote_language_server_on_a_real_host` ran rust-analyzer on the
        loopback host. Going to the definition of a function in a file never opened landed in that
        file, fetched, and closing the workspace stopped the server. The restart after an outage
        is covered by the gate below.
- [x] Port forwarding on loopback (`robotou_remote::forward`).
  - [x] Rules `8080`, `8080:3000`, `8080:db:5432` (host names checked). Each is one
        `ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:<local>:<host>:<remote>` with the usual
        non-interactive options; never another bind address.
  - [x] Conflict detection: the local port is bound as a check first, and a port in use is
        refused with that reason. A refused forward (`cannot listen`, `administratively
        prohibited`, …) stops and says why. A lost one (exit 255 for another reason, or killed by
        a signal) starts again
        with the connection backoff, one process at a time, and only if the port is still free.
        It counts as up after staying up for a second.
  - [x] Approved rules: `forwards = [...]` in a profile, validated (ports, no local port twice),
        are started when its workspace opens. `/remote forward`, `/remote unforward` and
        `/remote forwards` manage them; all stop on close, disconnect or another host. The status
        line shows `forwards up/total`.
  - [x] Tests: rules; loopback-only arguments; a held port refused; a fake ssh lost once comes
        back with one restart; a refused one stops with the reason. App: commands, the taken
        port, duplicates, profile forwards at open, stop on disconnect. Container
        (`tests/sshd.rs`): a forward to alpha's own port 22 carries the SSH banner, holds the
        loopback port while up, and frees it when stopped.

- [x] Gate run on the real loopback host
      (`offline_forwarding_and_language_servers_survive_an_outage_on_a_real_host`, opt-in,
      `ROBOTOU_TEST_SSH_HOST`). The app's `ssh` options now live in one place
      (`RemoteState::ssh`), which files, terminals, language servers and forwards share, so the
      test can give all of them its own config (`ssh -F`). That config's host alias connects
      through `nc` unless a flag file exists. The outage is the flag plus ending the proxies
      under this test's `ssh` processes, so each `ssh` loses its connection as on a dropped
      network. Host keys are checked as usual; the user's SSH setup is not touched. Passed 3 of
      3 runs:
  - a profile forward carries the host's SSH banner; rust-analyzer runs on the host; a save
    reaches the host;
  - during the outage, a save is kept and shown as `1 not on host`, the host does not have it,
    the forward waits and nothing answers on its port, and the language server ends;
  - when the host is back, the queued save reaches it by itself, the forward is up again and
    carries the banner, rust-analyzer runs again, and the copy is on the host;
  - an edit saved while the host is down, then quit: a new app started while it is still down
    opens the workspace once the host is back and sends the edit;
  - a file changed on the host meanwhile: the save says `NOT saved to the host`, the host's text
    stays, and `/remote diff` shows both sides.
  - Found by the gate: an `ssh` sent SIGTERM exits with 0 and is rightly treated as stopped, so
    the first outage method (killing `ssh`) did not model a dropped network. Fixed in the test.
    A forward whose `ssh` dies from a signal (code `None`) now counts as lost too.

## M7.6 — Optional robotou server

**Deferred** (2026-12-01, the user's decision). The lightweight mode (system OpenSSH, SFTP,
tmux) passes every gate through M7.5, so a server deployed to hosts is not needed yet. Reasons
to pick it up later: remote content search or file watching that is too slow over SFTP, or
services that must outlive the SSH connection beyond what tmux gives. Until then nothing is
deployed to hosts; `robotou-protocol` and `robotou-server` stay unbuilt.

## M7.7 — Advanced development and final QA

**Gate met** (2026-12-01). Gate: supported debug workflows verified, known limitations
documented, no regressions in local or lightweight remote development.

Gate evidence:

- Debug workflows: gdb's DAP adapter, locally and on a remote host. Breakpoints from the
  gutter, pause, stack, variables, step over/in/out, continue, stop, output, a file fetched when
  stepping into it. Tests: the crate and the app against real gdb (here 16.3, CI 17.1), and the
  real-host test (`remote_debugging_on_a_real_host`).
- No regressions, all on main after the last M7.7 change:
  - workspace tests: 819 passed;
  - CI: all 8 jobs green, including Windows, macOS acceptance, the SSH containers, and gdb on
    Linux;
  - opt-in on the loopback host: `pty_ssh` 5/5; the MVP gate, the remote LSP test, the M7.5
    outage gate, remote debugging, and the performance checks, 7/7 with the app's gdb test;
  - the gdb crate test; the terminal smoke test 2/2; SFTP and backend against a local
    `sftp-server` 16/16; the long-running check, 150 outage cycles without leaks.
  - Not run here: pyright's real-server test, since pyright is not installed on this machine.
    It passed in all three acceptance jobs.

Known limitations (M7 as delivered):

- The later host-server work removed the remote-debug outage limitation: gdb is kept by the
  host's robotou server and the same DAP stream resumes after reconnecting. It still does not
  survive a restart of robotou or of that server; an unattended detached process expires after
  two hours.
- Remote development over a real SSH connection is verified from Linux clients only; Windows
  and macOS clients are covered by fake-host tests and the real `ssh` client check.
- Only gdb (14+) is supported as a debugger; no lldb-dap yet.
- Timings were measured on a loopback host; a distant host adds its round trips (no latency
  simulation without shaping the network).
- Remote content search and file watching go through the shell and SFTP; the optional server
  that would speed them up (M7.6) is deferred. Mosh, containers and WSL are assessed, not
  built.
- The agent's remote tools were verified by calling them directly; a run with a real model
  provider is still open (backlog RM-04, needs a key).

Plan:

- [x] Debugging over the Debug Adapter Protocol, with GDB's own adapter (`gdb -i dap`, GDB 14+)
      as the first supported one. It speaks DAP over stdio, so it runs locally or through the
      host's robotou server in a remote workspace, with source paths mapped between the cache and
      the host. No adapter has to be installed beyond gdb.
  - [x] A DAP client and session (`robotou-dap`). `DapClient` runs the adapter on its own
        threads (framing shared with the LSP crate), maps paths with the LSP crate's `UriMap`
        when given one, refuses reverse requests (`runInTerminal`), and keeps the adapter's last
        stderr to say why it ended. `Session` follows the protocol's order (`initialize`,
        `launch`, breakpoints after `initialized`, then `configurationDone`). On a stop it asks
        for the stack, the selected frame's scopes and their variables (expensive scopes on
        demand); variables expand and collapse; answers about an earlier stop are dropped. A
        step or continue counts as running at once (gdb sends no `continued`), and one that
        fails leaves the program stopped where it was. Ending the adapter happens off the UI
        thread.
  - [x] Tests: a fake adapter over in-memory pipes (`testing` feature). Covered: protocol order,
        stops with stack and variables, step and continue to the end with the exit code and
        output, expand/collapse and expensive scopes, another frame, a failed step,
        breakpoints changed while running, paths mapped both ways, an adapter that cannot
        start or exits at once (its stderr is the reason). Real gdb (`tests/gdb.rs`, opt-in;
        CI installs gdb on Linux and runs it): a Rust program built with debug info stops at
        a breakpoint in `add` with `a = 2`, `b = 3`, steps forward, shows `x = 2` in
        `main`'s frame, and runs to exit code 0 with its output.
  - [x] A debug pane and commands; breakpoints in the editor gutter; the stopped line shown.
    - `robotou-core` carries the data only (`DebugMarks` for editors, `DebugView` for the pane,
      `PaneKind::Debug`), so panes do not depend on the debugger crate. The app owns the session
      and the breakpoints (kept between runs) and broadcasts marks and view only when they
      change.
    - `/debug <program> [args…]` (relative to the project), F5 continue or run the last program
      again, F10/F11/Shift+F11 step, Shift+F5 stop, F9 breakpoint on the cursor line,
      `/debug pause`, `/debug open`. Debug commands do not ask to leave the focused editor.
    - Gutter: `▶` (and a tint) on the paused line, `●` for a breakpoint gdb confirmed, `○`
      before that. A pause opens the editor at its line. The pane lists the status, the stack,
      the selected frame's variables (Enter: frame, expand, load), breakpoints (Enter opens) and
      the last output lines.
    - Register scopes load on demand: gdb does not mark them costly, and they pushed everything
      else out of the pane in the real-gdb run.
    - Tests: F9 marks, usage and missing-program notices, a whole run with the fake adapter
      (pause, step, continue, expand, end, F5 again, Shift+F5), a breakpoint set while running,
      Enter in the pane, an adapter that cannot start. Real gdb in the app (opt-in, run in CI on
      Linux): F9, `/debug prog`, the pause in the gutter and the pane (`a = 2`, `b = 3`, both
      frames), a step, and the end with the program's output.
  - [x] Remote: the adapter on the host, paths mapped, sources fetched on demand.
    - In a remote workspace `/debug` asks the host's robotou server to run `gdb -q -i dap` under
      the login shell, with the cache↔host `UriMap`. The program and cwd are given as cache paths
      and mapped; the program is only on the host, so it is not checked locally (gdb says when it
      is missing). Closing the workspace stops the session and forgets the host program for F5.
    - `UriMap` now also converts separators in plain paths when the local one is `\`, so a
      Windows cache path reaches the host as `/home/…/src/a.rs` and comes back with
      backslashes (DAP uses plain paths; URIs were already fine).
    - The server keeps gdb independently of the connection, retains unconfirmed positioned
      stdout and stderr with backpressure, and suppresses repeated positioned input. A reconnect
      takes over the same process and DAP state; an older server falls back to the original
      non-resumable stream. The Debug pane waits during an outage, refuses controls except Stop,
      and sends breakpoint changes after reconnecting.
    - Tests: fake host and adapter: the command line, host paths in `launch` and
      `setBreakpoints`, the pause back on the cached copy, close stops it, F5 then does not
      start the host program. Real host (opt-in `remote_debugging_on_a_real_host`, 3/3 on the
      loopback host): a two-file Rust program built on the host; a breakpoint set in the cached
      `main.rs` paused at line 5 with `▶` in the gutter; stepping into `other::add` fetched
      `other.rs` (never opened) and showed `▶` at its line 2 with `a = 2`; continuing ended
      with exit code 0 and "sum is 5"; no gdb left on the host.
- [x] Mosh: assess as an optional terminal transport (findings only).
  - What it would add: local echo and roaming (a changed client address) for the terminal,
    over UDP. What it would not: files, git, language servers, the debugger and forwards
    still need SSH, so it would be a second connection beside it.
  - Costs: `mosh-server` on every host and UDP ports (60000–61000 by default) open through
    firewalls, which many hosts do not allow. It also keeps its own screen state, which
    fights tmux's (scrollback is tmux's job here).
  - What robotou already has: the terminal runs in tmux on the host and reattaches by itself
    after a drop (M7.3, `Relaunch`), so work survives outages; only typing latency on a slow
    link is not helped.
  - Recommendation: not now. If wanted later, it fits as another terminal command (the remote
    terminal is already just a command line for the terminal pane: `mosh <host> -- tmux
    new-session -A …`) behind a profile option, with no change to the other channels. Not
    tested: mosh is not installed here.
- [x] Containers, WSL and other architectures: assess (findings only).
  - Seams that exist: commands go through the `Transport` trait (one quoted command line, a
    timeout, cancel); files go through the SFTP client over the stdio of whatever command
    starts `sftp-server` (`Sftp::spawn(Command)`); terminals, language servers and the
    debugger are command lines. The tests already run the SFTP client and `RemoteBackend`
    against a local `sftp-server` with no SSH at all (`ROBOTOU_TEST_SFTP_SERVER`), which is
    what a container backend would do.
  - Containers: a transport built on `docker exec -i <container> sh -c …` (or `podman`), and
    files via `docker exec -i <container> <sftp-server>`, would reuse everything above when
    the image has an `sftp-server`; otherwise one would have to be copied in, which is the
    deployment M7.6 deferred. A container reached over SSH already works today as any host.
  - WSL (Windows clients): `wsl.exe -d <distro> -- …` in place of `ssh <host> --`; paths in
    the distro are POSIX, which the cache↔host map already handles, separators included. SSH
    into WSL already works as any host. Not tested: no Windows client here.
  - Other architectures: lightweight mode deploys nothing, so the host's architecture only
    matters for what the host itself runs (sh, sftp-server, tmux, git, gdb, the language
    servers), and the probe already reports it (`uname -m`). gdb's DAP mode is the same on
    aarch64. Only the deferred M7.6 server would need per-architecture builds.
  - Recommendation: do not expand now (the plan: not before core behavior is stable). The
    first step, when asked for, is a container transport behind the `Transport` trait plus an
    `sftp-server` command; WSL next, as the same shape. Not tested: Docker, Podman and WSL are
    not on this machine.
- [x] Hardening: performance, security, cross-platform and long-running regression checks.
  - Security review:
    - No `StrictHostKeyChecking` override anywhere but the CI containers' own `yes`. Every
      `ssh` argument list (commands, SFTP, terminals, forwards, LSP, debugger) goes through
      `common_args`: `BatchMode=yes`, `-a` (no agent forwarding), `-x`, keep-alives. Forwards
      bind `127.0.0.1` only. Destinations are checked before use (no leading `-`, spaces or
      control characters).
    - Remote shell commands quote every path and argument with `sh_quote`/`sh_command`, which
      are tested against a real `sh`. DAP reverse requests (`runInTerminal`) are refused.
    - Saves on the host go through a temporary file created exclusively (a file someone made
      first is not reused) with the original's permissions from the start, then a rename.
    - Credentials: the agent's key comes from the environment only and its `Debug` is
      redacted (tested); no log line carries keys, headers or command arguments.
    - **Found and fixed:** the remote cache (copies of the hosts' files, secrets included)
      was created with the umask, `0775` on the test machine. `<data>/remote` is now made
      `0700`, and tightened if it already exists (Unix; the Windows per-user data directory
      is private already).
  - Long-running (opt-in `a_long_running_remote_workspace_does_not_leak_on_a_real_host`):
    150 cycles of save → real outage (`FlakyLink`, now shared with the M7.5 gate) → save while
    down → host back, in 366 s on the loopback host. Every queued save reached the host and the
    forward carried the SSH banner after every outage. From cycle 1 to 150: file descriptors
    8 → 8, threads 6 → 6, `ssh` processes 2 → 2, memory 24.5 → 25.2 MB (the edited file and its
    undo history grew by 300 lines).
  - Performance (opt-in `remote_performance_on_a_real_host` and
    `local_editor_performance_on_a_large_file`, limits generous on purpose), loopback host,
    debug build (release in brackets):

    | Operation | Time |
    | --- | --- |
    | Connect and open the workspace | 145 ms (166 ms) |
    | List a 2001-file project (go to file) | 161 ms (164 ms) |
    | Open a 5 MB file | 116 ms (50 ms) |
    | Save it (conflict check, temp file, rename) | 112 ms (83 ms) |
    | A key and a full redraw in it | 6.1 ms (0.6 ms) |
    | Open a 100 000-line local file | 98 ms (12 ms) |
    | A key and a full redraw in it | 6.8 ms (0.45 ms) |

    A distant host adds its round trips; latency could not be simulated without shaping the
    network, which the plan rules out.
  - Cross-platform: CI runs every test on Linux and Windows and the acceptance tests (real
    language servers, terminal smoke, real `ssh`) on Linux, Windows and macOS, plus gdb on
    Linux. Known limitation: remote development over a real SSH connection has been verified
    from a Linux client only (containers and the loopback host); Windows and macOS clients are
    covered by the fake-host tests and the real `ssh` client check, not by a real host.
