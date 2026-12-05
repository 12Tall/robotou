# Usage and configuration

## Navigation

A new workspace shows the files tree and the editor. Git, the terminal and the agent are
hidden until you open them: click `git`, `term` or `agent` at the right of the tab bar, or use
Alt+F12 for the terminal. Panes are separated by a line; the focused pane's title is highlighted.
Pane numbers show while the shortcut menu is open, where 1-9 focuses a pane.

| Action | Key / command |
| --- | --- |
| Command line / shortcut menu | Esc / Esc then `/` |
| Right-click menu of a pane (cut, copy, paste, go to definition, …; copy and paste in the terminal) | Right click, or Shift+F10 |
| Command drawer, every action by category | Ctrl+Shift+A (fallback Alt+A) |
| Workspace tabs | Alt+PgUp / Alt+PgDn |
| Pane sub-tabs | Alt+Left / Alt+Right |
| Open file | `open <path>` |
| Find / replace | Ctrl+F / Ctrl+R |
| Save file | Ctrl+S |
| Toggle terminal | Alt+F12 |
| Open a folder, a host, a recent workspace or a session | Alt+O (`workspaces`), or the `≡` menu |
| Open a folder | `workspace open <folder>` (Tab completes folders) |
| What you changed: this file (unsaved edits, then since the last commit), or everything | Alt+D (`changes`); again on the diff for every file |
| Save session | `session save [session]` |
| Quit, ending its terminals | `quit` (editor: Ctrl+Shift+Q or Alt+Q) |
| Quit, leaving its terminals running (`robotou` resumes) | `detach` (Ctrl+Alt+D) |
| Show bindings | `keys` |

The bottom of the screen has two rows. The last row is the **status bar**: the current mode on
the left, then where you are (`code › hello.rs · Ln 2, Col 20`); on the right, the last message
(on yellow, so it is not mistaken for the place) and the connection (`│ SSH deb@dev: connected …`;
while a message shows, only its first part). The row above it is the **input row**: the keys of the
current mode, each key in bold cyan before what it does, or the command line while it is open.
Click a hint to do what its key does. When the row is too narrow, the focused pane's later hints
are left out; `Esc command`, `Esc / shortcuts` and `all actions` (the command drawer on All) always
stay.

| Mode | When | Keys shown |
| --- | --- | --- |
| `WORK` | Keys go to the focused pane: typing edits, the pane's shortcuts apply | The pane's own keys, then Esc command, Esc / shortcuts and all actions; with a full-screen program in the terminal (vim, htop, tmux) Esc goes to it, and the line says so |
| `MENU` | The shortcut menu is open | a letter runs an entry, Esc goes back to work |
| `COMMAND` | The command line and its drawer are open | Enter pick (again: run), PgUp/PgDn category, ↑↓ choose, Tab complete, Esc close; see below |
| `GO TO FILE` | The go-to-file popup is open | Enter open, and the same list keys |
| `PICK HOST` | The host picker is open | Enter connect (or choose its folder, from `remote open`); a typed `user@host` is a row too; the same list keys |

`WORK` is shown in cyan; the modes that take keys away from the pane are yellow.

The command line can hold several lines: Alt+Enter (or Shift+Enter, where the terminal reports
it) starts a new one, and a paste keeps its line breaks. It grows upward over the bottom of the
panes as its text wraps or gains lines, up to a third of the screen. ↑/↓ move between its lines
and, from the first or last line, through the history; Home/End go to the start or end of the
line, Ctrl+Home/Ctrl+End of the whole text. A message too long for the status bar, or of several
lines, shows in full above the input row for as long as it lasts.

Commands are named `<pane> <action>`, such as `sql filter`, `term run` or `git commit`. A few
that belong to no pane are one word (`open`, `split`, `quit`, `keys`); none of them is also a
pane's action, so a bare word never means two things. The focused pane's actions work without
its name: with the SQL pane focused, `close` is `sql close`, with the terminal focused `run make`
is `term run make`. Another pane's action is always typed in full; typed bare, it is reported as
unknown with the full names that have it (`run` from the editor: did you mean `term run` or
`sql run`?). Sub-tabs of the focused pane are `subtab new`, `subtab close`, `subtab next` and
`subtab prev`.

