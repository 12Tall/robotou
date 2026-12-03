# ADR 0002: Where robotou gets credentials from

- **Status:** Accepted 2026-12-01. Steps 1–3 of the plan are implemented (`robotou-agent`'s
  `credential` module); step 4, the optional OS keyring, is not.
- **Date:** 2026-12-01
- **Backlog item:** "Add a credential-store/keyring design" in the [roadmap](../roadmap.md).

## Context

What robotou needs credentials for, and how it gets them today:

1. **Agent providers** (Claude, OpenAI-compatible: OpenAI, Gemini, OpenRouter; Ollama needs
   none). Each `[providers.<name>]` names an environment variable, `api_key_env`, and the key is
   read from it when the provider is built (`robotou-agent/src/provider.rs`, `claude.rs`). Claude
   also takes `ANTHROPIC_AUTH_TOKEN` (Bearer). A missing key shows `no key: set <VAR>`.
2. **Remote hosts** use the system OpenSSH client in `BatchMode` (ADR 0001). Keys, the SSH agent
   and `~/.ssh/config` are the user's; a login that needs a password or passphrase fails with a
   clear message instead of a prompt. robotou never sees an SSH secret.
3. **SQL** is SQLite only: no credentials.

What is already guaranteed (checked in the M7.7 security review): keys come from the environment
only; the `Auth` type's `Debug` is redacted (tested); no log line carries keys, headers or command
arguments; nothing secret is written to `config.toml`, sessions or the remote cache.

The problem: environment variables are awkward for a TUI started from a desktop launcher or a
fresh shell, and users end up putting keys in shell profiles in plain text.

## Requirements

- Never store a secret in robotou's own files (`config.toml`, sessions, journal, logs).
- Never log a secret, the output of a command that prints one, or an `Authorization` header.
- Work on Linux (desktop and headless), macOS and Windows, with no new mandatory system
  dependency.
- Keep the default test suite free of real credentials and of the system keyring.
- Keep the environment variable working exactly as today.

## Options considered

1. **robotou's own encrypted file.** Rejected: the key that unlocks it must live somewhere, so it
   only moves the problem, and it is security code robotou would have to maintain.
2. **OS keyring only** (macOS Keychain, Windows Credential Manager, Linux Secret Service via the
   `keyring` crate). Good on desktops, but headless Linux machines (servers, containers, WSL)
   usually have no Secret Service, and it adds D-Bus dependencies on Linux.
3. **A credential command**, like git's `credential.helper` or `aws`'s `credential_process`:
   robotou runs a command the user configures and reads the key from its output. It works with
   anything: `pass`, `gopass`, 1Password's `op`, `secret-tool`, `security` on macOS, Bitwarden's
   `bw`, or a corporate vault CLI. It adds no dependency.
4. **Environment only** (today). Simple, but see the problem above.

## Decision

Credential sources per provider, tried in this order; the first that gives a key wins:

1. **`api_key_env`**, unchanged.
2. **`api_key_command`**, new: an argv list, for example
   `api_key_command = ["pass", "show", "robotou/anthropic"]` or
   `["op", "read", "op://Private/Anthropic/credential"]`.
   - Run without a shell (no quoting problems, no injection), with a 15 s timeout, stdin closed.
   - The key is the first line of stdout, trimmed. stdout is never logged. stderr is shown only
     as "the command failed (exit code N)" plus its last line, which helpers use for messages
     such as "not unlocked". A helper that prints a secret to stderr would be exposed there, so
     the doc says not to.
   - The key is cached in memory for the life of the process; it is never written anywhere. On
     an authentication error (401/403) the command runs again, once, and the request is retried
     with the new key.
   - Implemented: providers are built on the UI thread for every request, so the command never
     runs there; a provider only carries it (`Auth::Command` for Claude, `key_command` for the
     OpenAI-compatible ones) and runs it on the request's worker thread when the key is
     needed.
2b. **`api_key_file`**, added later (provider wizard): a file whose first line is the key,
   tried before `api_key_command`. On Unix it is refused unless only its owner can read it
   (`0600`, as ssh treats private keys). The wizard writes a pasted key to
   `<config dir>/keys/<provider>.key` (folder `0700`) and names the file in config.toml, which
   still never holds a key. It is read on the request's thread, cached like a command's key, and
   read again after a 401/403.
3. **`api_key_keyring`**, later and optional: a service name read from the OS keyring through
   the `keyring` crate, behind a cargo feature (`keyring`) that release builds for macOS and
   Windows turn on. `/agent key set <provider>` would read the key with masked input and store
   it; `/agent key clear <provider>` removes it. Not in default Linux builds, which would add
   D-Bus. Anyone who wants the Linux keyring can use `api_key_command = ["secret-tool", "lookup",
   …]` instead.

In memory, a key is a `Secret` newtype: redacted `Debug` and `Display`, no `Serialize`, and
zeroed on drop (best effort). It replaces the bare `String` in `Auth` and the OpenAI provider.

SSH stays as it is. robotou does not handle SSH passwords or passphrases; the system agent
does.

## Consequences

- Users can keep keys in the password manager they already use, on every platform, without
  plaintext in shell profiles.
- The `no key` message names every source tried, for example `no key: set ANTHROPIC_API_KEY or
  configure api_key_command`.
- A slow or interactive helper (one that asks for a master password on a terminal) blocks the
  request for up to the timeout, not the UI, and the error says the helper must not prompt.
- Settings validation checks `api_key_command` like other fields: a non-empty list of strings.

## Implementation plan

1. `Secret` newtype in `robotou-agent`; use it in `Auth` and the OpenAI provider. Tests: the
   redacted `Debug`, no `Serialize`.
2. `api_key_command` in `ProviderConfig` and the settings validator; a runner with the timeout,
   the first-line rule and the error shape; the in-memory cache; one retry after 401/403. Tests
   with fake helper scripts: success, empty output, failure with stderr, timeout, a secret
   never appearing in errors or logs, the retry.
3. Docs: usage examples for `pass`, `op`, `secret-tool` and macOS `security`.
4. Optional, separately: the `keyring` feature and `/agent key set|clear`, with a mock store in
   tests.

Checking providers against real endpoints (the other open backlog item) needs a real key from
the user, whichever source it comes from.
