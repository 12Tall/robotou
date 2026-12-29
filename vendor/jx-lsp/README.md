# JX language server for Robotou

Source is [12Tall/JX](https://github.com/12Tall/JX) v0.16.0 at
`9fa0ef1b3fe7262f3cb5b2e4e2a917b18ef657e3`. The original MIT license is in LICENSE.

This library exposes the stdio server and its lexer through src/lib.rs.
The checker uses the JX module graph, safety analysis, standard library and VM preparation.
It never executes the document. The REPL, main driver, allocator, update command,
native backends and JIT are omitted. CLI-only formatting writes and the Python provider
are disabled. Tests live in Robotou because upstream's CLI tests need the full compiler tree.

Robotou uses file URLs for platform-specific path conversion. The extensions in
src/lsp/document/workspace.rs supply relative imports and bounded discovery of
unopened consumers. Keep navigation, completion and the token legend in sync on upgrade.
Check the shipped binary with `cargo test -p robotou --test jx_lsp` and the editor
with `cargo test -p robotou --test pty_smoke -- --ignored jx_editor`.
