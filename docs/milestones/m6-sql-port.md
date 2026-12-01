# Porting SQL features from draft PR #8

Draft PR #8 ("Milestone 6: SQL tab") is a second, larger SQL implementation, written before the
one on `main` (#9) and conflicting with it in 9 files. The decision (2026-12-01) was to keep
`main`'s design and port #8's features into it one at a time, each with tests, rather than merge
or replace.

## Where #8's code is

#8's last commit is tagged **`archive/pr8-sql`** (`97885ab`). The tag stays even if the PR is
closed or its branch deleted.

```sh
git fetch origin tag archive/pr8-sql
git show archive/pr8-sql:docs/milestones/m6-sql.md              # #8's own spec and notes
git show archive/pr8-sql:crates/robotou-sql/src/sqlsplit.rs     # one file
git diff main archive/pr8-sql -- crates/robotou-sql             # everything, against main
```

## How a feature plugs into main's design

`main` keeps the SQL work in layers. A ported feature goes into the same layers:

| Layer | File(s) on main | Holds |
| --- | --- | --- |
| Database | `crates/robotou-sql/src/database.rs` | What SQLite does: open, run, limits, guards. No UI. Tests on temp files (`crates/robotou-sql/src/tests.rs`). |
| Export | `crates/robotou-sql/src/export.rs` | Results as text: Markdown now; CSV / JSON / INSERT go here. |
| Worker | `crates/robotou-sql/src/worker.rs` | Everything slow, off the UI thread: one request at a time (`Query`), answered as an `Event`. A new kind of work is a new field or variant there and a `Worker` method. |
| Pane | `crates/robotou/src/panes/sql.rs`, `sql/draw.rs` | The draft editor, results, commands (`commands()`, `/sql-…`), keys, drawing, session state (`save_state` / `from_state`). Tests in `sql/tests.rs`. |
| Agent | `crates/robotou-agent/src/tools.rs`, `crates/robotou/src/agent_tools.rs`, `crates/robotou/src/mentions.rs` | Tools the model can call and `@` mentions. The SQL pane answers tools through `PaneEvent::AgentToolResult`. App tests in `crates/robotou/src/sql_tests.rs`. |

Steps for a feature:

1. Read its code in #8 (paths in the table below) and #8's notes in its `m6-sql.md`.
2. Add the capability to the lowest layer that can hold it, with tests there.
3. Expose it through the worker if it can take time; never run SQL on the UI thread.
4. Wire the pane (command, key, drawing) or the agent, with tests.
5. Keep `main`'s rules: read-only by default, writes only after the explicit writable-mode
   confirmation, one statement per run, the row and byte caps, no `ATTACH`.
6. Update this table and `docs/usage.md`.

## Features of #8 and their status

| Feature | In #8 | Fits on main | Status |
| --- | --- | --- | --- |
| Agent `sql_query` (read-only) and `@sql` | `pane/agent_sql.rs`, `robotou/src/agent_tools.rs`, `mentions.rs` | Database (`execute_read_only`), worker, pane, agent | **Ported** (see below) |
| Copy/export results: CSV, JSON, Markdown, SQL INSERTs | `export.rs` | Export, pane menu | **Ported** (see below) |
| Statement splitter; run the statement under the cursor / run all | `sqlsplit.rs`, `pane/console.rs` | Database (splitter), pane | **Ported** (see below) |
| Query history per connection, searchable | `pane/history.rs` | Pane, data dir | **Ported** (see below) |
| SQL log strip (every statement run, with time and rows) | `pane/views.rs`, `pane/draw.rs` | Pane | **Ported** (see below) |
| Structure view (columns, indexes, foreign keys, checks, CREATE) | `schema.rs`, `pane/structure.rs` | Database (schema), pane | **Ported** (see below) |
| Data view: filter bar, sort by header, paging | `pane/dataview.rs`, worker paging | Worker (paging), pane | **Ported** (see below) |
| Editable grid with save preview (UPDATE/DELETE/INSERT in a savepoint) | `edits.rs`, `pane/grid.rs`, `pane/save.rs` | Edits module, pane (data view) | **Ported** in the data view: UPDATE, DELETE, INSERT (see below) |
| Explicit transactions with a commit/rollback toolbar | `db.rs`, worker | Worker, pane | **Ported** (see below) |
| Autocomplete (tables, columns, aliases, keywords) | `pane/complete.rs` | Complete module, worker (schema), editor popup | **Ported** (see below) |
| SQL syntax highlighting in the draft | `pane/highlight.rs` | Editor's highlighter (tree-sitter has no SQL grammar here) | **Ported** (see below) |
| Error underline at the failing name | `pane/errors.rs` | Worker (offset), errors module, editor diagnostics | **Ported** (see below) |
| Schema tree with connections | `pane/tree.rs`, `connections.rs` | Pane | **Ported** (see below) |
| Saved connections (`connections.toml`) and a demo database | `connections.rs`, `demo.rs` | Connections and demo modules, pane form | **Ported** (see below) |
| `Db` trait for other engines (PostgreSQL, …) | `db.rs` | Database | Not planned; main is SQLite only by design |

### Ported: `sql_query` and `@sql`

- `Database::execute_read_only` runs one statement only if SQLite calls it read-only
  (`sqlite3_stmt_readonly`), it is not transaction control (`BEGIN`, `COMMIT`, `SAVEPOINT`, …,
  which SQLite calls read-only but which would leave the user's connection in a transaction), and
  a `PRAGMA` is an introspection one (from #8's list). This holds on a writable connection too.
- The SQL pane runs it on its worker without touching the user's draft or results, and answers
  "busy" while the user's query runs (one query at a time, as #8 did) or "no database is open".
- Results go to the agent as a Markdown table (`export::markdown`), 50 rows by default and 500 at
  most, saying how many were left out.
- `@sql` attaches the database name, the draft (or its selection) and the first 50 rows of the
  user's last result.

### Ported: copy and export of results

- `export::export(result, format, table)` gives CSV (RFC 4180), JSON, Markdown or SQL INSERTs of
  the rows a result holds, with how many rows and inexact cells there were. #8 kept full values;
  `main` keeps at most 4,096 bytes of text per cell and only a blob's size, so those cells are
  written as placeholders and counted, and INSERTs refuse them rather than store wrong data.
  Reals are written so they read back as reals (`1.0`).
- `/sql-copy <format> [table]` puts it on the clipboard through the draft editor's clipboard
  (`EditorPane::copy_to_clipboard`), which keeps a copy in memory when there is no system
  clipboard. `/sql-export <format> <new-path>` writes a new file (never overwriting); INSERTs
  name the table after the file. Both are in the Esc menu (`y`, `x`).
- #8's copy of the cell or row under the cursor is not ported; it belongs with the data view.

### Ported: statement splitter, run statement at cursor, run all

- `robotou_sql::split` is #8's lexer and splitter (strings, quoted names, comments, trigger
  bodies) with byte ranges. #8's `classify`, `is_unbounded_write` and `leading_keyword` are not
  ported: main relies on SQLite's own read-only check. Port them with the feature that needs them
  (the unbounded-write prompt, say).
- `statement_at` differs from #8: between statements it gives the nearest one before the cursor
  (the first, above it), not nothing.
- Ctrl+Enter / `/sql-run` runs the selection or the statement at the cursor. Ctrl+Shift+Enter /
  `/sql-run-all` / Esc `u` queues the statements in the pane and sends them to the worker one
  at a time, stopping at the first error or a cancel. Unlike #8 there is no automatic `BEGIN`:
  that comes with explicit transactions. #8's F9 keys are not used: F9 is the breakpoint key.

### Ported: query history

- `robotou_sql::history::History` keeps statements per database path (main has no named
  connections), newest first without repeats, in `<data>/sql-history.json`. It is capped by
  count and bytes per database and by number of databases, since the pane reads and writes it
  on the UI thread for each statement; written through a temporary file, owner-only on Unix.
- The pane records what the user sends (Ctrl+Enter and each statement of run all), not its own
  schema queries or the agent's. `/sql-history [words]` (Esc `i`) shows the list in the results
  grid instead of #8's popup; Enter adds the statement to the end of the draft.

### Ported: SQL log strip

- `panes/sql/log.rs`: an entry per statement the pane sends to the worker, made when its
  `Event::Finished` arrives (the pane notes what it sent in `running`). It says who asked
  (`you`, `schema`, `agent`; #8 had no agent column), UTC time of day (no time crate in the
  workspace), duration, and rows / changes / error. 1,000 entries, memory only.
- Drawn as one line at the bottom of the pane, or the last 12 (at most a third of the pane) with
  Alt+L, `/sql-log` or Esc `m`. Statements of features ported later (grid saves, data view
  filters) are logged by sending them through the same path.

### Ported: structure view

- `robotou_sql::structure::query(table)` is one read-only `SELECT` over `pragma_table_xinfo`,
  `pragma_index_list` / `pragma_index_info`, `pragma_foreign_key_list` and `sqlite_schema`, giving
  `section | name | definition` rows. It runs on the worker like any statement, so no new worker
  request kind was needed; `structure::finish` adds the CHECK clauses (`split::check_clauses`,
  #8's helper) and splits the CREATE statement into lines.
- Unlike #8: no row count (a full table scan), triggers are listed, index origin (primary key,
  unique constraint, partial) is shown, and it is a result grid rather than a text document.
  #8's `Schema` structs are not ported; the schema tree and autocomplete will need a cached
  schema, which can be built from the same pragmas when they are ported.
- `/sql-structure <table>`; Enter on a `/sql-tables` row now opens the structure (was
  `/sql-columns`, which stays); Enter on a `references` / `referenced by` row follows the link.

### Ported: data view

- `robotou_sql::dataview::DataView` builds `SELECT * FROM t [WHERE (filter)] [ORDER BY c]
  LIMIT 201 OFFSET n`: one row past the page tells whether a next page exists (#8 guessed from a
  full page). The pane runs it through `execute_read_only`, so a filter cannot write even in
  writable mode, and no worker paging was needed (#8 kept a cursor open on the worker).
- Commands and keys instead of #8's filter bar and console: `/sql-data`, `/sql-filter`,
  `/sql-sort`; `v` on a table row, `n`/`p`, `s`, `f`, and a click on a header. The generated
  SELECT is not put in the draft (it is in the log). Fixed page size of 200 (#8 cycled
  50/200/1000).

### Ported: explicit transactions

- `Database::in_transaction` is `!is_autocommit()`, asked after every statement: the worker stores
  it in an atomic before sending `Event::Finished`, and `Worker::in_transaction` reads it, so the
  event type did not change. This also catches `BEGIN` / `COMMIT` / `SAVEPOINT` typed in the draft
  and SQLite's own rollback of an interrupted statement.
- `/sql-begin` (writable mode only), `/sql-commit` (Esc `o`), `/sql-rollback` (Esc `n`); their
  results do not replace the shown one, and they are logged but not kept in history. The pane
  counts the rows changed while one is open (#8 also counted statements) and shows them in the
  header instead of #8's toolbar. #8's Ctrl+Alt+Enter is not bound.
- Unlike #8, auto-commit stays on: nothing opens a transaction by itself, and run all does not
  wrap one. Disconnect, reconnect and `/sql-writable` are refused while one is open; quitting asks
  once more through `Pane::unsaved_files`. Closing the SQL pane itself does not ask yet: the
  connection closes and SQLite rolls the transaction back. #8's prompt to type "yes" before an `UPDATE` / `DELETE`
  without `WHERE` is not ported (it needs #8's `is_unbounded_write`).

### Ported: editable grid (data view)

- `robotou_sql::edits`: `key_query(table)` is one read-only query over `pragma_table_list` and
  `pragma_table_info` (table or view, WITHOUT ROWID, primary key columns), and `key_from` turns it
  into `Key::Columns` or `Key::Rowid(name)`, picking `rowid` / `_rowid_` / `oid`, whichever no
  column hides. #8 read column origins from the statement (`sqlite3_column_table_name`), which
  needs rusqlite's `column_metadata` feature; main edits only the data view, whose table is known,
  so a free-form query result is never editable.
- `DataView::rowid` puts the rowid first in the SELECT for tables without a primary key.
- `Edits` keys rows by their key values as SQL literals (`export::literal`, shared with INSERT
  export), so a key that is cut text or a blob refuses the row. Values are `Null` or `Text`
  (column affinity converts, as #8's typed `Value`s did not need). `statements()` gives UPDATEs,
  then DELETEs.
- Pane: an in-place editor on the first visible column (Enter / F2), Delete marks a row,
  `/sql-null`, `/sql-save` (Esc `p`) with a preview, `/sql-discard`. The save sends
  `SAVEPOINT robotou_save`, the statements and `RELEASE` one at a time; an error, or an UPDATE /
  DELETE that does not change exactly one row (#8 did not check), sends `ROLLBACK TO` and
  `RELEASE` and keeps the edits. A failed `RELEASE` (a deferred foreign key) is rolled back too.
  Unlike #8 no transaction is begun around the save; it joins one the user began.
- Later: a cell cursor in the results (`SqlPane::col`; the columns shown follow it) so any cell
  is edited, and new rows (#8's `+`, also Insert): `Edits::add_row` / `set_new` / `remove_new`,
  saved as `INSERT … (columns given) VALUES …` or `DEFAULT VALUES` after the UPDATEs and
  DELETEs, each checked to change one row. New rows are shown after the page's rows
  (`RowRef::New`).
- Not ported: typing to start editing (letters are keys of the data view), re-running other
  consoles after a save (main has one result).

### Ported: autocomplete

- `robotou_sql::complete`: #8's context detection (`detect`), tokenizer, `table_refs` (aliases;
  also UPDATE and INTO here) and candidates, over a `Schema` read by one read-only query
  (`SCHEMA_QUERY`: `sqlite_schema` joined with `pragma_table_info`). The statement at the cursor
  comes from `split` (#8 split on `;`); an unfinished one runs on to the next statement. Names that
  need it are inserted quoted. #8's own ranking and popup are not ported: the editor's are used.
- The worker reads the schema itself after opening and after a statement that `changes_schema`
  (CREATE, ALTER, DROP, ROLLBACK), and sends `Event::Schema` before the statement's `Finished`, so
  it never makes the pane busy (a pane-sent query refused the user's and the agent's queries right
  after connecting). `Worker::execute_and_read_schema` is used by `/sql-tables`. These reads are
  not in the SQL log.
- `EditorPane::set_completer`: a draft (a buffer without a file) gets its candidates from a
  closure instead of a language server, through the same popup, triggers and accept.

### Ported: syntax highlighting

- `robotou_editor::highlight::Language::Sql` (`.sql`), like `Diff` without a grammar: `sql_spans` is
  #8's lexer on byte ranges with the editor's capture names (`keyword`, `string`, `property` for
  quoted names, `number`, `comment`, `variable` for parameters, `constant.builtin` for NULL / TRUE /
  FALSE / CURRENT_*, `operator`), so the theme colours it. Added over #8: blob literals, hex
  numbers, and an operator run stops where a comment starts.
- `EditorPane::set_language` sets the draft's language (it has no file name).
- #8's mark of the statement under the cursor in the gutter is not ported.

### Ported: error underline

- The worker takes SQLite's error offset (`sqlite3_error_offset`, rusqlite's `SqlInputError`
  with the bundled library) and keeps it like the transaction state (`Worker::error_offset`). Its
  error text is now SQLite's message alone, without rusqlite's copy of the statement or result code.
- `robotou_sql::errors::place` gives the range to mark: the token at SQLite's offset, else (#8's
  only way) the name in `no such table: t` and the like, found as a whole word outside strings
  and comments. SQLite gives no offset for a missing table, for one.
- The pane notes where each statement it runs starts in the draft (the statement at the cursor,
  the selection, or each statement of run all) and sets an error diagnostic on the draft
  (`EditorPane::set_diagnostics`), so the editor underlines it and shows the message under the
  cursor. Statements not from the draft (data view pages, `/sql-tables`) mark nothing.

### Ported: several connections

- The pane's per-database state is a `Conn` (path, worker, mode, opening/connected, transaction,
  schema) in `conns`, with `active` the one the draft, results, data view, history, agent and
  commands use, as the single connection was before. #8 had a console per connection; main keeps
  one draft and one result and switches them between databases (`/sql-use`).
- Only the active connection runs statements: switching is refused while one runs, so the others
  only report opening and their schema (polled every tick). Their transactions stay open.
- `/sql-connect <path>` adds a connection (or switches to the one with that path, or reopens the
  active one as before); `/sql-disconnect` removes the active one unless it is the last. Sessions
  save `connections` and `active` (and `path`, as before).

### Ported: the tree

- `panes/sql/tree.rs`: #8's rows (database, table, column, note, `+`) rebuilt from `conns` on
  each use; what is unfolded is kept by database path and table name, so it survives switching
  and reconnecting. Columns show `🔑` / `⚡` / `→ table.column` from `complete::Schema`, whose
  query now also reads the primary key place, the foreign key and index coverage of each column.
  #8 also listed each table's indexes as rows; main shows them in the structure view.
- Keys and mouse as described in the usage guide; F6 cycles tree, draft and results (focus is
  set through `focus_results` / `focus_draft`, so a result arriving takes it from the tree);
  Alt+B / `/sql-tree` shows or hides it. #8's connection colours come with saved connections.

### Ported: saved connections and the demo database

- `robotou_sql::connections`: `connections.toml` in the config folder, `[[databases]]` with
  `name`, `path`, `read_only`, `color`. #8 used URLs (`sqlite:///…`); main opens literal file
  paths only, so entries have a path. A file that does not parse is reported and never
  overwritten; writes go through a temporary file.
- Entries are made with a form (`panes/sql/wizard.rs`: name, file, create, read only, colour)
  rather than typed as connection strings or edited by hand; `/sql-new-connection`,
  `/sql-edit-connection`, `/sql-forget-connection`. #8 offered to save after `/connect`. A
  `read_only` entry refuses `/sql-writable` (#8 opened it read-only; main is read-only until
  confirmed anyway). Open databases take their entry's name and colour (`Conn::label`, `color`,
  `locked`); closed entries are tree rows (`Node::Saved`).
- `robotou_sql::demo`: #8's schema and rows. Unlike #8 it is never replaced: made once in a
  temporary file and renamed into place, on a thread (`/sql-demo`), so no SQL runs on the UI
  thread. #8 also saved the demo as a connection; main lists it only while open.

