# M9 — Plugins (proposal)

Status: **design decided by the user (2026-12-06)**: all five questions as recommended (see
"Decided with the user" at the end). Being built step by step: M9-2 is built (#180); see "As
built" below for where it differs from this sketch. Follows the roadmap
item "Plugin system: define extension API and permissions before implementation".

## Why

Everything robotou does today is built in: its commands, its panes, the agent's tools. What can be
changed without a new build is configuration: language servers (`[lsp.<language>]`), agent
providers (`[providers.<name>]`), hosts and keys. Things people ask of an editor that robotou has no
place for:

- a command of their own (format this file with our tool, open the ticket named in the branch,
  deploy, run this check), in the palette, on a key, with its output shown;
- tools for the agent that know their own systems (the issue tracker, the database schema, the
  CI logs), which is also what MCP servers offer to other agents;
- reacting to what happens (a file saved, files changed, a workspace opened): lint on save,
  regenerate on change.

## What a plugin can do (v1)

| It can | Through |
| --- | --- |
| Add **commands**: palette, `/name`, a key in `keymap.toml`, menus | it declares them; robotou runs them by asking it |
| **Show** text: a notice, a read-only text tab (markdown or plain), a list to pick from | requests to robotou |
| **Read** the workspace's files, here or on the host, with the workspace's rules | requests to robotou (the same backend as the files tree) |
| **Change** files: open one, insert or replace text in the editor (one undo step), write a file | requests to robotou, with permission |
| **Run** a program in the workspace (locally, or on the host through its server) | requests to robotou, with permission |
| Give the **agent tools** | it declares them; the agent calls them like its own |
| **Hear** events: file saved, files changed (the watch), workspace opened or closed | notifications it subscribes to |

Not in v1: panes of their own (drawing and keys), changing how the editor draws, language
features (that stays the language servers' job).

## How: a plugin is a program robotou talks to

Recommended: **a plugin is a program, started by robotou, speaking JSON-RPC 2.0 over its standard
input and output**, as language servers already do (`robotou-lsp`) and as MCP servers do. Any
language works; a plugin that crashes or hangs is stopped and restarted without taking robotou
with it; no ABI to keep stable.

The alternatives, and why not first:

| Way | For | Against |
| --- | --- | --- |
| A program over stdio (recommended) | any language; isolated crashes; the LSP and MCP pattern; robotou already runs such programs | it runs **as you**: it can do anything you can, whatever robotou allows it (see Permissions) |
| WebAssembly (wasmtime) | a real sandbox: it can do only what robotou hands it | a large dependency; authors need a wasm toolchain; slower to start; host calls to design for every need |
| An embedded script language (Lua, Rhai) | small, quick to write | runs inside robotou (a loop or a panic takes robotou with it); one language |
| Native libraries (`.so`, `.dll`) | fast | unsafe, Rust has no stable ABI, a crash is robotou's crash; no |

A WebAssembly host can be added later behind the same protocol (the same requests, called as
functions), for plugins that must be sandboxed.

### MCP

The agent's tools part is what MCP already standardises. Recommended: robotou's agent also
**accepts MCP servers** (stdio) as tool providers, configured like a plugin with only
`[mcp.<name>] command = [...]`. A robotou plugin's tools use the same shape as MCP's
`tools/list` and `tools/call`, so one program can be both.

## A plugin on disk

```
~/.config/robotou/plugins/ticket/
  plugin.toml
  ticket.py           # or a binary, anything runnable
```

```toml
name = "ticket"
version = "0.1.0"
description = "Open the ticket named in the branch"
command = ["python3", "ticket.py"]

# What it asks for; robotou asks you once before it runs (see Permissions).
permissions = ["read-files", "run:git", "network"]

# When it starts: on its first command (default), or on these events.
start = ["command"]
```

Its settings come from `config.toml`, `[plugins.ticket]`, and are handed to it when it starts.
`plugin list`, `plugin enable <name>`, `plugin disable <name>`, `plugin reload <name>` and a
Plugins section in Settings manage them; its log is `<data>/logs/plugins/<name>.log`. No
marketplace or download in v1: a plugin is a folder you put there (or a git clone).

## The protocol (sketch)

robotou → plugin:

- `initialize { robotou_version, workspace: { root, remote: host?, windows }, settings }` →
  `{ commands: [{ id, title, args? }], tools: [{ name, description, input_schema }], events: [...] }`
- `command/run { id, args }` → `{}` or an error
- `tool/call { name, input }` → `{ content }` (MCP's shape)
- notifications: `event/saved { path }`, `event/changed { paths | all }`,
  `event/workspace { opened | closed }`
- `shutdown`

plugin → robotou (each refused without its permission):

- `ui/notify { text }`, `ui/show { title, text, markdown? }`, `ui/pick { title, items }` → choice
- `files/read { path }`, `files/list { dir }`, `files/search { pattern }`
- `editor/open { path, line? }`, `editor/active` → `{ path, selection, text? }`,
  `editor/edit { path, range, text }`, `files/write { path, text }`
- `process/run { argv, cwd? }` → `{ code, stdout, stderr }` (in the workspace: on the host in a
  remote one, through its server)

Paths are the workspace's (relative to its root), so a plugin works the same in a local and a
remote workspace without knowing which.

## Permissions

What a plugin asks for in `plugin.toml` is shown when you enable it, and robotou asks twice, as
for `remote server install`; a change of what it asks for asks again.

| Permission | Lets it |
| --- | --- |
| (none) | add commands and tools, show text, hear events |
| `read-files` | read the workspace's files through robotou |
| `write-files` | change files and the editor's text |
| `run` or `run:<program>` | run programs in the workspace through robotou |
| `network` | nothing robotou checks: a statement, shown to you |

**The honest limit:** these gate what robotou does for the plugin, in particular on a remote host,
where the plugin itself does not run. On this machine the plugin is a program running as you: it
can read and write your files and reach the network on its own, permissions or not. They are a
statement of intent and a guard against mistakes, not a sandbox. Only a WebAssembly plugin would be
held to them. The plugin page should say so in those words.

`run:<program>` is no tighter than the program: many can start others (`git -c alias.x='!…' x`,
`make`, `python`). It keeps a plugin to one program by mistake, not by malice; grant it on a host as
you would grant `run`.

## Where plugins run in a remote workspace

Recommended: **on this machine**, always; what they read, change and run on the host goes through
robotou (and so through the host's server). A plugin needs nothing installed on the host, works
the same for local and remote workspaces, and cannot touch the host beyond its permissions.
(Running plugins on the host, beside the files, is possible later through the server's `spawn`.)

## Plan

| Step | Done when |
| --- | --- |
| M9-1 | this design, decided with the user |
| M9-2 | plugin folders, `plugin.toml`, enable/disable with the permission question, start/stop/restart with back-off and logs; `initialize`; commands in the palette, `/name` and keys; `ui/notify`, `ui/show` |
| M9-3 | the agent: plugin tools and MCP servers (`[mcp.<name>]`) as tools, with the agent's usual confirmation for tools that change things |
| M9-4 | files, editor and process requests with their permissions, in local and remote workspaces; events (`saved`, `changed`, `workspace`) |
| M9-5 | Settings' Plugins section, `ui/pick`, a sample plugin in `examples/plugins/` (Python), docs; acceptance with the sample in a local and a remote workspace |

## As built

- **M9-2 (#180)**: crate `robotou-plugin` (manifest, discovery, grants in `<data>/plugins.json`,
  the running program with its log and back-off) and the app's `plugin list|enable|disable|reload`.
  Two changes from the sketch: a plugin's **commands are declared in `plugin.toml`**
  (`[[commands]] id, title, args`), not returned by `initialize`, so they are in the palette
  without starting it, and it starts on its first command; and messages are **one JSON object
  per line** (MCP's stdio framing), not LSP's `Content-Length` headers. `initialize` is
  answered with `{}`. Requests of later steps are answered with an error until built.
  Documented in usage.md ("Plugins").
- **M9-3**: agent tools. A plugin declares its tools in `plugin.toml` (`[[tools]] name,
  description, input_schema`); the agent sees them as `plugin__<plugin>__<tool>` once the plugin
  is enabled, and calling one starts it. MCP servers are `[mcp.<name>] command, env, enabled` of
  config.toml, started with robotou (in the workspace folder) through the same host as plugins:
  `initialize` (protocol `2025-06-18`), `notifications/initialized`, `tools/list` (again on
  `notifications/tools/list_changed`); their tools are `mcp__<name>__<tool>`. Both are called with
  `tools/call` and answer MCP's `{content, isError}` (text parts kept, others named). Every such
  tool needs the user's approval (a server's `readOnlyHint` is not trusted); the card shows who
  gives it and its arguments. They run on this machine in a remote workspace too. A call the
  program had not answered when it ended or was stopped is answered with an error. The schema
  check now knows `number` and `null` and leaves other types to the tool. Only stdio MCP servers.
- **M9-4**: requests and events. The requests are made with the agent's own tools under chat ids
  of their own, so local and remote workspaces share one path (reads fetch from the host, writes
  are saved there with the same conflict check). Differences from the sketch: `editor/edit {path,
  old, new}` replaces text that occurs once (as `edit_file`) rather than taking a range;
  `process/run {command}` takes a command line (run by `sh -c` / `cmd /c`, out of sight) rather
  than argv, and `run:<program>` allows that program alone on a line without shell operators;
  `editor/active` answers `{path, line, selection}`. A plugin hearing events starts on the first
  one, not with robotou. `ui/pick` comes with M9-5.
- **M9-5**: `ui/pick {title, items}` through the palette (a `plugin pick <choice>` command
  whose values are the items; closing the palette answers `{choice: null}`); Settings' Plugins
  section (a button for `plugin list`, and each `[mcp.<name>]` with its `enabled` switch and
  command); the sample `examples/plugins/todos` (Python, standard library only: a command that
  shows a page, one that reads the active file, an agent tool and the `saved` event). Acceptance:
  the sample runs in the tests where Python is found (CI included), and in the M8 gate on the
  real host, from the UI, finding a TODO in the host's files through its server.

## Decided with the user (2026-12-06)

| Question | Decision |
| --- | --- |
| Isolation | **Programs** speaking JSON-RPC over stdio; permissions are a guard, not a sandbox (said so in the docs). WebAssembly may come later behind the same protocol |
| MCP | **Yes**: the agent takes MCP servers (`[mcp.<name>]`) as tool providers (M9-3) |
| Scope of v1 | Commands, text views, files, editor edits, processes, agent tools and events; **no panes of their own** |
| Remote workspaces | Plugins run **on this machine** and reach the host through robotou |
| Distribution | **Folders** you put in place (or clone); no download or registry in v1 |
