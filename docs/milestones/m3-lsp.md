# Milestone 3: smart editor via LSP

Roadmap item M4 ("Smart editor via LSP"). Builds on milestones 1 and 2.

## Done when

- Opening a Rust, Python, TypeScript/JavaScript, C/C++, Go or TOML file starts the right language
  server for that project root, if it is installed. If it is missing, the status line shows that once and
  the editor works as before.
- Diagnostics: errors and warnings are underlined (red / yellow), marked in the gutter, listed in a
  **Problems** view (a new sub-tab of the git dock is wrong; use a center pane opened with `/problems`
  or Alt+6), and the message under the cursor shows in the status line. F2 / Shift+F2 jump to the next or
  previous problem (JetBrains).
- Completion: popup while typing after an identifier character or a trigger character, and with
  Ctrl+Space. Up/Down select, Enter/Tab accept (text edits applied properly, including `textEdit`
  ranges), Esc closes. Items show kind and detail.
- Hover: Ctrl+Q shows documentation in a popup (JetBrains "Quick documentation"); Esc closes.
  Note: Ctrl+Q is currently "quit". Move quit to Ctrl+Shift+Q with fallback Alt+Q and `/quit`, and
  keep Ctrl+Q as quit when the focused pane is not an editor.
- Go to definition: Ctrl+B (and Ctrl+click). Jumps across files, pushing the old position on a jump
  list; Ctrl+Alt+Left goes back, Ctrl+Alt+Right forward.
- Find usages: Alt+F7 opens a **Usages** list (center pane, same list widget as Problems); Enter jumps.
- Rename: Shift+F6 opens a prompt with the current name; applies the `WorkspaceEdit` to open buffers and
  files on disk (opening them as buffers so the user can review and undo, and saves nothing on its own).
- Format: Ctrl+Alt+L formats the buffer (or selection with rangeFormatting when supported).
- Code actions: Alt+Enter lists actions for the cursor / diagnostics; Enter applies the edit or runs the
  command via `workspace/executeCommand`.
- Signature help popup after `(` and `,` when the server supports it.
- `:robotou doctor` equivalent: `/lsp` shows running servers, their status, and the last error.
  `/lsp restart` restarts the server for the current file.
- Works on Linux and Windows; CI green.

## Design

- New crate `robotou-lsp` (deps: robotou-core, lsp-types 0.97, serde, serde_json, url, tracing, anyhow).
  No tokio yet: one reader thread and one writer thread per server, JSON-RPC framing
  (`Content-Length` headers) generic over `Read`/`Write` so tests can use in-memory pipes and a fake
  server. Responses and notifications arrive at the UI thread through an mpsc channel, polled in `tick`.
- `LspManager` (owned by the app, not a pane): config of servers, `(language, root) -> Client`, root
  detection by marker files (`Cargo.toml`, `pyproject.toml`/`setup.py`, `package.json`/`tsconfig.json`,
  `compile_commands.json`/`CMakeLists.txt`, `go.mod`), falling back to the files root.
- Default servers (overridable in `config.toml` under `[lsp.<language>] command = [...]`):
  rust-analyzer, pyright-langserver --stdio, typescript-language-server --stdio, clangd, gopls,
  taplo lsp stdio.
- Document sync: `didOpen` on open, incremental `didChange` (fall back to full sync if the server says
  so), `didSave`, `didClose`. Positions use UTF-16 code units unless the server picks `utf-8` via
  `positionEncoding` (offer both). Conversions live in one tested module.
- Requests carry the buffer version; replies for an older version are dropped.
- Editor ↔ LSP talk through core types only: the editor emits `Request::Lsp(LspCall)` through Ctx and
  receives `PaneEvent::Lsp(LspReply)`; the app routes between the manager and the right editor pane.
  The editor crate does not depend on robotou-lsp.
- Edits from the server (completion text edits, rename, format, code actions) go through the editor's
  normal edit path, so each one is a single undo step.

## Build order (one commit each, all checks green)

1. `robotou-lsp`: framing, client, manager, root detection, config, position conversions, document sync.
   Fake-server tests. An `#[ignore]` integration test against pyright-langserver if on PATH.
2. Editor + app: diagnostics (underline, gutter, Problems pane, F2), hover, go to definition with jump
   list, find usages pane, `/lsp`, quit key change.
3. Editor + app: completion, signature help, rename, format, code actions; smoke run with pyright.
