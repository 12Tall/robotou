# Milestone 6: SQL v1 and settings v1

Status: **SQL and Settings merged and CI validated**. Both have local automated and Linux
real-PTY scripted smoke coverage. Human visual terminal acceptance remains outstanding. M6 as a
whole is not fully accepted.

## Confirmed scope

1. Local SQLite only; PostgreSQL/MySQL, remote credentials and TLS are deferred.
2. Settings apply on restart; saved values must be distinguished from active values.
3. Deliver SQL and settings as independently reviewable slices, SQL first.

## Engine slice

`crates/robotou-sql` uses bundled SQLite through rusqlite, so an external SQLite installation is not
required (building from source needs a C toolchain). The app's `panes/sql.rs` embeds the existing
editor and calls this engine; the engine itself has no UI dependencies.

- Existing-file opens default to read-only; writable mode is explicit. Creation uses a separate API
  that refuses existing paths. ATTACH/DETACH are denied; SQL cannot disable `query_only`.
- A dedicated worker opens connections and executes one request at a time. Cancellation uses a
  per-request token and SQLite's progress handler; close requests cancellation without joining the UI.
- SQLite parses single statements (including trigger bodies); parameters are not yet supported.
- Results retain at most 1,000 rows and approximately 4 MiB of cell/column payload, excluding allocator
  overhead. Text display is capped at 4,096 bytes per cell; blobs show their byte count, not contents.
  SQLite values/SQL/column counts also have limits; these are not a total process-memory guarantee.
- Read queries stop after detecting truncation; writable RETURNING statements are drained to completion.
  Cancellation is not undo: already completed writes can persist. Lock waits are capped at 250 ms.
- `/sql-tables` browses tables/views; Enter inspects columns without replacing the SQL draft.
- The SQL pane owns a pathless editor draft. F6 switches editor/results focus; Ctrl+Enter runs the
  selection or draft. Commands are registered globally, and SQL results scroll by row and column.
- Writable mode requires an Enter confirmation. Session restore keeps only path/draft, remains
  disconnected, and reconnects read-only on request. Old SQL placeholders upgrade automatically.
- V1 uses fixed-width result columns. Full-value inspection/export, SQL syntax highlighting and
  multiple simultaneous connections are not included in this slice.

Checked items below mean implemented with local automated coverage, not completed manual acceptance.

## SQL v1 scope

- Local SQLite file connections; no remote credentials or database server management.
- Connection selection, table/schema inspection, SQL editing and tabular results in the SQL workspace.
- Explicit execution only; opening a database, restoring a session or editing SQL never runs queries.
- Read-only connection mode by default. Writes require an explicit writable-mode choice and a warning;
  do not attempt to enforce safety with SQL keyword matching alone.
- Worker-based database operations; cancellation, bounded result retrieval and explicit errors.

### Acceptance checklist

- [x] Opening the SQL tab shows a real pane and a useful empty-state action, not a placeholder.
- [x] A user can open and close a SQLite file connection; missing or invalid files produce clear errors.
- [x] Database creation is explicit and never a side effect of mistyping an existing-file path.
- [x] Tables and column metadata can be browsed and refreshed after schema changes.
- [x] The user can edit SQL and execute the selection, or the buffer when there is no selection.
- [x] V1 accepts one SQL statement per execution; multiple statements are rejected explicitly using
      database/parser support rather than naive semicolon splitting.
- [x] Results show column names, NULL distinctly from an empty string, row count and elapsed time;
      long values and binary values have bounded, documented display behaviour.
- [x] A documented row cap bounds retained result payload and clearly indicates truncation.
- [x] Query execution runs off the UI thread; Linux PTY smoke verified tab switching during a long query
      and subsequent cancellation (human visual UX check pending).
- [x] Read-only mode rejects writes at the database layer; writable mode is visibly identified.
- [x] Lock/busy, syntax and I/O errors leave the pane usable and do not report false success.
- [x] Session restore preserves connection paths and SQL draft text, but not results or live handles;
      restored connections default to read-only and queries are never replayed.
- [x] UI hints, palette entries and usage documentation cover connection, execution and cancellation.

### Deterministic validation

Use temporary SQLite databases; no network or developer-specific files.

