# Manual acceptance

Automated tests and the scripted PTY smoke cover behaviour, but not how robotou looks and feels in a
real terminal. This page is the checklist for that, and for checking the Agent against real
providers. Neither needs to be repeated for every change: run it before a release, or after changes
to rendering, input handling or a provider.

## Interaction conventions for the app and add-ons

Use the [common shortcuts](usage.md#common-shortcuts) for existing actions.
Keep one default per action in the same context and respect the user's keymap.
Update the shortcut list, menu, hints and translations together.

| Context | Checks for a new or changed interaction |
| --- | --- |
| Global commands | Check Alt+N, Alt+A, Alt+K and Alt+S. Rebind one command and verify the displayed key and action agree. |
| Key overrides | Test both presets. Unbind a command, then override it in one pane. Check menus, hints, tooltips and Alt+K. |
| Command arguments | Check that the key runs the exact action. For example, the symbol picker and the action list use different keys. |
| Lists | Use the same shortcuts for new, open, filter, mark, rename, delete and refresh. Keep letters available in text fields and shells. |
| Forms | Put essential fields first. Tab and Shift+Tab follow the on-screen order. Keep Save and Cancel in place on validation errors. |
| Suggestions | Ctrl+Space opens matches. Arrows move, Tab accepts and Esc closes only the top layer. Update hints with focus. |
| Data changes | Preserve invalid drafts and focus the error. Show the scope before confirmation. Test repeat keys and double clicks. |
| Layout | Check English and Chinese, narrow panes and wide panes. Test planner forms at 24×7. Give empty lists a usable next action. |

Check both mouse and keyboard paths. Cover the changed behavior with a regression test.
For mapped actions, return `>command` or `>previous|next` from `Pane::hints`.
Reserve literal keys for input handled directly by the pane.

## Terminal acceptance (Linux and Windows)

Use a release build (`cargo run --release`) and a throwaway home so your real settings are not
touched:

```sh
ROBOTOU_HOME=/tmp/robotou-accept cargo run --release            # Linux
$env:ROBOTOU_HOME="$env:TEMP\robotou-accept"; cargo run --release  # Windows PowerShell
```

Terminals to cover, at least one of each:

- Linux: a VTE terminal (GNOME Terminal or similar) and one of kitty, Alacritty, WezTerm or Konsole.
- Windows: Windows Terminal, and the classic console (conhost) if you support it.
- Optionally inside tmux on Linux, and over SSH from Windows to Linux.

Record each run as a row at the bottom: the terminal and version, the OS, and anything that failed.

### Everywhere

- [x] Box drawing, the tab bar and the status line line up; no stray characters at the right edge.
- [x] Wide characters (CJK, emoji such as `🔑` and `⚡` in the SQL tree) take two cells and do not
      shift the rest of the line.
- [x] Colours are readable on both a dark and a light terminal theme.
- [x] Resizing the window redraws cleanly, down to about 60×20.
- [x] Mouse: clicks select, the wheel scrolls, Ctrl+click opens a URL.
- [x] Keys that terminals often swallow work or have their documented fallback: Ctrl+Enter,
      Ctrl+Shift+Enter (else `sql run-all`), Alt+B, Alt+L, Alt+Left/Right, F2, F6.
- [x] Pasting multi-line text into the editor and the command bar keeps it as typed.
- [x] Quitting restores the terminal: cursor visible, no mouse reporting, no leftover screen.

### SQL

Start with `sql demo`.

- [x] The tree shows the demo database with its tables; folding, unfolding and clicks work.
- [x] The draft is highlighted; completion pops up after `FROM ` and after `u.`.
- [x] Ctrl+Enter runs the statement under the cursor; a bad column is underlined in red and F2
      jumps to it.
- [x] Results: the cell cursor moves with the arrows, the columns shown follow it, long text is cut
      with `…`, NULL and `"NULL"` look different.
- [x] `sql go issues`: paging with `n`/`p`, `f` to filter, `s` and a header click to sort (▲/▼).
- [x] `sql writable`, edit a cell (yellow), add a row with `+` (green, `DEFAULT`), delete a row
      (struck through), `sql save` shows the statements, Enter saves.
- [x] Alt+L shows the log; `sql begin` shows `● TRANSACTION` in the header until `sql rollback`.
- [x] `sql new`: the form's fields, ticks and colour change all work.

### Settings

- [x] The settings tab shows the resolved paths; `c` creates `config.toml`.
- [x] An invalid value is refused with a readable error; Esc returns to the draft.
- [x] Leaving with unsaved edits asks for s / d / Esc.
- [x] A valid save shows **RESTART REQUIRED**.

### Agent (with a provider configured, see below)

- [x] Replies stream in; Markdown (lists, code blocks) renders.
- [x] An edit or command asks for approval and shows the diff or exact command first.
- [x] Esc cancels a reply in progress.

### Results

| Date | OS | Terminal (version) | Result / issues |
| --- | --- | --- | --- |
| 2026-12-06 | Debian 13, Linux 6.12, x86_64 | tmux 3.5a, xterm-256color, driven by Claude (keys and SGR mouse sent with `send-keys`, screens read with `capture-pane -e`); **not** a human look | Fixed: F2 did not reach the SQL draft's error (`problems.next` was not passed on); below 60 columns the top row cut the last panel word (`a` of agent): the words now shrink to letters. Checked: alignment and the 🔑/⚡ tree rows, resize to 60×20, clicks and unfolding in the tree, Ctrl+Enter, the red underline, Alt+8, Alt+B, a multi-line bracketed paste keeping its indent, quit restores the alternate screen, mouse modes and cursor. Not checked: colours on light and dark themes, other terminals, Windows. |
| 2026-12-07 | Linux and Windows (versions not recorded) | Looked at by the user, who was asked to check light and dark themes, a VTE terminal, one of kitty/Alacritty/WezTerm/Konsole, and Windows Terminal (versions not recorded) | Accepted: "all is fine". |

## Agent providers against real endpoints

`crates/robotou-agent/tests/live_providers.rs` sends each provider you name a plain prompt and a
tool call round trip (call, result, reply that uses it), using the same configuration and
credentials as the app: the presets with your `config.toml` applied, keys from the environment,
`api_key_file` or `api_key_command`. It prints only the provider, the model that answered, token counts and pass/fail;
no key or request is written anywhere. It is ignored by default and never runs in CI.

```sh
export ANTHROPIC_API_KEY=…   # or configure api_key_command; see docs/usage.md, "Agent"
ROBOTOU_LIVE_PROVIDERS=claude,openai,gemini,openrouter \
  cargo test -p robotou-agent --test live_providers -- --ignored --nocapture
```

`ollama` needs a local server with the configured model pulled. A custom `[providers.<name>]` from
`config.toml` can be named too. Each run costs a few hundred tokens per provider. Small local models
sometimes answer without calling the tool; that is a model limit, not a robotou failure, so retry
or pick a model that supports tool calls.

## Shared language tools and cross-host copy in CI

The Linux `sshd` job runs `ci/sshd/workspaces.sh` last against the disposable `alpha` and
`beta` containers. Two projects on `alpha` request the same tool over independent SSH
connections. A stand-in for `go install` counts invocations without downloading packages;
the server, install lock, launcher lookup and SSH connections are real. `beta` must not
see the installation. The test copies a folder from `alpha` to `beta` with the file pane
and checks the source, files with spaces and dots, and an empty directory inside the containers.
This test does not require credentials for an external host.

## Remote workspaces on a real host

`crates/robotou/tests/pty_ssh.rs` drives the real binary in a terminal against a host you name,
which must take non-interactive key login and already be in `known_hosts`. Its M8 gate installs
robotou's server on the host from the UI (`remote server install`, the latest stable release), opens a
workspace there and checks that the files tree follows the host, saving with its conflict check,
an open file following a change made on the host,
the git panel, a terminal that keeps running while the connection is lost and shows the same
session after, `term run`, ending a terminal from the Sessions tab, and the sample plugin (run
here with `python3`) finding a TODO in the host's files; then
`remote server remove` takes the server off again. The host must not have `~/.robotou` when it
starts. Its folder is `~/robotou-remote-test/m8-gate`, made and removed by the test. It is ignored
by default and never runs in CI (the `sshd` containers and `server_ssh` cover the same paths
there).

```sh
ROBOTOU_TEST_SSH_HOST=user@host cargo test -p robotou --test pty_ssh -- --ignored --nocapture
```

