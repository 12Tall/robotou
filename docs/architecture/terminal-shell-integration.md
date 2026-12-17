# Terminal shell integration (Bash)

- **Status:** Bash 5.1+ on Linux and macOS. Windows terminal history is not recorded in this pass.
- **User-facing summary:** [usage guide, completion section](../usage.md).

## Scope and refusal

robotou integrates only with the ordinary Emacs Readline keymap. At every prompt the adapter captures
`bind -p`, `bind -s`, and `bind -X` in one subshell and builds a complete byte-key inventory, including
NUL (`\C-@`). Every binding line must parse. It attests all supported bytes: printable ASCII,
Backspace, Delete, normal-cursor Left/Right/Home/End, and Ctrl+A/B/E/F. Each must retain its native
Readline function; only the default submitting keys are allowed, and any foreign macro or `bind -x`
makes the prompt unsafe. Vi mode, DECCKM/application-cursor mode, Unicode/IME input, paste, batches,
programmatic input, and every other key suspend probing conservatively.

The materialized adapter is used only when every ancestor directory is owned by root or the current
user. A group- or other-writable ancestor is accepted only when sticky and root-owned (such as
`/tmp`). Otherwise robotou launches the ordinary shell.

## Prompt composition and lifecycle

robotou composes Bash's native `PROMPT_COMMAND` array and preserves scalar and sparse-array forms.
Its hook always succeeds. PS0 and PS1 receive only literal nonprinting OSC 133 markers; teardown
restores PS0, PS1, PROMPT_COMMAND and robotou-owned bindings exactly.

The adapter emits a monotonic prompt serial. Ready is emitted from PROMPT_COMMAND, before PS1 is
expanded; the client therefore requires both a safe Ready and the literal OSC 133;B prompt-end marker
for that same serial. Ready also reports whether `read -t 0` found a complete canonical input line
queued on fd 0; such a prompt is ineligible. Only then is Readline known to be active. Rejected token,
epoch, or serial events change no client state.

Server attachment snapshots are text-free `Snapshot` events. They restore display metadata only and
always enter the client as suspended. A reattached terminal waits for a genuinely newer live prompt;
it never probes from a cached Ready while completion questions, search, or a partial paste may still
own Readline.

## Ordered input arbiter

Each session has one arbiter lock for lifecycle, prompt serial, input generation, focus and parsed
terminal modes, outstanding probe and policy state. One worker exclusively owns the local PTY writer.
User bytes, terminal replies and private probes are separate ordered queue items. No reader or UI path
writes around that worker. User bytes and replies are never discarded because a probe became unsafe.
User items are classified under the arbiter at actual write time, then written without holding it; a
failed write suspends until a new clean anchor. A direct-local probe is revalidated and written while
the arbiter is held, with no writer mutex to wait for. Remote host sessions remain display/input-only
in Pass 2 and do not probe or record robotou terminal history; remote parity is Pass 3.

The arbiter remembers the last clean prompt `e` and counts prompt-producing bytes written since it.
CR, LF, Ctrl+C/D/O always count; uncertain controls, escapes and non-ASCII bytes are counted
conservatively. An unsafe item with `n` such bytes advances the clean boundary to
`e + produced + n + tail`, where `tail` is one when bytes remain after the last producing byte (or
there was none). Pending user writes also make the session ineligible. This fences multi-command
typeahead and unbracketed multiline input across every prompt they can produce.

