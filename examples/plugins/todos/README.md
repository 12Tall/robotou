# todos: a sample robotou plugin

Finds `TODO` and `FIXME` notes in the workspace. It is a Python 3 program that uses only the
standard library, and it shows most of what a plugin can do:

- **Commands:** `todos list` shows the TODOs of the workspace on a page (`files/search`, then
  `ui/show`). `todos here` lists those of the file active in the editor (`editor/active`, then
  `files/read`).
- **An agent tool:** `plugin__todos__find_todos` (`tools/call`).
- **An event:** after a save, it says how many TODOs the file still has (`event/saved`).

It asks only for `read-files`, and works the same in a remote workspace: robotou reads the
host's files for it.

To try it, copy this folder to the `plugins` folder beside your `config.toml` (on Windows,
change `command` in `plugin.toml` to `["python", "todos.py"]`). Then type `plugin enable todos`,
agree in the confirm box, and type `todos list`. Its log is `logs/plugins/todos.log` in robotou's data folder.

The protocol is described in [docs/usage.md](../../../docs/usage.md#plugins).
