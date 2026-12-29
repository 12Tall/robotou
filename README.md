<p align="center">
  <img src="assets/icon/robotou.png" width="128" alt="robotou carrot engineer logo">
</p>

# robotou

> **Stable release** · [Download v0.10.4 and read the upgrade notes](https://github.com/12Tall/robotou/releases/tag/v0.10.4)

English | [简体中文](README.zh-CN.md)

A desktop and terminal workspace for coding, AI agents and SQL, written in Rust.

> Status: early. Milestones 1–7, SQLite and the settings editor are implemented. See the
> [roadmap](docs/roadmap.md) for remaining work and validation.

## Linux desktop

Open **View → [Workspace background](docs/usage.md#workspace-background)** to choose a picture.
Use **Upload** (u) with Ctrl or Shift to select multiple pictures, or drop them onto the open panel.
Choose **Add URL** (n) for a direct public HTTPS image link. The slideshow pauses on the last picture added.
With a background enabled, file previews and the agent input box are translucent by default.
When Quark Drive is enabled and signed in, new file uploads sync automatically to `/Robotou/喜欢的背景`.
The queue survives restarts. Press **F5** to retry. Earlier personal pictures and URL imports stay local unless you upload the files.
Click the title bar heart to like the current picture. Each click adds a like.
Click the slashed circle next to the heart to hide a picture. Choose **Restore last** in the background panel to undo.
With Quark Drive enabled and signed in, liked gallery pictures are backed up to `/Robotou/喜欢的背景`.
Online galleries refresh automatically. Cached pictures and previews remain available offline.

Review an agent’s proposed edits in the editor and choose which files to update on the SSH host.

[![File tree, full Rust diff and agent review with two of three files selected](docs/architecture/desktop-agent-ssh-review.png)](docs/architecture/desktop-agent-ssh-review.png)

| HTML mail | Calendar and tasks |
|:---:|:---:|
| [![Inbox with a meeting invitation rendered in the reading pane](docs/architecture/desktop-mail-body.png)](docs/architecture/desktop-mail-body.png) | [![Month view with lunar dates, tasks and the selected day’s agenda](docs/architecture/desktop-planner-month.png)](docs/architecture/desktop-planner-month.png) |
| **SQL console** | **Markdown and LaTeX** |
| [![SQLite query and its results in a grid](docs/architecture/desktop-sql.png)](docs/architecture/desktop-sql.png) | [![A research note with a typeset equation and a task list](docs/architecture/desktop-memo.png)](docs/architecture/desktop-memo.png) |
| **SSH connection center** | **HTML and Canvas preview** |
| [![SSH connection center](docs/architecture/desktop-connections.png)](docs/architecture/desktop-connections.png) | [![HTML and Canvas preview](docs/architecture/desktop-workspace-ux-preview.png)](docs/architecture/desktop-workspace-ux-preview.png) |

## Available now

- Right-click a file tab to close it, other files, tabs to its left or right, or all files in that editor. Press **Shift+F10** then **t** for the active file.
- Paste files and folders from your desktop into Files with **Ctrl+V** or **Paste**. SSH workspaces upload them automatically.
- Workspace tabs, split panes, dock panels, mouse support and saved sessions.
- In the Mac desktop window, left Option runs Alt shortcuts and right Option types symbols. Use Fn+↑/↓ to page or ⌘+Shift+[ / ] to switch tabs.
- The [Mac key preset](docs/usage.md#mac-keyboards-and-ssh) uses F12 followed by a letter for Alt shortcuts or ↑/↓ for paging.
- [Choose Outlook or Local only](docs/usage.md#choosing-an-event-calendar) in the event form. The selected day's agenda shows upload status alongside each event.
- [Search files, actions and settings](docs/usage.md#the-palette) with **Alt+N**, or actions with **Alt+A**.
  Find actions by English or Chinese title, command ID or shortcut.
- Enable Calendar and Todo to share one toolbar button. Switch views inside Calendar and click a checkbox to complete a task.
- **Alt+M** opens notifications. Press **Enter** to visit the source or **Ctrl+C** to copy the selected details for help.
- Open Mail, Calendar or Todo, then click **Actions** or press **Alt+A** to create an item.
- Right-click a session tab to manage it. Use the gear in the Agent panel to configure providers.
- Run `remote server install` to upgrade without stopping active terminals. The host downloads the verified release first. If that fails, the client uploads changed blocks or the full binary.
- [SSH workspaces](docs/usage.md#workspace-ipv6) learn a remote IPv6 address on login and try it first on reconnect. Network failures fall back to the original SSH destination.
- On Linux, **Sessions → Connection center** shows [automatic SSH routing](docs/usage.md#automatic-ssh-routing-on-linux). Open **Advanced network settings** for host addresses and interface overrides.
- Enable the bundled [Quark Drive plugin](docs/usage.md#quark-drive) in **Settings → Add-ons**. Open **File → Quark Drive** and scan with the Quark app.
- Enable **USB mapping** in **Settings → Advanced features**.
- On Linux, USB mapping shares a serial port or a mounted drive with a trusted Linux SSH host. Drive access is read-only.
- Use **Tab / Shift+Tab** to follow the on-screen field order. In fields with suggestions,
  **Ctrl+Space** shows matches, **↑↓** selects, **Tab** completes and **Esc** closes the list.
- New tasks in Today and Tomorrow inherit the due date. Pick Today, Tomorrow or In a week
  directly on tasks and new calendar events.
- Paste a list into Todo or Calendar, one item per line. Try `09:30 Team meeting`
  on a selected day. Review the preview and press **Ctrl+S** to save all or **Esc** to cancel.
- Multi-file editor with syntax highlighting, find/replace, system clipboard and LSP integration.
- [JX](examples/jx/main.jx) includes offline completion, diagnostics and cross-module navigation. See the [JX guide](docs/usage.md#jx).
- Open workspaces share a row with plugin buttons. Click a tab to switch or **+N** to see the full list.
- Open **Session manager** with **Alt+2**. Use the left and right arrows to preview workspaces and **Enter** to switch.
- Press **F2** on a running terminal in the manager to change its shared display name.
  The server restores it for the same launch folder and terminal ID after restart.
- Shell terminal tabs and a Git panel with log, diffs, stage/unstage, commit and push.
- Multi-provider AI chats, context mentions and approval-gated editing, command and network tools.
- Text browser with page tabs, history, forms and Agent web tools (no JavaScript).
- SQLite workspace with read-only-by-default connections, SQL editing, schema browsing and capped results.
- 2FA codes (TOTP, HOTP, Steam) in an encrypted vault that is also an Ente Auth export; imports Ente's plain and encrypted exports.
  Double-click an entry or press **Ctrl+C** to copy the code without advancing HOTP.
- Mail over IMAP and SMTP: several accounts in an encrypted vault, password or Microsoft/Google sign-in; read, write, reply, forward.
- [Local mail rules](docs/usage.md#automatic-rules-for-new-inbox-mail) support batch previews and per-session opt-in for new mail.
- Use **File → Open file…** or **Open folder…** for the [path pickers](docs/usage.md#file-and-folder-pickers).
  **Alt+↑** goes up. **Ctrl+Enter** selects a folder as the workspace.
  [Mark files across directories](docs/usage.md#open-multiple-files) with checkboxes or **Insert** and press **Enter** to open them together.
  Press **F6** to [review every marked path](docs/architecture/desktop-picker-review.png), **Delete** to unmark it and **Ctrl+Z** to undo.
  In the review, press **a** to add the batch to the [active Agent draft](docs/architecture/desktop-picker-agent.png) without sending. Use **F6** to page through references.
  For unsaved edits, [choose a version](docs/architecture/desktop-picker-versions.png) with **s** for saved files or **e** for an editor snapshot. **Esc** cancels the batch.
- Click [`@image`](docs/architecture/desktop-agent-image-draft.png) in a draft to view a local or synced image. Sending shares metadata only.
  In a read-only Git diff, press **a** to [quote the selection](docs/architecture/desktop-agent-diff-draft.png) or the entire diff, up to 200 KiB.
- [Review multiple files](docs/architecture/desktop-agent-batch.png) from one Agent reply. Press **Space** to mark a file and **Enter** to review your choices.
  On the [confirmation screen](docs/architecture/desktop-agent-batch-confirm.png), **Ctrl+S** applies marked changes and rejects the rest.
  Press **d** to see the full diff. [SSH reviews](docs/architecture/desktop-agent-ssh-review.png) read the host file first and recheck it before applying your choice.
- Run `agent history` or right-click Agent to review [local edits](docs/architecture/desktop-agent-history.png) or [SSH file changes](docs/architecture/desktop-agent-ssh-undo.png).
  Mark files with **Space**, check with **Enter** and confirm undo or redo with **Ctrl+S**. New files are kept. SSH changes require host confirmation.
- [Review a command](docs/architecture/desktop-agent-command-review.png) before it runs locally or over SSH.
  **d** opens the full request. **Enter** runs it once. **Esc** rejects it. Use **Agent → Action history** to check the exit code.
- Open **View → Memos** for a [local preview](docs/architecture/desktop-memo-list.png). Desktop memos share the Markdown file renderer and pagination.
  Press **Space** to expand the preview. Use **Actions** to add the memo ID to an Agent draft or **Enter** for the [Linux editor](docs/architecture/desktop-memo.png).
  Use **Ctrl+M** for source and **Ctrl+S** to save to local SQLite. The GTK editor typesets LaTeX offline.
  Press **Ctrl+M** in the [visual editor](docs/usage.md#markdown-memos) to edit Markdown source.
- The workspace Agent can find titles and dates in Mail, Calendar, Todo and Memos.
  Each body read, change and outgoing message needs [individual approval](docs/architecture/desktop-personal-review.png).
- **View → [Sync center](docs/architecture/desktop-sync.png)** shows each module’s latest result, even in [narrow windows](docs/architecture/desktop-sync-compact.png). Select Calendar or [To Do](docs/architecture/desktop-sync-todo.png) to see upload status and local counts. Press **F5** to sync the selected module.
- Press **Alt+S** to [sync selected modules](docs/usage.md#automatic-sync-experimental) in Mail, Calendar and Todo.
  Click **Retry failed** in the status bar to retry just the modules that failed.
- Mail and OTP stay open when idle. Press **L** in OTP to lock codes separately. Right-click selected entries to export.
  In Mail, press **Shift+F10** for common actions and **→** for more.
  Export a single message from the reader or the list’s **More actions** menu.
  Mail exports are unencrypted. OTP exports use the vault passphrase.
- Use **Export settings** in Settings to transfer saved configuration. Review inline values before sharing the unencrypted ZIP.
- Validated configuration editor with save/discard prompts and external-change detection; restart to apply.

See [usage and configuration](docs/usage.md) and the
[next-stage specification](docs/milestones/m6-sql-settings.md).

## Build and run

```sh
cargo run            # debug build
cargo run --release  # optimized build
cargo run -- --fresh # ignore the saved session (the same session name is still used for saving)
cargo run -- --session work
cargo run -- ~/src/app  # open a folder, with its own session
```

A plain run opens the last workspace. Press **Alt+O** to manage sessions, open folders and connect to hosts.
Use **n** to create a session, F2 to rename and Delete to remove a saved session. Switch live sessions with Alt+Shift+PageUp/PageDown; Alt+Q closes only the
current one. **Alt+I** opens Sessions. On Linux, Windows and macOS, launches share a main window
per user and profile by default. Set `ROBOTOU_SINGLE_INSTANCE=0` to run independently.
Use **Sessions → Show project in a separate window** to move a live workspace to a new
terminal. Close that terminal to keep the workspace running or choose **Return to main window**.
On Linux and Windows, `robotou --resident` keeps the workspaces in memory after Ctrl+Alt+D detaches
the display. Reconnect with `robotou --resume`; check with `robotou --resident-status`.

In a local editor, Alt+T opens an untitled tab. The first Ctrl+S asks for a filename
and confirmation before creating a file in the workspace root. For encrypted local
editor checkpoints (including untitled tabs), set `ROBOTOU_DRAFT_KEY_FILE` to a private
32-byte key file on Linux or a user-DPAPI-protected key file on Windows
and use `session recover` after a crash to review and open copies. Renames retain the
`session_id` shown by `robotou session list --json`; Save As and reusing a deleted
name create independent sessions. Also set `ROBOTOU_REMOTE_DRAFTS=1` to include
unsaved remote file edits. Recovered copies save locally only, never to the host.
See [Workspaces](docs/usage.md#workspaces) for behavior and limits.

[SSH editor layouts](docs/usage.md#continue-an-ssh-editor-layout-on-another-device) save automatically on updated hosts.
Open the same project with the same SSH account and choose **File → Restore editor layout from host**.
**File → Editor layout history** offers the eight most recent distinct layouts on updated hosts.
Keep your current view or restore an earlier one locally. Save file contents separately. Set `ROBOTOU_NO_AUTO_LAYOUT=1` for manual sharing.

Use `robotou collab work dev@box:/srv/project notes.txt` to edit a shared host draft.
On another device, run `robotou collab work dev@box:/srv/project --resume` to continue the last edit.
Updated hosts encrypt the current collaborative draft in their private server directory.
The key stays on the host. Saving or discarding the draft removes its recovery file.
Upgrade the host with `remote server install`. The v0.10.2 host stores plaintext drafts and only one layout.

Git features require `git` on PATH. Agent network providers require their configured credentials.
Robotou [detects languages](docs/usage.md#language-servers) from the project and open files.
It uses servers on the project host's PATH and can offer to install supported missing servers.
PowerShell scripts require PowerShell 7 (`pwsh`) on that host.
SQLite is bundled; source builds require a C toolchain as well as Rust.

## Desktop workspace

The default build includes the experimental desktop window. Interactive launches prefer it when a display is available.
Set `ROBOTOU_DISPLAY=tui` to stay in the terminal or `ROBOTOU_DISPLAY=gui` to require a window.
For a terminal build with mail, use `cargo build --no-default-features --features mail`.

A blinking red dot on the tray icon signals unseen notifications. Hover or open the tray menu for the count and latest source.
Click the blinking icon or choose **Pending notifications** in the tray menu to review all sessions.
Press Enter to visit the source, Delete to dismiss the selected item, or F5 to refresh.
Alt+M shows the current session’s notifications and history.
When the system tray is available, closing the window hides it. Launch again or use the tray to restore the workspace.
Use **Quit** in the tray to close every session. The next plain launch restores open tabs and the active session.
Enable **Launch Robotou at login** in Settings → Appearance and language to start at sign-in. It defaults to off.
After an update, Robotou restarts automatically. It asks first if edits or temporary terminals could be lost.
A [desktop calendar](docs/usage.md#desktop-calendar) stays visible behind windows.
It shows Chinese lunar dates, festivals and solar terms offline. Enabling Calendar adds event markers and today's titles. Set `calendar_wallpaper = false` under `[desktop]` to hide it.

Open Sessions with Alt+I, Terminal with Alt+4, and actions with Alt+A.
Trees [keep up to three parents visible](docs/usage.md#navigation) as you scroll. Click a pinned row to return to it.
Drag files to the built-in Agent or add an editor selection from its context menu.
On a [file review](docs/architecture/desktop-agent.png), press Enter to approve once or Esc to reject. A local edit needs a fresh review if its file or editor text changes while you decide.
Press Alt+9 to see [Git history](docs/architecture/desktop-git.png) below Files and the editor when space permits. Opening the terminal moves Git back to the left.
The Linux [mail reader](docs/architecture/desktop-mail-body.png) renders HTML inline and blocks remote pictures. Press **h** to switch to text.
During a [window resize](docs/architecture/desktop-mail-body-resize.png), the reader and rich preview tabs keep the current page visible when its pixels fit within 4 MiB.
Press **o** to preview an HTML message in a workspace tab. Click an HTTP or HTTPS link in the message or preview to open it in your system browser.
Click the folded Mail Agent or press **Ctrl+J** to expand it. In [narrow windows](docs/architecture/desktop-mail-body-compact.png), click a tab or press **F6** to switch regions.
Use **Preview in workspace** for PNG, JPEG, GIF, HTML, PDF or an HTML email.
Image tabs support zoom and drag. The PDF toolbar supports mouse and keyboard navigation.
Hidden image tabs release decoded pixels and reload on return. HTML previews select an available renderer on demand.
The desktop editor runs scripts in [local and SSH HTML previews](docs/architecture/desktop-workspace-ux-preview.png) by default. Click, type and scroll in the editor. Press **Esc** to return to preview controls and **j** to toggle scripts.
See [preview setup](docs/usage.md#desktop-window) and the [desktop plan](docs/architecture/desktop.md).
The [native WebView](docs/usage.md#rich-preview-setup) runs document previews and the memo editor without Python or Qt.

The desktop app returns control to an interactive shell after launch. Use `robotou --wait` to keep it attached.
Markdown and HTML previews share a tab with the source. Press **e** to edit.
Follow local links with a click or Tab and Enter. SQLite databases open in DB.
With Terminal focused, split right with **Ctrl+Alt+\\** or down with **Ctrl+Alt+−**.
Use Alt+A and `contacts` for the [address book](docs/usage.md#address-book) or `memo` for notes.

## Support Robotou

Optional tips help fund development. Choose **Help → Sponsor Robotou** or use
[Buy Me a Coffee](https://buymeacoffee.com/robotou), [PayPal](assets/support/support_paypal.png)
or [Alipay](assets/support/support_alipay.jpg).

## Local checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

CI also treats compiler warnings as errors and runs the test suite on both Linux and Windows.
Tests that need bare paths should use the panic-safe `test_temp::dir` helper (or own a
`tempfile::TempDir`) rather than creating persistent folders in the system temp directory.

Acceptance tests are ignored by default. CI runs them on Linux and Windows; locally they
need `rust-analyzer` (`rustup component add rust-analyzer`) and `pyright-langserver`
(`npm install --global pyright`) on PATH:

```sh
cargo test -p robotou-lsp --test real_servers -- --ignored
cargo test -p robotou --test pty_smoke -- --ignored
```

Checking the app by hand in real terminals, and the Agent against real providers (an ignored
test that needs your keys), is described in [docs/acceptance.md](docs/acceptance.md).

The remote tests against real SSH servers need Docker. `ci/sshd/start.sh` starts two throwaway
servers on `127.0.0.1:2201` and `:2202`, with keys it makes itself, and writes an SSH config for
them; CI runs them on Linux:

```sh
mkdir -p /tmp/robotou-sshd && ci/sshd/start.sh /tmp/robotou-sshd
ROBOTOU_TEST_SSHD_CONFIG=/tmp/robotou-sshd/ssh_config \
  cargo test -p robotou-remote --test sshd -- --ignored
ROBOTOU_TEST_SSHD_CONFIG=/tmp/robotou-sshd/ssh_config \
  cargo test -p robotou --test server_ssh -- --ignored
ci/sshd/stop.sh
```

The first logs in, checks host keys and refusals, and finds no robotou server on the hosts;
the second installs this build's server on one, as `remote server install` does, and works
through it (files, git, terminals, forwards, connecting the way the app does), then removes it.
The SFTP client, which only `remote server install` still uses for the upload, and the install
itself are tested against OpenSSH's `sftp-server` directly, with no network:

```sh
ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
  cargo test -p robotou-remote --test sftp -- --ignored
ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
  cargo test -p robotou-remote --test deploy -- --ignored
```

## Install and update

Linux (x86_64, arm64), into `~/.local/bin`, put on PATH by a line in your
shell's startup file (`~/.zshrc`, `~/.bashrc`, fish's `conf.d`, else `~/.profile`):

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
```

The Linux GNU package adds **robotou** to the application menu. Open it there or run
`robotou` from your project. Without a display it opens in the terminal.
Set `ROBOTOU_NO_DESKTOP=1` for installation without a launcher or icon.

Windows (x86_64, PowerShell), into `%LOCALAPPDATA%\Programs\robotou`, added to your PATH:

```powershell
irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
```

Both install the latest stable release, check its SHA-256 first, and install shell completion.
If you have an old nightly build, run the installer once to switch to stable updates.

[docs/install.md](docs/install.md) covers it all: what robotou downloads and how it asks first,
and setting up robotou, a host's server and the language servers without internet.

**Without internet:** on a machine that has it, download from the
[release](https://github.com/12Tall/robotou/releases/latest) the archive for the offline
machine (`robotou-<target>.tar.gz`, or `.zip` on Windows), `SHA256SUMS` and the install script,
copy them over together, and give the script the archive:

```sh
sh install.sh robotou-x86_64-unknown-linux-gnu.tar.gz
```

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1 robotou-x86_64-pc-windows-msvc.zip
```

The archive is checked against `SHA256SUMS` beside it (a mismatch installs nothing; without the
file it says it could not check), and the new robotou must run before it is installed.
`robotou update --from <archive>` updates an installed robotou the same way, and
`remote server install --from <archive>` puts a host's server from a copied Linux build
(`robotou-<arch>-unknown-linux-musl.tar.gz`), so neither machine needs to reach GitHub.
`ROBOTOU_INSTALL_DIR` installs elsewhere; `ROBOTOU_NO_MODIFY_PATH=1` leaves PATH, completion and
startup files alone. `robotou update` puts its folder on PATH the same way when it is not there.
Then:

```sh
robotou update           # stable channel
robotou update --check   # only say whether there is a newer one, when it was published and what changed
robotou update --preview --check  # show the latest compatible preview without installing
robotou update --preview          # update the running workspace to a newer preview
robotou completions install bash  # install completion for a particular shell
robotou --version        # robotou 0.1.0 (7248187): the commit it was built from
```

**Linux previews** support `--preview` from `0.10.0-linux.2`. On `linux.1`, first download the
[matching archive and SHA256SUMS](https://github.com/12Tall/robotou/releases/tag/v0.10.0-linux.2)
and run `robotou update --from <archive>` once. Keep the two files together.
The flag applies to one command. It preserves the CPU architecture and libc variant.
Use `robotou update --preview --force` to reinstall or replace a local build.
On a preview, `robotou update --force` switches back to stable.

A stable release also looks for a newer build once a day when it starts and says so on the
status line; `[update] auto = true` in `config.toml` installs it too, and `check = false` stops
looking. A build of your own (`cargo build`) never looks, and `robotou update` replaces it only
with `--force`.

Inside robotou, **Help › Check for updates** (or `update` on the command line) shows the newest
build, the day it was published and the changes since the one running, and **Update now**
downloads it as a job (its progress in the status line, stoppable in the jobs list) for the next
start. The first start after an update shows once what changed since the build that ran before.

## Uninstall the client

Save your work, unmount drives and quit Robotou. To also remove the local terminal server,
run `robotou server uninstall` **before** removing the client. This ends its terminals and jobs.

macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh -s -- --uninstall
```

Windows PowerShell

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1))) -Uninstall
```

Settings, saved sessions, credentials and project files stay in place. For a custom installation,
set `ROBOTOU_INSTALL_DIR` to the same folder again. Reopen your terminal afterwards.
See [offline uninstall and cleanup details](docs/install.md#uninstall).

## Releases

The [latest stable release](https://github.com/12Tall/robotou/releases/latest) includes Linux
(x86_64 and ARM64), Windows x64, macOS (Intel), and static Linux builds for servers.
For example:

```sh
curl -L https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-unknown-linux-gnu.tar.gz | tar xz
./robotou-x86_64-unknown-linux-gnu/robotou
```

Only stable version tags matching the workspace version (for example `v0.1.0`) trigger automatic releases.
For a manual preview, set `ROBOTOU_PREVIEW=1` at build time and leave `ROBOTOU_COMMIT` unset.
Pushing to `main` runs CI without publishing.