A local kept session additionally requires the optional `probe-admission` capability. Its transport
is fixed as kept when the relay PTY is spawned, so it can never fall back to a direct raw probe write.
On Windows shell assistance is fail-closed: kept construction allocates no attachment identity and
starts no probe connection or watch. On supported platforms the terminal chooses an attachment id
for its relay, counts every byte written into that relay PTY, and establishes a separate local daemon
connection for content-free notices and distinct probe requests. A cold-daemon connection is retried with bounded backoff on a worker; assistance stays
disabled until the capability-approved connection succeeds, and attachment-id failure disables it for
the terminal's lifetime. The relay keeps forwarding stdin byte for byte; private probes never travel
in that raw stream. At dequeue in the
session's single daemon writer queue, a probe is written only when the attachment is the sole
subscriber, its daemon-written byte count exactly matches the terminal's count, and its cumulative
foreign-input watermark is unchanged. Bytes still in flight produce `ProbeDeferred`; sharing,
foreign input, excess bytes, or stale requests produce `ProbeRejected`. The connection reader puts
attachment input directly into the session writer queue at ingress; reader replies and probes use the
same queue. The PTY writer reports each successful attachment write to a separate socket-credit
worker, so a blocked PTY exhausts that attachment's window without blocking other ingress or doing
socket I/O on the session writer. Probe requests are answered asynchronously: their reply path waits
for the writer verdict while the connection continues reading watch closure and EOF. Dropping a kept
probe transport shuts down its dedicated socket, waking outstanding request and notice workers and
removing the watcher without ending the kept shell. Attach/detach never wait for a blocking PTY
write. Foreign notices carry monotonic cumulative counts, so reordering cannot lose an earlier write.
Compatibility attachments and old servers remain unchanged and simply run without assistance. A
local in-process session has only its single writer worker.

There is at most one outstanding probe. Reports older than 500 ms or with stale sequence/generation
are dropped; the regular tick clears timed-out probes. The 50 ms limiter retains one trailing probe
for the latest edit and revalidates it when written instead of dropping the final edit.

## Current line and history privacy

The adapter is a transport boundary only. It exports READLINE_LINE exactly as displayed when it is a
single line, contains no control characters and is at most 4 KiB; otherwise it reports unavailable.
It does not contain sudo, secret, or user-exclusion heuristics.

`history::eligible` is the one authoritative Rust filter. It runs before a pending candidate, ring or
file write; on loaded entries; and whenever policy changes. Its conservative shell lexer understands
quotes, escapes, control operators, leading assignments and supported wrappers. It checks every
simple command, dequoted command/secret tokens, rejects privilege commands, eval, shell `-c`,
heredocs, unterminated quoting, substitutions and expanded command words, and applies validated
whole-line exclusion globs. With the documented 64×256-byte pattern and 4 KiB line caps, matching
has a worst-case `O(pattern atoms × line characters)` bound rather than an unbounded backtracking
claim. Current-line snapshots are dropped on Enter, prompt change and off.

At the following prompt Bash acknowledges only a report whose HISTCMD advanced exactly once and
whose newest native history entry exactly equals the last exported line. The acknowledgement remains
text-free. The client additionally requires the same report sequence, ordinary Enter provenance,
and observed command start.

## History suffix overlay and acceptance

A suggestion exists only for a current accepted report: its prompt epoch and input revision still
match the arbiter, its byte cursor is at the end of a non-empty single line, and the prompt remains
focused, local, editable, unsuspended and policy-enabled. The filtered workspace ring is searched
newest first for an exact, case-sensitive byte prefix; no screen text, raw shell history or fuzzy
match participates. The report snapshot retains the authoritative cursor offset. Host sessions and
Windows remain suggestion-off in Pass 2; a local kept session uses the same state after its admitted
probe report.

Rendering is a ratatui-only overlay. Under one coherent parser/arbiter capture, robotou first checks
that the visible vt100 cells ending immediately left of the cursor contain the reported edit line.
The check walks backwards across real wrapped-row boundaries only, compares complete cell contents,
and preserves combining marks and wide-cell continuations. A report received before Bash's
redisplay, unrelated output, a non-wrapped boundary, or text beginning above the visible screen
therefore draws nothing without destroying the report snapshot; a later matching redisplay can make
it visible again.

The suffix starts at the live vt100 cursor cell and uses dim dark grey styling. It is clipped at the
body's right edge, before the first occupied screen cell, and before any wide continuation; neither
an existing cell nor half of a wide suffix is overwritten. Combining decorations and emoji join
sequences stay with their base. The vt100 parser and PTY are unchanged. Hidden/out-of-area cursors,
scrollback and selection suppress the overlay, as does any stale or ineligible snapshot.

