# Terminal shell integration (Bash)

- **Status:** Pass 2a of the Bash completion polish: Bash only. pwsh and its ConPTY gate come in
  Pass 3.
- **User-facing summary:** [usage guide, completion section](../usage.md).

## Scope and refusal

robotou integrates with Bash 5.1+ in the ordinary Emacs Readline keymap only. Older Bash is left
untouched. The adapter verifies the native bindings for Ctrl+A/B/D/E/F/H/I/J/M/?,
Left/Right/Home/End, including native Tab completion and Enter, plus robotou's three unoccupied
private sequences. It does not replace those keys. Vi mode and changed handlers, macros or bind-x
callbacks fail closed: integration stays off.

The materialized adapter is used only when every ancestor directory is owned by root or the current
user. A group- or other-writable ancestor is accepted only when it is sticky and root-owned (like
`/tmp`). Otherwise robotou launches the ordinary shell.

## Prompt composition

robotou composes Bash's native `PROMPT_COMMAND` array. Bash restores the original command status for
each array element, so robotou's own elements always succeed and guard every internal failure: they
never trip `errexit` or an `ERR` trap. Scalar hooks remain one element; array hooks keep their native
per-element status flow.

robotou adds only fixed nonprinting OSC prompt escapes to PS0/PS1, never command or parameter
expansions. Hooks may therefore toggle `promptvars` without exposing helper text. If a prompt
framework replaces PS1 and drops the fixed marker, integration becomes suspended (not ready).

If `errexit` is already enabled when the adapter is sourced, integration stays off and PS0, PS1 and
`PROMPT_COMMAND` are untouched. If a hook or command enables it later, robotou's first element at the
next prompt:
- restores those three controls exactly from their saved declarations (set/unset state and sparse
  array indices included);
- removes robotou-owned bindings that are still unchanged;
- makes its callbacks inert and reports a suspended lifecycle.

User bindings changed after setup are not removed. That prompt can still contain output already
produced by the command, and Bash may have begun its native prompt-command iteration. robotou
performs no later prompt expansion, and subsequent prompts use only the original setup.

## Lifecycle

Private robotou events carry the launch token; ordinary output can never create a launch identity or
grant readiness. Once a launch lifecycle exists, an exact ordinary OSC 133;C (command start)
invalidates it: Executing, not ready, no keymap. Prompt, Suspended and Executing all clear readiness
and the keymap; only a safe Ready report sets them. Snapshots replay through the same validator, and
a Suspended snapshot never contains Ready. The marker recognizer is bounded: anything other than the
exact B/C forms passes through unchanged and immediately.

## Cursor geometry

The literal OSC 133;B at the end of PS1 identifies the terminal cell where input begins. Readline
reports remain the authoritative line source. There is no ordered redisplay-complete event. When
rendering, a consumer computes the expected cursor cell from the B-marker cell plus the display width
of the reported prefix (wide characters and wrapping included). It shows an overlay only while that
cell equals the live screen cursor and the report is still the latest. Otherwise the overlay stays
hidden.
