# UX-9: simpler keys, one command palette, mouse in every panel

Status: design, 2026-12-05. Decisions the user made (plan inputs U-094 to U-097):

- **Keys** follow JetBrains by default; VS Code is a preset to switch to.
- **Commands**: one palette replaces the Esc command line, the Esc `/` shortcut menu, the
  command drawer and the two-Enter pick. Esc only cancels.
- **Mouse**: toolbars in each panel, tooltips (also by themselves, on hover), drag and drop,
  everything clickable with a right-click menu, and completion as you type.

## Today, and what is wrong with it

Five ways in: Esc opens a typed command line (`<pane> <action>`, a picked command runs on the
second Enter); Esc then `/` opens a shortcut menu; Ctrl+Shift+A opens a drawer of commands by
category over the command line; Ctrl+Shift+N a go-to-file popup; a right-click menu. The input
row names a mode (`WORK`, `MENU`, `COMMAND`, …) so it is clear where keys go. Esc means
"command line" unless the pane wants it, so its meaning changes with the pane. The keys are
mostly JetBrains' (Ctrl+B, Alt+F7, Shift+F6, Ctrl+Alt+L, Alt+Enter) but Alt+1…9 focus pane
numbers that are only shown in the shortcut menu.

A user coming from an IDE has to learn modes, two Enters and pane-prefixed names before doing
anything. The IDEs have one search box and keys that mean the same everywhere.

## 1. The palette (UX-9.2)

One popup, centred near the top of the screen over the panes, as wide as 80% of the screen (at
most 100 columns), an input line on top and up to 14 rows under it. It is the only way to find
a command, a file or a place by typing.

### Opening it

| Key (JetBrains) | Opens with | Fallback where the terminal cannot tell the key apart |
| --- | --- | --- |
| Ctrl+Shift+A | `>` commands | Alt+A |
| Ctrl+Shift+N | files | Alt+N |
| Ctrl+E | recent files | |
| Ctrl+Alt+Shift+N | `@` symbols of the file | Alt+Shift+N |
| Ctrl+G (editor) | `:` line | |

JetBrains' double Shift (Search Everywhere) cannot be detected in a terminal: terminals report no
key releases, and Shift alone is not a key event. Deleting the prefix from any of the above gives
everything; the `🔍` at the right of the tab bar opens it too.

### What it searches

| Prefix | Rows |
| --- | --- |
| (none) | everything: recent items first, then files and commands, in groups with a heading |
| `>` | commands |
| `@` | symbols of the focused file (LSP `textDocument/documentSymbol`; without a server, says so) |
| `:` | `:<line>[:<col>]` in the focused editor |
| `?` | the prefixes, as rows that fill them in |

Matching is fuzzy (nucleo, as go-to-file uses today). Ranking: the match score, then recency
(the last 50 commands and files run from the palette, kept in `<data>/palette.json`), then the
focused pane's commands before others. A command row shows its title (translated), its category
dimmed, and its key at the right, as bound in the focused pane's context. A file row shows the
name, then its folder dimmed. A settings row opens the Settings tab at that key.

### Running

- **Enter runs** the selected row. There is no second Enter.
- A command that needs arguments asks for them in the same box: the prompt becomes the command's
  title (`Save session as ›`), the existing completions are offered (session names, folders,
  hosts, files), Enter runs, Esc goes back to the list. `[optional]` arguments may be left empty.
