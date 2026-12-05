# UX-10: SQL and Mail as side panels

Asked for on 2026-12-05: "maybe sql mail in the left aside, like file tree and git". Today SQL
and Mail are workspace tabs (`2 sql`, `5 mail`), each a whole screen with its own tree or list
inside. After UX-10 they work like the files tree: the tree is a panel on the left, and what it
opens (a query console, a table's rows, a folder of mail, a message) is a tab in the main area,
next to the open files.

## 1. What it looks like

```
 File Edit View Go Run Help │ 1 code  2 server       files git db mail │ term agent
 db ────────────┬ main.rs × │ app.db: users × │ Inbox × │ Re: build × ──────────────
 ▾ app.db       │ SELECT * FROM users LIMIT 100;
   ▸ users      │ ───────────────────────────────────────────────
   ▸ orders     │  id │ name  │ email
 ▸ prod (pg)    │   1 │ …
```

- The left column holds **files, git, db, mail**. Each has its word in the top row, a View menu
  entry, a key (Alt+1 files, Alt+9 git, **Alt+8 db**, **Alt+7 mail**: free in the JetBrains
  table) and its command (`panel.toggle_db`, `panel.toggle_mail`). New workspaces show files
  and git as now; db and mail show when toggled, then stay per tab like the others. Shown
  panels share the column top to bottom.
- **db panel**: connections → schemas → tables, from the same `sql` connection settings as
  today. Enter or a double click on a table opens its rows in a console tab (`SELECT * … LIMIT
  100`, run at once); on a connection, a new console. `n` new connection (the wizard), `r`
  refresh, Delete removes one (asks). A `.db` file opened from the files tree goes there too.
- **mail panel**: accounts → folders, behind the vault passphrase shared with 2FA (the lock
  shows in the panel). Enter on a folder opens its message list as a tab; Enter on a message
  opens it as a tab; `c` writes a new mail in a tab.
- The workspace tabs `sql` and `mail` go: the numbered tabs are the projects (and web, otp,
  settings, decided separately). `tab sql` and `tab mail` show and focus the panels.

## 2. Tabs of any kind in the main area

The main area is a split tree whose leaves are panes; the editor's files are tabs inside one
editor pane. A leaf becomes a **stack**: one or more panes, one shown, and the tab row above it
lists the editor's files and the stack's other panes alike (`main.rs × │ app.db: users ×`).

- Ctrl+Tab and Alt+←/→ go through all of them in order; Ctrl+F4 closes the shown one (a dirty
  console asks, as a file does); a middle click closes; a drag reorders (UX-9.4).
- Opening a console or a message puts it in the stack that had focus last, after its current
  tab; the same table or message again goes to its tab instead of a second one.
- Sessions save the stacks; an older session's leaf loads as a stack of one.

## 3. Panes

- **SQL console** (from `SqlPane`, without its tree column): one connection, its editor, the
  result grid, the log; each console owns its connection, as now. Ctrl+Enter, cell editing and
  the agent tools are unchanged. Its tab is named `<connection>: <table>` or `<connection>:
  console N`.
- **db panel** (new, small): the tree of `sql/tree.rs` and the wizard. It opens its own
  connection to read schemas, apart from the consoles, so browsing never waits on a long query.
- **mail folder** and **message** tabs (from `MailPane`'s list and reading views); the **mail
  panel** (new) has accounts and folders. One vault, unlocked once for all of them.

## 4. Order

1. UX-10.1: stacks in the main area (core layout, the tab row, keys, sessions), with the
   existing panes; no visible change but `split`/`open` putting a pane into a stack.
2. UX-10.2: the db panel and SQL consoles in stacks; the `sql` tab goes.
3. UX-10.3: the mail panel, folder and message tabs; the `mail` tab goes.
4. UX-10.4: session migration (a saved `sql` tab's consoles and a `mail` tab open as panels and
   tabs), usage.md, zh-CN and ja.

Each with tests at the app level (keys, clicks, sessions) and screen snapshots at 100 and 200
columns.

## Done

- UX-10.1: a layout leaf holds a stack of panes, saved as `stack` (older sessions load as
  before). Changed from §2: the pane header is the stack's tab row (one tab per pane), and the
  editor keeps its file strip under it, rather than files and panes mixing in one row; that
  needs no change to how the editor draws its files. Alt+←/→ go on to the next pane past the
  shown pane's last file; `stack new`, `stack next`, `stack prev`; a middle click closes a tab.
  Closing a tab does not ask yet: a dirty console will (UX-10.2).
- UX-10.2a: the db panel (`DockKind::Db`, `PaneKind::SqlPanel`: the SQL pane's tree alone) under
  files and git, half the column when they show; `panel.toggle_db`, Alt+8 (JetBrains), View →
  Database panel. Enter on a table runs `sql.open_console <path> <table>`: a console tab of the
  code tab's stack, read only, its rows loaded once the database is open; on a database an empty
  console; `+ new connection` the form in a console. `sql` commands go to a focused console or
  panel before the SQL tab. Still to do (10.2b): the SQL tab goes, a `.db` from the files tree
  opens in a console, sessions with a SQL tab move over, a dirty console asks before closing.

- UX-10.2b: the SQL tab is gone (default tabs: code, web, otp, mail, settings). `sql …` commands
  go to the focused console or panel, else to the console used last (its tab is activated), else
  to a new console in the code tab. A session's SQL tab folds into the code tab's stack
  (`Workspace::fold_tab_into`), drafts and connections kept. A local `.db` from the files tree
  opens its own console; on a host it still goes through `sql connect`, which fetches it. Closing
  a console with a draft asks once. The agent's `sql_query` uses any console.
- UX-10.3: the mail tab is gone (default tabs: code, web, otp, settings). The mail panel
  (`DockKind::Mail`, `PaneKind::MailPanel`; Alt+7, View → Mail panel, `mail`, `tab mail`) shares
  the lower half of the left column with the db panel. `MailPane` has a part: the panel, a
  folder, a message, a draft, or the whole pane (the add-account tab, which then shows the new
  account's inbox). Each pane opens the vault with the key the keyring shares and starts threads
  only for the accounts it shows. Saves re-read the vault from disk and change it by address
  (`persist`), and the panel follows other panes' saves, so two panes never write over each
  other's accounts. Folder and message tabs are deduplicated and kept with the session; a
  session that had the mail tab shows the panel in the code tab. `tab sql` shows the db panel.
  Deviation: a draft is not kept with the session (a restored draft tab opens empty).
- UX-10.4: older sessions were already migrated in 10.2b (the SQL tab's panes become console
  tabs) and 10.3 (the mail tab becomes the panel). This step adds the db panel's `n`, `r` and
  Delete (asks once; forgets the saved entry, not the file), reuses the console tab of a table
  opened again, makes the console a `sql` command opens when there is none a real console (no
  tree, titled `console`), keeps the app's tests off the user's mail vault, and adds the
  `panels_and_stacked_tabs` screens at 100 and 200 columns. Middle click already closes a
  stack's tab. Left for UX-9.4: dragging tabs to reorder them.

UX-10 is done.
