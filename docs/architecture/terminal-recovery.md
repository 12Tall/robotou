# Recover a terminal on a new device

Connect over SSH with `ssh -T host robotou server stdio`. Use the existing
[version 2 framing](../milestones/m8-host-server.md) and check `Welcome.can`.
The SSH relay authenticates to the account's daemon. Discovery and history use
the same access checks as terminal attachment.

## Find live workspaces

With `session-workspaces-v1`, send a request like the following.

```json
{"id":1,"op":"workspaces"}
```

The reply's `ok` object matches the JSON printed by `robotou server workspaces`.
The identifiers in this example are shortened for readability.

```json
{
  "workspaces": [
    {
      "id": "ae19…",
      "root": "/work/app",
      "sessions": [
        {
          "name": "dev", "instance": "2147…", "display_name": "Build",
          "dir": "/tmp", "command": "sh", "clients": 0, "activity": 1798000000
        }
      ]
    }
  ],
  "unassigned": []
}
```

- Scope workspace IDs to this account and host. Each ID uses the canonical root's layout key.
- Only live sessions appear, including detached shells. Saved layouts alone create no entries.
- Keep the original `name` and opaque `instance`. The optional `display_name` is for display.
- `dir` tracks the current directory where available and falls back to the launch directory.
- `unassigned` holds the same session records for shells created without a root.

Pass `workspace_root` in `attach` to declare a workspace at creation. For example,

```json
{"id":2,"op":"attach","name":"dev","workspace_root":"/work/app","cwd":"/work/app/src","rows":24,"cols":80}
```

Use an existing absolute host directory without parent components. An invalid root
fails creation. Later attachments preserve the original association, even if absent.

On a legacy daemon use `list` and show names and directories without inferring ownership.
The Rust client and CLI place those records in `unassigned` without `instance`.

## Resume an existing shell

With `session-workspaces-v1`, send `resume` with a name and the exact listed instance.
Only include `history` when `session-history-v1` is also present.

```json
{"id":3,"op":"resume","name":"dev","instance":"2147…","history":{"max_lines":100,"max_bytes":32768}}
```

If the shell ended or the name was reused, the server returns `missing`.
Refresh the list. Never retry an instance check with create-on-miss `attach`.

A successful reply contains the usual channel fields and a `resume` object.

```json
{
  "id": 3,
  "ok": {
    "channel": 7, "created": false, "snapshot_bytes": 58,
    "foreign_sequence": 1, "foreign_count": 0,
    "resume": {
      "rows": 24, "cols": 80, "alternate_screen": false,
      "history": {"lines": ["one", "two"], "bytes": 8, "truncated": false, "at_capacity": false}
    }
  }
}
```

1. Initialize the terminal at the supplied size. Select its alternate screen if indicated.
2. Seed scrollback directly from `history.lines` as plain text, oldest first. Never send it to the shell.
3. Feed exactly `snapshot_bytes` of channel payload to the terminal for the visible screen.
4. Continue with live bytes, returning channel credit as usual. Resize only after consuming the snapshot.

History, screen rendering and subscription share one lock. The server keeps the existing
PTY size during resume. A history-free request omits the history object entirely.

## Bounds and clearing

- The server takes the newest contiguous whole display rows, including empty and soft-wrapped rows.
- Limits are unsigned 32-bit integers. Each row costs its UTF-8 byte length plus one LF.
- The upper bounds are 2,000 rows and 262,144 bytes. A zero limit returns no rows.
- `truncated` means limits excluded retained rows. `at_capacity` means earlier rows may already have expired.
- History contains rendered text only. It excludes original OSC sequences, queries and private agent checkpoints.
- The alternate screen returns an empty history. Returning to the normal screen restores access to its history.
- CSI 2 J clears the visible grid. CSI 3 J erases scrollback. No history log is written to disk.