- A whole command line still works after `>`: `>term run make`, `>session save work`,
  `>git commit fix the build`. The command names stay what they are (`<pane> <action>`, the
  focused pane's actions bare); they are the ids the keymap, the docs and user keymaps use.
- Mouse: a click on a row runs it, the wheel scrolls, a click outside closes the palette.
- Esc closes it. ↑↓, PgUp/PgDn choose; Tab fills the selected command into the line (to add
  arguments).

### What goes away

The Esc command line, the Esc `/` shortcut menu and its pane numbers, the command drawer and its
categories, the two-Enter pick, the go-to-file popup (now the palette without a prefix), and the
`sql›` / `ask›` plain-text modes of the command line (the SQL pane and the agent have their own
inputs). Per-tab command history becomes the palette's recent list. `keys` opens the palette on
`>` with every command and its key.

## 2. Keys (UX-9.3)

### Esc

Esc goes to the focused pane and only cancels: closes a popup, a search, a selection; in the
terminal it is the program's. It never opens anything.

### The JetBrains table (default)

Kept as today: Ctrl+F/R find and replace, F3/Shift+F3, Ctrl+G line, Ctrl+B definition, Alt+F7
usages, Ctrl+Q hover, Ctrl+Space completion, Shift+F6 rename, Ctrl+Alt+L format, Alt+Enter quick
fix, Ctrl+Tab / Ctrl+Shift+Tab files, Ctrl+F4 close, Ctrl+Alt+←/→ back/forward, F2/Shift+F2
problems, F5/Shift+F5/F9/F10/F11/Shift+F11 debug, Shift+F10 context menu, Alt+F12 terminal,
Ctrl+Alt+S save session.

Changed to JetBrains' meaning:

| Key | Was | Becomes |
| --- | --- | --- |
| Alt+1 | focus pane 1 | files panel (show and focus; again hides) |
| Alt+9 | focus pane 9 | git panel |
| Alt+6 | focus pane 6 | Problems |
| Alt+5 | focus pane 5 | Debug |
| Alt+2…4, 7, 8 | focus pane n | unbound (free for the user) |
| Ctrl+Shift+F12 | — | hide every panel (editor only); again brings them back |
| Ctrl+E | — | recent files in the palette |
| Esc | command line | the pane's own (cancel) |
| Ctrl+Alt+Shift+N | — | symbols in the palette |

robotou's own keys that JetBrains has no meaning for stay: Alt+O workspaces, Alt+D changes,
Ctrl+Alt+D detach, Ctrl+Alt+P ports, Alt+PgUp/PgDn workspace tabs, Alt+←/→ sub-tabs, Alt+T/W new
and close sub-tab, Alt+Shift+arrows focus, Ctrl+Alt+Shift+arrows resize, Ctrl+Alt+\ and
Ctrl+Alt+- split. The agent has no JetBrains key; it gets Alt+0 (JetBrains' commit window, which
robotou does not have).

### The VS Code preset

`[keys] preset = "vscode"` in `config.toml` (also in the Settings tab). It replaces the table
above with: Ctrl+P files, Ctrl+Shift+P and F1 commands, Ctrl+Shift+O symbols, Ctrl+G line, F12
definition, Shift+F12 usages, F2 rename, Ctrl+. quick fix, Shift+Alt+F format, Ctrl+K Ctrl+I
hover (Ctrl+K then Ctrl+I), Ctrl+` terminal, Ctrl+B files panel, Ctrl+Shift+E files, Ctrl+Shift+G
git, Ctrl+Shift+M problems, Ctrl+W close, Ctrl+Tab files, Alt+←/→ back/forward, F8/Shift+F8
problems, F5/Shift+F5/F9/F10/F11/Shift+F11 debug (the same as JetBrains). Its fallbacks: Alt+P
files, Alt+Shift+P commands. A user `keymap.toml` applies over either preset as today.

### Keys the terminal may not report

Ctrl+Shift+letter arrives as Ctrl+letter, and Ctrl+` / Ctrl+. as nothing, unless the terminal
speaks the kitty keyboard protocol (robotou asks for it at start: kitty, WezTerm, foot, Ghostty,
recent Konsole and Windows Terminal do). Every palette key has an Alt fallback in the table
above; `keys` lists both. The hint row shows the fallback when the terminal did not take the
protocol.

### The bottom rows

The mode label goes (there is one mode). The input row shows the focused pane's main keys and,
always, `Ctrl+Shift+A actions` (or its fallback). Clicking a hint still does what it says.

## 3. Mouse (UX-9.4)

### Framework, shared by every panel

- **Toolbar**: a pane may offer buttons (`Pane::toolbar() -> Vec<Tool>`: a short label or symbol,
  a command with arguments, a tooltip). The app draws them at the right of the pane's title row
  and turns clicks into the command. A button that does not apply now is dimmed.
- **Tooltips**: the app keeps the pointer position from mouse-move events (robotou already asks
  the terminal for them). When the pointer rests 600 ms on a hit-map entry that has a tooltip
  (toolbar button, tab, hint, status item, gutter mark, diagnostic), a one- or two-line box
  shows it near the pointer, with the command's key. It goes when the pointer moves or a key is
  pressed. `[ui] tooltips = false` turns them off.
- **Hover in code**: resting 800 ms on a word in the editor asks the language server for hover
  and shows it as Ctrl+Q does; on a diagnostic, its message.
- **Context menus**: every pane has a right-click menu (today some panes fall back to their Esc
  menu, which goes away). Each ends with `All actions…` (the palette on `>`).
- **Drag**: the app tracks a drag from mouse-down to mouse-up and gives the pane both ends:
  panes use it for selection, moving rows and reordering tabs.

### Per panel

| Panel | Toolbar | Click / double-click | Drag | Hover |
| --- | --- | --- | --- | --- |
| Tab bar | `🔍` palette | click tab; middle-click close | reorder tabs | tab: workspace and folder |
| Files | new file, new folder, refresh, collapse all | select / open or fold | file onto folder: move (asks) | full path, size |
| Editor | — (file tabs carry `×`) | cursor; double word; triple line; Ctrl+click definition; gutter: breakpoint | select; reorder file tabs; scrollbar | LSP hover, diagnostic message, gutter marks |
| Terminal | new, split, kill | sub-tab; click passes to programs that ask for the mouse | select | sub-tab: command and folder |
| Git | refresh, commit, push, pull | file: diff; double: open; status letter: stage/unstage | — | commit: author, date, message |
| SQL | run, run all, stop | tree item; result cell selects; header sorts | column width | cell: full value |
| Agent | new chat, stop | tool cards: expand; Approve / Deny buttons | select text | — |
| Problems, Usages, Sessions, Debug | Debug: continue, step over/in/out, stop | select / go | — | full text |
| Web, OTP, Mail, Settings | Web: back, forward, reload; Mail: write, refresh | rows and links | — | link target |
| Status bar | — | place: go to line (`:`); connection: ssh menu; message: last messages | — | full message |
| Split dividers | — | — | resize | — |

### Completion as you type

In the editor, typing an identifier character opens completion by itself after 150 ms when the
word has at least one character (as JetBrains does); the language server's trigger characters
still open it at once. Enter or Tab takes the item; Esc closes it, and it stays closed until the
word ends. `[editor] auto_complete = false` goes back to Ctrl+Space only. The palette completes
as you type already.

## 4. Bars (UX-9.6)

The user asked for smarter bars and chose (plan inputs U-100 to U-102): menu words at the top,
a status row of clickable items with place and git, problems, cursor and language, and messages,
and a hint row that follows the context and learns.

### The top row

```
 File  Edit  View  Go  Run  Help │ 1 code  2 sql ●  3 web │  main ⇡1   🔍   files  git³  term²  agent●
```

- **Menus** File, Edit, View, Go, Run, Help: a click, or Alt+F / Alt+E / Alt+V / Alt+G / Alt+U
  (Run, as JetBrains; Alt+R is the find bar's regex) / Alt+H. In the terminal Alt+F stays the
  shell's (forward a word). In an open menu ←/→ go to the next menu, ↑↓ choose, Enter runs, Esc
  closes. Every entry shows its key as the current preset and `keymap.toml` bind it, and entries
  that do nothing in the focused pane are dimmed. Below 90 columns the words fold into `≡`.
- **Tabs** carry a mark: `●` unsaved files, `⟳` the agent or a run working, `⇄` a remote host.
  When they do not fit they shrink to their numbers, then the rest go behind `+N`.
- **Git**: the branch with commits ahead `⇡` and behind `⇣`; a click opens the git panel.
- **🔍** opens the palette on everything.
- **Panel toggles** show a count or state: changed files on `git`, sessions on `term`, `●` while
  the agent works.

| Menu | Entries |
| --- | --- |
| File | Open folder…, Connect to host…, Recent workspaces and sessions…, Save, Save all, Save session as…, Settings, Detach, Quit |
| Edit | Undo, Redo, Cut, Copy, Paste, Find, Replace, Duplicate line, Comment, Format, Rename |
| View | Files, Git, Terminal, Agent panels; Problems; Debug; Hide all panels; Split right / down; Zoom; Close pane; next / previous workspace |
| Go | Search everywhere, Actions, Symbol, Line, Definition, Usages, Back, Forward, Next / previous problem, Next / previous file |
| Run | Continue, Stop, Toggle breakpoint, Step over / into / out, Debug pane, Run a command in the terminal… |
| Help | Keys, What to type in the palette, Check for updates, About robotou |

### The status row

```
 ⇄ dev ✓ │  main ⇡1 │ ⊘ 2  ⚠ 5 │ Saved effort. Restart robotou to use it.   │ Ln 12, Col 4 │ Rust ✓
```

Left to right, each a click target:

| Item | Shows | Click |
| --- | --- | --- |
| Place | `⌂ local`, or `⇄ host` and its connection state | the connection's menu (reconnect, ports, terminal on the host, close) |
| Git | branch, `⇡` ahead, `⇣` behind; nothing outside a repository | git panel |
| Problems | `⊘` errors and `⚠` warnings in open files | Problems |
| Message | the last message, highlighted for a few seconds | the last 50 messages in a list |
| Cursor | `Ln, Col` (and the selection's size) in an editor | the palette on `:` |
| Language | the file's language and its server: `✓` running, `⟳` starting, `✗` failed, nothing without one | `lsp status` |

The mode badge (`WORK`) goes; while the palette or a menu is open its name shows in the place of
the message.

### The hint row

The focused pane's keys for what is under the cursor, not a fixed list:

- in the editor: with a selection, copy, cut, comment; on an error, quick fix (Alt+Enter) and the
  message; on a name the language server knows, definition and usages; unsaved, save;
- in the files tree: on a file, open, rename, delete; on a folder, new file;
- elsewhere the pane's own list, as now.

It learns: every command run counts in `<data>/hints.json`. A hint whose command was run five
times by its key gives its place to one not used yet, so the row teaches new keys instead of
repeating known ones; "search" and "all actions" stay until each was used three times.
`[ui] hints = "smart"` (default), `"always"` (no learning) or `"off"` (the row goes and the panes
get it), also in the settings form.

### Order

1. UX-9.6a: the status row.
2. UX-9.6b: the top row and the menus.
3. UX-9.6c: the hint row, its learning and `[ui] hints`.

Each with snapshots at 80, 120 and 200 columns, click tests on every item, zh-CN and ja.

## Order of work and checks

1. **UX-9.2 palette**, with the old entry points removed in the same PR so there is never two
   ways. Tests: ranking, prefixes, argument prompt, `>` full lines, recent list, mouse rows,
   snapshots of the popup.
2. **UX-9.3 keys**: Esc, the JetBrains changes, the VS Code preset, `keys`, the hint row. Tests:
   the tables parse, every palette command has a key or a fallback, preset switching, user
   overrides over a preset.
3. **UX-9.4a framework**: toolbar, tooltips, hover timing, drag tracking, context menus for every
   pane. Tests on hit maps with synthetic mouse events and a fake clock.
4. **UX-9.4b panels**, one PR per two or three panels, in the order: files, editor (including
   completion as you type), terminal, git, SQL, agent, the list panes, the rest.
5. docs/usage.md rewritten for each step; zh-CN and ja for every new text.

Saved sessions, user keymaps (`[[bind]]`) and config files keep working: `cmdline.open` and
`menu.open` still open the palette on actions, so a user binding to them keeps doing something
useful.

## Done

- UX-9.2 (first part): the palette replaces the command line, the shortcut menu, the drawer and
  go-to-file; Esc goes to the pane. Prefixes none, `>`, `:` and `?`; recent list in
  `palette.json`; argument values for `open`, `tab`, `workspace open` and `remote open`. Commands
  without declared arguments that still take some (`find two`) run as a typed line: first when
  no action matches, else last.
- UX-9.2b: `@` lists the symbols of the file in the editor (nested ones with their containers),
  Ctrl+Alt+Shift+N or Alt+Shift+N; settings rows for the documented `config.toml` keys open the
  Settings tab at the key.
- UX-9.3 (first part): the JetBrains tool-window keys. Alt+1 files, Alt+9 git, Alt+0 agent (show
  and focus, again hides), Alt+6 Problems, Alt+5 Debug, Ctrl+Shift+F12 hides every panel and
  brings the same ones back, Ctrl+E recent files in the editor (the shell keeps Ctrl+E). Alt+2…4,
  7, 8 are free; `pane.focus <n>` stays as a command. The VS Code preset and the hint row follow.
- UX-9.3 (VS Code preset): `[keys] preset = "vscode"` as in the table above, with two changes:
  hover is Ctrl+K alone (key sequences are not supported), and the terminal keeps the shell's
  Ctrl+B, Ctrl+P and Ctrl+W (`pane.key` bindings pass a key on to the pane). Ctrl+H replaces.
  An unknown preset falls back to JetBrains with a notice.
- UX-9.5: the Settings tab is a form of every documented setting (toggle, choice, number, text,
  command words; language servers; remote hosts added, edited and removed). Each change is checked
  and saved to `config.toml` at once with `toml_edit`, keeping comments. Del resets to the default.
  `c` / `k` still edit the files as text. The palette's settings rows open the form at the row.
- UX-9.6a: the status row's clickable items (place, git branch with ⇡⇣ polled in the background,
  ⊘/⚠ problems, the message with a list of the last 50 (`messages`), Ln/Col, language and server
  state). The `WORK` badge is gone; the name of an open palette, menu or picker shows first.
- UX-9.6b: the menu words with their entries' keys and dimmed entries, Alt+F/E/V/G/U/H, ←/→
  between menus, `≡` below 90 columns, tabs shrinking from the right. Help has Keys, What to type
  and Messages (no update or about command exists in the app yet).
- UX-9.6c: the hint row follows the cursor (editor: selection, problem, name, unsaved; files tree:
  file or folder) and learns in `<data>/hints.json`; `[ui] hints = "smart" | "always" | "off"` in
  config.toml and the settings form. Panes write `>command` for a key bound in the keymap (quick
  fix, definition, usages show the preset's key); the editor's own keys (save, copy, cut) stay
  written out. Rename, delete and new file in the files tree are not hinted: the tree has no such
  commands yet.
- UX-9.4a (first part): drag tracking for tabs: a top-row tab or a stack's tab dragged onto
  another takes its place (`Workspace::move_tab`, `Layout::move_in_stack`; after a swap the two do
  not swap back until the pointer leaves the other, as tabs differ in width). `Pane::toolbar()`
  gives `Tool`s (label, command, arguments, tip, enabled) drawn at the right of the title row when
  they fit; a click focuses the pane and runs the command, a dimmed one does nothing. Toolbars for
  files, git, terminal, SQL console and db panel, web, debug and agent. Tooltips (the tips), hover
  timing and a context menu for every pane follow.
- UX-9.4a (second part): tooltips. The app keeps the pointer from mouse-move events
  (`tooltip::Hover`); after 600 ms at rest a box near it describes the toolbar button (its tip,
  key, and "not available now" when dimmed), tab, stack tab, panel word, divider, hint or status
  item. A move, a key or a button takes it away; `[ui] tooltips = false` (settings form, palette)
  turns them off. The right-click menu opens in every pane: a pane without entries offers its
  toolbar's actions (dimmed when they do not apply), and every menu ends with `all actions…`.
  Hover in code (the language server's hover after 800 ms in the editor) comes with the editor's
  part of UX-9.4b.
- UX-9.4b, files panel: `n` new file, `N` new folder (also `+` and `+/` on the title row), F2
  rename, `m` move, and dragging an entry onto a folder, which marks the folder and puts `files
  move … --into …` on the command line to confirm. `FileSystemBackend` gained `create_dir` and
  `rename`, both never replacing (SFTP checks with `lstat` first, since `posix-rename` replaces);
  locally and over SFTP, tested against `sftp-server`. Panes give tooltips for their own cells
  (`Pane::tooltip`); a files row shows its path and git state. Left out: the file size in the
  tooltip (the listing has no sizes), and an editor following a moved file.
- UX-9.4b, editor: a triple click selects the line (the app counts presses: `Ctx::triple_click`;
  the third press is no longer a plain click, and panes that ignore it see none); Ctrl+click on
  a name asks for its definition (a URL still opens); resting the pointer 800 ms on a name asks
  the language server and shows the answer there (`Pane::pointer_rest`/`pointer_left`; quiet
  when there is nothing; Ctrl+Q's popup is not closed by the pointer). Completion as you type
  was already there (from a name's second letter). A file moved in the files panel takes its
  buffer along (`Request::Moved` → `PaneEvent::Moved`; the server closes the old document and
  opens the new); a remote workspace's copies do not follow and say so. `files.*` commands now
  reach the files panel from anywhere (palette, View menu), not only when it has focus.
- UX-9.4b, terminal: Ctrl+click on a file place in the output (`path:line:col`, `path(line,col)`,
  a quoted or slashed path; `robotou_core::find_place_at`) opens it at that line
  (`Request::OpenAt`, through the app's `open_place`, so a host's file is fetched; a missing
  local file says so). Relative paths are taken from the shell's current folder, or from the
  host's project root for a remote terminal. A triple click selects the row; resting on a URL or
  a place shows what Ctrl+click does; `term clear` (menu `d`) empties the screen and the
  scrollback and sends Ctrl+L. Word selection, Ctrl+click on URLs and the right-click menu were
  already there.
- UX-9.4b, git panel: a right press selects the row under it, so the right-click menu works on
  that row; Delete (menu `b`, `git.discard`) throws away the unstaged changes of the selected
  file, folder or section after a second press (`git restore --worktree`, `git checkout` on an
  older git; `git clean -f` for new files; the index is kept); the menu opens the file (`o`, as
  F4); tooltips on changes (kind and section) and commits (hash, author, age, refs). A double
  click still shows the diff, as in JetBrains, rather than opening the file. usage.md gained a
  git panel section.
- UX-9.4b, SQL: result columns have their own widths (`column_slots`): dragging a header's right
  edge (the gap after it) changes one, a double click there fits it to the header and the rows
  shown; the widths stay while the columns stay the same (paging, sorting a table). A right press
  selects the cell under it, and the right-click menu then starts with `copy cell value` (also
  Ctrl+C in the results and `sql copy-cell`), and in an editable data view `edit cell`
  (`sql edit-cell`) and `set cell to NULL`. A double click on a cell does what Enter does there.
  Resting on a cell whose value is cut shows all of it (up to eight lines of 60 characters);
  on a header, its name and what a click or a drag does. Clicking a tree item and a header to
  sort were already there. Sorting stays for the data view only: other results are not
  queried again.
- UX-9.4b, agent: a press on a tool call's line (running, done, approved or rejected) shows its
  arguments and result under it (`Chat::call_record`, from the turn in progress or the history;
  at most 20 lines, wrapped; not saved with the session); again hides them. Elsewhere in the
  messages a press starts a selection (by view line and display column, so it survives
  scrolling) that dragging extends; a triple click takes the line; it is drawn reversed.
  Ctrl+C, `agent copy` and the right-click menu's `copy selection` copy it. The card buttons
  (Approve, Reject, Approve all) took clicks already. Tooltips on tool lines.
- UX-9.4b, list panes: `ListCursor::mouse` selects on a right press too, so every list (also
  the 2FA and mail lists) has its menu act on the row under the pointer. Problems and Usages
  offer `open`, Sessions `show`, `end…` and `refresh` (`list.open`, `list.end`, taken by the
  focused pane); Debug keeps its toolbar's actions. `list::row_tip` gives a row cut at the
  list's width whole as the tooltip (Problems, Usages, Debug, Sessions; the panes build their
  rows in one function for drawing and the tooltip). Clicks, double clicks and the wheel were
  already there.
- UX-9.4b, web and mail: resting on a link shows its target and that Ctrl+click opens it in a
  new page tab; the address row's back, forward and reload say what they do. The mail panel
  has a toolbar: write (from the selected account) and read the folders again (`mail.write`,
  `mail.refresh`, taken by the panel). The status bar's clicks and tooltips and the dividers'
  drag were already there; with this every row of the mouse table is done.

