# Manual acceptance

Automated tests and the scripted PTY smoke cover behaviour, but not how robotou looks and feels in a
real terminal. This page is the checklist for that, and for checking the Agent against real
providers. Neither needs to be repeated for every change: run it before a release, or after changes
to rendering, input handling or a provider.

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

- [ ] Box drawing, the tab bar and the status line line up; no stray characters at the right edge.
- [ ] Wide characters (CJK, emoji such as `🔑` and `⚡` in the SQL tree) take two cells and do not
      shift the rest of the line.
- [ ] Colours are readable on both a dark and a light terminal theme.
- [ ] Resizing the window redraws cleanly, down to about 60×20.
- [ ] Mouse: clicks select, the wheel scrolls, Ctrl+click opens a URL.
- [ ] Keys that terminals often swallow work or have their documented fallback: Ctrl+Enter,
      Ctrl+Shift+Enter (else `/sql-run-all`), Alt+B, Alt+L, Alt+Left/Right, F2, F6.
- [ ] Pasting multi-line text into the editor and the command bar keeps it as typed.
- [ ] Quitting restores the terminal: cursor visible, no mouse reporting, no leftover screen.

### SQL

Start with `/sql-demo`.

- [ ] The tree shows the demo database with its tables; folding, unfolding and clicks work.
- [ ] The draft is highlighted; completion pops up after `FROM ` and after `u.`.
- [ ] Ctrl+Enter runs the statement under the cursor; a bad column is underlined in red and F2
      jumps to it.
- [ ] Results: the cell cursor moves with the arrows, the columns shown follow it, long text is cut
      with `…`, NULL and `"NULL"` look different.
- [ ] `/sql-data issues`: paging with `n`/`p`, `f` to filter, `s` and a header click to sort (▲/▼).
- [ ] `/sql-writable`, edit a cell (yellow), add a row with `+` (green, `DEFAULT`), delete a row
      (struck through), `/sql-save` shows the statements, Enter saves.
- [ ] Alt+L shows the log; `/sql-begin` shows `● TRANSACTION` in the header until `/sql-rollback`.
- [ ] `/sql-new-connection`: the form's fields, ticks and colour change all work.

### Settings

- [ ] The settings tab shows the resolved paths; `c` creates `config.toml`.
- [ ] An invalid value is refused with a readable error; Esc returns to the draft.
- [ ] Leaving with unsaved edits asks for s / d / Esc.
- [ ] A valid save shows **RESTART REQUIRED**.

### Agent (with a provider configured, see below)

- [ ] Replies stream in; Markdown (lists, code blocks) renders.
- [ ] An edit or command asks for approval and shows the diff or exact command first.
- [ ] Esc cancels a reply in progress.

### Results

| Date | OS | Terminal (version) | Result / issues |
| --- | --- | --- | --- |
| | | | |

## Agent providers against real endpoints

`crates/robotou-agent/tests/live_providers.rs` sends each provider you name a plain prompt and a
tool call round trip (call, result, reply that uses it), using the same configuration and
credentials as the app: the presets with your `config.toml` applied, keys from the environment or
`api_key_command`. It prints only the provider, the model that answered, token counts and pass/fail;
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