**The command drawer.** Above the open command line, across the whole width, the drawer lists
commands by category: a column on the left (All, Editor, SQL, Agent, Terminal, Git, Web, Debug,
Remote, Session, Settings, Other), the chosen category's commands on the right with their
arguments and titles, and at the bottom what the highlighted one does. PgUp/PgDn (or ←/→ on an
empty line, or a click) switch the category; ↑↓ choose a row. With nothing typed it lists every
command of the category (on All, the focused pane's category first); as you type it lists the
matching ones in that category, the focused pane's actions first (without its name), then the
one-word commands, then every other full name. When nothing in the category matches, it says so.

Enter on a command **picked** from the list does not run it at once: the first Enter fills it in
and the drawer's bottom line says `⏎ Enter runs: split — Split down`; the second Enter runs it,
Esc drops the pick. A command that takes arguments is filled in with a space and waits for them.
A part of a name (`spli`) is picked the same way. A command typed out in full runs on the first
Enter. A click on a row picks it; a click on the picked row runs it.

The highlighted suggestion's rest shows dimmed after the cursor; Right or End takes it, Tab
takes the highlighted suggestion and further Tabs move through the others (Shift+Tab back). Once
the command is known its arguments and title stay shown (`session load <session>  Load session`).
`open` suggests project files (fuzzy, like go to file) and `tab` the tab names. On an empty line
↑ recalls the history; ↓ goes into the list. Alt+Enter starts a new line.

The command line follows the active tab. Each tab keeps its own history of the lines typed there (100 lines, for the session), so ↑ in the sql
tab brings back what you ran there, not what you typed in the code tab.

Some panes take plain text from the command line. With the SQL pane or the agent focused, Tab
on an empty line switches to it: the prompt becomes `sql›` or `ask›`, and Enter runs the text as
SQL statements on the active database (one after another, the draft left alone) or sends it to
the agent as a prompt. Tab on an empty line again goes back to commands. Plain lines are kept in
the tab's history and come back as plain text.

Some terminals cannot distinguish every modified key; use the command drawer (Ctrl+Shift+A or Esc) when needed.

### Workspaces

A workspace is a local folder or a folder on a host, as in a desktop editor. Open one from the
`≡` menu at the left of the tab bar, the welcome page (shown when no file is open; its `Start`
lines are clickable), or Alt+O, which lists:

- **Open folder…**: the command line with `workspace open <folder>`, the folders completed as
  you type (`~` is your home folder);
- **Connect to host…**: the host picker (see Remote hosts), or type `user@host` in it; the
  command line then asks for the folder there (the profile's root, else `~/`), which opens as
  the workspace; Tab completes the host and then the folders there (listed over SFTP as you
  type). `~/…` and relative folders are in the home folder; a folder that is not there
  is reported, not opened. In a remote workspace **Open folder…** offers a folder on the same
  host;
- the recent workspaces, local and remote, newest first; Del takes one off the list;
- the sessions saved under a name (`session save <name>`); Del twice deletes one.

Each local folder has a session of its own, so its tabs, open files and panels come back when it
is opened again. Switching saves the session of the one you leave (unsaved files are asked about
first, as on quit). `robotou <folder>` starts in a folder; a plain `robotou` starts with the last
workspace; `robotou --session <name>` with a named session. The recent list is kept in
`<data>/recent.json`.

### Files panel

↑↓ choose, ←/→ fold and unfold, Enter opens a file (or folds a folder), `r` or F5 reads the tree
again. Two keys copy files between this machine and the workspace, which matters most in a remote
workspace (the copy then goes over SFTP):

- `u` (`files upload [--overwrite] <local file>`) copies a file of this machine into the selected
  folder, or the selected file's folder, and selects it;
- `d` (`files download [--overwrite] [local path]`) copies the selected file to this machine: the
  command line is filled in with `~/Downloads/<name>` (your home folder when there is no
  Downloads); a folder given as the path takes the file's name.

A file that is already there is not replaced unless `--overwrite` is given. One copy runs at a
time, in the background, up to 256 MB; the status bar says when it is done.

### Lists and the mouse

In the list panes (Problems, Usages, Debug, Sessions, and the lists of the 2FA and Mail tabs) a
click selects an item, a double click does what Enter does, and the wheel moves the selection.

### Right-click menu

A right click on a pane opens its menu at the pointer: in the editor cut, copy, paste, select all,
go to definition, usages, rename, quick fix, format, comment, undo and redo (a right click outside
the selection moves the cursor there first); in the terminal copy selection and paste, then its
session entries; elsewhere the pane's Esc-menu entries. Every menu ends with `all actions…`, the
command drawer. ↑↓ and Enter, an entry's letter, or a click run an entry; Esc or a click elsewhere
closes it. Shift+F10 opens it from the keyboard.

### Copy and paste

Every pane shares one clipboard: text copied in the terminal pastes in the editor and back. It is
the system clipboard when robotou can open it. When it cannot (over SSH, without a display), copies
are kept for pasting inside robotou and also sent to your terminal with OSC 52. Windows Terminal,
iTerm2, kitty, WezTerm, Alacritty and foot put them on the clipboard of the machine you sit at;
inside tmux, set `set-clipboard on`. The status line says where a copy went.

In the terminal pane, drag over text to select it; releasing the button copies it. A double click
copies the word under the pointer, and a click clears the selection. When the program in it uses
the mouse (vim, htop, tmux with `mouse on`), the drag goes to the program; hold Shift to select
instead. Ctrl+Shift+C copies the selection and Ctrl+Shift+V pastes the clipboard; the program sees
neither. Pasting with your terminal's own paste also works, and the shortcut menu has `y` copy
selection and `p` paste.

A terminal sub-tab closes when its shell ends (`exit`, Ctrl+D), or with Alt+W. Closing the last one
hides the terminal panel; showing it again starts a fresh shell.

**Detach and resume.** Each local shell runs in robotou's own server, on Linux, macOS and Windows
alike, so it can outlive robotou. The server is `robotou server`: robotou starts it when it first
needs it, it keeps the shells (and what runs in them) with their screens, and it exits by itself a
minute after its last shell ends. `robotou server list`, `kill <name>`, `stop` and `status` work
from any terminal; `robotou server uninstall` stops it and removes its files. Shells that robotou kept in tmux before (`tmux -L robotou`) stay there and are
still reattached and listed:

- `detach` (Ctrl+Alt+D) quits and leaves the shells running, here and on a host; what runs in
  them goes on;
- `robotou` again resumes: the last workspace opens with its shells reattached, and a remote
  workspace that was open opens again, connects and reattaches its terminals on the host;
- `quit` ends them, here and on the host; closing a sub-tab (Alt+W) ends its shell;
- switching to another workspace keeps the one you leave running, for when you come back;
- a second robotou in the same folder gets shells of its own: a shell another robotou shows is
  never reattached under it.

**Sessions** (`sessions`, or ≡ → Terminal sessions) is a tab listing the workspace's terminal
sessions kept here and, in a remote workspace, kept in tmux on its host. Each row shows whether a
terminal shows it (green `here`; yellow `elsewhere`, another robotou or terminal; grey
`detached`), how long it has been idle, the program in front, its name and its folder. It lists
them again every 3 seconds while open (`r` at once). Enter shows the session in the terminal
panel; `x` asks `End this session?` with its name and folder, and only `y` ends it (closing its
sub-tab here too). On the host it also lists sessions left under the names robotou used before
each folder had its own (`robotou-<profile>`, `robotou-<profile>-2`), marked `old name`, so they
can be ended.

A kept shell scrolls back in the pane as any other; after a reattach the scrollback starts at the
screen it shows again (a shell still in tmux uses tmux's copy mode instead). `[terminal]
keep_running = false` in `config.toml` turns keeping off: shells then end with robotou, as do
debug sessions and language servers.

## Configuration files

Configuration is read at startup from the directory resolved by `directories::ProjectDirs` for
`robotou`. Typical locations:

- Linux: `$XDG_CONFIG_HOME/robotou`, or `~/.config/robotou`.
- Windows: `%APPDATA%\robotou\config`.
- macOS: `~/Library/Application Support/robotou`.

Set `ROBOTOU_HOME` to a folder to keep everything elsewhere: configuration in `$ROBOTOU_HOME/config`,
and sessions, logs and other data in `$ROBOTOU_HOME/data`. The tests use this to stay out of your
real folders.

`config.toml` holds LSP, Agent/provider and browser settings; `keymap.toml` holds key overrides.
The **settings** workspace shows the resolved paths and configuration help. Opening the workspace
alone does not read or create the files; choose a file explicitly. Keep API keys in environment
variables, not in configuration or sessions.

| Action | Command / key |
| --- | --- |
| Edit/create `config.toml` | `settings`, or `c` on the overview/help page |
| Edit/create `keymap.toml` | `settings keymap`, or `k` on the overview/help page |
| Validate and save | Ctrl+S / `settings save` |
| Reload the on-disk version | `settings reload` |
| Close the draft | `settings close` |
| Switch between the two files | Alt+Left / Alt+Right |
| Help / return to editor | F1 / `settings help` |
| Scroll help or validation errors | PgUp / PgDn |

Edits remain drafts until an explicit save. Leaving, switching files, closing or quitting with a dirty
draft prompts for **s** (save), **d** (discard) or Esc (cancel). For workspace navigation/quit, repeat
the original action after resolving the prompt. Validation failures retain both the draft and the
previous file; Esc returns from the error details to editing. Find/replace, undo/redo and clipboard
use the existing editor. TOML comments start with `#`; the generic Ctrl+/ `//` shortcut is disabled.

Saving validates the same LSP, Agent/provider, browser and keymap rules used by startup. Invalid
Agent/browser value types are now rejected rather than silently defaulted. Provider endpoints and
browser search URLs must be HTTP(S); browser home also accepts `about:`. Comments and unrelated
configuration sections are saved exactly as edited, without reserializing the document.

External creation, modification or deletion since opening is a conflict, not permission to overwrite.
Use reload and explicitly discard the stale draft to review the current file before reapplying edits.
Saves use a synced temporary file in the same directory and atomic replacement (new files are created
without overwriting an existing path). Conflict detection is optimistic: it does not serialize a
non-cooperating external writer that races the final comparison/rename. Read-only and symlink files
are refused; the editor accepts UTF-8 files up to 1 MiB.

A successful save shows **RESTART REQUIRED**. No live component is reconfigured. Settings drafts are
not persisted in sessions; environment secret values are never fetched by the settings editor.

Example `config.toml` using a local Ollama instance (install/pull the chosen model separately):

```toml
[agent]
provider = "ollama"
max_tool_rounds = 25
show_pages = true

[providers.ollama]
model = "llama3.1"
base_url = "http://localhost:11434/v1"

[browser]
search_url = "https://www.bing.com/search?q={}"  # the default
engine = "auto"       # auto (Chromium when found) | chromium | text
# chromium = "/usr/bin/chromium"   # instead of looking for one
graphics = "auto"     # pixel view: auto | kitty | sixel | iterm2 | octants | halfblocks

[update]
check = true          # look for a newer build once a day at start (release builds only)
auto = false          # and install it, for the next start

[files]
icons = true          # icons before names in the files tree; false if your font shows boxes

[lsp.rust]
command = ["rust-analyzer"]

[lsp.python]
enabled = false
```

### Language

robotou's own text can be shown in English, Simplified Chinese (简体中文) or Japanese (日本語):

```toml
[ui]
language = "auto"   # auto (default): the system's; or "en", "zh-CN", "ja"
```

`auto` takes the language from `LC_ALL`, `LC_MESSAGES` or `LANG` (the first that is set), else
from the system's own setting (Windows, macOS). Any other language falls back to English. The
setting is read at startup, so it takes effect after you restart robotou.

The following are translated:
- the status bar's mode name
- the key hints
- the command drawer: categories, command titles and what Enter does
- the menus
- the welcome page
- the Settings page and the provider wizard
- messages in the status bar, errors, and the command line's own output (`robotou update`, say)
- the SQL, Sessions, 2FA codes, Mail, Problems, Usages and Debug panes
- the files, git, terminal and editor panes: their messages, the find bar and the notes the
  terminal writes when a connection drops
- the agent, web, remote host, language server and debugger messages, and the `about:` pages

Never translated: what you type (commands, SQL), file names, what programs, language servers
and debuggers print (git's errors, SQLite's), web pages, and what the agent's tools tell the
model. One exception: when a tool fails because git or the host connection failed, the model
may see that error in your language.
What you type stays the same in every language: command words (`sql connect`, `split`), tab
names and file names are never translated.

## Remote hosts (in progress)

Remote workspaces are being built (M7). You can connect to a host, browse a project on it, and
edit and save its files, use a terminal on it that survives a lost connection, use git on it, run builds and tests on it, and let the agent work on it. Hosts are configured in
`config.toml`; how to reach them (address, port, user, keys, jump hosts) stays in `~/.ssh/config`,
which `ssh` reads itself:

```toml
[[remote.hosts]]
id = "dev"                   # letters, digits, -, _ or .
destination = "deb@dev"      # an SSH config alias or user@host
root = "/home/deb/project"   # absolute path on the host
name = "Debian dev box"      # optional
forwards = ["8080"]          # optional: ports forwarded while it is open
```

robotou runs the system `ssh` non-interactively: the host must already be in `known_hosts` and
accept key or agent login without a prompt. Host key checking is never turned off.

| Action | Command |
| --- | --- |
| Open a folder on a host as the workspace (pick or type a host, then the folder) | `remote open` |
| Open a profile's root, or a host's home directory | `remote open <profile id, alias or user@host>` |
| Open another folder there | `remote open <host> <folder>` (`~/p`, `p` or `/srv/p`) |
| Back to the local project (the connection stays) | `remote close` |
| A terminal on the host, in the workspace's root | `remote terminal` |
| Run a build or test on the host | `term run <command>` (in a remote workspace) |
| Send files whose save did not reach the host | `remote push` |
| After a conflict: replace the host's file with yours | `remote overwrite` |
| After a conflict: take the host's file instead of yours | `remote revert` |
| Compare your copy with the host's file | `remote diff` |
| Pick a port the host listens on and forward it here (Enter again stops it) | `ports` (Ctrl+Alt+P, or ≡ → Ports) |
| See and end the workspace's terminal sessions, here and on the host | `sessions` (or ≡ → Terminal sessions) |
| Forward a local port to the host | `remote forward 8080`, `8080:3000` or `15432:db:5432` |
| Stop forwarding / list forwards | `remote unforward <port>` / `remote forwards` |
| Connect only (pick a host) | `ssh connect` |
| Connect to a host directly | `ssh connect <alias or user@host>` |
| Disconnect | `ssh disconnect` |
| Show the connection | `ssh status` |

While connected, the status line shows the host and what it has, e.g.
`SSH dev: connected · Linux x86_64 · tmux 3.5a · git · sftp`. An unreachable host, or one whose
connection is lost, is tried again by itself up to 3 times with a countdown (1 s, 2 s, 4 s); then
it gives up, says so, and `ssh connect <host>` tries again. An unknown or changed host key, or a login that
needs a password, shows `action needed` and is never retried.

In a remote workspace the files tree and go-to-file list the project on the host over SFTP, with
the same rules as locally (`.gitignore` applies, `.git` is hidden), loading folders as you expand
them. Opening a file copies it into a local cache, `<data>/remote/<profile>/<root>/…`, and the
editor works on that copy. Saving writes the copy, then sends it to the host: the new text goes to a
temporary file next to the original, which is then renamed over it, so the host's file is never
half written, and it keeps its permissions. The status line says `saved to the host: <file>`.

- If the host's file **changed since you opened it** (its size, time or contents differ), nothing
  is overwritten: you get `NOT saved to the host … changed on the host`, and both versions are
  kept. `remote overwrite` replaces the host's file with yours; `remote revert` takes the
  host's file into the editor (refused while you have unsaved changes).
- If the save **cannot be done** (the host is unreachable, the folder is read-only, …) your text
  stays in the local copy, marked unsent; `remote push` sends it when it can.
- Unsent and conflicting files are counted on the status line (`1 not on host`) and kept in a
  journal next to the cache, so closing the workspace or quitting loses nothing. A kept copy is
  never fetched over; reopening the file shows your version.
- **Offline:** when the host cannot be reached, a file you opened before opens from the cache
  (the status line says `offline: …`), and saving keeps your text here. A file operation that
  fails because the connection is gone makes the connection check itself; once the host is back,
  queued saves are sent by themselves (still checked for conflicts), as they are when the
  workspace opens. `remote push` sends them by hand.
- `remote diff` shows the host's current text against yours in a read-only tab, without
  changing either, to decide a conflict before `remote overwrite` or `remote revert`.
- Not handled yet: saving through a symbolic link on the host is refused, and a replaced file
  gets your user as owner. SFTP cannot check and replace in one step, so a change on the host in
  the few milliseconds between the last check and the rename can still be overwritten.
- Copies of remote files are not reopened from a session.
- **Language servers run on the host:** for a remote workspace robotou starts the configured
  server (e.g. `rust-analyzer`) with `ssh <host> -- cd <root> && exec "$SHELL" -lc <server>`, so
  it must be on your login PATH there. File paths in its messages are mapped between the cache and
  the host, so diagnostics, hover, completion and going to a definition work; a definition in a
  file not opened yet is fetched first. After an outage the servers are started again. A rename
  that would change files not fetched yet is not applied (open them first).

**Ports** (`ports`, Ctrl+Alt+P, or ≡ → Ports) lists the TCP ports the host listens on (from
`ss`, `netstat` or `lsof`, with the program when the host says), the forwards running first
(⇄). Enter forwards a port to the same port here, or the next free one when something here holds
it, and stops a forward; the popup stays open. Typing filters, or types a rule such as `8080:3000`.

**Port forwards** listen on `127.0.0.1` only, never on the network: `remote forward 8080` makes
`http://127.0.0.1:8080` reach port 8080 on the host (`8080:3000` reaches its port 3000,
`15432:db:5432` reaches `db:5432` as the host sees it). A port another program already uses is
refused, not taken. A forward whose connection is lost comes back by itself (up to 3 tries, 1 s
doubling; then `remote forward` starts it again); one the host refuses stops and says why. A profile's `forwards` are started when its
workspace opens; all forwards stop on `remote close`, `ssh disconnect` or another host. The
status line shows `forwards up/total`.

While a remote workspace is open:

- sessions keep the local project, so the next start opens it as before;
- the terminal panel is on the host: showing it (Alt+F12) opens a terminal there, and Alt+T or
  `term new [name]` opens another (`<profile> (remote) 2`, … each its own tmux session). Local
  sessions restored from the last run stay until closed; no new local shell starts;
- `remote terminal` opens a sub-tab `<profile> (remote)` in the terminal panel. When the host
  has robotou with its terminal server (`~/.robotou/bin/robotou`, or `robotou` on its PATH), or
  tmux, it is the workspace's own kept session, `robotou-<profile>-<folder>-<hash of the root>`
  (two folders on one host never share one), in robotou's server there (a session tmux keeps
  already stays in tmux); `ssh status` shows `robotou server` when the host has it. What runs in
  it keeps running if the connection drops, the sub-tab shows `(reconnecting in Ns)` and reattaches by itself (up to 3 tries, 1 s doubling;
  then it shows `(ended)` and the session keeps running on the host),
  and `remote terminal` later, even after `detach`, reattaches to it; `quit` ends it. Typing `exit`
  in it ends it for good. Without either it is a plain login shell, which ends with the
  connection. `remote close` closes the sub-tab and leaves the session running on the host (end
  it with `exit`, in the Sessions tab, or with `robotou server kill <name>` there);
- `remote server install` puts robotou's terminal server on a host that has neither (robotou
  suggests it once when you connect to one): it says what it will upload and where
  (`~/.robotou/bin/robotou`, no root), and runs only when you give the command again within 30
  seconds. It takes the newest nightly for the host (a static build for Linux x86_64 or arm64, or macOS
  arm64), checks its
  SHA-256 here and on the host and that it runs there, then reconnects so `ssh status` shows it.
  `remote server remove` (also asked twice) stops that server, ending the terminals it keeps, and
  deletes what install put there;
- tmux takes Esc, like any full-screen program; robotou's shortcuts still work, and the hint line
  says so: Alt+F12 leaves the terminal panel, Ctrl+Shift+A opens the actions;
- the git panel shows the repository on the host: log, changes, diffs, staging, commit and push
  all run there (`ssh <host> -- cd <dir> && git …`, never prompting), and changed files are
  coloured and badged (M, A, U, D; ● on a folder holding changes) in the files tree. A repository whose top level is above the workspace root works
  too. The editor's change marks in the gutter are not shown for remote files yet;
- `term run <command>` types the command into the remote terminal (opening it when needed), so it runs
  on the host in the project root under your login shell, with its PATH (`~/.cargo/bin` and the
  like). It is never run in a local shell: without a connection it is refused with the reason;
- a SQLite database in the workspace opens from the files tree (Enter or a click: `.db`,
  `.sqlite`, `.sqlite3`, `.db3` go to the SQL tab, not the editor), from the SQL tab's form (`+`
  in its tree, or `sql new`), or with `sql connect <path>` / `sql create <path>` (relative to
  the workspace, or under its root on the host): robotou fetches a copy into the cache
  (up to 512 MB) and opens it; after each write (with no transaction left open) the copy is
  sent back with the same conflict check as your saves. Connecting again uses the open copy;
