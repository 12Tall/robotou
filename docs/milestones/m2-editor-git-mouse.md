# Milestone 2: smarter editor, git panel, mouse

Builds on milestone 1 (`m1-workspace-shell.md`). Covers the rest of roadmap M3 (editor basics), the git
tool window from section 5.7, and the mouse support from section 4.3. LSP stays in milestone 3.

## Done when

- Rust, Python, JSON, TOML, Bash and Markdown files are syntax highlighted.
- Ctrl+F finds in the current file, Ctrl+R replaces, F3 / Shift+F3 jump between matches, Ctrl+G goes to a line.
- Copy and paste use the system clipboard (falls back to the internal one when there is none, e.g. CI or SSH).
- Undoing back to the saved text clears the unsaved marker.
- The git panel shows a log with a branch graph and a changes list, both as sub-tabs. Enter shows a diff.
  You can stage, unstage, commit and push from it. The files tree is coloured by git status and the editor
  gutter marks changed lines.
- The mouse works: click to focus a pane, pick a tab or sub-tab, toggle a dock, place the cursor, open a
  file in the tree; the wheel scrolls; dragging a divider resizes; double-click on a divider resets 50%.
- fmt, clippy and tests are green on Linux and Windows.

## Decisions

- Highlighting: `tree-sitter` 0.25+ with `tree-sitter-highlight` and the grammar crates `tree-sitter-rust`,
  `-python`, `-json`, `-toml-ng`, `-bash`, `-md`. Re-highlight the whole buffer in a background-free way:
  on every edit recompute highlight spans for the visible range plus 200 lines of context, cached by buffer
  version. Files over 1 MB are not highlighted. Theme = map of capture name → ratatui Style in core
  (`theme.rs`), so the SQL tab can reuse it later.
- Git: shell out to the `git` CLI for everything in this milestone (`git log --format=...`,
  `git status --porcelain=v2 -z`, `git diff`, `git add`, `git commit -m`, `git push`). Behind a small
  `GitRepo` struct so gix can replace the read paths later without touching the panes. Commands run on a
  worker thread with results sent back over a channel, so the UI never blocks. If `git` is missing or the
  folder is not a repository, the panel says so.
- Mouse: `EnableMouseCapture`. During render every pane, tab, sub-tab strip and divider registers a
  rectangle in a `HitMap` (core). The app routes mouse events through it: pane clicks go to the pane as
  `Pane::handle_mouse(MouseEvent in pane-local coordinates, ctx) -> Handled` (new trait method, default No).

## Git panel

- Sub-tabs: **Log** and **Changes** (Alt+←/→).
- Log: lanes graph drawn with `*`, `│`, `╮`, `╯`, `─` from parent hashes, short hash, refs (branch and tag
  labels), subject, relative date. Loads the first 500 commits. Enter shows that commit's diff.
- Changes: grouped by folder like JetBrains, single-child folder chains joined (`crates/robotou-core/src/`).
  Staged and unstaged sections. Keys: Space stage/unstage, Enter diff, F4 open file, Left/Right fold,
  `v` flat/tree toggle, Ctrl+K commit (opens the command line prefilled `/commit `), Ctrl+Shift+K push
  (fallback Alt+K). `/commit <message>` and `/push` work anywhere.
- Diffs open as read-only buffers in the editor (`diff` highlighting: added green, removed red, hunk headers
  cyan), titled `diff: <path>` or `<hash>`.
- Refreshes on focus, after any git command, and every 5 s while visible.
- Files tree colours: modified blue, added green, untracked red, ignored grey; folders containing changes
  are tinted. Editor gutter: `▎` green added, blue modified, red `▁` deleted, from `git diff -U0` of the file.

## Editor additions

- Find bar (Ctrl+F) at the top of the editor: incremental, case-insensitive unless the query has capitals,
  `Alt+R` toggles regex (`regex` crate), Enter next, Shift+Enter previous, Esc closes. Matches highlighted.
- Replace (Ctrl+R): second field; Enter replaces current, Ctrl+Alt+Enter replaces all (one undo step).
- Go to line (Ctrl+G): `line[:col]`.
- System clipboard: `arboard`, created lazily; failures fall back to the internal clipboard silently.
- Saved-state tracking: remember the undo depth at save; dirty = current depth differs.

## Build order (one commit each, all checks green after each)

1. Editor: highlighting, find/replace, go to line, clipboard, saved-state tracking.
2. Git: `GitRepo`, git panel with log and changes, diff buffers, stage/commit/push, files-tree colours,
   editor gutter.
3. Mouse: HitMap, routing, pane `handle_mouse` for editor, files, git, terminal; divider dragging.

## Notes (mouse)

- `Hit` has no `SubTab` variant: the git and terminal panes read clicks on their own row 0 (the
  strip) in `handle_mouse`, so the hit map only holds panes, tabs, dock toggles and dividers.
- Double clicks reach panes as `Ctx::double_click()`; the app keeps the last press and takes the
  time as an argument (`handle_mouse_at`), so tests need no clock.
- A divider is two cells wide: the last cell of one child and the first of the other, both
  borders. A press there starts a drag.
- The wheel scrolls the view; the cursor (editor) or selection (lists) moves only when it leaves
  the view. The terminal sends SGR sequences only, never X10 or UTF-8 encoding.
- The editor draws no sub-tab strip, so it has no strip click. The go-to-file popup works like the
  palette: a click on a row opens it, a click elsewhere closes it.
- The files and git panels split the left column by `DockSizes.left_split` (default 0.5), which
  the divider between them drags.