- [x] Tests cover schema discovery, SELECT, NULL, Unicode, long/binary values and capped results.
- [x] Tests cover invalid paths, invalid SQL, read-only write rejection and explicit writable execution.
- [x] Tests cover multi-statement rejection, cancellation and closing a busy connection.
- [x] Session round-trip tests prove that restoration never executes saved SQL.
- [x] Snapshot tests cover empty, connected, loading, results, error and write-confirmation states.
- [x] Linux real-PTY scripted smoke covers create/connect, read-only rejection, writable confirmation,
      schema navigation, Unicode/NULL results, multi-statement rejection, truncation, tab switching
      during a long query, cancellation, session save/restore and read-only reconnect.
- [x] A process-isolated regression rejects 2,000 and 20,000 statements without stack overflow or writes,
      then runs another query. The original 2,000-statement crash was also rechecked through the real TUI.
- [x] SQL Linux and Windows CI passed for merged commit `3cde3a9`
      ([run](https://github.com/12Tall/robotou/actions/runs/45969242185)).
- [ ] Human visual/interactive terminal acceptance on Linux and Windows.

## Settings v1 scope

Provide a discoverable UI for existing `config.toml` and `keymap.toml` configuration, not a new
configuration source. A validated text editor with structured help is sufficient for v1; a full form
builder, themes editor and live reload are out of scope.

### Acceptance checklist

- [x] The settings tab shows the resolved configuration paths and offers editing/creation for both files.
- [x] Edits remain drafts until explicit save; leaving or closing a dirty settings buffer prompts the user.
- [x] Save validates TOML and the shared LSP, Agent/provider, browser or keymap semantics as applicable.
- [x] Validation failures identify the problem and leave the previous on-disk file unchanged.
- [x] Saving preserves unrelated configuration sections and avoids partial/truncated writes on failure.
- [x] External changes are detected before overwrite and require an explicit reload/discard resolution.
- [x] Saved configuration is labelled “restart required”; active runtime values are not misrepresented.
- [x] Credential fields document environment-variable names only; environment secret values are never
      fetched, copied into saved config, or written to logs by the settings UI.
- [x] Help includes defaults, a minimal local-provider example and the supported language-server commands.

### Deterministic validation

- [x] Isolated temporary configuration directories prevent tests from touching the user's real settings.
- [x] Tests cover first-time creation, successful saves, invalid syntax and invalid component settings.
- [x] Tests cover preservation of unrelated sections, external-edit conflicts and write failures.
- [x] Tests cover dirty-buffer navigation and the restart-required indicator.
- [x] Snapshot tests cover paths, help, validation errors and saved-but-not-active state.
- [x] Linux real-PTY smoke verifies dirty navigation/cancel, valid save, invalid-save preservation,
      external-change rejection/reload, and a saved F7 keybinding becoming active only after restart.
- [x] Settings Linux and Windows CI pass for the submitted revision ([PR run](https://github.com/12Tall/robotou/actions/runs/45974272219),
      [merged run](https://github.com/12Tall/robotou/actions/runs/46240421797)).

### Settings implementation notes

- `panes/settings` reuses a pathless editor draft; it stores no file contents in sessions. The overview
  does not read files automatically. Paths are resolved by `robotou-core::config` for both startup and UI.
- Agent/browser validators are pure and shared with runtime configuration; no provider construction,
  environment credential lookup or network requests occur when saving settings. Invalid known-field
  types, unsupported endpoint schemes and empty provider models are rejected.
- Saves preserve the exact UTF-8 text, use a synced same-directory temporary file and atomic replacement,
  and compare the opened bytes with disk before saving. A missing target uses no-clobber creation.
  This is optimistic conflict detection, not serialization against racing non-cooperating writers.
- Files above 1 MiB, read-only files and symlink files are not written. A reload after an external conflict
  explicitly discards the stale draft before displaying the external version. There is no force-overwrite.
- Keyboard/mouse navigation and editor reveals use a pane leave guard. Save/discard resolves the prompt;
  workspace navigation/quit must then be repeated. Switching config/keymap or closing the draft proceeds
  directly after resolution. TOML gets highlighting; generic `//` comment toggling is disabled.

## Explicitly deferred

Remote SQL backends, schema modification UI, editable result cells, import/export, query plans,
Agent SQL tools, credential keyrings, live configuration reload, Office, plugins and Chromium mode.

## Completion gate

Both slices must satisfy their agreed checklists, update README/usage/roadmap, and pass the workspace
fmt, clippy and test commands in [the roadmap](../roadmap.md). Record manual platform checks and
remaining limitations. Do not mark the milestone complete based only on compiling or showing new tabs.
