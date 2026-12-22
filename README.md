<p align="center">
  <img src="assets/icon/robotou.png" width="128" alt="robotou carrot engineer logo">
</p>

# robotou

English | [简体中文](README.zh-CN.md)

A terminal workspace (TUI) for coding, AI agents and SQL, written in Rust.

> Status: early. Milestones 1–7, SQLite and the settings editor are implemented. See the
> [roadmap](docs/roadmap.md) for remaining work and validation.

## Available now

- Right-click a file tab to close it, other files, tabs to its left or right, or all files in that editor. Press **Shift+F10** then **t** for the active file.
- Paste files and folders from your desktop into Files with **Ctrl+V** or **Paste**. SSH workspaces upload them automatically.
- Workspace tabs, split panes, dock panels, mouse support and saved sessions.
- [Search files, actions and settings](docs/usage.md#the-palette) with **Alt+N**, or actions with **Alt+A**.
  Find actions by English or Chinese title, command ID or shortcut.
- Open Mail, Calendar or Todo, then click **Actions** or press **Alt+A** to create an item.
- Right-click a session tab to manage it. Use the gear in the Agent panel to configure providers.
- Run `remote server install` to upgrade without stopping active terminals. Supported hosts can receive incremental uploads.
- Enable **Quark Drive** or **USB mapping** separately in **Settings → Advanced features**. Both are hidden by default.
- On Linux, USB mapping shares a serial port or a mounted drive with a trusted Linux SSH host. Drive access is read-only.
- Use **Tab / Shift+Tab** to follow the on-screen field order. In fields with suggestions,
  **Ctrl+Space** shows matches, **↑↓** selects, **Tab** completes and **Esc** closes the list.
- New tasks in Today and Tomorrow inherit the due date. Pick Today, Tomorrow or In a week
  directly on tasks and new calendar events.
- Paste a list into Todo or Calendar, one item per line. Try `09:30 Team meeting`
  on a selected day. Review the preview and press **Ctrl+S** to save all or **Esc** to cancel.
- Multi-file editor with syntax highlighting, find/replace, system clipboard and LSP integration.
- Shell terminal tabs and a Git panel with log, diffs, stage/unstage, commit and push.
- Multi-provider AI chats, context mentions and approval-gated editing, command and network tools.
- Text browser with page tabs, history, forms and Agent web tools (no JavaScript).
- SQLite workspace with read-only-by-default connections, SQL editing, schema browsing and capped results.
- 2FA codes (TOTP, HOTP, Steam) in an encrypted vault that is also an Ente Auth export; imports Ente's plain and encrypted exports.
  Double-click an entry or press **Ctrl+C** to copy the code without advancing HOTP.
- Mail over IMAP and SMTP: several accounts in an encrypted vault, password or Microsoft/Google sign-in; read, write, reply, forward.
- [Local mail rules](docs/usage.md#automatic-rules-for-new-inbox-mail) support batch previews and per-session opt-in for new mail.
- Press **Alt+S** to [sync selected modules](docs/usage.md#automatic-sync-experimental) in Mail, Calendar and Todo.
  Click **Retry failed** in the status bar to retry just the modules that failed.
- Mail and OTP stay open when idle. Press **L** in OTP to lock codes separately. Right-click selected entries to export.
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

A plain run opens the last workspace; Alt+O (or the `≡` menu) opens another folder, a host or a
recent workspace. Switch live sessions with Alt+Shift+PageUp/PageDown; Alt+Q closes only the
current one. **Alt+I** opens Sessions. On Linux and Windows, launches share a main window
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

Git features require `git` on PATH. Agent network providers require their configured credentials.
Robotou [detects languages](docs/usage.md#language-servers) from the project and open files.
It uses servers on the project host's PATH and can offer to install supported missing servers.
PowerShell scripts require PowerShell 7 (`pwsh`) on that host.
SQLite is bundled; source builds require a C toolchain as well as Rust.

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

Linux (x86_64, arm64) and macOS (Intel, Apple Silicon), into `~/.local/bin`, put on PATH by a line in your
shell's startup file (`~/.zshrc`, `~/.bashrc`, fish's `conf.d`, else `~/.profile`):

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
```

On a Mac, run the command in a native terminal. The installer picks the
[Apple Silicon](https://github.com/12Tall/robotou/releases/latest/download/robotou-aarch64-apple-darwin.tar.gz)
or [Intel](https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-apple-darwin.tar.gz)
build. Both are ad hoc signed terminal programs without Apple notarization.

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
robotou update           # install the newest build over this one (used from the next start)
robotou update --check   # only say whether there is a newer one, when it was published and what changed
robotou completions install bash  # install completion for a particular shell
robotou --version        # robotou 0.1.0 (7248187): the commit it was built from
```

An installed robotou also looks for a newer build once a day when it starts and says so on the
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

The [latest stable release](https://github.com/12Tall/robotou/releases/latest) includes Linux (x86_64),
macOS (Intel and Apple Silicon), Windows (x86_64) and static Linux builds (x86_64 and aarch64). For example:

```sh
curl -L https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-unknown-linux-gnu.tar.gz | tar xz
./robotou-x86_64-unknown-linux-gnu/robotou
```

Only version tags matching the workspace version (for example `v0.1.0`) publish a release.
Pushing to `main` runs CI without publishing.
