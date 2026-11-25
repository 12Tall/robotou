# Milestone 1: workspace shell

Source of truth for the design: the "Robotou: architecture and roadmap" doc and the HTML demo.
This file is the build spec for milestone 1. It merges roadmap items M0 (foundations), M1 (workspace
shell) and the first slices of M2 (terminal) and M3 (editor), so the result is usable day to day.

## Done when

- `robotou` opens a full-screen workspace with tabs **code, sql, web, settings** (office exists but is hidden).
- The code tab shows docked panels: **files** (left, top), **git** (left, under files), **terminal**
  (bottom of the center column), **agent** (right). Each can be shown or hidden; visibility is per tab.
- The center area holds a split tree of panes. You can split right/down, close, move focus, and resize
  from the keyboard.
- You can open a file from the files tree, edit it, save it, undo/redo.
- The terminal panel runs a real shell (bash/zsh on Linux, PowerShell/cmd on Windows) with several
  sub-tabs.
- Esc opens the which-key menu; Esc then `/` opens the command line with completion and history;
  Ctrl+Shift+A (fallback Alt+A) opens the fuzzy command palette.
- Quit with Ctrl+Q and run again: tabs, splits, open files with cursor positions, panel visibility and
  terminal working directories come back.
- `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` pass on Linux and Windows CI.

Out of scope for M1 (later milestones): mouse dragging and clicks, syntax highlighting, LSP, real git
data (git panel shows a placeholder, or `git status --short` output if cheap), agent, SQL, browser, office,
plugins, kitty keyboard protocol detection beyond the Alt fallbacks.

## Crates

```
Cargo.toml                 virtual workspace, [workspace.dependencies] pins versions
crates/robotou-core        pane API, layout tree, commands, keymap, config, session model (no terminal IO)
crates/robotou-editor      text editor pane (ropey)
crates/robotou-files       project tree pane (ignore crate)
crates/robotou-term        terminal pane (portable-pty + vt100), with sub-tabs
crates/robotou             the binary: app state, main loop, rendering, menus, command line, palette
```

Dependency direction: pane crates depend on `robotou-core` only. Only the `robotou` binary knows every pane type.
Use `ratatui` 0.30 and its re-exported `ratatui::crossterm` (do not add crossterm separately).
Other crates: ropey 1.6, portable-pty 0.9, vt100 0.18, ignore 0.4, directories 6, serde + serde_json,
toml, anyhow, thiserror, tracing, tracing-appender, unicode-width, nucleo-matcher 0.3, insta (dev).

## Core concepts (robotou-core)

- `PaneId(u64)`, `PaneKind { Editor, Files, Git, Terminal, Agent, Placeholder(String) }`.
- `trait Pane`:
  - `kind()`, `title() -> String`, `render(&mut self, area: Rect, buf: &mut Buffer, focused: bool)`
  - `handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled` (`Handled::Yes | No`)
  - `handle_event(&mut self, ev: &PaneEvent, ctx: &mut Ctx)`; `PaneEvent::SubTab(i32)`, `NewSubTab`, `CloseSubTab`
  - `commands(&self) -> Vec<CommandSpec>` (pane-local commands, shown first in menus)
  - `menu(&self) -> Vec<MenuItem>` (context group in the Esc menu; default empty)
  - `hints(&self) -> Vec<(String, String)>` (key, label) for the hint line
  - `save_state(&self) -> serde_json::Value`; `tick(&mut self) -> bool` (true = needs redraw)
  - `wants_esc(&self) -> bool` (true when the pane has something to cancel, e.g. a selection)
- `Ctx` collects requests from a pane: `run(CommandId, args)`, `notify(String)`, `open_file(PathBuf)`.
- `Layout` (center only): `enum Layout { Leaf(PaneId), Split { dir, ratio: f32, a, b } }` with
  `split(target, dir, new)`, `remove(id)`, `rects(area) -> Vec<(PaneId, Rect)>`, `neighbor(id, dir, area)`,
  `resize(id, dir, delta)` (ratio clamped 0.1..0.9). Serde-serialisable.
- `Tab { name, hidden, layout, focus, docks: DockVisibility }`, `DockVisibility { files, git, terminal, agent }`.
- `Workspace { tabs, active, docks sizes }`: next/prev visible tab, active tab, tab numbering skipping hidden.
- Commands: `CommandId(&'static str)`-like string ids (`tab.next`, `pane.split_right`, `panel.toggle_files`,
  `editor.save`, ...). `CommandSpec { id, title, slash: Option<&str>, hint: bool }`.
  `CommandRegistry` with register/lookup/fuzzy-list.
- Keymap: chord parser (`"ctrl+shift+a"`, `"alt+pageup"`, `"alt+1"`, `"f1"`, `"ctrl+alt+\\"`),
  `Keymap { bindings: Vec<(Chord, CommandId, Option<When>)> }` with built-in JetBrains defaults and a
  user override from `<config_dir>/robotou/keymap.toml`. `When` = pane kind context (`editor`, `terminal`, ...).