- new panes start in the local project;
- the agent works on the host: `read_file` copies the host's file into the cache (as opening it
  does); `write_file` and `edit_file` write that copy and save it to the host with the same
  conflict check as your saves, and the agent is told whether the host has it; `list_dir`,
  `search_text` (`git grep`, or `grep`, on the host, extended regular expressions), `git_status`
  and `git_diff` run on the host; `run_command` runs on the host in the root under your login
  shell, without a terminal (a timeout stops the ssh session; the command may keep running on
  the host). `get_diagnostics` has nothing yet: language servers do not check remote files. The
  approval preview of an edit to a file the agent has not read says so, since the host's text
  is fetched only when you approve;
- `ssh disconnect`, or connecting to another host, closes the remote workspace.

## Language servers

Install the servers you need separately and make them available on PATH:

| Language | Default command |
| --- | --- |
| Rust | `rust-analyzer` |
| Python | `pyright-langserver --stdio` |
| TypeScript / JavaScript | `typescript-language-server --stdio` |
| C / C++ | `clangd` |
| Go | `gopls` |
| TOML | `taplo lsp stdio` |

Use `[lsp.<language>] command = [...]` to override a command, or `enabled = false` to disable it.
`lsp` shows server status; `lsp restart` restarts the server for the current file.
Ctrl+Space completes, Ctrl+Q shows documentation, Ctrl+B jumps to a definition,
Alt+F7 finds usages, Shift+F6 renames, and `editor format` formats.
Ctrl+click opens URLs, not definitions. A completion that is a snippet (for example
`answer(${1:x})`) inserts its text with the first field selected: type over it, Tab goes to the
next field and Shift+Tab back, and the last Tab (or Esc, or moving out of the field) ends it.
Completion and parameter help pop up on the characters each server declares (`.`, `(`, …).

