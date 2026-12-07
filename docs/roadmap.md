# Roadmap and remaining work

This is the local status index. It reflects repository implementation and milestone notes, not a
synchronised GitHub issue list. “Implemented” does not imply production readiness or live-service
verification. Milestone numbers below are document numbers; early specs also reference a different,
original roadmap numbering.

## Implemented baseline

| Milestone | Scope | Spec |
| --- | --- | --- |
| M1 | Workspace shell, editor and terminal foundations | [M1](milestones/m1-workspace-shell.md) |
| M2 | Highlighting, find/replace, Git and mouse | [M2](milestones/m2-editor-git-mouse.md) |
| M3 | LSP-backed editing | [M3](milestones/m3-lsp.md) |
| M4 | Multi-provider Agent and approved tools | [M4](milestones/m4-agent.md) |
| M5 | Text browser and Agent web integration | [M5](milestones/m5-browser.md) |

Later changes supersede older historical specs: the editor now has visible file tabs; Ctrl+click
opens URLs rather than LSP definitions. LSP and Agent use worker threads, not an async-runtime migration.

## Next stage: SQL v1 and settings v1

See [M6: SQL v1 and settings v1](milestones/m6-sql-settings.md). Confirmed scope: local SQLite first,
settings apply on restart, SQL and settings delivered separately. SQL is merged with Linux/Windows
CI passing. Settings is merged with Linux/Windows CI passing. The user accepted both in real
terminals on 2026-12-07.

- [x] Agree on SQL v1 scope and acceptance criteria.
- [x] Replace the SQL placeholder with a database/query/results workflow.
- [x] Add SQL usage documentation, engine/pane/integration tests and UI snapshots.
- [x] Verify SQL with Linux real-PTY smoke and Linux/Windows CI ([merged run](https://github.com/12Tall/robotou/actions/runs/45969242185)).
- [x] Replace the settings placeholder with validated configuration editing.
- [x] Add settings documentation, deterministic tests and Linux real-PTY smoke.
- [x] Confirm Settings Linux/Windows CI for its submitted revision ([PR run](https://github.com/12Tall/robotou/actions/runs/45974272219), [merged run](https://github.com/12Tall/robotou/actions/runs/46240421797)).
- [x] Complete human visual/interactive terminal acceptance on Linux and Windows
      ([checklist](acceptance.md)).

## Next stage: M7 Remote Development

See [M7: Remote Development](milestones/m7-remote-development.md), the
[master plan](milestones/m7-remote-development-plan.md) and
[ADR 0001](architecture/adr-0001-remote-transport.md). M7 goes ahead of the open backlog items below.
Phase 0 and M7.1–M7.4 are done: the MVP. Over SSH you can open a project on a host, edit and
save its files (conflict-checked), use git, build and test, use a terminal that survives lost
connections, and let the agent work there. M7.5 is done too: offline edits survive restarts and
are sent when the host is back, language servers run on the host, and port forwards come back
after an outage. M7.6 is done: robotou's own server keeps terminals running across restarts and lost
connections, locally and on SSH hosts (Linux and Windows), installed on a host only when asked.
M7.7 is done: debugging with gdb
locally and on hosts, a security review, long-running and performance checks; known limitations
are listed in the M7 tracking document. M7 is complete.

Supported platforms are Linux (x86_64, arm64) and Windows (x86_64). macOS was dropped on
2026-12-05: no build, no CI, no `remote server install` to macOS hosts (they still connect, with
tmux).

## Next stage: M8 One server per host

Built (2026-12-06, #155–#170); see [M8](milestones/m8-host-server.md). A remote workspace talks
to the robotou server on its host over one SSH connection for files, search, watching, processes,
kept jobs, terminals and port forwards; the server is required on hosts (opening one without it,
or with an older one, offers to install or upgrade it), and Windows hosts get git and language
servers. The Sessions tab manages a workspace's terminals and jobs here and on the host.

## Next stage: M10 One architecture

Built (2026-12-07, #197–#209); see [M10](milestones/m10-local-server.md), also for what is left. Local
workspaces go through a robotou server on this machine, as remote ones do through their host's, and the
separate local code is removed. Its speed is measured on Linux and Windows.

## Follow-up backlog

### Existing feature completeness

- [x] Read LSP completion/signature trigger characters from server capabilities (#42).
- [x] Support completion snippet placeholders and navigation: fields, Tab/Shift+Tab, nested
      placeholders, choices, mirrors; only snippet items are parsed (plain `$` text stays).
- [x] Run and document real-server LSP acceptance: pyright diagnostics and rust-analyzer hover run in
      CI on Linux/Windows/macOS ([merged run](https://github.com/12Tall/robotou/actions/runs/46326330491)); see README "Local checks".
- [x] Verify configured Agent providers against real endpoints without committing credentials or logs.
      DeepSeek (`kind = "openai"`; `deepseek-flash` and `deepseek-v4-pro`) passed `live_providers`
      (see [acceptance](acceptance.md)) on 2026-12-07. The presets have not been run: no keys.
- [x] Record Linux/Windows/macOS interactive smoke tests: a scripted PTY run of the real binary (open,
      edit, save, quit) in CI ([merged run](https://github.com/12Tall/robotou/actions/runs/46326330491)). Human visual acceptance was done under M6.
- [x] Add a credential-store/keyring design: [ADR 0002](architecture/adr-0002-credential-store.md)
      `api_key_command` is implemented; the optional OS keyring is not.

### Deferred product areas

- [ ] ~~Office workspace~~: removed on 2026-12-05 (it was a hidden placeholder tab); an older
      session's office tab is dropped when it loads.
- [ ] ~~Chromium browser mode~~ (#76): removed on 2026-12-05 to focus on the terminal and the
      backend; the browser is text only (no JavaScript, no pixel view).
- [x] Plugin system: [M9](milestones/m9-plugins.md), decided with the user and built on 2026-12-06
      (#175, #180, #182, #184, #185): commands, files, editor, programs, events, and agent tools
      from plugins and MCP servers.

### Current limits to revisit only if needed

These are intentional limitations, not failed M5 acceptance criteria:

- Browser loads are serialised; cookies are ephemeral and separate from Agent requests.
- Restored POST history uses GET; request bodies are not persisted.
- Search extraction reads DuckDuckGo and Bing result pages; other engines give their external links
  without snippets.
- Git uses the CLI; a future gix backend is optional, not required for current functionality.

## Documentation and validation policy

Keep README, usage instructions and this index aligned with user-visible changes. Historical specs
retain their original goals, with notes for subsequent changes. The original architecture document
and HTML demo referenced by M1 are not included here; recover them or replace those references with
repository-owned specifications before relying on them for further scope.

For each milestone, run:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

Record ignored tests and any unavailable real-service/platform checks explicitly. No external
network or credentials should be required by the default test suite.