Each frame records the exact full suffix it actually drew together with the report epoch, report
sequence, input revision and history-store generation. The record is cleared by a frame without a
suggestion and when the pane loses focus or stops being shown. Only unmodified Right and End may
accept that recorded suffix. At the key press robotou requires the same snapshot identity, an
identical fresh history lookup, and current screen agreement; clipped display still inserts the full
suffix. Otherwise the original key keeps its native normal/application-cursor encoding. Successful
acceptance invalidates the snapshot and enqueues the literal UTF-8 bytes on the existing ordered
writer path, with no CR/LF, paste marker, shell wrapper or optimistic screen edit. A failed writer
follows the existing suspension path without discarding later user items. Tab is never intercepted.
Suggestions add no persistence, logging or saved-session fields; their source remains the already
filtered history ring.

## Explicit completion popup

Ctrl+Space is intercepted only for the same current, focused, local Bash report and presentation
agreement used by the history overlay, with the cursor at logical end-of-line and the live master
suggestions policy enabled. Otherwise its original NUL is forwarded. Direct and kept local panes
share this rule; host panes and Windows remain completion-off. Opening the popup records the report
identity and Bash-reported cwd. Any input, resize, focus loss, suspension, policy-off, or presentation
change closes it, and provider replies carry a request generation so late work cannot resurrect it.

A dedicated worker owns provider work; the UI performs no filesystem or Git scan. The append-only
lexer accepts only ASCII letters, digits and `._+-/,:@%=` plus backslash escapes of one non-newline
character; quotes, expansions, `~`, history expansion, globs, braces and every other spelling fail
closed. Command position uses bounded executable names from robotou's launch `PATH` plus command names
from the filtered ring. Relative and empty `PATH` components resolve against the report cwd, which is
part of the cache key when needed; a `PATH` changed inside Bash is intentionally not reported and can
differ. Later words and words containing `/` use one bounded directory read relative to the report
cwd. Fixed Git branch-taking contexts use `GitHost::local_branches_bounded`, a bounded
read-only `for-each-ref` query. The first argument of `ssh`, `scp`, and `sftp` uses the existing
bounded SSH-config Include parser and never connects. Results are capped and have a 300 ms caller
deadline; stale results are dropped rather than inserted.

Each frame records the exact visible rows and selected item. Acceptance revalidates that displayed
item, the report identity, presentation, and live exclusion policy in one parser/arbiter capture, then
inserts only the suffix needed to extend the current word. Bash metacharacters and spaces in that
suffix are backslash-escaped, and candidates that would require replacing text are omitted. CR, LF, NUL and every control byte are forbidden. The suffix
uses the same ordinary ordered writer as history acceptance, classified as an unsafe batch, and
follows the same failure/suspension path. Enter never executes the line. Tab and BackTab close the
popup and are forwarded exactly once in loading, empty, error, and populated states. Popup values are
never logged, persisted, put in history, or serialized with the pane.

### Dormant bounded completion foundation

Core and server contain checked completion values, explicit shell/native path mappings and native
filesystem/clock seams, plus an immutable owning-shell context. Literal Bash parsing, collection,
and caching have not landed. These APIs have no production caller: the popup still uses its existing
merged providers and 300 ms policy, and host/Windows completion remains disabled.

## History service and storage

One lazily started process-wide service thread owns all history disk IO. User control operations use
an unbounded, priority lane; bounded load/refresh/commit work uses nonblocking `try_send`. Stores are
atomically interned by identity, and no registry or arbiter lock is held while sending. Clear
operations invalidate reports, snapshots and candidates before entering the service.

Disk is authoritative. Each file is `{"generation": N, "entries": [...]}`. Every commit and clear
locks `<workspace-id>.lock`; commits re-read the live policy after taking the lock, reject candidates
older than the disk generation, merge/deduplicate/cap entries, fsync a private temporary file and
rename it before unlocking. Clear increments the disk generation. Rings refresh and perform metadata
checks in the service, off the UI path. Corrupt, oversized and unreadable files are distinguished from
valid empty files and remain untouched by loads and policy scans; only commit or clear replaces them.

A store is opened only after policy is on, a supported Bash handshake completes, and the first live
eligible prompt is observed. Off drops rings and cancels pending loads. All active rings share a 4 MiB
LRU budget. Linux and macOS history directories/files are restricted to 0700/0600. Windows shell
integration is fail-closed and does not record terminal history yet.