## Debugging

Debugging uses gdb's own Debug Adapter Protocol server (`gdb -i dap`), so it needs GDB 14 or
later on PATH. Build the program with debug info first (`cargo build` does), then:

| Key / command | Does |
| --- | --- |
| F9 | Sets or clears a breakpoint on the cursor line |
| `debug <program> [args…]` | Starts the program (path relative to the project) under gdb |
| F5 | Continues; with no session, starts the last program again |
| F10 / F11 / Shift+F11 | Step over / into / out |
| Shift+F5, `debug stop` | Stops the program |
| `debug pause`, `debug show` | Pauses it; shows the Debug pane |

Breakpoints show in the editor's gutter: `○` until gdb finds code at the line, then `●`. The
paused line gets `▶` and a tint, and the editor goes there when the program pauses. The Debug
pane lists the stack, the selected frame's variables, the breakpoints and the program's output.
Enter on a frame shows its variables and place, on a variable expands or collapses it, and on a
breakpoint opens its line. Registers load only when asked for (Enter on their row). Breakpoints
are kept between runs, not between sessions of robotou.

In a remote workspace, gdb runs on the host (through your login shell, in the workspace's root
there), so gdb and the built program must be on the host: build there first, e.g. in the remote
terminal. Paths are mapped both ways, so breakpoints set in the cached copies work, and stepping
into a file you have not opened fetches it. A debug session does not survive a lost connection
(gdb runs under that `ssh`); start it again with F5 once the host is back. Closing the remote
workspace stops it.