- Session model: `SessionFile { version, tabs, active, panes: Vec<(PaneId, PaneKind, serde_json::Value)>,
  docks }`. Path via `directories::ProjectDirs` -> `data_dir/sessions/<name>.json`.

## Keys (defaults)

| Key | Command |
| --- | --- |
| Alt+PgUp / Alt+PgDn, Ctrl+PgUp / Ctrl+PgDn | previous / next workspace tab |
| Alt+1 … Alt+9 | focus pane by the number in its header (docks are numbered too) |
| Alt+← / Alt+→ | previous / next sub-tab in the focused pane |
| Alt+T / Alt+W | new / close sub-tab in the focused pane |
| Alt+Shift+arrows (also Ctrl+Alt+arrows) | move focus by direction |
| Ctrl+Alt+Shift+arrows | resize the focused split |
| Ctrl+Alt+\\ / Ctrl+Alt+- | split right / split down |
| Ctrl+F4 | close pane (on a dock: hide it) |
| Alt+F12 | toggle terminal panel |
| Ctrl+Shift+A, fallback Alt+A | command palette |
| Ctrl+Shift+N, fallback Alt+N | go to file (fuzzy over the project) |
| Ctrl+Alt+S | save session |
| Ctrl+Q | save session and quit |
| Esc | which-key menu (when the focused pane has nothing to cancel) |
| Esc then / | command line |

Esc menu entries: context group from the focused pane, then global:
`/` command line, `f g t a` toggle files/git/terminal/agent, `1-9` focus pane, `h j k l` focus by direction,
`s v` split down/right, `z` zoom, `w` close, `[ ]` previous/next tab, `?` all keys, `q` quit. Unmapped key
closes the menu and goes to the pane.

Command line slash commands (M1): `/open <path>`, `/split`, `/vsplit`, `/close`, `/files`, `/git`, `/term`,
`/agent`, `/tab <name>`, `/new [name]` (terminal sub-tab), `/run <cmd>` (types the command into the
terminal), `/save [session]`, `/load <session>`, `/quit`, `/keys`. Tab completes, Up/Down recall history.

Editor keys: arrows, Home/End, PgUp/PgDn, Ctrl+Home/End, Shift+movement selects, Ctrl+C/X/V (internal
clipboard, arboard later), Ctrl+Z / Ctrl+Shift+Z (fallback Ctrl+Y is delete line, so redo also on Alt+Shift+Z),
Ctrl+S save, Ctrl+D duplicate line, Ctrl+Y delete line, Ctrl+/ toggle `//` comment, Tab inserts 4 spaces.
Sub-tabs = open files (Alt+←/→).

## Screen

```
┌ tab bar: [1 code] [2 sql] [3 web] [4 settings]          ▣files ▣git ▣term ▣agent ┐
│ files (1)   │ center split tree: editor(s) / placeholders        │ agent (n)     │
│             │                                                    │               │
│─ git (2) ───│────────────────────────────────────────────────────│               │
│             │ terminal (n): [bash] [build] sub-tabs              │               │
├ status: tab · focused pane · file · cursor · notifications ──────────────────────┤
└ hints: Esc menu · Esc / commands · <focused pane's top keys>                      ┘
```
Unfocused panes are drawn with dim borders; the focused one uses an accent colour. Hidden docks collapse.

## Main loop

Single-threaded UI loop in the binary: `event::poll(50ms)` for input, then `tick()` every pane (terminal
reader threads write into an `Arc<Mutex<vt100::Parser>>` and set a dirty flag), redraw when something
changed. A panic hook restores the terminal before printing the panic. Logging goes to
`data_dir/logs/robotou.log` with tracing-appender, never stdout. Async (tokio) arrives with the agent and LSP.

## Tests

- core: layout split/remove/rects/neighbor/resize, keymap chord parsing and lookup with `when`,
  command line parsing, session JSON round-trip.
- editor: insert/delete/newline, undo/redo, duplicate/delete line, toggle comment, save to a temp file.
- files: tree lists a temp dir, hides `.gitignore`d entries, expands lazily.
- app: render the default workspace into `ratatui::backend::TestBackend` (100x30) and snapshot with insta;
  key-sequence tests (Alt+PgDn switches tab, Esc / opens the command line, `/split` adds a pane).
- term: spawning a shell is not run in CI by default except a smoke test behind `#[cfg(unix)]` that runs
  `echo hi` and sees `hi` in the vt100 screen within 5 s.

## Build order (one commit each, all checks green after each)

1. Workspace + `robotou-core` with unit tests.
2. Binary: terminal setup, loop, tabs, docks with placeholder panes, split tree, focus keys, Esc menu,
   command line, palette, status/hint lines, session save/restore. Snapshot tests.
3. `robotou-editor` and `robotou-files`, wired in (open from tree, `/open`, go to file).
4. `robotou-term` with sub-tabs, wired into the terminal dock.