## Agent

Preset providers are `claude`, `openai`, `ollama`, `gemini` and `openrouter`. Their usual credential
variables are `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, none for local Ollama, `GEMINI_API_KEY` and
`OPENROUTER_API_KEY`, respectively. Choose a model your endpoint supports with `agent model <id>`.

The provider wizard sets one up without editing TOML: `settings providers`, or `p` in the
Settings tab. Pick a provider (a preset, or any OpenAI-compatible server), its model and where
its key comes from: pasted (saved to `<config dir>/keys/<provider>.key`, readable by you only),
an environment variable, or a command. `t` sends one short request to check the endpoint, the
model and the key before anything is saved; `d` also makes it the default provider. Enter writes
`[providers.<name>]` into config.toml, keeping your comments and other settings. config.toml
never holds the key itself. Like other settings, it applies after a restart.

Custom OpenAI-compatible endpoint:

```toml
[providers.local]
kind = "openai"
base_url = "http://localhost:1234/v1"
model = "your-installed-model"
api_key_env = "" # no key; otherwise give the environment variable name, not its value
```

Instead of keeping a key in an environment variable, a provider can get it from your password
manager with `api_key_command`, a command that prints the key on its first line. It runs without
a shell and must not ask for input (it gives up after 15 s). It runs the first time a request
needs the key, and the key then stays in memory only; robotou never writes or logs it. A rejected
key (HTTP 401/403) makes it run again once, for rotated keys.

A key file works the same way: `api_key_file = "~/.config/robotou/keys/openai.key"` (what the
wizard writes for a pasted key). Its first line is the key. On Unix it must be readable by you
only (`chmod 600`), or robotou refuses it. A 401/403 reads it again.

The order is: the environment variable, when set, then `api_key_file`, then `api_key_command`.

```toml
[providers.claude]
api_key_command = ["pass", "show", "robotou/anthropic"]
# 1Password: ["op", "read", "op://Private/Anthropic/credential"]
# GNOME keyring / KWallet (Secret Service): ["secret-tool", "lookup", "service", "anthropic"]
# macOS Keychain: ["security", "find-generic-password", "-s", "anthropic", "-w"]
```

Use `agent new [provider]`, `agent provider <name>` and `ask <text>`.
Mentions attach `@file path`, `@selection`, `@problems`, `@terminal`, `@page` or `@sql` (the open
database, the SQL draft and the first 50 rows of your last result).
Read-only local tools run automatically; edits, shell commands and network tools require approval.
Review the diff or exact command before approving. `agent log` shows the current chat's tool log.
Chats and attached context are saved in sessions; treat session files as potentially sensitive.

## SQL (SQLite)

The SQL workspace holds one database connection and one editable draft. Commands work from any tab
and switch to SQL. Paths are literal file paths; no SQLite URI parameters or remote databases.

| Action | Command / key |
| --- | --- |
| Open an existing database, read-only | `sql connect <path>` |
| Reconnect the last path, read-only | `sql connect` |
| Explicitly create a new file (refuses existing paths) | `sql create <new-path>` |
| Close the active database / stop active work | `sql close` |
| Switch database, or list them | `sql use <number\|name>`, `sql use` |
| Add a database with a form (name, file, create, read only, colour), saved and opened | `sql new`, or `+ new connection` in the tree |
| Edit the active database's saved connection / remove a saved one | `sql edit` / `sql forget [name]` |
| Open the demo database (users, issues, commits; made on first use) | `sql demo` |
| Show or hide the tree of databases and tables (it takes the focus) | Alt+B / `sql tree` |
| Move the focus: tree, draft, results | F6 |
| Request writable mode | `sql writable`, then Enter to confirm or Esc to reject |
| Reconnect read-only | `sql readonly` |
| Run the selection, or the statement under the cursor | Ctrl+Enter / `sql run`, or Esc / `r` |
| Run every statement (of the selection, or the draft) in turn | Ctrl+Shift+Enter / `sql run-all`, or Esc / `u` |
| Cancel current operation | Esc / `sql cancel` |
| Begin a transaction (writable mode) | `sql begin` (or `BEGIN` in the draft) |
| Commit / roll back the open transaction | `sql commit` or Esc / `o` / `sql rollback` or Esc / `n` |
| Refresh tables and views | `sql tables` |
| Statements run on this database, newest first; Enter adds one to the draft | `sql history [words]`, or Esc / `i` |
| Show or hide the log of statements run this session | Alt+L / `sql log`, or Esc / `m` |
| Table structure: columns, indexes, keys, triggers, checks, CREATE | Enter on a `sql tables` row, or `sql structure <table>` |
| Inspect columns only (`pragma table_info`) | `sql columns <table>` |
| Browse a table page by page | `v` on a `sql tables` row, or `sql go <table>`; in the menu (Esc /, or right click), "show all rows" opens the table selected in the tree or list (`sql rows`) |
| Data view: next / previous page | `n` / `p` (results focused) |
| Results: move the cell cursor | arrows (the columns shown follow it), or a click |
| Data view: edit the selected cell (writable mode) | Enter or F2, type, Enter keeps / Esc drops; `sql null` sets NULL |
| Data view: add a new row | `+` or Insert |
| Data view: mark the selected row deleted (again: unmark) | Delete |
| Data view: save the edits (shows the statements first) / drop them | `sql save` or Esc / `p`, Enter / `sql discard` |
| Data view: filter (a WHERE expression; empty clears) | `f`, or `sql filter <expression>` |
| Data view: sort (ascending, descending, off) | `s` (the selected column), a click on a header, or `sql sort [column [asc\|desc]]` |
| Switch query / results focus | F6 |
| Move through result rows / columns | arrows, PgUp/PgDn, Home/End, mouse wheel |
| Copy the result as CSV, JSON, Markdown or INSERTs | `sql copy <csv\|json\|md\|sql> [table]`, or Esc / `y` |
| Write the result to a new file | `sql export <csv\|json\|md\|sql> <new-path>`, or Esc / `x` |
| Save draft and connection path in the session | Ctrl+S / `session save` |

The draft is highlighted as SQL: keywords, strings and `x'…'` blobs, quoted names, numbers,
comments, parameters (`?1`, `:name`), NULL / TRUE / FALSE and operators. `.sql` files in the code
tab are highlighted the same way.

The draft completes as you type: after FROM, JOIN, UPDATE or INTO the tables and views, after
SELECT, WHERE, SET, ON, … the columns of the statement's tables (then keywords and functions), after
`alias.` or `table.` that table's columns, and keywords and functions elsewhere. The popup opens on
the second letter of a word and after `.`; Ctrl+Space opens it anywhere. Tab or Enter inserts the
selected name (quoted when it needs quotes), Esc closes it. Only the statement the cursor is in is
read. The tables come from the open database, read after connecting, after a CREATE, ALTER, DROP or
ROLLBACK you run, and on `sql tables` (for changes made elsewhere); that read is not in the log.
It keeps the first 1,000 columns (by table name), so in a larger schema later tables complete
without their columns.

The tree on the left (when the pane is at least 60 columns wide) lists the databases: `●` open,
`○` closed, `[W]` writable, `tx` with an open transaction, the active one in bold. Under an unfolded
database are its tables and views; under an unfolded table, its columns with their type, `🔑` in the
primary key, `⚡` indexed and `→ table.column` for a foreign key. In the tree: ↑/↓ move, → unfolds
(and opens a closed database), ← folds or goes up, Enter makes a database the active one, shows a
table's structure or puts a column's name in the draft, `v` browses a table, and `+ open a database`
asks for a path. A click selects a row; a second click folds or unfolds it.

Saved connections live in `connections.toml` in the config folder, written by the connection
form and readable by hand:

```toml
[[databases]]
name = "shop"
path = "/home/me/shop.db"
read_only = true   # sql writable is refused for it
color = "green"    # red, green, yellow, blue, magenta, cyan or #rrggbb
```

The tree lists saved databases even when they are closed (`▸ ○ shop`, in their colour); Enter opens
one. An open database that is saved shows under its saved name, also in `sql use`. In the form,
Tab or ↑/↓ move between fields, Space ticks Create or Read only and changes the colour, Enter
checks the file (it must exist, or must not when Create is ticked), saves the entry and opens the
database, and Esc closes the form. A `connections.toml` that cannot be read is reported and never
overwritten. `sql demo` makes `robotou-demo.db` in the data folder on a background thread the first
time (40 users, 80 issues, 80 commits, with foreign keys, a unique index and CHECK constraints) and
opens it; later it opens the same file, changes included.

Several databases can be open at once. `sql connect <path>` (and `sql create`) opens another one
beside those already open and makes it the active one; a path already in the list is switched to.
The draft, the results, the data view and every command work on the active database; the header
says which (`SQL 2/3`) and how many of the others hold an open transaction. The others stay open as
they are, transactions included, so `sql use` back finds them unchanged; switching clears the
results and is refused while a statement runs or the data view has unsaved edits. `sql close`
closes the active one and moves to another (the last one keeps its path, so `sql connect` reopens
it). The agent's `sql_query` and `@sql` use the active database. Sessions keep the list, reopened
closed.

The draft reuses editor selection, undo/redo, clipboard, find/replace and go-to-line. It is not a file;
Ctrl+S saves the session. Use `--` or `/* ... */` for SQL comments (the generic editor's Ctrl+/ comment
shortcut is disabled here). Bound parameters are not supported yet.

When a statement from the draft fails, the place SQLite names is underlined in red (the name in
`no such table: t` when SQLite gives no place), and the error shows in the status line while the
cursor is on it; F2 jumps to it. Editing the draft or running again removes it. Errors show
SQLite's own message (`no such column: nope`).

Statements end at `;` (not inside strings, quoted names, comments, or a trigger's `BEGIN … END`).
Ctrl+Enter runs the statement the cursor is in; on a blank line or comment it runs the nearest
statement before the cursor (the first, above it). A selection runs exactly as selected, and must
be one statement. Run all sends the statements one at a time and shows the last result. It stops at
the first error or at Esc; statements that already ran are not undone unless you began a
transaction first (`sql begin`), when `sql rollback` undoes them. Ctrl+Shift+Enter needs a terminal that reports Shift with Enter; otherwise use
`sql run-all`.

Results retain at most 1,000 rows and approximately 4 MiB of cell/column payload. Truncation is shown
in the status message; strings are quoted so `NULL`, `""` and `"NULL"` remain distinct. Text payloads
are capped at 4,096 bytes per cell and blobs show their byte count. Table columns are clipped to the
available display width (up to 23 cells each); horizontal navigation switches visible columns, not
characters within a value. Full-value inspection is deferred.

`sql copy` and `sql export` write the rows the result holds, so a result cut at 1,000 rows or
4 MiB exports only those (the status line says so). CSV follows RFC 4180 (CRLF, NULL as an empty
field); JSON is an array of objects; Markdown is a table. Cells the result could not hold exactly,
text cut at 4,096 bytes and blobs, are written as `text…` and `<blob N bytes>`, and the status line
counts them. SQL INSERTs refuse such results instead, since running them would store wrong data.
INSERTs go into `query_result` unless `sql copy sql <table>` names a table; `sql export` names it
after the file (`people.sql` gives `people`). Copies also stay in the draft's clipboard, so Ctrl+V in
the draft works without a system clipboard (over SSH, for example); use `sql export` to get them
elsewhere. `sql export` never overwrites an existing file.

Writes require explicit confirmation and the header shows `WRITABLE!`. Cancellation is best effort,
**not undo**: completed writes may persist. Database creation already in progress is not undone by
cancelling.

Statements commit as they run unless a transaction is open. `sql begin` (or `BEGIN` / `SAVEPOINT`
typed in the draft) opens one; the header then shows `● TRANSACTION, N rows changed` until
`sql commit` or `sql rollback` (or `COMMIT` / `ROLLBACK` in the draft) ends it. The count is the
rows your statements inserted, updated or deleted since it began; schema changes count none. While it
is open, disconnecting, reconnecting and `sql writable` are refused (dropping the connection would
roll it back), and quitting asks once more. A failed statement leaves it open; cancelling a statement
inside it makes SQLite roll the whole transaction back, and the status line says so. The data view and
the agent's `sql_query` use the same connection, so they see the uncommitted rows. A transaction keeps
the file locked against other writers until it ends.

The agent can read the open database with its `sql_query` tool, without asking: one statement that
SQLite confirms cannot write (SELECT, WITH, VALUES, EXPLAIN) or an introspection pragma
(`PRAGMA table_info(t)`, …), even when you enabled writable mode. Writes, transaction control and
other pragmas are refused and left to you. It runs on the same connection, so it waits while your
query runs ("busy"); your draft and results are not touched. It gets at most 500 rows (50 unless it
asks) as a Markdown table.

History keeps the statements you run (Ctrl+Enter, run all), per database file, in
`<data>/sql-history.json`: the last 500 (and 256 KiB) per database, for the 20 databases used most
recently. Statements over 16 KiB are not kept. The pane's own queries (`sql tables`, …) and the
agent's are not kept. `sql history users select` lists only statements containing every word.
Like drafts, history can hold sensitive literals; on Unix the file is readable only by you. Delete
it to clear the history. A damaged file is reported and left as it is, never overwritten.

The structure view lists, one row each as `section | name | definition`: columns (type, NOT NULL,
default, primary key position, generated), indexes (with the columns, `(expression)` for expression
terms, and whether they back a primary key or UNIQUE constraint), `references` (this table's
foreign keys, by the table they point at), `referenced by` (other tables' foreign keys to this one),
triggers, CHECK constraints, and the CREATE statement one line per row. Enter on a `references` or
`referenced by` row opens that table's structure. It is one read-only query, so Esc cancels it,
it shows in the log as `schema`, and `sql copy` copies it. Rows are not counted (that scans the
whole table): run `SELECT count(*) FROM t` for that. Text over 4,096 bytes per cell is cut, so a
very long CREATE statement ends in `…` and CHECKs after the cut are not listed.

The data view shows 200 rows at a time and fetches one more to know whether another page follows,
so `rows 1–200+` means there is more. Filters and sorts start again at the first page; the sorted
column's header shows ▲ or ▼. The filter is your own SQL, used as `WHERE (<filter>)`, and
`sql filter` takes the rest of the line exactly as typed, quotes included (`sql filter name = 'bob'`); the page
runs read-only even in writable mode, and as one statement only, so a filter cannot change the
database. The data view leaves your draft alone and stays available after other queries: `sql filter`,
`sql sort` and paging go back to it. Its pages show in the log as `view`. A table without a
primary key shows its `rowid` first (as `_rowid_` or `oid` if a column is named `rowid`), since
that is how an edited row is found again.

In writable mode a table's cells can be edited in the data view. The arrows move a cell cursor
(the selected cell is shown reversed) and Enter edits that cell: type, Backspace, Ctrl+U clears,
Enter keeps the value and Esc drops it. Text is stored as typed and the column's type converts it as an INSERT
would (`42` into an INTEGER column is the number 42); `sql null` sets NULL. Delete marks the
whole row to be deleted. `+` (or Insert) adds a new row after the page's rows, in green, its
cells showing `DEFAULT` until given a value; Delete drops it again. Changed cells show in yellow
and deleted rows struck through, also after paging, filtering or sorting. Views, and cells the result holds only in part (text over 4,096
bytes, blobs), cannot be edited; use UPDATE in the draft. A row needs its whole primary key (or
rowid) to be edited.

`sql save` (Esc / `p`) lists the UPDATE, DELETE and INSERT statements (a new row sets only the
cells given a value, the others take the column's default); Enter runs them inside
`SAVEPOINT robotou_save` … `RELEASE robotou_save`. Each must change exactly one row: if one fails,
or changes no row because someone else changed or deleted it since the page loaded, everything is
rolled back to the savepoint, nothing is saved, and the edits stay in the grid. Saved, the page
reloads. In an open transaction (`sql begin`) the save becomes part of it and waits for
`sql commit`. Unsaved edits block opening another table, disconnecting and reconnecting, and
quitting asks once more; `sql discard` drops them. Save statements show in the log as `edit`.

The log strip at the bottom of the SQL pane shows the last statement sent to the database; Alt+L
opens the last 12. It lists everything run this session, with who asked for it: `you`, `schema`
(`sql tables`, `sql columns`) or `agent` (its `sql_query`), the UTC time it finished (`09:41:07Z`),
how long it took, and the rows, changes or error (in red). Rows ending in `+` were cut off. The log
keeps 1,000 entries in memory and is not saved.

Everything from the earlier SQL implementation has been ported; see
[the porting guide](milestones/m6-sql-port.md) for how the pieces fit.

Session restore keeps only the path and draft, not results, credentials, writable mode or live handles.
Restored SQL panes stay disconnected until `sql connect`, and never replay saved SQL. Old SQL
placeholder sessions automatically upgrade to the real pane. Drafts may contain sensitive literals;
treat session files accordingly.

## 2FA codes (OTP tab)

The `otp` tab (or `otp` on the command line) shows two-factor codes: TOTP (SHA1, SHA256 or
SHA512, 6 to 10 digits, any period), counter-based HOTP and Steam Guard codes.

They are kept in one encrypted file, `<data dir>/otp/codes.json`, readable only by you. The
first visit asks for a passphrase (at least 8 characters, typed twice); it cannot be recovered.
Each run asks for it once, and the tab locks again after 10 minutes without a key press here,
or with `L`. Unlocking takes about a second: the key is derived with Argon2id (256 MiB).

The file is an Ente Auth encrypted export (Argon2id and XChaCha20-Poly1305), so Ente Auth
imports it with the same passphrase (import, choosing an Ente Auth encrypted export).

| Key | Action |
| --- | --- |
| ↑↓, PgUp/PgDn | Choose |
| Enter or `c` | Copy the code |
| `/` | Filter by name (Esc clears) |
| `a` | Add one `otpauth://` URI (paste it) |
| `i` | Import a file |
| `d` | Delete, after `y` |
| `n` | Next code of a counter (HOTP) entry |
| `L` | Lock |

`i` imports either of Ente Auth's exports (its data export, encrypted or plain): the encrypted one
asks for its export password, the plain text one is a list of `otpauth://` URIs, which most
other authenticator apps export too. Tab completes the file's path as a shell does (`~` is your
home folder; several matches are listed). Codes already in the vault are skipped, and lines that
are not codes are counted and named. Delete a plain export once imported: it holds every
secret unencrypted.

## Mail

The `mail` tab (or `mail` on the command line) reads and sends mail over IMAP and SMTP. Like the
`otp` tab, it belongs to you, not to a workspace: it is the same in a local and a remote
workspace, and it connects from the machine robotou runs on.

Accounts and their passwords or tokens are kept in one encrypted file,
`<data dir>/mail/accounts.json`, readable only by you, in the same format as the 2FA vault but
with a passphrase of its own (use a different one). The first visit asks for it (at least 8
characters, typed twice); it cannot be recovered. Each run asks for it once, and the tab locks
again after 10 minutes without a key press here (not while you are writing), or with `L`.

### Adding an account

`A` opens the account form. Type the address: for Gmail, Outlook.com/Hotmail, iCloud, Yahoo,
Fastmail, QQ, 163/126/yeah.net and Aliyun the servers are filled in, and the form says what to
sign in with; for other domains it guesses `imap.<domain>` (TLS, 993) and `smtp.<domain>`
(TLS, 465), which you can change. Tab and Shift+Tab move between fields, ←→ change a choice,
`Ctrl+S` adds the account.

- **Password**: your password, or the app password or authorization code most providers want
  for IMAP (Gmail, iCloud, Yahoo, QQ, 163 and others: see their security settings).
- **Microsoft** (Outlook.com, Hotmail, Microsoft 365): Microsoft no longer accepts passwords
  for IMAP and SMTP, so robotou signs in through your browser (OAuth2). Leave *Client ID* empty
  to use Thunderbird's public client ID: Microsoft's sign-in page then names Mozilla
  Thunderbird, and a Microsoft 365 organisation may need its admin to allow Thunderbird.
  Mozilla can change or restrict that ID, so for your own you can register an app: in the
  Azure portal, *App registrations*, new registration, accounts in any organizational
  directory and personal Microsoft accounts; add a *Mobile and desktop applications* platform
  with the redirect URI `http://localhost`; under *API permissions* add `IMAP.AccessAsUser.All`
  and `SMTP.Send` (Office 365 Exchange Online) and `offline_access`.
- **Google**: a *Desktop app* OAuth client from the Google Cloud console, with the Gmail API
  scope `https://mail.google.com/`; give its client ID and client secret (a desktop app's
  secret is not secret). An app password works too, without any of this.

The browser sign-in comes back to a port on this machine, so it works where robotou runs on
your own computer. When it cannot come back (robotou over SSH, or the browser ends on a page
that does not load), copy that page's address from the browser, paste it into the tab and
press Enter: the code in it finishes the sign-in. `Tab` copies the sign-in address, to open
it in a browser yourself. The refresh token is kept in the vault; access tokens are renewed
as needed.

TLS uses the same certificate roots as robotou's web requests and always checks the server's
certificate. An unencrypted connection is only allowed to this machine (a local bridge).

### Reading and writing

| Key | Action |
| --- | --- |
| ↑↓, PgUp/PgDn | Choose |
| Enter | Read (marks it read) |
| `c` | Write a new message |
| `r`, `R` | Reply, reply to all (without your own address) |
| `f` | Forward |
| `d` | Delete, after `y`: to the trash, or for good when already there |
| `u` | Read / unread |
| `s` | Star |
| `g` | Refresh |
| `M` | Show 50 more |
| `F` | Folders |
| Tab, Shift+Tab | Next or previous account |
| `A`, `X` | Add an account, remove this one (after `y`) |
| `L` | Lock |

A message is shown as text; mail with only HTML is shown as its text. Its attachments are listed
with numbers: `1` to `9` save one (the path is asked, `~/Downloads` by default; existing files
are not overwritten). While reading, `r`, `R`, `f` and `d` work as in the list and Esc goes back.

While writing, Tab moves between To, Cc, Bcc, Subject and the message; addresses are separated
with commas. `Ctrl+S` (or `Ctrl+Enter`) sends, Esc asks before discarding. A sent message is
kept in the Sent folder, except with Gmail and Outlook, whose servers keep it themselves. Bcc
addresses are not written into the message.

## Browser

`web <query>` searches; `web go <url>` opens a URL. Ctrl+L focuses the address bar.
`t` creates a page tab, `x` closes it, `[` / `]` switches tabs, `b` goes back, `B` forward,
and `/` searches within the page. Follow numbered links with their number and Enter.

Searches go to Bing unless `[browser] search_url` names another engine (`{}` is the query). Links
through Bing's and DuckDuckGo's redirects are followed to their target directly, since those
redirects need JavaScript. DuckDuckGo's HTML endpoint now answers text browsers with a picture
challenge instead of results, which is why it is no longer the default.

### Chromium: JavaScript and the pixel view

When a Chromium is found, pages load in it, headless: their JavaScript runs, and the text view
shows the page as the scripts left it, with links, forms, find and `@page` working as before.
What is not a web page (a PDF, an image, plain text) is still fetched directly. Without Chromium,
or with `[browser] engine = "text"`, the built-in engine loads pages and no JavaScript runs.

robotou looks for Chrome, Chromium or Edge on `PATH` and in their usual install places, then for
one Playwright downloaded (`npx playwright install chromium`); `[browser] chromium` names one
instead. `engine = "chromium"` makes a missing Chromium an error instead of falling back to text.
Chromium keeps its cookies and logins in robotou's cache folder (a profile of its own; a second
robotou running at the same time gets a profile for that run only). It stops with robotou, also
when the terminal is closed or robotou is killed. Where Chromium's sandbox is not available (some
containers, and Ubuntu 24.04 for Chromium builds without an AppArmor profile, such as
Playwright's), it does not start, and the error says so; `ROBOTOU_CHROMIUM_NO_SANDBOX=1` runs it
without the sandbox, which is less safe on untrusted pages.

**Pixel view** — Alt+P (or `p`, or `web pixels`) shows the page as Chromium draws it, and Alt+P
again goes back to the text view at the page it ended on. In the pixel view, clicks, the wheel,
typing, Enter, Tab, the arrows and Esc go to the page; Ctrl+L still opens the address bar, and
the address shows where the page is as it follows links. Pages are laid out at least 1024 pixels
wide, as on a desktop, and scaled to the pane.

How the image is drawn depends on the terminal: what its environment says it is, else what it
answers when robotou starts (whether it takes Kitty graphics or sixel, and its cell size in
pixels; this also works over SSH, where the environment does not say):

| Terminal | Drawn with |
| --- | --- |
| Kitty, Ghostty, WezTerm | Kitty graphics |
| iTerm2 | iTerm2 images |
| Windows Terminal, foot, Konsole, mlterm, contour | sixel |
| Any other terminal that answers it has Kitty graphics or sixel | that |
| GNOME Terminal and other VTE terminals from 0.80 (Debian 13, LMDE 7, Ubuntu 25.04…), also around tmux and over SSH | block octants: 2×4 dots a character, drawn by the terminal itself |
| Anything else | coloured half blocks (`▀`), which work everywhere |

Inside tmux, robotou turns on `allow-passthrough` for its own pane and asks the terminal around
tmux what it is, over SSH too: a terminal with sixel gets its images through tmux (nothing to set
up in tmux), and a VTE without it gets octants, with a note on entering the pixel view saying
how to turn sixel on in GNOME Terminal for full resolution.

GNOME Terminal and other VTE terminals (Linux Mint, Ubuntu, Debian) can show sixel images, but
it is off until turned on: Preferences → your profile → Compatibility → *Enable SIXEL images*
(or `gsettings set "org.gnome.Terminal.Legacy.Profile:/org/gnome/terminal/legacy/profiles:/:$(gsettings get org.gnome.Terminal.ProfilesList default | tr -d "'")/" enable-sixel true`),
then open a new window. VTE does not tell programs that it has sixel, so also set
`[browser] graphics = "sixel"`; this works over SSH too.

When the guess is wrong for your terminal, set `[browser] graphics` (`octants` works in any
terminal whose font has Unicode 16's block octants). The status line names the method in use.
Octants are eight dots a character and half blocks two: enough to see the page's layout, but
small text is only readable zoomed in, or in the text view (Alt+P).

Alt+= and Alt+- zoom the page in the pixel view (as Ctrl+wheel does), Alt+0 goes back to 100%;
`web scale in|out|reset` does the same from the command line. The page is laid out again at
the zoom, so text gets bigger and stays sharp (narrow pages may switch to their phone layout). Images are made on a thread of their own, and sent a
few times a second at most while the page moves, so keys never wait behind them.

Without Chromium the browser does not execute JavaScript, and its cookies are in-memory only.
Agent web tools do not share browser cookies. Restored POST history entries are fetched using
GET, without saved form data.
